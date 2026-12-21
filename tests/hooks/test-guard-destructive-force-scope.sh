#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — force scope.
#
# One slice of the former monolithic tests/hooks/test-guard-destructive.sh,
# split per #7741. Shared fixtures, assertions and catastrophic-phrase payloads
# live in tests/hooks/lib/guard-destructive-harness.sh.
#
# Usage: ./tests/hooks/test-guard-destructive-force-scope.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Force-op branch scope (guards.forceScope / LOOM_FORCE_SCOPE) (#3674) ---${NC}"
# =========================================================================
#
# guards.forceScope controls branch-aware handling of git push --force / -f /
# --force-with-lease and git reset --hard:
#   "all"       (default) — every force op asks (byte-for-byte pre-#3674).
#   "protected"           — ask only when the resolved target is a protected
#                           branch (repo default / main / master) or the branch
#                           identity is ambiguous (detached HEAD); own working
#                           branches pass through.
#   "off"                 — never ask/deny; the ALWAYS_BLOCK main/master
#                           force-push hard-denies STILL apply.
#
# Fresh `git init` repos here default to main or master (git-version-dependent);
# both are in the protected literal set, so default-branch cases work either way.
# A LOOM_DEFAULT_BRANCH seam drives the non-main/master default-branch cases
# (exercising resolve_default_branch(), not just the main/master literals).

# Configure a small git repo with forceScope config + optional branch setup.
git -c init.defaultBranch=master >/dev/null 2>&1 || true

# ---- Default state (forceScope absent → "all"): existing behaviour preserved. ----
FORCE_ALL_REPO=$(make_sql_repo '{"champion":{"auto_merge_max_lines":200}}')
assert_ask "forceScope default(all): force-push to a working branch still asks" \
    "git push --force origin feature/my-branch" "$FORCE_ALL_REPO"
assert_ask "forceScope default(all): git reset --hard still asks" \
    "git reset --hard HEAD~1" "$FORCE_ALL_REPO"
assert_ask "forceScope default(all): force-with-lease still asks" \
    "git push --force-with-lease origin feature/x" "$FORCE_ALL_REPO"

# ---- protected mode: default-branch repo (checked-out branch is main/master). ----
FORCE_PROT_DEFAULT=$(make_sql_repo '{"guards":{"forceScope":"protected"}}')
# reset --hard while on the default branch → protected → ask.
assert_ask "forceScope protected: reset --hard on default branch asks" \
    "git reset --hard HEAD~1" "$FORCE_PROT_DEFAULT"
# force-push resolving HEAD to the default branch → ask.
assert_ask "forceScope protected: force-push HEAD (resolves to default branch) asks" \
    "git push --force origin HEAD" "$FORCE_PROT_DEFAULT"
# force-push to a non-default working branch → allow.
assert_allow "forceScope protected: force-push to working branch allowed" \
    "git push --force origin feature/my-branch" "$FORCE_PROT_DEFAULT"
# force-push naming a bare ref with a leading '+' (stripped) → working branch allow.
assert_allow "forceScope protected: force-push +feature/x (plus stripped) allowed" \
    "git push -f origin +feature/x" "$FORCE_PROT_DEFAULT"
# <src>:<dst> refspec targeting a working branch → allow.
assert_allow "forceScope protected: force-push HEAD:feature/x refspec allowed" \
    "git push --force origin HEAD:feature/x" "$FORCE_PROT_DEFAULT"

# ---- protected mode with a non-main/master default branch (LOOM_DEFAULT_BRANCH). ----
# Exercises resolve_default_branch() rather than the main/master literals.
assert_ask_env "forceScope protected: force-push to configured default branch (develop) asks" \
    "LOOM_DEFAULT_BRANCH=develop" "git push --force origin develop" "$FORCE_PROT_DEFAULT"
assert_ask_env "forceScope protected: force-push HEAD:develop to default branch asks" \
    "LOOM_DEFAULT_BRANCH=develop" "git push --force origin HEAD:develop" "$FORCE_PROT_DEFAULT"
assert_ask_env "forceScope protected: force-push +develop (plus stripped) to default asks" \
    "LOOM_DEFAULT_BRANCH=develop" "git push -f origin +develop" "$FORCE_PROT_DEFAULT"
assert_allow_env "forceScope protected: force-push to feature/x when default=develop allowed" \
    "LOOM_DEFAULT_BRANCH=develop" "git push --force origin feature/x" "$FORCE_PROT_DEFAULT"

# ---- protected mode: working-branch repo (reset/push resolve to a feature branch). ----
FORCE_PROT_FEATURE=$(make_sql_repo '{"guards":{"forceScope":"protected"}}')
git -C "$FORCE_PROT_FEATURE" checkout -q -b feature/work 2>/dev/null || \
    git -C "$FORCE_PROT_FEATURE" checkout -q -b feature/work
assert_allow "forceScope protected: reset --hard on own working branch allowed" \
    "git reset --hard HEAD~1" "$FORCE_PROT_FEATURE"
assert_allow "forceScope protected: bare force-push (no refspec) on working branch allowed" \
    "git push --force" "$FORCE_PROT_FEATURE"

# ---- protected mode: detached HEAD → ambiguous → ask (never silently allow). ----
FORCE_PROT_DETACHED=$(make_sql_repo '{"guards":{"forceScope":"protected"}}')
git -C "$FORCE_PROT_DETACHED" -c user.email=t@t -c user.name=t commit -q --allow-empty -m init
git -C "$FORCE_PROT_DETACHED" checkout -q --detach
assert_ask "forceScope protected: reset --hard on detached HEAD asks (ambiguous)" \
    "git reset --hard HEAD~1" "$FORCE_PROT_DETACHED"

# ---- protected mode: git -C <other repo> resolves cwd from the -C argument. ----
# Command runs with the hook cwd = default-branch repo, but -C points at the
# feature-branch repo, so the target resolves to feature/work → allow. Without
# -C the same command would resolve the default branch and ask.
assert_allow "forceScope protected: git -C <feature-repo> reset --hard honors -C cwd" \
    "git -C $FORCE_PROT_FEATURE reset --hard HEAD~1" "$FORCE_PROT_DEFAULT"

# ---- off mode: force ops bypass entirely; main/master hard-deny still applies. ----
FORCE_OFF_REPO=$(make_sql_repo '{"guards":{"forceScope":"off"}}')
assert_allow "forceScope off: force-push to a non-protected branch bypassed" \
    "git push --force origin develop" "$FORCE_OFF_REPO"
assert_allow "forceScope off: reset --hard bypassed" \
    "git reset --hard HEAD~1" "$FORCE_OFF_REPO"
assert_deny "forceScope off: explicit force-push to main STILL hard-denied (ALWAYS_BLOCK)" \
    "git push --force origin main" "$FORCE_OFF_REPO"
assert_deny "forceScope off: explicit force-push to master STILL hard-denied (ALWAYS_BLOCK)" \
    "git push -f origin master" "$FORCE_OFF_REPO"

# ---- Env overrides config for the toggle itself. ----
# LOOM_FORCE_SCOPE=all overrides config "protected" → ask even on a working branch.
assert_ask_env "forceScope: LOOM_FORCE_SCOPE=all overrides config protected (working branch asks)" \
    "LOOM_FORCE_SCOPE=all" "git push --force origin feature/my-branch" "$FORCE_PROT_DEFAULT"
# LOOM_FORCE_SCOPE=off overrides config "protected" → allow even on default branch.
assert_allow_env "forceScope: LOOM_FORCE_SCOPE=off overrides config protected (default branch allowed)" \
    "LOOM_FORCE_SCOPE=off" "git reset --hard HEAD~1" "$FORCE_PROT_DEFAULT"
# LOOM_FORCE_SCOPE=protected overrides a config "all" for a working branch → allow.
assert_allow_env "forceScope: LOOM_FORCE_SCOPE=protected overrides config-absent all (working branch allowed)" \
    "LOOM_FORCE_SCOPE=protected" "git push --force origin feature/x" "$FORCE_PROT_FEATURE"

# ---- Malformed / out-of-range config falls through to "all" (asks). ----
FORCE_BAD_REPO=$(make_sql_repo '{ this is not valid json ')
assert_ask "forceScope malformed-config: falls through to all (force-push asks)" \
    "git push --force origin feature/x" "$FORCE_BAD_REPO"
FORCE_BOGUS_REPO=$(make_sql_repo '{"guards":{"forceScope":"bogus"}}')
assert_ask "forceScope out-of-range value: falls through to all (reset asks)" \
    "git reset --hard HEAD~1" "$FORCE_BOGUS_REPO"

# ---- forceScope must NOT weaken unrelated guards, and main/master deny holds in every mode. ----
assert_deny "forceScope protected: explicit force-push to main STILL hard-denied" \
    "git push --force origin main" "$FORCE_PROT_DEFAULT"
assert_deny_env "forceScope all(env): explicit force-with-lease to main STILL hard-denied" \
    "LOOM_FORCE_SCOPE=all" "git push --force-with-lease origin main" "$FORCE_PROT_DEFAULT"
assert_deny "forceScope protected: gh repo delete still blocked" \
    "gh repo delete myrepo --yes" "$FORCE_PROT_DEFAULT"
# A commit message merely MENTIONING --force / rm -rf is not a force op → allow.
assert_allow "forceScope protected: commit message mentioning --force is not a force op" \
    'git commit -m "document --force handling and rm -rf cleanup"' "$FORCE_PROT_DEFAULT"

# ---- protected mode: EVERY positional refspec is resolved, not just the first. ----
# Regression for the multi-refspec gap: parse_force_ops() previously inspected
# only pos[2] (the first refspec), so a protected branch in a non-first refspec
# position slipped through in protected mode. Now every refspec is emitted and
# the caller asks if ANY resolves to a protected/ambiguous target. The protected
# branch literal is assembled from a variable so this test file's own command
# text never contains a raw "push --force origin <protected>" substring that the
# session guard hook would trip on.
_PROT=main
# Protected branch as the SECOND refspec (was silently allowed pre-fix — THE gap).
assert_ask "forceScope protected: multi-refspec force-push with protected 2nd refspec asks" \
    "git push --force origin feature/x $_PROT" "$FORCE_PROT_DEFAULT"
# Protected branch as the FIRST refspec: the raw command carries the
# "push --force origin main" substring, so ALWAYS_BLOCK hard-denies it before the
# force-scope block is ever reached — kept as a control that the deny still holds.
assert_deny "forceScope protected: multi-refspec force-push with protected 1st refspec hard-denied" \
    "git push --force origin $_PROT feature/x" "$FORCE_PROT_DEFAULT"
# Protected branch in a non-first <src>:<dst> refspec is resolved to <dst> and asks.
assert_ask "forceScope protected: multi-refspec force-push with protected dst in 2nd refspec asks" \
    "git push --force origin feature/x HEAD:$_PROT" "$FORCE_PROT_DEFAULT"
# Configured non-main/master default branch in a non-first refspec → resolved → ask.
assert_ask_env "forceScope protected: multi-refspec with default branch (develop) 2nd refspec asks" \
    "LOOM_DEFAULT_BRANCH=develop" "git push --force origin feature/x develop" "$FORCE_PROT_DEFAULT"
# Multiple non-protected refspecs → every target resolves to a working branch → allow.
assert_allow "forceScope protected: multi-refspec force-push, all working branches allowed" \
    "git push --force origin feature/x feature/y" "$FORCE_PROT_DEFAULT"
# Multiple non-protected refspecs including a stripped '+' and a <src>:<dst> form → allow.
assert_allow "forceScope protected: multi-refspec force-push +feature/x and HEAD:feature/y allowed" \
    "git push -f origin +feature/x HEAD:feature/y" "$FORCE_PROT_DEFAULT"
# In "all" mode, a multi-refspec force-push still asks (unchanged behaviour).
assert_ask "forceScope default(all): multi-refspec force-push asks" \
    "git push --force origin feature/x feature/y" "$FORCE_ALL_REPO"

# ---- protected mode: `cd <worktree> &&` prefix before an "@HEAD@"-target force
# op (#5156). ----
# Regression: the hook's reported session cwd can still be the MAIN repo root
# while the COMMAND itself first `cd`s into a linked worktree and
# force-operates on that worktree's own already-checked-out branch — a
# routine, safe operation (e.g. fast-forwarding a worktree to its own
# just-pushed/rebased branch). Before the #5156 fix, "@HEAD@" branch-identity
# resolution for a hard reset / refspec-less force-push fell back to the raw
# session cwd whenever no explicit `-C` flag was present, so it queried the
# checked-out branch of the MAIN root (protected) instead of the worktree's own
# feature branch, and incorrectly asked citing the protected branch. A REAL
# linked `git worktree add` fixture is used (not a plain subdirectory) so the
# worktree genuinely has its own independent HEAD, mirroring make_wt_repo_linked
# above.
FORCE_CD_REPO=$(mktemp -d 2>/dev/null)
FORCE_CD_REPO=$(cd "$FORCE_CD_REPO" && pwd -P)
git -C "$FORCE_CD_REPO" init -q >/dev/null 2>&1
mkdir -p "$FORCE_CD_REPO/.loom"
printf '%s' '{"guards":{"forceScope":"protected"}}' > "$FORCE_CD_REPO/.loom/config.json"
# .loom/config.json must be COMMITTED (not left untracked) so it is present in
# the linked worktree's own checkout too -- force_scope_mode() resolves
# REPO_ROOT from `git rev-parse --show-toplevel` on the hook's OWN reported
# cwd, which for a cwd inside the worktree is the WORKTREE root, not this main
# root; an untracked file here would be invisible from there.
git -C "$FORCE_CD_REPO" add .loom/config.json >/dev/null 2>&1
git -C "$FORCE_CD_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q -m init >/dev/null 2>&1
mkdir -p "$FORCE_CD_REPO/.loom/worktrees"
git -C "$FORCE_CD_REPO" worktree add -q "$FORCE_CD_REPO/.loom/worktrees/issue-1" \
    -b feature/issue-1 >/dev/null 2>&1
FORCE_CD_WT="$FORCE_CD_REPO/.loom/worktrees/issue-1"

# Hook cwd = MAIN repo root; command cd's into the worktree, then hard-resets
# the worktree's own already-checked-out branch -> must ALLOW (the false-ask
# this issue fixes).
assert_allow "forceScope protected (#5156): cd into worktree then reset --hard own branch allows (hook cwd=main root)" \
    "cd $FORCE_CD_WT && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"
# Same effective operation with the hook cwd already AT the worktree -> must
# also ALLOW (this was already correct pre-fix; kept as a matching control).
assert_allow "forceScope protected (#5156): reset --hard own branch allows (hook cwd=worktree already)" \
    "git reset --hard origin/feature/issue-1" "$FORCE_CD_WT"
# A refspec-less force-push after a cd-prefix resolves "@HEAD@" the same way ->
# ALLOW.
assert_allow "forceScope protected (#5156): cd into worktree then bare force-push allows (hook cwd=main root)" \
    "cd $FORCE_CD_WT && git push --force" "$FORCE_CD_REPO"

# Control: cd-ing BACK into the main (protected-branch) root and hard-resetting
# there must still ASK -- the fix must never widen an allow past a genuine
# protected-branch target.
assert_ask "forceScope protected (#5156): cd into main root then reset --hard still asks (hook cwd=worktree)" \
    "cd $FORCE_CD_REPO && git reset --hard HEAD~1" "$FORCE_CD_WT"
# Control: cd into a directory with no real git checkout must stay ambiguous ->
# ASK, never silently allow ("never widen a deny into an allow").
assert_ask "forceScope protected (#5156): cd into an unresolvable directory still asks (ambiguous)" \
    "cd /nonexistent-dir-5156-does-not-exist && git reset --hard HEAD~1" "$FORCE_CD_REPO"
# Control: an explicit branch refspec is untouched by cd-tracking -- a
# cd-prefixed push naming a protected branch by refspec still asks (it was
# already correctly resolved from the refspec text, not cwd/HEAD).
assert_ask_env "forceScope protected (#5156): cd-prefixed push naming a protected refspec branch still asks (explicit-refspec path untouched)" \
    "LOOM_DEFAULT_BRANCH=develop" "cd $FORCE_CD_WT && git push --force origin develop" "$FORCE_CD_REPO"

# #5315: the SAME cd-tracking here now tilde/$HOME-expands its argument via
# expand_cd_arg(). With HOME set to the main repo root, `cd ~/.loom/worktrees/
# issue-1` must resolve to the worktree exactly like the literal-path control
# at the top of this block -> hard-resetting the worktree's own branch ALLOWS.
# Pre-#5315 the literal `~` was joined onto curcwd (`<main>/~/.loom/...`), a
# bogus path whose HEAD cannot resolve -> the guard would have (wrongly) asked.
assert_allow_env "forceScope protected (#5315): 'cd ~/.loom/worktrees/issue-1' (HOME=main root) then reset --hard own branch allows" \
    "HOME=$FORCE_CD_REPO" "cd ~/.loom/worktrees/issue-1 && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"
# Control: cd back into the main (protected) root via a bare `~` must still ASK
# -- the expansion must never widen an ask into an allow.
assert_ask_env "forceScope protected (#5315): 'cd ~' (HOME=main root) then reset --hard still asks (no widening)" \
    "HOME=$FORCE_CD_REPO" "cd ~ && git reset --hard HEAD~1" "$FORCE_CD_WT"
# Control: a QUOTED tilde is not expanded -> the cd resolves to a bogus literal
# path -> ambiguous -> ASK (fail-closed), never silently allowed.
assert_ask_env "forceScope protected (#5315): 'cd '\''~/.loom/worktrees/issue-1'\''' (quoted tilde stays literal) still asks (ambiguous)" \
    "HOME=$FORCE_CD_REPO" "cd '~/.loom/worktrees/issue-1' && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"

# #5372: parse_force_ops()'s `cd`-argument classification now reuses
# strip_cd_quoting() (#5363), mirroring extract_write_targets(). A FULLY
# quoted absolute `cd` argument ('<worktree>' / "<worktree>") starts with a
# quote character rather than `/`, so the pre-#5372 naive `~ /^\//` test
# misclassified it RELATIVE and joined it onto curcwd (`<main-root>/'<wt>'`,
# a nonexistent path) instead of recognizing it as absolute -- headcpath
# resolved to an unresolvable directory and the guard fell back to ASK
# (fail-closed, never a bypass -- this feeds the ask-gate, not
# write-confinement). Post-fix it correctly resolves to the worktree's own
# checked-out branch -> ALLOW.
for _q5372 in "'" '"'; do
    assert_allow "forceScope protected (#5372): cd ${_q5372}-quoted worktree path && reset --hard own branch allows (hook cwd=main root)" \
        "cd ${_q5372}$FORCE_CD_WT${_q5372} && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"
done
unset _q5372

# PARTIALLY quoted absolute `cd` argument -- the quote closes MID-TOKEN
# (e.g. '<parent>'/issue-1) -- is also now classified ABSOLUTE (mirrors the
# extract_write_targets() partial-quote fixture, #5363 probe A).
assert_allow "forceScope protected (#5372): cd PARTIALLY-quoted worktree path && reset --hard own branch allows (hook cwd=main root)" \
    "cd '$FORCE_CD_REPO/.loom/worktrees'/issue-1 && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"

# Control: an unbalanced/unterminated quote keeps today's verdict (ASK) --
# strip_cd_quoting()'s fallback contract never widens ambiguity into an
# allow.
assert_ask "forceScope protected (#5372): unbalanced leading single-quote in cd argument keeps today's ask" \
    "cd '$FORCE_CD_WT && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"

# Control: cd-ing (quoted) BACK into the main (protected-branch) root and
# hard-resetting there must still ASK -- the fix must never widen an allow
# past a genuine protected-branch target.
assert_ask "forceScope protected (#5372): cd quoted main root then reset --hard still asks (hook cwd=worktree)" \
    "cd '$FORCE_CD_REPO' && git reset --hard HEAD~1" "$FORCE_CD_WT"

# #16940: bash takes `cd` options (-L, -P, -e, -@, --) before the directory
# operand. parse_force_ops() read the word right after `cd` as the directory,
# so `cd -P <worktree>` fabricated `<cwd>/-P`, whose HEAD resolves to nothing:
# the own-branch reset ALLOW above turned into an ambiguous ASK, and
# `cd -P <main root>` asked as "detached or unresolved" instead of for the
# protected branch it really targets. The operand is now found after the
# options; each verdict matches its option-less twin above.
assert_allow "forceScope protected (#16940): cd -P <worktree> then reset --hard own branch allows (hook cwd=main root)" \
    "cd -P $FORCE_CD_WT && git reset --hard origin/feature/issue-1" "$FORCE_CD_REPO"
assert_allow "forceScope protected (#16940): cd -- <worktree> then bare force-push allows (hook cwd=main root)" \
    "cd -- $FORCE_CD_WT && git push --force" "$FORCE_CD_REPO"
assert_ask_reason_matches "forceScope protected (#16940): cd -P <main root> then reset --hard asks naming the protected branch (hook cwd=worktree)" \
    "cd -P $FORCE_CD_REPO && git reset --hard HEAD~1" "targets protected branch" "$FORCE_CD_WT"
assert_ask_reason_matches "forceScope protected (#16940): cd -L -P -- <main root> then reset --hard asks naming the protected branch (hook cwd=worktree)" \
    "cd -L -P -- $FORCE_CD_REPO && git reset --hard HEAD~1" "targets protected branch" "$FORCE_CD_WT"
# Fail closed: a cd whose operand the scan cannot place is an unknown cwd.
assert_ask "forceScope protected (#16940): cd -P \$OPTS <main root> then reset --hard asks (hook cwd=worktree)" \
    "cd -P \$OPTS $FORCE_CD_REPO && git reset --hard HEAD~1" "$FORCE_CD_WT"

rm -rf "$FORCE_CD_REPO"

# ---- force-op:detached (#5772): a known-safe reset RECOVERY target in a ----
# ---- Loom-managed worktree must not stall on the transient detached-HEAD ----
# ---- state alone.                                                       ----
#
# Guard-decision telemetry (#3898) showed force-op:detached firing at ASK
# tier -- no human to answer in a headless run -- for the SAME shape every
# time: an operator/role resetting a worktree it already owns back to
# origin/main or plain HEAD via `git -C "$WT" reset --hard ...` while that
# worktree happened to be in a detached-HEAD state at the time. `reset
# --hard` never switches branches, so a detached worktree has no branch ref
# to protect in the first place -- the RESET TARGET itself (parsed via
# parse_force_ops()'s third field, see its header comment) is what actually
# matters, and "origin/main"/"origin/master"/"origin/<default>"/"HEAD" name
# nothing protected. The exemption is deliberately narrow: it requires BOTH
# a recognized recovery-target literal AND a cwd that resolves inside a
# Loom-managed worktree (`.loom-managed` sentinel) -- never the main
# checkout, never an unrecognized target, never a push (which mutates a
# remote, a materially different risk this exemption does not touch).
FORCE_DETACHED_WT_REPO=$(mktemp -d 2>/dev/null)
FORCE_DETACHED_WT_REPO=$(cd "$FORCE_DETACHED_WT_REPO" && pwd -P)
git -C "$FORCE_DETACHED_WT_REPO" init -q >/dev/null 2>&1
mkdir -p "$FORCE_DETACHED_WT_REPO/.loom"
printf '%s' '{"guards":{"forceScope":"protected"}}' > "$FORCE_DETACHED_WT_REPO/.loom/config.json"
git -C "$FORCE_DETACHED_WT_REPO" add .loom/config.json >/dev/null 2>&1
git -C "$FORCE_DETACHED_WT_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q -m init >/dev/null 2>&1
mkdir -p "$FORCE_DETACHED_WT_REPO/.loom/worktrees"
git -C "$FORCE_DETACHED_WT_REPO" worktree add -q "$FORCE_DETACHED_WT_REPO/.loom/worktrees/issue-2" \
    -b feature/issue-2 >/dev/null 2>&1
FORCE_DETACHED_WT="$FORCE_DETACHED_WT_REPO/.loom/worktrees/issue-2"
# Mirrors write_loom_sentinel() in defaults/scripts/worktree.sh exactly (#7530
# reads the `# Branch: ` line as the worktree's authoritative own-branch
# record) -- a bare `: >` sentinel (pre-#7530) had no such line.
cat > "$FORCE_DETACHED_WT/.loom-managed" <<'EOF'
# Loom-managed worktree marker
# Created by .loom/scripts/worktree.sh
# Issue: 2
# Branch: feature/issue-2
# Removing this file makes Loom treat the worktree as user-owned and refuse
# to clean it up automatically.
EOF
git -C "$FORCE_DETACHED_WT" checkout -q --detach >/dev/null 2>&1

assert_allow "force-op:detached (#5772): git -C <managed worktree, detached HEAD> reset --hard origin/main allows" \
    "git -C $FORCE_DETACHED_WT reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached (#5772): git -C <managed worktree, detached HEAD> reset --hard origin/master allows" \
    "git -C $FORCE_DETACHED_WT reset --hard origin/master" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached (#5772): git -C <managed worktree, detached HEAD> reset --hard HEAD allows (explicit HEAD)" \
    "git -C $FORCE_DETACHED_WT reset --hard HEAD" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached (#5772): bare 'git reset --hard' (no target, hook cwd=managed worktree, detached HEAD) allows (defaults to HEAD)" \
    "git reset --hard" "$FORCE_DETACHED_WT"
assert_allow "force-op:detached (#5772): cd into managed worktree (detached HEAD) then reset --hard origin/main allows (cd form, hook cwd=main root)" \
    "cd $FORCE_DETACHED_WT && git reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow_env "force-op:detached (#5772): reset --hard origin/<configured default branch> allows (resolve_default_branch path)" \
    "LOOM_DEFAULT_BRANCH=develop" "git -C $FORCE_DETACHED_WT reset --hard origin/develop" "$FORCE_DETACHED_WT_REPO"

# Control: an unrecognized reset target on a detached managed worktree still
# asks -- the exemption is narrow, never a blanket "detached is fine".
assert_ask "force-op:detached (#5772): git -C <managed worktree, detached HEAD> reset --hard to an unrecognized target still asks" \
    "git -C $FORCE_DETACHED_WT reset --hard some-other-branch" "$FORCE_DETACHED_WT_REPO"
# Control: a bare local-branch-shaped literal ("main", not "origin/main") is
# NOT in the recognized recovery-literal set -- still asks.
assert_ask "force-op:detached (#5772): git -C <managed worktree, detached HEAD> reset --hard to bare 'main' (not origin/main) still asks" \
    "git -C $FORCE_DETACHED_WT reset --hard main" "$FORCE_DETACHED_WT_REPO"
# Control: the same recognized target (origin/main) with a detached HEAD but
# OUTSIDE any Loom-managed worktree still asks -- reuses FORCE_PROT_DETACHED
# (detached HEAD, no `.loom-managed` sentinel anywhere in its path).
assert_ask "force-op:detached (#5772): reset --hard origin/main on a detached HEAD OUTSIDE a managed worktree still asks (no sentinel)" \
    "git reset --hard origin/main" "$FORCE_PROT_DETACHED"
# Control: the exemption is reset-only -- a bare force-PUSH on the very same
# detached, managed worktree still asks (mutating a remote is a materially
# different risk this exemption does not touch).
assert_ask "force-op:detached (#5772): bare force-push (not reset) on detached HEAD in a managed worktree still asks (exemption is reset-only)" \
    "git push --force" "$FORCE_DETACHED_WT"

# ---- #6152: SAME-COMMAND $VAR resolution at the -C/cd cwd-capture points ----
#
# #5775 (immediately above) added the managed-worktree detached-HEAD reset-
# recovery allowlist, but only worked when the `-C`/`cd` argument was a
# LITERAL path. Guard-decision telemetry (#3898) kept showing force-op:detached
# firing at ASK for the Guide role's own `docs-guide-lock.sh release` path,
# which threads its cwd through a shell variable assigned on a preceding line:
#
#   DOCS_WT="/path/to/.loom/worktrees/docs-guide"
#   git -C "$DOCS_WT" reset --hard HEAD
#
# parse_force_ops() captured `cpath`/`cdarg` as the literal unexpanded "$VAR"
# token (no call to resolve_var()), so `_in_any_managed_worktree` downstream
# always got an empty/non-absolute cwd and could never recognize the target
# as safe -- the exact #5775 allowlist decided this shape was fine, but the
# guard could never SEE that. Reuses FORCE_DETACHED_WT / FORCE_DETACHED_WT_REPO
# (still detached HEAD, `.loom-managed` sentinel present) from the block above.
assert_allow "force-op:detached + \$VAR resolution (#6152): DOCS_WT assigned then git -C \"\$DOCS_WT\" reset --hard HEAD allows" \
    "DOCS_WT=\"$FORCE_DETACHED_WT\"
git -C \"\$DOCS_WT\" reset --hard HEAD" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$VAR resolution (#6152): DOCS_WT assigned then git -C \"\$DOCS_WT\" reset --hard origin/main allows" \
    "DOCS_WT=\"$FORCE_DETACHED_WT\"
git -C \"\$DOCS_WT\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$VAR resolution (#6152): braced \${DOCS_WT} form in -C also resolves and allows" \
    "DOCS_WT=\"$FORCE_DETACHED_WT\"
git -C \"\${DOCS_WT}\" reset --hard HEAD" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$VAR resolution (#6152): cd \"\$DOCS_WT\" && git reset --hard origin/main allows (cd-prefix form, hook cwd=main root)" \
    "DOCS_WT=\"$FORCE_DETACHED_WT\"
cd \"\$DOCS_WT\" && git reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: an UNRESOLVABLE variable (no matching same-command assignment at
# all) must NOT be guessed -- stays exactly the pre-#6152 literal-unexpanded-
# token treatment, so it keeps asking (fail-toward-asking unchanged).
assert_ask "force-op:detached + \$VAR resolution (#6152): unresolvable \$VAR in -C (no matching assignment) still asks" \
    "git -C \"\$NOSUCHVARFORLOOMTEST6152\" reset --hard HEAD" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + \$VAR resolution (#6152): unresolvable \$VAR in cd prefix (no matching assignment) still asks" \
    "cd \"\$NOSUCHVARFORLOOMTEST6152\" && git reset --hard HEAD" "$FORCE_DETACHED_WT_REPO"
# Control: a $VAR assigned from ANOTHER unresolved $VAR (chained -- this
# single-pass resolver deliberately does not follow chains, mirrors the
# #4881 write-confinement chained-$VAR fixture) also stays fail-closed.
assert_ask "force-op:detached + \$VAR resolution (#6152): \$VAR assigned from an unresolved \$VAR (chained) stays fail-closed, still asks" \
    "DOCS_WT=\"\$SOMETHINGUNKNOWN6152\"
git -C \"\$DOCS_WT\" reset --hard HEAD" "$FORCE_DETACHED_WT_REPO"
# Control: the resolved value must still respect the existing recovery-target
# allowlist -- an unrecognized reset TARGET via a resolved $VAR cwd still
# asks (the exemption narrows the cwd-resolution gap, not the target check).
assert_ask "force-op:detached + \$VAR resolution (#6152): DOCS_WT resolves but reset target is unrecognized -- still asks" \
    "DOCS_WT=\"$FORCE_DETACHED_WT\"
git -C \"\$DOCS_WT\" reset --hard some-other-branch" "$FORCE_DETACHED_WT_REPO"

# ---- #6724: NAME=$(pwd) capture of a proven same-command `cd`, at the -C/cd ----
# ---- cwd-capture points.                                                    ----
#
# #6152 (immediately above) resolves a same-command `$VAR` at the -C/cd
# capture points, but only when record_assign() captured a LITERAL string.
# Guard-decision telemetry (#3898) showed force-op:detached firing at ASK for
# the exact shape below -- a worktree path resolved via `cd <path>` followed
# by capturing the NEW cwd into a variable with `WORKTREE_ABS="$(pwd)"`,
# rather than a static string in the command text -- because record_assign()
# stores the substitution TEXT "$(pwd)" verbatim and resolve_var()'s
# chain-refusal guard (it starts with "$") correctly refuses to touch it.
# Reuses FORCE_DETACHED_WT / FORCE_DETACHED_WT_REPO (still detached HEAD,
# `.loom-managed` sentinel present) from the block above.
assert_allow "force-op:detached + \$(pwd) capture (#6724): cd <worktree> then WORKTREE_ABS=\"\$(pwd)\" then git -C \"\$WORKTREE_ABS\" reset --hard allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\$(pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(pwd) capture (#6724): braced \${WORKTREE_ABS} form also resolves and allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\$(pwd)\"
git -C \"\${WORKTREE_ABS}\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(pwd) capture (#6724): backtick-substitution spelling WORKTREE_ABS=\`pwd\` also resolves and allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\`pwd\`\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(pwd) capture (#6724): unquoted WORKTREE_ABS=\$(pwd) also resolves and allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(pwd)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# #9885: a $(pwd) capture with NO preceding same-command `cd` resolves and
# allows. curcwd is seeded from startcwd (the hook's own already-trusted
# invocation cwd) and is untouched here since nothing `cd`s -- a bare,
# argument-less `pwd` evaluated at that point is BY DEFINITION exactly
# startcwd, not a guess, so this is no weaker a trust assumption than the
# `-C`/`cd` capture points' own `[[ -z "$_fcwd" ]] && _fcwd="$CWD"` fallback
# already makes unconditionally when no `-C`/`cd` is given at all. This was
# previously a false positive (51 guard-decision-telemetry occurrences, filed
# as #9885): the hook's own cwd here IS the detached worktree, but the
# unresolved literal "$WORKTREE_ABS" text reaching the consumption site as a
# non-empty `_fcpath` suppressed that same fallback from ever using $CWD.
assert_allow "force-op:detached + \$(pwd) capture (#9885): \$(pwd) capture with NO preceding cd now resolves and allows" \
    "WORKTREE_ABS=\"\$(pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT"
# The issue's own exact reproduction shape: fetch + reset + set-upstream-to,
# chained on separate lines, no leading cd.
assert_allow "force-op:detached + \$(pwd) capture (#9885): the issue's exact reproduction -- WORKTREE_ABS=\"\$(pwd)\"; fetch; reset --hard origin/main; branch --set-upstream-to allows" \
    "WORKTREE_ABS=\"\$(pwd)\"
git -C \"\$WORKTREE_ABS\" fetch origin
git -C \"\$WORKTREE_ABS\" reset --hard origin/main
git -C \"\$WORKTREE_ABS\" branch --set-upstream-to=origin/main" "$FORCE_DETACHED_WT"
assert_allow "force-op:detached + \$(pwd) capture (#9885): braced \${WORKTREE_ABS} form with NO preceding cd also resolves and allows" \
    "WORKTREE_ABS=\"\$(pwd)\"
git -C \"\${WORKTREE_ABS}\" reset --hard origin/main" "$FORCE_DETACHED_WT"
assert_allow "force-op:detached + \$(pwd) capture (#9885): backtick-substitution spelling WORKTREE_ABS=\`pwd\` with NO preceding cd also resolves and allows" \
    "WORKTREE_ABS=\"\`pwd\`\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT"
assert_allow "force-op:detached + \$(pwd) capture (#9885): unquoted WORKTREE_ABS=\$(pwd) with NO preceding cd also resolves and allows" \
    "WORKTREE_ABS=\$(pwd)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT"
# Control: the resolved value must still respect the existing recovery-target
# allowlist even with NO preceding cd -- an unrecognized reset TARGET still
# asks (the #9885 widening narrows the cwd-resolution gap only, not the
# target check).
assert_ask "force-op:detached + \$(pwd) capture (#9885): WORKTREE_ABS resolves via no-cd \$(pwd) but reset target is unrecognized -- still asks" \
    "WORKTREE_ABS=\"\$(pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard some-other-branch" "$FORCE_DETACHED_WT"
# Control: an UNMANAGED directory (detached HEAD, no .loom-managed sentinel,
# reuses FORCE_PROT_DETACHED) with NO preceding cd still asks -- the #9885
# widening only trusts curcwd itself, it does not relax the SEPARATE
# managed-worktree membership check.
assert_ask "force-op:detached + \$(pwd) capture (#9885): WORKTREE_ABS resolves via no-cd \$(pwd) but cwd is NOT a managed worktree -- still asks" \
    "WORKTREE_ABS=\"\$(pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_PROT_DETACHED"

# Control: this fix is scoped to the literal `pwd` substitution only -- any
# other command substitution stays unresolved and still asks.
assert_ask "force-op:detached + \$(pwd) capture (#6724): a non-pwd command substitution stays unresolved, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\$(git rev-parse --show-toplevel)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: a SINGLE-QUOTED '$(pwd)' is a literal string the shell never
# evaluates (not a cwd capture) -- must stay unresolved, still asks.
assert_ask "force-op:detached + \$(pwd) capture (#6724): single-quoted literal '\$(pwd)' is NOT a cwd capture, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS='\$(pwd)'
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: the resolved value must still respect the existing recovery-target
# allowlist -- an unrecognized reset TARGET via a resolved $(pwd)-captured cwd
# still asks (the exemption narrows the cwd-resolution gap, not the target
# check).
assert_ask "force-op:detached + \$(pwd) capture (#6724): WORKTREE_ABS resolves but reset target is unrecognized -- still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\$(pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard some-other-branch" "$FORCE_DETACHED_WT_REPO"

# ---- #7532: NAME=$(cat <file>) capture of a proven same-command `cd`, at ----
# ---- the -C/cd cwd-capture points.                                      ----
#
# #6724 (immediately above) resolves a same-command `NAME=$(pwd)` capture,
# but guard-decision telemetry (#7419, dated AFTER #6724 merged) showed
# force-op:detached still firing at ASK for a DIFFERENT capture shape -- the
# cwd is round-tripped through a FILE instead of a direct `$(pwd)`
# substitution:
#   cd <worktree>
#   WORKTREE_ABS=$(cat /tmp/worktree_abs_7419.txt)
#   git -C "$WORKTREE_ABS" reset --hard origin/main
# record_assign() stores the substitution TEXT "$(cat <file>)" verbatim, and
# resolve_var()'s chain-refusal guard (it starts with "$") correctly refuses
# to touch it. The guard is a PreToolUse hook -- it evaluates the WHOLE
# command BEFORE any of it runs -- so these tests populate <file> on disk
# with real content BEFORE invoking the guard (mirroring "a file already
# sitting on disk with the cwd, written moments earlier or by any other
# legitimate means"), rather than embedding the write inside the guarded
# command text itself, which the guard never executes. Reuses
# FORCE_DETACHED_WT / FORCE_DETACHED_WT_REPO (still detached HEAD,
# `.loom-managed` sentinel present) from the block above.
FORCE_7532_CATFILE="$(mktemp -u 2>/dev/null)"
FORCE_7532_OTHERFILE="$(mktemp -u 2>/dev/null)"
printf '%s' "$FORCE_DETACHED_WT" > "$FORCE_7532_CATFILE"
printf '%s' "/some/other/path/not-the-worktree" > "$FORCE_7532_OTHERFILE"

assert_allow "force-op:detached + \$(cat <file>) capture (#7532): cd <worktree> then WORKTREE_ABS=\$(cat <file>) then git -C \"\$WORKTREE_ABS\" reset --hard allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat $FORCE_7532_CATFILE)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cat <file>) capture (#7532): double-quoted whole substitution WORKTREE_ABS=\"\$(cat <file>)\" also resolves and allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\$(cat $FORCE_7532_CATFILE)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cat <file>) capture (#7532): backtick-substitution spelling WORKTREE_ABS=\`cat <file>\` also resolves and allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\"\`cat $FORCE_7532_CATFILE\`\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cat <file>) capture (#7532): braced \${WORKTREE_ABS} form in -C also resolves and allows" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat $FORCE_7532_CATFILE)
git -C \"\${WORKTREE_ABS}\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cat <file>) capture (#7532): cd \"\$WORKTREE_ABS\" && git reset --hard origin/main allows (cd-prefix form, hook cwd=main root)" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat $FORCE_7532_CATFILE)
cd \"\$WORKTREE_ABS\" && git reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: a $(cat <file>) capture whose file contents do NOT match the
# same-command `cd` target stays fail-closed -- still asks (AC2).
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): \$(cat <file>) whose contents do NOT match the same-command cd target stays fail-closed, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat $FORCE_7532_OTHERFILE)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: a $(cat <file>) capture whose file does not exist at all stays
# fail-closed -- still asks (unreadable file, same fail-toward-asking default).
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): \$(cat <file>) naming a file that does not exist stays fail-closed, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat /tmp/loom-test-7532-does-not-exist-$$.txt)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: a $(cat <file>) capture with NO preceding same-command `cd` (curcwd
# is only the hook's own default invocation cwd, never proven) must NOT be
# guessed -- stays fail-closed, still asks, mirroring the #6724 $(pwd) control.
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): \$(cat <file>) with NO preceding cd stays fail-closed, still asks" \
    "WORKTREE_ABS=\$(cat $FORCE_7532_CATFILE)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT"

# Control: this fix is scoped to the literal `cat <file>` substitution only --
# any other command reading the file (e.g. `head -1`) stays unresolved and
# still asks.
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): a non-cat command substitution reading the same file stays unresolved, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(head -1 $FORCE_7532_CATFILE)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: a SINGLE-QUOTED '$(cat <file>)' is a literal string the shell never
# evaluates (not a capture) -- must stay unresolved, still asks.
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): single-quoted literal '\$(cat <file>)' is NOT a capture, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS='\$(cat $FORCE_7532_CATFILE)'
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: a relative (non-absolute) <file> argument is left unresolved --
# still asks, mirroring the narrow "only absolute paths are read" scope.
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): a relative <file> argument stays unresolved, still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat relative-file.txt)
git -C \"\$WORKTREE_ABS\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"

# Control: the resolved value must still respect the existing recovery-target
# allowlist -- an unrecognized reset TARGET via a resolved $(cat)-captured cwd
# still asks (the exemption narrows the cwd-resolution gap, not the target
# check).
assert_ask "force-op:detached + \$(cat <file>) capture (#7532): WORKTREE_ABS resolves but reset target is unrecognized -- still asks" \
    "cd $FORCE_DETACHED_WT
WORKTREE_ABS=\$(cat $FORCE_7532_CATFILE)
git -C \"\$WORKTREE_ABS\" reset --hard some-other-branch" "$FORCE_DETACHED_WT_REPO"

rm -f "$FORCE_7532_CATFILE" "$FORCE_7532_OTHERFILE"
# ---- #7530: extend the #5772 safe-list to the worktree's OWN tracked ----
# ---- branch, read from the `.loom-managed` sentinel's `# Branch:` line. ----
#
# Guard-decision telemetry (#3898) showed force-op:detached firing at ASK for
# a builder/doctor resyncing its OWN worktree to its OWN `origin/feature/
# issue-N` after an upstream force-push/rebase -- a shape #5772's literal
# HEAD/origin/main/origin/master/origin/<default> allow-list did not cover.
# FORCE_DETACHED_WT's sentinel (above) now records `# Branch: feature/issue-2`,
# matching worktree.sh's write_loom_sentinel() format exactly.
assert_allow "force-op:detached (#7530): git -C <managed worktree, detached HEAD> reset --hard origin/<own tracked branch> allows" \
    "git -C $FORCE_DETACHED_WT reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached (#7530): cd into managed worktree (detached HEAD) then reset --hard origin/<own tracked branch> allows (cd form)" \
    "cd $FORCE_DETACHED_WT && git reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# Control: the exemption is scoped to THIS worktree's own branch -- resetting
# to a DIFFERENT issue's branch must still ask, even though it has the exact
# same `origin/feature/issue-*` shape. The exemption must never widen to "any
# origin/feature/issue-* target", only the worktree's own (per the issue's
# explicit acceptance criterion).
assert_ask "force-op:detached (#7530): git -C <managed worktree, detached HEAD> reset --hard origin/<ANOTHER issue's branch> still asks" \
    "git -C $FORCE_DETACHED_WT reset --hard origin/feature/issue-9999" "$FORCE_DETACHED_WT_REPO"

# Control: the exemption is reset-only -- a bare force-push (ambiguous target,
# no explicit ref -- parse_force_ops() never populates a RESET-TARGET for a
# push line, so the new own-branch check is unreachable here) on the same
# detached, managed worktree still asks (mutating a remote is a materially
# different risk this exemption does not touch; mirrors the existing #5772
# "exemption is reset-only" control above, re-asserted here as a #7530
# regression guard on the -C form specifically).
assert_ask "force-op:detached (#7530): git -C <managed worktree own branch, detached HEAD> bare force-push still asks (exemption is reset-only)" \
    "git -C $FORCE_DETACHED_WT push --force" "$FORCE_DETACHED_WT_REPO"

# Control: the same own-branch reset target with a detached HEAD but OUTSIDE
# any Loom-managed worktree (no `.loom-managed` sentinel) still asks -- the
# exemption stays sentinel-gated, reusing FORCE_PROT_DETACHED.
assert_ask "force-op:detached (#7530): reset --hard origin/feature/issue-2 on a detached HEAD OUTSIDE a managed worktree still asks (no sentinel)" \
    "git reset --hard origin/feature/issue-2" "$FORCE_PROT_DETACHED"

# Control: origin/main and origin/<default> behavior is unchanged by this
# extension -- re-assert alongside the new own-branch cases so a future
# regression that narrows or removes the #5772 literals is caught here too.
assert_allow "force-op:detached (#7530 regression guard): origin/main safe-list entry from #5772 is unchanged" \
    "git -C $FORCE_DETACHED_WT reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_allow_env "force-op:detached (#7530 regression guard): origin/<configured default branch> safe-list entry from #5772 is unchanged" \
    "LOOM_DEFAULT_BRANCH=develop" "git -C $FORCE_DETACHED_WT reset --hard origin/develop" "$FORCE_DETACHED_WT_REPO"

# ---- #9312: NAME=$(cd <literal-path> && pwd) / NAME=$(realpath <literal-path>) ----
# ---- SELF-CONTAINED cwd capture, at the -C/cd cwd-capture points.              ----
#
# Guard-decision telemetry (#3898) showed force-op:detached firing at ASK 31
# times for a capture shape none of #6152/#6724/#7532 above cover: a SINGLE
# assignment whose OWN command substitution both `cd`s and captures `pwd` in
# one shot, e.g.:
#   WORKTREE_ABS="$(cd .loom/worktrees/issue-N && pwd)"
#   git -C "$WORKTREE_ABS" reset --hard origin/feature/issue-N
# This is a genuinely distinct shape from #6724's cd_proven/$(pwd) carve-out
# (which requires a SEPARATE, EARLIER same-command `cd` segment) -- here the
# `cd` and `pwd` are both INSIDE the assignment's own substitution, so #6724's
# scan never even fires. Reuses FORCE_DETACHED_WT / FORCE_DETACHED_WT_REPO
# (still detached HEAD, `.loom-managed` sentinel present, own branch
# `feature/issue-2`) from the block above; hook cwd is the REPO ROOT so the
# literal `.loom/worktrees/issue-2` argument exercises the same RELATIVE-path
# join against curcwd the issue's own reproduction uses.
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9312): the issue's exact reproduction -- WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\" then git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2 allows" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9312): backtick-substitution spelling WORKTREE_ABS=\`cd <path> && pwd\` also resolves and allows" \
    "WORKTREE_ABS=\"\`cd .loom/worktrees/issue-2 && pwd\`\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9312): unquoted WORKTREE_ABS=\$(cd <path> && pwd) also resolves and allows" \
    "WORKTREE_ABS=\$(cd .loom/worktrees/issue-2 && pwd)
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9312): braced \${WORKTREE_ABS} form in -C also resolves and allows" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git -C \"\${WORKTREE_ABS}\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9312): cd \"\$WORKTREE_ABS\" && git reset --hard origin/feature/issue-2 allows (cd-prefix form, hook cwd=main root)" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
cd \"\$WORKTREE_ABS\" && git reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# realpath variant, named explicitly in the issue body -- mirrors the cd&&pwd
# coverage above.
assert_allow "force-op:detached + \$(realpath <path>) capture (#9312): WORKTREE_ABS=\"\$(realpath .loom/worktrees/issue-2)\" then git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2 allows" \
    "WORKTREE_ABS=\"\$(realpath .loom/worktrees/issue-2)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(realpath <path>) capture (#9312): backtick-substitution spelling WORKTREE_ABS=\`realpath <path>\` also resolves and allows" \
    "WORKTREE_ABS=\"\`realpath .loom/worktrees/issue-2\`\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(realpath <path>) capture (#9312): unquoted WORKTREE_ABS=\$(realpath <path>) also resolves and allows" \
    "WORKTREE_ABS=\$(realpath .loom/worktrees/issue-2)
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# Control: resolved cwd is correct, but the reset TARGET names a DIFFERENT
# issue's branch -- must still ask, mirrors the #7530 own-branch-only control
# re-run through this new capture shape (proves the fix does not loosen the
# safe-shape predicate itself, only the upstream cwd resolution feeding it).
assert_ask "force-op:detached + \$(cd <path> && pwd) capture (#9312): resolved cwd but reset target names ANOTHER issue's branch still asks" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-9999" "$FORCE_DETACHED_WT_REPO"

# Control: a genuinely unresolvable $VAR -- the substitution is neither
# `cd ... && pwd` nor `realpath ...` -- must NOT be guessed, stays fail-closed,
# still asks (mirrors the #6724/#7532 "non-pwd/non-cat substitution" controls).
assert_ask "force-op:detached + \$(cd <path> && pwd) capture (#9312): a non-cd/realpath command substitution stays unresolved, still asks" \
    "WORKTREE_ABS=\"\$(some_dynamic_command)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# Control: the <literal-path> argument itself is NOT a true literal (it
# embeds a further $OTHER expansion) -- fails the literal-only contract, falls
# through unresolved, still asks (fail closed, never guessed).
assert_ask "force-op:detached + \$(cd <path> && pwd) capture (#9312): a nested \$VAR inside the cd path is not a true literal, stays unresolved, still asks" \
    "WORKTREE_ABS=\"\$(cd \$OTHERVARFORLOOMTEST9312/issue-2 && pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# Control: the push sibling from the issue body is unaffected by this fix's
# own-branch-RESET scope -- git -C "$VAR" push --force-with-lease still
# resolves through the existing, unrelated force-push code path (the
# own-branch reset-recovery exemption is reset-only), so this refinement is
# not mistakenly read as also softening force-push handling.
assert_ask "force-op:detached + \$(cd <path> && pwd) capture (#9312): push sibling -- git -C \"\$WORKTREE_ABS\" push --force-with-lease still asks (exemption is reset-only)" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git -C \"\$WORKTREE_ABS\" push --force-with-lease" "$FORCE_DETACHED_WT_REPO"

# ---- #9317: the assignment span must not TRUNCATE a trailing suffix. ----
#
# match_realpath_assignword() measures the assignment as "up to the first
# `)`/backtick, plus trailing whitespace". Without a bounds check on what
# FOLLOWS that close, an unquoted `NAME=$(realpath <path>)<suffix>` had its
# suffix silently dropped: the guard judged safety against
# `<repo>/.loom/worktrees/issue-2` (managed, detached, own branch -> the
# #5772 recovery-target safe-list allows `origin/main`) while the shell
# actually sets the variable to `<repo>/.loom/worktrees/issue-2/../../..`
# = the REPO ROOT, so the real operation hard-resets the PRIMARY checkout and
# destroys uncommitted work. That is an ASK -> ALLOW regression on exactly the
# shape this carve-out exists to widen, and the trigger is ordinary idiomatic
# unquoted shell, not an injection. These cases pin it closed: a
# non-whitespace byte after the close now refuses the match outright, so the
# value falls through unresolved and the force op stays fail-closed at ASK.
#
# NOTE these are `..`-traversal ESCAPES, not the safe shapes above: each one
# resolves in a real shell to a directory OUTSIDE the managed worktree.
assert_ask "force-op:detached + \$(realpath <path>) capture (#9317): trailing /../../.. suffix after the close is NOT truncated -- resolves to the repo root in a real shell, so reset --hard origin/main still asks" \
    "W=\$(realpath .loom/worktrees/issue-2)/../../..
git -C \"\$W\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + \$(realpath <path>) capture (#9317): same suffix escape with an own-branch target (origin/feature/issue-2) still asks -- the cwd is the repo root, not the worktree" \
    "W=\$(realpath .loom/worktrees/issue-2)/../../..
git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + \$(realpath <path>) capture (#9317): a SINGLE /.. level of suffix is enough to leave the worktree -- still asks" \
    "W=\$(realpath .loom/worktrees/issue-2)/..
git -C \"\$W\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + \$(realpath <path>) capture (#9317): backtick spelling of the suffix escape (\`realpath <path>\`/../../..) also stays fail-closed" \
    "W=\`realpath .loom/worktrees/issue-2\`/../../..
git -C \"\$W\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
# Non-traversal suffix: the value is still not what the guard measured, so it
# must refuse the match regardless of whether the suffix happens to escape.
assert_ask "force-op:detached + \$(realpath <path>) capture (#9317): a non-traversal /<subdir> suffix is also refused (the measured span is a PREFIX of the real value, traversal or not)" \
    "W=\$(realpath .loom/worktrees/issue-2)/nested
git -C \"\$W\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
# The cd&&pwd sibling never had this bug (its close-test already required an
# empty/`\"` remainder) -- pin that so a future refactor that unifies the two
# recognizers cannot regress the half that was always correct.
assert_ask "force-op:detached + \$(cd <path> && pwd) capture (#9317 regression pin): the cd&&pwd close-test already rejected a trailing suffix -- \$(cd <path> && pwd)/../../.. still asks" \
    "W=\$(cd .loom/worktrees/issue-2 && pwd)/../../..
git -C \"\$W\" reset --hard origin/main" "$FORCE_DETACHED_WT_REPO"
# Non-regression: the fix refuses a MATCH, it does not change the force-push
# path -- the push sibling of the escape stays ASK for its own, unrelated
# reason (the exemption is reset-only).
assert_ask "force-op:detached + \$(realpath <path>) capture (#9317): push sibling of the suffix escape still asks (exemption remains reset-only)" \
    "W=\$(realpath .loom/worktrees/issue-2)/../../..
git -C \"\$W\" push --force-with-lease" "$FORCE_DETACHED_WT_REPO"

# ---- #9317: the intended #9312 fixes are UNAFFECTED by the bounds check. ----
# Re-asserted here rather than relying on the block above: the bounds check
# fires on the same code path those cases take, so a too-strict version of it
# would silently re-break the issue this PR exists to fix.
assert_allow "force-op:detached + \$(realpath <path>) capture (#9317 non-regression): unquoted \$(realpath <path>) with NOTHING after the close still resolves and allows" \
    "WORKTREE_ABS=\$(realpath .loom/worktrees/issue-2)
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(realpath <path>) capture (#9317 non-regression): unquoted backtick \`realpath <path>\` with nothing after the close still resolves and allows" \
    "WORKTREE_ABS=\`realpath .loom/worktrees/issue-2\`
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(realpath <path>) capture (#9317 non-regression): a space+\`;\`+command AFTER the close is whitespace-separated, not a suffix -- still resolves and allows" \
    "WORKTREE_ABS=\$(realpath .loom/worktrees/issue-2) ; git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9317 non-regression): the issue's exact reproduction is untouched by the bounds check" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# ---- #9317: state-leak regression pins for the cross-segment pending machinery. ----
# These already passed before the fix; they are pinned here because they are
# the highest-value regression guards in the whole #9312 change. The single
# most dangerous failure mode of the pending_cdpwd_name/_path carry-forward
# would be leaking the captured path into the tracked `curcwd` / setting
# `cd_proven` -- which would make a LATER, unrelated force op in the same
# command inherit the worktree as its cwd. It does not, and must not.
assert_ask "force-op:detached (#9317 state-leak pin): a \$(cd <path> && pwd) CAPTURE does not set curcwd -- a following BARE 'git reset --hard' (no -C) still asks, because the shell cwd really is still the repo root" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached (#9317 state-leak pin): a \$(cd <path> && pwd) capture does not set cd_proven -- a following X=\$(pwd) captures the REPO ROOT, so git -C \"\$X\" reset --hard still asks" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
X=\$(pwd)
git -C \"\$X\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached (#9317 state-leak pin): an ABANDONED pending capture (close is \`echo\`, not \`pwd)\`) leaves no state behind -- a following bare reset still asks" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && echo hi)\"
git reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached (#9317 abandon-path pin): an UNBALANCED \$( with no close at all never resolves -- still asks" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached (#9317 close-token pin): \`pwd -P)\` is NOT the recognized close token -- the capture is abandoned and still asks" \
    "WORKTREE_ABS=\"\$(cd .loom/worktrees/issue-2 && pwd -P)\"
git -C \"\$WORKTREE_ABS\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# ---- #9405: the cd/pwd capture closes ONLY across a `&&` or `;` split. ----
# qsplit() now records the operator it split at, so parse_force_ops() refuses
# the pending capture's close when that operator is `|`/`&` (each side runs in
# its own subshell -- W is the REPO ROOT, so the reset would hit the primary
# checkout) or `||` (cd succeeded, pwd never runs -- W is empty).
assert_ask "force-op:detached + \$(cd <path> | pwd) capture (#9405): a pipe runs pwd in its own subshell -- W is the repo root, still asks" \
    "W=\"\$(cd .loom/worktrees/issue-2 | pwd)\"
git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + \$(cd <path> & pwd) capture (#9405): a backgrounded cd never reaches pwd's shell -- W is the repo root, still asks" \
    "W=\"\$(cd .loom/worktrees/issue-2 & pwd)\"
git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + \$(cd <path> || pwd) capture (#9405): pwd never runs after a successful cd -- W is empty, still asks" \
    "W=\"\$(cd .loom/worktrees/issue-2 || pwd)\"
git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> ; pwd) capture (#9405 non-regression): a \`;\` split runs pwd in the cd'd shell -- still resolves and allows" \
    "echo 'multiline
argument'
W=\"\$(cd .loom/worktrees/issue-2 ; pwd)\"
git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_allow "force-op:detached + \$(cd <path> && pwd) capture (#9405 non-regression): the \`&&\` split still resolves and allows" \
    "W=\"\$(cd .loom/worktrees/issue-2 && pwd)\"
git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"

# A refused close must not leave the variable's PREVIOUS value live: the shell
# DID reassign W (to the repo root / empty), so trusting the earlier worktree
# value flips ask->allow on a command that targets the primary checkout.
git -C "$FORCE_DETACHED_WT_REPO" worktree add -q "$FORCE_DETACHED_WT_REPO/.loom/worktrees/issue-3" \
    -b feature/issue-3 >/dev/null 2>&1
FORCE_ATTACHED_WT="$FORCE_DETACHED_WT_REPO/.loom/worktrees/issue-3"
cat > "$FORCE_ATTACHED_WT/.loom-managed" <<'EOF'
# Loom-managed worktree marker
# Created by .loom/scripts/worktree.sh
# Issue: 3
# Branch: feature/issue-3
EOF
assert_ask "force-op:detached + stale-W reassign via \$(cd <repo> | pwd) (#9405): W is now the repo root, previous worktree value must not be kept" \
    "W=$FORCE_DETACHED_WT; W=\"\$(cd $FORCE_DETACHED_WT_REPO | pwd)\"; git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + stale-W reassign via \$(cd <repo> & pwd) (#9405): W is now the repo root, previous worktree value must not be kept" \
    "W=$FORCE_DETACHED_WT; W=\"\$(cd $FORCE_DETACHED_WT_REPO & pwd)\"; git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + stale-W reassign via \$(cd <repo> || pwd) (#9405): W is now empty (git -C \"\" = cwd), previous worktree value must not be kept" \
    "W=$FORCE_DETACHED_WT; W=\"\$(cd $FORCE_DETACHED_WT_REPO || pwd)\"; git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:detached + stale-W after a closed && capture then \$(cd . | pwd) (#9405): the refused reassign must poison the earlier resolved value" \
    "W=\"\$(cd $FORCE_DETACHED_WT && pwd)\"; W=\"\$(cd . | pwd)\"; git -C \"\$W\" reset --hard origin/feature/issue-2" "$FORCE_DETACHED_WT_REPO"
assert_ask "force-op:attached + stale-W reassign then git -C \"\$W\" push --force origin HEAD (#9405): would force-push the primary checkout" \
    "W=$FORCE_ATTACHED_WT; W=\"\$(cd $FORCE_DETACHED_WT_REPO | pwd)\"; git -C \"\$W\" push --force origin HEAD" "$FORCE_DETACHED_WT_REPO"

rm -rf "$FORCE_DETACHED_WT_REPO"

# ---- #16941: a force op inside a command substitution is judged against ----
# ---- the cwd it really runs in, not against the line it is written in.    ----
#
# A command substitution runs its body as a command, in a subshell that has
# the cwd in effect where the substitution appears. parse_force_ops() read a
# force op only where `git` was the command word of a qsplit() segment, and no
# segment ever started with that `git`:
#   X=$(git -C <main> reset --hard HEAD)        one assignment word (cut to
#                                               `X=$(git`; the rest is not
#                                               a command word either)
#   X="$(...)" / echo "$(...)"                  one segment, commanded by
#                                               `X=` / `echo`
#   X=$(cd <main> && git reset --hard HEAD)     cut at the live `&&`; the tail
#                                               `git reset --hard HEAD)` is
#                                               judged against the cwd of the
#                                               LINE
# From a `.loom-managed` worktree, where `protected` allows the session's own
# branch, each of them ran a reset / force-push against the main checkout
# unasked.
#
# The live substitution bodies of the command are now found on the raw text
# (pcm_bodies -- the lexer the primary-checkout tier already had, #15505). Each
# body that could hold a force op is taken out of the segments and scanned as
# command text of its own, in the cwd in effect where it appears.
#
# Fixture: the main checkout is on its default branch (protected); the hook
# cwd is a linked `.loom-managed` worktree on `feature/issue-1` (own branch).
# NO ROW BELOW IS EXECUTED -- each is handed to the guard as text only.
FORCE_SUBST_REPO=$(mktemp -d 2>/dev/null)
FORCE_SUBST_REPO=$(cd "$FORCE_SUBST_REPO" && pwd -P)
git -C "$FORCE_SUBST_REPO" init -q >/dev/null 2>&1
mkdir -p "$FORCE_SUBST_REPO/.loom"
printf '%s' '{"guards":{"forceScope":"protected"}}' > "$FORCE_SUBST_REPO/.loom/config.json"
# Committed, so the linked worktree's own checkout carries it too: the guard
# reads guards.* from the repo at ITS OWN cwd (the worktree here).
git -C "$FORCE_SUBST_REPO" add .loom/config.json >/dev/null 2>&1
git -C "$FORCE_SUBST_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q -m init >/dev/null 2>&1
git -C "$FORCE_SUBST_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q --allow-empty -m second >/dev/null 2>&1
mkdir -p "$FORCE_SUBST_REPO/.loom/worktrees"
git -C "$FORCE_SUBST_REPO" worktree add -q "$FORCE_SUBST_REPO/.loom/worktrees/issue-1" \
    -b feature/issue-1 >/dev/null 2>&1
FORCE_SUBST_WT="$FORCE_SUBST_REPO/.loom/worktrees/issue-1"
# Mirrors write_loom_sentinel() in defaults/scripts/worktree.sh (#7530).
cat > "$FORCE_SUBST_WT/.loom-managed" <<'EOF'
# Loom-managed worktree marker
# Created by .loom/scripts/worktree.sh
# Issue: 1
# Branch: feature/issue-1
EOF

# Controls: the three bare forms ask, naming the protected branch of the MAIN
# checkout.
assert_ask_reason_matches "#16941 control: git -C <main> reset --hard HEAD asks (bare form)" \
    "git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 control: cd <main> && git reset --hard HEAD asks (bare form)" \
    "cd \"$FORCE_SUBST_REPO\" && git reset --hard HEAD" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 control: git -C <main> push --force origin HEAD asks (bare form)" \
    "git -C \"$FORCE_SUBST_REPO\" push --force origin HEAD" "targets protected branch" "$FORCE_SUBST_WT"

# (1)-(8) The issue's eight rows -- every one ALLOWED before #16941. Each must
# ask via force-op:protected, i.e. on the branch of the MAIN checkout, not on
# an unresolved cwd that happens to fail toward asking.
assert_ask_reason_matches "#16941 (1): X=\$(git -C <main> reset --hard HEAD) asks (the force op is the first command of the substitution)" \
    "X=\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (2): X=\"\$(git -C <main> reset --hard HEAD)\" asks (double-quoted)" \
    "X=\"\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)\"" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (3): echo \"\$(git -C <main> reset --hard HEAD)\" asks (an argument of another command)" \
    "echo \"\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)\"" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (4): X=\$(cd <main> && git reset --hard HEAD) asks (the body's own cd is the cwd of the op)" \
    "X=\$(cd \"$FORCE_SUBST_REPO\" && git reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (5): X=\"\$(cd <main> && git reset --hard HEAD)\" asks (double-quoted)" \
    "X=\"\$(cd \"$FORCE_SUBST_REPO\" && git reset --hard HEAD)\"" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (6): X=\`cd <main> && git reset --hard HEAD\` asks (backticks)" \
    "X=\`cd \"$FORCE_SUBST_REPO\" && git reset --hard HEAD\`" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (7): X=\$(git -C <main> push --force origin HEAD) asks (the force op is the first command of the substitution)" \
    "X=\$(git -C \"$FORCE_SUBST_REPO\" push --force origin HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (8): X=\$(cd <main> && git push --force origin HEAD) asks (the body's own cd is the cwd of the op)" \
    "X=\$(cd \"$FORCE_SUBST_REPO\" && git push --force origin HEAD)" "targets protected branch" "$FORCE_SUBST_WT"

# Under the default scope every force op asks. Rows (2) and (7) never produced
# a line at all before #16941, so even force-op:all was silent for them.
assert_ask_env "#16941: default scope (all) -- X=\"\$(git -C <main> reset --hard HEAD)\" asks" \
    "LOOM_FORCE_SCOPE=all" "X=\"\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)\"" "$FORCE_SUBST_WT"
assert_ask_env "#16941: default scope (all) -- X=\$(git -C <main> push --force origin HEAD) asks" \
    "LOOM_FORCE_SCOPE=all" "X=\$(git -C \"$FORCE_SUBST_REPO\" push --force origin HEAD)" "$FORCE_SUBST_WT"

# The same hole in its other spellings.
assert_ask "#16941: echo \$(git -C <main> reset --hard HEAD) asks (unquoted, as an argument)" \
    "echo \$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "$FORCE_SUBST_WT"
assert_ask "#16941: X=\"before \$(git -C <main> reset --hard HEAD) after\" asks (text around the substitution)" \
    "X=\"before \$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD) after\"" "$FORCE_SUBST_WT"
assert_ask "#16941: X=\`git -C <main> reset --hard HEAD\` asks (backticks, no cd)" \
    "X=\`git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD\`" "$FORCE_SUBST_WT"
assert_ask "#16941: X=\$(git -C <main> push -f origin HEAD) asks (short -f)" \
    "X=\$(git -C \"$FORCE_SUBST_REPO\" push -f origin HEAD)" "$FORCE_SUBST_WT"
assert_ask "#16941: X=\$(git -C <main> push --force-with-lease origin HEAD) asks (force-with-lease)" \
    "X=\$(git -C \"$FORCE_SUBST_REPO\" push --force-with-lease origin HEAD)" "$FORCE_SUBST_WT"
assert_ask "#16941: X=\$(git -C <main> reset --hard origin/master) asks (explicit protected reset target)" \
    "X=\$(git -C \"$FORCE_SUBST_REPO\" reset --hard origin/master)" "$FORCE_SUBST_WT"
assert_ask "#16941: X=\$(echo \$(git -C <main> reset --hard HEAD)) asks (nested substitution)" \
    "X=\$(echo \$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD))" "$FORCE_SUBST_WT"
assert_ask "#16941: Y=\$(git -C <main> reset --hard HEAD) echo done asks (the assignment is an env prefix)" \
    "Y=\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD) echo done" "$FORCE_SUBST_WT"
assert_ask "#16941: gh issue comment --body \"\$(git -C <main> reset --hard HEAD)\" asks (a live substitution in a flag value runs)" \
    "gh issue comment 1 --body \"\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)\"" "$FORCE_SUBST_WT"
assert_ask "#16941: cat <(git -C <main> reset --hard HEAD) asks (a process substitution runs its body too)" \
    "cat <(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "$FORCE_SUBST_WT"
assert_ask "#16941: a force op in a LIVE heredoc body (unquoted delimiter -- the shell expands it) asks" \
    "cat <<EOF
X=\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)
EOF" "$FORCE_SUBST_WT"
# A live substitution that follows a QUOTED multi-line argument: qsplit()
# flags the rest of that argument as a continuation, a segment the loop
# skips, so the body has to be looked for there as well.
assert_ask "#16941: a live substitution after a quoted multi-line argument asks (its segment is a skipped continuation)" \
    "echo \"line one
line two\" \"\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)\"" "$FORCE_SUBST_WT"

# The cwd a body runs in: the one in effect where the substitution appears.
# An outer `cd` is inherited by the body (hook cwd = the worktree); an absolute
# -C inside the body is not moved by an outer cd (hook cwd = the main root).
assert_ask "#16941: cd <main> && X=\$(git reset --hard HEAD) asks (the body inherits the outer cd)" \
    "cd \"$FORCE_SUBST_REPO\" && X=\$(git reset --hard HEAD)" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941: cd <worktree> && X=\$(git -C <main> reset --hard HEAD) asks (an absolute -C in the body is not moved by the outer cd; hook cwd=main root)" \
    "cd \"$FORCE_SUBST_WT\" && X=\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_REPO"
# A variable assigned BEFORE the substitution is visible inside it, as it is
# to a real subshell; one assigned INSIDE the body resolves inside the body.
assert_ask_reason_matches "#16941: P=<main>; X=\$(git -C \"\$P\" reset --hard HEAD) asks (an outer assignment resolves inside the body)" \
    "P=\"$FORCE_SUBST_REPO\"
X=\$(git -C \"\$P\" reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941: X=\$(P=<main>; git -C \"\$P\" reset --hard HEAD) asks (an inner assignment resolves inside the body)" \
    "X=\$(P=\"$FORCE_SUBST_REPO\"; git -C \"\$P\" reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
# A command word the cwd trackers cannot resolve statically (repo#600) leaves
# the cwd unknown for a body that follows it too -- ask, never silently allow.
assert_ask_reason_matches "#16941: a disguised cd before the substitution leaves the body's cwd unknown -- asks as force-op:unknown-cwd" \
    "c\$()d /tmp && X=\$(git reset --hard HEAD)" "cannot resolve statically" "$FORCE_SUBST_WT"

# SUBSHELL SCOPE: nothing a body does comes back out. A cd or an assignment
# inside the substitution must not set the cwd, or define a variable, that a
# LATER force op of the OUTER command is judged against. In both rows that
# outer op really runs in the MAIN checkout (the hook cwd); a leaked value
# would judge it against the worktree's own branch and allow it. Both asked
# before #16941 as well, each for an unrelated reason (the tail qsplit() left
# behind; an unresolved \$Y): they pin that the body scan does not open them.
assert_ask_reason_matches "#16941 (scope): a cd inside the body does not set the outer cwd -- the following bare reset still targets the protected branch (hook cwd=main root)" \
    "X=\$(cd \"$FORCE_SUBST_WT\" && git reset --hard origin/feature/issue-1) && git reset --hard HEAD~1" \
    "targets protected branch" "$FORCE_SUBST_REPO"
assert_ask "#16941 (scope): an assignment inside the body is not visible outside it -- git -C \"\$Y\" (unset in the outer shell) still asks (hook cwd=main root)" \
    "X=\$(Y=\"$FORCE_SUBST_WT\"; git -C \"\$Y\" reset --hard origin/feature/issue-1); git -C \"\$Y\" push --force origin HEAD" \
    "$FORCE_SUBST_REPO"

# A multi-line body was already seen before #16941, by accident: its middle
# line reached the segment loop as a command of its own. It must keep asking.
assert_ask "#16941: a multi-line substitution body (the op on its own line inside \$()) still asks" \
    "X=\$(
git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD
)" "$FORCE_SUBST_WT"

# The fix must not ask for an operation on the session's OWN branch, and must
# not touch the #6724 / #7532 / #9312 cwd captures or any inert text.
assert_allow "#16941: X=\$(git -C <worktree> reset --hard origin/feature/issue-1) allows (own branch)" \
    "X=\$(git -C \"$FORCE_SUBST_WT\" reset --hard origin/feature/issue-1)" "$FORCE_SUBST_WT"
# The cd form of the same own-branch operation. With the hook cwd at the MAIN
# root this ASKED before #16941: qsplit()'s tail `git reset --hard
# origin/feature/issue-1)` was judged against the main root (#5156's shape, in
# substitution form). The body is now judged against the worktree it cd's
# into, exactly like the bare `cd <worktree> && git reset --hard <own branch>`
# the #5156 rows above allow.
assert_allow "#16941: X=\$(cd <worktree> && git reset --hard origin/feature/issue-1) allows (own branch; hook cwd=worktree)" \
    "X=\$(cd \"$FORCE_SUBST_WT\" && git reset --hard origin/feature/issue-1)" "$FORCE_SUBST_WT"
assert_allow "#16941: X=\$(cd <worktree> && git reset --hard origin/feature/issue-1) allows (own branch; hook cwd=main root)" \
    "X=\$(cd \"$FORCE_SUBST_WT\" && git reset --hard origin/feature/issue-1)" "$FORCE_SUBST_REPO"
assert_allow "#16941: X=\"\$(cd <worktree> && git reset --hard origin/feature/issue-1)\" allows (own branch, double-quoted)" \
    "X=\"\$(cd \"$FORCE_SUBST_WT\" && git reset --hard origin/feature/issue-1)\"" "$FORCE_SUBST_REPO"
assert_allow "#16941: cd <worktree> && X=\$(git reset --hard origin/feature/issue-1) allows (the body inherits the outer cd; hook cwd=main root)" \
    "cd \"$FORCE_SUBST_WT\" && X=\$(git reset --hard origin/feature/issue-1)" "$FORCE_SUBST_REPO"
# The issue's own keep-allow control: the capture resolves the variable, and
# the bare reset that follows runs where the hook cwd already is (the
# worktree), so it targets the session's own branch.
assert_allow "#16941 (capture untouched): X=\$(cd <worktree> && pwd) && git reset --hard origin/feature/issue-1 still allows (#9312; hook cwd=worktree)" \
    "X=\$(cd \"$FORCE_SUBST_WT\" && pwd) && git reset --hard origin/feature/issue-1" "$FORCE_SUBST_WT"
assert_allow "#16941 (capture untouched): X=\"\$(cd <worktree> && pwd)\" && git reset --hard origin/feature/issue-1 still allows (#9312; hook cwd=worktree)" \
    "X=\"\$(cd \"$FORCE_SUBST_WT\" && pwd)\" && git reset --hard origin/feature/issue-1" "$FORCE_SUBST_WT"
# From the MAIN root the same text is a reset of the main checkout: a capture
# does not cd (#9317 state-leak pins above), so the bare reset still runs in
# the hook cwd. It asked before #16941 and must keep asking.
assert_ask_reason_matches "#16941 (capture untouched): X=\$(cd <worktree> && pwd) && git reset --hard origin/feature/issue-1 from the main root still asks -- a capture does not cd (#9312)" \
    "X=\$(cd \"$FORCE_SUBST_WT\" && pwd) && git reset --hard origin/feature/issue-1" "targets protected branch" "$FORCE_SUBST_REPO"
assert_allow "#16941: a read-only git capture is not a force op -- the following own-branch reset allows" \
    "X=\$(git -C \"$FORCE_SUBST_REPO\" rev-parse HEAD); git -C \"$FORCE_SUBST_WT\" reset --hard origin/feature/issue-1" "$FORCE_SUBST_WT"

# Review of #16941. Feed the hook dry-run command text only. Path operands
# can contain the same substrings as a force operation.
capture_dir="$FORCE_SUBST_WT/git--hardening"
mkdir -p "$capture_dir"
printf '%s\n' "$capture_dir" > "$capture_dir/cwd"
dry_push='git -C "$P" push --dry-run --force-with-lease origin HEAD'
assert_allow "realpath preserves a flag-like path operand" \
    "P=\$(realpath \"$capture_dir\"); $dry_push" "$FORCE_SUBST_WT"
assert_allow "quoted cd/pwd preserves a flag-like path operand" \
    "P=\"\$(cd $capture_dir && pwd)\"; $dry_push" "$FORCE_SUBST_WT"
assert_allow "cat preserves a flag-like filename after a proven cd" \
    "cd $capture_dir && P=\$(cat \"$capture_dir/cwd\"); $dry_push" "$FORCE_SUBST_WT"
assert_allow "pwd after the same cd retains its binding" \
    "cd $capture_dir && P=\$(pwd); $dry_push" "$FORCE_SUBST_WT"
assert_ask "a mismatched cwd file still needs confirmation" \
    "cd $FORCE_SUBST_WT && P=\$(cat \"$capture_dir/cwd\"); $dry_push" "$FORCE_SUBST_WT"

assert_allow "the RHS reads its destination's prior binding" \
    "P=\"$FORCE_SUBST_WT\"; P=\$($dry_push)" "$FORCE_SUBST_WT"
assert_allow "a command argument expands before a temporary assignment" \
    "P=\"$FORCE_SUBST_WT\"; P=\"$FORCE_SUBST_REPO\" echo \"\$($dry_push)\"" "$FORCE_SUBST_WT"
assert_allow "a temporary assignment expires before the next command" \
    "P=\"$FORCE_SUBST_WT\"; P=\"$FORCE_SUBST_REPO\" true; X=\$($dry_push)" "$FORCE_SUBST_WT"
assert_allow "a later assignment RHS sees an earlier temporary binding" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" X=\$($dry_push) true" "$FORCE_SUBST_WT"
assert_allow "an unrelated multiword capture keeps later RHSs in the assignment list" \
    "A=\$(printf data) P=\"$FORCE_SUBST_WT\" X=\$($dry_push) true" "$FORCE_SUBST_REPO"
assert_allow "standalone assignment RHSs expand left to right" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" X=\$($dry_push)" "$FORCE_SUBST_WT"
assert_allow "declaration arguments expand before any declaration takes effect" \
    "P=\"$FORCE_SUBST_WT\"; export P=\"$FORCE_SUBST_REPO\" X=\$($dry_push)" "$FORCE_SUBST_WT"
assert_ask_reason_matches "a temporary binding leaves the protected path visible to command arguments" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" echo \"\$($dry_push)\"" \
    "targets protected branch" "$FORCE_SUBST_WT"

# A command with no command word keeps its assignments, and redirections do
# not supply one: after `P=<worktree> >/dev/null` P is the worktree, so the
# own-branch reset that follows allows exactly like the bare-assignment twin
# (#16941 review, [P2]). Hook cwd is the main root throughout.
own_reset='git -C "$P" reset --hard origin/feature/issue-1'
assert_allow "#16941 (redir): P=<worktree>; own-branch reset allows (control)" \
    "P=\"$FORCE_SUBST_WT\"; $own_reset" "$FORCE_SUBST_REPO"
assert_allow "#16941 (redir): P=<worktree> >/dev/null keeps the binding -- own-branch reset allows" \
    "P=\"$FORCE_SUBST_WT\" >/dev/null; $own_reset" "$FORCE_SUBST_REPO"
assert_allow "#16941 (redir): P=<worktree> 2>/dev/null keeps the binding -- own-branch reset allows" \
    "P=\"$FORCE_SUBST_WT\" 2>/dev/null; $own_reset" "$FORCE_SUBST_REPO"
assert_allow "#16941 (redir): P=<worktree> </dev/null keeps the binding -- own-branch reset allows" \
    "P=\"$FORCE_SUBST_WT\" </dev/null; $own_reset" "$FORCE_SUBST_REPO"
assert_allow "#16941 (redir): P=\$(realpath <worktree>) >/dev/null keeps the binding -- own-branch reset allows" \
    "P=\$(realpath \"$FORCE_SUBST_WT\") >/dev/null; $own_reset" "$FORCE_SUBST_REPO"
assert_allow "#16941 (redir): P=<worktree> >/dev/null 2>/dev/null (two redirections) keeps the binding" \
    "P=\"$FORCE_SUBST_WT\" >/dev/null 2>/dev/null; $own_reset" "$FORCE_SUBST_REPO"
assert_allow "#16941 (redir): export P=<worktree> >/dev/null keeps the binding (declaration twin)" \
    "export P=\"$FORCE_SUBST_WT\" >/dev/null; $own_reset" "$FORCE_SUBST_REPO"
# Negative rows. A command word after the assignment makes it a temporary
# binding whether the redirection comes before or after the word; the
# earlier value (the main root) is what the reset then targets.
assert_ask_reason_matches "#16941 (redir): P=<main>; P=<worktree> true >/dev/null is temporary -- the reset targets the protected branch" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" true >/dev/null; $own_reset" \
    "targets protected branch" "$FORCE_SUBST_REPO"
assert_ask_reason_matches "#16941 (redir): P=<main>; P=<worktree> >/dev/null true is temporary -- the reset targets the protected branch" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" >/dev/null true; $own_reset" \
    "targets protected branch" "$FORCE_SUBST_REPO"
assert_ask "#16941 (redir): P=<worktree> with no earlier value, then a temporary P=<worktree> true >/dev/null, still asks" \
    "P=\"$FORCE_SUBST_WT\" true >/dev/null; $own_reset" "$FORCE_SUBST_REPO"
# The redirected assignment REPLACES an earlier value; a stale worktree
# binding must not survive it (two values poison the name: it asks).
assert_ask "#16941 (redir): P=<worktree>; P=<main> >/dev/null replaces the binding -- the reset asks" \
    "P=\"$FORCE_SUBST_WT\"; P=\"$FORCE_SUBST_REPO\" >/dev/null; $own_reset" "$FORCE_SUBST_WT"
# A kept binding does not vouch for a later op at a different path.
assert_ask_reason_matches "#16941 (redir): P=<worktree> >/dev/null; git -C <main> reset --hard HEAD still asks" \
    "P=\"$FORCE_SUBST_WT\" >/dev/null; git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD" \
    "targets protected branch" "$FORCE_SUBST_REPO"
# Only /dev/null cannot fail. Any other target can, and a failed redirection
# leaves the OLD value in zsh (bash keeps the new one) and stops a declaration
# builtin from running, so the name is poisoned and an op through it asks.
assert_allow "#16941 (redir): P=<worktree> >>/dev/null keeps the binding (append to /dev/null)" \
    "P=\"$FORCE_SUBST_WT\" >>/dev/null; $own_reset" "$FORCE_SUBST_REPO"
assert_ask "#16941 (redir): P=<worktree> <<file> (a target that can fail) poisons P -- the reset asks" \
    "P=\"$FORCE_SUBST_WT\" <\"$FORCE_SUBST_WT/in.txt\"; $own_reset" "$FORCE_SUBST_REPO"
assert_ask "#16941 (redir): P=<worktree> </dev/null 2<<file> (one target that can fail) poisons P -- the reset asks" \
    "P=\"$FORCE_SUBST_WT\" </dev/null 2<\"$FORCE_SUBST_WT/in.txt\"; $own_reset" "$FORCE_SUBST_REPO"
assert_ask "#16941 (redir): P=<main>; P=<worktree> <<file> poisons P (zsh keeps <main> on failure) -- the reset asks" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" <\"$FORCE_SUBST_WT/in.txt\"; $own_reset" "$FORCE_SUBST_REPO"
assert_ask "#16941 (redir): export P=<worktree> <<file> poisons P (a failed redirection stops export) -- the reset asks" \
    "export P=\"$FORCE_SUBST_WT\" <\"$FORCE_SUBST_WT/in.txt\"; $own_reset" "$FORCE_SUBST_REPO"
# A substitution in the redirection target runs. Bash expands it after the
# assignment and zsh before it, so it is judged under both bindings. (An
# input redirection: an output target this guard cannot resolve is denied
# by the write scan first, which would hide the force-op verdict.) With the
# old binding alone the first row would allow.
assert_ask "#16941 (redir): P=<worktree>; P=<main> <\"\$(reset via \$P)\" asks (bash order: the new binding)" \
    "P=\"$FORCE_SUBST_WT\"; P=\"$FORCE_SUBST_REPO\" <\"\$($own_reset)\"" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (redir): P=<main>; P=<worktree> <\"\$(reset via \$P)\" asks (zsh order: the old binding)" \
    "P=\"$FORCE_SUBST_REPO\"; P=\"$FORCE_SUBST_WT\" <\"\$($own_reset)\"" \
    "targets protected branch" "$FORCE_SUBST_WT"

# A git behind other words in a body (#16941 review). Before #16941 the
# assignment-word cut ended `X=$(command git ...` after one body word and the
# rest asked as a `git` segment; scanning the body as its own command must not
# turn that into an allow (the bare prefixed forms are #16970, deferred to the
# Rust guard). A bare prefix word is dropped and the op judged as usual.
assert_ask_reason_matches "#16941 (prefix): X=\$(command git -C <main> reset --hard HEAD) asks" \
    "X=\$(command git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (prefix): X=\$(env git -C <main> push --force origin HEAD) asks" \
    "X=\$(env git -C \"$FORCE_SUBST_REPO\" push --force origin HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (prefix): X=\$(<backslash>command git -C <main> reset --hard HEAD) asks (escaped prefix word)" \
    "X=\$(\\command git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (prefix): X=\$(if git -C <main> reset --hard HEAD; then :; fi) asks" \
    "X=\$(if git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD; then :; fi)" "targets protected branch" "$FORCE_SUBST_WT"
assert_ask_reason_matches "#16941 (prefix): X=\$({ git -C <main> reset --hard HEAD; }) asks" \
    "X=\$({ git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD; })" "targets protected branch" "$FORCE_SUBST_WT"
# Launcher options or operands, or a word the scan does not know: unresolved.
assert_ask "#16941 (prefix): X=\$(timeout 5 git -C <main> reset --hard HEAD) asks" \
    "X=\$(timeout 5 git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "$FORCE_SUBST_WT"
assert_ask "#16941 (prefix): X=\$(env A=1 git -C <main> reset --hard HEAD) asks" \
    "X=\$(env A=1 git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "$FORCE_SUBST_WT"
assert_ask "#16941 (prefix): X=\$(eval git -C <main> reset --hard HEAD) asks" \
    "X=\$(eval git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)" "$FORCE_SUBST_WT"
# Controls: own branch behind a prefix still allows; quoted text and a
# non-force git behind a prefix are not force ops.
assert_allow "#16941 (prefix): X=\$(command git -C <worktree> reset --hard <own branch>) allows" \
    "X=\$(command git -C \"$FORCE_SUBST_WT\" reset --hard origin/feature/issue-1)" "$FORCE_SUBST_WT"
assert_allow "#16941 (prefix): X=\$(echo \"use git reset --hard HEAD\") allows (quoted text)" \
    "X=\$(echo \"use git reset --hard HEAD\")" "$FORCE_SUBST_WT"
assert_allow "#16941 (prefix): X=\$(env git -C <main> log --oneline -1) allows (not a force op)" \
    "X=\$(env git -C \"$FORCE_SUBST_REPO\" log --oneline -1)" "$FORCE_SUBST_WT"

# The first substitution is harmless data for the scan. The scanner must
# locate the actual body after joined lines and both short and long operators.
assert_ask_reason_matches "body positions survive continuations and an identical projected spelling" \
    "P=\"$FORCE_SUBST_REPO\" && echo '\$(x)' \\
continued; X=\$($dry_push)" "targets protected branch" "$FORCE_SUBST_WT"
nested_push="$dry_push"
for ((level = 0; level < 8; level++)); do nested_push="echo \"\$($nested_push)\""; done
assert_ask_reason_matches "a body at the scan depth limit is visited" \
    "P=\"$FORCE_SUBST_REPO\"; $nested_push" "targets protected branch" "$FORCE_SUBST_WT"

# Inert text: single quotes, a backslash-escaped `\$(`, ANSI-C quoting and a
# quoted-delimiter heredoc body are data the shell never runs.
assert_allow "#16941 (inert): X='\$(git -C <main> reset --hard HEAD)' (single-quoted) still allows" \
    "X='\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)'" "$FORCE_SUBST_WT"
assert_allow "#16941 (inert): X=\"\\\$(git -C <main> reset --hard HEAD)\" (escaped) still allows" \
    "X=\"\\\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)\"" "$FORCE_SUBST_WT"
assert_allow "#16941 (inert): X=\$'\$(git -C <main> reset --hard HEAD)' (ANSI-C quoted) still allows" \
    "X=\$'\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)'" "$FORCE_SUBST_WT"
assert_allow "#16941 (inert): a force op in a quoted-delimiter heredoc body still allows" \
    "cat <<'EOF'
X=\$(git -C \"$FORCE_SUBST_REPO\" reset --hard HEAD)
EOF" "$FORCE_SUBST_WT"

rm -rf "$FORCE_SUBST_REPO"

# ---- #6077: guard-decision telemetry audit — reproduce the EXACT real-world ----
# ---- command shapes cited as suspected false positives, against CURRENT    ----
# ---- code.                                                                 ----
#
# Investigation finding: every cited sample already resolves correctly on
# current `defaults/hooks/guard-destructive-generic.sh` — the underlying bug
# was real, but was already fixed by #5156 (cd-prefix tracking), #5315 (tilde/
# $HOME expansion), #5372 (quoted cd-argument classification), and #5772 (the
# detached-HEAD reset-recovery exemption), all merged 2026-08-04 or earlier.
# The `.loom/logs/guard-decisions.log` samples #6077 cites are dated
# 2026-08-02 through 2026-08-03 — BEFORE the #5156 fix landed (2026-08-04) —
# so the telemetry was already stale by the time this issue was filed. No
# production code change is made here; these fixtures lock in the
# already-correct behavior against regressions and cover shapes (trailing
# pipes/chained commands, a raw-SHA reset target, a `pr-N`-style detached
# worktree) not previously exercised verbatim.
FORCE_6077_REPO=$(mktemp -d 2>/dev/null)
FORCE_6077_REPO=$(cd "$FORCE_6077_REPO" && pwd -P)
git -C "$FORCE_6077_REPO" init -q >/dev/null 2>&1
mkdir -p "$FORCE_6077_REPO/.loom"
printf '%s' '{"guards":{"forceScope":"protected"}}' > "$FORCE_6077_REPO/.loom/config.json"
git -C "$FORCE_6077_REPO" add .loom/config.json >/dev/null 2>&1
git -C "$FORCE_6077_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q -m init >/dev/null 2>&1
git -C "$FORCE_6077_REPO" -c user.email=loom@test -c user.name=loom \
    commit -q --allow-empty -m second >/dev/null 2>&1
FORCE_6077_SHA=$(git -C "$FORCE_6077_REPO" rev-parse HEAD)
mkdir -p "$FORCE_6077_REPO/.loom/worktrees"
git -C "$FORCE_6077_REPO" worktree add -q "$FORCE_6077_REPO/.loom/worktrees/issue-3950" \
    -b feature/issue-3950 >/dev/null 2>&1
git -C "$FORCE_6077_REPO" worktree add -q "$FORCE_6077_REPO/.loom/worktrees/issue-4028" \
    -b feature/issue-4028 >/dev/null 2>&1
git -C "$FORCE_6077_REPO" worktree add -q "$FORCE_6077_REPO/.loom/worktrees/pr-5042" \
    -b pr-5042-review >/dev/null 2>&1
git -C "$FORCE_6077_REPO/.loom/worktrees/pr-5042" checkout -q --detach >/dev/null 2>&1

# (1) worktree-scoped `git reset --hard <own-remote-branch>`, piped/chained
# trailing commands (mirrors the issue's `issue-5110` sample) -> allow.
assert_allow "#6077: cd into worktree then reset --hard own remote branch, piped to tail, allows" \
    "cd $FORCE_6077_REPO/.loom/worktrees/issue-3950 && git reset --hard origin/feature/issue-3950 2>&1 | tail -2" \
    "$FORCE_6077_REPO"
assert_allow "#6077: cd into worktree then reset --hard own remote branch with chained trailing commands allows" \
    "cd $FORCE_6077_REPO/.loom/worktrees/issue-3950 && git reset --hard origin/feature/issue-3950 && git log --oneline -2 && git status --short" \
    "$FORCE_6077_REPO"

# (2) worktree-scoped `git push --force-with-lease` (no refspec), piped/
# chained (mirrors the issue's `issue-3950`/`issue-4031` samples) -> allow.
assert_allow "#6077: cd into worktree then bare force-with-lease piped to tail allows" \
    "cd $FORCE_6077_REPO/.loom/worktrees/issue-3950 && git push --force-with-lease 2>&1 | tail -20" \
    "$FORCE_6077_REPO"
assert_allow "#6077: cd into worktree then bare force-with-lease with trailing stderr redirect allows" \
    "cd $FORCE_6077_REPO/.loom/worktrees/issue-3950 && git push --force-with-lease 2>&1" \
    "$FORCE_6077_REPO"

# A raw-SHA reset target (not an origin/<branch> refspec) on a worktree's own
# checked-out (non-detached) branch resolves via the CHECKED-OUT branch
# identity, not the reset-target literal -- allows regardless of target shape
# (mirrors the issue's `issue-4028` sample: `git reset --hard 26dfb265`).
assert_allow "#6077: cd into worktree then reset --hard to a raw SHA on own (non-detached) branch allows" \
    "cd $FORCE_6077_REPO/.loom/worktrees/issue-4028 && git reset --hard $FORCE_6077_SHA" \
    "$FORCE_6077_REPO"

# (3) A `pr-N`-style REVIEW worktree that is genuinely on a detached HEAD, force
# op targets a raw SHA (not a recognized origin/main|master|<default>|HEAD
# recovery literal), with chained trailing commands (mirrors the issue's
# `pr-5042` anomaly) -- must take the force-op:DETACHED path, never
# force-op:protected.
assert_ask_reason_matches "#6077: cd into a detached-HEAD pr-N worktree then reset --hard <raw sha> asks via force-op:detached, not force-op:protected" \
    "cd $FORCE_6077_REPO/.loom/worktrees/pr-5042 && git reset --hard $FORCE_6077_SHA --quiet && git status --short && git log --oneline -1" \
    "detached or unresolved branch" \
    "$FORCE_6077_REPO"

# Control: a force op that genuinely targets main/master/default -- even from
# a `cd`-prefixed worktree path -- must still ask force-op:protected. Never
# widen the fix into a bypass for a real protected-branch target.
assert_ask_reason_matches "#6077: cd back into the main (protected) root and reset --hard still asks via force-op:protected (no widening)" \
    "cd $FORCE_6077_REPO && git reset --hard HEAD~1" \
    "targets protected branch" \
    "$FORCE_6077_REPO/.loom/worktrees/issue-3950"

rm -rf "$FORCE_6077_REPO"

# Clean up force-scope temp repos.
for _force_dir in "$FORCE_ALL_REPO" "$FORCE_PROT_DEFAULT" "$FORCE_PROT_FEATURE" \
    "$FORCE_PROT_DETACHED" "$FORCE_OFF_REPO" "$FORCE_BAD_REPO" "$FORCE_BOGUS_REPO"; do
    [[ -n "$_force_dir" && "$_force_dir" != "/" && -d "$_force_dir/.loom" ]] && rm -rf "$_force_dir"
done

echo ""

# =========================================================================

print_summary
