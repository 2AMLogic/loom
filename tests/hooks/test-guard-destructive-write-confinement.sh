#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — write confinement.
#
# One slice of the former monolithic tests/hooks/test-guard-destructive.sh,
# split per #7741. Shared fixtures, assertions and catastrophic-phrase payloads
# live in tests/hooks/lib/guard-destructive-harness.sh.
#
# Usage: ./tests/hooks/test-guard-destructive-write-confinement.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Bash-tool write confinement (guards.worktreeIsolation / LOOM_GUARD_WORKTREE_ISOLATION, #4178) ---${NC}"
# =========================================================================
#
# guard-worktree-paths.sh confines Edit/Write tool calls to a builder's issue
# worktree, but the Bash tool had no equivalent -- `>`/`>>` redirection, `tee`,
# `sed -i`, `cp`/`mv` all write files without going through Edit/Write. Sweep
# #4063 used exactly this escape to edit live guard hooks in the main checkout
# while its own worktree stayed clean (see issue #4178's root-cause writeup:
# the guard denied 10x on the Edit/Write path, then the escaped edits landed
# in the silent window that followed via a Bash write instead).
#
# Fixture: an isolated throwaway git repo (its own REPO_ROOT / MAIN_ROOT, so
# these tests never touch the real Loom checkout) with a managed worktree at
# <repo>/.loom/worktrees/issue-1 (the `.loom-managed` sentinel worktree.sh
# writes at every worktree root).

# Create a throwaway git repo with a fixture managed worktree
# (<repo>/.loom/worktrees/issue-1/.loom-managed) and an optional
# .loom/config.json. Echoes the repo path.

# Create a throwaway git repo with a REAL linked git worktree (via `git
# worktree add`) at <repo>/.loom/worktrees/issue-1, carrying a `.loom-managed`
# sentinel. Unlike make_wt_repo (a plain subdirectory), a linked worktree
# exercises the show-toplevel vs. git-common-dir divergence: from inside the
# worktree, `git rev-parse --show-toplevel` returns the *worktree* root while
# `--git-common-dir/..` returns the *main* checkout. Echoes the repo path.

WT_REPO=$(make_wt_repo)
WT_DIR="$WT_REPO/.loom/worktrees/issue-1"

assert_deny "write-confinement: echo > main-checkout path denies" \
    "echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny "write-confinement: echo >> (append) main-checkout path denies" \
    "echo x >> $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny "write-confinement: tee main-checkout path denies" \
    "echo x | tee $WT_REPO/f" "$WT_REPO"
assert_deny "write-confinement: sed -i on main-checkout path denies" \
    "sed -i 's/a/b/' $WT_REPO/f" "$WT_REPO"
assert_deny "write-confinement: cp destination in main checkout denies" \
    "cp /tmp/a.sh $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny "write-confinement: mv destination in main checkout denies" \
    "mv /tmp/a.sh $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny "write-confinement: heredoc cat > main-checkout path denies" \
    "cat > $WT_REPO/defaults/hooks/f.sh <<EOF
hello
EOF" "$WT_REPO"
assert_deny "write-confinement: relative target + cwd at main root denies" \
    "echo x > defaults/hooks/f.sh" "$WT_REPO"

# --- #6110: the deny message must point at the sanctioned escape hatch, and
# steer toward the RELIABLE .loom/config.json route rather than an inline env
# prefix (which does not reach this hook -- it runs as a separate process and
# reads its own env, the same trap as LOOM_GUARD_STASH_SCOPE).
assert_deny_reason_matches "write-confinement (#6110): deny reason names the guards.worktreeIsolation escape hatch" \
    "echo x > $WT_REPO/defaults/hooks/f.sh" \
    'guards\.worktreeIsolation:false in \.loom/config\.json' "$WT_REPO"
assert_deny_reason_matches "write-confinement (#6110): deny reason warns the inline LOOM_GUARD_WORKTREE_ISOLATION=0 prefix does NOT work" \
    "echo x > $WT_REPO/defaults/hooks/f.sh" \
    'LOOM_GUARD_WORKTREE_ISOLATION=0.*does NOT work' "$WT_REPO"

assert_allow "write-confinement: echo > target inside the managed worktree allows" \
    "echo x > $WT_DIR/src/f.sh" "$WT_REPO"
assert_allow "write-confinement: tee target inside the managed worktree allows" \
    "echo x | tee $WT_DIR/src/f.sh" "$WT_REPO"
assert_allow "write-confinement: echo > target in /tmp allows" \
    "echo x > /tmp/loom-test-$$-f.sh" "$WT_REPO"
assert_allow "write-confinement: cd <worktree> && echo > relative target allows" \
    "cd $WT_DIR && echo x > f.sh" "$WT_REPO"

# --- #7415: a git worktree NESTED under the main checkout, created by a plain
# `git worktree add` (so carrying no `.loom-managed` sentinel), was
# indistinguishable from the main checkout: the sentinel walk-up found nothing
# and the main-root prefix test matched, so `cp`/`mv`/`tee`/redirection into a
# `<main>/.claude/worktrees/<name>` worktree -- a layout some repos document --
# was denied with a message pointing at `.loom/worktrees/issue-<N>`, which does
# not even exist for that workflow. git itself treats such a directory as a
# separate working tree sharing nothing with the main checkout's index or
# tracked files, so `git worktree list --porcelain` is now consulted and any
# registered worktree OTHER than the main one is treated as "not the main
# checkout". The main checkout stays denied -- that is what #4178 protects.

WT_NESTED_REPO=$(make_wt_repo_nested_unmanaged)
WT_NESTED_DIR="$WT_NESTED_REPO/.claude/worktrees/x"

assert_allow "write-confinement (#7415): cp into a registered-but-unmanaged worktree nested under the main checkout allows" \
    "cp /tmp/a.pdf $WT_NESTED_DIR/src/paper.pdf" "$WT_NESTED_DIR"
assert_allow "write-confinement (#7415): the reported repro -- relative cp destination from the nested worktree's own cwd -- allows" \
    "cp /tmp/ns.pdf src/paper.pdf" "$WT_NESTED_DIR"
assert_allow "write-confinement (#7415): cd <nested worktree> && cp relative destination allows (cwd at main root)" \
    "cd $WT_NESTED_DIR && cp /tmp/ns.pdf src/paper.pdf" "$WT_NESTED_REPO"
assert_allow "write-confinement (#7415): mv into the nested unmanaged worktree allows" \
    "mv /tmp/a.sh $WT_NESTED_DIR/src/f.sh" "$WT_NESTED_DIR"
assert_allow "write-confinement (#7415): echo > redirect into the nested unmanaged worktree allows" \
    "echo x > $WT_NESTED_DIR/src/f.txt" "$WT_NESTED_DIR"
assert_allow "write-confinement (#7415): tee into the nested unmanaged worktree allows" \
    "echo x | tee $WT_NESTED_DIR/src/f2.txt" "$WT_NESTED_DIR"

# ...and the widening must NOT leak into the main checkout itself, from either
# cwd, nor onto a plain directory that is not a registered worktree.
assert_deny "write-confinement (#7415): main-checkout write from the nested worktree's cwd still denies" \
    "cp /tmp/a.sh $WT_NESTED_REPO/defaults/hooks/f.sh" "$WT_NESTED_DIR"
assert_deny "write-confinement (#7415): main-checkout write from the main cwd still denies while a nested worktree is registered" \
    "echo x > $WT_NESTED_REPO/defaults/hooks/g.sh" "$WT_NESTED_REPO"
assert_deny "write-confinement (#7415): a plain directory under .claude/worktrees that is NOT a registered worktree still denies" \
    "cp /tmp/a.sh $WT_NESTED_REPO/.claude/worktrees/not-a-worktree/f.sh" "$WT_NESTED_REPO"
assert_deny "write-confinement (#7415): the nested worktree's PARENT directory (not itself a worktree) still denies" \
    "echo x > $WT_NESTED_REPO/.claude/worktrees/stray.txt" "$WT_NESTED_REPO"

rm -rf "$WT_NESTED_REPO"

# --- #7415 (env fast path): guard-worktree-paths.sh honors LOOM_WORKTREE_PATH
# as "this session is pinned to exactly this worktree" and allows any path
# under it; this block had no equivalent, so the SAME target could be accepted
# through Edit/Write and denied through cp/mv/tee/redirection. The allow half
# is now mirrored here. It is allow-only (this block never confined writes
# outside the repo at all), and a pin AT the main checkout root is ignored so
# one inherited env var cannot switch the whole #4178 confinement off.
WT_PIN_DIR="$WT_REPO/pinned-session"
mkdir -p "$WT_PIN_DIR"
assert_deny "write-confinement (#7415 control): write into a plain main-checkout dir denies with no pin" \
    "cp /tmp/a.sh $WT_PIN_DIR/f.sh" "$WT_REPO"
assert_allow_env "write-confinement (#7415): LOOM_WORKTREE_PATH pin allows a write under the pinned path (parity with guard-worktree-paths.sh)" \
    "LOOM_WORKTREE_PATH=$WT_PIN_DIR" "cp /tmp/a.sh $WT_PIN_DIR/f.sh" "$WT_REPO"
assert_deny_env "write-confinement (#7415): a LOOM_WORKTREE_PATH pin does not widen to the rest of the main checkout" \
    "LOOM_WORKTREE_PATH=$WT_PIN_DIR" "cp /tmp/a.sh $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny_env "write-confinement (#7415): a LOOM_WORKTREE_PATH pinned AT the main checkout root is ignored (cannot switch the guard off)" \
    "LOOM_WORKTREE_PATH=$WT_REPO" "cp /tmp/a.sh $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"

# --- #7415 (message): the deny hint must name the ACTUALLY configured worktree
# root rather than the hardcoded relative literal `.loom/worktrees/issue-<N>`,
# which is wrong for any repo that relocates its worktree root.
assert_deny_reason_matches "write-confinement (#7415): deny reason names the resolved worktree root, not a bare relative hint" \
    "echo x > $WT_REPO/defaults/hooks/f.sh" \
    "$(printf '%s' "$WT_REPO/.loom/worktrees/issue-<N>" | sed 's/[][\.*^$+?(){}|/]/\\&/g')" "$WT_REPO"

# --- #5232: a heredoc redirection operator/delimiter trailing a real tee/cp/mv
# (or sed -i) write target must never be misread as an ADDITIONAL write
# target. Unlike the #5226/#5181 tee-heredoc assertions above (which run
# against the default REPO_ROOT cwd and so only exercise this precondition
# when the ambient primary checkout happens to have a sibling managed
# worktree -- the normal but not guaranteed state of this repo's own primary
# clone), these use the hermetic make_wt_repo() fixture so the "a managed
# worktree exists elsewhere" precondition is deterministic in ANY checkout,
# including a fresh clone or CI runner with zero sibling worktrees. Before the
# #5232 fix, the phantom "<repo>/<<EOF" (or "<repo>/<<" + "<repo>/EOF" for the
# bare space-separated form) target resolved into $WT_REPO -- the protected
# main checkout -- and triggered a false DENY even though the real target
# (under /tmp, unprotected) was entirely fine on its own.
assert_allow "write-confinement (#5232): tee to /tmp with a trailing quoted heredoc delimiter <<'EOF' is not misread as a second write target" \
    "tee /tmp/loom-test-$$-report1.md <<'EOF'
some text
EOF
echo done" "$WT_REPO"
assert_allow "write-confinement (#5232): sudo tee to /tmp with a trailing quoted heredoc delimiter <<'EOF' is not misread as a second write target" \
    "sudo tee /tmp/loom-test-$$-report2.md <<'EOF'
some text
EOF
echo done" "$WT_REPO"
assert_allow "write-confinement (#5232): tee to /tmp with a bare space-separated '<< EOF' heredoc operator is not misread as two extra write targets" \
    "tee /tmp/loom-test-$$-report3.md << EOF
some text
EOF
echo done" "$WT_REPO"
assert_allow "write-confinement (#5232): cp with a trailing bare '<< EOF' heredoc operator+delimiter is not misread as the destination" \
    "cp /tmp/a.sh /tmp/loom-test-$$-copy.sh << EOF
irrelevant
EOF" "$WT_REPO"
assert_allow "write-confinement (#5232): sed -i on a /tmp path with a trailing <<EOF heredoc is not misread as an extra file operand" \
    "sed -i 's/a/b/' /tmp/loom-test-$$-sed.sh <<EOF
ignored
EOF" "$WT_REPO"
# The real-target-in-main-checkout DENY must still fire when a heredoc is
# ALSO present -- the exclusion must narrow false positives, not weaken the
# genuine confinement check.
assert_deny "write-confinement (#5232): tee into the main checkout with a trailing heredoc still denies (real target, not the heredoc token)" \
    "tee $WT_REPO/defaults/hooks/f2.sh <<'EOF'
some text
EOF
echo done" "$WT_REPO"

# --- #5232 (herestring half): a `<<<` HERESTRING is the same defect class as
# the heredoc forms above, but it fails one step later. `<<<` is excluded from
# the target list by the same operator test, so the OPERATOR itself no longer
# becomes a phantom target -- but a BARE `<<<` is followed by its content WORD
# (real data, e.g. `tee f <<< hello` / `tee f <<< "some text"`), and unless that
# word is consumed too it falls through and is misread as an extra write
# target, resolving into $WT_REPO exactly like the heredoc delimiter did.
# Consuming exactly ONE following word is shell-accurate: bash's herestring
# takes a single word, so in `tee f <<< some text` the `text` really IS a tee
# operand (and is deliberately still scanned as such below).
assert_allow "write-confinement (#5232): tee to /tmp with a bare '<<< word' herestring is not misread as a second write target" \
    "tee /tmp/loom-test-$$-hs1.md <<< hello" "$WT_REPO"
assert_allow "write-confinement (#5232): tee to /tmp with a bare '<<< \"quoted content\"' herestring is not misread as a second write target" \
    "tee /tmp/loom-test-$$-hs2.md <<< \"some text\"" "$WT_REPO"
assert_allow "write-confinement (#5232): tee to /tmp with an ATTACHED '<<<word' herestring is not misread as a second write target" \
    "tee /tmp/loom-test-$$-hs3.md <<<hello" "$WT_REPO"
assert_allow "write-confinement (#5232): cp with a trailing bare '<<< word' herestring is not misread as the destination" \
    "cp /tmp/a.sh /tmp/loom-test-$$-hs4.sh <<< hello" "$WT_REPO"
assert_allow "write-confinement (#5232): sed -i on a /tmp path with a trailing '<<< word' herestring is not misread as an extra file operand" \
    "sed -i 's/a/b/' /tmp/loom-test-$$-hs5.sh <<< hello" "$WT_REPO"
# The genuine confinement DENY must still fire with a herestring present, and
# consuming the herestring word must not swallow a REAL trailing operand.
assert_deny "write-confinement (#5232): tee into the main checkout with a trailing herestring still denies (real target, not the herestring word)" \
    "tee $WT_REPO/defaults/hooks/f3.sh <<< hello" "$WT_REPO"
assert_deny "write-confinement (#5232): a real tee operand AFTER a bare '<<< word' herestring is still scanned (only ONE word is consumed)" \
    "tee /tmp/loom-test-$$-hs6.md <<< hello $WT_REPO/defaults/hooks/f4.sh" "$WT_REPO"

# --- #5232 x #4914 composition: the heredoc/herestring exclusion above and
# main's same-command `$VAR` redirect resolution (#4914) touch the SAME three
# loops and were developed in parallel, so neither PR's suite covers them
# TOGETHER. These assertions pin the composed behavior: the exclusion must not
# shadow resolve_var() (a `$VAR` target that resolves INTO the main checkout
# must still DENY even when a heredoc/herestring shares the command), and
# resolve_var() must not resurrect the phantom target the exclusion removes (a
# `$VAR` target resolving to an unprotected path must now ALLOW -- pre-#5232 it
# false-DENIED on the heredoc token, not on the variable). Also pins that
# consuming the ONE herestring content word never swallows a real `$VAR`
# operand that follows it, and that #4914's cat-heredoc BODY exemption still
# holds with the new exclusion in place.
assert_deny "write-confinement (#5232 x #4914): \$VAR tee target resolving into the main checkout still denies with a trailing herestring" \
    "F=$WT_REPO/defaults/hooks/x1.sh; tee \$F <<< hello" "$WT_REPO"
assert_deny "write-confinement (#5232 x #4914): \$VAR tee target resolving into the main checkout still denies with a trailing heredoc" \
    "F=$WT_REPO/defaults/hooks/x2.sh; tee \$F <<EOF
text
EOF" "$WT_REPO"
assert_allow "write-confinement (#5232 x #4914): \$VAR tee target resolving to /tmp allows with a trailing herestring (phantom heredoc target gone)" \
    "F=/tmp/loom-test-$$-var1.sh; tee \$F <<< hello" "$WT_REPO"
assert_deny "write-confinement (#5232 x #4914): a \$VAR operand AFTER a bare '<<< word' herestring is still resolved and scanned" \
    "F=$WT_REPO/defaults/hooks/x3.sh; tee /tmp/loom-test-$$-var2.md <<< hello \$F" "$WT_REPO"
assert_allow "write-confinement (#5232 x #4914): a cat-heredoc BODY naming a main-checkout tee target stays exempt with the new exclusion in place" \
    "cat > /tmp/loom-test-$$-body.md <<'EOF'
tee $WT_REPO/defaults/hooks/x4.sh
EOF" "$WT_REPO"

# No managed worktree anywhere -> fail open (allow).
WT_REPO_NOWT=$(make_wt_repo)
rm -rf "$WT_REPO_NOWT/.loom/worktrees"
assert_allow "write-confinement: no managed worktree anywhere -> allow (fail-open)" \
    "echo x > $WT_REPO_NOWT/defaults/hooks/f.sh" "$WT_REPO_NOWT"

# Toggle opt-out: guards.worktreeIsolation:false / LOOM_GUARD_WORKTREE_ISOLATION=0.
WT_REPO_OFF=$(make_wt_repo '{"guards":{"worktreeIsolation":false}}')
assert_allow "write-confinement: guards.worktreeIsolation:false -> allow at main root" \
    "echo x > $WT_REPO_OFF/defaults/hooks/f.sh" "$WT_REPO_OFF"
assert_allow_env "write-confinement: LOOM_GUARD_WORKTREE_ISOLATION=0 -> allow at main root" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" "echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny_env "write-confinement: LOOM_GUARD_WORKTREE_ISOLATION=1 overrides config-off -> deny" \
    "LOOM_GUARD_WORKTREE_ISOLATION=1" "echo x > $WT_REPO_OFF/defaults/hooks/f.sh" "$WT_REPO_OFF"

# config_resolver migration (#4241): a `guards.worktreeIsolation:false` set
# ONLY in the .loom-project/project.json tier (no legacy .loom/config.json)
# must be honored the same as the legacy-tier test above -- proves
# worktree_isolation_guard_enabled() actually resolves through
# loom_config_get()/config-resolver.sh rather than reading .loom/config.json
# directly.
WT_REPO_PROJECT_OFF=$(make_wt_repo)
mkdir -p "$WT_REPO_PROJECT_OFF/.loom-project"
printf '%s' '{"guards":{"worktreeIsolation":false}}' > "$WT_REPO_PROJECT_OFF/.loom-project/project.json"
assert_allow "write-confinement: guards.worktreeIsolation:false in .loom-project/ tier only -> allow at main root" \
    "echo x > $WT_REPO_PROJECT_OFF/defaults/hooks/f.sh" "$WT_REPO_PROJECT_OFF"

# --- #6021: read-only-by-role `dist/` scratch carve-out ---
#
# A role with NO Write/Edit tool at all (e.g. Auditor, whose
# defaults/.claude/agents/loom-auditor.md `tools:` frontmatter grants only
# Read/Glob/Grep/Bash) has no issue worktree to redirect to and was never the
# threat this guard defends against (a Builder/Doctor bypassing Edit/Write
# confinement via Bash). LOOM_ROLE identifies the acting role (set by
# role_runner/daemon dispatch); the carve-out only fires for a role on the
# read-only allowlist AND only for the well-known, already-`.gitignore`d
# `dist/` scratch directory at the main-checkout root -- never anywhere else,
# and never for Builder/Doctor/an unset or unrecognized role.
assert_deny "write-confinement (#6021): cp into dist/ scratch path denies with no LOOM_ROLE set (unaffected by the carve-out)" \
    "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_allow_env "write-confinement (#6021): LOOM_ROLE=auditor allows cp into the well-known dist/ scratch path" \
    "LOOM_ROLE=auditor" "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_allow_env "write-confinement (#6021): LOOM_ROLE=AUDITOR (uppercase) allows cp into dist/ (case-insensitive role match)" \
    "LOOM_ROLE=AUDITOR" "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_allow_env "write-confinement (#6021): LOOM_ROLE=auditor allows a relative dist/ target when cwd is the main root" \
    "LOOM_ROLE=auditor" "cp /tmp/a.sh dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_deny_env "write-confinement (#6021): LOOM_ROLE=builder still denies dist/ scratch path (Builder unaffected — has Write/Edit)" \
    "LOOM_ROLE=builder" "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_deny_env "write-confinement (#6021): LOOM_ROLE=doctor still denies dist/ scratch path (Doctor unaffected — has Write/Edit)" \
    "LOOM_ROLE=doctor" "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_deny_env "write-confinement (#6021): LOOM_ROLE=sweep-lifecycle still denies dist/ scratch path (not on the read-only allowlist)" \
    "LOOM_ROLE=sweep-lifecycle" "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_deny_env "write-confinement (#6021): an unrecognized LOOM_ROLE value still denies dist/ scratch path (fails closed)" \
    "LOOM_ROLE=some-unknown-role" "cp /tmp/a.sh $WT_REPO/dist/loom-daemon-x86_64-unknown-linux-gnu" "$WT_REPO"
assert_deny_env "write-confinement (#6021): LOOM_ROLE=auditor still denies a NON-dist main-checkout path (scoped to dist/ only)" \
    "LOOM_ROLE=auditor" "cp /tmp/a.sh $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"

# False-positive guard: a `>` quoted inside a -m/--body value must NOT be
# read as a redirection target (COMMAND_ASK_SCAN redaction, mirrors #3679).
assert_allow "write-confinement: '>' inside a quoted -m value is not a target" \
    "git commit -m \"if (a > b) then something\"" "$WT_REPO"
# fd-dup (2>&1) is not a file write and must not manufacture a phantom target.
assert_allow "write-confinement: fd-dup 2>&1 is not treated as a file write" \
    "echo x 2>&1 | tee /tmp/loom-test-$$-log" "$WT_REPO"

# -------------------------------------------------------------------------
# Quote-aware `>` masking (#4245) -- mask_gt() in extract_write_targets().
#
# A `>` that is only DATA inside a quoted --body/--title/... value (e.g. prose
# describing the env > config > default precedence order) must never be
# misread as a shell redirection operator, no matter how many such quoted `>`
# characters the value contains. This is the exact false positive reported in
# #4245: `gh issue create --body "... env > config > default ..."` was denied
# as a "worktree-isolation bypass" even though `gh issue create` writes
# nothing to the filesystem.
assert_allow "write-confinement (#4245): gh issue create --body with a quoted '>' allows" \
    "gh issue create --title \"Test\" --label \"loom:triage\" --body \"a > b\"" "$WT_REPO"
assert_allow "write-confinement (#4245): multiple quoted '>' in one --body value allows" \
    "gh issue create --title \"Test\" --body \"... following the env > config > default precedence ...\"" "$WT_REPO"
assert_allow "write-confinement (#4245): quoted '>' inside a single-quoted value allows" \
    "echo 'a > b'" "$WT_REPO"

# Regression: a quote-aware mask must only NARROW detection, never widen it --
# a REAL (unquoted) redirection into the main checkout must still deny even
# when the same command also contains a quoted `>` elsewhere.
assert_deny "write-confinement (#4245): quoted '>' alongside a real unquoted '>' still denies" \
    "echo \"a > b\" > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny "write-confinement (#4245): bare '>' redirection still denies (regression)" \
    "echo x > $WT_REPO/defaults/hooks/g.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# Arithmetic/test-context comparison operators (#5515) -- mask_gt() in
# extract_write_targets() no longer misreads an unquoted `>`/`>=`/`<`/`<=`
# used as a comparison inside `(( ... ))` or `[[ ... ]]` as a redirection
# operator. Before the fix, `(( x > 0 ))` manufactured a phantom write target
# of the literal token following the bare `>` (e.g. "0"), and `(( x >= y ))`
# matched the ATTACHED-form redirection branch, stripped the leading `>`, and
# manufactured a phantom target of the literal "=" -- both resolving inside
# the main checkout cwd and false-DENYing a command that writes nothing. Both
# are the exact reproductions from the issue.
assert_allow "write-confinement (#5515): bare arithmetic '>' comparison is not a redirection (Example A shape)" \
    "if (( \${#MISSING[@]} > 0 )); then echo \"MISSING\"; else echo \"All present\"; fi" "$WT_REPO"
assert_allow "write-confinement (#5515): arithmetic '>=' comparison is not a redirection (Example B shape)" \
    "NOW_EPOCH=100
STALE_EPOCH=50
if (( NOW_EPOCH >= STALE_EPOCH )); then echo \"stale\"; fi" "$WT_REPO"
assert_allow "write-confinement (#5515): simple arithmetic '>' comparison allows" \
    "x=5; if (( x > 0 )); then echo hi; fi" "$WT_REPO"
assert_allow "write-confinement (#5515): arithmetic '<' and '<=' comparisons allow" \
    "x=5; y=10; if (( x < y )); then echo hi; fi; if (( x <= y )); then echo yo; fi" "$WT_REPO"
assert_allow "write-confinement (#5515): '[[ ... ]]' string comparison '>' allows" \
    "a=foo; b=bar; if [[ \"\$a\" > \"\$b\" ]]; then echo hi; fi" "$WT_REPO"
assert_allow "write-confinement (#5515): arithmetic expansion form \$(( x > 0 )) allows" \
    "x=5; echo \$(( x > 0 ))" "$WT_REPO"

# Narrows, never widens: a REAL unquoted redirection sharing the SAME
# segment as a closed arithmetic/test span must still be scanned and denied.
assert_deny "write-confinement (#5515): real '>' redirection AFTER a closed arithmetic span on the same line still denies" \
    "echo \$(( 1 > 0 )) > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_deny "write-confinement (#5515): real '>' redirection into the main checkout still denies alongside an arithmetic comparison elsewhere" \
    "x=5; if (( x > 0 )); then echo hi > $WT_REPO/defaults/hooks/g.sh; fi" "$WT_REPO"
assert_deny "write-confinement (#5515): bare '>' redirection (no arithmetic context at all) still denies (regression)" \
    "echo x > $WT_REPO/defaults/hooks/h.sh" "$WT_REPO"
assert_deny "write-confinement (#5515): tee into the main checkout still denies with an unrelated arithmetic comparison present" \
    "x=5; (( x > 0 )); echo x | tee $WT_REPO/f5515.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# Heredoc-body masking (#5000) -- extract_write_targets()/mask_gt() no longer
# misreads a `>` (or other write-idiom syntax) sitting on a heredoc BODY line
# as a real redirection target. Distinct from #4245 above: #4245 covers a `>`
# quoted on the SAME line as the opening quote; this covers a `>` several
# PHYSICAL LINES later, inside a heredoc-wrapped `--body "$(cat <<'EOF' ...
# EOF)"` value -- the idiom this repo's own conventions recommend for any
# multi-line/special-character --body/-m/--title/--notes/--comment value, and
# whose `$(` trips strip_literal_text()'s own command-substitution safety
# floor (#3679), so the raw multi-line text (never X-redacted) flows
# unmodified into extract_write_targets(). Distinct from #4881 (unexpanded
# $VAR redirect *targets*) -- this is misparsed heredoc-body *content*, not
# an unresolvable target.
#
# The literal confirmed repro from #5000 (a `>` several lines into a
# heredoc-wrapped --body value, with a real semicolon elsewhere in the same
# body line):
assert_allow "write-confinement (#5000): heredoc-wrapped --body with '>' in the body allows" \
    'gh issue comment 253 --repo 2AMLogic/klayout-tools --body "$(cat <<'"'"'EOF'"'"'
... observed >240s; later boots ~19s ...
EOF
)"' "$WT_REPO"

# The plain single-line form of the same prose (no heredoc) was already
# allowed pre-#5000 but was never covered by an explicitly named regression
# test -- add one now per the #5000 acceptance criteria.
assert_allow "write-confinement (#5000): plain single-line --body with '>240s' prose allows" \
    'gh issue comment 253 --repo 2AMLogic/klayout-tools --body "... observed >240s; later boots ~19s ..."' "$WT_REPO"

# Narrows, never widens: a REAL unquoted '>' target OUTSIDE the heredoc body
# (in the same multi-line command) must still deny -- proves the heredoc-body
# masking does not blanket-disable write-target detection for the rest of the
# command.
assert_deny "write-confinement (#5000): real unquoted '>' outside a heredoc body still denies" \
    'gh issue comment 253 --body "$(cat <<'"'"'EOF'"'"'
prose with >240s inside, harmless
EOF
)" && echo pwned > '"$WT_REPO"'/defaults/hooks/h.sh' "$WT_REPO"

# -------------------------------------------------------------------------
# Fail-open regression (#5087) -- mask_heredoc_bodies() must NEVER mask a
# heredoc body whose closing delimiter line does not actually exist in the
# buffer.
#
# The first cut of the #5000 fix flipped a sticky `inbody` flag the moment it
# saw the literal substring `<<` anywhere on a line, and only ever cleared it
# on a line that was exactly the bare delimiter. With no such line following,
# `inbody` never reset, so EVERYTHING from that (false) opener to the end of
# the command was replaced with inert placeholders -- including a genuine
# `>`/`tee`/`cp`/`mv` target on a later line, which then never reached
# qsplit()/mask_gt() and so could not be denied. That silently defeated the
# whole write-confinement guard (#4178) on ordinary multi-line Bash-tool
# input containing no heredoc at all.
#
# Both shapes below DENY on pre-#5000 `main` and must keep denying: masking is
# a NARROWING pass, so an unterminated/false opener has to mask nothing rather
# than swallow the rest of the command. These are the two confirmed repros
# from #5087; the three #5000 tests above all use a properly CLOSED
# `<<'EOF' ... EOF` block, which is exactly why none of them caught this.

# 1. A quoted string that merely CONTAINS `<<TOKEN` (no heredoc anywhere),
#    followed on the next line by a real out-of-worktree write.
assert_deny "write-confinement (#5087): quoted '<<TOKEN' then a real '>' write still denies" \
    "echo \"test <<TOKEN\"
echo \"malicious content\" > $WT_REPO/pwned.txt" "$WT_REPO"

# 2. An ordinary arithmetic bitshift (`1 << 3` -- zero heredoc intent),
#    followed on the next line by the same real write. Also pins the
#    opener-detection tightening: a BARE delimiter starting with a digit is a
#    shift operand, not a heredoc delimiter.
assert_deny "write-confinement (#5087): arithmetic '<<' bitshift then a real '>' write still denies" \
    "x=\$((1 << 3))
echo pwned > $WT_REPO/evil.txt" "$WT_REPO"

# Same fail-open shape reached through the other write idioms the masking pass
# feeds -- proves the fix is not `>`-specific.
assert_deny "write-confinement (#5087): unterminated heredoc opener then a real 'tee' still denies" \
    "cat <<UNTERMINATED
some body text that never closes
echo x | tee $WT_REPO/defaults/hooks/teed.sh" "$WT_REPO"
assert_deny "write-confinement (#5087): unterminated heredoc opener then a real 'cp' still denies" \
    "echo \"prose mentioning <<EOF in passing\"
cp /tmp/a.sh $WT_REPO/defaults/hooks/copied.sh" "$WT_REPO"

# A `<<<` herestring is not a heredoc opener either, so a later real write
# must still be seen.
assert_deny "write-confinement (#5087): '<<<' herestring then a real '>' write still denies" \
    "cat <<<\"some string\"
echo pwned > $WT_REPO/defaults/hooks/hs.sh" "$WT_REPO"

# Narrows-not-widens, the other direction: the #5000 false positive must stay
# fixed even when an unterminated/false opener appears EARLIER in the same
# command -- a rejected candidate opener must not prevent a genuinely CLOSED
# heredoc later in the buffer from being masked.
assert_allow "write-confinement (#5087): false opener before a CLOSED heredoc body with '>' still allows" \
    'echo "mentions <<NOPE in prose"
gh issue comment 253 --body "$(cat <<'"'"'EOF'"'"'
... observed >240s; later boots ~19s ...
EOF
)"' "$WT_REPO"

# A quoted delimiter that starts with a digit IS unambiguous heredoc intent
# (unlike a bare `<< 3` shift operand), so a properly closed `<<'3'` block
# still gets its body masked.
assert_allow "write-confinement (#5087): quoted digit delimiter <<'3' masks a closed body" \
    'gh issue comment 253 --body "$(cat <<'"'"'3'"'"'
... observed >240s in the body ...
3
)"' "$WT_REPO"

# -------------------------------------------------------------------------
# Regression (#4210): CWD is the builder's own LINKED worktree, and the write
# targets the MAIN checkout by absolute path (or via `cd $MAIN`). This is the
# canonical builder setup (`cd .loom/worktrees/issue-N`). The guard must key
# its "inside the main checkout" test on the true main root
# (--git-common-dir/..), NOT on `git rev-parse --show-toplevel` (which returns
# the worktree root from a linked worktree) — otherwise a main-checkout write
# from a worktree CWD slips through as ALLOW, leaving the headline #4178
# protection open in exactly the configuration it is meant to cover.
WT_REPO_LINKED=$(make_wt_repo_linked)
WT_LINKED_DIR="$WT_REPO_LINKED/.loom/worktrees/issue-1"
assert_deny "write-confinement: CWD=linked worktree, abs main-checkout write denies (#4210)" \
    "echo x > $WT_REPO_LINKED/defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement: CWD=linked worktree, cd \$MAIN && relative main write denies (#4210)" \
    "cd $WT_REPO_LINKED && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement: CWD=linked worktree, sed -i on abs main-checkout path denies (#4210)" \
    "sed -i 's/a/b/' $WT_REPO_LINKED/defaults/hooks/f.sh" "$WT_LINKED_DIR"
# Sibling-allow checks from the same worktree CWD: writing inside the worktree
# and to /tmp must still be permitted (no over-blocking from the new main root).
assert_allow "write-confinement: CWD=linked worktree, write inside the worktree allows (#4210)" \
    "echo x > $WT_LINKED_DIR/src/f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement: CWD=linked worktree, write to /tmp allows (#4210)" \
    "echo x > /tmp/loom-test-$$-linked.sh" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# Unresolvable `$…` write targets fail CLOSED from a LINKED-WORKTREE cwd
# (#4921).
#
# extract_write_targets() emits a target it cannot resolve as the RAW token
# (`$A/evil`), which the resolution then cwd-prefixes as if it were a relative
# path. From a MAIN-CHECKOUT cwd that fabricated path landed inside the main
# checkout, so the containment test denied it and the "unresolvable -> fail
# closed" backstop appeared to hold. From a LINKED-WORKTREE cwd — the
# canonical builder setup, and the only mode #4178 actually protects — the
# very same fabricated path walked straight back up into the acting worktree's
# own `.loom-managed` sentinel and was ALLOWED before the main-root
# containment test ever ran, whatever the variable would expand to at runtime.
#
# Every fixture below therefore uses cwd == WT_LINKED_DIR (a genuine `git
# worktree add` linked worktree), which is exactly what the pre-#4921 suite
# never exercised for these shapes — all of its `$`-target coverage ran with
# cwd == the main checkout, where the bug is invisible.
UNRESOLVED_MAIN_TARGET="$WT_REPO_LINKED/defaults/hooks"

# Headline repro: a variable that is never assigned anywhere in the command.
assert_deny "write-confinement (#4921): CWD=linked worktree, unresolvable \$VAR target denies" \
    "echo x > \$SNEAK_NOT_ASSIGNED_ANYWHERE/evil" "$WT_LINKED_DIR"
# #6110: the unresolved-var deny (a distinct call site from the plain
# main-checkout deny above) must ALSO name the escape hatch.
assert_deny_reason_matches "write-confinement (#4921 x #6110): unresolvable \$VAR deny reason names the guards.worktreeIsolation escape hatch" \
    "echo x > \$SNEAK_NOT_ASSIGNED_ANYWHERE/evil" \
    'guards\.worktreeIsolation:false in \.loom/config\.json' "$WT_LINKED_DIR"
# Same-command CONFLICTING assignment (the shape #4914's record_assign()
# poisons to unresolvable on purpose) must reach the same fail-closed answer.
assert_deny "write-confinement (#4921): CWD=linked worktree, conflicting same-command assignment denies" \
    "A=/tmp/outside
A=$UNRESOLVED_MAIN_TARGET
echo x > \$A/evil" "$WT_LINKED_DIR"
# Shape variants: a leading `./`, surrounding quotes, or `${}` braces must not
# buy an allow the bare form does not get.
assert_deny "write-confinement (#4921): CWD=linked worktree, './\$VAR/…' target denies" \
    "echo x > ./\$SNEAK/evil" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4921): CWD=linked worktree, double-quoted \"\$VAR\"/… target denies" \
    "echo x > \"\$SNEAK\"/evil" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4921): CWD=linked worktree, \${BRACED} target denies" \
    "echo x > \${SNEAK}/evil" "$WT_LINKED_DIR"
# A bare `$VAR` with no path separator at all: the variable may itself hold an
# absolute path into the main checkout, so the root is unknown -> fail closed.
assert_deny "write-confinement (#4921): CWD=linked worktree, bare '\$VAR' target (no slash) denies" \
    "cat > \$DEST" "$WT_LINKED_DIR"
# `$(...)` command substitution is unresolvable in the same way.
assert_deny "write-confinement (#4921): CWD=linked worktree, \$(...) command-substitution target denies" \
    "cat > \$(mktemp)" "$WT_LINKED_DIR"
# Every write idiom, not just `>` redirection.
assert_deny "write-confinement (#4921): CWD=linked worktree, tee with an unresolvable \$VAR denies" \
    "echo x | tee \$OUT/f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4921): CWD=linked worktree, cp destination \$VAR denies" \
    "cp /tmp/a.sh \$DEST" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4921): CWD=linked worktree, sed -i on an unresolvable \$VAR denies" \
    "sed -i 's/a/b/' \$DEST" "$WT_LINKED_DIR"
# The unexpanded `$` can arrive through the CWD channel instead of the target
# (`cd $A` threads an unresolved curcwd into extract_write_targets()).
assert_deny "write-confinement (#4921): CWD=linked worktree, 'cd \$VAR && relative write' denies" \
    "cd \$A && echo y > f.sh" "$WT_LINKED_DIR"
# An absolute prefix INSIDE the worktree plus an unknown directory component:
# the variable can hold `../..`, so the sentinel walk-up proves nothing.
assert_deny "write-confinement (#4921): CWD=linked worktree, worktree-absolute path with a \$VAR directory component denies" \
    "echo x > $WT_LINKED_DIR/\$X/f.sh" "$WT_LINKED_DIR"
# `/$A/evil` looks absolute but its FIRST component is the variable, so there
# is no known prefix to judge — the runtime value picks the top-level
# directory, the main checkout's own included.
assert_deny "write-confinement (#4921): CWD=linked worktree, '/\$VAR/…' (variable as first component) denies" \
    "echo x > /\$SNEAK/evil" "$WT_LINKED_DIR"
# `/$A` with NO further slash is the same shape — a shell variable's value can
# contain `/`, so "the final component" is a fiction when that component is
# everything below the root.
assert_deny "write-confinement (#4921): CWD=linked worktree, '/\$VAR' (whole path below root is the variable) denies" \
    "echo x > /\$SNEAK" "$WT_LINKED_DIR"
# A `..` traversal inside the KNOWN prefix must be normalized before the
# prefix is judged, or `/tmp/../\$A/evil` hands the test a prefix (`/tmp`) that
# is not where the write actually starts — it collapses to `/`, i.e. the first
# real component is the variable again.
assert_deny "write-confinement (#4921): CWD=linked worktree, known prefix that collapses to '/' via '..' denies" \
    "echo x > /tmp/../\$SNEAK/evil" "$WT_LINKED_DIR"

# --- No new false positives (all from the same linked-worktree cwd) ---
# A `$` only in the FINAL path component leaves the directory fully known and
# genuinely cwd-relative -> the ordinary worktree/main-root logic still applies.
assert_allow "write-confinement (#4921): CWD=linked worktree, \$VAR only in the filename allows" \
    "echo x > out-\$STAMP.log" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4921): CWD=linked worktree, known worktree subdir + \$VAR filename allows" \
    "echo x > src/\$f.txt" "$WT_LINKED_DIR"
# A known prefix OUTSIDE the protected area (e.g. /tmp) protects nothing.
assert_allow "write-confinement (#4921): CWD=linked worktree, /tmp prefix with a \$VAR directory component allows" \
    "echo x > /tmp/loom-test-\$STAMP/f.log" "$WT_LINKED_DIR"
# A `$` a real shell would NEVER expand is literal data, not an unknown path:
# single-quoted and backslash-escaped forms keep their existing treatment
# (mirrors the quoted-tilde rule of #4382).
assert_allow "write-confinement (#4921): CWD=linked worktree, single-quoted '\$A/…' is literal (shell never expands it) and allows" \
    "echo x > '\$A/evil'" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4921): CWD=linked worktree, backslash-escaped \\\$A/… is literal and allows" \
    "echo x > \\\$A/evil" "$WT_LINKED_DIR"
# The filename-only exemption must NOT become a hole into the main checkout:
# the directory is fully known there, so the ordinary containment test still
# runs and still denies.
assert_deny "write-confinement (#4921): CWD=linked worktree, \$VAR filename under a MAIN-checkout dir still denies" \
    "echo x > $UNRESOLVED_MAIN_TARGET/out-\$STAMP.log" "$WT_LINKED_DIR"
# A `$` that is only quoted DATA in a message argument (never a write target)
# must not manufacture a deny — the quote-aware `>` scan of #4245/#4289 and the
# literal-text redaction still decide that, unchanged.
assert_allow "write-confinement (#4921): CWD=linked worktree, quoted '>' and '\$' inside a commit message allows" \
    "git commit -m \"price > \$5 total\"" "$WT_LINKED_DIR"
# Regression: ordinary in-worktree and /tmp writes are untouched.
assert_allow "write-confinement (#4921): CWD=linked worktree, plain in-worktree write still allows" \
    "echo x > $WT_LINKED_DIR/src/plain.sh" "$WT_LINKED_DIR"

# The pre-existing MAIN-checkout-cwd behaviour for the same command must not
# change (it was already fail-closed there -- #4921 makes the two cwds agree,
# it does not relax either one).
assert_deny "write-confinement (#4921): CWD=main checkout, unresolvable \$VAR target still denies" \
    "echo x > \$SNEAK_NOT_ASSIGNED_ANYWHERE/evil" "$WT_REPO_LINKED"

# Fail-open contract: with no managed worktree anywhere, an unresolvable
# target is allowed exactly like every other write in that repo.
assert_allow "write-confinement (#4921): no managed worktree anywhere -> unresolvable \$VAR allows (fail-open)" \
    "echo x > \$SNEAK/evil" "$WT_REPO_NOWT"
# And the category toggle still switches the whole check off.
assert_allow_env "write-confinement (#4921): LOOM_GUARD_WORKTREE_ISOLATION=0 -> unresolvable \$VAR allows" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" "echo x > \$SNEAK/evil" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# Tilde expansion for write targets (#4382, same fix family as #4245/#4289's
# quote-aware `>` scanning). Reported incident: `cp <built-binary>
# ~/.local/bin/loom-daemon` from a main-checkout cwd was denied because the
# raw `~/.local/bin/loom-daemon` token was resolved as REPO-relative -- the
# real shell expands the leading `~` to $HOME first, landing the write far
# outside the checkout entirely.
#
# HOME_FIXTURE_OUTSIDE is a throwaway dir with no relation to WT_REPO, used to
# make the "expands outside the repo -> allow" cases deterministic regardless
# of the operator's real $HOME.
HOME_FIXTURE_OUTSIDE=$(mktemp -d)
CURRENT_UNIX_USER=$(id -un 2>/dev/null || whoami)

assert_allow_env "write-confinement (#4382): unquoted leading '~/' expands to \$HOME, landing outside the checkout allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cp /tmp/a.sh ~/.local/bin/loom-daemon" "$WT_REPO"
assert_allow_env "write-confinement (#4382): bare unquoted '~' (whole word) expands to \$HOME, outside the checkout allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cp /tmp/a.sh ~" "$WT_REPO"
assert_allow "write-confinement (#4382): unquoted '~user/' (current user) resolves via the passwd db, outside the checkout allows" \
    "cp /tmp/a.sh ~${CURRENT_UNIX_USER}/.local/bin/loom-daemon" "$WT_REPO"

# Expansion must not become a blanket allow -- if $HOME itself resolves inside
# the main checkout, the expanded (now-absolute) target still denies exactly
# like any other absolute main-checkout write. This also proves the guard
# expands using its OWN process $HOME (set once, before the command is ever
# parsed) rather than scanning the command text for a `HOME=...` token -- an
# inline `HOME=<repo> cmd ~/x` game in the analyzed command string cannot
# redefine what "$HOME" means to the guard, mirroring real bash: a same-line
# `VAR=value command` prefix only changes the CHILD command's environment, it
# never affects tilde expansion of that same command line (word expansion
# runs against the invoking shell's own $HOME, not the prefix assignment).
assert_deny_env "write-confinement (#4382): expanded '~/' landing INSIDE the main checkout still denies (no blanket ~ allow)" \
    "HOME=$WT_REPO" \
    "cp /tmp/a.sh ~/defaults/hooks/f.sh" "$WT_REPO"

# Quoted / escaped tildes are NOT expanded by a real shell -- must keep the
# existing literal repo-relative treatment (no regression).
assert_deny "write-confinement (#4382): single-quoted leading tilde stays literal (shell never expands it), still denies" \
    "cp /tmp/a.sh '~/defaults/hooks/f.sh'" "$WT_REPO"
assert_deny "write-confinement (#4382): backslash-escaped leading tilde stays literal (shell never expands it), still denies" \
    "cp /tmp/a.sh \~/defaults/hooks/f.sh" "$WT_REPO"

# A tilde that is not the FIRST character of the token is not an expansion
# position at all (e.g. `foo~/bar`) -- must stay untouched/literal.
assert_deny "write-confinement (#4382): non-leading tilde ('backup~/f.sh') is not an expansion case, still resolves repo-relative" \
    "cp /tmp/a.sh defaults/hooks/backup~/f.sh" "$WT_REPO"

# An unresolvable ~user (no matching account) is left untouched rather than
# guessed -- falls back to the existing (safe) repo-relative/deny treatment.
assert_deny "write-confinement (#4382): unresolvable '~nonexistentuser/' falls back to literal repo-relative path, still denies" \
    "cp /tmp/a.sh ~nonexistentloomuser999/defaults/hooks/f.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# Same-command $VAR/${VAR} resolution for write targets (#4881). Reported
# incident: `SCRATCH=/private/tmp/.../scratchpad` assigned on one line, then
# `gh pr view ... >> $SCRATCH/wave1-merged-files.txt` on the next, was denied
# as a worktree-isolation bypass -- the tokenizer treated the literal string
# "$SCRATCH/wave1-merged-files.txt" as a REPO-RELATIVE path (cwd-prefixed)
# instead of resolving it via the SCRATCH assignment two lines earlier, even
# though the real target resolves far outside the repo.
OUTSIDE_SCRATCH=$(mktemp -d)

assert_allow "write-confinement (#4881): \$VAR assigned earlier in the same command, redirect resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x >> \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): \${VAR} (braced) form resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x >> \${SCRATCH}/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): tee target resolved via same-command \$VAR outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x | tee \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): cp destination resolved via same-command \$VAR outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
cp /tmp/a.sh \$SCRATCH/out.txt" "$WT_REPO"

# The resolved target STILL denies when it lands inside the main checkout --
# variable resolution must only narrow the false positive, never weaken the
# #4178 protection.
assert_deny "write-confinement (#4881): \$VAR assigned earlier in the same command, redirect resolves INSIDE the repo -> still denies" \
    "SCRATCH=$WT_REPO
echo x >> \$SCRATCH/defaults/hooks/f.sh" "$WT_REPO"

# Other assignment SHAPES resolve too (#4914 review). Before this, only a
# segment that was EXACTLY one bare `NAME=value` populated the resolver, so
# every other (extremely common) assignment shape stayed unresolvable.
assert_allow "write-confinement (#4881): 'export'-prefixed assignment resolves outside the repo -> allow" \
    "export SCRATCH=$OUTSIDE_SCRATCH
echo x >> \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): 'readonly'-prefixed assignment resolves outside the repo -> allow" \
    "readonly SCRATCH=$OUTSIDE_SCRATCH
cp /tmp/a.sh \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): 'declare -x' assignment (keyword + flag) resolves outside the repo -> allow" \
    "declare -x SCRATCH=$OUTSIDE_SCRATCH
echo x >> \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): 'local' assignment inside a function body resolves outside the repo -> allow" \
    "f() {
  local SCRATCH=$OUTSIDE_SCRATCH
  cp /tmp/a.sh \$SCRATCH/out.txt
}" "$WT_REPO"
assert_allow "write-confinement (#4881): several assignments in one segment resolve outside the repo -> allow" \
    "A=1 SCRATCH=$OUTSIDE_SCRATCH
mv /tmp/a.sh \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4881): env-var prefix on the writing command itself resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
LC_ALL=C cp /tmp/a.sh \$SCRATCH/out.txt" "$WT_REPO"

# ...and each of those shapes STILL denies when the resolved value lands
# inside the main checkout -- widening the assignment scan must not weaken the
# #4178 protection for the shapes it newly understands.
assert_deny "write-confinement (#4881): 'export'-prefixed assignment resolving INSIDE the repo -> still denies" \
    "export SNEAK=$WT_REPO/defaults/hooks
echo pwned > \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4881): 'readonly'-prefixed assignment resolving INSIDE the repo -> still denies" \
    "readonly SNEAK=$WT_REPO/defaults/hooks
cp /tmp/a.sh \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4881): 'declare'-prefixed assignment resolving INSIDE the repo -> still denies" \
    "declare SNEAK=$WT_REPO/defaults/hooks
cp /tmp/a.sh \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4881): 'local' assignment in a function resolving INSIDE the repo -> still denies" \
    "f() {
  local SNEAK=$WT_REPO/defaults/hooks
  cp /tmp/a.sh \$SNEAK/evil.sh
}" "$WT_REPO"
assert_deny "write-confinement (#4881): multi-assignment segment resolving INSIDE the repo -> still denies" \
    "A=1 SNEAK=$WT_REPO/defaults/hooks
mv /tmp/a.sh \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4881): env-var prefix on the writing command itself, target INSIDE the repo -> still denies" \
    "SNEAK=$WT_REPO/defaults/hooks
LC_ALL=C cp /tmp/a.sh \$SNEAK/evil.sh" "$WT_REPO"
# An env-var prefix must not hide the command it prefixes from the scan at all.
assert_deny "write-confinement (#4881): env-var-prefixed cp to a literal in-repo path -> still denies" \
    "LC_ALL=C cp /tmp/a.sh $WT_REPO/defaults/hooks/evil.sh" "$WT_REPO"

# FAIL-CLOSED (#4914 review): an UNRESOLVABLE $VAR is NOT skipped. It keeps
# the pre-#4881 literal (repo-relative) treatment, so an unparsed assignment
# shape can never become a free worktree-isolation bypass. The narrow #4881
# fix only relaxes targets it can actually PROVE resolve outside the repo.
assert_deny "write-confinement (#4881): unresolvable \$VAR (no matching assignment) stays fail-closed -> denies" \
    "echo x >> \$NOSUCHVARFORLOOMTEST4881/out.txt" "$WT_REPO"
assert_deny "write-confinement (#4881): \$VAR whose value is itself an unresolved \$VAR (chained) stays fail-closed -> denies" \
    "SNEAK=\$SOMETHINGUNKNOWN4881/defaults/hooks
cp /tmp/a.sh \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4881): \$(...) command-substitution target stays fail-closed -> denies" \
    "cp /tmp/a.sh \$(echo defaults)/hooks/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4881): \${VAR:-default} (non-bare reference) stays fail-closed -> denies" \
    "cp /tmp/a.sh \${NOSUCHVAR4881:-defaults}/hooks/evil.sh" "$WT_REPO"
# An assignment appearing only AFTER the write must not resolve it backwards.
assert_deny "write-confinement (#4881): assignment AFTER the write does not resolve it retroactively -> denies" \
    "cp /tmp/a.sh \$LATER4881/evil.sh
LATER4881=$OUTSIDE_SCRATCH" "$WT_REPO"

# -------------------------------------------------------------------------
# #6444: DOUBLE-QUOTED reference to a same-command literal assignment
# (`"$VAR/path"`) must resolve exactly like the unquoted form above. qsplit()
# preserves quote characters verbatim in each token, so every one of the
# five write-target print sites inside extract_write_targets() previously
# called resolve_var() on the RAW, still-quoted token -- resolve_var()'s own
# `substr(tok, 1, 1) != "$"` guard saw a leading `"` (not `$`) and bailed out
# immediately, leaving an otherwise fully-known target unresolved and
# denying "worktree-write-confinement-unresolved-var" for the extremely
# common, safe double-quoted idiom. Covers all 5 call sites: bare `>`,
# attached `>file`, tee, sed -i, and cp/mv.
assert_allow "write-confinement (#6444): double-quoted \"\$VAR/path\" bare > redirect resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x > \"\$SCRATCH/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6444): double-quoted \"\$VAR/path\" attached >file redirect resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x >\"\$SCRATCH/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6444): double-quoted \"\$VAR/path\" tee target resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x | tee \"\$SCRATCH/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6444): double-quoted \"\$VAR/path\" cp destination resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
cp /tmp/a.sh \"\$SCRATCH/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6444): double-quoted \"\$VAR/path\" sed -i target resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
sed -i 's/a/b/' \"\$SCRATCH/out.txt\"" "$WT_REPO"

# The issue's own exact single-line repro shape: literal double-quoted
# assignment, double-quoted usage, all on one physical line (no newlines at
# all -- confirms this was never actually a multi-line-scoping bug).
assert_allow "write-confinement (#6444): single-line double-quoted-assignment + double-quoted-usage repro resolves outside the repo -> allow" \
    "VAR=\"$OUTSIDE_SCRATCH\"; echo hi > \"\$VAR/f.txt\"" "$WT_REPO"

# Still denies when the double-quoted resolved target lands INSIDE the main
# checkout -- quote-aware resolution must only narrow the false positive,
# never weaken the #4178 protection.
assert_deny "write-confinement (#6444): double-quoted \"\$VAR/path\" resolving INSIDE the repo -> still denies" \
    "SNEAK=$WT_REPO/defaults/hooks
echo pwned > \"\$SNEAK/evil.sh\"" "$WT_REPO"

# A literal SINGLE-quoted reference (a file whose name literally contains the
# characters '\$SCRATCH' -- the shell never expands a single-quoted `\$`)
# must stay UNAFFECTED: never substituted with varmap's value. The literal
# path here is cwd-relative and lands inside the repo, so it denies on ITS
# OWN literal-path semantics -- if this had been incorrectly substituted
# with SCRATCH's value it would instead ALLOW, which is the false-ALLOW
# regression this test guards against.
assert_deny "write-confinement (#6444): single-quoted '\$SCRATCH/f' is a shell literal, NOT substituted with varmap's value -> still denies on its own literal path" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo hi > '\$SCRATCH/f'" "$WT_REPO"

# A genuinely unresolvable double-quoted target still denies as unresolved --
# the fail-closed floor (#4921/#6172) is unaffected by quote-aware
# resolution.
assert_deny "write-confinement (#6444): double-quoted \$(mktemp -d) command-substitution target stays fail-closed -> denies" \
    "cp /tmp/a.sh \"\$(mktemp -d)/evil.sh\"" "$WT_REPO"
assert_deny "write-confinement (#6444): double-quoted unresolvable \$VAR (no matching assignment) stays fail-closed -> denies" \
    "echo x >> \"\$NOSUCHVARFORLOOMTEST6444/out.txt\"" "$WT_REPO"

# -------------------------------------------------------------------------
# #6940: a same-command literal assignment consumed by a redirect NESTED
# inside a `$(...)` command substitution. Reported by the Auditor's guard-
# decision telemetry review (#3898): ~19 of the 116
# `worktree-write-confinement-unresolved-var` denials on one host were the
# extremely common capture-stderr idiom
#
#     ERR_FILE=/tmp/champion_ci_err_6212.txt
#     out=$(gh pr checks "$PR" --json bucket 2>"$ERR_FILE")
#
# extract_write_targets() is a tokenizer with no notion of substitution
# nesting, so the redirect target reached resolve_var_q() as the token
# `"$ERR_FILE")` -- the ENCLOSING substitution's closing paren still glued on
# -- which missed both the double-quote-pair test (#6444) and resolve_var()'s
# leading-`$` test, denying a target the resolver had already recorded. The
# identical command WITHOUT the `$(...)` wrapper always resolved fine, which
# is what proved this a tokenization gap rather than a deliberate "a
# substitution is a fresh unresolvable scope" rule. strip_subst_close_parens()
# now peels only UNBALANCED trailing `)` characters before resolution.
assert_allow "write-confinement (#6940): literal \$VAR assignment used by a 2> redirect nested in \$(...) resolves outside the repo -> allow" \
    "ERR_FILE=$OUTSIDE_SCRATCH/champion_ci_err.txt
out=\$(gh pr checks 6212 --json bucket,name 2>\"\$ERR_FILE\")" "$WT_REPO"
assert_allow "write-confinement (#6940): the same nested-\$(...) shape written as a ';'-separated SINGLE line -> allow" \
    "ERR_FILE=$OUTSIDE_SCRATCH/champion_ci_err.txt; out=\$(gh pr checks 6212 2>\"\$ERR_FILE\")" "$WT_REPO"
assert_allow "write-confinement (#6940): UNQUOTED \$VAR redirect target nested in \$(...) (stray ')' stripped) -> allow" \
    "ERR_FILE=$OUTSIDE_SCRATCH
out=\$(gh pr checks 6212 2>\$ERR_FILE/err.txt)" "$WT_REPO"
assert_allow "write-confinement (#6940): SPACED bare '>' redirect target nested in \$(...) resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
out=\$(echo x > \"\$SCRATCH/out.txt\")" "$WT_REPO"
assert_allow "write-confinement (#6940): tee target inside a pipeline nested in \$(...) resolves outside the repo -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
out=\$(echo x | tee \"\$SCRATCH/out.txt\")" "$WT_REPO"
assert_allow "write-confinement (#6940): DOUBLY-nested \$( ... \$( ... 2>\"\$VAR\")) resolves outside the repo -> allow" \
    "ERR_FILE=$OUTSIDE_SCRATCH/err.txt
out=\$(printf '%s' \$(gh pr checks 6212 2>\"\$ERR_FILE\"))" "$WT_REPO"

# ...and every fail-closed guarantee is unchanged for the nested shape. Peeling
# an unbalanced trailing `)` can only ever SHORTEN a path within the same
# parent directory, so a target that resolved INSIDE the main checkout still
# does; and a target the resolver cannot prove is still refused, not guessed.
assert_deny "write-confinement (#6940): nested-\$(...) redirect whose \$VAR resolves INSIDE the repo -> still denies" \
    "SNEAK=$WT_REPO/defaults/hooks
out=\$(gh pr checks 6212 2>\"\$SNEAK/evil.sh\")" "$WT_REPO"
assert_deny "write-confinement (#6940): nested-\$(...) tee target resolving INSIDE the repo -> still denies" \
    "SNEAK=$WT_REPO/defaults/hooks
out=\$(echo pwned | tee \"\$SNEAK/evil.sh\")" "$WT_REPO"
assert_deny "write-confinement (#6940): CONFLICTING same-command reassignment + nested-\$(...) usage stays AMBIG -> denies" \
    "ERR_FILE=$OUTSIDE_SCRATCH/a
ERR_FILE=$OUTSIDE_SCRATCH/b
out=\$(gh pr checks 6212 2>\"\$ERR_FILE\")" "$WT_REPO"
assert_deny "write-confinement (#6940): dynamic \$(mktemp -d) target inside a nested-\$(...) redirect stays fail-closed -> denies" \
    "out=\$(gh pr checks 6212 2>\"\$(mktemp -d)/err.txt\")" "$WT_REPO"
# UPDATED BY #6949: this target used to fail closed here (record_assign()/
# resolve_var() cannot resolve a command-substitution RHS like `$(mktemp -d)`
# at all), but wt_write_mktemp_same_command_safe() (#6949) now proves TMPD
# is a same-command mktemp -d scratch dir regardless of the enclosing
# nested-$(...) redirect (strip_subst_close_parens()/resolve_var_q() still
# strip the stray trailing paren before the mktemp check runs) -- so this now
# correctly allows, matching the identical non-nested case elsewhere in the
# #6949 section below.
assert_allow "write-confinement (#6940/#6949): \$VAR whose value is itself \$(mktemp -d), used in a nested-\$(...) redirect -> allow" \
    "TMPD=\$(mktemp -d)
out=\$(gh pr checks 6212 2>\"\$TMPD/err.txt\")" "$WT_REPO"
assert_deny "write-confinement (#6940): unresolvable \$VAR (no matching assignment) in a nested-\$(...) redirect -> denies" \
    "out=\$(gh pr checks 6212 2>\"\$NOSUCHVARFORLOOMTEST6940/err.txt\")" "$WT_REPO"
# A BALANCED `$(...)` target is the token's OWN paren, never an enclosing
# substitution's -- it must stay untouched and unresolvable (the #6444
# fail-closed case above, restated here as the direct boundary of the #6940
# strip).
assert_deny "write-confinement (#6940): balanced \"\$(mktemp)\" target (no enclosing substitution) is not paren-stripped -> denies" \
    "echo x > \"\$(mktemp)\"" "$WT_REPO"

# -------------------------------------------------------------------------
# #6953: a DOUBLE-QUOTED RHS same-command assignment wrapping a `$(...)`
# command substitution (`NAME="$(cmd)"`) previously corrupted a LATER,
# unrelated write-target token instead of either resolving it or leaving it
# an intact, unresolved literal.
#
# Root cause #1 (assignment-word tokenization): the assignment-scanning loop
# matched a leading `NAME=value` word with the plain, whitespace-based
# `/^[A-Za-z_][A-Za-z0-9_]*=[^ \t]*([ \t]+|$)/` regex -- not quote-aware --
# so a quoted value containing an embedded space (`"$(mktemp -d)"`,
# `"$(echo /tmp/foo)"`, both from `cmd`'s own arguments) truncated the match
# mid-quote and fed record_assign() a mangled fragment (`tmp="$(mktemp`),
# poisoning varmap with an equally mangled value.
#
# Root cause #2 (qsplit() quote-state loss): qsplit()'s own "span carries a
# command substitution, keep separators ACTIVE" branch emitted only the
# OPENING quote character and fell through the main loop with no memory of
# being inside a quote, so the span's REAL, already-located closing quote
# was mistaken for a brand-new quote-open on the next iteration -- silently
# swallowing any live `;`/`&`/`|` separator between it and the NEXT quoted
# span in the buffer (e.g. a later `"$NAME/path"` write-target usage) into a
# bogus "inert" verbatim copy, corrupting the `;`-joined single-line form
# even once root cause #1 was fixed.
#
# Both defects are fixed together: match_assignword() tokenizes the
# assignment word quote-aware (fixing #1), and qsplit() now recurses on the
# already-located inner span instead of losing its closing-quote position
# (fixing #2). The correct behavior mirrors the existing "value chains to
# another unresolved $-reference" rule: `$(cmd)` is not a bare variable
# reference, so record_assign() stores a value that itself starts with `$`,
# and resolve_var() already refuses to guess through THAT -- the usage-line
# target token comes back completely unchanged (intact), not spliced.
#
# #6949 interaction: a same-command `NAME=$(mktemp -d)` assignment -- INCLUDING
# the double-quoted RHS form, since wt_write_mktemp_same_command_safe() lists
# `rhs == "\"$(mktemp -d)\""` as one of its exact-match safe shapes -- is
# proven-safe scratch-dir usage and ALLOWED by #6949. Once this PR's
# match_assignword()/qsplit() fix resolves `tmp` to the clean, intact
# `$(mktemp -d)` value instead of a corrupted fragment, #6949's own
# same-command mktemp check recognizes it and legitimately allows the write --
# so the two MKTEMP-valued cases below assert ALLOW, mirroring #6949's own
# unquoted-form coverage, while the two PLAIN-LITERAL cases (`$(echo
# /tmp/foo)`, which #6949 never treats as safe) still assert the INTACT deny
# reason.
assert_allow "write-confinement (#6953/#6949): mktemp-valued double-quoted-RHS \$(...) assignment, SEPARATE lines -> allow (proven-safe scratch dir per #6949)" \
    "tmp=\"\$(mktemp -d)\"
echo hi > \"\$tmp/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6953/#6949): mktemp-valued double-quoted-RHS \$(...) assignment, ';'-JOINED single line -> allow (proven-safe scratch dir per #6949)" \
    "tmp=\"\$(mktemp -d)\"; echo hi > \"\$tmp/out.txt\"" "$WT_REPO"
assert_deny_reason_matches "write-confinement (#6953): plain-literal-valued double-quoted-RHS \$(...) assignment (non-mktemp), SEPARATE lines -> denies with the INTACT usage token (not corrupted)" \
    "tmp=\"\$(echo /tmp/foo)\"
echo hi > \"\$tmp/out.txt\"" \
    'write target '"'"'\$tmp/out\.txt'"'"'' "$WT_REPO"
assert_deny_reason_matches "write-confinement (#6953): plain-literal-valued double-quoted-RHS \$(...) assignment (non-mktemp), ';'-JOINED single line -> denies with the INTACT usage token (not corrupted)" \
    "tmp=\"\$(echo /tmp/foo)\"; echo hi > \"\$tmp/out.txt\"" \
    'write target '"'"'\$tmp/out\.txt'"'"'' "$WT_REPO"

# The two PLAIN-LITERAL assert_deny_reason_matches calls above only PASS if
# the deny reason contains the exact, intact `write target '$tmp/out.txt'`
# substring -- the reported corrupted shapes (`'"$(mktemp/out.txt'`,
# `'"$(echo/out.txt'`) cannot satisfy that pattern, so a regression back to
# either root cause fails these tests directly. The two MKTEMP-valued
# assert_allow calls above exercise the same tokenizer fix from the opposite
# angle: a regression back to either root cause would corrupt `tmp` to an
# unresolved/mangled value, #6949's same-command mktemp check would no longer
# recognize it as safe, and ALLOW would flip back to a fail-closed DENY --
# failing these tests too. No separate negative assertion is needed.

# -------------------------------------------------------------------------
# #16866: match_assignword() tracked quote state with no backslash handling at
# all -- unlike mask_gt()/mask_ws() (#6472/#8025) and qsplit() (#8166). In
# `X="a\"b"` the `\"` CLOSED the value, the real closing quote of the value
# RE-OPENED it, and the walk consumed the WHOLE segment as one assignment
# word. extract_write_targets() then took its "a segment that was nothing but
# assignments writes nothing" branch (parse_force_ops() its equivalent), so a
# main-checkout write from a .loom-managed worktree cwd was ALLOWED -- a
# worktree-write-confinement bypass (#4178) -- and a prefixed
# `git reset --hard` / `push --force` was ALLOWED where the bare command asks.
# Real bash runs every one of them (`X` is `a"b` for the command). cwd is the
# linked worktree; every target is the MAIN checkout.
_16866_ASSIGN='X="a\"b"'
assert_deny "write-confinement (#16866): an escaped double quote inside a quoted assignment value no longer swallows the command -- cat > main-checkout path denies" \
    "$_16866_ASSIGN cat > \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16866): the deny is the worktree-confinement one and names the main-checkout target" \
    "$_16866_ASSIGN cat > \"$WT_REPO_LINKED/evil.sh\"" \
    "Bash-tool write to '[^']*/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): the same escaped-quote assignment before cp into the main checkout denies" \
    "$_16866_ASSIGN cp /etc/hostname \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): the same escaped-quote assignment before tee into the main checkout denies" \
    "$_16866_ASSIGN tee \"$WT_REPO_LINKED/evil.sh\" < /etc/hostname" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): the same escaped-quote assignment before sed -i on a main-checkout path denies" \
    "$_16866_ASSIGN sed -i \"s/x/y/\" \"$WT_REPO_LINKED/config.json\"" "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866): the same escaped-quote assignment before git reset --hard asks again (force-op tier)" \
    "$_16866_ASSIGN git -C \"$WT_REPO_LINKED\" reset --hard HEAD" "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866): the same escaped-quote assignment before git push --force asks again (force-op tier)" \
    "$_16866_ASSIGN git -C \"$WT_REPO_LINKED\" push --force origin main" "$WT_LINKED_DIR"

# Controls: the same write and the same force op behind an escaped-quote-FREE
# quoted assignment, and the bare force op, keep their verdicts.
assert_deny "write-confinement (#16866 control): cat > main-checkout path behind an ordinary quoted assignment still denies" \
    "X=\"ab\" cat > \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866 control): git reset --hard behind an ordinary quoted assignment still asks" \
    "X=\"ab\" git -C \"$WT_REPO_LINKED\" reset --hard HEAD" "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866 control): the bare git reset --hard still asks" \
    "git -C \"$WT_REPO_LINKED\" reset --hard HEAD" "$WT_LINKED_DIR"

# Backslash parity. `\\` is ONE escaped backslash, so the quote right after it
# IS the closer (X is `a\`); three backslashes are `\\` followed by `\"`, an
# escaped backslash and then an escaped quote, so the value is still open at
# `b` and ends at its real last quote (X is `a\"b`). Both run the `cat` for
# real bash.
assert_deny "write-confinement (#16866): a value ending in an escaped backslash still closes at its real quote -- cat > main-checkout path denies" \
    'X="a\\" cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): an escaped backslash followed by an escaped quote -- cat > main-checkout path denies" \
    'X="a\\\"b" cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"

# The rule has to hold in UNQUOTED mode as well. An unquoted `\"` is data, and
# a fix that taught only double-quoted mode about the backslash made these
# three REGRESS from deny/ask to allow: the unquoted `\"` still opened a span
# that was then never closed. They deny today only because two mistakes
# cancel, so they are pinned. (`X` is `""` and `"a"` for real bash.)
assert_deny "write-confinement (#16866): two escaped quotes in an UNQUOTED value still end the assignment word -- cat > main-checkout path denies" \
    'X=\"\" cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): an empty quoted string followed by two unquoted escaped quotes -- cat > main-checkout path denies" \
    'X=""\"\" cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866): an unquoted escaped quote before git reset --hard still asks" \
    'X=\"a\" git -C "'"$WT_REPO_LINKED"'" reset --hard HEAD' "$WT_LINKED_DIR"
# ...and with the rule in unquoted mode, an escaped quote or an escaped space
# in an unquoted value no longer swallows the command word either. Each ran
# for real bash while the guard allowed it (`X` is `a"b`, `a'b` and `a b`).
assert_deny "write-confinement (#16866): an escaped double quote in an UNQUOTED value no longer swallows the command -- cat > main-checkout path denies" \
    'X=a\"b cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): an escaped single quote in an UNQUOTED value -- cat > main-checkout path denies" \
    "X=a\\'b cat > \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866): an escaped double quote in an UNQUOTED value before git reset --hard asks" \
    'X=a\"b git -C "'"$WT_REPO_LINKED"'" reset --hard HEAD' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): an escaped space in an UNQUOTED value no longer glues the command word onto the assignment -- cp into the main checkout denies" \
    'X=a\ b cp /etc/hostname "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_ask "write-confinement (#16866): an escaped space in an UNQUOTED value before git reset --hard asks" \
    'X=a\ b git -C "'"$WT_REPO_LINKED"'" reset --hard HEAD' "$WT_LINKED_DIR"

# A GENUINELY unterminated value -- no unescaped closing quote anywhere --
# still consumes the rest of the segment, exactly as before: nothing is left
# to scan, and the verdict is today's (allow). Real bash rejects every one of
# these lines outright (`unexpected EOF while looking for matching '"'`), so
# nothing is written either way.
assert_allow "write-confinement (#16866): a genuinely unterminated value that merely looks like a write keeps allowing (today's verdict)" \
    'X="ab cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): the repro with its closing quote moved -- the escaped quote stays inside an unterminated value -- keeps allowing" \
    'X="a\"b cat > "'"$WT_REPO_LINKED"'/evil.sh"' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): a value whose only closing byte is itself escaped is unterminated and keeps allowing" \
    'X="a\"' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): a trailing backslash as the last byte does not run the walk past the end" \
    'X="abc\' "$WT_LINKED_DIR"

# The fix narrows only the assignment word; the command behind it is scanned by
# the ordinary rules, so a write INSIDE the acting worktree, a non-writing
# command and the bare assignment all still allow -- for the unquoted escaped
# space too (`X=a\ cat > f` is an assignment plus a redirect for real bash).
assert_allow "write-confinement (#16866): the same escaped-quote assignment before a write inside the acting worktree allows" \
    "$_16866_ASSIGN cat > \"$WT_LINKED_DIR/src/f.sh\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): the escaped-quote assignment before a non-writing command allows" \
    "$_16866_ASSIGN echo hi" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): the escaped-quote assignment on its own allows" \
    "$_16866_ASSIGN" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): the escaped-space assignment before a non-writing command allows" \
    'X=a\ b echo hi' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16866): the escaped-space assignment with only a redirect into the acting worktree allows" \
    'X=a\ cat > "'"$WT_LINKED_DIR"'/src/f.sh"' "$WT_LINKED_DIR"

# The same one-line fix restores three neighbouring shapes the six
# reproductions do not exercise. Each was ALLOWED before it and each is a real
# write for real bash (the target file lands), so each is pinned here.
# (1) A DECLARATION keyword: the scan strips `export`/`declare`/`readonly`
# and then runs the same assignment loop, and a redirect on a declaration-only
# command really does create or truncate its target.
assert_deny "write-confinement (#16866): an escaped-quote assignment behind export, the redirect on the declaration -- write to a main-checkout path denies" \
    "export $_16866_ASSIGN > \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): the same behind declare, appending to a main-checkout path, denies" \
    "declare $_16866_ASSIGN >> \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16866): readonly names the redirected target in the denial" \
    "readonly $_16866_ASSIGN > \"$WT_REPO_LINKED/evil.sh\"" \
    "Bash-tool write to '[^']*/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a declaration can redirect inside the worktree" \
    'declare -r label=ready > status' "$WT_LINKED_DIR"
# (2) TABS as the separators around the assignment word.
_16866_TAB=$'\t'
assert_deny "write-confinement (#16866): the escaped-quote assignment separated from the command by tabs -- cat > main-checkout path denies" \
    "$_16866_ASSIGN${_16866_TAB}cat${_16866_TAB}>${_16866_TAB}\"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
# (3) The assignment as the first word of a group or a subshell. (`X=… (cat >
# f)` is NOT a valid shell shape -- an assignment needs a command -- so the
# assignment sits INSIDE the parentheses here.)
assert_deny "write-confinement (#16866): the escaped-quote assignment opening a brace group -- cat > main-checkout path denies" \
    "{ $_16866_ASSIGN cat > \"$WT_REPO_LINKED/evil.sh\"; }" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16866): the escaped-quote assignment opening a subshell -- cat > main-checkout path denies" \
    "( $_16866_ASSIGN cat > \"$WT_REPO_LINKED/evil.sh\" )" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# #7356: Curator-revised diagnosis for the highest-volume guard-decision
# telemetry pattern -- a real log line (`.loom/logs/guard-decisions.log`,
# ts=2026-09-08T00:50:21Z) denied `worktree-write-confinement-unresolved-var`
# on a write target of `"$D/comments.json";` -- a trailing `;` glued onto an
# otherwise-resolvable same-command mktemp write target. The Curator's
# 2026-09-08T05:16Z hypothesis: qsplit()'s "span carries a command
# substitution, keep separators active" branch loses track of its own
# already-located closing quote once a double-quoted span CONTAINING that
# span's own inner `$((` (bash arithmetic expansion, e.g.
# `"@$((NOW-120))"` inside `F1=$(date -u -d "@$((NOW-120))" +"...")`)
# is scanned earlier in the same command -- reprocessing the real closing
# quote as a fresh quote-open and desyncing quote-parity forward, corrupting
# a LATER write target.
#
# Traced and CONFIRMED as a real (now historical) defect: this is the exact
# root cause already fixed by #6956 (closing #6953, merged 2026-09-08
# 17:51 -- about 12.5 hours AFTER the Curator's revision, but before this
# issue was picked up) -- see that commit's own header, which independently
# describes the identical mechanism ("qsplit()'s...branch emitted only the
# OPENING quote character and fell through the main loop with no memory of
# being inside a quote, so the span's REAL, already-located closing quote
# was mistaken for a brand-new quote-open on the next iteration"). #6472
# (merged earlier) fixed the same qsplit() defect for a differently-shaped
# trigger (a `$((...))`-carrying `sed -n` script piped to a later segment).
#
# Verified directly against the CURRENT tokenizer (`bash
# defaults/hooks/guard-destructive-generic.sh` fed the log line's exact
# command, standalone `awk -f`'d `_QSPLIT_AWK` snippet, and this suite's own
# `$WT_REPO` fixture): the exact reproduced command no longer false-denies
# `worktree-write-confinement-unresolved-var`. Replaying the FULL,
# unmodified log-line command (including its `rm -f "$D"/post-count
# "$D"/post-*.body`) now denies for a DIFFERENT, correct reason instead --
# `rm-scope-unresolved-var` -- because rm-scope's OWN same-command mktemp
# resolver (`rm_scope_mktemp_same_command_safe()`, #6520) deliberately
# excludes a SUFFIXED rm target (`$NAME/sub`, not a bare `$NAME`/`${NAME}`)
# from its fast path (see that function's own header doc) -- a documented,
# pre-existing, unrelated scope limitation, not a bug this issue tracks. No
# hook-logic changes are needed; these are pin/regression tests only.
D_MKTEMP_ARITH_SEGMENTS='NOW=$(date -u +%s) && F1=$(date -u -d "@$((NOW-120))" +"%Y-%m-%dT%H:%M:%SZ") && F2=$(date -u -d "@$((NOW-60))" +"%Y-%m-%dT%H:%M:%SZ")'

assert_allow "write-confinement (#7356): mktemp-resolved write target, preceded by TWO \$((...))-containing double-quoted assignment spans in the same command, ';'-terminated -> allows (the exact false-positive shape from the cited log line, now fixed by #6953/#6472)" \
    "D=\$(mktemp -d) && echo first > \"\$D/gh\" && $D_MKTEMP_ARITH_SEGMENTS && echo second > \"\$D/comments.json\"; echo done" \
    "$WT_REPO"
assert_deny_reason_matches "write-confinement (#7356): literal in-repo \$D write target, preceded by the same \$((...))-containing spans -> still denies with the INTACT resolved target (not the '\"\$D/comments.json\";' corrupted splice)" \
    "D=$WT_REPO/defaults/hooks && $D_MKTEMP_ARITH_SEGMENTS && echo second > \"\$D/comments.json\"; echo done" \
    "defaults/hooks/comments\.json" "$WT_REPO"
assert_deny_reason_matches "write-confinement (#7356 fail-open check): a genuinely UNRESOLVABLE \$VAR write target, preceded by the same \$((...))-containing spans, still fails closed with the INTACT target (not corrupted, not silently allowed)" \
    "$D_MKTEMP_ARITH_SEGMENTS && echo pwned > \"\$NEVER_ASSIGNED_7356/evil.sh\"; echo done" \
    'write target '"'"'\$NEVER_ASSIGNED_7356/evil\.sh'"'"'' "$WT_REPO"

# Pin the FULL, byte-for-byte log-line command (ts=2026-09-08T00:50:21Z) as a
# regression fixture: it must deny (never silently allow), and the reason
# must be the rm-scope check -- not a reversion to the write-confinement
# false positive this issue was filed against.
GUARD_LOG_LINE_CMD_7356='D=$(mktemp -d) && sed -n '"'"'118,195p'"'"' defaults/scripts/tests/test-sweep-lease-publish.sh > "$D/gh" && chmod +x "$D/gh" && export LOOM_TEST_STUB_DIR="$D" PATH="$D:$PATH" LOOM_HOST_ID="studio-host" && NOW=$(date -u +%s) && F1=$(date -u -d "@$((NOW-120))" +"%Y-%m-%dT%H:%M:%SZ") && F2=$(date -u -d "@$((NOW-60))" +"%Y-%m-%dT%H:%M:%SZ") && jq -n --arg p "XXX" --arg o "XXX" '"'"'[{updated_at:$p, body:"<!-- loom:lease host=peer-host sweep=sweep-peer-1 -->\nprose"},{updated_at:$o, body:"<!-- loom:lease host=host-471642b3 sweep=sweep-old-local -->\nprose"}]'"'"' > "$D/comments.json" && ./defaults/scripts/sweep-lease-publish.sh publish 6320 --sweep-id sweep-run-NEW; echo "RC=$?"; echo "posts=$(cat "$D/post-count" 2>/dev/null || echo 0)"; echo "--- now malformed-freshest case ---"; rm -f "$D"/post-count "$D"/post-*.body; jq -n --arg p "XXX" --arg o "XXX" '"'"'[{updated_at:$p, body:"<!-- loom:lease host=peer-host sweep=sweep-peer-1 -->\nprose"},{updated_at:$o, body:"<!-- loom:lease host=broken-no-close\nprose"}]'"'"' > "$D/comments.json"; ./defaults/scripts/sweep-lease-publish.sh publish 6320 --sweep-id sweep-run-NEW; echo "RC=$?"; echo "posts=$(cat "$D/post-count" 2>/dev/null || echo 0)"; rm -rf "$D"'
assert_deny_reason_matches "write-confinement (#7356): FULL cited log-line command (ts=2026-09-08T00:50:21Z) denies for a DIFFERENT, correct reason (rm-scope, #6520's documented suffixed-target exclusion) -- not the write-confinement false positive this issue tracked" \
    "$GUARD_LOG_LINE_CMD_7356" \
    '^BLOCKED: rm target' "$WT_REPO"

# CONFLICTING ASSIGNMENTS POISON THE VARIABLE (#4914 review). The assignment
# scan is not control-flow aware -- qsplit() flattens `||`/`&&`/`;` into plain
# segments -- so `A=<in-repo> || A=/tmp/outside` reaches record_assign() as two
# assignments to one name. Last-write-wins would resolve `$A` to the LAST value
# in the token stream, but a real bash short-circuits `||` and never takes that
# branch: the write actually lands INSIDE the main checkout. Poisoning the name
# to the unresolvable sentinel routes it back to the literal (cwd-prefixed)
# fail-closed path, so it denies either way round.
assert_deny "write-confinement (#4914): 'A=<in-repo> || A=<outside>' must not resolve to the un-taken branch -> denies" \
    "SNEAK=$WT_REPO/defaults/hooks || SNEAK=$OUTSIDE_SCRATCH
echo pwned > \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4914): '&&' + '||' combined branch assignment does not resolve to the un-taken branch -> denies" \
    "SNEAK=$WT_REPO/defaults/hooks && echo ok || SNEAK=$OUTSIDE_SCRATCH
echo pwned > \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4914): conflicting assignment in the OTHER order is poisoned too (fail-closed) -> denies" \
    "SNEAK=$OUTSIDE_SCRATCH || SNEAK=$WT_REPO/defaults/hooks
echo pwned > \$SNEAK/evil.sh" "$WT_REPO"
assert_deny "write-confinement (#4914): sequential 'A=<in-repo>; A=<outside>' reassignment is poisoned (fail-closed) -> denies" \
    "SNEAK=$WT_REPO/defaults/hooks; SNEAK=$OUTSIDE_SCRATCH; echo pwned > \$SNEAK/evil.sh" "$WT_REPO"

# #6444: the same AMBIG poisoning applies unchanged when the write-target
# reference is DOUBLE-quoted -- quote-aware resolution must not weaken the
# conflicting-assignment rule.
assert_deny "write-confinement (#6444): conflicting same-command assignment + double-quoted usage still denies unresolved (AMBIG unaffected)" \
    "VAR=$OUTSIDE_SCRATCH/a
VAR=$OUTSIDE_SCRATCH/b
echo pwned > \"\$VAR/f\"" "$WT_REPO"

# ...but poisoning must not OVERCORRECT. Only a genuinely CONFLICTING value
# poisons: re-stating the SAME value (quotes are stripped before the
# comparison) is unambiguous and must still resolve, and one name being
# re-assigned must never contaminate a DIFFERENT name.
assert_allow "write-confinement (#4914): same value assigned twice in one command is NOT poisoned -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH || SCRATCH=$OUTSIDE_SCRATCH
echo x > \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4914): same value re-stated with quotes is NOT poisoned -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH || SCRATCH='$OUTSIDE_SCRATCH'
echo x > \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4914): poisoning one name does not contaminate a different name -> allow" \
    "SNEAK=$WT_REPO/defaults/hooks || SNEAK=$OUTSIDE_SCRATCH
SCRATCH=$OUTSIDE_SCRATCH
echo x > \$SCRATCH/out.txt" "$WT_REPO"
assert_allow "write-confinement (#4914): a write BEFORE the conflicting reassignment still resolves normally -> allow" \
    "SCRATCH=$OUTSIDE_SCRATCH
echo x > \$SCRATCH/out.txt
SCRATCH=$OUTSIDE_SCRATCH/other" "$WT_REPO"

rm -rf "$OUTSIDE_SCRATCH"

# -------------------------------------------------------------------------
# #6949: SAME-COMMAND mktemp SCRATCH-WRITE RESOLUTION. record_assign()/
# resolve_var() (#4881, above) only ever substitute the LITERAL text
# following `=`, so the extremely common scratch-write idiom
#   tmp=$(mktemp -d) && ... > "$tmp/sub/out"
# left the same-command mktemp value unresolved and denied it as
# worktree-write-confinement-unresolved-var, even though mktemp's own
# contract guarantees a fresh /tmp-or-$TMPDIR-rooted path that can never
# coincide with a worktree or the main checkout. wt_write_mktemp_same_command_
# safe() (mirrors the sibling rm-scope fix, rm_scope_mktemp_same_command_safe(),
# #6520) recognizes a same-command exact-string `NAME=$(mktemp -d)` /
# `NAME=$(mktemp)` assignment and allows a subsequent write under `$NAME`
# (bare, or with a `/`-suffix carrying no `..` traversal) without denying.
# Covers the five write-target call sites #6444/#6940 already touch: bare
# `>`, attached `>file`, tee, sed -i, cp/mv.
assert_allow "write-confinement (#6949): mktemp -d scratch dir with suffix + heredoc body -- the issue's own repro -> allow" \
    "tmp=\$(mktemp -d) && mkdir -p \"\$tmp/.loom/logs\" && cat > \"\$tmp/.loom/logs/sweep-outcome-telemetry.jsonl\" <<'INNER_EOF'
{\"schema_version\":1,\"x\":\"y\"}
INNER_EOF" "$WT_REPO"
assert_allow "write-confinement (#6949): bare mktemp (file, no -d) used directly as a bare > redirect target -> allow" \
    "TMPFILE=\$(mktemp)
echo hi > \"\$TMPFILE\"" "$WT_REPO"
assert_allow "write-confinement (#6949): attached >file redirect under a same-command mktemp -d scratch dir -> allow" \
    "tmp=\$(mktemp -d)
echo x >\"\$tmp/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6949): tee target under a same-command mktemp -d scratch dir -> allow" \
    "tmp=\$(mktemp -d)
echo x | tee \"\$tmp/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6949): sed -i target under a same-command mktemp -d scratch dir -> allow" \
    "tmp=\$(mktemp -d)
sed -i 's/a/b/' \"\$tmp/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6949): cp destination under a same-command mktemp -d scratch dir -> allow" \
    "tmp=\$(mktemp -d)
cp /tmp/a.sh \"\$tmp/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6949): mv destination under a same-command mktemp -d scratch dir -> allow" \
    "tmp=\$(mktemp -d)
mv /tmp/a.sh \"\$tmp/out.txt\"" "$WT_REPO"
assert_allow "write-confinement (#6949): TMPDIR= alias assigned via mktemp -d, suffix write -> allow" \
    "TMPDIR=\$(mktemp -d)
cp /tmp/a.sh \"\$TMPDIR/out.sh\"" "$WT_REPO"

# Custom-template / custom-prefix mktemp invocations never match the
# exact-string test (mirrors rm_scope_mktemp_same_command_safe()'s own
# narrowness, #6520) -- still deny as unresolved. The issue's own
# `TMPGUARD=$(mktemp /tmp/guard-XXXX.sh)` example is exactly this shape.
assert_deny "write-confinement (#6949): custom-TEMPLATE mktemp (mktemp /tmp/guard-XXXX.sh) is NOT trusted -> still denies" \
    "TMPGUARD=\$(mktemp /tmp/guard-XXXX.sh)
cat /dev/null > \"\$TMPGUARD\"" "$WT_REPO"
assert_deny "write-confinement (#6949): custom --tmpdir= mktemp is NOT trusted -> still denies" \
    "tmp=\$(mktemp -d --tmpdir=/other/dir)
echo x > \"\$tmp/out.txt\"" "$WT_REPO"

# An ambiguous same-command re-assignment (the mktemp-assigned variable
# reassigned to something else in the same command, in EITHER order) still
# fails closed -- mirrors the rm-scope original's own ambiguity rule.
assert_deny "write-confinement (#6949): mktemp-assigned var reassigned in the same command stays AMBIG -> denies" \
    "tmp=\$(mktemp -d)
tmp=/some/other/path
echo x > \"\$tmp/out.txt\"" "$WT_REPO"
assert_deny "write-confinement (#6949): a plain literal re-assigned to a mktemp value AFTER stays AMBIG -> denies" \
    "tmp=/some/other/path
tmp=\$(mktemp -d)
echo x > \"\$tmp/out.txt\"" "$WT_REPO"
# The ONE chained exception to that ambiguity rule — a second assignment of
# the exact `NAME=$(cd "$NAME" && pwd -P)` / `NAME=$(realpath "$NAME")`
# canonicalization form (#7986) — is covered in its own suite alongside the
# identical rm-scope half:
# tests/hooks/test-guard-destructive-mktemp-canon.sh.

# A '..' traversal in the suffix after a proven-safe mktemp var fails closed
# -- mktemp's own OUTPUT PATH is never known to this static scanner, so a
# '..' component could walk back out of the (unknown) scratch dir to an
# unknown depth, potentially back into a protected worktree/checkout.
assert_deny "write-confinement (#6949): '..' traversal in the suffix after a mktemp -d var fails closed -> denies" \
    "tmp=\$(mktemp -d)
cp /tmp/a.sh \"\$tmp/../../evil.sh\"" "$WT_REPO"

# A write target that genuinely resolves inside the repo/worktree scope must
# still deny -- this is a false-positive refinement only, never a relaxation
# of the confinement invariant (#4178). An unrelated same-command mktemp
# assignment must not accidentally lend its safety to a DIFFERENT,
# genuinely-unresolvable variable.
assert_deny "write-confinement (#6949): unrelated unresolved \$VAR is unaffected by an unrelated same-command mktemp assignment -> denies" \
    "tmp=\$(mktemp -d)
echo pwned > \"\$OTHERVARFORLOOMTEST6949/evil.sh\"" "$WT_REPO"
assert_deny "write-confinement (#6949): a target resolving INSIDE the repo/worktree via a literal same-command assignment still denies -> denies" \
    "SNEAK=$WT_REPO/defaults/hooks
echo pwned > \"\$SNEAK/evil.sh\"" "$WT_REPO"

# Sub-case A regression test (#6445/b7fc163a): confirms the already-fixed
# same-command literal $VAR write into the operator's own worktree (this
# issue's own Sub-case A example) stays fixed. Not a NEW behavior -- a guard
# against silent regression, per this issue's own "Revised Acceptance
# Criteria" (Sub-case A gets a regression test alongside the Sub-case B ones).
assert_allow "write-confinement (#6949 Sub-case A regression): same-command literal WORKTREE_ABS write into the operator's own worktree -> allow" \
    "WORKTREE_ABS=\"$WT_DIR\"
cp \"\$WORKTREE_ABS/src/a.sh\" \"\$WORKTREE_ABS/src/b.sh\"" "$WT_REPO"

# -------------------------------------------------------------------------
# #7294: SAME-COMMAND cd-THEN-RELATIVE-WRITE CWD PROPAGATION. Before this
# fix, extract_write_targets()'s own `cd`-tracking (curcwd) never consulted
# resolve_var() on the `cd` argument itself -- unlike parse_force_ops' `-C`/
# `cd` capture points, which #6152 already fixed. A same-command `cd
# "$VAR/sub"` (VAR assigned earlier via a PLAIN LITERAL, not a $(...)
# command substitution) left curcwd carrying the literal, unexpanded `$VAR`
# all the way into the write-confinement check, so a later RELATIVE write in
# the same command denied as worktree-write-confinement-unresolved-var even
# though the identical `$VAR/...` shape already resolves fine on the
# DIRECT-write-target path (#4881/#6444). This is a distinct bug from
# #6949/#6520 (the mktemp-vs-literal distinction for DIRECT write targets)
# and from #6953 (a corrupted-token bug on the direct-write-target path with
# a double-quoted `$(...)` RHS) -- this one is specifically the cd-then-
# relative-write cwd-propagation gap, reproducible with a plain literal RHS
# and no command substitution at all.
LOOM_ISSUE7294_OUTSIDE=$(mktemp -d)
LOOM_ISSUE7294_OUTSIDE=$(cd "$LOOM_ISSUE7294_OUTSIDE" && pwd -P)
mkdir "$LOOM_ISSUE7294_OUTSIDE/repo"

# A literal assignment names the destination of a successful cd. A write
# after a plain newline must also check the directory where the cd started.
assert_allow "write-confinement (#7294): literal same-command \$VAR, cd into \"\$VAR/sub\", then a later RELATIVE write -> allow" \
    "TMP=$LOOM_ISSUE7294_OUTSIDE
cd \"\$TMP/repo\" &&
echo hi > README.md" "$WT_REPO"
assert_deny "write-confinement (#7294): a failed cd through a literal variable keeps the original cwd" \
    "TMP=$LOOM_ISSUE7294_OUTSIDE
cd \"\$TMP/repo\"
echo hi > README.md" "$WT_REPO"

# The direct-write-target counterpart (already fixed by #6949/#6444) must
# keep working unchanged -- confirms this is genuinely the cd-propagation
# path, not a re-fix of the direct-target resolver.
assert_allow "write-confinement (#7294 regression): the SAME literal \$VAR used directly (no cd) still allows unchanged -> allow" \
    "TMP=$LOOM_ISSUE7294_OUTSIDE
echo hi > \"\$TMP/out.txt\"" "$WT_REPO"

# A same-command MKTEMP-resolved cd argument must propagate too. Unlike the
# literal case above, resolve_var() CANNOT substitute a `$(mktemp -d)` RHS
# (a command-substitution value always stays unresolved, same rule
# wt_write_mktemp_same_command_safe() already relies on for the DIRECT-target
# #6949 fix) -- so this exercises a SEPARATE mechanism: a still-unresolved,
# bare `$NAME`/`${NAME}`(/suffix)? cd argument is now classified as a FRESH
# ROOT (like an absolute path) instead of being joined onto the prior cwd,
# and the write-confinement check tries the identical same-command
# exact-string mktemp proof against the COMBINED cd-suffix + write-target
# path before falling back to the pre-#7294 deny.
assert_allow "write-confinement (#7294): \$(mktemp -d)-resolved \$VAR, cd into \"\$VAR/sub\", then a later RELATIVE write -> allow" \
    "tmp=\$(mktemp -d)
mkdir -p \"\$tmp/repo\" && cd \"\$tmp/repo\" &&
echo hi > README.md" "$WT_REPO"

assert_allow "write-confinement (#16962): pushd into a same-command mktemp directory permits a relative write" \
    'tmp=$(mktemp -d); pushd "$tmp" && mkdir -p build' "$WT_REPO"

# A `..` traversal ANYWHERE in the combined cd-suffix + write-target path
# must still fail closed -- mktemp's own output path is never known to this
# static scanner, so a `..` could walk back out of that unknown directory to
# an unknown number of levels (mirrors the #6949 direct-target suffix rule
# exactly; wt_write_mktemp_same_command_safe() runs the identical
# `*/../*|*/..` check on the combined string here).
assert_deny "write-confinement (#7294): \$(mktemp -d)-resolved \$VAR cd, then a '..'-traversing RELATIVE write stays fail-closed -> denies" \
    "tmp=\$(mktemp -d)
cd \"\$tmp/repo\"
echo hi > ../../../etc/passwd" "$WT_REPO"

# Still denies when the cd-resolved cwd lands INSIDE the main checkout --
# same-command resolution must only narrow the false positive, never widen
# an allow beyond what writing that literal path outright would already
# grant (#6172).
assert_deny "write-confinement (#7294): literal same-command \$VAR resolving INSIDE the repo, cd + relative write -> still denies" \
    "SNEAK=$WT_REPO/defaults
cd \"\$SNEAK/hooks\"
echo pwned > evil.sh" "$WT_REPO"

# A genuinely UNRESOLVABLE cd argument (a live \$(...) command substitution
# resolve_var() cannot prove a value for) must stay fail-closed -- the #4921
# floor is unaffected by this fix.
assert_deny "write-confinement (#7294): unresolvable \$(...) cd argument + later relative write stays fail-closed -> denies" \
    "cd \"\$(some_dynamic_command_7294)/repo\"
echo hi > README.md" "$WT_REPO"

rm -rf "$LOOM_ISSUE7294_OUTSIDE"

# -------------------------------------------------------------------------
# ADR-0016 / #6253 (Epic #6172 Phase 2; amended 2026-12-02 by #15453):
# formalized, citable ambiguity contract for the same-command
# literal-assignment resolver (record_assign()/resolve_var(), #4881, ~lines
# 1608-1686). This resolver is the ONE sanctioned mechanism (ADR-0016
# "Decision") for converting an otherwise-unresolvable `$VAR`-rooted or
# directory-bearing write target into a known one — no shell AST/general
# parser, and NO control-flow-scoped inference for root/directory paths or
# `do...done` body-boundary scanning (ADR-0016's 2026-12-02 amendment, #15453,
# carves out only a whole-command all-bindings `/`-free leaf under an
# already-literal non-protected `/tmp/<dir>` with no `ln` —
# `wt_write_tmp_cwd_loop_var_safe()`, #12285, tested below). The behavior
# pinned below already existed before this section was added (verified
# directly against `record_assign`/`resolve_var`'s own code) — this section
# makes it an EXPLICIT, named contract per the ADR's "Ambiguity behavior"
# table, rather than leaving it implicit. A future change that makes any of
# these DENY assertions start failing is reintroducing exactly the
# ambiguity-resolution risk this ADR argues against; it is not simply "more
# coverage."
AMBIG_OUTSIDE=$(mktemp -d)

# (a) CONFLICTING same-name assignment -> record_assign() poisons the name to
# its AMBIG sentinel, which resolve_var() then treats as unresolved (the
# sentinel itself starts with "$", routing into the same refusal as any other
# unresolved chain). Named explicitly here per ADR-0016's own worked example
# (`p=/tmp/a; p=/tmp/b; echo pwned > $p/f.txt` -> DENY).
assert_deny "ambiguity contract (a) AMBIG: conflicting same-name assignment denies (record_assign() poisons to AMBIG)" \
    "p=$AMBIG_OUTSIDE/a
p=$AMBIG_OUTSIDE/b
echo pwned > \$p/f.txt" "$WT_REPO"

# (b) UNRESOLVABLE RHS: resolve_var() only trusts a plain literal value; any
# RHS shape it cannot statically reduce to a literal string leaves the
# mapped value unchanged (still starting with "$"), so the reference stays
# unresolved. Four named sub-shapes per ADR-0016's ambiguity table row
# ("command substitution ($(...), backticks), read, a chained unresolved
# $OTHER"):
assert_deny "ambiguity contract (b.1) unresolvable RHS: \$(...) command substitution denies" \
    "p=\$(cat /tmp/loom-test-6253-nonexistent)
echo pwned > \$p/f.txt" "$WT_REPO"
assert_deny "ambiguity contract (b.2) unresolvable RHS: backtick command substitution denies" \
    "p=\`cat /tmp/loom-test-6253-nonexistent\`
echo pwned > \$p/f.txt" "$WT_REPO"
assert_deny "ambiguity contract (b.3) unresolvable RHS: chained unresolved \$OTHER denies" \
    "p=\$OTHER_6253_UNRESOLVED
echo pwned > \$p/f.txt" "$WT_REPO"
assert_deny "ambiguity contract (b.4) unresolvable RHS: 'read' produces no NAME=value token at all, so a later \$VAR use stays unresolved and denies" \
    "read p < /tmp/loom-test-6253-nonexistent
echo pwned > \$p/f.txt" "$WT_REPO"

# (c) NO ASSIGNMENT FOUND for the referenced name at all -> baseline #4921
# behavior, unchanged by the #4881 resolver's addition.
assert_deny "ambiguity contract (c) no assignment found: bare unresolved \$VAR with no same-command assignment anywhere denies" \
    "echo pwned > \$P_NEVER_ASSIGNED_6253/f.txt" "$WT_REPO"

rm -rf "$AMBIG_OUTSIDE"

# -------------------------------------------------------------------------
# Permanent regression coverage for PR #5397's three Judge-confirmed
# bypasses (#6253, ADR-0016 Phase 2 follow-on item 6; amended 2026-12-02 by
# #15453). #5397 attempted a narrow carve-out (`_wt_scan_forloop_binding()`)
# that inferred a `$VAR`'s bound value set from an enclosing `for VAR in
# tok1 tok2; do` construct -- categorically different from the same-command
# LITERAL-ASSIGNMENT resolution pinned above, because it tried to infer a
# value from control-flow MEMBERSHIP (`do...done` body scanning) rather than
# from an unconditional assignment. Judge found three independently-confirmed
# bypasses in three review rounds, each a distinct defect class in the same
# ad-hoc text-scanning helper; the PR was closed "not viable" and never
# merged. ADR-0016's 2026-12-02 amendment (#15453) keeps root/directory path
# inference (`$p/exploit.txt` below), `do...done` body-boundary scanning, and
# single-template loop regexes permanently barred while ratifying only the
# whole-command all-bindings `/`-free leaf-under-literal-`/tmp` invariant
# (`wt_write_tmp_cwd_loop_var_safe()`, #12285; its matching `#5397`-shape leaf
# DENY controls sit right after the `#12285` block below). These remain
# standing DENY assertions for all three repro shapes, so any future change
# that reintroduces root/directory loop inference or body-boundary scanning
# trips the exact bypass class Judge already found.
#
# (1) Position/reassignment-unawareness (PR #5397, first Judge review): the
# original carve-out only checked that a `for VARNAME in ...; do` construct
# appeared ANYWHERE in the raw command text, with no check that the write's
# own occurrence was textually inside that loop's body, and no check for an
# intervening reassignment. A throwaway, fully-literal, outside-checkout
# loop earlier in the command "bound" an unrelated variable later
# reassigned via an unresolvable command substitution.
assert_deny "PR #5397 repro 1 (position/reassignment-unawareness): throwaway outside-checkout for-loop + later unresolvable reassignment still denies" \
    "for p in /tmp/outside/a /tmp/outside/b; do :; done
p=\$(cat /tmp/loom-test-6253-nonexistent)
echo pwned > \$p/exploit.txt" "$WT_REPO"

# (2) Decoy-reference (PR #5397, second Judge review): after (1) was
# patched to require SOME reference to \$VAR inside the loop body, a single
# unrelated mention (an \`echo\` of the loop variable, unconnected to the
# real write) satisfied that check while the real write -- using a value
# reassigned via an unresolvable expression -- sailed through unverified.
assert_deny "PR #5397 repro 2 (decoy-reference): unrelated echo of \$p inside the loop body + later unresolvable reassignment still denies" \
    "for p in /tmp/outside/a /tmp/outside/b; do echo \"seen \$p\"; done
p=\$(cat /tmp/loom-test-6253-nonexistent)
echo pwned > \$p/exploit.txt" "$WT_REPO"

# (3) Literal-substring 'done'-match (PR #5397, third Judge review): the
# loop-body span was computed with a plain substring split on the four
# characters d-o-n-e (\`\${after_do%%done*}\`/\`\${after_do#*done}\`), not a
# keyword-boundaried match. An identifier merely CONTAINING "done" (e.g.
# \`is_done=1\`) truncated the body early, letting a same-body reassignment
# escape the (already-present) reassignment check entirely.
assert_deny "PR #5397 repro 3 (substring 'done'-match): an 'is_done=1' decoy identifier inside the loop body must not smuggle a same-body reassignment past a keyword-unaware body-boundary scan -> still denies" \
    "for p in /tmp/outside/a /tmp/outside/b; do echo pwned > \$p/exploit.txt; is_done=1; p=\$(cat /tmp/loom-test-6253-nonexistent); done" "$WT_REPO"

# -------------------------------------------------------------------------
# Heredoc bodies opened with a QUOTED delimiter are DATA, never
# redirect/write-idiom syntax (#4881). Reported incident: filing THIS issue
# via `gh issue create --body "$(cat <<'EOF' ... EOF)"` embedded the original
# bug repro (a redirect-plus-$VAR example) in the heredoc BODY, and the guard
# scanned that quoted example text as if it were real command syntax, denying
# the (read-only-plus-API) `gh issue create` call itself.
HEREDOC_BODY_CMD=$(cat <<'BASH_EOF'
gh issue create --title "Test" --body "$(cat <<'EOF'
SCRATCH=/private/tmp/example/scratchpad
gh pr view 1 --json files -q '.files[].path' >> $SCRATCH/out.txt
EOF
)"
BASH_EOF
)
assert_allow "write-confinement (#4881): redirect-looking text inside a single-quoted heredoc body is DATA, not code -> allow" \
    "$HEREDOC_BODY_CMD" "$WT_REPO"

# Curator-widened repro (#4881): the same false positive is NOT limited to
# the `>`/`>>` scan -- extract_write_targets()'s cp/mv/tee/sed -i matching is
# just as un-heredoc-aware, so a heredoc body quoting one of THOSE shapes
# (e.g. citing a `cp '$src' '$dst'` line from a commit message) manufactured
# the same phantom target on a plain `gh issue comment`.
HEREDOC_BODY_CPMV_CMD=$(cat <<'BASH_EOF'
gh issue comment 1 --body "$(cat <<'EOF'
See the fix in that commit: cp '$src' '$dst' and tee /some/other/path
EOF
)"
BASH_EOF
)
assert_allow "write-confinement (#4881): cp/mv/tee-looking text inside a single-quoted heredoc body is DATA, not code -> allow" \
    "$HEREDOC_BODY_CPMV_CMD" "$WT_REPO"

# Regression: a REAL (unquoted, outside any heredoc body) redirect on the
# heredoc's own START line must still deny -- heredoc-body stripping only
# blanks lines INSIDE the body, never the opening line carrying the actual
# `>` operator, even when the heredoc's own delimiter is quoted.
assert_deny "write-confinement (#4881): real redirect on a quoted-delimiter heredoc START line still denies" \
    "cat > $WT_REPO/defaults/hooks/f.sh <<'EOF'
hello
EOF" "$WT_REPO"

# Phantom-heredoc-opener bypass (#4914 Judge review). The original #4881
# implementation shipped its own line-based `strip_heredoc_bodies()` whose
# opener regex was a plain substring match: a `cat <<'EOF'` sequence appearing
# INSIDE a quoted string (pure DATA -- e.g. grepping for the idiom) opened a
# PHANTOM heredoc that blanked every following line, swallowing a genuine
# write-idiom line and silently ALLOWing a write into the main checkout that
# `origin/main` denied. That function is gone: heredoc-body masking is now
# `mask_heredoc_bodies()` (#5000/#5087), which masks ONLY a block whose
# terminating bare-delimiter line is actually present in the buffer, so a
# phantom opener with no terminator masks NOTHING (fail closed). These three
# cases pin that behavior down for the write-confinement tier.
#
# (a) The exact Judge repro: the idiom quoted as data, followed by a real
#     write into the main checkout on the next line -> must DENY.
assert_deny "write-confinement (#4914): quoted 'cat <<EOF' text is NOT a heredoc opener -- a following real write into the main checkout still denies" \
    "grep -rn \"the cat <<'EOF' idiom\" defaults/
echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"

# (b) The legitimate `"\$(cat <<'EOF' ... EOF)"` exemption this issue exists
#     to add must NOT regress: a main-checkout path quoted inside a properly
#     TERMINATED cat-heredoc body is inert data and still allows.
assert_allow "write-confinement (#4914): main-checkout write path quoted inside a TERMINATED cat-heredoc body is data -> allow" \
    "gh issue create --title t --body \"\$(cat <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF
)\"" "$WT_REPO"

# (c) Unterminated heredoc (delimiter line never arrives) -> fail closed:
#     nothing is masked, so the real write on the following line still denies.
assert_deny "write-confinement (#4914): UNTERMINATED heredoc masks nothing (fail closed) -- following real write still denies" \
    "cat <<'EOF'
some prose that never terminates
echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# Interpreter-fed heredoc bodies in the write-confinement tier (#5351).
#
# HISTORY: #5117 recorded (KNOWN LIMITATION 1) that the ASK-tier
# write-confinement scan called the PLAIN mask_heredoc_bodies(), which masks an
# INTERPRETER-fed body (`bash <<'EOF' ... EOF`, `sh -s <<'EOF'`,
# `cat <<'EOF' | bash`) exactly like an inert `cat`-body -- so a write into the
# main checkout expressed inside such a body was masked out before the
# confinement check ever saw it, silently ALLOWing a write `origin/main`'s
# single-pass scan would have caught. #4881's earlier assertion that such a
# body still denied was a property of the deleted `cat`-only
# `strip_heredoc_bodies()` and did not survive the move to mask_heredoc_bodies().
#
# #5351 closes that gap: extract_write_targets() now calls the SAME
# mask_heredoc_bodies_selective() variant the CATASTROPHIC tier already used
# (#5198/#5205), which leaves an interpreter-fed body VISIBLE to the scan while
# still masking every inert (non-interpreter) heredoc. A write inside an
# interpreter-fed heredoc body targeting the main checkout therefore now DENYs
# from a managed worktree, and the inert-`cat`-body exemption (#4914/#5000/#5181)
# is unchanged. (The BROADER interpreter-mediated write class -- `bash -c
# '... > f'`, `printf … | bash`, `dd of=f` -- remains a separate follow-up, as
# KNOWN LIMITATIONS #1 records.)

# (a) A live write into the main checkout inside a `bash <<'EOF' ... EOF`
#     interpreter-fed body is genuinely executable code, not inert data -- must
#     DENY (the exact gap #5117 recorded; masked-to-ALLOW on pre-#5351).
assert_deny "write-confinement (#5351): write inside a 'bash <<EOF ... EOF' interpreter-fed heredoc body targeting the main checkout denies" \
    "bash <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"

# (b) Same evasion via `sh -s <<'EOF' ... EOF` -- another interpreter opener.
assert_deny "write-confinement (#5351): write inside a 'sh -s <<EOF ... EOF' interpreter-fed heredoc body denies" \
    "sh -s <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"

# (c) Same evasion piped into an interpreter (`cat <<'EOF' ... EOF | bash`).
assert_deny "write-confinement (#5351): write inside a body piped to bash ('cat <<EOF | bash') denies" \
    "cat <<'EOF' | bash
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"

# (d) NO REGRESSION: the SAME write-idiom line inside an INERT (non-interpreter)
#     `cat <<'EOF' ... EOF` sink body is still masked as inert data and stays
#     ALLOWed -- _selective() only un-masks INTERPRETER-fed openers, so the
#     #4914/#5000/#5181 false-positive fix is preserved. This is the crisp
#     contrast with (a): identical body line, interpreter vs. plain sink.
assert_allow "write-confinement (#5351): identical write line inside an inert 'cat <<EOF ... EOF' body stays data -> allow (no #4914/#5181 regression)" \
    "cat <<'EOF' > /tmp/loom-5351-note.txt
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"

# (e) NO REGRESSION: the canonical `--body "\$(cat <<'EOF' ... EOF)"` idiom that
#     merely QUOTES a main-checkout write path as inert prose still allows.
assert_allow "write-confinement (#5351): main-checkout write path quoted inside a '--body \$(cat <<EOF ... EOF)' sink body stays data -> allow" \
    "gh issue create --title t --body \"\$(cat <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF
)\"" "$WT_REPO"

# -------------------------------------------------------------------------
# Non-shell interpreter heredoc bodies must NOT be scanned for shell write
# idioms in the write-confinement tier (#6353).
#
# HISTORY: is_interpreter_opener() (#5351, refined here) put
# python[0-9.]*/perl/ruby/node/nodejs in the SAME "leave heredoc body visible
# to the write-idiom scan" bucket as real shell interpreters
# (bash/sh/zsh/dash/ksh). `>`/`>=`/`<`/`<=` is a live write/read redirect
# ONLY in real shell syntax -- in Python/Perl/Ruby/JS source those same bytes
# are ordinary comparison operators. Leaving those languages' heredoc bodies
# unmasked bought no real protection (their actual writes go through
# language-level APIs this command-word scanner never parses regardless)
# while manufacturing a false worktree-write-confinement DENY on completely
# ordinary code such as `if len(affected) > 20:` -- exactly the production
# repro this issue was filed from (a read-only klayout/Python DRC sanity
# script, denied on a computed write target of "20:").
#
# #6353 narrows extract_write_targets()'s OWN call into
# mask_heredoc_bodies_selective() to shell_only=1, so a quoted-delimiter
# heredoc fed to python/perl/ruby/node is masked exactly like an inert `cat`
# body for THIS scan -- while bash/sh/zsh/dash/ksh keep the #5351 behavior
# (their heredoc bodies stay visible, since a `>` there IS a live redirect).

# (a) Python: the exact repro shape -- a `>` comparison inside an `if` guard,
#     no write idiom of any kind in the body -- must ALLOW, not manufacture a
#     phantom "20:" write target.
assert_allow "write-confinement (#6353): python heredoc body with a '>' comparison (not a redirect) allows" \
    "python3 - <<'EOF'
affected = []
if len(affected) > 20:
    print(\"many\")
EOF" "$WT_REPO"

# (b) Python: '>=' comparison, same class.
assert_allow "write-confinement (#6353): python heredoc body with a '>=' comparison allows" \
    "python - <<'EOF'
count = 5
if count >= 20:
    print(\"big\")
EOF" "$WT_REPO"

# (c) Perl: '<' comparison.
assert_allow "write-confinement (#6353): perl heredoc body with a '<' comparison allows" \
    "perl <<'EOF'
my \$n = 5;
if (\$n < 20) { print \"small\n\"; }
EOF" "$WT_REPO"

# (d) Ruby: '<=' comparison.
assert_allow "write-confinement (#6353): ruby heredoc body with a '<=' comparison allows" \
    "ruby <<'EOF'
n = 5
if n <= 20
  puts \"small\"
end
EOF" "$WT_REPO"

# (e) Node/nodejs: '>' comparison.
assert_allow "write-confinement (#6353): node heredoc body with a '>' comparison allows" \
    "node <<'EOF'
const n = 5;
if (n > 20) { console.log(\"big\"); }
EOF" "$WT_REPO"
assert_allow "write-confinement (#6353): nodejs heredoc body with a '>' comparison allows" \
    "nodejs <<'EOF'
const n = 5;
if (n > 20) { console.log(\"big\"); }
EOF" "$WT_REPO"

# (f) REGRESSION CONTROL (#5351 must not regress): a genuine shell write
#     idiom inside a bash/sh-interpreter-fed heredoc body targeting the main
#     checkout must still DENY -- shell_only=1 only removes the non-shell
#     interpreters from the "leave visible" bucket, bash/sh/zsh/dash/ksh keep
#     the exact #5351 behavior.
assert_deny "write-confinement (#6353 control, #5351 no-regression): write inside a 'bash <<EOF ... EOF' interpreter-fed heredoc body still denies" \
    "bash <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"
assert_deny "write-confinement (#6353 control, #5351 no-regression): write inside a 'sh <<EOF ... EOF' interpreter-fed heredoc body still denies" \
    "sh <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"

# Safety-floor regression (issue's own AC): a genuinely smuggled dangerous
# command inside REAL command substitution (not a quoted heredoc at all)
# must still hard-deny -- this file's #3679/#4178 catastrophic-tier
# protection (strip_literal_text()'s `$(`-aware redaction floor,
# ~line 1315-1318) is completely untouched by this issue's fix; neither
# mask_heredoc_bodies() nor resolve_var() ever run on the ALWAYS_BLOCK scan.
assert_deny "write-confinement (#4881 regression): smuggled force-push via \$(...) command substitution (not a quoted heredoc) still hard-denies" \
    "git commit -m \"\$(git push --force origin main)\""

# -------------------------------------------------------------------------
# UNQUOTED-delimiter heredoc BODY prose containing a literal '>' must not be
# misread as a shell redirect operator by the write-confinement scan (#7247).
#
# HISTORY: mask_heredoc_bodies_selective() masked a quoted-delimiter body
# unconditionally (#5351/#6353) but left EVERY unquoted-delimiter body fully
# visible, because the outer shell expands $(...)/backticks while building it
# (#5779/#5781). That default is correct, but a plain `cat <<EOF ... EOF`
# heredoc consumed by a non-interpreter sink (no `$(`/backtick capture at
# all -- the shape mask_unquoted_cat_heredoc_bodies()/#6056 does not reach,
# since it requires a text-data-flag capture) left ordinary markdown/prose
# lines containing a bare '>' (e.g. "rotting >=3d, clean" -- a "greater than"
# comparison, not shell syntax) fully exposed to the `>`/`>>` write-idiom
# scan. That manufactured a SECOND, bogus redirect: `>` followed by target
# "=3d,", which was then cwd-joined and false-denied as a
# worktree-write-confinement bypass -- even though the command performs no
# write outside its one, already-literal target (or no write at all).

# 1. Exact minimal repro from the issue: no external redirect at all, body
#    prose alone manufactures the phantom target pre-fix.
assert_allow "write-confinement (#7247): unquoted cat-heredoc body containing '>=' prose, no external redirect, allows" \
    "cat <<EOF
rotting >=3d, clean
EOF" "$WT_REPO"

# 2. The real Champion idiom cited in the issue: a genuine, already-literal
#    /tmp write target PLUS body prose containing '>='. Must allow -- the one
#    real target is outside the repo, and the body must not manufacture a
#    second, in-repo one.
assert_allow "write-confinement (#7247): 'cat > /tmp/... <<EOF ... EOF' with '>=' body prose allows (Champion digest idiom)" \
    "cat > /tmp/loom-test-$$-7247-digest.md <<EOF
rotting >=3d, clean
| col1 | col2 |
|---|---|
EOF" "$WT_REPO"

# 3. Not cat-specific: the same shape through a different non-interpreter
#    sink (tee) also allows -- unlike mask_unquoted_cat_heredoc_bodies()
#    (#6056), this narrowing is not gated on the consuming command being a
#    literal `cat` captured into a text-data flag.
assert_allow "write-confinement (#7247): 'tee /tmp/... <<EOF ... EOF' with '>=' body prose allows (non-cat sink)" \
    "tee /tmp/loom-test-$$-7247-tee.md <<EOF
rotting >=3d, clean
EOF" "$WT_REPO"

# 4. Quoted-delimiter control: already allowed pre-fix (mask_heredoc_bodies_
#    selective()'s original branch) -- regression lock, must still allow.
assert_allow "write-confinement (#7247 control): quoted-delimiter cat heredoc with '>=' body prose still allows" \
    "cat > /tmp/loom-test-$$-7247-quoted.md <<'EOF'
rotting >=3d, clean
EOF" "$WT_REPO"

# 5. Non-shell-interpreter, UNQUOTED delimiter: a python heredoc body with an
#    ordinary '>' comparison, unquoted delimiter (the #6353 tests above only
#    cover the QUOTED-delimiter variant) -- must also allow, since python is
#    not a shell interpreter for shell_only=1 purposes.
assert_allow "write-confinement (#7247): python heredoc body with unquoted delimiter and a '>' comparison allows" \
    "python3 - <<EOF
affected = []
if len(affected) > 20:
    print(\"many\")
EOF" "$WT_REPO"

# --- CRITICAL SAFETY REGRESSION: a genuine embedded write must still deny ---
# 6. An unquoted heredoc body containing a REAL \$(...) command substitution
#    that itself performs a write into the main checkout must stay fully
#    visible and still deny -- _heredoc_body_expansion_free() disqualifies
#    the body from masking the instant a live \$( is present, so this can
#    only ever NARROW the scan, never blind it to an actual embedded write.
assert_deny "write-confinement (#7247 SAFETY): unquoted heredoc body with a live \$(...) write into the main checkout still denies" \
    "cat > /tmp/loom-test-$$-7247-evil.md <<EOF
\$(echo pwned > $WT_REPO/defaults/hooks/evil.sh)
EOF" "$WT_REPO"

# 7. Same safety floor via an unescaped backtick command substitution.
assert_deny "write-confinement (#7247 SAFETY): unquoted heredoc body with a live backtick-substitution write into the main checkout still denies" \
    "cat > /tmp/loom-test-$$-7247-evil2.md <<EOF
\`echo pwned > $WT_REPO/defaults/hooks/evil2.sh\`
EOF" "$WT_REPO"

# 8. Regression control: an unquoted heredoc fed to a REAL shell interpreter
#    (bash), containing a genuine write into the main checkout, must still
#    deny -- the new masking never applies when is_interpreter_opener()
#    recognizes the opener, regardless of delimiter quoting.
assert_deny "write-confinement (#7247 control, #5351/#6353 no-regression): unquoted 'bash <<EOF ... EOF' with a real write into the main checkout still denies" \
    "bash <<EOF
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"

# -------------------------------------------------------------------------
# #7421: unquoted-delimiter heredoc body that ALSO embeds one harmless,
# single-line `$(...)` command substitution elsewhere in the SAME body must
# not lose #7247's masking for the rest of the body's prose lines.
#
# HISTORY: #7247's fix (_heredoc_body_expansion_free()) disqualified masking
# for the ENTIRE heredoc body the instant ANY single line anywhere in it
# contained `$(`/backtick -- even a provably self-contained, harmless one
# like `$(date -u +%Y-%m-%dT%H:%M:%SZ)` that itself performs no write. That
# left every OTHER prose line in that same multi-paragraph body (a realistic
# shape for Champion's own "Merge-Risk Hold Digest" maintenance, #6720/
# #6851/#7020) fully exposed to the `>`/`>>` write-idiom scan, so an
# unrelated later line's bare '>=' comparison (e.g. "rotting >=3d") was
# misread as a second, phantom redirect and cwd-joined into a bogus
# worktree-write-confinement DENY -- reproduced verbatim from a real
# .loom/logs/guard-decisions.log entry cited in the issue.
assert_allow "write-confinement (#7421): unquoted heredoc body with a harmless single-line \$(date ...) PLUS a later '>=' prose line allows (Champion digest idiom)" \
    "cat > /tmp/loom-test-$$-7421-digest.md <<EOF
# Merge-Risk Hold Digest

**Last updated**: \$(date -u +%Y-%m-%dT%H:%M:%SZ)
**Aggregate**: Merge-risk holds: 3 open PR(s) -- 2 conflicting (1 rotting >=3d, 1 clean)
EOF" "$WT_REPO"

# Same shape, but the earlier \$(...) itself carries a leading '>' style
# comparison inside its own argument text (arithmetic-looking), confirming
# the narrowing is about WHICH LINE carries the live span, not about
# skipping the whole-body check outright.
assert_allow "write-confinement (#7421): unquoted heredoc, \$(...) line immediately followed by unrelated '>' prose line allows" \
    "cat > /tmp/loom-test-$$-7421-digest2.md <<EOF
Count: \$(echo 3)
Threshold check: 5 > 3, so continue
EOF" "$WT_REPO"

# --- CRITICAL SAFETY REGRESSION: a live write embedded in the SAME line as
# --- an otherwise-benign substitution must still deny.
assert_deny "write-confinement (#7421 SAFETY): a line containing both a harmless \$(date) AND a live \$(...) write into the main checkout still denies" \
    "cat > /tmp/loom-test-$$-7421-evil.md <<EOF
**Last updated**: \$(date -u +%Y-%m-%dT%H:%M:%SZ)
\$(echo pwned > $WT_REPO/defaults/hooks/evil7421.sh)
EOF" "$WT_REPO"

# --- CRITICAL SAFETY REGRESSION: a command substitution that genuinely
# --- SPANS multiple lines (opens on one line, closes on a later one) must
# --- keep EVERY line it spans visible, even when a harmless single-line
# --- \$(...) appears earlier in the same body.
assert_deny "write-confinement (#7421 SAFETY): a \$(...) command substitution spanning multiple lines, embedding a write into the main checkout on its closing line, still denies" \
    "cat > /tmp/loom-test-$$-7421-evil2.md <<EOF
**Last updated**: \$(date -u +%Y-%m-%dT%H:%M:%SZ)
\$(echo start
echo pwned > $WT_REPO/defaults/hooks/evil7421b.sh)
EOF" "$WT_REPO"

# --- CRITICAL SAFETY REGRESSION (#7425): a bare, unrelated "(...)" paren pair
# --- NESTED inside an already-open \$(...) must not close the live span
# --- early. _heredoc_mark_live_lines() only counted "\$("-prefixed opens
# --- against its depth counter, so a bare "(" inside the substitution's own
# --- text was never counted as an open -- but its matching ")" still
# --- decremented the depth counter, closing the tracked span one paren too
# --- soon. That let a genuine write on the substitution's real closing line
# --- fall outside the "live" span and get masked -- silently ALLOWED instead
# --- of denied.
assert_deny "write-confinement (#7425 SAFETY): a bare paren pair nested inside a live \$(...) does not close the span early, so a write on its real closing line still denies" \
    "cat > /tmp/loom-test-$$-7425-evil.md <<EOF
\$(echo (x)
echo pwned > $WT_REPO/defaults/hooks/evil7425.sh)
EOF" "$WT_REPO"

# -------------------------------------------------------------------------
# Tilde / $HOME expansion in the tracked `cd` ARGUMENT (#5315). Distinct from
# the #4382 block above (which expands the write TARGET): here the leading
# `~`/`$HOME` is on the `cd <dir>` prefix that seeds curcwd, resolved by
# expand_cd_arg() INSIDE the awk pass before curcwd is joined. Reported
# incident: `cd ~/GitHub/loom && ... > .loom/.daemon.pid` from a main-checkout
# cwd resolved the target as `.../loom/~/GitHub/loom/.loom/.daemon.pid` — the
# raw `cd ~/GitHub/loom` argument was joined onto curcwd with a LITERAL `~`
# mid-path instead of $HOME-expanded first.
#
# HOME_FIXTURE_OUTSIDE (defined above) is unrelated to WT_REPO, so a
# `cd ~ && write relative` that expands correctly lands OUTSIDE the checkout ->
# allow; the pre-#5315 literal-`~` join kept it under WT_REPO -> deny. The
# allow/deny flip is what proves the expansion actually happened.
assert_allow_env "write-confinement (#5315): 'cd ~ && > relative' expands ~ to \$HOME, landing outside the checkout allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cd ~ && echo x > f.sh" "$WT_REPO"
assert_allow_env "write-confinement (#5315): 'cd ~/sub && > relative' expands ~/ to \$HOME/sub, outside the checkout allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cd ~/sub && echo x > f.sh" "$WT_REPO"
# Exact reported shape: multi-segment `~/...` cd prefix + a relative
# .loom/.daemon.pid write. With HOME outside the checkout it now resolves out
# of tree (allow); pre-fix the literal-`~` mis-join kept it in tree (deny).
assert_allow_env "write-confinement (#5315): reported shape 'cd ~/GitHub/loom && printf > .loom/.daemon.pid' expands, allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cd ~/GitHub/loom && printf x > .loom/.daemon.pid" "$WT_REPO"
assert_allow_env "write-confinement (#5315): 'cd \$HOME && > relative' expands bare \$HOME, outside the checkout allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    'cd $HOME && echo x > f.sh' "$WT_REPO"
assert_allow_env "write-confinement (#5315): 'cd \$HOME/sub && > relative' expands \$HOME/, outside the checkout allows" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    'cd $HOME/sub && echo x > f.sh' "$WT_REPO"

# No blanket allow: if the expanded cd lands the relative write BACK inside the
# main checkout, it still denies exactly like any other in-tree write (mirrors
# the #4382 write-target counterpart). Proves expansion uses the guard's own
# process $HOME, not a `HOME=` token scanned from the command text.
assert_deny_env "write-confinement (#5315): 'cd ~ && > relative' whose \$HOME IS the main checkout still denies" \
    "HOME=$WT_REPO" \
    "cd ~ && echo x > defaults/hooks/f.sh" "$WT_REPO"

# Quoted / escaped tildes are NOT tilde-expanded by a real shell, so the cd
# stays literal/repo-relative -> the relative write stays under the main
# checkout -> deny (with HOME OUTSIDE, an erroneous expansion would have
# allowed, so deny proves the token was left literal).
assert_deny_env "write-confinement (#5315): 'cd '\''~'\'' && > relative' (single-quoted tilde stays literal) still denies" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cd '~' && echo x > f.sh" "$WT_REPO"
assert_deny_env "write-confinement (#5315): 'cd \\~ && > relative' (backslash-escaped tilde stays literal) still denies" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cd \~ && echo x > f.sh" "$WT_REPO"

# ~user / ~user/rest in a cd argument is DELIBERATELY left unresolved inside awk
# (fail-closed: joined repo-relative -> classified in-tree -> deny), rather than
# resolved via a shell-injection-prone getent/dscl lookup. With HOME OUTSIDE, an
# (unwanted) expansion would land outside and allow; the deny confirms the
# fail-closed fallback. See the #5315 DECISION note in guard-destructive-generic.sh.
assert_deny_env "write-confinement (#5315): 'cd ~user && > relative' (~user left unresolved, fail-closed) still denies" \
    "HOME=$HOME_FIXTURE_OUTSIDE" \
    "cd ~${CURRENT_UNIX_USER} && echo x > f.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# Quoted write targets are still classified as ABSOLUTE (#4926).
#
# extract_write_targets() emits a token with its quote characters preserved
# VERBATIM (qsplit's contract, #3755). A quoted absolute path -- '/main/evil'
# or "/main/evil" -- therefore starts with a quote character, not `/`, so the
# `[[ … == /* ]]` classification called it RELATIVE and cwd-prefixed it into a
# location the write will never actually have. From a MAIN-CHECKOUT cwd that
# fabrication still happened to land inside the main checkout, so the deny
# fired by accident. From a LINKED-WORKTREE cwd -- the canonical builder setup
# -- the very same fabrication instead walked back into the acting worktree's
# OWN `.loom-managed` sentinel and was silently ALLOWED, defeating the headline
# #4178 protection with one pair of quotes (the same masked-allow shape as the
# unresolved-`$` bypass fixed by #4921/#4927, reached through quoting instead).
#
# Every write idiom the unquoted fixtures above cover, in BOTH quote styles,
# from BOTH cwd modes.
for _q4926 in "'" '"'; do
    assert_deny "write-confinement (#4926): CWD=main checkout, ${_q4926}-quoted echo > main-checkout path denies" \
        "echo x > ${_q4926}$WT_REPO/defaults/hooks/f.sh${_q4926}" "$WT_REPO"
    assert_deny "write-confinement (#4926): CWD=main checkout, ${_q4926}-quoted echo >> main-checkout path denies" \
        "echo x >> ${_q4926}$WT_REPO/defaults/hooks/f.sh${_q4926}" "$WT_REPO"
    assert_deny "write-confinement (#4926): CWD=main checkout, ${_q4926}-quoted tee main-checkout path denies" \
        "echo x | tee ${_q4926}$WT_REPO/defaults/hooks/f.sh${_q4926}" "$WT_REPO"
    assert_deny "write-confinement (#4926): CWD=main checkout, ${_q4926}-quoted sed -i on main-checkout path denies" \
        "sed -i 's/a/b/' ${_q4926}$WT_REPO/defaults/hooks/f.sh${_q4926}" "$WT_REPO"
    assert_deny "write-confinement (#4926): CWD=main checkout, ${_q4926}-quoted cp destination in main checkout denies" \
        "cp /tmp/a.sh ${_q4926}$WT_REPO/defaults/hooks/f.sh${_q4926}" "$WT_REPO"
    assert_deny "write-confinement (#4926): CWD=main checkout, ${_q4926}-quoted mv destination in main checkout denies" \
        "mv /tmp/a.sh ${_q4926}$WT_REPO/defaults/hooks/f.sh${_q4926}" "$WT_REPO"

    # These twelve are the actual bypass: every one of them ALLOWED pre-#4926.
    assert_deny "write-confinement (#4926): CWD=linked worktree, ${_q4926}-quoted echo > main-checkout path denies" \
        "echo x > ${_q4926}$WT_REPO_LINKED/defaults/hooks/f.sh${_q4926}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4926): CWD=linked worktree, ${_q4926}-quoted echo >> main-checkout path denies" \
        "echo x >> ${_q4926}$WT_REPO_LINKED/defaults/hooks/f.sh${_q4926}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4926): CWD=linked worktree, ${_q4926}-quoted tee main-checkout path denies" \
        "echo x | tee ${_q4926}$WT_REPO_LINKED/defaults/hooks/f.sh${_q4926}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4926): CWD=linked worktree, ${_q4926}-quoted sed -i on main-checkout path denies" \
        "sed -i 's/a/b/' ${_q4926}$WT_REPO_LINKED/defaults/hooks/f.sh${_q4926}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4926): CWD=linked worktree, ${_q4926}-quoted cp destination in main checkout denies" \
        "cp /tmp/a.sh ${_q4926}$WT_REPO_LINKED/defaults/hooks/f.sh${_q4926}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4926): CWD=linked worktree, ${_q4926}-quoted mv destination in main checkout denies" \
        "mv /tmp/a.sh ${_q4926}$WT_REPO_LINKED/defaults/hooks/f.sh${_q4926}" "$WT_LINKED_DIR"
done
unset _q4926

# Sibling-allow checks: quote removal changes only the absolute/relative
# CLASSIFICATION -- it must never widen the containment test itself, so a
# quoted target genuinely inside the worktree, or in /tmp, still allows.
assert_allow "write-confinement (#4926): CWD=linked worktree, double-quoted write inside the worktree allows" \
    "echo x > \"$WT_LINKED_DIR/src/f.sh\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4926): CWD=linked worktree, single-quoted write to /tmp allows" \
    "echo x > '/tmp/loom-test-$$-quoted.sh'" "$WT_LINKED_DIR"

# Regression guard for the #4382 / #4921 contracts: a file genuinely named
# literally `$X` or `~` (single-quoted or backslash-escaped) is NOT an
# expansion -- strip_target_quoting() removes the quote characters but leaves
# `$`/`~` untouched, so these keep resolving as plain relative literals
# (allowed here, since they land inside the worktree the write runs from) and
# still deny when that relative literal sits under the main checkout.
assert_allow "write-confinement (#4926): CWD=linked worktree, single-quoted literal '\$X' filename allows (not a \$-expansion)" \
    "echo x > '\$X'" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4926): CWD=linked worktree, backslash-escaped literal \\\$X filename allows (not a \$-expansion)" \
    "echo x > \\\$X" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4926): CWD=linked worktree, single-quoted literal '~evil' filename allows (not tilde-expanded)" \
    "echo x > '~evil'" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4926): CWD=linked worktree, single-quoted literal '\$X' filename UNDER the main checkout still denies" \
    "echo x > '$WT_REPO_LINKED/defaults/hooks/\$X'" "$WT_LINKED_DIR"

# Unbalanced/unterminated quote: strip_target_quoting() reports failure and the
# caller falls back to the raw, quote-preserved token -- i.e. today's verdict,
# unchanged in BOTH directions. From a main-checkout cwd the raw token is still
# read as relative and cwd-joined back inside the main checkout (deny); from a
# linked-worktree cwd the same fabrication still lands in the worktree's own
# sentinel (allow). The second case is NOT a regression -- it was already an
# allow pre-#4926; it pins that the fallback never widens a deny into an allow
# and never narrows an allow into a deny.
assert_deny "write-confinement (#4926): CWD=main checkout, unbalanced leading single-quote keeps today's deny" \
    "echo x > '$WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
assert_allow "write-confinement (#4926): CWD=linked worktree, unbalanced leading single-quote keeps today's allow" \
    "echo x > '$WT_REPO_LINKED/defaults/hooks/f.sh" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# Quote-aware whitespace masking (#4934) -- mask_ws() in extract_write_targets().
#
# A quoted write target containing a literal space (e.g.
# `echo x > '/main/checkout/evil file.sh'`) was tokenized by the plain
# `split(seg, toks, /[ \t]+/)` whitespace split into TWO fragments; only the
# FIRST fragment (carrying a dangling, unterminated quote) was ever used as
# the write target. strip_target_quoting() correctly reported that dangling
# quote as unbalanced and fell back to the raw fragment (#4926's "never widen
# a deny into an allow" contract) -- but the fallback fragment itself was then
# misclassified as a RELATIVE path and cwd-joined into the acting worktree,
# turning what should be a main-checkout DENY into a false ALLOW from a
# linked-worktree cwd (the canonical builder setup). mask_ws() fixes the
# tokenizer itself so a quoted spaced path yields exactly one token.
for _q4934 in "'" '"'; do
    assert_deny "write-confinement (#4934): CWD=main checkout, ${_q4934}-quoted spaced echo > main-checkout path denies" \
        "echo x > ${_q4934}$WT_REPO/defaults/hooks/evil file.sh${_q4934}" "$WT_REPO"
    assert_deny "write-confinement (#4934): CWD=main checkout, ${_q4934}-quoted spaced echo >> main-checkout path denies" \
        "echo x >> ${_q4934}$WT_REPO/defaults/hooks/evil file.sh${_q4934}" "$WT_REPO"
    assert_deny "write-confinement (#4934): CWD=main checkout, ${_q4934}-quoted spaced tee main-checkout path denies" \
        "echo x | tee ${_q4934}$WT_REPO/defaults/hooks/evil file.sh${_q4934}" "$WT_REPO"
    assert_deny "write-confinement (#4934): CWD=main checkout, ${_q4934}-quoted spaced sed -i on main-checkout path denies" \
        "sed -i 's/a/b/' ${_q4934}$WT_REPO/defaults/hooks/evil file.sh${_q4934}" "$WT_REPO"
    assert_deny "write-confinement (#4934): CWD=main checkout, ${_q4934}-quoted spaced cp destination in main checkout denies" \
        "cp /tmp/a.sh ${_q4934}$WT_REPO/defaults/hooks/evil file.sh${_q4934}" "$WT_REPO"
    assert_deny "write-confinement (#4934): CWD=main checkout, ${_q4934}-quoted spaced mv destination in main checkout denies" \
        "mv /tmp/a.sh ${_q4934}$WT_REPO/defaults/hooks/evil file.sh${_q4934}" "$WT_REPO"

    # The actual bypass (#4934): every one of these six ALLOWED pre-fix, from
    # a linked-worktree cwd -- exactly the #4178 protection's canonical mode.
    assert_deny "write-confinement (#4934): CWD=linked worktree, ${_q4934}-quoted spaced echo > main-checkout path denies" \
        "echo x > ${_q4934}$WT_REPO_LINKED/defaults/hooks/evil file.sh${_q4934}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4934): CWD=linked worktree, ${_q4934}-quoted spaced echo >> main-checkout path denies" \
        "echo x >> ${_q4934}$WT_REPO_LINKED/defaults/hooks/evil file.sh${_q4934}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4934): CWD=linked worktree, ${_q4934}-quoted spaced tee main-checkout path denies" \
        "echo x | tee ${_q4934}$WT_REPO_LINKED/defaults/hooks/evil file.sh${_q4934}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4934): CWD=linked worktree, ${_q4934}-quoted spaced sed -i on main-checkout path denies" \
        "sed -i 's/a/b/' ${_q4934}$WT_REPO_LINKED/defaults/hooks/evil file.sh${_q4934}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4934): CWD=linked worktree, ${_q4934}-quoted spaced cp destination in main checkout denies" \
        "cp /tmp/a.sh ${_q4934}$WT_REPO_LINKED/defaults/hooks/evil file.sh${_q4934}" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4934): CWD=linked worktree, ${_q4934}-quoted spaced mv destination in main checkout denies" \
        "mv /tmp/a.sh ${_q4934}$WT_REPO_LINKED/defaults/hooks/evil file.sh${_q4934}" "$WT_LINKED_DIR"
done
unset _q4934

# Sibling-allow: a quoted spaced path genuinely inside the acting worktree
# must still be allowed -- mask_ws() only narrows how a token is SPLIT, it
# must never widen the containment test itself (no over-blocking regression).
assert_allow "write-confinement (#4934): CWD=linked worktree, single-quoted spaced target inside the worktree allows" \
    "echo x > '$WT_LINKED_DIR/src/evil file.sh'" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4934): CWD=linked worktree, double-quoted spaced target inside the worktree allows" \
    "echo x > \"$WT_LINKED_DIR/src/evil file.sh\"" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# Whole-buffer quote masking for PLAIN multi-line quoted strings (#5157) --
# extract_write_targets() must not misread a `>` write-idiom byte sitting on
# a CONTINUATION line of an ordinary multi-line double/single-quoted shell
# string (no heredoc anywhere) as a live redirection target. Distinct from
# both #4245 (same-line quoted `>`) and #5000 (heredoc-BODY `>`): this covers
# a `>` character several PHYSICAL LINES into a plain `VAR="...\n...\n..."`
# assignment. Before this fix, mask_ws()/mask_gt() were still called per
# SEGMENT (after splitting the qsplit()-segmented buffer on "\n"), so a
# still-open quote spanning multiple physical lines reset to "unquoted" state
# at every embedded newline even though the shell never treats it that way --
# the confirmed #5157 occurrence-1 repro: a guard-test harness assigning a
# multi-line JSON/text payload to a shell variable, later only echoed/piped
# to a subprocess (never executed by the outer shell), was denied because a
# `> /path/to/pwned.txt`-shaped substring several lines into that assignment
# was misread as a real redirect target.
assert_allow "write-confinement (#5157): multi-line double-quoted VAR assignment with '>' on a continuation line allows" \
    "msg=\"line one
echo pwned > $WT_REPO/defaults/hooks/f.sh
line three\"
echo \"\$msg\"" "$WT_REPO"

assert_allow "write-confinement (#5157): same multi-line quoted VAR assignment from a linked-worktree cwd allows" \
    "msg=\"line one
echo pwned > $WT_REPO_LINKED/defaults/hooks/f.sh
line three\"
echo \"\$msg\"" "$WT_LINKED_DIR"

assert_allow "write-confinement (#5157): multi-line SINGLE-quoted VAR assignment with '>' on a continuation line allows" \
    "msg='line one
echo pwned > $WT_REPO/defaults/hooks/f.sh
line three'
echo \"\$msg\"" "$WT_REPO"

# Narrows, never widens: a REAL unquoted '>' write AFTER a multi-line quoted
# block in the same command must still deny.
assert_deny "write-confinement (#5157): real unquoted '>' write AFTER a multi-line quoted VAR assignment still denies" \
    "msg=\"line one
harmless > text
line three\"
echo pwned > $WT_REPO/defaults/hooks/g.sh" "$WT_REPO"

# ...and BEFORE it, in the same command.
assert_deny "write-confinement (#5157): real unquoted '>' write BEFORE a multi-line quoted VAR assignment still denies" \
    "echo pwned > $WT_REPO/defaults/hooks/h.sh
msg=\"line one
harmless > text
line three\"" "$WT_REPO"

# A genuine write inside the acting worktree, alongside an unrelated
# multi-line quoted block, must still allow (no over-widening the other
# direction either).
assert_allow "write-confinement (#5157): multi-line quoted VAR assignment plus a real write inside the worktree allows" \
    "msg=\"line one
harmless > text
line three\"
echo x > $WT_DIR/src/f.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# `>`/`>=` inside a quoted jq/python comparison expression, real-world `gh`/
# `python3` shapes (#6023).
#
# Distinct from #4245 (same-line quoted `>`, a `--body`/-m prose value) in
# that these are ordinary READ-ONLY `gh`/`python3` invocations whose quoted
# ARGUMENT happens to be a comparison expression (a jq filter, a Python
# inequality) rather than free-form prose -- confirming mask_gt()'s existing
# quote-tracking (toggling on every bare `"`, #4245) already covers this
# shape too, with no special-casing needed for `--jq`/`-c` specifically. Also
# distinct from #5515 (unquoted arithmetic/test-context `>`/`>=`) -- both
# operators here are genuinely inside a quoted span, not bare shell syntax.
#
# Repro 1: a `>` jq comparison, double-quoted with escaped inner quotes
# (`--jq "... > \"date\" ..."`), the exact shape from the issue's field
# incident (three false DENYs in one session on ordinary `gh pr list --jq`
# queries).
assert_allow "write-confinement (#6023): '>' inside a quoted jq comparison expression allows" \
    "gh pr list --repo owner/repo --state merged --limit 30 --jq \"[.[] | select(.mergedAt > \\\"2026-08-08\\\")] | length\"" "$WT_REPO"

# Same repro split across two physical lines via a trailing `\` line
# continuation -- the literal multi-line form shown in the issue -- must
# allow identically (mirrors the #5157 whole-buffer masking: an embedded
# newline inside qsplit()'s copied span does not reset quote tracking).
assert_allow "write-confinement (#6023): '>' inside a quoted jq comparison, split across a backslash line continuation, allows" \
    "gh pr list --repo owner/repo --state merged --limit 30 \\
  --jq \"[.[] | select(.mergedAt > \\\"2026-08-08\\\")] | length\"" "$WT_REPO"

# Repro 2: a `>=` Python inequality, single-quoted operands nested inside a
# multi-line `python3 -c \"...\"` program -- the second field-incident shape,
# which previously manufactured a phantom write target of the literal `=`
# (the exact #5515-era failure mode, but reached here via genuine quoting
# rather than an unquoted arithmetic context).
assert_allow "write-confinement (#6023): '>=' inside a quoted multi-line python3 -c inequality allows" \
    "python3 -c \"
import json,sys
rows=json.load(sys.stdin)
n=sum(1 for p in rows if p['mergedAt'][:16] >= '2026-08-11T06:00')
print(n)
\"" "$WT_REPO"

# Narrows, never widens: a REAL unquoted '>' redirect immediately AFTER
# either quoted expression's closing quote must still deny.
assert_deny "write-confinement (#6023): real unquoted '>' redirect right after a quoted jq comparison still denies" \
    "gh pr list --repo owner/repo --state merged --limit 30 --jq \"[.[] | select(.mergedAt > \\\"2026-08-08\\\")] | length\" > $WT_REPO/defaults/hooks/f6023a.sh" "$WT_REPO"
assert_deny "write-confinement (#6023): real unquoted '>' redirect right after a quoted multi-line python3 -c inequality still denies" \
    "python3 -c \"
import json,sys
rows=json.load(sys.stdin)
n=sum(1 for p in rows if p['mergedAt'][:16] >= '2026-08-11T06:00')
print(n)
\" > $WT_REPO/defaults/hooks/f6023b.sh" "$WT_REPO"

# -------------------------------------------------------------------------
# Quoted `cd` ARGUMENT (not the write target) is still classified as ABSOLUTE
# (#4933). extract_write_targets()'s awk `cd` handler builds `curcwd` from
# toks[2] verbatim (qsplit's contract) -- a quoted absolute `cd` argument
# ('/main/checkout' or "/main/checkout") therefore starts with a quote
# character, not `/`, so the `toks[2] ~ /^\//` test called it RELATIVE and
# joined it onto the current curcwd instead of recognizing it as absolute.
# From a LINKED-WORKTREE cwd -- the canonical builder setup -- that
# fabrication ("<worktree>/'<main>'") walks straight back into the acting
# worktree's own `.loom-managed` sentinel, silently ALLOWING a write that
# should be denied. This is the SAME masked-allow shape as #4926, reached
# through the `cd` argument instead of the write target -- #4926's
# strip_target_quoting() cannot reach it because the decision is made
# entirely inside awk, before the shell layer ever sees a target.
#
# Mirrors the unquoted `cd $MAIN && ...` (#4210) fixture, every write idiom,
# both quote styles, from a linked-worktree cwd -- these all ALLOWED
# pre-#4933.
for _q4933 in "'" '"'; do
    assert_deny "write-confinement (#4933): CWD=linked worktree, cd ${_q4933}-quoted \$MAIN && relative echo > write denies" \
        "cd ${_q4933}$WT_REPO_LINKED${_q4933} && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4933): CWD=linked worktree, cd ${_q4933}-quoted \$MAIN && relative echo >> write denies" \
        "cd ${_q4933}$WT_REPO_LINKED${_q4933} && echo x >> defaults/hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4933): CWD=linked worktree, cd ${_q4933}-quoted \$MAIN && relative tee write denies" \
        "cd ${_q4933}$WT_REPO_LINKED${_q4933} && echo x | tee defaults/hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4933): CWD=linked worktree, cd ${_q4933}-quoted \$MAIN && relative sed -i write denies" \
        "cd ${_q4933}$WT_REPO_LINKED${_q4933} && sed -i 's/a/b/' defaults/hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4933): CWD=linked worktree, cd ${_q4933}-quoted \$MAIN && relative cp destination denies" \
        "cd ${_q4933}$WT_REPO_LINKED${_q4933} && cp /tmp/a.sh defaults/hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#4933): CWD=linked worktree, cd ${_q4933}-quoted \$MAIN && relative mv destination denies" \
        "cd ${_q4933}$WT_REPO_LINKED${_q4933} && mv /tmp/a.sh defaults/hooks/f.sh" "$WT_LINKED_DIR"
done
unset _q4933

# Sibling-allow checks: a quoted `cd` argument that genuinely lands inside the
# worktree, or in /tmp, must still allow -- quote removal changes only the
# absolute/relative CLASSIFICATION of the `cd` argument, never the
# containment test itself.
assert_allow "write-confinement (#4933): CWD=linked worktree, cd single-quoted own-worktree path && relative write inside worktree allows" \
    "cd '$WT_LINKED_DIR' && echo x > src/f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4933): CWD=linked worktree, cd double-quoted /tmp && relative write allows" \
    "cd \"/tmp\" && echo x > loom-test-$$-cdquoted.sh" "$WT_LINKED_DIR"

# Unbalanced/unterminated quote in the `cd` argument: the classification copy
# falls back UNCHANGED (still starts with a quote character, not `/`), so this
# keeps today's verdict, never widening a deny into an allow. From a
# linked-worktree cwd the fabricated relative join still lands back inside the
# worktree's own sentinel -- an allow unchanged pre/post-#4933 (NOT a
# regression; mirrors #4926's identical fallback contract for the target
# side).
assert_allow "write-confinement (#4933): CWD=linked worktree, unbalanced leading single-quote in cd argument keeps today's allow" \
    "cd '$WT_REPO_LINKED && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"

# Quote CONTEXT must survive into the shell layer (#4933 review regression
# guard). The awk `cd` handler classifies on a quote-STRIPPED copy but must
# keep building `curcwd` from the RAW, quote-preserved token, because `curcwd`
# is the only value threaded to the shell layer as `_wcwd` and the
# unresolved-`$` detector there (mark_expandable_dollars, #4921/#4927) needs
# the quote characters to tell a LITERAL `$` inside a single-quoted span from
# an EXPANDABLE one. An earlier iteration of this fix stripped the quotes
# BEFORE building curcwd, which made every `$` in the last `cd` segment look
# expandable and turned these single-quoted-literal cases into false denies.
#
# `cd '$FOO' && <relative write>` -- the shell never expands a single-quoted
# `$`, so this really is a cwd-relative directory named `$FOO` inside the
# acting worktree: ALLOW (the same "deliberately NOT denied" carve-out the
# #4926 literal-'$X'-filename fixtures above pin for the target side).
assert_allow "write-confinement (#4933): CWD=linked worktree, cd single-quoted literal '\$FOO' && relative write allows (literal \$, not an expansion)" \
    "cd '\$FOO' && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4933): CWD=linked worktree, cd backslash-escaped literal \\\$FOO && relative write allows (literal \$, not an expansion)" \
    "cd \\\$FOO && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#4933): CWD=linked worktree, cd single-quoted literal '\$FOO' && relative tee write allows" \
    "cd '\$FOO' && echo x | tee defaults/hooks/f.sh" "$WT_LINKED_DIR"

# ...and the EXPANDABLE counterparts are unchanged: a bare or double-quoted
# `$` in the tracked `cd` argument is a cwd this guard cannot resolve, so the
# relative write that follows still fails CLOSED (#4921/#4927). These pin that
# the regression fix above does not widen the unresolved-`$` deny into an
# allow.
assert_deny "write-confinement (#4933): CWD=linked worktree, cd double-quoted expandable \"\$MAIN\" && relative write still denies" \
    "cd \"\$MAIN\" && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4933): CWD=linked worktree, cd bare expandable \$MAIN && relative write still denies" \
    "cd \$MAIN && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4933): CWD=linked worktree, cd \${MAIN} brace-expandable && relative write still denies" \
    "cd \${MAIN} && echo x > defaults/hooks/f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#4933): CWD=linked worktree, cd double-quoted expandable \"\$MAIN\" && relative tee write still denies" \
    "cd \"\$MAIN\" && echo x | tee defaults/hooks/f.sh" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# PARTIALLY quoted absolute `cd` argument -- e.g. `'<main>'/defaults`, the
# quote closing MID-TOKEN rather than at its end -- is still classified as
# ABSOLUTE (#5363, a residual #4933/#4926 shape found during Judge review of
# PR #4941). The #4933 fix (cdqc/cdlen leading-and-matching-trailing-quote
# strip) only recognized a FULLY quoted argument ('/abs/path', "/abs/path");
# a partially quoted one still starts with a quote character, still fails
# the `~ /^\//` test, and was still misclassified as RELATIVE -- joined onto
# curcwd instead of replacing it. From a LINKED-WORKTREE cwd that
# fabrication walks straight back into the acting worktree's own
# `.loom-managed` sentinel and the write is silently ALLOWED -- the same
# masked-allow shape as #4933/#4926, reached through a partially- rather
# than fully-quoted `cd` argument.
#
# Verified NOT a regression from #4933/#4941: this shape ALLOWed on both the
# pre- and post-#4933/#4941 trees -- #4933 narrowed the surface (fixed the
# fully-quoted case, probe C in #5363) but never touched this one (probe A).
for _q5363 in "'" '"'; do
    assert_deny "write-confinement (#5363): CWD=linked worktree, cd ${_q5363}-PARTIALLY-quoted \$MAIN/defaults && relative echo > write denies (probe A)" \
        "cd ${_q5363}$WT_REPO_LINKED${_q5363}/defaults && echo x > hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#5363): CWD=linked worktree, cd ${_q5363}-PARTIALLY-quoted \$MAIN/defaults && relative tee write denies" \
        "cd ${_q5363}$WT_REPO_LINKED${_q5363}/defaults && echo x | tee hooks/f.sh" "$WT_LINKED_DIR"
    assert_deny "write-confinement (#5363): CWD=linked worktree, cd ${_q5363}-PARTIALLY-quoted \$MAIN/defaults && relative sed -i write denies" \
        "cd ${_q5363}$WT_REPO_LINKED${_q5363}/defaults && sed -i 's/a/b/' hooks/f.sh" "$WT_LINKED_DIR"
done
unset _q5363

# Sibling regression guard (probe B in #5363): a `cd` argument that starts
# UNQUOTED (so it already starts with `/` and classified correctly even
# before this fix) but has a quoted SUFFIX must stay denied -- pin that the
# #5363 fix does not disturb this already-correct shape.
assert_deny "write-confinement (#5363 regression guard, probe B): CWD=linked worktree, cd \$MAIN/\"defaults\" (unquoted prefix, quoted suffix) && relative write denies" \
    "cd $WT_REPO_LINKED/\"defaults\" && echo x > hooks/f.sh" "$WT_LINKED_DIR"

# Sibling-allow check: a partially-quoted `cd` argument that genuinely lands
# INSIDE the acting worktree must still allow -- the fix changes only the
# absolute/relative CLASSIFICATION of the `cd` argument, never the
# containment test itself.
assert_allow "write-confinement (#5363): CWD=linked worktree, cd partially-quoted own-worktree path && relative write inside worktree allows" \
    "cd '$WT_LINKED_DIR'/src && echo x > f.sh" "$WT_LINKED_DIR"

# Unterminated quote in a would-be-partially-quoted `cd` argument:
# strip_cd_quoting() falls back to the RAW, unchanged token (still starting
# with a quote character, not `/`) whenever a quote is left open at
# end-of-token, so this keeps today's verdict -- an allow, unchanged
# pre/post-#5363 (same fallback contract as #4926/#4933).
assert_allow "write-confinement (#5363): CWD=linked worktree, unterminated quote in a would-be-partially-quoted cd argument keeps today's allow" \
    "cd '$WT_REPO_LINKED/defaults && echo x > hooks/f.sh" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# Single-angle `<` stdin redirection is NOT a write-target operand (#5369).
#
# extract_write_targets()'s tee / sed -i / cp-mv operand scans treated every
# non-flag token as a write-target candidate, including a `<` redirection
# operator and the file it reads FROM. Two symptoms, in opposite directions:
#
#   * false DENY (tee / sed -i): the bare `<` and its operand resolved
#     against curcwd into phantom `<repo>/<` and `<repo>/in` targets, so a
#     wholly out-of-tree command was denied as a #4178 confinement bypass.
#   * false ALLOW (cp / mv) -- the serious one: that branch takes the LAST
#     non-flag token as the destination, so a trailing `< /tmp/in` DISPLACED
#     the real destination and a copy/move INTO the protected main checkout
#     was waved through. That is a confinement escape, not just noise.
#
# Sibling of #5232/#5233 (the `<<`/`<<-`/`<<<` heredoc half of the same
# defect class), deliberately kept disjoint from it: this exclusion matches
# only a SINGLE leading `<`, and heredoc opener tokens are left to the
# pre-tokenization heredoc machinery.

# --- false DENY, now allowed (both targets are wholly out-of-tree) ---
assert_allow "write-confinement (#5369): tee with a trailing '< /tmp/in' stdin redirect allows" \
    "tee /tmp/f.md < /tmp/in" "$WT_REPO"
assert_allow "write-confinement (#5369): sed -i with a trailing '< /tmp/in' stdin redirect allows" \
    "sed -i 's/a/b/' /tmp/z.sh < /tmp/in" "$WT_REPO"
assert_allow "write-confinement (#5369): attached-form '</tmp/in' stdin redirect on tee allows" \
    "tee /tmp/f.md </tmp/in" "$WT_REPO"
assert_allow "write-confinement (#5369): fd-prefixed '0< /tmp/in' stdin redirect on tee allows" \
    "tee /tmp/f.md 0< /tmp/in" "$WT_REPO"

# --- false ALLOW, now denied (the confinement escape this issue is about) ---
assert_deny "write-confinement (#5369): cp into the main checkout with a trailing '< /tmp/in' denies" \
    "cp /tmp/a $WT_REPO/defaults/hooks/p.sh < /tmp/in" "$WT_REPO"
assert_deny "write-confinement (#5369): mv into the main checkout with a trailing '< /tmp/in' denies" \
    "mv /tmp/a $WT_REPO/defaults/hooks/p.sh < /tmp/in" "$WT_REPO"
assert_deny "write-confinement (#5369): cp into the main checkout with an attached '</tmp/in' denies" \
    "cp /tmp/a $WT_REPO/defaults/hooks/p.sh </tmp/in" "$WT_REPO"
assert_deny "write-confinement (#5369): cp into the main checkout with a leading '< /tmp/in' operand denies" \
    "cp < /tmp/in /tmp/a $WT_REPO/defaults/hooks/p.sh" "$WT_REPO"

# --- control: same command WITHOUT the redirect is unchanged ---
assert_deny "write-confinement (#5369 control): cp into the main checkout with no redirect still denies" \
    "cp /tmp/a $WT_REPO/defaults/hooks/p.sh" "$WT_REPO"

# --- narrows, never widens: a REAL target alongside the redirect still denies ---
assert_deny "write-confinement (#5369): tee into the main checkout with a trailing '< /tmp/in' still denies" \
    "tee $WT_REPO/defaults/hooks/p.sh < /tmp/in" "$WT_REPO"
assert_deny "write-confinement (#5369): sed -i on a main-checkout file with a trailing '< /tmp/in' still denies" \
    "sed -i 's/a/b/' $WT_REPO/defaults/hooks/p.sh < /tmp/in" "$WT_REPO"
assert_deny "write-confinement (#5369): '< in' alongside a real '>' redirect into the main checkout still denies" \
    "cat < /tmp/in > $WT_REPO/defaults/hooks/p.sh" "$WT_REPO"

# --- no new escape vector: a QUOTED/ESCAPED literal filename that merely
# begins with `<` is not a redirection operator and must still be scanned as
# a write target (it stays relative, so it resolves into the main checkout).
assert_deny "write-confinement (#5369): single-quoted literal filename beginning with '<' is still a cp target" \
    "cp /tmp/a '<x'" "$WT_REPO"
assert_deny "write-confinement (#5369): double-quoted literal filename beginning with '<' is still a cp target" \
    "cp /tmp/a \"<x\"" "$WT_REPO"
assert_deny "write-confinement (#5369): backslash-escaped literal filename beginning with '<' is still a cp target" \
    "cp /tmp/a \\<x" "$WT_REPO"
assert_deny "write-confinement (#5369): quoted literal filename beginning with '<' is still a tee target" \
    "tee '<x'" "$WT_REPO"
assert_deny "write-confinement (#5369): quoted literal filename beginning with '<' is still a sed -i target" \
    "sed -i 's/a/b/' '<x'" "$WT_REPO"

# --- cd-tracking still threads through a command carrying a stdin redirect ---
assert_allow "write-confinement (#5369): cd <worktree> && tee relative target with '< /tmp/in' allows" \
    "cd $WT_DIR && tee f.sh < /tmp/in" "$WT_REPO"
assert_deny "write-confinement (#5369): cd <main root> && tee relative target with '< /tmp/in' denies" \
    "cd $WT_REPO/defaults && tee hooks/f.sh < /tmp/in" "$WT_REPO"

# -------------------------------------------------------------------------
# Numbered-fd output redirect is NOT a write-target operand (#6326).
#
# extract_write_targets()'s tee / sed -i / cp-mv operand scans treated a
# same-line numbered file-descriptor redirect (`2>/dev/null`, `2>&1`,
# `1>/tmp/x`, ...) as an ordinary non-flag token, including it as a candidate
# write-target argument. For cp/mv -- whose destination is the LAST non-flag
# token -- that phantom token DISPLACED the real destination, and because it
# does not start with `/` it was joined against curcwd and mis-resolved into
# the main checkout, producing a false DENY on a harmless `/tmp`-only write
# idiom that is one of the most common shell idioms in existence. Sibling of
# #5369 (the `<` stdin-redirect half of the same defect class) and #5232 (the
# heredoc-operator half): deliberately kept disjoint from both, matching only
# a `[0-9]+>`/`[0-9]+>>` token (at least one leading digit required) so a bare
# `>`/`>>` with NO leading digit is completely unaffected by this fix.

# --- repro from the issue: a harmless /tmp write with a trailing 2>/dev/null
# was denied quoting a bogus '<repo>/2>/dev/null' target ---
assert_allow "write-confinement (#6326): cp to /tmp with a trailing '2>/dev/null' allows" \
    "cp /bin/sleep /tmp/loom-test-$$-sleep-check 2>/dev/null" "$WT_REPO"
assert_allow "write-confinement (#6326 control): same cp with no trailing redirect already allows" \
    "cp /bin/sleep /tmp/loom-test-$$-sleep-check" "$WT_REPO"

# --- fd-to-fd dup (`2>&1`) must never be scanned as a path at all, distinct
# from the fd-to-file form (`2>/dev/null`) above ---
assert_allow "write-confinement (#6326): cp to /tmp with a trailing '2>&1' allows" \
    "cp /bin/sleep /tmp/loom-test-$$-sleep-check 2>&1" "$WT_REPO"

# --- other numbered fds and forms (1>, 2>>, spaced) ---
assert_allow "write-confinement (#6326): cp to /tmp with a trailing '1>/tmp/x' allows" \
    "cp /bin/sleep /tmp/loom-test-$$-sleep-check 1>/tmp/loom-test-$$-x" "$WT_REPO"
assert_allow "write-confinement (#6326): cp to /tmp with a trailing '2>>/tmp/x' (append) allows" \
    "cp /bin/sleep /tmp/loom-test-$$-sleep-check 2>>/tmp/loom-test-$$-x" "$WT_REPO"
assert_allow "write-confinement (#6326): sed -i on a /tmp file with a trailing '2>/dev/null' allows" \
    "sed -i 's/a/b/' /tmp/loom-test-$$-z.sh 2>/dev/null" "$WT_REPO"
assert_allow "write-confinement (#6326): tee to /tmp with a trailing '2>/dev/null' allows" \
    "tee /tmp/loom-test-$$-f.md 2>/dev/null" "$WT_REPO"
assert_allow "write-confinement (#6326): mv within /tmp with a trailing '2>/dev/null' allows" \
    "mv /tmp/loom-test-$$-a /tmp/loom-test-$$-b 2>/dev/null" "$WT_REPO"

# --- narrows, never widens: a REAL target that still resolves inside the main
# checkout must still deny, even with a trailing same-line numeric-fd redirect ---
assert_deny "write-confinement (#6326): cp into the main checkout with a trailing '2>/dev/null' still denies" \
    "cp /tmp/a $WT_REPO/defaults/hooks/p.sh 2>/dev/null" "$WT_REPO"
assert_deny "write-confinement (#6326): cp into the main checkout with a trailing '2>&1' still denies" \
    "cp /tmp/a $WT_REPO/defaults/hooks/p.sh 2>&1" "$WT_REPO"
assert_deny "write-confinement (#6326): sed -i on a main-checkout file with a trailing '2>/dev/null' still denies" \
    "sed -i 's/a/b/' $WT_REPO/defaults/hooks/p.sh 2>/dev/null" "$WT_REPO"
assert_deny "write-confinement (#6326 control): cp into the main checkout with no redirect still denies" \
    "cp /tmp/a $WT_REPO/defaults/hooks/p.sh" "$WT_REPO"

# --- no new escape vector: a bare `>`/`>>` with NO leading digit is
# completely outside this exclusion and keeps its existing (unchanged)
# behavior -- a relative destination it resolves is still scanned and still
# denies inside the main checkout ---
assert_deny "write-confinement (#6326): bare '>' with no leading digit is unaffected -- relative destination still denies" \
    "echo x > f.sh" "$WT_REPO"

# --- no new escape vector: a filename that merely ENDS in a digit, followed
# by whitespace then a separate bare '>' token, is two distinct tokens and
# must still be scanned as its own write target (not folded into the
# redirect operator it merely precedes) ---
assert_deny "write-confinement (#6326): a relative filename ending in a digit before a separate bare '>' redirect is still its own write target" \
    "tee file9 > /tmp/loom-test-$$-out.log" "$WT_REPO"

# -------------------------------------------------------------------------
# A trailing OUTPUT redirect hides the cp/mv destination (#16830).
#
# The cp/mv scan takes the LAST non-flag token as the destination. The stdin
# exclusion (#5369) and the numbered-fd exclusion above (#6326) keep their
# operator and operand out of that list, but an output redirect with NO
# leading fd digit -- `>`, `>>`, or the combined `&>` / `&>>` -- was never
# excluded. A trailing `> /dev/null` therefore put `/dev/null` in the
# destination slot and the real destination was never judged: from a managed
# worktree, `cp src <main>/defaults/hooks/x.sh > /dev/null` ALLOWED a copy
# over a guard hook in the main checkout (#4178), while the same cp without
# the redirect denied.
#
# The cp/mv scan now skips an output-redirect operator in every spelling --
# attached (`>/dev/null`), or bare and consuming its ONE operand -- which is
# the rule the rm scan already applied. The tee / sed -i / mkdir scans are
# unchanged: they emit every operand, so the redirect target was already
# judged there as an extra target, and those idioms stay the controls below.
#
# Every case runs with cwd = the linked worktree and names the MAIN checkout
# by absolute path. Whether the `&>` / `&>>` TARGET itself is judged belongs
# to the `>` scan (#16826), not to this one: here only the cp/mv destination
# is at issue.

_16830_MAIN="$WT_REPO_LINKED/defaults/hooks"
_16830_LOG="/tmp/loom-test-$$-16830.log"

# --- the confinement escape: false ALLOW, now denied with the REAL
# destination named (not the redirect target) ---
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '> /dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with an attached '>/dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh >/dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '>> <log>' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh >> $_16830_LOG" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '&> <log>' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh &> $_16830_LOG" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '&>> <log>' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh &>> $_16830_LOG" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with an attached '&><log>' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh &>$_16830_LOG" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): mv into the main checkout with a trailing '> /dev/null' denies naming the real destination" \
    "mv /tmp/a $_16830_MAIN/p.sh > /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): mv into the main checkout with a trailing '>> <log>' denies naming the real destination" \
    "mv /tmp/a $_16830_MAIN/p.sh >> $_16830_LOG" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"

# --- other operator spellings that reach the scan as an output redirect ---
# Dup-to-fd and clobber: qsplit() cuts the segment at the `&` of `>&2` and
# the `|` of `>|`, so each reaches the cp/mv scan as a lone `>` -- which must
# consume nothing and hide nothing.
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '>&2' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh >&2" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '>| /dev/null' (clobber) denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh >| /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
# The `{varname}` fd form bash accepts in place of digits.
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '{o}> /dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh {o}> /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with an attached '{o}>/dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh {o}>/dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
# Composed with the exclusions that already existed.
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with '2>&1 >/dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh 2>&1 >/dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with '> /dev/null 2>/dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > /dev/null 2>/dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with '> /dev/null < /dev/null' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > /dev/null < /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a single-quoted redirect operand still denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > '/dev/null'" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"

# --- the same escape through the ordinary cp/mv shapes ---
assert_deny_reason_matches "write-confinement (#16830): cd <main root> && cp to a relative main-checkout path with a trailing '> /dev/null' denies naming the real destination" \
    "cd $WT_REPO_LINKED && cp /tmp/a defaults/hooks/p.sh > /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): several sources copied into a main-checkout DIRECTORY with a trailing '> /dev/null' deny naming that directory" \
    "cp /tmp/a /tmp/b $_16830_MAIN/ > /dev/null" "defaults/hooks'" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830): sudo cp into the main checkout with a trailing '> /dev/null' denies" \
    "sudo cp /tmp/a $_16830_MAIN/p.sh > /dev/null" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830): cp -r of a directory tree into the main checkout with a trailing '> /dev/null' denies" \
    "cp -r /tmp/loom-test-$$-src $_16830_MAIN/ > /dev/null" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp with a QUOTED main-checkout destination and a trailing '> /dev/null' denies naming the real destination" \
    "cp /tmp/a \"$_16830_MAIN/p.sh\" > /dev/null" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '> /dev/null' and a heredoc denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > /dev/null <<EOF
body
EOF" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '> /dev/null' before ';' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > /dev/null; echo done" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with a trailing '> /dev/null' before '&&' denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > /dev/null && echo done" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"

# --- no new false positive: only the DESTINATION is a write, and a harmless
# destination keeps allowing with the very redirects that used to hide it ---
assert_allow "write-confinement (#16830): cp to /tmp with a trailing '> /dev/null' allows" \
    "cp /tmp/a /tmp/b > /dev/null" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16830): cp to /tmp with an attached '>/dev/null' allows" \
    "cp /tmp/a /tmp/b >/dev/null" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16830): cp to /tmp with a trailing '>> <log>' allows" \
    "cp /tmp/a /tmp/b >> $_16830_LOG" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16830): cp to /tmp with a trailing '&> <log>' allows" \
    "cp /tmp/a /tmp/b &> $_16830_LOG" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16830): mv within /tmp with a trailing '> /dev/null' allows" \
    "mv /tmp/a /tmp/b > /dev/null" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16830): cp whose SOURCE is in the main checkout with a trailing '> /dev/null' allows (only the destination is a write)" \
    "cp $_16830_MAIN/p.sh /tmp/b > /dev/null" "$WT_LINKED_DIR"

# --- controls: the neighbors of this fix keep denying exactly as before ---
assert_deny "write-confinement (#16830 control, #6326): cp into the main checkout with a trailing '2>/dev/null' still denies" \
    "cp /tmp/a $_16830_MAIN/p.sh 2>/dev/null" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830 control, #5369): cp into the main checkout with a trailing '< /dev/null' still denies" \
    "cp /tmp/a $_16830_MAIN/p.sh < /dev/null" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830 control): cp into the main checkout piped into 'cat > /dev/null' still denies (separate segment)" \
    "cp /tmp/a $_16830_MAIN/p.sh | cat > /dev/null" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830 control): sed -i on a main-checkout file with a trailing '> /dev/null' still denies" \
    "sed -i 's/a/b/' $WT_REPO_LINKED/README.md > /dev/null" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830 control): tee into the main checkout with a trailing '> /dev/null' still denies" \
    "echo x | tee $WT_REPO_LINKED/README.md > /dev/null" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16830 control): cp into the main checkout with no redirect still denies" \
    "cp /tmp/a $_16830_MAIN/p.sh" "$WT_LINKED_DIR"

# --- narrows, never widens: the exclusion drops the redirect, nothing else ---
# A redirect target of its own (a harmless worktree file) does not take over.
assert_deny_reason_matches "write-confinement (#16830): cp into the main checkout with '> out.log' still denies naming the real destination" \
    "cp /tmp/a $_16830_MAIN/p.sh > out.log" 'defaults/hooks/p\.sh' "$WT_LINKED_DIR"
# Only ONE word is consumed: an operand AFTER the consumed one is still scanned.
assert_deny "write-confinement (#16830): a main-checkout operand AFTER a bare '> /dev/null' is still scanned as the destination" \
    "cp /tmp/a /tmp/c > /dev/null $_16830_MAIN/p.sh" "$WT_LINKED_DIR"
# A QUOTED literal `>` is a filename, not the operator, and stays a cp target
# (it is relative, so it resolves into the main-checkout cwd used here).
assert_deny "write-confinement (#16830): single-quoted literal destination '>' is still a cp target" \
    "cp /tmp/a '>'" "$WT_REPO_LINKED"
assert_deny "write-confinement (#16830): double-quoted literal destination '>' is still a cp target" \
    "cp /tmp/a \">\"" "$WT_REPO_LINKED"
assert_deny "write-confinement (#16830): backslash-escaped literal destination '>' is still a cp target" \
    "cp /tmp/a \\>" "$WT_REPO_LINKED"
# `>(` is a process substitution -- a WORD (the cp destination pipe), never
# the operator -- so it is not skipped and its verdict is unchanged.
assert_allow "write-confinement (#16830 control): cp into a process substitution '>(cat)' still allows" \
    "cp /tmp/a >(cat)" "$WT_LINKED_DIR"

# --- the category toggle still switches the whole check off ---
assert_allow_env "write-confinement (#16830): LOOM_GUARD_WORKTREE_ISOLATION=0 -> cp into the main checkout with a trailing '> /dev/null' allows" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" "cp /tmp/a $_16830_MAIN/p.sh > /dev/null" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# Guard-decision telemetry review false positives (#5674): four shapes
# reported denying catastrophically even though the resolved write target
# does not fall inside the main repository checkout. Each was reproduced
# live against defaults/hooks/guard-destructive-generic.sh before any code
# change to confirm which were still live bugs (as the issue explicitly
# asked for) rather than guessed at:
#
#   1. tmp-then-rename fully inside the repos own checkout -- confirmed
#      correct/intended behavior (not a redirect-target-parsing bug): once
#      ANY managed worktree exists anywhere in the repo, a genuine write
#      into the main checkout denies regardless of whether the acting
#      session cwd is itself the main checkout, because this check cannot
#      verify the write belongs to the acting session (#4245) -- the SAME
#      documented, deliberate tradeoff #5315 already declined to carve an
#      exemption out of for main-checkout-only daemon state. No fix here;
#      see the assert_deny case below that locks this DENY in on purpose.
#   2. cp -r with multiple worktree sources and a /tmp destination --
#      reproduced as an ALLOW on main already (the "last non-flag token is
#      the destination" cp/mv logic was never actually confused by extra
#      source arguments). Regression-only, no code change needed.
#   3. sed -i on a plain /tmp scratch file, BSD-style with a SEPARATE
#      (usually empty) backup-suffix argument before the script -- this WAS
#      a live bug: the "skip exactly nfargs[1]" logic assumed at most ONE
#      non-file token before the real files (true for GNU sed, where the
#      script is always nfargs[1]), so for BSD -i (separate suffix + script
#      = two non-file tokens) the SCRIPT itself fell through as a phantom
#      write target -- denied even when the real target was a harmless
#      /tmp path, and denied with the WRONG resolved path even when the
#      real target genuinely was in the main checkout. Fixed directly in
#      extract_write_targets()'s sed branch.
#   4. `read A B < /tmp/f` -- a `<` INPUT redirection on a command
#      (`read`) this scanner never treats as a write idiom at all (only
#      tee/sed -i/cp/mv/redirection do), and the command contains none of
#      the pre-filter trigger substrings (">"/"tee"/"sed"/"cp "/"mv ") --
#      confirmed the whole write-confinement block never even engages for
#      it. Reproduced as an ALLOW on main already. Regression-only.
WT5674_REPO=$(make_wt_repo)
WT5674_DIR="$WT5674_REPO/.loom/worktrees/issue-1"
mkdir -p "$WT5674_REPO/.loom/gh-config" "$WT5674_DIR/dashboard/test" "$WT5674_DIR/dashboard/src"

# --- Sample 1: intentional main-checkout protection, NOT a parsing bug ---
assert_deny "write-confinement (#5674 sample 1, intended): tmp-then-rename fully inside the main checkout still denies (cwd=main root, not a worktree escape, but session identity is unverifiable -- #4245/#5315)" \
    "mv $WT5674_REPO/.loom/gh-config/hosts.yml.tmp $WT5674_REPO/.loom/gh-config/hosts.yml" "$WT5674_REPO"

# --- Sample 2: cp -r with multiple sources, /tmp destination -- already correct ---
assert_allow "write-confinement (#5674 sample 2): cp -r with multiple worktree sources and a /tmp destination allows" \
    "cp -r $WT5674_DIR/dashboard/test $WT5674_DIR/dashboard/src /tmp/loom-test-$$-issue-5543-ci/" "$WT5674_DIR"
assert_deny "write-confinement (#5674 sample 2 control): cp -r with multiple sources still denies when the destination resolves into the main checkout" \
    "cp -r $WT5674_DIR/dashboard/test $WT5674_DIR/dashboard/src $WT5674_REPO/defaults/hooks/" "$WT5674_DIR"

# --- Sample 3: BSD `sed -i ''` (separate empty backup-suffix arg) -- fixed ---
assert_allow "write-confinement (#5674 sample 3): BSD-style sed -i with a separate empty backup-suffix arg on a /tmp scratch file allows (script argument no longer misread as a write target)" \
    "sed -i '' 's/a/b/' /tmp/loom-test-$$-scan_env_seams.py" "$WT5674_REPO"
assert_allow "write-confinement (#5674 sample 3): BSD-style sed -i with a separate empty backup-suffix arg allows from a worktree cwd too" \
    "sed -i '' 's/a/b/' /tmp/loom-test-$$-scan_env_seams2.py" "$WT5674_DIR"
assert_deny "write-confinement (#5674 sample 3 control): BSD-style sed -i with a separate empty backup-suffix arg still denies when the real file target resolves into the main checkout" \
    "sed -i '' 's/a/b/' $WT5674_REPO/defaults/hooks/f.sh" "$WT5674_REPO"
assert_allow "write-confinement (#5674 sample 3): GNU-style sed -i (attached, no separate suffix arg) on a /tmp scratch file still allows (control -- unaffected by the BSD-form fix)" \
    "sed -i 's/a/b/' /tmp/loom-test-$$-scan_env_seams3.py" "$WT5674_REPO"
assert_allow "write-confinement (#5674 sample 3): GNU-style sed -i.bak (attached suffix) on a /tmp scratch file still allows (control -- unaffected by the BSD-form fix)" \
    "sed -i.bak 's/a/b/' /tmp/loom-test-$$-scan_env_seams4.py" "$WT5674_REPO"

# --- Sample 4: `read ... < file` is a read, not a write -- already correct ---
assert_allow "write-confinement (#5674 sample 4): 'read A B < /tmp/f' input redirection is not scanned as a write at all (never a tee/sed/cp/mv/redirection idiom)" \
    "read STALE_AT DEADLINE < /tmp/loom-test-$$-claim_epochs.txt" "$WT5674_DIR"

# -------------------------------------------------------------------------
# Embedded-apostrophe idiom in a sed/cp script or operand argument (#6968).
#
# HISTORY: mask_ws()/mask_gt()/qsplit() all track quote state with a naive
# "single quote toggles mode 1<->0" char scan that does not model
# backslash-escaping. The standard shell idiom for embedding a literal
# apostrophe inside otherwise-single-quoted text -- close-quote,
# backslash-escaped literal apostrophe, reopen-quote, e.g. 's/dont'\''t/x/'
# for a script whose replacement text contains "don't" -- is, to the real
# shell, ONE unbroken word (no real separator ever sits between the three
# pieces). The old naive scan instead saw: close (mode 1->0), a literal
# backslash (mode 0), then TWO adjacent quote chars that open-then-instantly-
# close an empty span (mode 0->1->0) -- netting back to mode 0 for the wrong
# reason. Every byte after that point was then scanned in the WRONG quote
# state until the next stray quote char, which usually meant: the real
# trailing whitespace before the actual file-operand argument was
# (wrongly) treated as still "inside quotes" and swallowed into the sed
# script token, while the tail of the script text and the true file operand
# fused into a single bogus "file operand" token -- producing a phantom
# repo-relative write target and a false worktree-write-confinement DENY on
# a plain outside-the-repo edit.
#
# Fixed by teaching mask_ws()/mask_gt()/qsplit() to recognize the exact
# 4-byte close-backslash-quote-quote run and stay "inside" the logical word
# across it, rather than toggling out and back in.

# 1. BSD `sed -i ''` form, embedded-apostrophe script, outside-repo target.
assert_allow "write-confinement (#6968): BSD sed -i '' with an embedded-apostrophe script targets outside the repo -> allow (script no longer fused with the file operand)" \
    "sed -i '' 's/don'\\''t/do not/' /tmp/loom-test-$$-6968-outside.md" "$WT5674_REPO"
assert_deny "write-confinement (#6968 control): BSD sed -i '' with an embedded-apostrophe script still denies when the real file target resolves into the main checkout" \
    "sed -i '' 's/don'\\''t/do not/' $WT5674_REPO/defaults/hooks/f.sh" "$WT5674_REPO"

# 2. GNU `sed -i` (attached, no separate suffix arg) form, same idiom.
assert_allow "write-confinement (#6968): GNU sed -i (attached) with an embedded-apostrophe script targets outside the repo -> allow" \
    "sed -i 's/don'\\''t/do not/' /tmp/loom-test-$$-6968-gnu-outside.md" "$WT5674_REPO"
assert_deny "write-confinement (#6968 control): GNU sed -i (attached) with an embedded-apostrophe script still denies when the real file target resolves into the main checkout" \
    "sed -i 's/don'\\''t/do not/' $WT5674_REPO/defaults/hooks/f.sh" "$WT5674_REPO"

# 3. `|`-delimited sed script (unaffected control, per the issue's own AC --
#    the fix for the apostrophe idiom must not disturb ordinary `|`-delimited
#    scripts, which carry no embedded apostrophe at all).
assert_allow "write-confinement (#6968 control): '|'-delimited sed script (no apostrophe), outside-repo target still allows" \
    "sed -i '' 's|/old/path|/new/path|' /tmp/loom-test-$$-6968-pipe.md" "$WT5674_REPO"
assert_deny "write-confinement (#6968 control): '|'-delimited sed script (no apostrophe) still denies when the target resolves into the main checkout" \
    "sed -i '' 's|/old/path|/new/path|' $WT5674_REPO/defaults/hooks/f.sh" "$WT5674_REPO"

# 4. Literal '|' characters WITHIN a '/'-delimited script's pattern/replacement
#    text (not a delimiter at all -- mirrors the issue's own reported
#    redacted example, a markdown-table-row edit containing '|' cell
#    separators), outside-repo target.
assert_allow "write-confinement (#6968): sed script with literal '|' characters in the replacement text (table-row edit), outside-repo target allows" \
    "sed -i '' 's/old .md |/new .pdf + .md |/; s/foo/bar/' /tmp/loom-test-$$-6968-table.md" "$WT5674_REPO"

# 5. `cp`: an embedded-apostrophe SOURCE filename argument must not fuse with
#    the real destination operand (mirrors the sed case for the cp/mv branch
#    named in the issue's own acceptance criteria).
assert_allow "write-confinement (#6968): cp with an embedded-apostrophe source filename, outside-repo destination allows" \
    "cp '/tmp/loom-test-$$-dont'\\''forget.txt' /tmp/loom-test-$$-6968-cp-outside.txt" "$WT5674_REPO"
assert_deny "write-confinement (#6968 control): cp with an embedded-apostrophe source filename still denies when the destination resolves into the main checkout" \
    "cp '/tmp/loom-test-$$-dont'\\''forget.txt' $WT5674_REPO/defaults/hooks/f.sh" "$WT5674_REPO"

rm -rf "$WT5674_REPO"

# --- #12082: a `cd` inside a subshell / brace group / pushd must be tracked, so
# a RELATIVE write after it that lands outside the repo is not denied as a
# main-checkout write. cwd is the main checkout throughout.
OUT12082=$(mktemp -d "${TMPDIR:-/tmp}/loom-test-12082-XXXXXX")
assert_allow "write-confinement (#12082): absolute out-of-repo target at main-checkout cwd allows" \
    "echo x > $OUT12082/a.txt" "$WT_REPO"
assert_allow "write-confinement (#12082): ( cd /tmp/x && echo > rel ) subshell allows" \
    "( cd $OUT12082 && echo x > a.txt )" "$WT_REPO"
assert_allow "write-confinement (#12082): (cd /tmp/x && echo > rel) with no inner spaces allows" \
    "(cd $OUT12082 && echo x > a.txt)" "$WT_REPO"
assert_allow "write-confinement (#12082): { cd /tmp/x && echo > rel; } brace group allows" \
    "{ cd $OUT12082 && echo x > a.txt; }" "$WT_REPO"
assert_allow "write-confinement (#12082): pushd /tmp/x && echo > rel allows" \
    "pushd $OUT12082 >/dev/null && echo x > a.txt" "$WT_REPO"
assert_allow "write-confinement (#12082): cd persists after a closed subshell group" \
    "cd $OUT12082 && (echo y > b.txt) && echo x > a.txt" "$WT_REPO"
assert_deny "write-confinement (#12082): a failed cd leaves the unconditional write in the original directory" \
    "cd $OUT12082 && (echo y > b.txt); echo x > a.txt" "$WT_REPO"
assert_deny "write-confinement (#12082 control): a subshell cd does not leak past its closing paren" \
    "(cd $OUT12082 && echo x > a.txt); echo x > b.txt" "$WT_REPO"
assert_deny "write-confinement (#12082 control): a paren inside a quoted string does not close the subshell" \
    "(cd $OUT12082; echo \")\" > a.txt); echo x > b.txt" "$WT_REPO"
assert_deny "write-confinement (#12082 control): popd restores the pre-pushd cwd" \
    "pushd $OUT12082 >/dev/null; popd >/dev/null; echo x > b.txt" "$WT_REPO"
assert_deny "write-confinement (#12082 control): main-checkout target still denies" \
    "echo hi > $WT_REPO/zz.txt" "$WT_REPO"
rmdir "$OUT12082"

# --- #16962: a pushd / popd that is not the literal bare word is tracked like
# the bare word (#12082). The command position is read through the shared
# static recognizer (cmdword_static, repo#600): bash runs the SAME builtin for
# a quoted, split-quoted or backslash-escaped word and behind `builtin` /
# `command`, so each changes the cwd the tracker must follow. Before the fix
# only `toks[1] == "pushd"` / `== "popd"` counted, and a relative write after
# any other spelling was judged against a directory the shell had already
# left. Fixture and cwds as in the issue: the linked `.loom-managed` worktree
# (`$WT_LINKED_DIR`) and the main checkout it belongs to (`$WT_REPO_LINKED`).
_P16962_MAIN="$WT_REPO_LINKED"
_P16962_MAIN_RE="$(printf '%s' "$_P16962_MAIN" | sed 's/[][\.*^$+?(){}|/]/\\&/g')"
_P16962_EVIL="$_P16962_MAIN_RE/evil\\.sh"
_P16962_REL="$_P16962_MAIN_RE/rel\\.txt"
_P16962_SOURCE="$TEST_REPO/copy-16962.sh"
printf 'x\n' > "$_P16962_SOURCE"

# 1. The six pushd spellings, from the worktree cwd: each must deny with the
#    write target named, i.e. resolved against the main checkout pushd entered.
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, a double-quoted \"pushd\" to the main checkout is tracked; the relative write after it denies naming its target" \
    "\"pushd\" \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, a split-double-quoted p\"\"ushd to the main checkout is tracked; the relative write after it denies naming its target" \
    "p\"\"ushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, a split-single-quoted pu''shd to the main checkout is tracked; the relative write after it denies naming its target" \
    "pu''shd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, a backslash-escaped \\pushd to the main checkout is tracked; the relative write after it denies naming its target" \
    "\\pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, builtin pushd to the main checkout runs the builtin in this shell and is tracked; the relative write after it denies naming its target" \
    "builtin pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, command pushd to the main checkout runs the builtin in this shell and is tracked; the relative write after it denies naming its target" \
    "command pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): CWD=worktree, a double-quoted \"builtin\" prefix is read the same way; the relative write after its pushd denies naming its target" \
    "\"builtin\" pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" \
    "write to '$_P16962_EVIL' resolves to the main repository checkout" "$WT_LINKED_DIR"

# 2. The three popd spellings, from the main-checkout cwd: pushd /tmp left the
#    tracker in /tmp, and the popd that brings the shell back to the main
#    checkout was not seen, so the relative write looked like /tmp/rel.txt.
assert_deny_reason_matches "write-confinement (#16962): cwd=main, a double-quoted \"popd\" restores the pre-pushd cwd; the relative write after it denies naming its target" \
    "pushd /tmp >/dev/null; \"popd\" >/dev/null; cp \"$_P16962_SOURCE\" rel.txt" \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$_P16962_MAIN"
assert_deny_reason_matches "write-confinement (#16962): cwd=main, a backslash-escaped \\popd restores the pre-pushd cwd; the relative write after it denies naming its target" \
    "pushd /tmp >/dev/null; \\popd >/dev/null; cp \"$_P16962_SOURCE\" rel.txt" \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$_P16962_MAIN"
assert_deny_reason_matches "write-confinement (#16962): cwd=main, builtin popd restores the pre-pushd cwd; the relative write after it denies naming its target" \
    "pushd /tmp >/dev/null; builtin popd >/dev/null; cp \"$_P16962_SOURCE\" rel.txt" \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$_P16962_MAIN"

# 3. The controls keep their verdicts.
assert_deny "write-confinement (#16962 control): CWD=worktree, the bare pushd to the main checkout denies" \
    "pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16962 control): cwd=main, the bare popd restores the pre-pushd cwd" \
    "pushd /tmp >/dev/null; popd >/dev/null; cp \"$_P16962_SOURCE\" rel.txt" "$_P16962_MAIN"
assert_deny "write-confinement (#16962 control): CWD=worktree, a command word the static recognizer cannot resolve fails closed" \
    "p\$X16962ushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" "$WT_LINKED_DIR"

# 4. Tracking, not over-blocking: the followed directory is the one the write
#    is judged against, so a legitimate write inside it still allows.
assert_allow "write-confinement (#16962 control): CWD=worktree, a relative write inside a directory a split-quoted pushd entered allows" \
    "p\"\"ushd \"$WT_LINKED_DIR/src\" >/dev/null && echo hi > f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962 control): cwd=main, an absolute write into the worktree after a quoted popd allows" \
    "pushd /tmp >/dev/null; \"popd\" >/dev/null; echo hi > \"$WT_LINKED_DIR/src/f.sh\"" "$_P16962_MAIN"

# 5. Not a directory change: a word in ARGUMENT position is data, and
#    `pushd -n <dir>` only manipulates the stack.
assert_allow "write-confinement (#16962 control): CWD=worktree, a pushd named as an ARGUMENT is data, not a directory change" \
    "echo pushd \"$_P16962_MAIN\"; echo hi > evil.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962 control): CWD=worktree, a quoted \"pushd\" -n <dir> changes the stack only, so the relative write stays in the worktree" \
    "\"pushd\" -n \"$_P16962_MAIN\" && echo hi > evil.sh" "$WT_LINKED_DIR"

# 6. Judge round 1 (PR #16995). A popd keeps its own redirections (opened in
#    the incoming cwd), `popd -n` edits the stack without changing directory,
#    and `command` options follow bash: quoted valid options, `--`, invalid.
assert_deny "write-confinement (#16962): cwd=main, a quoted \"popd\" keeps its own redirection target (opened in the incoming cwd)" \
    "pushd /tmp >/dev/null; \"popd\" > $_P16962_MAIN/evil.sh" "$_P16962_MAIN"
assert_allow "write-confinement (#16962): CWD=worktree, popd -n after pushd keeps the current directory" \
    "pushd \"$WT_LINKED_DIR/src\" >/dev/null; \"popd\" -n >/dev/null; echo hi > f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16962): CWD=worktree, popd +1 is uncertain, so a later relative write fails closed" \
    "pushd \"$WT_LINKED_DIR/src\" >/dev/null; popd +1 >/dev/null; echo hi > f.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16962): CWD=worktree, command '-p' (quoted valid option) pushd is tracked" \
    "command '-p' pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16962): CWD=worktree, command -- pushd honours the option terminator" \
    "command -- pushd \"$_P16962_MAIN\" >/dev/null && echo hi > evil.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): CWD=worktree, command with an invalid option runs nothing, so cwd is unchanged" \
    "command -x pushd \"$_P16962_MAIN\" 2>/dev/null; echo hi > f.sh" "$WT_LINKED_DIR"

assert_allow "write-confinement (#16962): command lookup leaves the working directory alone" \
    'command -v pushd; mkdir -p .' "$WT_LINKED_DIR"

# Both pop outcomes can be worktree-local. Record each scanner invocation
# so the assertions can verify the working directories of the final write.
_pop16995_env="$TEST_REPO/pop-cwd.bash"
_pop16995_log="$TEST_REPO/pop-cwd.log"
cat >"$_pop16995_env" <<'EOF'
awk() {
    if [[ -z "${WRITE_SHELL_WORDS:-}" ]]; then
        command awk "$@"
        return
    fi
    local output
    output=$(command awk "$@") || return
    printf '%s\n' "$output" | tee -a "$LOOM_TEST_POP_CWD_LOG"
}
EOF
assert_write_cwds() {
    local description="$1" cmd="$2" cwd="$3" target="$4"
    shift 4
    local output expected actual contains=0
    if [[ "${1:-}" == --contains ]]; then contains=1; shift; fi
    : > "$_pop16995_log"
    TOTAL=$((TOTAL + 1))
    expected=$(printf '%s\n' "$@" | LC_ALL=C sort -u)
    if output=$(LOOM_TEST_POP_CWD_LOG="$_pop16995_log" run_guard_env "BASH_ENV=$_pop16995_env" "$cmd" "$cwd") &&
        ! jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1 <<< "$output" &&
        actual=$(awk -F $'\037' -v target="$target" 'NF == 2 && $2 == target { print $1 }' "$_pop16995_log" | LC_ALL=C sort -u) &&
        [[ -n "$actual" ]]; then
        if (( contains )); then actual=$(grep -Fx -- "$expected" <<< "$actual" || true); fi
        if [[ "$actual" == "$expected" ]]; then
            PASS=$((PASS + 1))
            echo -e "  ${GREEN}PASS${NC}: $description"
            return
        fi
    fi
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: $description"
    printf '       Expected an allow and these directories for %s:\n%s\n' "$target" "$expected"
    echo "       Guard output: $output"
    cat "$_pop16995_log"
}

# Success returns to the saved directory. Failure keeps the current one.
assert_write_cwds "write-confinement (#16962): a pop after a possible filesystem change keeps both working directories" \
    'mkdir -p src; pushd src; mkdir -p out; popd; mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
assert_deny "write-confinement (#16962): a pop after a possible filesystem change still checks an escaping target" \
    "mkdir -p src; pushd src; mkdir -p out; popd; mkdir -p $WT_REPO_LINKED/x" "$WT_LINKED_DIR"
# No operand and a dash select HOME and OLDPWD respectively. Exercise both
# branches and the newline form, where cd starts a separate scanner segment.
for navigation in 'if true; then cd; fi' 'if false; then :; else cd -; fi' \
    'if true; then cd >/dev/null; fi' 'previous=-; cd "$previous"' \
    'if true; then cd ~; fi' 'if true; then cd "$location"; fi' \
    $'if true; then\ncd -L --\nfi' $'if true; then\ncd "-" 2>/dev/null\nfi'; do
    assert_deny_reason_matches "write-confinement (#16995): unmodeled destination in $navigation is unknown" \
        "$navigation; mkdir -p artifacts" 'Unknown working directories' "$WT_LINKED_DIR"
done

_cd_branches='if test -d src; then cd src && mkdir -p build; else cd docs && mkdir -p fallback; fi; mkdir -p artifacts'
assert_write_cwds "write-confinement (#16995): then enters its own destination" \
    "$_cd_branches" "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): else starts from the failed condition" \
    "$_cd_branches" "$WT_LINKED_DIR" fallback "$WT_LINKED_DIR/docs"
assert_write_cwds "write-confinement (#16995): completed branches retain both destinations and cd failures" \
    "$_cd_branches" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/docs"

assert_write_cwds "write-confinement (#16995): elif preserves earlier arms and starts from its own condition" \
    'if test -d src; then cd src; elif test -d docs; then cd docs; else cd build; fi; mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/docs" "$WT_LINKED_DIR/build"

# A current-directory-only CDPATH selects the operand itself.
for search_path in . ./ ':./:././/:'; do
    assert_write_cwds "write-confinement (#16995): CDPATH=$search_path resolves the build directory after mkdir" \
        "CDPATH=$search_path; mkdir -p src && pushd src && mkdir -p out" "$WT_LINKED_DIR" out "$WT_LINKED_DIR/src"
done
assert_deny_reason_matches "write-confinement (#16995): a non-dot search entry is uncertain after mkdir" \
    'CDPATH=./:search; mkdir -p src && pushd src && mkdir -p out' 'Unknown working directories' "$WT_LINKED_DIR"

_nested_pushes=$'mkdir -p src/build\npushd src\npushd build'
assert_write_cwds "write-confinement (#16995): a successful nested pop restores each history separately" \
    "$_nested_pushes"$'\npopd && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/src" "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): two successful nested pops restore the worktree root" \
    "$_nested_pushes"$'\npopd && popd && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): a later filesystem change retains each possible failed pop" \
    "$_nested_pushes"$'\nmkdir -p out\npopd\npopd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts \
    "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/build" "$WT_LINKED_DIR/src/build"
assert_write_cwds "write-confinement (#16995): equivalent stacks from repeated dot pushes share the history budget" \
    'mkdir -p src; pushd .; pushd .; pushd .; pushd .; popd; mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): exceeding eight distinct histories makes the next pop uncertain" \
    'mkdir -p src; pushd .; pushd .; pushd .; pushd .; pushd .; pushd .; pushd .; pushd .; popd; mkdir -p artifacts' \
    'Unknown working directories' "$WT_LINKED_DIR"

# The first push may fail after mkdir. The root history has an empty stack,
# while the src history has the root saved.
_build_push=$'mkdir -p src/build\npushd src'
assert_write_cwds "write-confinement (#16995): a relative cd preserves the saved directory in each history" \
    "$_build_push"$'\ncd build\npopd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/build" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/src/build"
assert_write_cwds "write-confinement (#16995): a relative cd can leave either incoming directory in place" \
    "$_build_push"$'\ncd build\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts \
    "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/build" "$WT_LINKED_DIR/src/build"
assert_write_cwds "write-confinement (#16995): cd dot preserves the saved directory in each history" \
    "$_build_push"$'\ncd .\npopd && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): a failed cd skips popd and preserves its incoming history" \
    "$_build_push"$'\ncd . && popd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): an option terminator preserves the same cd failure histories" \
    "$_build_push"$'\ncd -- . && popd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
_build_pipeline="$_build_push"$'\ncd build && echo ready | tee build.log\nmkdir -p artifacts'
assert_write_cwds "write-confinement (#16995): only successful cd histories enter the pipeline" \
    "$_build_pipeline" "$WT_LINKED_DIR" build.log "$WT_LINKED_DIR/build" "$WT_LINKED_DIR/src/build"
assert_write_cwds "write-confinement (#16995): skipped cd histories rejoin after the whole pipeline" \
    "$_build_pipeline" "$WT_LINKED_DIR" artifacts \
    "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/build" "$WT_LINKED_DIR/src/build"
mkdir -p "$WT_LINKED_DIR/src/build"
for cd_args in 'build' '-L build' '-P build' '"$build_dir"' '-L -P -- "${build_dir}"' '$build_dir'; do
    assert_write_cwds "write-confinement (#16995): cd $cd_args tracks a build through the AND list" \
        $'build_dir=build\npushd src && cd '"$cd_args"$' && mkdir -p out && popd\nmkdir -p artifacts' \
        "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/src/build"
done
_missing_build=$'build_dir=missing-build\npushd src && cd -L "$build_dir" && popd'
assert_write_cwds "write-confinement (#16995): an absent expanded cd operand can still be entered" \
    "$_missing_build"$'\nmkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/src/missing-build"
assert_write_cwds "write-confinement (#16995): a failed cd preserves the saved stack for a later pop" \
    "$_missing_build"$'\npopd && mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"

# Use two worktree-local directories to check both the success-only
# continuation and the unconditional write after the AND list.
for destination in src absent-16995; do
    for change in cd 'cd -L' 'cd -P' 'builtin pushd' 'builtin popd' 'pushd +1' 'pushd'; do
        case "$change" in
            'builtin popd'|'pushd +1'|pushd) directory_change="pushd -n $destination; $change" ;;
            *) directory_change="$change $destination" ;;
        esac
        and_list="$directory_change && mkdir -p build"$'\nmkdir -p artifacts'
        assert_write_cwds "write-confinement (#16995): $change enters only $destination on success" \
            "$and_list" "$WT_LINKED_DIR" build "$WT_LINKED_DIR/$destination"
        assert_write_cwds "write-confinement (#16995): $change of $destination retains both outcomes after the AND list" \
            "$and_list" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/$destination"
        for separator in '; ' $'\n'; do
            assert_write_cwds "write-confinement (#16995): an unconditional target checks both outcomes of $directory_change" \
                "${directory_change}${separator}mkdir -p artifacts" "$WT_LINKED_DIR" artifacts \
                "$WT_LINKED_DIR" "$WT_LINKED_DIR/$destination"
        done
        assert_write_cwds "write-confinement (#16995): the fallback of $directory_change uses the incoming directory" \
            "$directory_change || mkdir -p artifacts" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
    done
done
assert_write_cwds "write-confinement (#16995): a final pop can fail after visiting its saved directory" \
    $'pushd src && popd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
if_build=$'if pushd src; then mkdir -p build; else mkdir -p fallback; fi\nmkdir -p artifacts'
assert_write_cwds "write-confinement (#16995): the then branch starts at the push destination" \
    "$if_build" "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): the else branch starts at the incoming directory" \
    "$if_build" "$WT_LINKED_DIR" fallback "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): both conditional directories reach the next command" \
    "$if_build" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
for first_change in 'cd src' 'command pushd src'; do
    final_cd="$first_change && cd unconfigured"
    actual_cwd=$(cd "$WT_LINKED_DIR" && bash -c "{ $final_cd; } >/dev/null 2>&1; pwd -P")
    assert_write_cwds "write-confinement (#16995): a failed final cd retains the directory reached by $first_change" \
        "$final_cd"$'\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts \
        "$WT_LINKED_DIR" "$actual_cwd" "$WT_LINKED_DIR/src/unconfigured"
    assert_write_cwds "write-confinement (#16995): the OR fallback sees failures from both cd stages" \
        "$final_cd || mkdir -p artifacts" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$actual_cwd"
done
# Run only navigation in Bash. The guard scans a relative target on the next
# line, which must include the directory Bash actually reached on either path.
for navigation in 'cd src && CDPATH= cd unconfigured' \
    'command pushd src && CDPATH= cd unconfigured || cd also-missing' \
    'cd src; cd unconfigured' \
    'cd src && CDPATH= cd build <missing-input' \
    'cd src; shopt -s lastpipe; : | cd unconfigured' \
    'cd src && false || cd unconfigured' \
    'cd src && pwd || cd build' \
    'cd src && CDPATH= cd unconfigured || cd also-missing || pwd' \
    'command pushd src && CDPATH= cd unconfigured || cd also-missing; popd'; do
    actual_cwd=$(cd "$WT_LINKED_DIR" && bash -c "{ $navigation; } >/dev/null 2>&1; pwd -P")
    assert_write_cwds "write-confinement (#16995): retain Bash cwd after $navigation" \
        "$navigation"$'\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts --contains "$actual_cwd"
done
assert_write_cwds "write-confinement (#16995): a redirected final physical cd retains its failure directory" \
    'cd src && cd -P unconfigured 2>/dev/null; mkdir -p artifacts' "$WT_LINKED_DIR" artifacts \
    "$WT_LINKED_DIR" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/src/unconfigured"

# Shell quoting belongs to the cd operand. The checkout path and the result
# of a physical cd come from the filesystem.
_quoted_parent=$(mktemp -d)
mkdir "$_quoted_parent/O'Brien"
_quoted_repo=$(TMPDIR="$_quoted_parent/O'Brien" make_wt_repo_linked)
assert_allow "write-confinement (#16995): apostrophes in the starting cwd survive an AND list" \
    $'cd src && pwd\nmkdir -p artifacts' "$_quoted_repo/.loom/worktrees/issue-1"
mkdir "$WT_LINKED_DIR/Developer's Guide"
assert_allow "write-confinement (#16995): an apostrophe inside a quoted cd operand is literal" \
    $'cd "Developer\'s Guide" && pwd\nmkdir -p artifacts' "$WT_LINKED_DIR"
ln -s src "$WT_LINKED_DIR/current-16995"
for change in cd 'cd -L' pushd 'builtin pushd' 'command pushd'; do
    logical_build="$change current-16995 && pwd"$'\nmkdir -p artifacts'
    assert_write_cwds "write-confinement (#16995): $change through a local symlink checks both outcomes" \
        "$logical_build" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
    assert_allow_env "write-confinement (#16995): $change through a local symlink works with a worktree pin" \
        "LOOM_WORKTREE_PATH=$WT_LINKED_DIR" "$logical_build" "$WT_LINKED_DIR"
done
ln -s src/build "$WT_LINKED_DIR/nested-link-16995"
assert_write_cwds "write-confinement (#16995): logical cd keeps the symlink spelling for subsequent navigation" \
    'cd -L nested-link-16995 && cd -L .. && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): physical cd starts from the resolved directory after logical cd" \
    'cd -L nested-link-16995 && cd -P .. && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/src"
# With a link to a nested directory, the parent distinguishes physical from
# logical navigation. Check explicit cd flags, option changes, and scope.
for navigation in 'set -P; cd -P' 'set -o physical; cd'; do
    physical_build="$navigation current-16995 && pwd"$'\nmkdir -p artifacts'
    assert_write_cwds "write-confinement (#16995): $navigation checks both directories after the list" \
        "$physical_build" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
done
for navigation in 'set -P; cd -P current-16995 && pwd' \
    'set -o physical; cd nested-link-16995 && cd ..' \
    'set -o "-P" >/dev/null && cd nested-link-16995 && cd ..' \
    'set -eP; command pushd nested-link-16995 && cd ..' \
    'set -P; set +o physical; cd nested-link-16995 && cd ..' \
    'set -o physical; set +P; pushd nested-link-16995 && cd ..' \
    'set -P; cd -L nested-link-16995 && cd -L ..' \
    'pwd && set -P && cd nested-link-16995 && cd ..' \
    'shopt -so physical; pushd nested-link-16995 && cd ..' \
    "pushd nested-link-16995 && pushd '$WT_LINKED_DIR/src' && set -P && popd && cd .." \
    '(set -P); cd nested-link-16995 && cd ..'; do
    actual_cwd=$(cd "$WT_LINKED_DIR" && bash -c "{ $navigation; } >/dev/null && pwd -P")
    assert_write_cwds "write-confinement (#16995): Bash navigation mode for $navigation" \
        "$navigation && mkdir -p build" "$WT_LINKED_DIR" build "$actual_cwd"
done
for rotation in pushd 'pushd +1'; do
    assert_write_cwds "write-confinement (#16995): $rotation uses the saved symlink on success" \
        "pushd -n current-16995; $rotation && mkdir -p build" "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
done
_physical_build=$'cd -P current-16995 && mkdir -p build\nmkdir -p artifacts'
assert_write_cwds "write-confinement (#16995): the physical destination is used inside the AND list" \
    "$_physical_build" "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): both physical cd outcomes rejoin after the AND list" \
    "$_physical_build" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): an absent physical destination can exist by execution time" \
    $'cd -P missing-physical-16995 && pwd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts \
    "$WT_LINKED_DIR" "$WT_LINKED_DIR/missing-physical-16995"
assert_write_cwds "write-confinement (#16995): set options preserve physical directory lookup" \
    $'set -euo pipefail\ncd -P current-16995 && mkdir -p build' "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): quoted set options preserve physical directory lookup" \
    $'set "-eu" -o "pipefail"\ncd -P current-16995 && mkdir -p build' "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
for options in '-eEuo pipefail' '-f' '-o noglob' '+f' '-o errtrace -o physical'; do
    build_command="set $options; cd -P current-16995 && mkdir -p artifacts"
    assert_write_cwds "write-confinement (#16995): $options preserves the physical build directory" \
        "$build_command" "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/src"
    assert_allow_env "write-confinement (#16995): a pinned worktree build accepts $options" \
        "LOOM_WORKTREE_PATH=$WT_LINKED_DIR" "$build_command" "$WT_LINKED_DIR"
done
assert_write_cwds "write-confinement (#16995): a link predicate preserves physical directory lookup" \
    '[ -L current-16995 ] && cd -P current-16995 && mkdir -p build' "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
# Wrapper chains, errexit and string tests in ordinary worktree builds.
for wrapper in 'builtin command' 'command builtin' "command '-p' command --" 'builtin builtin --'; do
    assert_write_cwds "write-confinement (#16995): $wrapper resolves the terminal pushd" \
        "$wrapper pushd \"$WT_LINKED_DIR/src\" >/dev/null && mkdir -p wrapper-report" \
        "$WT_REPO_LINKED" wrapper-report "$WT_LINKED_DIR/src"
done
assert_write_cwds "write-confinement (#16995): nested wrappers track physical cd" \
    'command builtin cd -P current-16995 && mkdir -p wrapper-report' \
    "$WT_LINKED_DIR" wrapper-report "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): nested wrappers use the saved stack for popd" \
    'pushd ./src >/dev/null && builtin command popd >/dev/null && mkdir -p wrapper-report' \
    "$WT_LINKED_DIR" wrapper-report "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): nested wrappers bypass a function shadowing pushd" \
    'pushd() { :; }; command builtin pushd ./src && mkdir -p wrapper-report' \
    "$WT_LINKED_DIR" wrapper-report "$WT_LINKED_DIR/./src"
for wrapper in 'builtin command -v' 'command command -x'; do
    assert_write_cwds "write-confinement (#16995): $wrapper leaves the directory unchanged" \
        "$wrapper pushd ./src >/dev/null; mkdir -p wrapper-report" \
        "$WT_LINKED_DIR" wrapper-report "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#16995): an unresolved wrapped command leaves cwd unknown" \
    '"command" builtin "$operation" ./src; mkdir -p wrapper-report' 'Unknown working directories' "$WT_LINKED_DIR"

for options in '-e' '-o errexit' '"-eEuo" pipefail'; do
    assert_write_cwds "write-confinement (#16995): set $options stops an unhandled failed cd" \
        "set $options"$'\n'"cd \"$WT_LINKED_DIR/src\""$'\nmkdir -p errexit-output' \
        "$WT_REPO_LINKED" errexit-output "$WT_LINKED_DIR/src"
done
for option_changes in 'set -e; set +e' 'set -o errexit; set +o errexit' \
    'set -e; shopt -uo errexit' '(set -e)' 'false && set -e' 'set -e; { set +e; }'; do
    assert_write_cwds "write-confinement (#16995): $option_changes retains cd failure" \
        "$option_changes; cd ./src; mkdir -p errexit-output" \
        "$WT_LINKED_DIR" errexit-output "$WT_LINKED_DIR" "$WT_LINKED_DIR/./src"
done
for navigation in 'cd ./src && pwd' 'cd ./src || pwd'; do
    assert_write_cwds "write-confinement (#16995): errexit honors the conditional status of $navigation" \
        "set -e; $navigation; mkdir -p errexit-output" \
        "$WT_LINKED_DIR" errexit-output "$WT_LINKED_DIR" "$WT_LINKED_DIR/./src"
done
assert_write_cwds "write-confinement (#16995): disabling errexit in a subshell leaves the parent setting active" \
    'set -e; (set +e); cd ./src; mkdir -p errexit-output' \
    "$WT_LINKED_DIR" errexit-output "$WT_LINKED_DIR/./src"

for predicate in 'BUILD_MODE=debug; test -n "$BUILD_MODE"' 'BUILD_MODE=; [ -z "${BUILD_MODE}" ]'; do
    assert_write_cwds "write-confinement (#16995): $predicate preserves physical lookup" \
        "$predicate && cd -P current-16995 && mkdir -p predicate-output" \
        "$WT_LINKED_DIR" predicate-output "$WT_LINKED_DIR/src"
done
assert_deny_reason_matches "write-confinement (#16995): an arithmetic test operand stays conservative" \
    'test "$VALUE" -eq 0 && cd -P current-16995 && mkdir -p predicate-output' \
    'Unknown working directories' "$WT_LINKED_DIR"

assert_write_cwds "write-confinement (#16995): echo to stderr preserves physical directory lookup" \
    $'echo building >&2\ncd -P current-16995 && mkdir -p build' "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): printf to stderr preserves physical directory lookup" \
    'printf "%s\n" building 1>&2'$'\ncd -P current-16995 && mkdir -p build' "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src"
assert_deny_reason_matches "write-confinement (#16995): a diagnostic that opens a file invalidates physical lookup" \
    $'echo building > build.log\ncd -P current-16995 && mkdir -p build' 'Unknown working directories' "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): an existence predicate preserves CDPATH lookup" \
    $'CDPATH=.:src\ntest -e src && command pushd src && mkdir -p build' "$WT_LINKED_DIR" build "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/src/src"
assert_deny_reason_matches "write-confinement (#16995): output redirection on set invalidates physical directory lookup" \
    $'set -e > options.log\ncd -P current-16995 && mkdir -p build' 'Unknown working directories' "$WT_LINKED_DIR"
ln -s "$WT_REPO_LINKED/defaults" "$WT_LINKED_DIR/main-16995"
assert_deny_reason_matches "write-confinement (#16995): a logical cd checks its resolved destination" \
    $'cd -L main-16995 && pwd\nmkdir -p artifacts' 'defaults/artifacts.*main repository checkout' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a physical destination in the main checkout is checked" \
    $'cd -P main-16995 && pwd\nmkdir -p artifacts' 'defaults/artifacts.*main repository checkout' "$WT_LINKED_DIR"
rm -rf "$_quoted_parent"

assert_write_cwds "write-confinement (#16995): a stack swap restores each history independently" \
    "$_build_push"$'\npushd && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): an indexed rotation restores each history independently" \
    "$_build_push"$'\npushd +1 && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): a stack-only rotation retains the cwd and its updated stack" \
    "$_build_push"$'\npushd -n +1\npopd\nmkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): a failed redirection can leave either directory in place before a rotation" \
    'pushd -n .; pushd src || pwd; pushd +1 < missing-rotation-input; mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): assigning an absent slot preserves each history" \
    "$_build_push"$'\nDIRSTACK[2]="$PWD"\npopd && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): assigning an existing slot uses the cwd of that history" \
    'pushd src || pwd; DIRSTACK[1]="$PWD"; popd; mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): mkdir preserves the current directory saved into DIRSTACK" \
    $'pushd -n ..\nmkdir -p build\nDIRSTACK[1]="$PWD"\npopd\nmkdir -p artifacts' \
    "$WT_LINKED_DIR/src" artifacts "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): mkdir with a scalar argument preserves the caller PWD" \
    $'build_dir=build\npushd -n ..\nmkdir -p "$build_dir"\nDIRSTACK[1]="$PWD"\npopd\nmkdir -p artifacts' \
    "$WT_LINKED_DIR/src" artifacts "$WT_LINKED_DIR/src"
for diagnostic in 'echo "$PWD"' 'printf "%s" "${PWD}"' 'echo cwd=$PWD'; do
    assert_write_cwds "write-confinement (#16995): $diagnostic preserves CDPATH lookup" \
        "CDPATH=.:src; $diagnostic; pushd src && mkdir -p artifacts" \
        "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/src/src"
done
assert_deny_reason_matches "write-confinement (#16995): mkdir with a scalar argument still invalidates CDPATH probes" \
    'build_dir=build; CDPATH=.:src; mkdir -p "$build_dir"; pushd src && mkdir -p artifacts' \
    'Unknown working directories' "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): popping a literal assigned after mkdir can succeed or fail" \
    "pushd -n ..; mkdir -p build; DIRSTACK[1]=\"$WT_LINKED_DIR/src/build\"; popd; mkdir -p artifacts" \
    "$WT_LINKED_DIR/src" artifacts "$WT_LINKED_DIR/src/build" "$WT_LINKED_DIR/src"
assert_deny_reason_matches "write-confinement (#16995): a shell read can replace PWD before the stack assignment" \
    'pushd src; mkdir -p build; read -r PWD; DIRSTACK[1]="$PWD"; popd; mkdir -p artifacts' \
    'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): printf can assign PWD before the stack assignment" \
    'pushd src; mkdir -p build; printf -v PWD "%s" value; DIRSTACK[1]="$PWD"; popd; mkdir -p artifacts' \
    'Unknown working directories' "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16995): a read in a subshell preserves the parent PWD" \
    'pushd -n ..; (read -r PWD); mkdir -p build; DIRSTACK[1]="$PWD"; popd; mkdir -p artifacts' \
    "$WT_LINKED_DIR/src" artifacts "$WT_LINKED_DIR/src"
assert_write_cwds "write-confinement (#16995): a fresh explicit PWD can supply the saved directory" \
    "pushd src; mkdir -p build; PWD=\"$WT_LINKED_DIR\"; DIRSTACK[1]=\"\$PWD\"; popd; mkdir -p artifacts" \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"

assert_write_cwds "write-confinement (#16995): a negative zero index succeeds on an empty stack" \
    'pushd -0 && pushd src; mkdir -p artifacts' "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/src"

# Ordinary worktree commands from the review keep their allowed verdicts.
assert_allow "write-confinement (#16962): a successful push and pop with an exit fallback allow a worktree write" \
    'pushd src >/dev/null && popd >/dev/null || exit 1; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a standalone function definition can push from a local binding" \
    'f() {
        local d=src
        CDPATH= builtin pushd "$d" && mkdir -p .
    }' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): cdable_vars with a worktree-local directory allows" \
    'shopt -s cdable_vars; location=src; pushd location && mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a diagnostic preserves a later worktree-local directory binding" \
    'shopt -s cdable_vars; echo ready; location=src; pushd location && mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): an existing local directory cannot rule out an unknown cdable_vars fallback" \
    'shopt -s cdable_vars; echo ready; pushd src && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): dirs -c leaves no saved directory for a later pop" \
    "pushd -n \"$WT_REPO_LINKED\"; dirs -c; popd; mkdir -p ." "$WT_LINKED_DIR"

# The search order at execution time depends on which directories exist.
# Even a hit in the first entry leaves later entries and the local fallback
# possible. The absent search directory is a prospective destination too.
mkdir -p "$WT_LINKED_DIR/search-16995/src"
for navigation in 'cd src' 'command pushd src' 'pushd -n src && popd'; do
    assert_write_cwds "write-confinement (#16995): $navigation checks every search destination" \
        "CDPATH=search-16995:missing-16995:.; $navigation && mkdir -p artifacts" "$WT_LINKED_DIR" artifacts \
        "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/search-16995/src" "$WT_LINKED_DIR/missing-16995/src"
done
assert_write_cwds "write-confinement (#16995): a successful search can use CDPATH, the operand, or its variable" \
    'shopt -s cdable_vars; CDPATH=search-16995; src=docs; cd src && mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/search-16995/src" "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/docs"
assert_deny_reason_matches "write-confinement (#16995): a search exceeding the directory bound is unknown" \
    'CDPATH=a:b:c:d:e:f:g:h; cd src && mkdir -p artifacts' 'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a shell-maintained variable leaves the fallback unknown" \
    'shopt -s cdable_vars; SECONDS=0; cd SECONDS && mkdir -p artifacts' 'Unknown working directories' "$WT_LINKED_DIR"
CDPATH="$WT_LINKED_DIR" assert_deny_reason_matches "write-confinement (#16995): a wrapped push also checks the local fallback of inherited CDPATH" \
    'command pushd "src" && mkdir -p .' \
    "write to '$_P16962_MAIN_RE/src' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_write_cwds "write-confinement (#16995): an assigned CDPATH applies to an expanded relative operand" \
    'CDPATH=search-16995; dir=src; builtin pushd "$dir" && mkdir -p artifacts' "$WT_LINKED_DIR" artifacts \
    "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/search-16995/src"
assert_write_cwds "write-confinement (#16995): exported CDPATH retains a missing first entry" \
    'export CDPATH=missing-16995:search-16995; echo CDPATH; builtin pushd src && mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/search-16995/src" "$WT_LINKED_DIR/missing-16995/src"
mkdir -p "$WT_LINKED_DIR/defaults"
assert_deny_reason_matches "write-confinement (#16995): an empty first CDPATH entry includes the local directory" \
    'CDPATH=:.loom/worktrees/issue-1; command pushd defaults && mkdir -p .' \
    "write to '$_P16962_MAIN_RE/defaults' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_allow_env "write-confinement (#16995): an explicit dot component uses the incoming directory" \
    "CDPATH=$WT_REPO_LINKED" 'command pushd ./src && mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a dynamic CDPATH leaves the selected directory unknown" \
    'CDPATH="$unresolved"; command pushd src && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"

assert_allow_env "write-confinement (#16995): an empty assignment clears inherited CDPATH" \
    "CDPATH=$WT_REPO_LINKED" 'CDPATH=""; command pushd src; mkdir -p .' "$WT_LINKED_DIR"
assert_allow_env "write-confinement (#16995): builtin unset clears inherited CDPATH before a bare push" \
    "CDPATH=$WT_REPO_LINKED" 'builtin unset -v -- "CDPATH"; pushd src; mkdir -p .' "$WT_LINKED_DIR"
assert_allow_env "write-confinement (#16995): unset clears inherited CDPATH before a wrapped push" \
    "CDPATH=$WT_REPO_LINKED" 'unset CDPATH; builtin pushd src; mkdir -p .' "$WT_LINKED_DIR"
for transient in '(unset CDPATH)' 'CDPATH= true'; do
    CDPATH=search-16995 assert_write_cwds "write-confinement (#16995): $transient preserves inherited CDPATH" \
        "$transient; command pushd src && mkdir -p artifacts" "$WT_LINKED_DIR" artifacts \
        "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/search-16995/src"
done
assert_allow "write-confinement (#16995): printing CDPATH leaves the binding alone" \
    'printf "%s\n" CDPATH; pushd src && mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a literal directory test preserves CDPATH lookup" \
    'CDPATH=search-16995; builtin test -d src; pushd src; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a literal bracket directory test preserves CDPATH lookup" \
    'CDPATH=search-16995; [ -d src ]; pushd src; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): quoted bracket test arguments preserve CDPATH lookup" \
    'CDPATH=search-16995; builtin "[" "-d" src "]"; pushd src; mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): the bracket test requires a closing bracket" \
    'CDPATH=search-16995; [ -d src wrong; pushd src; mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a printf assignment invalidates the earlier CDPATH binding" \
    'CDPATH=; printf -v CDPATH %s ./src; builtin pushd src && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_allow_env "write-confinement (#16995): a fresh temporary CDPATH applies after an external command" \
    "CDPATH=$WT_REPO_LINKED" 'git status --short; CDPATH= builtin pushd src && mkdir -p .' "$WT_LINKED_DIR"
assert_allow_env "write-confinement (#16995): a redirect preserves the temporary CDPATH assignment" \
    "CDPATH=$WT_REPO_LINKED" 'CDPATH= 2>&1 builtin pushd src && mkdir -p .' "$WT_LINKED_DIR"

assert_allow_env "write-confinement (#16995): bare tilde uses the assigned HOME" \
    "HOME=$WT_REPO_LINKED" "HOME=\"$WT_LINKED_DIR/src\"; builtin pushd ~ && mkdir -p ." "$WT_REPO_LINKED"
assert_allow_env "write-confinement (#16995): tilde with a suffix uses the assigned HOME" \
    "HOME=$WT_REPO_LINKED" "HOME=\"$WT_LINKED_DIR\"; command pushd ~/src && mkdir -p ." "$WT_REPO_LINKED"
assert_allow_env "write-confinement (#16995): tilde uses the last definite HOME assignment" \
    "HOME=$WT_REPO_LINKED" "HOME=\"$WT_REPO_LINKED\"; HOME=\"$WT_LINKED_DIR\"; command pushd ~/src && mkdir -p ." "$WT_REPO_LINKED"
assert_allow_env "write-confinement (#16995): temporary HOME takes effect after tilde expansion" \
    "HOME=$WT_LINKED_DIR" "HOME=\"$WT_REPO_LINKED\" command pushd ~ && mkdir -p ." "$WT_REPO_LINKED"
assert_allow_env "write-confinement (#16995): a subshell assignment leaves the caller HOME intact" \
    "HOME=$WT_LINKED_DIR" "(HOME=\"$WT_REPO_LINKED\"); pushd ~ && mkdir -p ." "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16995): tilde with an unknown HOME leaves the cwd uncertain" \
    'HOME="$unresolved"; pushd ~ && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"

assert_allow "write-confinement (#16995): a failed push leaves the incoming cwd at a semicolon" \
    'builtin pushd ./missing-pr-16995; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed push leaves the incoming cwd at a newline" \
    $'command pushd ./missing-pr-16995\nmkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed push leaves the previous stack entry intact" \
    'pushd src; builtin pushd ./missing-pr-16995; builtin popd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed push skips the rest of its AND list" \
    'pushd ./missing-pr-16995 && pwd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed push keeps its stack through the AND list join" \
    $'pushd -n src; pushd ./missing-pr-16995 && { popd; pwd; }\npopd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed push feeds the OR fallback from the incoming cwd" \
    'pushd ./missing-pr-16995 && pwd || mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): both cwd candidates after an unproven push are in the worktree" \
    'git status --short; pushd ./src; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a fallback rejoins inside the worktree" \
    'pushd ./src || pwd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a successful push precedes a failed AND stage" \
    'pushd ./src && pushd ./missing-pr-16995 && pwd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed AND stage preserves the earlier push for popd" \
    'command pushd ./src && builtin pushd ./missing-pr-16995 && pwd; popd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a redirected push keeps the known cwd alternatives through the AND list" \
    'pushd ./src >/dev/null && pushd ./missing-pr-16995 && pwd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): both sides of an unproven push to a missing child are worktree-local at a semicolon" \
    'git status --short; builtin pushd ./missing-pr-16995; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): both AND list outcomes of a push to a missing child are worktree-local" \
    'git status --short; builtin pushd ./missing-pr-16995 && pwd; mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a relative write checks the incoming cwd as well as the push destination" \
    "git status --short; builtin pushd \"$WT_LINKED_DIR\"; mkdir -p rel.txt" \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$_P16962_MAIN"
assert_deny_reason_matches "write-confinement (#16995): a redirection checks the push destination after a fallback" \
    "command pushd \"$_P16962_MAIN\" || pwd; echo ok > rel.txt" \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$WT_LINKED_DIR"

# A third directory may enter through a later fallback. Every candidate is
# worktree-local, including after another relative cd in each directory.
mkdir -p "$WT_LINKED_DIR/one/sub" "$WT_LINKED_DIR/two/sub" "$WT_LINKED_DIR/sub"
assert_allow "write-confinement (#16995): relative cd follows each earlier fallback directory" \
    'pushd ./one || pushd ./two || pwd; cd sub; mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a middle fallback directory is checked alongside both worktree directories" \
    "pushd ./one || pushd \"$_P16962_MAIN\" || pwd; mkdir -p rel.txt" \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$WT_LINKED_DIR"

assert_allow "write-confinement (#16995): pop uses the replacement for its saved directory" \
    "pushd -n \"$WT_REPO_LINKED\"; DIRSTACK[1]=\"$WT_LINKED_DIR\"; popd; mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): the current PWD can replace a saved directory" \
    "pushd -n \"$WT_REPO_LINKED\"; DIRSTACK[1]=\"\$PWD\"; popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): replacing a deeper entry preserves the entries above it" \
    "pushd -n \"$WT_REPO_LINKED\"; pushd -n \"$WT_LINKED_DIR/src\"; DIRSTACK[2]=\"$WT_LINKED_DIR\"; popd && popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): replacing an entry in a subshell preserves the parent entry" \
    "pushd -n \"$WT_LINKED_DIR\"; (DIRSTACK[1]=\"$WT_REPO_LINKED\"); popd && mkdir -p ." "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16995): a pop of an unresolved replacement has an unknown destination" \
    'pushd -n src; DIRSTACK[1]="$unresolved"; popd && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"

assert_allow_env "write-confinement (#16995): a quoted HOME round trip restores the worktree" \
    "HOME=$HOME_FIXTURE_OUTSIDE" 'pushd "$HOME" && popd && mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a single quoted directory after -- preserves the return directory" \
    'command pushd -- "$directory" && popd && mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): a failed unknown push may leave the original entry on the stack" \
    'pushd -n src; command pushd -- "$directory" && pwd; popd && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a failed push leaves the fallback in the worktree" \
    "command pushd \"$_P16962_MAIN/missing-16962\" || mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): successive failed pushes retain the incoming worktree" \
    "command pushd \"$_P16962_MAIN/missing-a\" || builtin pushd \"$_P16962_MAIN/missing-b\" || mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a stack rotation between worktree directories allows" \
    'pushd src && pushd +1 && mkdir -p .' "$WT_LINKED_DIR"

# Check the actual directory as well as the verdict. Several distinct paths
# below are all in the same checkout.
_P16962_DEFAULTS="write to '$_P16962_MAIN_RE/defaults/rel\\.txt' resolves to the main repository checkout"
_P16962_HOOKS="write to '$_P16962_MAIN_RE/defaults/hooks/rel\\.txt' resolves to the main repository checkout"
assert_deny_reason_matches "write-confinement (#16962): the failed push fallback pops the original saved entry" \
    'pushd -n hooks; command pushd missing-16962 || { popd; mkdir -p rel.txt; }' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): readonly PWD can report failure after pushd changed directories" \
    'readonly PWD; command pushd src || mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): a declaration can assign and mark a directory variable readonly together" \
    'declare -r OLDPWD=.; command pushd src || mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16995): an expanded value can still mark OLDPWD readonly" \
    'declare "-r" OLDPWD="$PWD"; pushd src || mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
for _decl16995 in declare readonly 'declare -r --'; do
    assert_allow "write-confinement (#16995): $_decl16995 preserves cwd tracking for an unrelated assignment" \
        "$_decl16995 "'build="$PWD/build"; pushd src; mkdir -p .' "$WT_LINKED_DIR"
done
assert_allow "write-confinement (#16995): a subshell's readonly PWD leaves parent cwd tracking intact" \
    '(readonly PWD); pushd src; mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): an exiting failure handler leaves the successful push destination" \
    'command pushd hooks || exit 1; mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): a wrapped and quoted stack clear leaves the cwd in place" \
    'pushd -n hooks; builtin dirs -p "-c"; popd; mkdir -p rel.txt' "$_P16962_DEFAULTS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): a rejected clear preserves the saved directory" \
    'pushd -n hooks; dirs -c -x; popd; mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): a conditional stack clear cannot prove an empty stack" \
    'pushd -n src; false && dirs -c; popd; mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): a disabled dirs builtin cannot prove an empty stack" \
    'pushd -n src; enable -n dirs; dirs -c; popd; mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): a subshell clear preserves the parent stack" \
    'pushd -n hooks; (dirs -c); popd; mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_write_cwds "write-confinement (#16962): a diagnostic preserves the fresh cdable_vars fallback" \
    'shopt -s cdable_vars; echo ready; location=src; pushd location && mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/location" "$WT_LINKED_DIR/src"
assert_deny_reason_matches "write-confinement (#16962): creating a lookup candidate makes the directory uncertain" \
    'shopt -s cdable_vars; mkdir -p location; location=src; pushd location && mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a rejected two-directory push leaves the worktree cwd alone" \
    "command pushd \"$_P16962_MAIN\" src; mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): an empty quoted positional parameter counts as a second directory" \
    'command pushd src "$1"; mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): a rejected push with a quoted positional parameter preserves the stack" \
    'pushd hooks; builtin pushd .. "${10}"; popd; mkdir -p rel.txt' "$_P16962_DEFAULTS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): a rejected push preserves the earlier saved entry" \
    'pushd hooks; builtin pushd .. .; popd; mkdir -p rel.txt' "$_P16962_DEFAULTS" "$_P16962_MAIN/defaults"
assert_write_cwds "write-confinement (#16995): cdable_vars includes its fallback even with an existing local directory" \
    'shopt -s cdable_vars; src=search-16995; pushd src && mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR/src" "$WT_LINKED_DIR/search-16995"
assert_deny_reason_matches "write-confinement (#16995): cdable_vars also checks an existing local directory" \
    'shopt -s cdable_vars; hooks=..; pushd hooks && mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_allow "write-confinement (#16962): a failed pop keeps the worktree cwd in its fallback" \
    "command pushd -n \"$_P16962_MAIN/missing-16962\"; builtin popd || mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a redirected pop keeps the incoming cwd on failure" \
    "command pushd -n \"$_P16962_MAIN/missing-16962\"; builtin popd >/dev/null || mkdir -p ." "$WT_LINKED_DIR"
# A failed pop preserves both the incoming cwd and the saved entries.
assert_deny "write-confinement (#16995): a pop checks the prospective directory at a semicolon" \
    "command pushd -n \"$_P16962_MAIN/missing-16962\"; builtin popd; mkdir -p ." "$WT_LINKED_DIR"
assert_deny "write-confinement (#16995): a pop checks the prospective directory at a newline" \
    "command pushd -n \"$_P16962_MAIN/missing-16962\"; builtin popd
     mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed pop leaves the entry for a later stack-only pop" \
    "pushd -n \"$WT_LINKED_DIR\"; pushd -n ./missing-16962; popd || { popd -n && popd && mkdir -p .; }" "$_P16962_MAIN"
assert_allow "write-confinement (#16995): both possible pop destinations are worktree-local" \
    'pushd -n src; git status --short; builtin popd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): done preserves the directory saved before the loop" \
    'pushd src; while false; do cd missing-sub-16995 2>/dev/null; done; popd; mkdir -p .' "$WT_LINKED_DIR"
_pop16995_saved="$WT_LINKED_DIR/saved-16995"
mkdir -p "$_pop16995_saved"
assert_write_cwds "write-confinement (#16995): removing the saved directory can leave popd in either directory" \
    "pushd \"$WT_LINKED_DIR\"; if true; then rmdir saved-16995; fi; builtin popd; mkdir -p ." \
    "$_pop16995_saved" . "$_pop16995_saved" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): an unproven push to dot retains the worktree cwd" \
    'git status --short; pushd .; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): redundant dot components retain the worktree cwd" \
    'git status --short; pushd ././; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a quoted dot retains the worktree cwd" \
    'git status --short; pushd "."; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): mixed quoting on dot components retains the worktree cwd" \
    'git status --short; pushd ./"."/; mkdir -p .' "$WT_LINKED_DIR"

assert_allow "write-confinement (#16995): a failed swap keeps the incoming cwd" \
    'command pushd -n ./missing-pr-16995; builtin pushd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed rotation keeps the incoming cwd" \
    'command pushd -n ./missing-pr-16995; builtin pushd +1; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16995): a failed swap replaces the failed entry with the incoming directory" \
    "pushd -n \"$WT_LINKED_DIR/src\"; pushd -n ./missing-pr-16995; pushd || { popd && popd && mkdir -p .; }" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16995): a failed rotation leaves the next rotated entry for popd" \
    "pushd -n \"$WT_LINKED_DIR/src\"; pushd -n ./missing-pr-16995; pushd +1 || { popd && mkdir -p .; }" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16995): a failed rotation preserves the reordered stack at an AND list boundary" \
    "pushd -n \"$WT_LINKED_DIR/src\"; pushd -n ./missing-pr-16995; pushd +1 && pwd; popd && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#16995): both possible rotation destinations are worktree-local" \
    'pushd -n src; git status --short; builtin pushd +1; mkdir -p .' "$WT_LINKED_DIR"

assert_allow "write-confinement (#16962): an exiting pop fallback leaves only the successful cwd afterward" \
    'pushd src; builtin popd || exit 1; mkdir -p .' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): readonly OLDPWD can report failure after popd changed directories" \
    'readonly OLDPWD; command pushd -n src; builtin popd || mkdir -p .' \
    'Unknown working directories' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16962): a successful pop uses the saved directory on its success path" \
    'command pushd -n hooks; builtin popd && mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): index zero retains the current directory" \
    'command pushd +0; mkdir -p rel.txt' "$_P16962_DEFAULTS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): quoted -n keeps the current directory" \
    "command pushd '-n' hooks; mkdir -p rel.txt" "$_P16962_DEFAULTS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): pop enters a directory saved with -n" \
    'command pushd -n hooks; popd; mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): a rotation selects the requested saved directory" \
    'pushd defaults && pushd hooks && command pushd "+1" && mkdir -p rel.txt' "$_P16962_DEFAULTS" "$_P16962_MAIN"
assert_deny_reason_matches "write-confinement (#16962): a pop uses the remaining rotated stack" \
    'pushd defaults && pushd hooks && command pushd -1 && popd && mkdir -p rel.txt' \
    "write to '$_P16962_REL' resolves to the main repository checkout" "$_P16962_MAIN"
assert_deny_reason_matches "write-confinement (#16962): an operand-free push swaps the top two entries" \
    'pushd defaults && pushd hooks && builtin pushd && popd && mkdir -p rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN"
mkdir -p "$_P16962_MAIN/defaults/+1"
assert_deny_reason_matches "write-confinement (#16962): an index after -- is a directory name" \
    'command pushd -- +1; mkdir -p rel.txt' \
    "write to '$_P16962_MAIN_RE/defaults/\\+1/rel\\.txt' resolves to the main repository checkout" "$_P16962_MAIN/defaults"
for _p16962_fd in '3>/dev/null' '{fd}>/dev/null' '{fd}>&1'; do
    assert_allow "write-confinement (#16962): popd -n with $_p16962_fd retains the worktree cwd" \
        "pushd src; command popd $_p16962_fd -n; mkdir -p ." "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#16962): a named descriptor opens its file before the pop" \
    'pushd hooks; command popd {fd}>rel.txt' "$_P16962_HOOKS" "$_P16962_MAIN/defaults"
assert_deny_reason_matches "write-confinement (#16962): a named fd does not accept a filename for duplication" \
    'pushd hooks; command popd -n {fd}>&filename; mkdir -p rel.txt' 'repo#600' "$_P16962_MAIN/defaults"

# --- #16942: a pushd / popd BEHIND a leading redirection is the same directory
# change as the bare word. The write-target scan read that word off the first
# whitespace token of the segment, so in `> /dev/null pushd MAIN` the operator
# was the first token: the pushd was never recorded, and `> /dev/null popd`
# never restored the saved cwd. A relative write after it was then judged
# against a directory the shell had already left. Same fixture and cwds as
# #12082: P = the main checkout, wt = the linked `.loom-managed` worktree.
# Probed on origin/main @ 7caf30cb8. The rows whose verdict changed are the
# ones a group marks "was ALLOW" -- twenty-two: groups 1, 2 and 2b from the
# worktree cwd, groups 5 and 6 from the main cwd, and the last row of group 5
# -- plus two false denies removed (groups 2b and 4: a pushd out of the tree,
# judged against the main checkout before). Every other row already had the
# verdict pinned here.
_C16942_MAIN_RE=$(printf '%s' "$WT_REPO_LINKED" | sed 's/[][\.*^$+?(){}|/]/\\&/g')
_C16942_EVIL="write to '$_C16942_MAIN_RE/evil\\.sh' resolves to the main repository checkout"
_C16942_REL="write to '$_C16942_MAIN_RE/rel\\.txt' resolves to the main repository checkout"

for _c16942 in "wt:$WT_LINKED_DIR" "main:$WT_REPO_LINKED"; do
    _l16942="${_c16942%%:*}"; _d16942="${_c16942#*:}"

    # 1. The issue's first two reproductions (was ALLOW from the worktree).
    assert_deny_reason_matches "write-confinement (#16942 repro 1, cwd=$_l16942): '> /dev/null pushd \"P\"' is tracked, the relative redirect denies naming the target" \
        "> /dev/null pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942 repro 2, cwd=$_l16942): '> /dev/null pushd \"P\"' is tracked, the relative cp denies naming the target" \
        "> /dev/null pushd \"$WT_REPO_LINKED\" >/dev/null && cp /tmp/a.sh rel.txt" "$_C16942_REL" "$_d16942"

    # 2. Every operator spelling that can stand in front of the word (was
    #    ALLOW from the worktree). `2>&1` and `>&2` reach the scan as two
    #    segments, the operator and then its operand.
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '2>/dev/null pushd \"P\"' denies naming the target" \
        "2>/dev/null pushd \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): attached '>/dev/null pushd \"P\"' denies naming the target" \
        ">/dev/null pushd \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '&>/dev/null pushd \"P\"' denies naming the target" \
        "&>/dev/null pushd \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): input redirection '< /dev/null pushd \"P\"' denies naming the target" \
        "< /dev/null pushd \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '2>&1 pushd \"P\"' (cut at the &) denies naming the target" \
        "2>&1 pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '>&2 pushd \"P\"' (cut at the &) denies naming the target" \
        ">&2 pushd \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"

    # 2b. The operator head that ends the cut segment may stand behind an
    #     earlier redirection of the same command (`> /dev/null 2>&1 pushd`),
    #     and it may be an input dup (`2<&1`, `<&0`, `0<&1`) or the clobber
    #     operator (`>|`) (was ALLOW from the worktree). The last row pins
    #     that a tracked pushd out of the tree keeps allowing from either cwd.
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '> /dev/null 2>&1 pushd \"P\"' (cut inside the second redirection) denies naming the target" \
        "> /dev/null 2>&1 pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '2<&1 pushd \"P\"' (cut at the &) denies naming the target" \
        "2<&1 pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '<&0 pushd \"P\"' (cut at the &) denies naming the target" \
        "<&0 pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '0<&1 pushd \"P\"' (cut at the &) denies naming the target" \
        "0<&1 pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_deny_reason_matches "write-confinement (#16942, cwd=$_l16942): '>|/dev/null pushd \"P\"' (cut at the |) denies naming the target" \
        ">|/dev/null pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"
    assert_allow "write-confinement (#16942, cwd=$_l16942): '> /dev/null 2>&1 pushd /tmp' is tracked, the relative write lands in /tmp and allows" \
        "> /dev/null 2>&1 pushd /tmp >/dev/null && echo hi > a16942g.txt" "$_d16942"

    # 3. Control: the bare word keeps its verdict.
    assert_deny_reason_matches "write-confinement (#16942 control, cwd=$_l16942): 'pushd \"P\"' denies naming the target" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null && echo hi > evil.sh" "$_C16942_EVIL" "$_d16942"

    # 4. A pushd out of the tree is tracked, and the relative write is no
    #    longer read as a main-checkout write. The row was DENIED from the
    #    main cwd before (the #12082 false deny), because the pushd behind a
    #    redirection was not tracked.
    assert_allow "write-confinement (#16942, cwd=$_l16942): '> /dev/null pushd /tmp' is tracked, the relative write lands in /tmp and allows" \
        "> /dev/null pushd /tmp >/dev/null && echo hi > a16942.txt" "$_d16942"
done
# `pushd -n DIR` changes no directory, so the bare verdict of the write is
# kept from either cwd: allowed inside the worktree, denied at the main cwd.
assert_allow "write-confinement (#16942 control): 'pushd -n DIR' changes no directory and allows from the worktree" \
    "pushd -n /tmp >/dev/null && echo hi > in-tree-$$-16942a.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null pushd -n DIR' changes no directory and allows from the worktree" \
    "> /dev/null pushd -n /tmp && echo hi > in-tree-$$-16942b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '2>&1 pushd -n DIR' changes no directory and allows from the worktree" \
    "2>&1 pushd -n /tmp && echo hi > in-tree-$$-16942c.txt" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16942 control): 'pushd -n DIR' changes no directory, so the write from the main cwd still denies" \
    "pushd -n /tmp >/dev/null && echo hi > in-tree-$$-16942d.txt" "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): '> /dev/null pushd -n DIR' changes no directory, so the write from the main cwd still denies" \
    "> /dev/null pushd -n /tmp && echo hi > in-tree-$$-16942e.txt" "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): '2>&1 pushd -n DIR' changes no directory, so the write from the main cwd still denies" \
    "2>&1 pushd -n /tmp && echo hi > in-tree-$$-16942f.txt" "$WT_REPO_LINKED"

# 5. The issue's third reproduction: `> /dev/null popd` restores the pre-pushd
#    cwd (was ALLOW from the main cwd). From the worktree cwd the same command
#    lands back inside the worktree, which is the verdict of its #12082
#    control; the last row is the worktree-side proof that the popd ran
#    (it was ALLOW there too: judged against /tmp).
assert_deny_reason_matches "write-confinement (#16942 repro 3, cwd=main): '> /dev/null popd' restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; > /dev/null popd; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942 repro 3, cwd=wt): '> /dev/null popd' restores the worktree cwd, so the relative cp lands in the worktree and allows" \
    "pushd /tmp >/dev/null; > /dev/null popd; cp /tmp/a.sh rel.txt" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16942 repro 3, cwd=wt): after '> /dev/null popd' a relative cp that walks out of the worktree denies naming the target" \
    "pushd /tmp >/dev/null; > /dev/null popd; cp /tmp/a.sh ../../../defaults/hooks/rel.txt" \
    "write to '$_C16942_MAIN_RE/defaults/hooks/rel\\.txt' resolves to the main repository checkout" "$WT_LINKED_DIR"

# 6. The other operator spellings in front of popd, and the #12082 popd
#    control with a leading redirection (all were ALLOW from the main cwd).
assert_deny_reason_matches "write-confinement (#16942, cwd=main): '2>/dev/null popd' restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; 2>/dev/null popd; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16942, cwd=main): '2>&1 popd' restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; 2>&1 popd; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16942, cwd=main): '</dev/null popd' restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; </dev/null popd; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16942 / #12082 control, cwd=main): '> /dev/null popd' restores the pre-pushd cwd, the relative redirect denies naming the target" \
    "pushd /tmp >/dev/null; > /dev/null popd >/dev/null; echo x > b16942.txt" \
    "write to '$_C16942_MAIN_RE/b16942\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
# The combined and the input-dup spellings of the same popd (were ALLOW from
# the main cwd), and the worktree-side control that keeps allowing.
assert_deny_reason_matches "write-confinement (#16942, cwd=main): '> /dev/null 2>&1 popd' restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; > /dev/null 2>&1 popd; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16942, cwd=main): '2<&1 popd' restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; 2<&1 popd >/dev/null; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16942, cwd=main): '>|/dev/null popd' (cut at the |) restores the pre-pushd cwd, the relative cp denies naming the target" \
    "pushd /tmp >/dev/null; >|/dev/null popd >/dev/null; cp /tmp/a.sh rel.txt" "$_C16942_REL" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942 control, cwd=wt): '> /dev/null 2>&1 popd' restores the worktree cwd, so the relative cp lands in the worktree and allows" \
    "pushd /tmp >/dev/null; > /dev/null 2>&1 popd; cp /tmp/a.sh rel.txt" "$WT_LINKED_DIR"

# 7. The redirection that was stepped over is still judged, in the cwd the
#    command starts in (pins: each already denied before the fix). A target
#    that follows the popd word is the popd segment own redirection (#16943,
#    filed separately) and is not pinned here.
assert_deny_reason_matches "write-confinement (#16942, cwd=wt): a main-checkout target of the leading redirection itself denies naming it" \
    "> \"$WT_REPO_LINKED/lead.sh\" pushd /tmp >/dev/null" \
    "write to '$_C16942_MAIN_RE/lead\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16942, cwd=wt): a main-checkout target in front of popd denies naming it" \
    "pushd /tmp >/dev/null; > \"$WT_REPO_LINKED/lead-popd.sh\" popd" \
    "write to '$_C16942_MAIN_RE/lead-popd\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16942, cwd=wt): a main-checkout target ahead of a cut operator ('> \"P/f\" 2>&1 pushd /tmp') denies naming it" \
    "> \"$WT_REPO_LINKED/lead-glued.sh\" 2>&1 pushd /tmp >/dev/null" \
    "write to '$_C16942_MAIN_RE/lead-glued\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"

# 8. A pushd that is only an ARGUMENT of an earlier command changes nothing:
#    `echo hi 2>&1 pushd "P"` runs echo. The relative cp after it lands in the
#    worktree and must keep allowing there.
assert_allow "write-confinement (#16942 control): a pushd behind another command and '2>&1' is an argument, not a directory change" \
    "echo hi 2>&1 pushd \"$WT_REPO_LINKED\"; cp /tmp/a.sh arg16942.txt" "$WT_LINKED_DIR"

# 8b. The same once the command before the word carries a redirection of its
#     own, and once qsplit() has cut it twice: the command word (echo) is
#     still the one in the FIRST segment, so the pushd word stays an argument
#     and the relative write keeps allowing from the worktree.
assert_allow "write-confinement (#16942 control): a pushd behind 'echo hi > /dev/null 2>&1' is an argument, not a directory change" \
    "echo hi > /dev/null 2>&1 pushd \"$WT_REPO_LINKED\" >/dev/null; cp /tmp/a.sh arg16942b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942 control): a pushd behind a command cut twice ('echo a 2>&1 3>&1') is an argument, not a directory change" \
    "echo a 2>&1 3>&1 pushd \"$WT_REPO_LINKED\" >/dev/null; echo hi > arg16942c.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942 control): a pushd behind 'echo hi >|/dev/null' is an argument, not a directory change" \
    "echo hi >|/dev/null pushd \"$WT_REPO_LINKED\" >/dev/null; cp /tmp/a.sh arg16942d.txt" "$WT_LINKED_DIR"

# 9. A pushd / popd behind a redirection that runs in a PIPELINE or as a
#    BACKGROUND job changes the stack and cwd of a subshell only, so the
#    parent shell stays put (Judge finding on #17015; each was ALLOW on the
#    merge base). Controls: the same words as plain `;` commands still track.
assert_allow "write-confinement (#16942): '> /dev/null pushd P | cat' runs in a subshell, the relative write stays in the worktree and allows" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" | cat; echo hi > sub16942a.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null pushd P &' runs in a background job, the relative write stays in the worktree and allows" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" & echo hi > sub16942b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): 'cat | > /dev/null pushd P' runs in a pipeline subshell and allows" \
    "cat /dev/null | > /dev/null pushd \"$WT_REPO_LINKED\"; echo hi > sub16942c.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null popd | cat' does not pop the parent stack, the write stays in /tmp and allows" \
    "pushd /tmp >/dev/null || exit; > /dev/null popd | cat; echo hi > sub16942d.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): '> /dev/null popd &' does not pop the parent stack, the write stays in /tmp and allows" \
    "pushd /tmp >/dev/null || exit; > /dev/null popd & echo hi > sub16942e.txt" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#16942 control): '> /dev/null pushd P && ...' is a plain command and still tracks" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$_C16942_EVIL" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16942 control): '> /dev/null pushd P 2>&1 && ...' (cut inside a redirection) still tracks" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" 2>&1 && echo hi > evil.sh" "$_C16942_EVIL" "$WT_LINKED_DIR"
# A trailing `2>&1` / `>&2` is cut by qsplit() as its own segment; the `|` / `&`
# after it is what scopes the command to a subshell (forward walk, #16942).
assert_allow "write-confinement (#16942): '> /dev/null pushd P 2>&1 | cat' runs in a subshell and allows" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" 2>&1 | cat; echo hi > sub16942f.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null pushd P 2>&1 &' runs in a background job and allows" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" 2>&1 & echo hi > sub16942g.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null pushd P >&2 | cat' runs in a subshell and allows" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" >&2 | cat; echo hi > sub16942h.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null popd 2>&1 | cat' does not pop the parent stack and allows" \
    "pushd /tmp >/dev/null || exit; > /dev/null popd 2>&1 | cat; echo hi > sub16942i.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): '> /dev/null popd 2>&1 &' does not pop the parent stack and allows" \
    "pushd /tmp >/dev/null || exit; > /dev/null popd 2>&1 & echo hi > sub16942j.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): '2>&1 pushd P 2>&1 | cat' (glued prefix) runs in a subshell and allows" \
    "> /dev/null 2>&1 pushd \"$WT_REPO_LINKED\" 2>&1 | cat; echo hi > sub16942k.txt" "$WT_LINKED_DIR"

# 10. A declaration keyword is the command word: `pushd` / `popd` after it is an
#     operand naming a variable, never a directory change. The shell stays in
#     /tmp after the real pushd, so the relative write allows.
for _decl16942 in export readonly declare typeset local; do
    assert_allow "write-confinement (#16942): '$_decl16942 >/dev/null popd' declares a variable and does not pop, the write stays in /tmp and allows" \
        "pushd /tmp >/dev/null || exit; $_decl16942 >/dev/null popd; echo hi > decl16942-$_decl16942.txt" "$WT_REPO_LINKED"
done
assert_allow "write-confinement (#16942): 'export >/dev/null pushd P' declares a variable and does not push, the write stays in the worktree and allows" \
    "export >/dev/null pushd \"$WT_REPO_LINKED\"; echo hi > decl16942-push.txt" "$WT_LINKED_DIR"
# A foreground pushd after a background job changes this shell's cwd; a pushd
# inside a backgrounded AND-OR list does not (the whole list is the job).
assert_deny "write-confinement (#16942): 'sleep 1 & > /dev/null pushd P' is a foreground pushd and the relative write lands in P, denies" \
    "sleep 1 & > /dev/null pushd \"$WT_REPO_LINKED\"; echo hi > fg16942a.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): '> /dev/null pushd P && true &' backgrounds the whole list and allows" \
    "> /dev/null pushd \"$WT_REPO_LINKED\" && true & echo hi > fg16942b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): 'pushd /tmp; true && > /dev/null popd &' backgrounds the whole list, no pop, allows" \
    "pushd /tmp >/dev/null || exit; true && > /dev/null popd & echo hi > fg16942c.txt" "$WT_REPO_LINKED"

# A later pipeline is a separate command in the same AND-OR list. Adding a
# stage must preserve the cwd set by the preceding standalone builtin.
for _pipe16942 in 'true | true' 'true | true | true'; do
    assert_allow "write-confinement (#16942): foreground pushd survives a later pipeline ($_pipe16942)" \
        "> /dev/null pushd \"$WT_LINKED_DIR\" && $_pipe16942 && mkdir -p ." "$WT_REPO_LINKED"
    assert_allow "write-confinement (#16942): foreground popd survives a later pipeline ($_pipe16942)" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null; > /dev/null popd && $_pipe16942 && mkdir -p ." "$WT_LINKED_DIR"
done

# In the child, succeeding commands inherit the directory change. The parent
# keeps its own cwd and saved stack entries for the commands after `&`.
assert_allow "write-confinement (#16942): a background list uses the cwd set by its pushd" \
    "> /dev/null pushd \"$WT_LINKED_DIR\" && mkdir -p . & wait" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): a background list uses the cwd restored by its popd" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; > /dev/null popd && mkdir -p . & > /dev/null popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): a child reusing a stack slot preserves the parent's saved directory" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; > /dev/null popd && cd \"$WT_REPO_LINKED\" && > /dev/null pushd \"$WT_LINKED_DIR\" & > /dev/null popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): a counted popd in a background list preserves the parent's known stack" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; true && > /dev/null popd +1 & > /dev/null popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): a multiline background list keeps its cwd across a later pipeline" \
    "false ||
        2>&1 pushd \"$WT_LINKED_DIR\" &&
        true |& true |
        true && mkdir -p . & wait" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): a background list restores the enclosing cwd after a grouped command" \
    "( > /dev/null pushd \"$WT_REPO_LINKED\"; true ) && true & mkdir -p ." "$WT_LINKED_DIR"

# A stage may be a compound command. Its directory stack lives until the
# whole stage finishes, on either side of a pipe.
assert_allow "write-confinement (#16942): pushd feeds the next command inside a piped subshell" \
    "true | ( pushd \"$WT_LINKED_DIR\" >/dev/null && mkdir -p . )" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): a piped brace group inherits the stack and pops it locally" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; true | { > /dev/null popd && mkdir -p .; }; popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): a left-hand brace stage returns the parent cwd" \
    "{ true && pushd \"$WT_REPO_LINKED\" >/dev/null; } | true; mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): a pipeline builtin opens redirects after fd duplication in its incoming cwd" \
    "pushd \"$WT_REPO_LINKED\" 2>&1 >local.txt | true; mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): the subshell stage opens its output file before its pushd" \
    "true | ( pushd \"$WT_REPO_LINKED\" >/dev/null && true ) >local.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): the brace stage opens its output file before its pushd" \
    "true | { pushd \"$WT_REPO_LINKED\" >/dev/null; } >local.txt" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16942): a brace stage returns to its main-checkout parent" \
    "true | { true && pushd \"$WT_LINKED_DIR\" >/dev/null; }; mkdir -p ." "$WT_REPO_LINKED"

# Redirection operators delimit words even with no intervening whitespace.
for _redirect17015 in '</dev/null> /dev/null' '< /dev/null>/dev/null' \
    '</dev/null>/dev/null 3</dev/null' '2>&1>/dev/null' '<<< "label<with space">/dev/null' \
    '<<< label\<>/dev/null'; do
    assert_allow "write-confinement (#17015): adjacent leading redirects preserve pushd ($_redirect17015)" \
        "$_redirect17015 pushd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
    assert_allow "write-confinement (#17015): adjacent leading redirects preserve popd ($_redirect17015)" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null; $_redirect17015 popd && mkdir -p ." "$WT_LINKED_DIR"
done

# The directory stack belongs to the caller. A helper that only changes the
# working directory leaves the saved entry available for the next popd.
mkdir -p "$WT_LINKED_DIR/src/package"
assert_allow "write-confinement (#17015): popd restores the worktree after a helper uses cd" \
    'enter_package() { cd package; }; pushd src && enter_package && popd && mkdir -p .' "$WT_LINKED_DIR"
assert_deny "write-confinement (#17015): popd restores a saved main checkout after a helper uses cd" \
    "enter_package() { cd package; }; pushd \"$WT_LINKED_DIR/src\" && enter_package && popd && mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a stack-changing helper can leave another entry above the worktree" \
    "enter_package() { pushd \"$WT_LINKED_DIR/src\"; }; pushd \"$WT_REPO_LINKED\" && enter_package && popd && mkdir -p ." "$WT_LINKED_DIR"
assert_deny "write-confinement (#17015): a helper uses the cd binding in effect when called" \
    "enter_package() { cd package; }; cd() { pushd \"$WT_LINKED_DIR/src\"; }; pushd \"$WT_REPO_LINKED\" && enter_package && popd && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a pushd in a helper subshell leaves the caller in its worktree" \
    "enter_package() { (pushd \"$WT_REPO_LINKED\"); }; enter_package && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a helper using popd -n changes only the saved stack" \
    "discard_saved() { popd -n; }; pushd \"$WT_LINKED_DIR\" && discard_saved && mkdir -p ." "$WT_REPO_LINKED"

# A reserved word and its command can occupy the same or separate lines.
for _after_if17015 in ' ' $'\n' ''; do
    assert_allow "write-confinement (#17015): redirected pushd in the if condition enters the worktree" \
        "if${_after_if17015}> /dev/null pushd \"$WT_LINKED_DIR\"; then
            mkdir -p .
        else exit 1; fi" "$WT_REPO_LINKED"
    assert_allow "write-confinement (#17015): redirected popd in the if condition restores the worktree" \
        "pushd \"$WT_REPO_LINKED\"; if${_after_if17015}> /dev/null popd; then
            mkdir -p .
        else exit 1; fi" "$WT_LINKED_DIR"
done
assert_allow "write-confinement (#17015): a condition reads the directory operand past a descriptor redirect" \
    "if 2>&1 pushd >/dev/null \"$WT_LINKED_DIR\"; then
        mkdir -p .
     else exit 1; fi" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): the else branch can run in the directory before pushd" \
    "if >/dev/null pushd \"$WT_LINKED_DIR/missing\"; then :; else
        mkdir -p .
    fi" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a skipped then branch leaves the original directory after fi" \
    "if false; then >/dev/null pushd \"$WT_LINKED_DIR\"; fi; mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): the right side of an OR condition can be skipped" \
    "if true || >/dev/null pushd \"$WT_LINKED_DIR\"; then
        mkdir -p .
    fi" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a write sharing the then line uses the directory entered by pushd" \
    "if >/dev/null pushd \"$WT_REPO_LINKED\"; then mkdir -p .; fi" "$WT_LINKED_DIR"

# Each group starts its own AND-OR list. A terminator inside the braces
# backgrounds that list, while a terminator after the braces belongs outside.
for _builtin16942 in cd pushd; do
    assert_allow "write-confinement (#16942): an inner background job preserves an earlier foreground $_builtin16942" \
        "$_builtin16942 \"$WT_LINKED_DIR\" && { true & wait; } && mkdir -p ." "$WT_REPO_LINKED"
    assert_allow "write-confinement (#16942): a case-arm job preserves an earlier foreground $_builtin16942" \
        "$_builtin16942 \"$WT_LINKED_DIR\" && case ready in ready) true & wait ;; esac && mkdir -p ." "$WT_REPO_LINKED"
    assert_allow "write-confinement (#16942): a final foreground pipeline stage runs $_builtin16942 with lastpipe" \
        "shopt -s lastpipe; : | $_builtin16942 \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
done
assert_allow "write-confinement (#16942): a nested case and alternative pattern preserve the earlier pushd" \
    "pushd \"$WT_LINKED_DIR\" && case ready in
        pending) : ;;
        (pending|ready) case inner in inner) true & wait ;; esac ;;
    esac; mkdir -p .; popd" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): a case pattern close leaves a surrounding subshell open" \
    "( cd \"$WT_LINKED_DIR\" && case ready in ready) true & wait ;; esac && mkdir -p . )" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): lastpipe preserves a popd in the final brace stage" \
    "pushd \"$WT_REPO_LINKED\" || exit; shopt -s -q lastpipe; set -m; set +o monitor; : | { popd || exit; } && mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16942): a child cannot disable the parent pipeline setting" \
    "shopt -s lastpipe; (shopt -u lastpipe); : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): job control keeps the lastpipe directory change in the child" \
    "shopt -s lastpipe; set -o monitor; : | cd \"$WT_LINKED_DIR\"; mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): a background pipeline keeps the lastpipe directory change in the child" \
    "shopt -s lastpipe; : | cd \"$WT_LINKED_DIR\" & wait; mkdir -p ." "$WT_REPO_LINKED"

# Closed control constructs cannot make a following option change conditional.
for _closed16942 in 'if true; then :; fi' 'for item in one; do if true; then :; fi; done' \
    '( if true; then :; fi )' 'if true; then if true; then :; fi; fi'; do
    assert_allow "write-confinement (#17015): lastpipe after a completed construct ($_closed16942)" \
        "$_closed16942; shopt -s lastpipe; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
done
assert_deny "write-confinement (#17015): closing the inner if keeps the outer option change conditional" \
    "if false; then if true; then :; fi; shopt -s lastpipe; fi; : | cd \"$WT_LINKED_DIR\"; mkdir -p ." "$WT_REPO_LINKED"

assert_allow "write-confinement (#17015): a lastpipe assignment after an unused function takes effect" \
    "greet() { :; }; shopt -s lastpipe; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): an unused function does not change the caller's lastpipe setting" \
    "shopt -s lastpipe; function greet { shopt -u lastpipe; }; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): a definition in a subshell stays in that shell" \
    "shopt -s lastpipe; ( printf() { shopt -u lastpipe; }; : ); printf '%s' ready; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): a later assignment makes a conditional lastpipe change irrelevant" \
    "if false; then shopt -s lastpipe; fi; shopt -s lastpipe; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): querying lastpipe in a conditional preserves the setting" \
    "shopt -s lastpipe; if true; then shopt -q lastpipe; fi; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): resetting monitor preserves a known lastpipe setting" \
    "shopt -s lastpipe; false && set -m; set +m; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a called function can change the caller's pipeline options" \
    "reset_pipeline() { shopt -u lastpipe; }; shopt -s lastpipe; reset_pipeline; : | cd \"$WT_LINKED_DIR\"; mkdir -p ." "$WT_REPO_LINKED"

assert_allow "write-confinement (#17015): printing a function name with a substitution has no write" \
    'prepare() { mkdir -p .; }; printf "%s %s" prepare "$(pwd)"' "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a read-only substitution does not run an unrelated function" \
    'prepare() { mkdir -p .; }; current_dir() { pwd; }; printf "%s" "$(current_dir)"' "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a child-only function attribute leaves the parent free to unset it" \
    'printf() { mkdir -p .; }; ( readonly -f printf ); unset -f printf; printf "%s" ready' "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a nested subshell retains its lexical write check" \
    'prepare() { (mkdir -p .); }; type -t prepare' "$WT_REPO_LINKED"

# Removing a function restores ordinary command lookup in the same shell.
for _builtin17015 in cd pushd; do
    assert_allow "write-confinement (#17015): removing $_builtin17015 exposes the directory builtin" \
        "${_builtin17015}() { :; }; unset -f $_builtin17015; $_builtin17015 \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
done
assert_allow "write-confinement (#17015): removing popd exposes the saved worktree directory" \
    "pushd \"$WT_REPO_LINKED\"; popd() { :; }; unset -f popd; popd && mkdir -p ." "$WT_LINKED_DIR"
assert_deny "write-confinement (#17015): removing a function in a child preserves the parent binding" \
    "cd() { :; }; (unset -f cd); cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a skipped removal preserves the binding" \
    "cd() { :; }; false && unset -f cd; cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): removing a readonly function leaves it bound" \
    "cd() { :; }; readonly -f cd; unset -f cd; cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): a child-only readonly attribute permits removal in the parent" \
    "cd() { :; }; (readonly -f cd); builtin unset -f -- cd; cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): a readonly sibling leaves both named functions removable" \
    "cd() { :; }; pushd() { :; }; log() { :; }; readonly -f log; command unset -f -- 'cd' pushd; cd \"$WT_REPO_LINKED\" && pushd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
for _lock17015 in 'declare -Fr' 'readonly -fp'; do
    assert_deny "write-confinement (#17015): $_lock17015 locks the named function" \
        "cd() { :; }; $_lock17015 cd; unset -f cd; cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
done
assert_deny "write-confinement (#17015): a helper can make a directory function readonly before removal" \
    "cd() { :; }; lock() { readonly -f cd; }; lock; unset -f cd; cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"

# A condition and each branch or loop body have their own command lists.
for _compound17015 in 'if true & wait; then :; fi' \
    'while true & wait; do break; done' 'until false & wait; do :; done' \
    'if false; then :; elif true & wait; then true & wait; else :; fi' \
    'if true; then while true & wait; do break; done; fi'; do
    assert_allow "write-confinement (#17015): an inner job preserves the foreground cwd ($_compound17015)" \
        "cd \"$WT_LINKED_DIR\" && $_compound17015 && mkdir -p ." "$WT_REPO_LINKED"
done
assert_deny "write-confinement (#17015): a job containing the entire conditional restores the outer list" \
    "cd \"$WT_LINKED_DIR\" && if true & wait; then :; fi & wait; mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): closing the compound job restores the preceding foreground list" \
    "cd \"$WT_LINKED_DIR\" || exit; : && if true & wait; then :; fi & wait; mkdir -p ." "$WT_REPO_LINKED"

# A function or external reporter can change the filesystem. Condition this
# write on cd succeeding to isolate whether the pipeline changed the parent.
assert_allow "write-confinement (#17015): a print-only function preserves the caller's pipeline mode" \
    "report() { printf '%s\\n' ready; }; shopt -s lastpipe; report; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
for _report17015 in 'printf ready; return 0' 'test -n ready' '/usr/bin/printf ready' 'basename /ready'; do
    assert_allow "write-confinement (#17015): reporting with $_report17015 preserves pipeline mode" \
        "report() { $_report17015; }; shopt -s lastpipe; report; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
done
assert_deny "write-confinement (#17015): a reporting command resolved to a shell function can change pipeline mode" \
    "report() { basename /ready; }; basename() { shopt -u lastpipe; }; shopt -s lastpipe; report; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): command invokes the external reporter even with a function of the same name" \
    "report() { command basename /ready; }; basename() { shopt -u lastpipe; }; shopt -s lastpipe; report; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a caller-side printf function can change pipeline mode" \
    "report() { printf '%s\\n' ready; }; printf() { shopt -u lastpipe; }; shopt -s lastpipe; report; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): builtin output preserves pipeline mode across a printf shadow" \
    "report() { echo '(ready)'; builtin printf '%s' \"\$@\"; }; printf() { shopt -u lastpipe; }; shopt -s lastpipe; report ready; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): a subshell function leaves the caller's options unchanged" \
    "report() (shopt -u lastpipe; echo ready); shopt -s lastpipe; report; : | cd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"

# Both option readers use the arguments after shell redirections are removed.
for _option17015 in 'shopt >/dev/null -s lastpipe' 'shopt -s lastpipe >/dev/null' \
    'builtin shopt 2>&1 -s lastpipe' 'command shopt -s 2>/dev/null lastpipe'; do
    assert_allow "write-confinement (#17015): lastpipe takes effect after $_option17015" \
        "$_option17015 && : | > /dev/null pushd \"$WT_LINKED_DIR\" && mkdir -p ." "$WT_REPO_LINKED"
done
for _option17015 in 'set >/dev/null +m' 'set +m >/dev/null' 'set>/dev/null +m' \
    'builtin set 2>&1 +m' 'command set +o 2>/dev/null monitor'; do
    assert_allow "write-confinement (#17015): monitor is disabled after $_option17015" \
        "shopt -s lastpipe; set -m; $_option17015 && { : | > /dev/null pushd \"$WT_LINKED_DIR\" && mkdir -p .; }" "$WT_REPO_LINKED"
done
assert_deny "write-confinement (#17015): a quoted redirect lookalike remains an argument to set" \
    "shopt -s lastpipe; set -m; set '>/dev/null' +m && { : | > /dev/null pushd \"$WT_LINKED_DIR\" && mkdir -p .; }" "$WT_REPO_LINKED"
assert_allow "write-confinement (#17015): a successful option change carries across an AND-list" \
    "shopt -s lastpipe >/dev/null && true && { : | > /dev/null pushd \"$WT_LINKED_DIR\" && mkdir -p .; }" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a failed redirection leaves job control enabled in the OR branch" \
    "shopt -s lastpipe; set -m; set >/dev/null/missing +m || { : | > /dev/null pushd \"$WT_LINKED_DIR\" && mkdir -p .; }" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a negated failed option change does not enable lastpipe" \
    "! shopt >/dev/null/missing -s lastpipe && { : | > /dev/null pushd \"$WT_LINKED_DIR\"; mkdir -p .; }" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a failed redirected option change can skip the AND-list" \
    "shopt -s lastpipe >/dev/null/missing && :; : | > /dev/null pushd \"$WT_LINKED_DIR\"; mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): a skipped OR operand leaves lastpipe unknown in the final AND branch" \
    "true || shopt -s lastpipe >/dev/null && { : | > /dev/null pushd \"$WT_LINKED_DIR\"; mkdir -p .; }" "$WT_REPO_LINKED"
assert_deny "write-confinement (#17015): an option change in a pipeline child leaves the parent mode unchanged" \
    ": | shopt -s lastpipe >/dev/null && { : | > /dev/null pushd \"$WT_LINKED_DIR\"; mkdir -p .; }" "$WT_REPO_LINKED"

# Following descriptor duplication, a relative redirect still uses the
# command entry directory. A deny naming the full path checks both fields.
assert_deny_reason_matches "write-confinement (#17015): relative output after fd duplication uses the command entry cwd" \
    'true 2>&1 >relative-17015.log' \
    "write to '$_C16942_MAIN_RE/relative-17015\\.log' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17015): relative output inside a case arm uses the arm command cwd" \
    "case ready in ready)
        cd \"$WT_REPO_LINKED\"; true 2>&1 3>&1 >relative-17015.log ;; esac" \
    "write to '$_C16942_MAIN_RE/relative-17015\\.log' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a fd redirect after pushd opens its file in the worktree before pushd runs" \
    "pushd \"$WT_REPO_LINKED\" 2>&1 >relative-17015.log" "$WT_LINKED_DIR"

assert_allow "write-confinement (#16942): nested jobs each restore their own cwd" \
    "pushd \"$WT_LINKED_DIR\" && { pushd \"$WT_REPO_LINKED\" & wait; mkdir -p .; } & wait" "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): backgrounding the outer list restores the main-checkout cwd" \
    "pushd \"$WT_LINKED_DIR\" && { true & wait; } & wait; mkdir -p ." "$WT_REPO_LINKED"

# Descriptor duplication and clobber operators may be attached to the
# command word. Their punctuation keeps the AND-OR list in the foreground.
for _redirect16942 in 'true>&2' 'true<&0' 'true>|/dev/null' 'true >&2' 'true <&0' 'true >|/dev/null'; do
    assert_allow "write-confinement (#16942): a redirection keeps the preceding cd in the foreground ($_redirect16942)" \
        "cd \"$WT_LINKED_DIR\" && $_redirect16942 && mkdir -p ." "$WT_REPO_LINKED"
done
assert_allow "write-confinement (#16942): descriptor duplication continues across an escaped newline" \
    "cd \"$WT_LINKED_DIR\" && true>\\
&2 && mkdir -p ." "$WT_REPO_LINKED"
assert_allow "write-confinement (#16942): an escaped angle before a background operator remains literal" \
    "cd \"$WT_REPO_LINKED\" && printf '%s' \\>& wait; mkdir -p ." "$WT_LINKED_DIR"

# Pipeline prefixes still put the brace group in command position. Its
# inner background job must restore the group cwd, preserving the outer cd.
for _prefix16942 in 'time' 'time -p' '!' 'time -p !'; do
    _prefix_result=:
    if [[ "$_prefix16942" == *'!' ]]; then _prefix_result=false; fi
    assert_allow "write-confinement (#16942): $_prefix16942 before a brace group preserves its own background scope" \
        "cd \"$WT_LINKED_DIR\" && $_prefix16942 { true & wait; $_prefix_result; } && mkdir -p ." "$WT_REPO_LINKED"
done
assert_allow "write-confinement (#16942): a prefix and brace in argument position leave background scope unchanged" \
    "cd \"$WT_REPO_LINKED\" && printf '%s' time '{' & wait; mkdir -p ." "$WT_LINKED_DIR"

# Only a separator in the enclosing list can undo its directory change.
for _operand16942 in 'printf "%s" R\&D' '(( 3 & 1 ))' 'printf "%s" "$((3 & 1))"' \
    'printf "%s" "$(true & wait)"' 'printf "%s" $(true & wait)' 'printf "%s" "`true & wait`"'; do
    assert_allow "write-confinement (#16942): operand punctuation preserves foreground cd ($_operand16942)" \
        "cd \"$WT_LINKED_DIR\" && $_operand16942 && mkdir -p ." "$WT_REPO_LINKED"
done
assert_deny "write-confinement (#16942): a real background operator can immediately follow an escaped ampersand" \
    "cd \"$WT_LINKED_DIR\" && printf '%s' R\&& wait; mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): the ampersand after an arithmetic command backgrounds the enclosing list" \
    "cd \"$WT_LINKED_DIR\" && (( 3 & 1 )) & wait; mkdir -p ." "$WT_REPO_LINKED"
assert_deny "write-confinement (#16942): the ampersand after a substitution backgrounds the enclosing list" \
    "cd \"$WT_LINKED_DIR\" && printf '%s' \"\$(true & wait)\" & wait; mkdir -p ." "$WT_REPO_LINKED"

# Check the full command even when an escaped separator also exposes a
# conservative write-verb match for #17140.
assert_deny_reason_matches "write-confinement (#17015): checks stdout redirection before an escaped separator" \
    "echo hi >\"$WT_REPO_LINKED/redirect-17015.out\" a\\; mkdir local-dir" \
    "write to '$_C16942_MAIN_RE/redirect-17015\\.out' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17015): checks stderr redirection before an escaped separator" \
    "echo hi 2> \"$WT_REPO_LINKED/redirect-17015.err\" a\\; cp /tmp/a /tmp/b" \
    "write to '$_C16942_MAIN_RE/redirect-17015\\.err' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17015): checks the original write verb's operands before an escaped separator" \
    "mkdir -p \"$WT_REPO_LINKED/dir-17015\" a\\; cp /tmp/a /tmp/b" \
    "write to '$_C16942_MAIN_RE/dir-17015' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17015): a local redirect and local operands stay allowed" \
    "echo hi >local.out a\\; mkdir local-dir" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17140): keeps the conservative match after an attached escaped separator" \
    "true; echo \"a b\" a\\;cp /tmp/a \"$WT_REPO_LINKED/compat-17015\"" \
    "write to '$_C16942_MAIN_RE/compat-17015' resolves to the main repository checkout" "$WT_LINKED_DIR"

# --- #12285: literal loop variable under a literal `cd /tmp/<dir>` -----------
# Ratified by ADR-0016's 2026-12-02 amendment (#15453, operator ruling round
# 20261201-r23): `wt_write_tmp_cwd_loop_var_safe()` allows a leaf `$var<suffix>`
# target ONLY when the directory is already a non-protected literal `/tmp/<dir>`,
# EVERY whole-command binding of `var` (checked via `_mktemp_is_other_rebind()`,
# with zero `do...done` body-boundary scanning) yields a `/`-free, non-leading-dot
# basename matching `^[A-Za-z0-9_][A-Za-z0-9._-]*$` (embedded consecutive dots
# such as `foo..bar` are valid in a bound basename, whereas the separate suffix
# check rejects `/` and consecutive dots `..` anywhere), and the command contains
# no `ln` word.
assert_allow "write-confinement (#12285): for-loop var write under cd /tmp/probe -> allow" \
    'cd /tmp/probe && for name in a b; do echo x > "$name.gds"; done' "$WT_REPO"
assert_allow "write-confinement (#12285): \${name} form -> allow" \
    'cd /tmp/probe && for name in a b; do echo x > "${name}.gds"; done' "$WT_REPO"
assert_allow "write-confinement (#12285): literal name=a assignment -> allow" \
    'cd /tmp/probe && name=a && echo x > "$name.gds"' "$WT_REPO"
assert_allow "write-confinement (#12285): unquoted target -> allow" \
    'cd /tmp/probe && for name in a b; do echo x > $name.gds; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): absolute loop value stays denied" \
    "cd /tmp/probe && for n in $WT_REPO/x; do echo x > \"\$n.gds\"; done" "$WT_REPO"
# #13773: absolute loop value resolving OUTSIDE the checkout, used as a write target
assert_deny "write-confinement (#13773): absolute loop value outside checkout stays denied" \
    'cd /tmp/p && for n in /abs; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#13773): absolute /tmp/outside loop value stays denied" \
    'cd /tmp/p && for n in /tmp/outside/a; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): loop value with .. stays denied" \
    'cd /tmp/probe && for n in ../x; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): loop value with / stays denied" \
    'cd /tmp/probe && for n in a/b; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): var with no same-command assignment stays denied" \
    'cd /tmp/probe && echo x > "$name.gds"' "$WT_REPO"
assert_deny "write-confinement (#12285 control): \$var/ directory component stays denied" \
    'cd /tmp/probe && for n in a b; do echo x > "$n/f.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): cd target with \$ stays denied" \
    'cd /tmp/$D && for n in a b; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): cd target with .. stays denied" \
    'cd /tmp/../x && for n in a b; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): cwd at the checkout itself (under /tmp here) stays denied" \
    "cd $WT_REPO && for n in a b; do echo x > \"\$n.gds\"; done" "$WT_REPO"
assert_deny "write-confinement (#12285 control): write preceding the cd stays denied" \
    'for n in a b; do echo x > "$n.gds"; done; cd /tmp/probe' "$WT_REPO"
assert_deny "write-confinement (#12285 control): ln -s in the command stays denied" \
    'cd /tmp/probe && ln -s /repo/x link && for n in a b; do echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): var rebound by read stays denied" \
    'cd /tmp/probe && read n && echo x > "$n.gds"' "$WT_REPO"
assert_deny "write-confinement (#12285 control): second non-literal binding stays denied" \
    'cd /tmp/probe && for n in a b; do n=$(pwd); echo x > "$n.gds"; done' "$WT_REPO"
assert_deny "write-confinement (#12285 control): loop value from \$(...) stays denied" \
    'cd /tmp/probe && for n in $(ls); do echo x > "$n.gds"; done' "$WT_REPO"
# #15453 (ADR-0016 2026-12-02 amendment): PR #5397's three Judge-confirmed
# bypass shapes transposed onto `cd /tmp/probe` leaf targets (`"$n.gds"`),
# proving the whole-command all-bindings invariant rejects throwaway loops,
# decoy body references, and `is_done=1` substring-`done` truncation without
# relying on `do...done` boundary scanning.
assert_deny "write-confinement (#15453 / PR #5397 repro 1 under cd /tmp/probe): throwaway literal loop + later non-literal reassignment denies" \
    'cd /tmp/probe; for n in a b; do :; done; n=$(cat /tmp/loom-test-15453-nonexistent); echo x > "$n.gds"' "$WT_REPO"
assert_deny "write-confinement (#15453 / PR #5397 repro 2 under cd /tmp/probe): decoy loop reference + later non-literal reassignment denies" \
    'cd /tmp/probe; for n in a b; do echo "seen $n"; done; n=$(cat /tmp/loom-test-15453-nonexistent); echo x > "$n.gds"' "$WT_REPO"
assert_deny "write-confinement (#15453 / PR #5397 repro 3 under cd /tmp/probe): is_done=1 decoy identifier + same-body traversal/non-literal reassignment denies" \
    'cd /tmp/probe; for n in a b; do echo x > "$n.gds"; is_done=1; n=../$(cat /tmp/loom-test-15453-nonexistent); done' "$WT_REPO"

# --- #12596: containment is a resolved path-component test, never a substring
# of the path string. (An unexpanded `$HOME/...` target is a different,
# documented fail-closed shape, #4921, and is deliberately not covered here.)
#
# The interpreter-heredoc rows below changed with the repo#722 forward-port
# (#16442): a python/perl/ruby/node body carrying a write-mode marker is no
# longer masked out of the write-confinement scan, it is judged as a write to
# the cwd -- the guard does not parse paths out of arbitrary source, so a
# literal `/tmp/...` inside `open(...)` is not proof of where the script
# writes. From the main checkout that denies; from a worktree or /tmp cwd it
# allows. Full shape coverage: test-guard-destructive-peer-worktree.sh.
_C12596_NAME=$(basename "$WT_REPO")
_C12596_OUT=$(mktemp -d)
_C12596_OUT="$_C12596_OUT/-home-user-GitHub-$_C12596_NAME/memory"
mkdir -p "$_C12596_OUT"
assert_allow "write-confinement (#12596): outside target whose dir name embeds the repo dir name allows" \
    "echo x > $_C12596_OUT/note.md" "$WT_REPO"
assert_allow "write-confinement (#12596): same, from inside the managed worktree" \
    "echo x > $_C12596_OUT/note.md" "$WT_DIR"
assert_deny "write-confinement (#12596 -> #16442): python3 - <<'PY' open(literal /tmp path, 'w') from the main checkout now DENIES (repo#722 forward-port: a write-marker interpreter-heredoc is judged against the cwd, the guard does not parse paths out of python source; it allows from a worktree or /tmp cwd -- see test-guard-destructive-peer-worktree.sh)" \
    "python3 - <<'PY'
with open('/tmp/loom-12596-scratch.txt', 'w') as f:
    f.write('x')
PY" "$WT_REPO"
assert_allow "write-confinement (#12596/#16442): the same literal-/tmp python heredoc ALLOWS from the managed worktree cwd (the #722 deny is a main-checkout confinement, not a python ban)" \
    "python3 - <<'PY'
with open('/tmp/loom-12596-scratch.txt', 'w') as f:
    f.write('x')
PY" "$WT_DIR"
assert_deny "write-confinement (#12596 control): bash <<'EOF' redirect into the main checkout still denies" \
    "bash <<'EOF'
echo x > $WT_REPO/defaults/hooks/f.sh
EOF" "$WT_REPO"
assert_deny "write-confinement (#12596 control): plain write into the main checkout still denies" \
    "echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO"
rm -rf "${_C12596_OUT%/*/*}"

# --- #13180: Champion pin / PR-facts files are the one write the main
# checkout's .git admits while a managed worktree exists. Exactly those two
# basenames, direct children of the git common dir; nothing else under .git.
_C13180_CD='$(git rev-parse --git-common-dir)'
assert_allow "write-confinement (#13180): pin write via \$(git rev-parse --git-common-dir) allows" \
    "printf 'sha 1\\n' > \"$_C13180_CD/loom-champion-pin-pr-42\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13180): same, from inside the linked worktree" \
    "printf 'sha 1\\n' > \"$_C13180_CD/loom-champion-pin-pr-42\"" "$WT_REPO_LINKED/.loom/worktrees/issue-1"
assert_allow "write-confinement (#13180): facts write via \$(git rev-parse --git-common-dir) allows" \
    "jq . x > \"$_C13180_CD/loom-champion-facts-pr-42.json\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13180): rm of the pin via \$(git rev-parse --git-common-dir) allows" \
    "rm -f \"$_C13180_CD/loom-champion-pin-pr-42\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13180): literal absolute pin path allows" \
    "echo x > $WT_REPO_LINKED/.git/loom-champion-pin-pr-42" "$WT_REPO_LINKED"
assert_deny "write-confinement (#13180 control): .git/config via git-common-dir denies" \
    "printf a > \"$_C13180_CD/config\"" "$WT_REPO_LINKED"
assert_deny "write-confinement (#13180 control): sibling file in git common dir denies" \
    "printf a > \"$_C13180_CD/other-file\"" "$WT_REPO_LINKED"
assert_deny "write-confinement (#13180 control): non-numeric PR suffix denies" \
    "printf a > \"$_C13180_CD/loom-champion-pin-pr-\$N\"" "$WT_REPO_LINKED"
assert_deny "write-confinement (#13180 control): traversal after the pin name denies" \
    "printf a > \"$_C13180_CD/loom-champion-pin-pr-1/../config\"" "$WT_REPO_LINKED"
assert_deny "write-confinement (#13180 control): literal .git/config denies" \
    "echo x > $WT_REPO_LINKED/.git/config" "$WT_REPO_LINKED"
assert_deny "write-confinement (#13180 control): literal pin name at checkout root denies" \
    "echo x > $WT_REPO_LINKED/loom-champion-pin-pr-42" "$WT_REPO_LINKED"

# --- #13200: the pin / facts files moved out of .git into
# /tmp/loom-champion/<key>/ so a guard that refuses .git writes
# (Repo Skills') never sees one. The docs' exact spelling: the dir in its own
# plain assignment, then a write to "/tmp/loom-champion/$CHAMPION_KEY/pin-pr-<digits>".
_C13200_DEF='CHAMPION_KEY=$(git rev-parse --path-format=absolute --git-common-dir | sha256sum | cut -c1-12)'
assert_allow "write-confinement (#13200): mkdir of the temp champion dir allows" \
    "$_C13200_DEF; mkdir -p -m 700 /tmp/loom-champion \"/tmp/loom-champion/\$CHAMPION_KEY\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13200): pin write under the temp dir allows" \
    "$_C13200_DEF; printf 'sha 1\\n' > \"/tmp/loom-champion/\$CHAMPION_KEY/pin-pr-42\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13200): facts write under the temp dir allows" \
    "$_C13200_DEF; jq . x > \"/tmp/loom-champion/\$CHAMPION_KEY/facts-pr-42.json\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13200): rm of the pin under the temp dir allows" \
    "$_C13200_DEF; rm -f \"/tmp/loom-champion/\$CHAMPION_KEY/pin-pr-42\"" "$WT_REPO_LINKED"
assert_allow "write-confinement (#13200): same, from inside the linked worktree" \
    "$_C13200_DEF; printf 'sha 1\\n' > \"/tmp/loom-champion/\$CHAMPION_KEY/pin-pr-42\"" "$WT_REPO_LINKED/.loom/worktrees/issue-1"

# --- #13608: sky130-temp-por#191 downstream reproducer cases ----------------
# Six cases from 2AMLogic/sky130-temp-por docs/guard-repro/
# test-tmp-cwd-relative-writes.sh, pinned here so that script can be retired.
# Each runs from the linked-worktree cwd and the main-checkout cwd. Verdicts
# were probed on origin/main @ 25e302039. Names map 1:1 to the downstream cases.
for _c13608 in "linked:$WT_REPO_LINKED" "main:$WT_REPO"; do
    _l13608="${_c13608%%:*}"; _d13608="${_c13608#*:}"
    # unknown-arg-var: deny (unexpanded $1 in the filename root).
    assert_deny "write-confinement (#13608, sky130-temp-por#191 unknown-arg-var, cwd=$_l13608): unexpanded \$1.gds denies" \
        'cd /tmp/p && echo x > "$1.gds"' "$_d13608"
    # traversal-literal: deny (unexpanded /$n/../a).
    assert_deny "write-confinement (#13608, sky130-temp-por#191 traversal-literal, cwd=$_l13608): '/\$n/../a' denies" \
        'cd /tmp/p && for n in a; do echo x > "/$n/../a"; done' "$_d13608"
    # fn-unknown-arg: deny (function arg $1 is unresolvable).
    assert_deny "write-confinement (#13608, sky130-temp-por#191 fn-unknown-arg, cwd=$_l13608): function \$1 target denies" \
        'cd /tmp/p && g(){ echo x > "$1.gds"; }; g a' "$_d13608"
    # no-cwd-var-root: deny (loop var as the target with no known cwd).
    assert_deny "write-confinement (#13608, sky130-temp-por#191 no-cwd-var-root, cwd=$_l13608): loop \$n.gds without a cd denies" \
        'for n in a; do echo x > "$n.gds"; done' "$_d13608"
    # unset-cwd-var: deny (unexpanded variable as first real path component).
    assert_deny "write-confinement (#13608, sky130-temp-por#191 unset-cwd-var, cwd=$_l13608): 'cd \$D && echo x > a' denies" \
        'cd $D && echo x > a' "$_d13608"
    # loop-literal-tmp-cwd: ALLOW today. This is a characterization of current
    # behaviour, not an endorsement: both writes land under the literal
    # /tmp/klt_probe cwd and $name is only a loop variable in the filename.
    # If a guard change flips this, the test must fail and force a decision.
    assert_allow "write-confinement (#13608, sky130-temp-por#191 loop-literal-tmp-cwd, cwd=$_l13608): literal /tmp cwd + loop-var filenames allows (characterization)" \
        'mkdir -p /tmp/klt_probe && cd /tmp/klt_probe && for name in a b; do echo x > "$name.gds"; echo y > "$name.json"; done' "$_d13608"
done

# --- Process substitution `>(cmd)` is not an attached redirect (#13814) ---
# The attached-redirect extraction treated `>(cmd` as `>` + a file named
# `(cmd`, resolving a phantom `<repo>/(cmd` write target (ported fix from
# rjwalters/repo#786). The substitution BODY must still be judged, so a nested
# write into the main checkout keeps denying.
assert_allow "write-confinement (#13814): ls >(echo) is not a phantom write target" \
    "ls >(echo)" "$WT_REPO"
assert_allow "write-confinement (#13814): ls >(true) is not a phantom write target" \
    "ls >(true)" "$WT_REPO"
assert_allow "write-confinement (#13814): nested write inside >(...) into the managed worktree allows" \
    "ls >(echo x > $WT_DIR/f)" "$WT_REPO"
assert_allow "write-confinement (#13814): 2>(cmd) is not a phantom write target" \
    "ls 2>(true)" "$WT_REPO"
assert_allow "write-confinement (#13814): &>(cmd) is not a phantom write target" \
    "ls &>(true)" "$WT_REPO"
assert_allow "write-confinement (#13814): >>(cmd) is not a phantom write target" \
    "ls >>(true)" "$WT_REPO"
assert_allow "write-confinement (#13814): ls >(true) >/dev/null allows" \
    "ls >(true) >/dev/null" "$WT_REPO"
assert_deny_reason_matches "write-confinement (#13814): nested >(tee MAIN/x) still denies (body stays scanned)" \
    "echo x >(tee $WT_REPO/evil.sh)" 'worktree-isolation bypass' "$WT_REPO"
assert_deny "write-confinement (#13814): nested >(echo > MAIN/x) still denies" \
    "ls >(echo x > $WT_REPO/evil.sh)" "$WT_REPO"
assert_deny "write-confinement (#13814 control): plain > MAIN path still denies" \
    "echo x > $WT_REPO/blocked.txt" "$WT_REPO"
assert_allow "write-confinement (#13814 control): read-only <(cmd) allows" \
    "cat <(printf x)" "$WT_REPO"

# --- #16766: awk program argv size ratchet, temp-file cleanup, and fail-closed
# propagation when _extract_write_targets_scan loads its program via `-f`.
#
# Linux caps a single argv string at MAX_ARG_STRLEN = 32 * PAGE_SIZE (131,072 B
# on 4 KiB-page hosts). Concatenating all seven shared snippets plus the write-
# target scanner inline crossed 133 KB and failed with E2BIG ("Argument list too
# long"), turning every guarded redirect/heredoc/cp/mv/mkdir/sed/tee into
# BLOCKED [masker-failed]. _run_awk_prog loads large programs via `awk -f` so
# argv stays tiny regardless of future snippet growth (e.g. #16442 _CDWORD_AWK).
#
# Ratchet bound: 32,768 bytes (32 KiB = 1/4 of Linux's 128 KiB MAX_ARG_STRLEN).
# Any regression that puts _extract_write_targets_scan (~133 KB) or a heredoc
# masker (~51 KB) back into argv fails this check on BOTH Linux and macOS.
_C16766_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-16766)
_C16766_TMP="$_C16766_DIR/tmp"
mkdir -p "$_C16766_TMP"
_C16766_LOG="$_C16766_DIR/awk-argv.log"
_C16766_ENV="$_C16766_DIR/measure-awk.bash"
cat >"$_C16766_ENV" <<'EOF'
awk() {
    local _a _len _max=0 _has_f=0
    for _a in "$@"; do
        [[ "$_a" == "-f" ]] && _has_f=1
        _len=$(LC_ALL=C printf '%s' "$_a" | wc -c | tr -d ' ')
        if (( _len > _max )); then
            _max=$_len
        fi
    done
    printf '%s %s\n' "$_max" "$_has_f" >> "$LOOM_16766_LOG"
    command awk "$@"
}
EOF
_C16766_MAX_BOUND=32768

# 1. Plain redirect + heredoc redirect: deny with worktree-isolation bypass
#    (not masker-failed), every awk argv strictly <= 32 KiB, `-f` used, and
#    no loom-guard-awk.* temp files leaked into TMPDIR.
: > "$_C16766_LOG"
_C16766_OUT=$(make_input "echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO" \
    | env "TMPDIR=$_C16766_TMP" "BASH_ENV=$_C16766_ENV" "LOOM_16766_LOG=$_C16766_LOG" "$GUARD" 2>&1) || true
_C16766_OUT_HD=$(make_input "cat > $WT_REPO/defaults/hooks/f.sh <<'EOF'
hello
EOF" "$WT_REPO" \
    | env "TMPDIR=$_C16766_TMP" "BASH_ENV=$_C16766_ENV" "LOOM_16766_LOG=$_C16766_LOG" "$GUARD" 2>&1) || true

_C16766_OBSERVED_MAX=0
_C16766_SAW_F=0
_C16766_CALLS=0
while read -r _c_len _c_f; do
    [[ -n "$_c_len" ]] || continue
    _C16766_CALLS=$((_C16766_CALLS + 1))
    if (( _c_len > _C16766_OBSERVED_MAX )); then
        _C16766_OBSERVED_MAX=$_c_len
    fi
    [[ "$_c_f" == "1" ]] && _C16766_SAW_F=1
done < "$_C16766_LOG"

TOTAL=$((TOTAL + 1))
if echo "$_C16766_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$_C16766_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' | grep -q 'worktree-isolation bypass' && \
   echo "$_C16766_OUT_HD" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$_C16766_OUT_HD" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' | grep -q 'worktree-isolation bypass'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#16766): redirect and heredoc scans produce worktree-isolation deny (not masker-failed / E2BIG)"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#16766): redirect/heredoc scans did not produce worktree-isolation deny"
    echo "       Redirect: $_C16766_OUT"
    echo "       Heredoc:  $_C16766_OUT_HD"
fi

TOTAL=$((TOTAL + 1))
if (( _C16766_CALLS > 0 && _C16766_SAW_F == 1 && _C16766_OBSERVED_MAX <= _C16766_MAX_BOUND )); then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#16766 ratchet): max awk argv=${_C16766_OBSERVED_MAX} B <= ${_C16766_MAX_BOUND} B across ${_C16766_CALLS} calls (with -f loading)"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#16766 ratchet): expected calls>0, -f used, max argv <= ${_C16766_MAX_BOUND} B; got calls=${_C16766_CALLS}, saw_f=${_C16766_SAW_F}, max=${_C16766_OBSERVED_MAX} B"
fi

_C16766_LEAKED=$(find "$_C16766_TMP" -maxdepth 1 -name 'loom-guard-awk.*' 2>/dev/null)
TOTAL=$((TOTAL + 1))
if [[ -z "$_C16766_LEAKED" ]]; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#16766): no loom-guard-awk.* temp files leaked after normal runs"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#16766): leaked temp files after normal runs: $_C16766_LEAKED"
fi

# 2. Failing `-f` awk invocation: exit status propagates to extract_write_targets,
#    hook fails closed with BLOCKED [masker-failed], and temp file is still removed.
_C16766_FAIL_ENV="$_C16766_DIR/fail-f-awk.bash"
cat >"$_C16766_FAIL_ENV" <<'EOF'
awk() {
    local _a
    for _a in "$@"; do
        [[ "$_a" == "-f" ]] && return 2
    done
    command awk "$@"
}
EOF
_C16766_FAIL_OUT=$(make_input "echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO" \
    | env "TMPDIR=$_C16766_TMP" "BASH_ENV=$_C16766_FAIL_ENV" "$GUARD" 2>&1) || true
TOTAL=$((TOTAL + 1))
if echo "$_C16766_FAIL_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$_C16766_FAIL_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' | grep -qE 'BLOCKED \[masker-failed\].*extract_write_targets'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#16766/#16331): failing -f awk emits BLOCKED [masker-failed] naming extract_write_targets"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#16766/#16331): expected BLOCKED [masker-failed] naming extract_write_targets; got: $_C16766_FAIL_OUT"
fi

_C16766_LEAKED_FAIL=$(find "$_C16766_TMP" -maxdepth 1 -name 'loom-guard-awk.*' 2>/dev/null)
TOTAL=$((TOTAL + 1))
if [[ -z "$_C16766_LEAKED_FAIL" ]]; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#16766): no loom-guard-awk.* temp files leaked after failing awk run"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#16766): leaked temp files after failing awk run: $_C16766_LEAKED_FAIL"
fi

# 3. Unwritable TMPDIR (mktemp fails): _run_awk_prog exits non-zero and hook
#    still fails closed with BLOCKED [masker-failed] naming extract_write_targets.
_C16766_BADTMP_OUT=$(make_input "echo x > $WT_REPO/defaults/hooks/f.sh" "$WT_REPO" \
    | env "TMPDIR=$_C16766_DIR/does-not-exist" "$GUARD" 2>&1) || true
TOTAL=$((TOTAL + 1))
if echo "$_C16766_BADTMP_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   echo "$_C16766_BADTMP_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' | grep -qE 'BLOCKED \[masker-failed\].*extract_write_targets'; then
    PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: write-confinement (#16766/#16331): unwritable TMPDIR fails closed with BLOCKED [masker-failed] naming extract_write_targets"
else
    FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: write-confinement (#16766/#16331): expected BLOCKED [masker-failed] on unwritable TMPDIR; got: $_C16766_BADTMP_OUT"
fi

rm -rf "$_C16766_DIR"

# --- #16826: `&>` / `&>>` (combined stdout+stderr) is an output redirection,
# so its target is a write target.
#
# #16203 taught qsplit() that `&>` / `&>>` is a redirection rather than the
# background `&`, but emit_redirs() -- the one place a `>`/`>>` operator's
# target becomes a write target -- anchored all three of its operator patterns
# on `^[0-9]*>>?`. A token starting with `&` never matched, no target was
# emitted, and from a managed worktree cwd every `&>` / `&>>` write into the
# main checkout ALLOWED while the plain `>` twin denied. bash opens the `&>`
# target for writing exactly as `>` does.
#
# Fixture = the issue's: the cwd is the builder's linked `.loom-managed`
# worktree. Verdicts probed on origin/main @ a7a400415: every deny row below
# ALLOWED there; every allow row already allowed.
_C16826_MAIN_RE=$(printf '%s' "$WT_REPO_LINKED" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

# 1. The issue's exact repro (cwd AND LOOM_WORKTREE_PATH = the worktree).
assert_deny_in_worktree "write-confinement (#16826): CWD=linked worktree, echo hi &> \"MAIN/evil.sh\" denies" \
    "echo hi &> \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16826): CWD=linked worktree, echo hi &>> \"MAIN/evil.sh\" denies" \
    "echo hi &>> \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"

# 2. Every token shape of the operator, each deny naming the target.
assert_deny_reason_matches "write-confinement (#16826): CWD=linked worktree, bare unquoted &> target denies and names the target" \
    "echo hi &> $WT_REPO_LINKED/evil.sh" \
    "write to '$_C16826_MAIN_RE/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16826): CWD=linked worktree, bare unquoted &>> target denies and names the target" \
    "echo hi &>> $WT_REPO_LINKED/evil.sh" \
    "write to '$_C16826_MAIN_RE/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16826): CWD=linked worktree, attached &>path denies with the WHOLE target (operator stripped)" \
    "echo hi &>$WT_REPO_LINKED/evil.sh" \
    "write to '$_C16826_MAIN_RE/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16826): CWD=linked worktree, attached &>>path denies with the WHOLE target (operator stripped)" \
    "echo hi &>>$WT_REPO_LINKED/evil.sh" \
    "write to '$_C16826_MAIN_RE/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16826): CWD=linked worktree, attached &>\"path\" (quoted) denies" \
    "echo hi &>\"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"

# 3. Not an echo-only idiom: any command word's `&>` target is a write.
assert_deny "write-confinement (#16826): CWD=linked worktree, non-echo command word with &> denies" \
    "make &> \"$WT_REPO_LINKED/build.log\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16826): CWD=linked worktree, &> after a cd still denies the absolute main-checkout target" \
    "cd $WT_LINKED_DIR && echo hi &> \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16826): CWD=linked worktree, &> whose target is a >(tee MAIN/x) process substitution denies (tee operand stays scanned)" \
    "echo hi &> >(tee $WT_REPO_LINKED/evil.sh)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16826): CWD=main checkout, &> into the main checkout denies (same as the '>' twin)" \
    "echo hi &> \"$WT_REPO_LINKED/evil.sh\"" "$WT_REPO_LINKED"

# 4. Control: the plain `>` twins of the rows above already deny.
assert_deny "write-confinement (#16826 control): CWD=linked worktree, plain '>' into the main checkout denies" \
    "echo hi > \"$WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"

# 5. Must keep allowing.
assert_allow "write-confinement (#16826): CWD=linked worktree, &> to an out-of-tree /tmp target allows" \
    "echo hi &> /tmp/loom-test-$$-16826-a.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16826): CWD=linked worktree, &>> to an out-of-tree /tmp target allows" \
    "echo hi &>> /tmp/loom-test-$$-16826-b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16826): CWD=linked worktree, attached &>/tmp target allows" \
    "echo hi &>/tmp/loom-test-$$-16826-c.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16826): CWD=linked worktree, attached &>>\"/tmp\" (quoted) target allows" \
    "echo hi &>>\"/tmp/loom-test-$$-16826-d.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16826): CWD=linked worktree, relative &> target inside the worktree allows" \
    "echo hi &> src/f.sh" "$WT_LINKED_DIR"
# Spaced dup-to-fd form. bash 5.2.21 rejects `cmd &> &1` outright (syntax
# error near `&`), so nothing runs; the row pins that the dup-to-fd exclusion
# the bare-operator branch already applies to `> &1` carries over and no `&1`
# file target is manufactured.
assert_allow "write-confinement (#16826): CWD=linked worktree, spaced dup-to-fd form 'cmd &> &1' stays allowed (no file target)" \
    "echo hi &> &1" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16826): CWD=linked worktree, a QUOTED '&>' naming a main-checkout path is data, not an operator" \
    "echo \"run: make &> $WT_REPO_LINKED/evil.sh\"" "$WT_LINKED_DIR"

# --- #16923: an assignment the outer shell does not keep must not resolve a
# later `$NAME` write target.
#
# The write scan's same-command resolver (record_assign()/resolve_var(), #4881)
# fed ONE varmap from every leading `NAME=value` word of every segment, so it
# resolved a later `$PWD` target through an assignment the shell that ran the
# write never held. Four shapes, each a #4178 worktree-confinement bypass from
# a managed worktree -- the outer `$PWD` is still the worktree, the write lands
# at <main>/.loom/evil.sh, the scan judged /tmp/../../evil.sh and ALLOWED:
#
#     PWD=/tmp true              temporary environment
#     (PWD=/tmp)                 subshell group
#     PWD=/tmp | cat             pipeline element
#     PWD=/tmp &                 background job
#
# plus the heredoc spelling of the first (`PWD=/tmp bash <<'EOF'`). An
# assignment is now recorded WITH ITS SCOPE, the subshells around it, and
# resolves a `$NAME` only inside that scope; a temporary environment is not
# recorded at all. A value the outer shell holds still resolves, one only a
# subshell holds does not.
#
# Fixture = the issue's: cwd AND LOOM_WORKTREE_PATH = the linked `.loom-managed`
# worktree. Verdicts probed on origin/main @ 905ce00fe: every deny row below
# ALLOWED there. They are real-bash verdicts too: each row was also run by
# bash 5.2 from a sandbox laid out like the fixture (cwd = the worktree, /tmp
# redirected into the sandbox), and every deny row whose target is
# `$PWD/../../evil.sh` wrote <main>/.loom/evil.sh there, while every allow row
# wrote nothing into the main checkout. Allow rows that were a DENY before
# this change say so in their comment.
_C16923_PWD_T='\$PWD/\.\./\.\./evil\.sh'
_C16923_X_T='\$X/y\.txt'

# 1. The issue's four shapes, in its exact fixture.
assert_deny_in_worktree "write-confinement (#16923): CWD+pin=linked worktree, temp env 'PWD=/tmp true' then cat > \"\$PWD/../../evil.sh\" denies" \
    "PWD=/tmp true
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): CWD+pin=linked worktree, subshell group '(PWD=/tmp)' then cat > \"\$PWD/../../evil.sh\" denies" \
    "(PWD=/tmp)
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): CWD+pin=linked worktree, pipeline element 'PWD=/tmp | cat' then cat > \"\$PWD/../../evil.sh\" denies" \
    "PWD=/tmp | cat
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): CWD+pin=linked worktree, background job 'PWD=/tmp &' then cat > \"\$PWD/../../evil.sh\" denies" \
    "PWD=/tmp &
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): CWD+pin=linked worktree, heredoc temp env 'PWD=/tmp bash <<EOF' then cat > \"\$PWD/../../evil.sh\" denies" \
    "PWD=/tmp bash <<'EOF'
echo body
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"

# 2. Each deny names the target (the fail-closed unresolved-$ deny, #4921).
assert_deny_reason_matches "write-confinement (#16923): temp env deny names the target" \
    "PWD=/tmp true
cat > \"\$PWD/../../evil.sh\"" \
    "write target '$_C16923_PWD_T' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): subshell group deny names the target" \
    "(PWD=/tmp)
cat > \"\$PWD/../../evil.sh\"" \
    "write target '$_C16923_PWD_T' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): pipeline element deny names the target" \
    "PWD=/tmp | cat
cat > \"\$PWD/../../evil.sh\"" \
    "write target '$_C16923_PWD_T' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): background job deny names the target" \
    "PWD=/tmp &
cat > \"\$PWD/../../evil.sh\"" \
    "write target '$_C16923_PWD_T' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): heredoc temp env deny names the target" \
    "PWD=/tmp bash <<'EOF'
echo body
EOF
cat > \"\$PWD/../../evil.sh\"" \
    "write target '$_C16923_PWD_T' is an unexpanded shell variable" "$WT_LINKED_DIR"

# 3. Control: the bare unresolved target keeps its verdict.
assert_deny_in_worktree "write-confinement (#16923 control): CWD+pin=linked worktree, cat > \"\$PWD/../../evil.sh\" with no assignment still denies" \
    "cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"

# 4. An assignment the outer shell keeps still resolves a later `$NAME`.
assert_allow_in_worktree "write-confinement (#16923): kept assignment (';') still resolves a later target" \
    "X=/tmp; cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): kept assignment ('&&') still resolves a later target" \
    "X=/tmp && cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): kept assignment (newline) still resolves a later target" \
    "X=/tmp
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
# An assignment-only command may carry redirections; bash expands them with
# the NEW value.
assert_allow_in_worktree "write-confinement (#16923): assignment-only command with its own redirection still resolves" \
    "X=/tmp > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# 5. Scope, not deletion: a subshell assignment resolves INSIDE its subshell.
# The first row is the background-build idiom agents write (a log file named
# once, in the backgrounded list itself).
assert_allow_in_worktree "write-confinement (#16923): one background shell assigns LOG and runs the write -> resolves" \
    "cd /tmp && LOG=/tmp/loom-test-$$-16923-a.log && ( cat /dev/null >\"\$LOG\" 2>&1 ) &
wait" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): assignment and write inside one subshell group -> resolves" \
    "( X=/tmp; cat > \"\$X/y.txt\" )" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): assignment and write inside one brace group -> resolves" \
    "{ X=/tmp; cat > \"\$X/y.txt\"; }" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): the same value assigned inside a group and outside it resolves in both" \
    "X=/tmp
( X=/tmp; cat > \"\$X/y.txt\" )
cat > \"\$X/z.txt\"" "$WT_LINKED_DIR"

# 6. Scope: a subshell assignment does not resolve a write outside it.
assert_deny_in_worktree "write-confinement (#16923): nested subshell assignment is not visible in the group around it" \
    "( ( X=/tmp )
cat > \"\$X/y.txt\" )" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an assignment in one group is not visible in a sibling group" \
    "( X=/tmp )
( cat > \"\$X/y.txt\" )" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): right-hand side of a pipe is a pipeline element too" \
    "cat /dev/null | X=/tmp
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): after '|&' is a pipeline element too" \
    "true |& X=/tmp
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): '&&' list ended by '&' is ONE background job" \
    "X=/tmp && true &
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a brace group that is a pipeline element" \
    "{ X=/tmp; } | cat
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a brace group that is a background job" \
    "{ X=/tmp; } &
wait
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an if group that is a pipeline element" \
    "if true; then
X=/tmp
fi | cat
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a loop body that is a background job" \
    "while true; do
X=/tmp
break
done &
wait
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a group opener that is itself a pipeline element" \
    "{ ( export X=/tmp ) |& cat && echo hi | tee \"\$X/out.txt\"; } &
wait" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an inner brace group piped, the write after it in the outer one" \
    "{ { X=/tmp; } | cat; echo hi > \"\$X/y.txt\"; }" "$WT_LINKED_DIR"
# The body of a multi-line unquoted `$( ... )` and a line of quoted data are
# not assignments of the outer shell either.
assert_deny_in_worktree "write-confinement (#16923): the body of a multi-line unquoted \$( ... )" \
    "v=\$(
X=/tmp
)
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a line of double-quoted data that looks like an assignment" \
    "echo \"a
X=/tmp b\"
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): out-of-scope use denies with the fail-closed unresolved-\$ reason naming the target" \
    "cat /dev/null | X=/tmp
cat > \"\$X/y.txt\"" \
    "write target '$_C16923_X_T' is an unexpanded shell variable" "$WT_LINKED_DIR"

# 7. A temporary environment: not an assignment of any later write. bash
#    expands the redirection (and every argument) of that command with the
#    OUTER value.
assert_deny_in_worktree "write-confinement (#16923): temp env on the writing command itself" \
    "X=/tmp cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): temp env, then the write on the same line" \
    "X=/tmp true; cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16923): a temp env is skipped for the kept value, which here resolves into the main checkout -> still denies" \
    "X=$WT_LINKED_DIR/../../evil; X=/tmp cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
# Was a DENY before #16923 in both rows below (two different values poisoned
# the name). The temp env never reaches the redirection: real bash writes
# /tmp/y.txt in each.
assert_allow_in_worktree "write-confinement (#16923): a kept assignment is not poisoned by a later temporary environment" \
    "X=/tmp; X=/other echo hi > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a temporary environment before a kept assignment does not poison it" \
    "X=/other true; X=/tmp
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# 8. A REDIRECTION DOES NOT HIDE THE COMMAND WORD. The remainder after the
# assignment words is walked to its end (_asg_rest_cmd()): redirections may
# follow an assignment-only command, and bash then expands them with the NEW
# value, but `PWD=/tmp > "$PWD/../../evil.sh" true` is a temporary environment
# for `true` and bash expands the target with the OUTER `PWD`. Real bash
# 5.2.21 writes <main>/.loom/evil.sh for each of the first two deny rows.
assert_deny_reason_matches "write-confinement (#16923): command word after a redirection is still a temporary environment" \
    "PWD=/tmp > \"\$PWD/../../evil.sh\" true" \
    "write target '$_C16923_PWD_T' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): ... with the redirection behind another one" \
    "PWD=/tmp 2>/dev/null > \"\$PWD/../../evil.sh\" true" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): ... on the writing command itself" \
    "X=/tmp > \"\$X/y.txt\" cat /dev/null" "$WT_LINKED_DIR"
# An assignment-only command keeps its assignments, so its own redirections
# ARE expanded with the new value: these land outside the worktree.
assert_allow_in_worktree "write-confinement (#16923): assignment-only command with a redirection before the target still resolves" \
    "X=/tmp 2>/dev/null > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): the '&' of >&2 is a redirection, not an operator" \
    "X=/tmp >&2; cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): assignment-only command with a heredoc and a redirection still resolves" \
    "X=/tmp <<EOF > \"\$X/y.txt\"
data
EOF" "$WT_LINKED_DIR"

# 9. A FUNCTION BODY IS A SCOPE OF ITS OWN. Nothing in it runs where it is
# defined, so its assignments resolve only inside the body -- whatever
# compound command the body is, and however the header is spelled.
assert_deny_in_worktree "write-confinement (#16923): an assignment in a function body does not reach a later outer write" \
    "f() {
PWD=/tmp
}
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): ... 'function NAME () {' spelling" \
    "function f () {
PWD=/tmp
}
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): ... 'NAME () {' spelling" \
    "f () {
PWD=/tmp
}
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): ... an if compound as the body" \
    "f() if true; then
PWD=/tmp
fi
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): ... the function called in a pipeline" \
    "f() {
PWD=/tmp
}
f | cat
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a nonlocal assignment in a function depends on caller state" \
    "f() {
X=/tmp
cat > \"\$X/y.txt\"
}" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): calling the function cannot prove its nonlocal binding" \
    "function f {
X=/tmp
cat > \"\$X/y.txt\"
}
f" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): calling the function in a pipeline cannot prove its nonlocal binding" \
    "f() {
X=/tmp
cat > \"\$X/y.txt\"
}
f | cat" "$WT_LINKED_DIR"

# 10. More compound bodies as pipeline elements / background jobs, a quoted
# continuation, and a segment that starts inside a quoted live substitution.
assert_deny_in_worktree "write-confinement (#16923): an until loop that is a pipeline element" \
    "until true; do
PWD=/tmp
done | cat
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a for loop that is a background job" \
    "for x in a; do
PWD=/tmp
done &
wait
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a select loop that is a pipeline element" \
    "select x in a; do
PWD=/tmp
break
done | cat
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): 'true && PWD=/tmp &' is one background job" \
    "true && PWD=/tmp &
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a subshell group with its own redirection, in a pipeline" \
    "( PWD=/tmp ) 2>/dev/null | cat
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): two pipeline elements that both assign the name" \
    "X=/tmp | X=/tmp | cat
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): assignment and write inside a coprocess body -> resolves" \
    "X=/tmp; coproc C { cat > \"\$X/y.txt\"; }
wait" "$WT_LINKED_DIR"
# The second line here is data inside a double-quoted live substitution: the
# scan cuts it into its own segment, which starts inside the quote. Was an
# ALLOW before #16923 (the data line was recorded as an assignment) and real
# bash wrote <main>/.loom/evil.sh.
assert_deny_in_worktree "write-confinement (#16923): a segment that starts inside a quoted live substitution is not an assignment" \
    "echo \"x \$(y
PWD=/tmp b)\"
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
# Was a DENY before #16923: the quoted data line poisoned the kept assignment.
assert_allow_in_worktree "write-confinement (#16923): ... and such a line of quoted data no longer poisons a kept assignment" \
    "X=/tmp; echo \"x \$(y
X=/q b)\"; cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# -------------------------------------------------------------------------
# An assignment inside a child-fed heredoc body must not reach the OUTER
# write scan's variable map (#16890).
#
# HISTORY: the write scan reads an interpreter-fed body (`bash <<'EOF'`) as
# live segments (#5351), so its `NAME=value` words went through
# record_assign() into the ONE variable map that serves the whole scan. The
# child kept its assignment to itself, but the scan resolved the OUTER
# command's later `$NAME` write target through it. From a linked-worktree
# cwd the scan read `PWD=/tmp` off the body, judged `/tmp/../../evil.sh` and
# ALLOWed a `cat > "$PWD/../../evil.sh"` that bash expanded to
# <main>/.loom/evil.sh -- the reproduction below ALLOWed on `main`.
#
# The body now gets a scope of its own: a write INSIDE it still resolves
# through the body's assignments, and nothing the child assigned survives
# the body. A body the CURRENT shell runs (`eval "$(cat <<EOF ... EOF)"`,
# `source /dev/stdin <<EOF`) is not a child's: its assignments are the outer
# shell's own and keep resolving later targets exactly as before.

# (a) The reproduction: denies, and names the target it cannot resolve.
assert_deny_in_worktree "write-confinement (#16890): an assignment inside a 'bash <<EOF ... EOF' body no longer resolves the OUTER \$PWD write target" \
    "bash <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16890): the reproduction denies on the unexpanded target itself" \
    "bash <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" \
    "write target '\\\$PWD/\.\./\.\./evil\\.sh' is an unexpanded shell variable" "$WT_LINKED_DIR"

# (b) The control keeps its verdict: the bare outer write is unresolved
#     with or without a heredoc in front of it.
assert_deny "write-confinement (#16890 control): CWD=linked worktree, the bare outer \$PWD write denies" \
    "cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"

# (c) An assignment the OUTER command makes before the heredoc still
#     resolves a later `$NAME` target.
assert_allow "write-confinement (#16890): an outer assignment before a child-fed heredoc still resolves a later \$NAME target" \
    "X=/tmp; bash <<'EOF'
echo body
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a DIFFERENT value for the same name inside the child body no longer poisons the outer one" \
    "X=/tmp; bash <<'EOF'
X=/nonexistent
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# (d) A body the CURRENT shell runs keeps today's verdicts: its assignments
#     are the outer shell's own (each allow needs the body assignment --
#     dropped, the later target would fail closed as unresolvable).
assert_allow "write-confinement (#16890): 'eval \"\$(cat <<EOF ... EOF)\" body assignment is the outer shell's own -> later \$NAME target resolves" \
    "eval \"\$(cat <<EOF
X=/tmp
EOF
)\"
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): 'eval \"\$(cat <<'EOF' ... EOF)\" (quoted delimiter) body assignment is the outer shell's own" \
    "eval \"\$(cat <<'EOF'
X=/tmp
EOF
)\"
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): 'source /dev/stdin <<EOF' body assignment is the outer shell's own" \
    "source /dev/stdin <<EOF
X=/tmp
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): '. /dev/stdin <<EOF' body assignment is the outer shell's own" \
    ". /dev/stdin <<'EOF'
X=/tmp
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# (e) The child's own writes are unchanged: a write INSIDE the body still
#     resolves through the body's assignment.
assert_allow "write-confinement (#16890): a write inside the child-fed body still resolves through the body's own assignment" \
    "bash <<'EOF'
OUT=/tmp/loom-test-\$\$-16890-out.txt
echo hi > \"\$OUT\"
EOF" "$WT_LINKED_DIR"

# (f) Every child-fed spelling of the reproduction denies.
assert_deny "write-confinement (#16890): 'sh <<EOF ... EOF' body assignment does not reach the outer scan" \
    "sh <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): body piped into bash ('cat <<EOF | bash') -- assignment does not reach the outer scan" \
    "cat <<'EOF' | bash
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): an UNQUOTED-delimiter bash body -- assignment does not reach the outer scan" \
    'bash <<EOF
PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'timeout 30 bash <<EOF' -- assignment does not reach the outer scan" \
    "timeout 30 bash <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): body captured for 'bash -c' (\"bash -c \"\$(cat <<'EOF' ... EOF)\") -- assignment does not reach the outer scan" \
    'bash -c "$(cat <<'"'"'EOF'"'"'
PWD=/tmp
EOF
)"
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): a child shell INSIDE eval's capture ('eval \"\$(bash <<EOF ... EOF)\"') is still a child" \
    'eval "$(bash <<'"'"'EOF'"'"'
PWD=/tmp
EOF
)"
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): a child shell piped inside eval's capture ('eval \"\$(cat <<EOF | bash)\"') is still a child" \
    'eval "$(cat <<'"'"'EOF'"'"' | bash)
PWD=/tmp
EOF
)"
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): an UNRESOLVABLE opener (\$SHELL <<EOF) fails closed -- its body assignment is not the outer shell's" \
    '$SHELL <<'"'"'EOF'"'"'
PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): an EMPTY command word opener fails closed -- its body assignment is not the outer shell's" \
    "\"\" <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"

# (g) It is the command that OWNS the heredoc that decides, not just the
#     opener line: eval in another statement never runs this body.
assert_deny "write-confinement (#16890): an inert 'tee <<EOF' body with eval elsewhere on the opener line is not run by eval -- assignment does not reach the outer scan" \
    "tee /dev/null <<'EOF' ; eval true
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"

# (h) Robustness of the body's extent: several segments on one body line,
#     a tab-indented `<<-` body, and a continued line before the opener.
_T16890=$'\t'
assert_deny "write-confinement (#16890): an assignment on a multi-segment body line ('cd /tmp; PWD=/tmp') does not reach the outer scan" \
    "bash <<'EOF'
cd /tmp; PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): an assignment in a tab-indented '<<-EOF' body does not reach the outer scan" \
    "bash <<-EOF
${_T16890}PWD=/tmp
${_T16890}EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): a backslash-continued line before the opener does not hide the body from the scoping" \
    'echo a \
b
bash <<'"'"'EOF'"'"'
PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"

# (i) The body's assignments resolve nothing later in the OUTER command --
#     not a `cd` argument either.
assert_deny "write-confinement (#16890): a body assignment no longer resolves a later OUTER cd argument (relative write after it fails closed)" \
    "bash <<'EOF'
D=/tmp
EOF
cd \"\$D\" && cat > ../../evil.sh" "$WT_LINKED_DIR"

# (j) A later heredoc of the same opener line, and one nested inside a body
#     the current shell runs, are scoped the same way.
assert_deny "write-confinement (#16890): the SECOND of two heredocs on one opener line ('bash <<A <<B') is the child's too" \
    "bash <<'A' <<'B'
echo a-body
A
PWD=/tmp
B
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a current-shell body and a child body on one opener line each keep to their own scope" \
    "source /dev/stdin <<'A' ; bash <<'B'
X=/tmp/loom-test-\$\$-16890-outer
A
X=/nonexistent
B
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): a child-fed heredoc NESTED inside a 'source /dev/stdin' body is scoped like a top-level one" \
    "source /dev/stdin <<'OUTER'
bash <<'INNER'
PWD=/tmp
INNER
cat > \"\$PWD/../../evil.sh\"
OUTER" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): ... and its assignment does not outlive the outer body either" \
    "source /dev/stdin <<'OUTER'
bash <<'INNER'
PWD=/tmp
INNER
OUTER
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): an assignment the current-shell body makes BEFORE a nested child heredoc still resolves later targets" \
    "source /dev/stdin <<'OUTER'
X=/tmp/loom-test-\$\$-16890-nested
bash <<'INNER'
X=/nonexistent
INNER
cat > \"\$X/y.txt\"
OUTER" "$WT_LINKED_DIR"

# (k) Deliberate allow -> deny: the outer shell never sees what the child
#     exported. bash expands that `$OUT` to the empty string, so this is a
#     target the scan cannot resolve, and it fails closed like (b).
assert_deny "write-confinement (#16890): an outer write leaning on a variable only the CHILD exported now fails closed" \
    "bash <<'EOF'
export OUT=/tmp/loom-test-\$\$-16890-exported.txt
EOF
cat > \"\$OUT/y.txt\"" "$WT_LINKED_DIR"

# (l) No regression of the masking fixes around heredoc bodies: an inert
#     body is still masked, so the very same assignment line in a `cat`
#     body changes nothing (the outer `$PWD` write denies as in (b)), and a
#     live write inside a child body still denies (#5351).
assert_deny "write-confinement (#16890 no-regression): the same assignment inside an INERT 'cat <<EOF > /tmp/note' body stays masked data" \
    "cat <<'EOF' > /tmp/loom-test-\$\$-16890-note.txt
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890 no-regression, #5351): a write into the main checkout on the line after a body assignment still denies" \
    "bash <<'EOF'
X=/tmp
echo x > $WT_REPO_LINKED/evil.sh
EOF" "$WT_LINKED_DIR"

# (m) Positional arguments to `source /dev/stdin` and uncertain ownership
#     invalidation: classify the interpreter separately from its arguments,
#     and invalidate any outer binding an uncertain body could change.
assert_deny "write-confinement (#16890): positional \$ARG to 'source /dev/stdin' does not misclassify as child and restore pre-body VALUE" \
    "VALUE=/tmp
source /dev/stdin \"\$ARG\" <<'EOF'
VALUE=/nonexistent
EOF
cat > \"\$VALUE/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): positional 'bash' arg to 'source /dev/stdin' still runs in current shell and invalidates pre-body VALUE" \
    "VALUE=/tmp
source /dev/stdin bash <<'EOF'
VALUE=/nonexistent
EOF
cat > \"\$VALUE/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): positional \$ARG to 'source /dev/stdin' still allows a new current-shell binding" \
    "source /dev/stdin \"\$ARG\" <<'EOF'
X=/tmp
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): dynamic 'source \"\$FILE\" <<EOF' invalidates pre-body VALUE on uncertain ownership" \
    "VALUE=/tmp
source \"\$FILE\" <<'EOF'
VALUE=/nonexistent
EOF
cat > \"\$VALUE/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): dynamic 'source \"\$FILE\" <<EOF' does not propagate new body binding to outer shell" \
    "source \"\$FILE\" <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): unresolvable '\$SHELL <<EOF' invalidates pre-body VALUE on uncertain ownership" \
    "VALUE=/tmp
\$SHELL <<'EOF'
VALUE=/nonexistent
EOF
cat > \"\$VALUE/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): uncertain body that does not touch an outer variable preserves that outer binding" \
    "X=/tmp
source \"\$FILE\" <<'EOF'
echo hi
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# (n) Caller evaluation boundaries: pipelined source/eval, argumentless eval,
#     superseding stdin redirections, background/subshell, and nested child
#     scopes inside an enclosing child body.
assert_deny "write-confinement (#16890): piped-out 'source /dev/stdin <<EOF | cat' runs in a subshell and does not bind outer \$PWD" \
    "source /dev/stdin <<'EOF' | cat
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): piped-in 'cat <<EOF | source /dev/stdin' does not propagate body binding to outer shell" \
    "cat <<'EOF' | source /dev/stdin
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): piped-in 'cat <<EOF | source /dev/stdin' invalidates pre-body VALUE (safe under lastpipe)" \
    "VALUE=/tmp
cat <<'EOF' | source /dev/stdin
VALUE=/nonexistent
EOF
cat > \"\$VALUE/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): argumentless 'eval <<EOF' never reads stdin and does not bind outer \$PWD" \
    "eval <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'eval true <<EOF' does not propagate stdin body binding to outer shell" \
    "eval true <<'EOF'
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'eval echo \"\$(cat <<EOF)\"' does not propagate body binding to outer shell" \
    'eval echo "$(cat <<'"'"'EOF'"'"'
PWD=/tmp
EOF
)"
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): multiline 'eval \"\$(cat <<EOF)\" | cat' piped on closing line does not bind outer \$PWD" \
    'eval "$(cat <<'"'"'EOF'"'"'
PWD=/tmp
EOF
)" | cat
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'source /dev/stdin <<EOF </dev/null' superseded stdin does not bind outer \$PWD" \
    "source /dev/stdin <<'EOF' </dev/null
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'source /dev/stdin <<EOF 0</dev/null' explicit fd 0 redir supersedes heredoc" \
    "source /dev/stdin <<'EOF' 0</dev/null
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'source /dev/stdin <<EOF <<<:' here-string supersedes heredoc" \
    "source /dev/stdin <<'EOF' <<<:
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): 'source /dev/stdin <<A <<B' drops superseded first heredoc A" \
    "source /dev/stdin <<'A' <<'B'
PWD=/tmp
A
:
B
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): 'source /dev/stdin <<A <<B' keeps active second heredoc B" \
    "source /dev/stdin <<'A' <<'B'
:
A
X=/tmp
B
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): 'source /dev/stdin <<EOF 3</dev/null' non-stdin fd 3 does not supersede fd 0" \
    "source /dev/stdin <<'EOF' 3</dev/null
X=/tmp
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): backgrounded 'source /dev/stdin <<EOF &' runs in a subshell" \
    "source /dev/stdin <<'EOF' &
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): subshell '(source /dev/stdin <<EOF)' does not bind outer \$PWD" \
    "(source /dev/stdin <<'EOF')
PWD=/tmp
EOF
cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): nested child 'bash <<INNER' inside enclosing 'bash <<OUTER' does not leak \$PWD into OUTER" \
    "bash <<'OUTER'
bash <<'INNER'
PWD=/tmp
INNER
cat > \"\$PWD/../../evil.sh\"
OUTER" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): nested child 'bash <<INNER' inside enclosing 'bash <<OUTER' does not poison OUTER's own binding" \
    "bash <<'OUTER'
X=/tmp
bash <<'INNER'
X=/nonexistent
INNER
cat > \"\$X/y.txt\"
OUTER" "$WT_LINKED_DIR"

# (o) Scope-flag / segment alignment across escaped punctuation and operators
#     (single qsplit() pass preserves qsplit_op[] and segment count 1:1).
assert_deny "write-confinement (#16890): escaped ';' before marked body keeps scope flags aligned with segments" \
    'echo a\;b
bash <<'"'"'EOF'"'"'
PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): escaped '|' and '&' with '&&' and ';' before marked body keep scope flags aligned" \
    'echo a\|b && echo c\&d ; bash <<'"'"'EOF'"'"'
PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): escaped ';' inside marked body keeps scope flags aligned" \
    'bash <<'"'"'EOF'"'"'
echo a\;b; PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): '[[ ... && ... ]]' conditional before marked body keeps operator metadata and scope alignment" \
    '[[ -d /tmp && /tmp == /tmp ]] && bash <<'"'"'EOF'"'"'
PWD=/tmp
EOF
cat > "$PWD/../../evil.sh"' "$WT_LINKED_DIR"

# --- #16940: a `cd` with options is tracked by its directory operand, not by
# the word right after `cd`.
#
# bash runs `cd [-L|-P] [-e] [-@] [--] [dir]`: the options come before the
# operand. All three cwd trackers (extract_write_targets, parse_force_ops,
# resolve_stash_cwd) read the word right after `cd` as the directory, so
# `cd -P <main>` fabricated `<cwd>/-P` -- a directory inside the worktree --
# and the relative write after it was judged in-tree and ALLOWED while the
# shell wrote into the main checkout. `cd -- <main>` and `cd -L -P -- <main>`
# fabricated `<cwd>/--`.
#
# Fixture = the issue's: the cwd is the builder's linked `.loom-managed`
# worktree and MAIN is WT_REPO_LINKED. Verdicts probed on origin/main @
# 7caf30cb8: every deny row below with a literal option before the operand
# ALLOWED there, and the allow rows marked "false deny" DENIED (judged as
# `<main>/-P/...`, a main-checkout path).
_C16940_MAIN_RE=$(printf '%s' "$WT_REPO_LINKED" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

# 1. The issue's three reproductions, each naming the target it blocks.
for _c16940_opt in '-P' '--' '-L -P --'; do
    assert_deny_reason_matches "write-confinement (#16940): CWD=linked worktree, cd $_c16940_opt \"MAIN\" && echo hi > evil.sh denies and names the target" \
        "cd $_c16940_opt \"$WT_REPO_LINKED\" && echo hi > evil.sh" \
        "write to '$_C16940_MAIN_RE/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"
done
# Control: the option-less twin already denied and still does.
assert_deny_reason_matches "write-confinement (#16940 control): CWD=linked worktree, cd \"MAIN\" && echo hi > evil.sh denies and names the target" \
    "cd \"$WT_REPO_LINKED\" && echo hi > evil.sh" \
    "write to '$_C16940_MAIN_RE/evil\\.sh' resolves to the main repository checkout" "$WT_LINKED_DIR"

# 2. Every option bash accepts, in every spelling quote removal produces and
#    with or without `--`, plus a disguised cd word.
for _c16940_opt in '-e' '-LP' '-PL' '-P --' '"-P"' "-'P'" '\-P'; do
    assert_deny "write-confinement (#16940): CWD=linked worktree, cd $_c16940_opt \"MAIN\" && echo hi > evil.sh denies" \
        "cd $_c16940_opt \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$WT_LINKED_DIR"
done
assert_deny "write-confinement (#16940): CWD=linked worktree, c''d -P \"MAIN\" && echo hi > evil.sh denies (disguised cd word, operand still found)" \
    "c''d -P \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$WT_LINKED_DIR"

# 3. Not an echo-only idiom: the cwd, not the write idiom, was misread.
assert_deny "write-confinement (#16940): CWD=linked worktree, cd -P \"MAIN\" && echo hi | tee evil.sh denies" \
    "cd -P \"$WT_REPO_LINKED\" && echo hi | tee evil.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16940): CWD=linked worktree, cd -P \"MAIN\" && cp /tmp/a.sh evil.sh denies" \
    "cd -P \"$WT_REPO_LINKED\" && cp /tmp/a.sh evil.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16940): CWD=linked worktree, cd -P \"MAIN\" && sed -i 's/a/b/' evil.sh denies" \
    "cd -P \"$WT_REPO_LINKED\" && sed -i 's/a/b/' evil.sh" "$WT_LINKED_DIR"
# A subshell group keeps tracking the cd (#12082) with options in front.
assert_deny "write-confinement (#16940): CWD=linked worktree, ( cd -P \"MAIN\" && echo hi > evil.sh ) denies" \
    "( cd -P \"$WT_REPO_LINKED\" && echo hi > evil.sh )" "$WT_LINKED_DIR"
# A same-command variable resolves as the operand exactly as without options.
assert_deny "write-confinement (#16940): CWD=linked worktree, MAIN assigned then cd -P \"\$MAIN16940\" && relative write denies" \
    "MAIN16940=$WT_REPO_LINKED; cd -P \"\$MAIN16940\" && echo x > evil.sh" "$WT_LINKED_DIR"

# 4. The redirection of the cd command itself is judged against the
#    directory the cd STARTS in (#600), options or not.
assert_deny "write-confinement (#16940): CWD=main checkout, cd -P <worktree> > rel.txt denies (the cd's own redirect lands in the main checkout)" \
    "cd -P \"$WT_LINKED_DIR\" > rel.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16940): CWD=linked worktree, cd -P /tmp > rel.txt && echo x > rel2.txt allows (redirect in the worktree, next write in /tmp)" \
    "cd -P /tmp > rel.txt && echo x > rel2.txt" "$WT_LINKED_DIR"

# 5. Fail closed: only an option this scan can PROVE is stepped over. A word
#    it cannot resolve is the operand when nothing follows it; with words
#    after it the real operand may be any of them (`cd $OPTS dir` is
#    `cd -P dir` when OPTS is set and `cd dir` when it is unset), so the cwd
#    is unknown (repo#600) and a relative write denies.
assert_deny_reason_matches "write-confinement (#16940): CWD=linked worktree, O=-P; cd \$O \"MAIN\" && echo hi > evil.sh denies as unknown-cwd (a variable-held option)" \
    "O=-P; cd \$O \"$WT_REPO_LINKED\" && echo hi > evil.sh" 'repo#600' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16940): CWD=linked worktree, cd -P \$OPTS \"MAIN\" && echo hi > evil.sh denies as unknown-cwd" \
    "cd -P \$OPTS \"$WT_REPO_LINKED\" && echo hi > evil.sh" 'repo#600' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16940): CWD=linked worktree, cd -- \$OPTS \"MAIN\" && echo hi > evil.sh denies as unknown-cwd" \
    "cd -- \$OPTS \"$WT_REPO_LINKED\" && echo hi > evil.sh" 'repo#600' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16940): CWD=linked worktree, cd \"\$A\" \"MAIN\" && echo hi > evil.sh denies as unknown-cwd (two operand-position words)" \
    "cd \"\$A\" \"$WT_REPO_LINKED\" && echo hi > evil.sh" 'repo#600' "$WT_LINKED_DIR"
# ...and an unknown cwd judges only RELATIVE targets.
assert_allow "write-confinement (#16940): CWD=linked worktree, cd \$OPTS /tmp && echo x > /tmp/... allows (absolute target)" \
    "cd \$OPTS /tmp && echo x > /tmp/loom-test-$$-16940-abs.txt" "$WT_LINKED_DIR"
# An unresolvable operand fails closed as without options (#4933).
assert_deny "write-confinement (#16940): CWD=linked worktree, cd -P \"\$UNSET16940\" && echo x > f.sh denies (unresolvable operand)" \
    "cd -P \"\$UNSET16940\" && echo x > f.sh" "$WT_LINKED_DIR"
# An unknown option letter is stepped over as well: bash rejects it and
# leaves the cwd alone, so the row denies a write the shell never runs.
assert_deny "write-confinement (#16940): CWD=linked worktree, cd -Q \"MAIN\" && echo hi > evil.sh denies (unknown option letter)" \
    "cd -Q \"$WT_REPO_LINKED\" && echo hi > evil.sh" "$WT_LINKED_DIR"

# 6. `--` ends the options: the word after it is the operand even when it
#    starts with `-` (bash: `cd -- -P` enters a directory named -P).
assert_allow "write-confinement (#16940): CWD=linked worktree, cd -- -P && echo x > f.sh allows (operand named -P, inside the worktree)" \
    "cd -- -P && echo x > f.sh" "$WT_LINKED_DIR"

# 7. Must keep allowing: an option before the operand changes nothing else.
assert_allow "write-confinement (#16940): CWD=linked worktree, cd -P src && echo x > f.sh allows (relative cd inside the worktree)" \
    "cd -P src && echo x > f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16940): CWD=linked worktree, cd -P ../issue-1/src && echo x > f.sh allows (relative cd up and back into the worktree)" \
    "cd -P ../issue-1/src && echo x > f.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16940): CWD=main checkout, SUB assigned to a worktree subdir then cd -P \"\$SUB16940\" && relative write allows" \
    "SUB16940=$WT_LINKED_DIR/src; cd -P \"\$SUB16940\" && echo x > f.sh" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16940, false deny removed): CWD=main checkout, cd -P <worktree> && echo x > src/f.sh allows" \
    "cd -P \"$WT_LINKED_DIR\" && echo x > src/f.sh" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16940, false deny removed): CWD=main checkout, cd -- <worktree>/src && echo x > f.sh allows" \
    "cd -- \"$WT_LINKED_DIR/src\" && echo x > f.sh" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16940, false deny removed): CWD=linked worktree, cd -P /tmp && relative write allows" \
    "cd -P /tmp && echo x > loom-test-$$-16940-rel.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16940): CWD=linked worktree, cd -P . && echo x > src/f.sh allows" \
    "cd -P . && echo x > src/f.sh" "$WT_LINKED_DIR"

unset _c16940_opt _C16940_MAIN_RE

# --- #16955: only the BARE `popd` changes directory.
#
# The `popd` arm of _extract_write_targets_scan() restored the saved cwd for
# every popd. bash runs `popd -n` without a cd (it drops the stack entry under
# the top), so after `pushd <main> >/dev/null; popd -n` a relative write was
# judged against the directory pushd saved -- the worktree -- while it landed
# in the main checkout. The arm now asks popd_form() what follows the word:
#   bare, or nothing but redirections  -> drops the top entry and changes to
#                                         the one under it (as before)
#   `-n`, then nothing but redirections -> drops the entry under the top, no cd
#   anything else (a +N / -N count, another option or operand the scan cannot
#                                         place) -> unknown cwd, fail closed
# A counted popd is not guessed: which entry it removes depends on the depth
# of a directory stack the scan cannot see, so it also stops trusting its own
# tracked stack for the rest of the command (a later bare popd is unknown too).
#
# Not proven by the scan, and filed separately: that the redirections on the
# segment succeed, so that the builtin runs at all (#16979), and that the word
# is the shell builtin rather than an external command behind sudo (#16978).
#
# Fixture = the issue's: the cwd is the builder's linked `.loom-managed`
# worktree. Verdicts probed on origin/main @ b3902adb2, where the arm read
# every popd as a plain popd and judged the write against the directory pushd
# saved:
#   - of the 32 rows that expect a deny or an unknown-cwd deny, 28 ALLOWED
#     there; the other four already denied (the control, and three whose
#     saved cwd is the main checkout anyway: `popd 2>&1` run from the main
#     checkout, and the two `popd > -n` rows, which pin that a target spelled
#     -n is not read as the option);
#   - two of the 22 allow rows DENIED there, false denies run from the main
#     checkout cwd: `popd -n` after a pushd into /tmp or into the worktree,
#     judged against the main checkout the popd was thought to return to;
#   - no row outside this block changed its verdict.
# Where the write really lands was checked in real bash 5.2.21 for each row:
# in the main checkout for every plain deny, elsewhere for every allow and
# every unknown-cwd deny.
_C16955_MAIN_RE=$(printf '%s' "$WT_REPO_LINKED" | sed 's/[][\.*^$+?(){}|/]/\\&/g')
_C16955_NAMED="write to '$_C16955_MAIN_RE/evil-popd-n\\.sh' resolves to the main repository checkout"
_C16955_OUT=$(mktemp -d "${TMPDIR:-/tmp}/loom-test-16955-XXXXXX")  # a real directory, so each pushd succeeds

# 1. The issue's two reproductions, each deny naming the target.
assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; echo hi > evil-popd-n.sh denies and names the target" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; echo hi > evil-popd-n.sh" \
    "$_C16955_NAMED" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; cp /tmp/a.sh evil-popd-n.sh denies and names the target" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; cp /tmp/a.sh evil-popd-n.sh" \
    "$_C16955_NAMED" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; echo hi > evil-popd-n.sh denies with LOOM_WORKTREE_PATH pinned to the worktree" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"

# 2. The issue's controls keep their verdicts.
assert_deny "write-confinement (#16955 control): CWD=linked worktree, pushd \"MAIN\" >/dev/null; echo hi > evil.sh still denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; echo hi > evil.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955 control): CWD=linked worktree, pushd \"MAIN\" >/dev/null && popd && echo hi > evil.sh still allows" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null && popd && echo hi > evil.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955 control): CWD=linked worktree, pushd /tmp >/dev/null; popd -n; echo hi > f.txt still allows (judged against /tmp)" \
    "pushd $_C16955_OUT >/dev/null; popd -n; echo hi > f.txt" "$WT_LINKED_DIR"

# 3. Not an echo-only idiom: every write idiom is judged against the
#    directory popd -n leaves the shell in.
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; tee evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; echo hi | tee evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; sed -i on evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; sed -i s/a/b/ evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; mkdir evil-popd-n.d denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; mkdir -p evil-popd-n.d" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; mv into evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; mv /tmp/a.sh evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; echo >> evil-popd-n.sh (append) denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; echo hi >> evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null && popd -n && echo hi > evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null && popd -n && echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; cd defaults && echo hi > evil-popd-n.sh denies (a relative cd from MAIN lands under MAIN)" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; cd defaults && echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n on one line and the write on the next denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n
echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"

# 4. `-n` followed by redirections is still `-n`.
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n >/dev/null; echo hi > evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n >/dev/null; echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n 2>&1; echo hi > evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n 2>&1; echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n > /dev/null 2>&1; echo hi > evil-popd-n.sh denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n > /dev/null 2>&1; echo hi > evil-popd-n.sh" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd src >/dev/null; popd -n >/dev/null; echo x > f.txt allows (judged against the worktree subdir)" \
    "pushd src >/dev/null; popd -n >/dev/null; echo x > f.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=main checkout, pushd <worktree>/src >/dev/null && popd -n && echo hi > f.txt allows (stays in the worktree subdir)" \
    "pushd \"$WT_LINKED_DIR/src\" >/dev/null && popd -n && echo hi > f.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#16955): CWD=main checkout, pushd /tmp >/dev/null && popd -n && cp /tmp/a.sh f.txt allows (stays in /tmp)" \
    "pushd $_C16955_OUT >/dev/null && popd -n && cp /tmp/a.sh f.txt" "$WT_REPO_LINKED"

# 5. `popd -n` drops the stack entry under the top and keeps the cwd, so the
#    bare popd after it finds one entry less.
assert_deny "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; popd (stack now empty, bash stays in MAIN); echo x > f.txt denies" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; popd >/dev/null; echo x > f.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd /tmp >/dev/null && pushd \"MAIN\" >/dev/null && popd -n (drops /tmp) && popd (returns to the worktree) && echo x > f.txt allows" \
    "pushd $_C16955_OUT >/dev/null && pushd \"$WT_REPO_LINKED\" >/dev/null && popd -n && popd >/dev/null && echo x > f.txt" "$WT_LINKED_DIR"

# 6. The bare builtin keeps restoring the saved cwd, whatever redirections
#    ride on it. bash runs each of these as a plain popd.
for _c16955_tail in ">/dev/null" "> /dev/null" "2>&1" ">/dev/null 2>&1" "2>& 1" "2>/dev/null" "&>/dev/null" "< /dev/null" "</dev/null" ">&/dev/null" ">& /dev/null" "<> /dev/null" "3<> /dev/null" "<>/dev/null" "3<>/dev/null" \
    '1>&/dev/null' '01>& /dev/null' '2>&"1"' '0<&0' '2>&-' '3>&2-' '3>&"2"-'; do
    assert_allow "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null && popd $_c16955_tail && echo x > f.txt allows (redirect-only tail is the bare builtin)" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null && popd $_c16955_tail && echo x > f.txt" "$WT_LINKED_DIR"
done
assert_deny "write-confinement (#16955): CWD=main checkout, pushd /tmp >/dev/null; popd 2>&1; echo x > f.txt denies (the bare popd returned to the main checkout)" \
    "pushd $_C16955_OUT >/dev/null; popd 2>&1; echo x > f.txt" "$WT_REPO_LINKED"
# Only stdout supports the filename form of >&. Invalid or unproven
# duplication operands must not establish a directory change.
for _c16955_tail in '0>&/dev/null' '2>& /dev/null' '3>&/dev/null' '<&/dev/null' '2>&1-2' '2<&1--' '2>&--' '2>&"1-"' '2>&""-'; do
    assert_deny_reason_matches "write-confinement (#16955): popd $_c16955_tail leaves cwd unknown" \
        "pushd src >/dev/null; popd $_c16955_tail; echo hi > local.txt" 'repo#600' "$WT_LINKED_DIR"
done
# Redirections consume their own operands. Only the remaining words are
# builtin arguments, irrespective of where the redirections occurred.
for _c16955_tail in '>/dev/null -n' '> /dev/null -n' '2>/dev/null -n' '2>&1 -n' \
    "'-n'" '"-n"' '-n -n' '-n >/dev/null -n' '-n --' '2>&1 "-n" --' '-n>/dev/null'; do
    assert_allow "write-confinement (#16955): popd $_c16955_tail stays in the worktree subdirectory" \
        "pushd \"$WT_LINKED_DIR/src\" >/dev/null && popd $_c16955_tail && echo hi > local.txt" "$WT_REPO_LINKED"
done
for _c16955_tail in '--' '> /dev/null --' '-- -n'; do
    assert_allow "write-confinement (#16955): popd $_c16955_tail restores the worktree" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null && popd $_c16955_tail && echo hi > local.txt" "$WT_LINKED_DIR"
done
for _c16955_tail in '2>&1 -n' '2>/dev/null -n'; do
    assert_deny_reason_matches "write-confinement (#16955): popd $_c16955_tail keeps the resolved checkout target" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null; popd $_c16955_tail; echo hi > evil-popd-n.sh" "$_C16955_NAMED" "$WT_LINKED_DIR"
done
# ...and a redirection TARGET that happens to be spelled -n is not the option.
#    Read as the option this would be `popd -n`, which stays in the pushed
#    directory; the bare builtin returns to the main checkout instead.
assert_deny "write-confinement (#16955): CWD=main checkout, pushd <worktree>/src >/dev/null; popd > -n; echo x > f.txt denies (a bare popd redirected to a file named -n returns to the main checkout)" \
    "pushd \"$WT_LINKED_DIR/src\" >/dev/null; popd > -n; echo x > f.txt" "$WT_REPO_LINKED"
assert_deny "write-confinement (#16955): CWD=main checkout, pushd <worktree>/src >/dev/null; popd 2>-n; echo x > f.txt denies (attached target named -n)" \
    "pushd \"$WT_LINKED_DIR/src\" >/dev/null; popd 2>-n; echo x > f.txt" "$WT_REPO_LINKED"

# 7. A count (`+N` / `-N`) is not guessed. bash removes the entry it names and
#    changes directory only when that entry is the top one, which the scan
#    cannot know: the cwd is unknown and a relative write fails closed, from
#    a pushd into the main checkout and from a harmless one alike.
for _c16955_count in "+1" "+0" "-0" "-1" "-n +1" "-- +1"; do
    assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd $_c16955_count; echo hi > evil-popd-n.sh denies as unknown-cwd" \
        "pushd \"$WT_REPO_LINKED\" >/dev/null; popd $_c16955_count; echo hi > evil-popd-n.sh" 'repo#600' "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd /tmp >/dev/null; popd +1; echo hi > f.txt denies as unknown-cwd (the scan cannot see the stack depth, so it does not assume bash stayed in /tmp)" \
    "pushd $_C16955_OUT >/dev/null; popd +1; echo hi > f.txt" 'repo#600' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16955): CWD=main checkout, pushd /tmp >/dev/null; popd -1; echo hi > f.txt denies as unknown-cwd" \
    "pushd $_C16955_OUT >/dev/null; popd -1; echo hi > f.txt" 'repo#600' "$WT_REPO_LINKED"
# An operand the scan cannot place fails the same way: a process substitution
# is a WORD of the builtin (bash: `popd: /dev/fd/63: invalid argument`), never
# a redirection, so it is not read as one.
assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd <(echo -n); echo hi > evil-popd-n.sh denies as unknown-cwd (a process substitution is an operand)" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd <(echo -n); echo hi > evil-popd-n.sh" 'repo#600' "$WT_LINKED_DIR"
# Absolute targets are not judged against the cwd, so they keep their verdict.
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd +1; echo hi > <worktree>/ok.txt allows (absolute target inside the worktree)" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd +1; echo hi > $WT_LINKED_DIR/ok.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd +1; echo hi > /tmp target allows" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd +1; echo hi > /tmp/loom-test-$$-16955-abs.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd -n; echo hi > <worktree>/ok.txt allows" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd -n; echo hi > $WT_LINKED_DIR/ok.txt" "$WT_LINKED_DIR"

# 8. A counted popd may have removed any stack entry, so the tracked stack is
#    not trusted for the rest of the command: a later bare popd is unknown
#    too, even after an absolute cd re-established the cwd.
assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd +1; popd; echo hi > evil-popd-n.sh denies as unknown-cwd (bare popd after a counted one)" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd +1; popd; echo hi > evil-popd-n.sh" 'repo#600' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd +1; cd <worktree>; popd; echo hi > f.txt denies as unknown-cwd" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd +1; cd \"$WT_LINKED_DIR\"; popd; echo hi > f.txt" 'repo#600' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd +1; cd <worktree> && echo hi > f.txt allows (an absolute cd is exact on its own)" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd +1; cd \"$WT_LINKED_DIR\" && echo hi > f.txt" "$WT_LINKED_DIR"
# `popd -n` never changes directory, so it must not discard the cwd an absolute
# cd re-established after an untrusted counted popd.
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd src; pushd ..; popd +1; cd <worktree> || exit; popd -n; echo hi > local.txt allows (-n keeps the cwd the absolute cd set)" \
    "pushd src >/dev/null; pushd .. >/dev/null; popd +1; cd \"$WT_LINKED_DIR\" || exit; popd -n; echo hi > local.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, pushd \"MAIN\" >/dev/null; popd +1; pushd /tmp >/dev/null && echo hi > f.txt allows (a pushd sets the cwd regardless of the stack)" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; popd +1; pushd $_C16955_OUT >/dev/null && echo hi > f.txt" "$WT_LINKED_DIR"

# 9. A popd with no pushd behind it in this command changes nothing, exactly
#    as before.
assert_allow "write-confinement (#16955): CWD=linked worktree, bare popd (empty stack) allows" \
    "popd" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16955): CWD=linked worktree, popd -n (empty stack) allows" \
    "popd -n; echo x > f.txt" "$WT_LINKED_DIR"

rm -rf "$_C16955_OUT"

# --- #17077: a subshell `(` that does not START its segment is pushed too ---
# qsplit() cuts a command on `;`, `&`, `|` and newlines only, so bash opens a
# subshell in the MIDDLE of a segment whenever a compound command introduces one
# without such an operator before it: after a case-item closer, after a
# function header, after a keyword. Until #17077 the #12082 `(` push was
# segment-start only, so the cd inside was never tracked and the relative
# write was judged against the hook cwd (the worktree) although it had landed
# in the main checkout.
#
# Fixture = the issue's: the cwd is the builder's linked `.loom-managed`
# worktree (WT_LINKED_DIR) and P is its main checkout (WT_REPO_LINKED).
# Probed on origin/main @ 8080014f9 with bash 5.2.21: every `(cd MAIN; echo >
# rel)` row below really writes its target under MAIN (P/rel.txt, or a
# subdirectory of P for the relative-cd rows). On main all of part 1 and most
# of part 3 ALLOWED -- the bypass. The rows that already denied did so through
# the unknown-cwd fallback (a keyword or a `{` hides the command word) or an
# outer tracked cd, never through the subshell, and keep their verdict here.
P17077="$WT_REPO_LINKED"
OUT17077="/tmp/loom-test-$$-17077"
_C17077_MAIN_RE=$(printf '%s' "$P17077" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

# 1. The two reproductions of the issue, from the worktree cwd.
assert_deny "write-confinement (#17077): case \$y in a) (cd MAIN; echo > rel) ;; esac denies" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): f() { (cd MAIN; echo > rel); }; f denies" \
    "f() { (cd \"$P17077\" >/dev/null; echo hi > rel.txt); }; f" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#17077): case \$y in a) (cd MAIN; echo > rel) ;; esac denies with LOOM_WORKTREE_PATH set too" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
# Through the TRACKED cd (the target resolves into the main checkout), not the
# unknown-cwd fallback: the subshell was opened, so its closer will restore.
assert_deny_reason_matches "write-confinement (#17077): the case-arm deny names the main-checkout target -- the cd inside the subshell was tracked" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" \
    "write to '$_C17077_MAIN_RE/rel\\.txt' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17077): the function-body deny names the main-checkout target -- the cd inside the subshell was tracked" \
    "f() { (cd \"$P17077\" >/dev/null; echo hi > rel.txt); }; f" \
    "write to '$_C17077_MAIN_RE/rel\\.txt' resolves to the main repository checkout" "$WT_LINKED_DIR"
# Every other write idiom inside the same subshell.
assert_deny "write-confinement (#17077): case-arm subshell + tee denies" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; echo hi | tee rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case-arm subshell + cp destination denies" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; cp /etc/hostname rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case-arm subshell + sed -i denies" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; sed -i s/a/b/ rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case-arm subshell + mkdir denies" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; mkdir rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case-arm subshell + heredoc redirect denies" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; cat <<EOF > rel.txt
hi
EOF
) ;; esac" "$WT_LINKED_DIR"

# 1b. A real redirection inside a closed substitution in the prefix that the
# mid-segment subshell push cuts away must still be judged (review of #17151).
assert_deny "write-confinement (#17077): case \$(echo hi > MAIN/f) in x) (echo ok) ;; esac -- write in the cut prefix" \
    "case \$(echo hi > \"$P17077\"/outside.txt) in x) (echo ok) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$(echo hi >> MAIN/f) in x) (echo ok) ;; esac -- append in the cut prefix" \
    "case \$(echo hi >> \"$P17077\"/outside.txt) in x) (echo ok) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$(echo hi > MAIN/f) in (x) (echo ok) ;; esac -- pattern group" \
    "case \$(echo hi > \"$P17077\"/outside.txt) in (x) (echo ok) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$(echo hi > MAIN/f) in x) { (echo ok); } ;; esac -- brace group" \
    "case \$(echo hi > \"$P17077\"/outside.txt) in x) { (echo ok); } ;; esac" "$WT_LINKED_DIR"

# 2. The four controls of the issue keep their verdicts.
assert_deny "write-confinement (#17077 control): f() {<newline>(cd MAIN; echo > rel)<newline>}; f still denies" \
    "f() {
(cd \"$P17077\" >/dev/null; echo hi > rel.txt)
}; f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077 control): (cd MAIN; echo > rel) still denies" \
    "(cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
# Already denied (the unprovable command word turned the cwd unknown); with the
# subshell opened they deny through the tracked cd instead.
assert_deny "write-confinement (#17077 control): time (cd MAIN; echo > rel) still denies" \
    "time (cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077 control): for i in 1; do (cd MAIN; echo > rel); done still denies" \
    "for i in 1; do (cd \"$P17077\" >/dev/null; echo hi > rel.txt); done" "$WT_LINKED_DIR"

# 3. Every introducer that puts a subshell `(` mid-segment: same defect, same fix.
assert_deny "write-confinement (#17077): f() (cd MAIN; echo > rel); f -- the function body is the subshell" \
    "f() (cd \"$P17077\" >/dev/null; echo hi > rel.txt); f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): function f { (cd MAIN; echo > rel); }; f" \
    "function f { (cd \"$P17077\" >/dev/null; echo hi > rel.txt); }; f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): function f (cd MAIN; echo > rel); f" \
    "function f (cd \"$P17077\" >/dev/null; echo hi > rel.txt); f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): f(){ (cd MAIN; echo > rel); }; f -- no space after the header" \
    "f(){ (cd \"$P17077\" >/dev/null; echo hi > rel.txt); }; f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): f(){(cd MAIN; echo > rel); }; f -- no space after the brace" \
    "f(){(cd \"$P17077\" >/dev/null; echo hi > rel.txt); }; f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): f () { (cd MAIN; echo > rel); }; f -- spaced header parens" \
    "f () { (cd \"$P17077\" >/dev/null; echo hi > rel.txt); }; f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$y in a)(cd MAIN; echo > rel) ;; esac -- no space after the closer" \
    "case \$y in a)(cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$y in (a) (cd MAIN; echo > rel) ;; esac -- a pattern group before the arm" \
    "case \$y in (a) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$y in (a|b) (cd MAIN; echo > rel) ;; esac" \
    "case \$y in (a|b) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$(cmd) in x) (cd MAIN; echo > rel) ;; esac -- a closed substitution earlier in the segment" \
    "case \$(git branch --show-current) in x) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \"\$(cmd)\" in x) (cd MAIN; echo > rel) ;; esac" \
    "case \"\$(git branch --show-current)\" in x) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): a case arm followed by a second, plain arm" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; b) echo q > q.txt ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): if (cd MAIN; echo > rel); then echo ok; fi" \
    "if (cd \"$P17077\" >/dev/null; echo hi > rel.txt); then echo ok; fi" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): if true; then (cd MAIN; echo > rel); fi" \
    "if true; then (cd \"$P17077\" >/dev/null; echo hi > rel.txt); fi" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): elif (cd MAIN; echo > rel)" \
    "if false; then :; elif (cd \"$P17077\" >/dev/null; echo hi > rel.txt); then :; fi" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): else (cd MAIN; echo > rel)" \
    "if false; then :; else (cd \"$P17077\" >/dev/null; echo hi > rel.txt); fi" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): while (cd MAIN; echo > rel); do break; done" \
    "while (cd \"$P17077\" >/dev/null; echo hi > rel.txt); do break; done" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): until (cd MAIN; echo > rel); do break; done" \
    "until (cd \"$P17077\" >/dev/null; echo hi > rel.txt); do break; done" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): ! (cd MAIN; echo > rel)" \
    "! (cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): !(cd MAIN; echo > rel) -- the negation attached" \
    "!(cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): { ! (cd MAIN; echo > rel); }" \
    "{ ! (cd \"$P17077\" >/dev/null; echo hi > rel.txt); }" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): time -p ! (cd MAIN; echo > rel)" \
    "time -p ! (cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): time ( (cd MAIN; echo > rel) ) -- nested behind a keyword" \
    "time ( (cd \"$P17077\" >/dev/null; echo hi > rel.txt) )" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): if ! (cd MAIN; echo > rel); then echo ok; fi" \
    "if ! (cd \"$P17077\" >/dev/null; echo hi > rel.txt); then echo ok; fi" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): coproc (cd MAIN; echo > rel)" \
    "coproc (cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): then(cd MAIN; echo > rel) -- the keyword attached" \
    "if true; then(cd \"$P17077\" >/dev/null; echo hi > rel.txt); fi" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): time(cd MAIN; echo > rel) -- the keyword attached" \
    "time(cd \"$P17077\" >/dev/null; echo hi > rel.txt)" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): do(cd MAIN; echo > rel) -- the keyword attached" \
    "for i in 1; do(cd \"$P17077\" >/dev/null; echo hi > rel.txt); done" "$WT_LINKED_DIR"
# A relative cd inside the subshell resolves against the tracked cwd.
assert_deny "write-confinement (#17077): cd MAIN; f() { (cd sub; echo > rel); }; f -- a relative cd inside the subshell" \
    "cd \"$P17077\"; f() { (cd sub >/dev/null; echo hi > rel.txt); }; f" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): case \$y in a) (cd MAIN/sub; echo > ../rel.txt) ;; esac" \
    "case \$y in a) (cd \"$P17077/sub\" >/dev/null; echo hi > ../rel.txt) ;; esac" "$WT_LINKED_DIR"
assert_deny "write-confinement (#17077): an outer subshell around the case" \
    "( cd /tmp/x; case \$y in a) (cd \"$P17077\" >/dev/null; echo hi > rel.txt) ;; esac )" "$WT_LINKED_DIR"
# A quoted parenthesis inside the subshell neither opens nor closes a group.
assert_deny "write-confinement (#17077): a quoted ')' inside the case-arm subshell does not close it early" \
    "case \$y in a) (cd \"$P17077\" >/dev/null; echo \")\" > rel.txt) ;; esac" "$WT_LINKED_DIR"

# 4. The push must also POP: a cd inside the subshell never leaks, and a
#    subshell cd out of the repository keeps allowing.
assert_allow "write-confinement (#17077): (cd /tmp; echo > rel) inside a case arm allows -- the write lands outside the repo" \
    "case \$y in a) (cd $OUT17077 >/dev/null; echo hi > a.txt) ;; esac" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): f() { (cd /tmp; echo > rel); }; f allows" \
    "f() { (cd $OUT17077 >/dev/null; echo hi > a.txt); }; f" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): f() (cd /tmp; echo > rel); f allows" \
    "f() (cd $OUT17077 >/dev/null; echo hi > a.txt); f" "$WT_LINKED_DIR"
# Had the cd leaked, b.txt would be judged against MAIN and denied: these allow
# only because the closer restored the worktree cwd.
assert_allow "write-confinement (#17077): a case-arm subshell cd does not leak past its closer" \
    "case \$y in a) (cd \"$P17077\" >/dev/null); esac; echo hi > b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): a function-body subshell cd does not leak past its closing paren" \
    "f() { (cd \"$P17077\" >/dev/null); }; echo hi > b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): f() (cd MAIN); -- the subshell that IS the body does not leak" \
    "f() (cd \"$P17077\" >/dev/null); echo hi > b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): function f { (cd MAIN); } -- the function keyword does not leak" \
    "function f { (cd \"$P17077\" >/dev/null); }; echo hi > b.txt" "$WT_LINKED_DIR"
# A cd tracked BEFORE the introducer is the cwd the subshell starts in.
assert_allow "write-confinement (#17077): cd /tmp; case-arm subshell with no inner cd -- the write lands outside the repo" \
    "cd $OUT17077; case \$y in a) (echo hi > a.txt) ;; esac" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): cd /tmp; f() { (echo > rel); }; f allows" \
    "cd $OUT17077; f() { (echo hi > a.txt); }; f" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): two case arms, each a subshell, both writes inside the worktree" \
    "case \$y in a) (echo hi > a.txt) ;; b) (echo hi > b.txt) ;; esac" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): a case-arm subshell, then a later write judged against the restored cwd" \
    "case \$y in a) (echo hi > a.txt) ;; esac; echo hi > b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): pushd/popd inside a case-arm subshell" \
    "case \$y in a) (pushd $OUT17077 >/dev/null; echo hi > a.txt; popd >/dev/null) ;; esac" "$WT_LINKED_DIR"
# The #12082 control through the new openers, from the main-checkout cwd: a
# leaked cd would judge b.txt against /tmp and allow it. The reason match
# pins the route -- on main these denied on a.txt (judged against MAIN because
# the cd was not tracked at all), not on b.txt.
assert_deny_reason_matches "write-confinement (#17077 control): from the main-checkout cwd, a case-arm subshell cd does not leak past its closer" \
    "case \$y in a) (cd $OUT17077 >/dev/null && echo x > a.txt) ;; esac; echo x > b.txt" \
    "write to '$_C17077_MAIN_RE/b\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17077 control): from the main-checkout cwd, a function-body subshell cd does not leak past its closing paren" \
    "f() { (cd $OUT17077 >/dev/null && echo x > a.txt); }; echo x > b.txt" \
    "write to '$_C17077_MAIN_RE/b\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17077 control): from the main-checkout cwd, a keyword-prefixed subshell cd does not leak past its closer" \
    "time (cd $OUT17077 >/dev/null); echo x > b.txt" \
    "write to '$_C17077_MAIN_RE/b\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"

# Keyword-prefixed subshells. On main these DENIED: the keyword hid the cd
# from the recognizer, the cwd turned unknown and every relative write failed
# closed -- a false positive, since a subshell cd can never leak and bash
# writes a.txt under /tmp and b.txt in the worktree. With the subshell opened
# the cd is tracked and the verdict follows where the write really lands.
assert_allow "write-confinement (#17077): time (cd /tmp; echo > rel) allows -- the write lands outside the repo" \
    "time (cd $OUT17077 >/dev/null; echo hi > a.txt)" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): for i in 1; do (cd /tmp; echo > rel); done allows" \
    "for i in 1; do (cd $OUT17077 >/dev/null; echo hi > a.txt); done" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): if (cd /tmp; echo > rel); then echo ok; fi allows" \
    "if (cd $OUT17077 >/dev/null; echo hi > a.txt); then echo ok; fi" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): ! (cd /tmp; echo > rel) allows" \
    "! (cd $OUT17077 >/dev/null; echo hi > a.txt)" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): time (cd MAIN); echo > rel allows -- the keyword-prefixed subshell cd does not leak" \
    "time (cd \"$P17077\" >/dev/null); echo hi > b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): for i in 1; do (cd MAIN); done; echo > rel allows -- a loop-body subshell cd does not leak" \
    "for i in 1; do (cd \"$P17077\" >/dev/null); done; echo hi > b.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077): time ( (cd MAIN) ); echo > rel allows -- nested subshells both close" \
    "time ( (cd \"$P17077\" >/dev/null) ); echo hi > b.txt" "$WT_LINKED_DIR"

# 5. A `(` that is NOT in command position is still not an opener: none of
#    these shapes may acquire a push (and with it a deny).
assert_allow "write-confinement (#17077 control): a case pattern group 'case \$x in (a)' is not a subshell opener" \
    "case \$x in (a) echo hi > src/inside.txt ;; esac" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077 control): a '[[ ( .. ) ]]' group is not a subshell opener" \
    "[[ ( -f a || -f b ) ]] && echo hi > src/inside.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077 control): an array assignment 'arr=(..)' is not a subshell opener" \
    "arr=(1 2 3); echo \${arr[0]} > src/inside.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077 control): '(( .. ))' arithmetic behind time is not a subshell opener" \
    "time (( x++ )); echo hi > src/inside.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077 control): a quoted '(' is not an opener" \
    "echo \"time (cd x; y)\" > src/inside.txt" "$WT_LINKED_DIR"
assert_allow "write-confinement (#17077 control): a process substitution '<(..)' is not a subshell opener" \
    "cat <(cd /tmp; echo hi) > src/inside.txt" "$WT_LINKED_DIR"
# A command substitution still open where the `(` sits leaves the segment
# unmodelled: the write after it keeps failing closed on the unknown cwd.
assert_deny "write-confinement (#17077 control): an open command substitution is not a subshell opener -- the unknown-cwd deny is unchanged" \
    'x=$(case $y in a) (cd /tmp; echo hi); esac); echo hi > rel.txt' "$WT_LINKED_DIR"

# --- #16923 x #17077 combined: assignment scope AND cwd restoration in one command.
# The kept assignment resolves a later target after a mid-segment subshell whose
# `cd` into the main checkout must be restored when the subshell closes.
assert_allow_in_worktree "write-confinement (#16923 x #17077): kept assignment resolves after a case-arm subshell cd; cwd restored at the closer" \
    "X=/tmp; case \$y in a) (cd \"$P17077\" >/dev/null; true) ;; esac; cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923 x #17077): a subshell-scoped assignment does not resolve outside it, and the cd inside is still tracked" \
    "case \$y in a) (PWD=/tmp; cd \"$P17077\" >/dev/null; true) ;; esac; cat > \"\$PWD/../../evil.sh\"" "$WT_LINKED_DIR"

# --- #16923 review: a child shell receives its command-prefix assignments, and a
# redirection between two assignment words is not a command word.
assert_allow_in_worktree "write-confinement (#16923 review): 'OUT=<wt file> bash <<EOF' body writes \"\$OUT\" -- the child holds the prefix binding" \
    "OUT=$WT_LINKED_DIR/src/child.txt bash <<'EOF'
cat > \"\$OUT\"
EOF" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923 review): a distinct parent OUT is shadowed by the child's prefix binding inside the body" \
    "OUT=/tmp/parent.txt
OUT=$WT_LINKED_DIR/src/child.txt bash <<'EOF'
cat > \"\$OUT\"
EOF" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923 review): the prefix binding does not outlive the body (no parent OUT: unresolved)" \
    "OUT=$WT_LINKED_DIR/src/x.txt bash <<'EOF'
true
EOF
cat > \"\$OUT\"" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923 review): 'OUT=<wt file> 2>/dev/null mode=local' is assignment-only; OUT stays recorded" \
    "OUT=$WT_LINKED_DIR/src/report.txt 2>/dev/null mode=local
cat > \"\$OUT\"" "$WT_LINKED_DIR"

# An UNQUOTED delimiter: the parent shell expands the body and ignores the
# command's prefix assignment, so the kept OUT is what the write uses.
assert_deny_in_worktree "write-confinement (#16923 review): unquoted <<EOF body resolves the parent's kept OUT, not the prefix binding" \
    "OUT=$WT_REPO_LINKED/.loom
OUT=/tmp bash <<EOF
cat > \"\$OUT/evil.sh\"
EOF" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923 review): unquoted <<-EOF spelling resolves the parent's kept OUT" \
    "OUT=$WT_REPO_LINKED/.loom
OUT=/tmp bash <<-EOF
	cat > \"\$OUT/evil.sh\"
	EOF" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923 review): unquoted <<EOF deny names the resolved <main>/.loom/evil.sh target" \
    "OUT=$WT_REPO_LINKED/.loom
OUT=/tmp bash <<EOF
cat > \"\$OUT/evil.sh\"
EOF" \
    '\.loom/evil\.sh' "$WT_LINKED_DIR"

# --- #16923 review 3: opener redirection, repeated prefix name, delimiter shapes.
# A redirection on the opening command is expanded by the parent: the parent's
# kept OUT (the main checkout) is the target, not the child's prefix binding.
assert_deny_reason_matches "write-confinement (#16923 review 3): a redirection on the heredoc opener resolves the parent's OUT" \
    "OUT=$WT_REPO_LINKED/.loom/parent.txt
OUT=$WT_LINKED_DIR/src/child.txt bash > \"\$OUT\" <<'EOF'
true
EOF" \
    '\.loom/parent\.txt' "$WT_LINKED_DIR"
# A name assigned twice in the prefix: the delimiter restores the ORIGINAL.
assert_deny_reason_matches "write-confinement (#16923 review 3): repeated prefix name restores the parent's original OUT after the delimiter" \
    "OUT=$WT_REPO_LINKED/.loom/original.txt
OUT=$WT_LINKED_DIR/src/first.txt OUT=$WT_LINKED_DIR/src/second.txt bash <<'EOF'
true
EOF
cat > \"\$OUT\"" \
    '\.loom/original\.txt' "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923 review 3): quoted delimiter END-REPORT keeps the child's binding" \
    "OUT=$WT_LINKED_DIR/src/child.txt bash <<'END-REPORT'
cat > \"\$OUT\"
END-REPORT" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923 review 3): quoted numeric delimiter 1 keeps the child's binding" \
    "OUT=$WT_LINKED_DIR/src/child.txt bash <<'1'
cat > \"\$OUT\"
1" "$WT_LINKED_DIR"

# #16923: assignments retained by the calling shell. Keep the target constant
# so each pair differs only in how (or whether) OUT reaches the write.
_write16923='printf ready > "$OUT/build.log"'
_unresolved16923="write target '[$]OUT/build[.]log' is an unexpanded shell variable"
for _decl16923 in 'export OUT' 'readonly OUT' 'builtin export -- OUT' 'declare -x OUT'; do
    assert_allow_in_worktree "write-confinement (#16923): $_decl16923 retains its named prefix" \
        "OUT=/tmp $_decl16923; $_write16923" "$WT_LINKED_DIR"
done
# Review 4: a child shell inherits the readonly attribute, and a new
# interpreter sees only exported bindings.
for _ro16923 in 'readonly OUT=/tmp' 'declare -r OUT=/tmp' 'typeset -r OUT=/tmp'; do
    assert_deny_in_worktree "write-confinement (#16923 review 4): child assignment cannot replace inherited readonly ($_ro16923)" \
        "$_ro16923; ( export OUT=/elsewhere; $_write16923 )" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#16923 review 4 control): a writable parent value is replaced in the child" \
    "OUT=/other; ( export OUT=/tmp; $_write16923 )" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923 review 4): a quoted-heredoc interpreter does not inherit an unexported binding" \
    "OUT=/tmp; bash <<'EOF'
$_write16923
EOF" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923 review 4 control): an exported binding reaches the quoted-heredoc interpreter" \
    "export OUT=/tmp; bash <<'EOF'
$_write16923
EOF" "$WT_LINKED_DIR"
# Standard launch spellings reach the stdin reader with the same environment.
for _launch16923 in '/bin/bash' 'command -p bash -eu' 'command -- bash -eu' 'env bash -eu'; do
    assert_allow_in_worktree "write-confinement (#16923): '$_launch16923' keeps the prefix environment" \
        "OUT=src $_launch16923 <<'END'
$_write16923
END" "$WT_LINKED_DIR"
done
# Export and readonly are shell attributes even when the name has no value.
# The guard receives command text only; none of these fixture writes run.
for _export16923 in 'export OUT' 'declare -x OUT' 'typeset -x OUT'; do
    assert_allow_in_worktree "write-confinement (#16923): $_export16923 before assignment reaches the interpreter" \
        "$_export16923; OUT=src
bash <<'END'
$_write16923
END" "$WT_LINKED_DIR"
done
for _unexport16923 in 'export -n OUT' 'declare +x OUT' 'typeset +x OUT'; do
    assert_deny_reason_matches "write-confinement (#16923): $_unexport16923 removes the name from the interpreter environment" \
        "export OUT=src; $_unexport16923
bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#16923): a subshell exports a parent binding only in its own environment" \
    "OUT=src; ( export OUT )
bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a subshell can export the value it inherited" \
    "OUT=src
(
export OUT
bash <<'END'
$_write16923
END
)" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): removing an export in a subshell preserves the parent export" \
    "export OUT=src; ( export -n OUT )
bash <<'END'
$_write16923
END" "$WT_LINKED_DIR"
for _readonly16923 in 'readonly OUT' 'declare -r OUT' 'typeset -r OUT'; do
    assert_allow_in_worktree "write-confinement (#16923): $_readonly16923 in a subshell leaves the parent writable" \
        "( $_readonly16923 ); OUT=src; $_write16923" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#16923): a heredoc interpreter keeps its readonly declaration local" \
    "bash <<'INPUT'
readonly OUT
INPUT
OUT=src
$_write16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): possible export removal in a sourced body leaves inheritance unresolved" \
    "export OUT=src
source \"\$INPUT\" <<'BODY'
export -n OUT
BODY
bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): unsetting a variable removes its export before reassignment" \
    "export OUT=src; unset -v OUT; OUT=src
bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a fresh local assignment resolves after unset" \
    "export OUT=old; unset OUT; OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): an unquoted sourced body expands before its own assignment" \
    "source /dev/stdin <<END
OUT=src
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a captured eval in a subshell retains the assignment only there" \
    "(
eval \"\$(cat <<'BODY'
OUT=src
BODY
)\"
)
$_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a captured eval in a subshell keeps its inherited local" \
    "(
OUT=src
eval \"\$(cat <<'BODY'
$_write16923
BODY
)\"
)" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): exporting a different name leaves the prefix temporary" \
    "OUT=/tmp export OTHER; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): an unrelated export keeps the known parent value" \
    "OUT=/tmp; OUT=/elsewhere export OTHER; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a dynamic export operand invalidates a conflicting parent value" \
    "OUT=/tmp; OUT=/elsewhere export \"\$name\"; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): conflicting retained values use the normal ambiguous-binding rule" \
    "OUT=/tmp; OUT=/elsewhere export OUT; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a function named export cannot establish the builtin binding" \
    "export() { :; }; OUT=/tmp export OUT; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): the export value operand sets the final binding" \
    "OUT=/unused export OUT=/tmp; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): the export command opens redirects before retaining its prefix" \
    'OUT=/tmp export OUT > "$OUT/build.log"' "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): lastpipe retains a foreground final assignment" \
    "shopt -s lastpipe; : | OUT=/tmp; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): lastpipe uses the option at entry to a final brace group" \
    "shopt -s lastpipe; : | { shopt -u lastpipe; OUT=/tmp; }; $_write16923" "$WT_LINKED_DIR"
for _pipe16923 in 'set -m; : | OUT=/tmp' ': | OUT=/tmp &' ': | OUT=/tmp && : | cat &' \
    'OUT=/tmp | :' 'shopt -u lastpipe; : | OUT=/tmp'; do
    assert_deny_in_worktree "write-confinement (#16923): child pipeline assignment stays in its stage ($_pipe16923)" \
        "shopt -s lastpipe; $_pipe16923
$_write16923" "$WT_LINKED_DIR"
done
assert_deny_in_worktree "write-confinement (#16923): a conditional lastpipe setting cannot establish a binding" \
    "false && shopt -s lastpipe; : | OUT=/tmp; $_write16923" "$WT_LINKED_DIR"
for _stage16923 in 'OUT=other' 'export OUT=other 2>&1' '{ OUT=other; :; }'; do
    assert_deny_reason_matches "write-confinement (#16923): an uncertain final stage can change a known binding ($_stage16923)" \
        "OUT=src; test -d src && shopt -s lastpipe; : | $_stage16923; $_write16923" \
        "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#16923): an uncertain final stage preserves an agreeing binding" \
    "OUT=src; test -d src && shopt -s lastpipe; : | OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): an uncertain final stage leaves independent bindings intact" \
    "OUT=src; test -d src && shopt -s lastpipe; : | OTHER=report; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a background pipeline cannot change its caller even with uncertain lastpipe" \
    "OUT=src; test -d src && shopt -s lastpipe; : | OUT=other &
$_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): stdin duplication retains an assignment" \
    "OUT=/tmp 0<&0; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): assignments on either side of a descriptor duplication persist" \
    "MARK=ready 0<&0 OUT=/tmp; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): child heredoc prefix survives a descriptor split on the opener" \
    "OUT=/tmp 2>&1 bash <<'EOF'
$_write16923
EOF" "$WT_LINKED_DIR"
for _tail16923 in 'true' '| cat' '&'; do
    assert_deny_in_worktree "write-confinement (#16923): the command continues beyond a descriptor duplication ($_tail16923)" \
        "OUT=/tmp 0<&0 $_tail16923
$_write16923" "$WT_LINKED_DIR"
done
# A function call supplies no literal to the caller. Attribute changes can
# also make the spelling in a definition differ from the stored value.
assert_deny_reason_matches "write-confinement (#16923): a function assignment cannot establish the caller path" \
    "prepare() { OUT=report; }; prepare; $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): an uppercase variable assigned in a function stays unresolved" \
    "declare -u OUT; prepare() { OUT=report; }; prepare; $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a function can change a value already known to the caller" \
    "OUT=src; prepare() { unset OUT; }; prepare; $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): defining a function does not run it" \
    "OUT=src; prepare() { OUT=other; }; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a call in a subshell preserves an independent parent binding" \
    "OUT=src; prepare() { unset OUT; }; ( prepare ); $_write16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a function can change attributes before a later assignment" \
    "prepare() { declare -gu OUT; }; prepare; OUT=report; $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a function write cannot assume a nonlocal has its definition-time value" \
    "OUT=report; prepare() { $_write16923; }; declare -u OUT; prepare" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): multiline definition alone leaves the caller binding unresolved" \
    "prepare()
{
OUT=/tmp
}
$_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a lastpipe function result stays unresolved" \
    "prepare() { OUT=/tmp; }; shopt -s lastpipe; : | prepare; $_write16923" "$WT_LINKED_DIR"
for _call16923 in ':' '( prepare )' 'prepare | cat' 'false && prepare' 'unset -f prepare; prepare' 'true && unset -f prepare; prepare'; do
    assert_deny_in_worktree "write-confinement (#16923): function binding does not reach caller ($_call16923)" \
        "prepare() { OUT=/tmp; }; $_call16923; $_write16923" "$WT_LINKED_DIR"
done
assert_deny_in_worktree "write-confinement (#16923): function local stays inside the call" \
    "prepare() { local OUT; OUT=/tmp; }; prepare; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a redefined function uses its current body" \
    "prepare() { OUT=/tmp; }; prepare() { :; }; prepare; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a function name in child input leaves the parent binding unresolved" \
    "prepare() { OUT=/tmp; }; bash <<'EOF'
prepare
EOF
$_write16923" "$WT_LINKED_DIR"

# The child prefix is active only in that child's quoted body.
assert_allow_in_worktree "write-confinement (#16923): nested child inherits the enclosing prefix and receives its own" \
    "MODE=$WT_LINKED_DIR/src bash <<'OUTER'
OUT=$WT_LINKED_DIR/src bash <<'INNER'
$_write16923
printf ready > \"\$MODE/mode.log\"
INNER
OUTER" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): nested children restore same-name prefixes in reverse order" \
    "OUT=$WT_LINKED_DIR/src
OUT=/tmp bash <<'OUTER'
OUT=$WT_LINKED_DIR/src bash <<'INNER'
$_write16923
INNER
$_write16923
OUTER
$_write16923" "$WT_LINKED_DIR"
# These writes name different leaves so the diagnostic identifies the scope
# that owned the binding. All literal destinations are fixture directories.
assert_deny_reason_matches "write-confinement (#16923): a child prefix shadows an enclosing subshell binding" \
    "OUT=src
(
OUT=report
OUT=\$MODE bash <<'END'
printf ready > \"\$OUT/child.log\"
END
printf ready > \"\$OUT/subshell.log\"
)
printf ready > \"\$OUT/parent.log\"" \
    "write target '[$]OUT/child[.]log' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a quoted child and its subshell keep independent bindings" \
    "OUT=src
(
OUT=report
OUT=src bash <<'END'
( OUT=report; printf ready > \"\$OUT/nested.log\" )
printf ready > \"\$OUT/child.log\"
END
printf ready > \"\$OUT/subshell.log\"
)
printf ready > \"\$OUT/parent.log\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a literal child prefix expires at the delimiter inside a subshell" \
    "OUT=src
(
OUT=\$MODE
OUT=report bash <<'END'
printf ready > \"\$OUT/child.log\"
END
printf ready > \"\$OUT/subshell.log\"
)
printf ready > \"\$OUT/parent.log\"" \
    "write target '[$]OUT/subshell[.]log' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): leaving the enclosing subshell restores the original binding" \
    "OUT=\$MODE
(
OUT=src
OUT=report bash <<'END'
printf ready > \"\$OUT/child.log\"
END
printf ready > \"\$OUT/subshell.log\"
)
printf ready > \"\$OUT/parent.log\"" \
    "write target '[$]OUT/parent[.]log' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a child's new variable is unresolved in the parent" \
    "MODE=build bash <<'OUTER'
OUT=/tmp bash <<'INNER'
REPORT=/tmp
$_write16923
INNER
OUTER
printf ready > \"\$REPORT/build.log\"" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an inner prefix ends at the inner delimiter" \
    "MODE=build bash <<'OUTER'
OUT=/tmp bash <<'INNER'
$_write16923
INNER
$_write16923
OUTER" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): adjacent quote fragments form one heredoc delimiter" \
    "OUT=$WT_LINKED_DIR/src bash <<Build'Log'
$_write16923
BuildLog" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): escaped and quoted fragments plus tab stripping" \
    "OUT=$WT_LINKED_DIR/src bash <<-Build\\L\"og\"
	$_write16923
	BuildLog" "$WT_LINKED_DIR"

# A direct simple command can establish a binding on its successful AND
# continuation. A subsequent independent statement can also follow failure.
for _redir16923 in '' ' >/dev/null'; do
    assert_allow_in_worktree "write-confinement (#16923): direct export$_redir16923 on a successful AND list" \
        "test -d src && OUT=src export OUT$_redir16923 && { $_write16923; }" "$WT_LINKED_DIR"
    assert_deny_in_worktree "write-confinement (#16923): export$_redir16923 may have been skipped after the AND list" \
        "test -d src && OUT=src export OUT$_redir16923 && :; $_write16923" "$WT_LINKED_DIR"
done
assert_deny_in_worktree "write-confinement (#16923): a redirected export is uncertain on its failure path" \
    "OUT=src export OUT >/dev/null || $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an OR can skip the assignment before an AND" \
    "test -d src || OUT=src export OUT && $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a skipped scalar is uncertain after the list" \
    "false && OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): an unconditional literal replaces an expired AND binding" \
    "test -d src && OUT=src && :
OUT=src
$_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): an expired literal can differ from its replacement" \
    "test -d missing && OUT=old && :; OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): another guarded assignment cannot replace an expired binding" \
    "test -d src && OUT=src && :; test -d missing && OUT=src; $_write16923" \
    "$_unresolved16923" "$WT_LINKED_DIR"
for _assign16923 in 'OUT=src' 'export OUT=src'; do
    assert_deny_reason_matches "write-confinement (#16923): a conditional value-changing attribute still affects $_assign16923" \
        "test -d src && declare -u OUT && :; $_assign16923; $_write16923" \
        "$_unresolved16923" "$WT_LINKED_DIR"
done

# ADR-0016 excludes path inference from conditional arms, even when a
# literal occurs earlier in the same arm or the assignment checks success.
for _assign16923 in 'OUT=src' 'export OUT=src' 'OUT=src export OUT'; do
    assert_deny_reason_matches "write-confinement (#16923): if arm leaves $_assign16923 unresolved" \
        "if test -d src; then $_assign16923 && $_write16923; fi" "$_unresolved16923" "$WT_LINKED_DIR"
    assert_deny_reason_matches "write-confinement (#16923): case arm leaves $_assign16923 unresolved" \
        "case build in build) $_assign16923
        $_write16923 ;; esac" "$_unresolved16923" "$WT_LINKED_DIR"
done
for _body16923 in \
    "if test -d src; then { export OUT=src; }; $_write16923; fi" \
    "if test -d src; then export OUT=src || exit 1; $_write16923; fi" \
    "if test -f flag; then :; else export OUT=src; fi; $_write16923" \
    "while test -f flag; do OUT=src; $_write16923; done" \
    "test -d src && { export OUT=src; :; $_write16923; }" \
    "case build in build) export OUT=src; case mode in mode) :;; esac; $_write16923;; esac" \
    "case build in build) export OUT=src; esac>/dev/null; $_write16923" \
    "case build in test) export OUT=other;; build) export OUT=src; $_write16923;; esac"; do
    assert_deny_reason_matches "write-confinement (#16923): conditional binding stays unresolved ($_body16923)" \
        "$_body16923" "$_unresolved16923" "$WT_LINKED_DIR"
done
for _case_end16923 in ';;' ';&' ';;&'; do
    assert_deny_in_worktree "write-confinement (#16923): case binding stays uncertain after $_case_end16923" \
        "case build in test) export OUT=src$_case_end16923 build) $_write16923;; esac" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#16923): an independent literal before a case arm still resolves inside it" \
    "OUT=src; case build in build) export MODE=debug; $_write16923;; esac" "$WT_LINKED_DIR"

# At top level, -g selects the existing scalar scope. Value-changing flags
# still need a runtime value.
for _decl16923 in 'declare -g' 'typeset -g' 'declare -gr' 'declare -gx -r'; do
    assert_allow_in_worktree "write-confinement (#16923): $_decl16923 retains a literal scalar" \
        "$_decl16923 OUT=src; $_write16923" "$WT_LINKED_DIR"
done
assert_deny_in_worktree "write-confinement (#16923): a global declaration with a transforming flag stays unresolved" \
    "declare -gl OUT=SRC; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a global declaration in a function cannot establish a local binding" \
    "prepare() { local OUT; { declare -g OUT=src; }; $_write16923; }; prepare" "$WT_LINKED_DIR"

for _decl16923 in 'declare -u' 'typeset -l' 'declare -i' 'declare -n' 'builtin declare -u' 'command typeset -l'; do
    assert_deny_reason_matches "write-confinement (#16923): $_decl16923 changes a later scalar assignment" \
        "$_decl16923 OUT; OUT=report; $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#16923): another variable's attributes preserve the direct literal" \
    "declare -u MODE; OUT=report; $_write16923" "$WT_LINKED_DIR"

# Declaration effects belong to the shell consuming the quoted input.
assert_allow_in_worktree "write-confinement (#16923): quoted Bash input uses its own export" \
    "bash <<'END'
export OUT=src && $_write16923
END" "$WT_LINKED_DIR"
for _launch17007 in \
    'OUT=src bash -eu' \
    'OUT=src bash -s -- job' \
    'OUT=src sh -eu' \
    'OUT=src command bash -eu' \
    'OUT=src bash --noprofile --norc -s' \
    'set -a; OUT=src; set +a; bash' \
    'set -o allexport; OUT=src; set +o allexport; bash' \
    'test -d src && set -a && OUT=src && bash' \
    'OUT=src; test -d src && export OUT && bash' \
    'export OUT; test -d src && OUT=src && bash'; do
    assert_allow_in_worktree "write-confinement (#17007): quoted Bash input gets OUT at launch ($_launch17007)" \
        "$_launch17007 <<'END'
$_write16923
END" "$WT_LINKED_DIR"
done
# The caller supplies local attributes at each invocation, including calls
# made after the definition has already been scanned.
for _decl17007 in local declare typeset; do
    assert_deny_reason_matches "write-confinement (#17007): $_decl17007 cannot fix a directory across calls" \
        "OUT=green; f() { $_decl17007 OUT=src; $_write16923; }; f; shopt -s localvar_inherit; declare -u OUT; f" \
        "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#17007): readonly can be set after the function is defined" \
    "f() { local OUT=src; $_write16923; }; readonly OUT=green; f" "$_unresolved16923" "$WT_LINKED_DIR"

# A heredoc interpreter owns its shell options until the delimiter.
for _change17007 in 'shopt -u lastpipe' 'set -m'; do
    assert_allow_in_worktree "write-confinement (#17007): $_change17007 in a child preserves parent pipeline options" \
        "shopt -s lastpipe; set +m; bash <<'END'
$_change17007
END
: | OUT=src; $_write16923" "$WT_LINKED_DIR"
done
for _launch17007 in 'bash -O lastpipe' 'shopt -s lastpipe; export BASHOPTS; bash'; do
    assert_allow_in_worktree "write-confinement (#17007): $_launch17007 enables the final stage in the child" \
        "$_launch17007 <<'END'
: | OUT=src; $_write16923
END" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#17007): unexported lastpipe is absent in the child" \
    "shopt -s lastpipe; bash <<'END'
: | OUT=src; $_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): dash cannot enable Bash lastpipe" \
    "dash <<'END'
shopt -s lastpipe; : | OUT=src; $_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): a dynamic set flag can change child POSIX mode" \
    "bash --posix <<'END'
set \"\$flag\" posix; OUT=src :; $_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
for _launch17007 in sh 'bash --posix' 'bash -o posix' dash 'set -o posix; export SHELLOPTS; bash'; do
    assert_allow_in_worktree "write-confinement (#17007): $_launch17007 retains a special builtin prefix" \
        "$_launch17007 <<'END'
OUT=src :; $_write16923
END" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#17007): a new Bash does not inherit caller POSIX mode by default" \
    "set -o posix; bash <<'END'
OUT=src :; $_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#17007): nested Bash restores the outer interpreter POSIX mode" \
    "bash --posix <<'OUTER'
bash <<'INNER'
set +o posix
INNER
OUT=src :; $_write16923
OUTER" "$WT_LINKED_DIR"
for _launch17007 in '/usr/bin/env bash -eu' 'env -- bash -eu' 'command -p /usr/bin/env -- /bin/bash -eu'; do
    assert_allow_in_worktree "write-confinement (#17007): $_launch17007 passes the exported directory to stdin Bash" \
        "export OUT=src; $_launch17007 <<'END'
$_write16923
END" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#17007): a quoted env terminator keeps child input visible" \
    "/usr/bin/env '--' bash -eu <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): env -i clears the exported directory" \
    "export OUT=src; /usr/bin/env -i bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"

# A compound command is one operand of the successful AND list.
for _body17007 in "{ printf building; $_write16923; }" "( printf building; $_write16923 )" \
    "{ ( printf building; : ); $_write16923; }" "{ printf building; :; } && { :; $_write16923; }"; do
    assert_allow_in_worktree "write-confinement (#17007): successful assignment reaches $_body17007" \
        "mkdir -p src && OUT=src && $_body17007" "$WT_LINKED_DIR"
done
for _op17007 in ';' '||'; do
    assert_deny_reason_matches "write-confinement (#17007): a group followed by $_op17007 ends the success proof" \
        "test -d src && OUT=src && { :; :; } $_op17007 $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
done

# Interpreter options and named env edits preserve unrelated exported values.
for _launch17007 in 'bash -O globstar' 'bash +O nullglob' 'env LC_ALL=C bash' \
    'env MODE="one | two" bash' 'env MODE="$LANG" bash' \
    'env BUILD_LABEL="job-$BASHPID" /bin/bash' 'env "BUILD_LABEL=job-$BASHPID" bash' \
    'env MODE=pre-"$LANG"-"${TERM}" bash' \
    'env -- LC_ALL=C bash -O globstar' 'env -u MODE bash' 'env --unset=MODE bash' \
    'env LC_ALL=C env MODE=test bash'; do
    assert_allow_in_worktree "write-confinement (#17007): $_launch17007 preserves exported OUT" \
        "export OUT=src; $_launch17007 <<'END'
$_write16923
END" "$WT_LINKED_DIR"
    assert_deny_reason_matches "write-confinement (#17007): $_launch17007 still requires OUT to be exported" \
        "OUT=src; $_launch17007 <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
done
for _launch17007 in 'env OUT=other bash' 'env OUT="$LANG" bash' 'env OUT="job-${BASHPID}" bash' \
    'env -i LC_ALL=C bash' 'env LC_ALL=C env -u OUT bash' \
    'env MODE=job-$BASHPID bash' 'env MODE="job-$@" bash'; do
    assert_deny_reason_matches "write-confinement (#17007): $_launch17007 cannot reuse the earlier OUT" \
        "export OUT=src; $_launch17007 <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#17007): an unrelated env edit keeps a shell command prefix" \
    "OUT=src env LC_ALL=C bash <<'END'
$_write16923
END" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): unsetting OUT removes its prefix and inherited values" \
    "export OUT=src; OUT=src env -u OUT bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): an env override cannot establish the caller variable" \
    "env OUT=src bash <<'END'
:
END
$_write16923" "$_unresolved16923" "$WT_LINKED_DIR"

# Compare startup behavior using a child that only prints. The scan should
# retain OUT while leaving the shell-managed variables unresolved.
_startup17007=$(cd "$WT_LINKED_DIR" &&
    env -i PATH="$PATH" PWD=src SHLVL=7 OUT=src bash <<'END'
printf '%s\n' "$PWD" "$SHLVL" "$OUT"
END
)
TOTAL=$((TOTAL + 1))
if [[ "$_startup17007" == "$WT_LINKED_DIR"$'\n8\nsrc' ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: child Bash initializes PWD and SHLVL and preserves OUT"
else
    FAIL=$((FAIL + 1))
    printf 'Unexpected values at Bash startup:\n%s\n' "$_startup17007"
fi
for _name17007 in PWD SHLVL; do
    assert_deny_reason_matches "write-confinement (#17007): a prefix does not prove child \$$_name17007" \
        "PWD=src SHLVL=7 OUT=src bash <<'END'
printf ready > \"\$$_name17007/build.log\"
END" "write target '[$]$_name17007/build[.]log' is an unexpanded shell variable" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#17007): exporting PWD does not prove the child directory" \
    "export PWD=src; bash <<'END'
printf ready > \"\$PWD/build.log\"
END" "write target '[$]PWD/build[.]log' is an unexpanded shell variable" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#17007): a child still uses an ordinary prefix beside shell-managed names" \
    "PWD=src SHLVL=7 OUT=src bash <<'END'
$_write16923
END" "$WT_LINKED_DIR"

# Startup code can change ordinary exports before a quoted body runs. All
# targets here are worktree-relative; only the proof at launch changes.
for _launch17007 in '( export BASH_ENV=setup ); bash' \
    'BASH_ENV=setup; bash' 'export BASH_ENV=setup; export -n BASH_ENV; bash' \
    'export BASH_ENV=setup; unset BASH_ENV; bash' 'export BASH_ENV=""; bash' \
    'export BASH_ENV=setup; BASH_ENV=; bash' \
    'export BASH_ENV=setup; BASH_ENV="" bash' \
    'export BASH_ENV=setup; env "BASH_ENV=" bash' \
    'export BASH_ENV=setup; env -u BASH_ENV bash'; do
    assert_allow_in_worktree "write-confinement (#17007): $_launch17007 starts without a startup file" \
        "export OUT=src; $_launch17007 <<'END'
$_write16923
END" "$WT_LINKED_DIR"
done
for _launch17007 in 'export BASH_ENV=setup; bash' \
    'BASH_ENV=setup; test -d src && export BASH_ENV; bash' \
    'export BASH_ENV=setup; test -d src && unset BASH_ENV; bash' \
    'BASH_ENV=setup; test -d src && set -a; BASH_ENV=setup; bash' \
    'env BASH_ENV="$startup" bash' 'zsh' 'OUT=reports zsh -s' 'env -i OUT=reports zsh' 'ksh'; do
    assert_deny_reason_matches "write-confinement (#17007): $_launch17007 has unverified startup bindings" \
        "export OUT=src; $_launch17007 <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#17007): the parent expands unquoted zsh input" \
    "OUT=src; zsh <<END
$_write16923
END" "$WT_LINKED_DIR"
BASH_ENV='' assert_allow_in_worktree "write-confinement (#17007): an empty inherited startup filename preserves OUT" \
    "export OUT=src; bash <<'END'
$_write16923
END" "$WT_LINKED_DIR"
BASH_ENV=/dev/null assert_deny_reason_matches "write-confinement (#17007): a nonempty inherited startup filename leaves OUT unresolved" \
    "export OUT=src; bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): startup can set attributes before the first child declaration" \
    "BASH_ENV=setup bash <<'END'
export OUT=src
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
# Both launches initially skip startup. Only the empty entry is exported
# when the first child assigns a filename and invokes the second child.
_nested17007="bash <<'OUTER'
BASH_ENV=setup
bash <<'INNER'
$_write16923
INNER
OUTER"
assert_allow_in_worktree "write-confinement (#17007): env removal also clears the child's export flag" \
    "export OUT=src BASH_ENV=setup; env -u BASH_ENV $_nested17007" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): an empty prefix keeps the child's export flag" \
    "export OUT=src; BASH_ENV= $_nested17007" "$_unresolved16923" "$WT_LINKED_DIR"

# A function local shadows a caller name whose readonly or transform attribute
# can change the stored value; the resolver must not claim the literal.
assert_deny_reason_matches "write-confinement (#17007): a local over a readonly caller name stays unresolved" \
    "readonly OUT=green; f() { local OUT=src; $_write16923; }" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): a local over an uppercase-attribute caller name stays unresolved" \
    "declare -u OUT; f() { local OUT=src; $_write16923; }" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): a conditional export can be skipped before a later launch" \
    "OUT=src; test -d src && export OUT; bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): repeating a literal under allexport can still leave it unexported" \
    "OUT=src; set -a; test -d src && OUT=src; set +a; bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): the caller does not retain allexport from a quoted child" \
    "bash <<'SETUP'
set -a
SETUP
OUT=src
bash <<'END'
$_write16923
END" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#17007): a nested child receives a snapshot of its launch environment" \
    "bash <<'OUTER'
set -a; OUT=src; set +a
bash -eu <<'INNER'
$_write16923
INNER
OUTER" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): the child export expires at the delimiter" \
    "bash <<'END'
export OUT=src
END
$_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a child export leaves the prior parent value available" \
    "OUT=src; bash <<'END'
export OUT=other
END
$_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a child export can replace an inherited value for its own write" \
    "export OUT=$WT_REPO_LINKED; bash <<'END'
export OUT=src && $_write16923
END" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): closing the child restores the parent's exact write target" \
    "export OUT=$WT_REPO_LINKED; bash <<'END'
export OUT=src
END
$_write16923" "write to '$_C17077_MAIN_RE/build\\.log' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): parent expansion of unquoted input precedes the child export" \
    "bash <<END
export OUT=src && $_write16923
END" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a nested quoted child uses its own declaration" \
    "bash <<'OUTER'
bash <<'INNER'
export OUT=src && $_write16923
INNER
OUTER" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a declaration in nested data cannot establish a child binding" \
    "bash <<'OUTER'
cat <<'DATA'
export OUT=src
DATA
$_write16923
OUTER" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): nested data leaves a child declaration intact" \
    "bash <<'OUTER'
export OUT=src
cat <<'DATA'
export OUT=other
DATA
$_write16923
OUTER" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): multiple nested inputs cannot establish an enclosing binding" \
    "bash <<'OUTER'
cat <<'ONE' <<'TWO'
export OUT=src
ONE
data
TWO
$_write16923
OUTER" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a nested delimiter is data even when it spells a declaration" \
    "bash <<'OUTER'
cat <<'export OUT=src'
data
export OUT=src
$_write16923
OUTER" "$WT_LINKED_DIR"

# Quote removal preserves literal path bytes. Expansions still need a runtime value.
for _rhs16923 in src/build=debug "'src/build=debug'" '"src/build=debug"' 'src/build\=debug' \
                 "src'/build='debug" "'src/build#debug'" "'src/build (debug)=1'"; do
    assert_allow_in_worktree "write-confinement (#16923): declaration retains literal $_rhs16923" \
        "export OUT=$_rhs16923; $_write16923" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#16923): the resolved pathname keeps its equals sign" \
    "export OUT='$WT_REPO_LINKED/build=debug'; $_write16923" \
    "write to '$_C17077_MAIN_RE/build=debug/build\\.log' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a double-quoted parameter beside an equals sign is dynamic" \
    "export OUT=\"src/build=\$MODE\"; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an unquoted tilde in a declared value needs shell state" \
    "export OUT=~/build=debug; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): process substitution supplies a runtime pathname" \
    "export OUT=<(printf ok); $_write16923" "$WT_LINKED_DIR"

assert_allow_in_worktree "write-confinement (#16923): a compound array preserves an adjacent scalar" \
    "OUT=src FLAGS=(one two); $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): the lexer resumes after quoted parentheses in an array" \
    "FLAGS=('one )' 'two (') OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a declaration retains the scalar next to a compound array" \
    "declare FLAGS=(one two) OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): copying positional arguments preserves an adjacent scalar" \
    "OUT=src FLAGS=(\"\$@\"); $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): an array of globs preserves the scalar beside it" \
    "FLAGS=(src/*.txt src/file?.log [ab].md mode=debug) OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a declaration preserves the scalar beside a positional array" \
    "declare FLAGS=(\"\${@}\") OUT=src; $_write16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): an assigning expansion leaves a sibling scalar unresolved" \
    "OUT=src FLAGS=(\"\${MODE:=debug}\"); $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): an arithmetic array index leaves a sibling scalar unresolved" \
    "declare OUT=src FLAGS=([index++]=debug); $_write16923" "$_unresolved16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a scalar next to an array append persists along the success path" \
    "test -d src && FLAGS+=(one two) OUT=src && $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a scalar next to an array append is uncertain after its guard" \
    "test -d src && FLAGS+=(one two) OUT=src && :; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): an array assignment makes its own scalar value uncertain" \
    "OUT=src; OUT=(one two); $_write16923" "$WT_LINKED_DIR"

# These assertions need a live linked worktree. A missing cwd can bypass
# confinement and make the allow assertions pass without resolving the path.
test -d "$WT_LINKED_DIR/src"
assert_allow_in_worktree "write-confinement (#16923): a child's attribute declaration leaves the parent's literal" \
    "OUT=src
( declare -u OUT )
$_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a pipeline child's attribute declaration leaves the parent's literal" \
    "OUT=src
declare -u OUT | cat
$_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a background child's attribute declaration leaves the parent's literal" \
    "OUT=src
declare -u OUT &
wait
$_write16923" "$WT_LINKED_DIR"
for _child16923 in '( declare -u OUT )' 'declare -u OUT | cat' 'declare -u OUT &'; do
    assert_allow_in_worktree "write-confinement (#16923): a child declaration can precede the first parent binding ($_child16923)" \
        "$_child16923
OUT=src
$_write16923" "$WT_LINKED_DIR"
done
assert_allow_in_worktree "write-confinement (#16923): an assignment-only command with an array sees its scalar in its own redirection" \
    'OUT=src args=(one two) > "$OUT/array.log"' "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a guarded assignment-only command sees its scalar in its own redirection" \
    'test -d src && OUT=src > "$OUT/and.log"' "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): an unconditional redirected array command retains its scalar" \
    "OUT=src args=(one two) 2>/dev/null; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): both guarded scalars resolve across a descriptor split" \
    'test -d src && OUT=src LOG=src > "$OUT/build.log" 2>&1 > "$LOG/second.log"' "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): a sibling scalar can precede or follow the path scalar" \
    'test -d src && MODE=debug OUT=src > "$OUT/and.log"; test -d src && LOG=src MODE=debug > "$LOG/and.log"' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a guarded command does not retain scalars past the list" \
    'test -d src && OUT=src > "$OUT/and.log"; printf ok > "$OUT/build.log"' \
    "$_unresolved16923" "$WT_LINKED_DIR"
for _decl16923 in 'declare -u' 'declare -i' 'declare -n' 'typeset -l'; do
    assert_deny_reason_matches "write-confinement (#16923): $_decl16923 leaves the scalar uncertain during its own redirection" \
        "$_decl16923 OUT; OUT=src > \"\$OUT/build.log\"" \
        "$_unresolved16923" "$WT_LINKED_DIR"
done
assert_deny_reason_matches "write-confinement (#16923): attributes outlive a guarded declaration for a later own redirection" \
    'test -d src && declare -u OUT && :; test -d src && OUT=src MODE=debug > "$OUT/build.log"' \
    "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): a subshell inherits attribute uncertainty for its own redirection" \
    'declare -u OUT; ( OUT=src > "$OUT/build.log" )' \
    "$_unresolved16923" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16923): conflicting scalars remain uncertain during their own redirection" \
    'test -d src && OUT=src OUT=logs > "$OUT/build.log"' \
    "$_unresolved16923" "$WT_LINKED_DIR"

assert_deny_in_worktree "write-confinement (#16923): a descriptor split and AND cannot establish a function result" \
    "prepare() { OUT=/tmp; }; prepare 2>&1 >/dev/null && $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): a function call opens its own redirects before assigning" \
    'prepare() { OUT=/tmp; }; prepare > "$OUT/build.log" && :' "$WT_LINKED_DIR"

assert_allow_in_worktree "write-confinement (#16923): explicit POSIX mode retains a special builtin prefix" \
    "set -o posix; OUT=$WT_LINKED_DIR/src :; $_write16923" "$WT_LINKED_DIR"
assert_allow_in_worktree "write-confinement (#16923): POSIX export also retains an unrelated prefix" \
    "set -o posix; OUT=$WT_LINKED_DIR/src export MODE; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): command wrapper suppresses POSIX special-builtin persistence" \
    "set -o posix; OUT=/tmp command :; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): disabling POSIX mode makes the prefix temporary" \
    "set -o posix; set +o posix; OUT=/tmp :; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): POSIX mode in a subshell leaves the caller mode unchanged" \
    "( set -o posix ); OUT=/tmp :; $_write16923" "$WT_LINKED_DIR"
assert_deny_in_worktree "write-confinement (#16923): uncertain POSIX mode invalidates a conflicting older binding" \
    "OUT=/tmp; : && set -o posix; OUT=$WT_LINKED_DIR/src :; $_write16923" "$WT_LINKED_DIR"

A17376="$TEST_REPO/17376-a"
B17376="$TEST_REPO/17376-b"
C17376="$TEST_REPO/17376-c"
mkdir "$A17376" "$B17376" "$C17376"
_C17376_MAIN_RE=$(printf '%s' "$WT_REPO_LINKED" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

assert_deny_reason_matches "write-confinement (#17376): x=\$(:; cd B); echo hi > probe.txt denies naming probe.txt" \
    "x=\$(:; cd $B17376); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): x=\$(:; cd B; :); echo hi > probe.txt denies naming probe.txt" \
    "x=\$(:; cd $B17376; :); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): pushd A; x=\$(:; pushd B); popd; echo hi > probe.txt denies naming probe.txt" \
    "pushd $A17376 >/dev/null; x=\$(:; pushd $B17376 >/dev/null); popd >/dev/null; echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): pushd A; x=\$(cd B; pushd C); popd; echo hi > probe.txt denies naming probe.txt" \
    "pushd $A17376 >/dev/null; x=\$(cd $B17376; pushd $C17376 >/dev/null); popd >/dev/null; echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"

assert_deny_reason_matches "write-confinement (#17376 control): x=\$(cd B); echo hi > probe.txt still denies" \
    "x=\$(cd $B17376); echo hi > probe.txt" \
    "probe\\.txt" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376 control): x=\$(cd B && :); echo hi > probe.txt still denies" \
    "x=\$(cd $B17376 && :); echo hi > probe.txt" \
    "probe\\.txt" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376 control): x=\"\$(cd B; :)\"; echo hi > probe.txt still denies" \
    "x=\"\$(cd $B17376; :)\"; echo hi > probe.txt" \
    "probe\\.txt" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376 control): echo \$(cd B; :); echo hi > probe.txt still denies" \
    "echo \$(cd $B17376; :); echo hi > probe.txt" \
    "probe\\.txt" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376 control): x=\`cd B; :\`; echo hi > probe.txt still denies" \
    "x=\`cd $B17376; :\`; echo hi > probe.txt" \
    "probe\\.txt" "$WT_REPO_LINKED"

assert_deny_reason_matches "write-confinement (#17376): backtick interior cd does not move tracked cwd" \
    "x=\`:; cd $B17376\`; echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): backtick interior pushd does not mutate tracked directory stack" \
    "pushd $A17376 >/dev/null; x=\`:; pushd $B17376 >/dev/null\`; popd >/dev/null; echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): popd inside \$(...) does not pop parent directory stack" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; x=\$(:; popd >/dev/null); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17376): popd inside backticks does not pop parent directory stack" \
    "pushd \"$WT_REPO_LINKED\" >/dev/null; x=\`:; popd >/dev/null\`; echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17376): echo \$(:; cd B); echo hi > probe.txt denies" \
    "echo \$(:; cd $B17376); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): case inside \$(...) does not close substitution early" \
    "x=\$(case \$y in a) :; cd $B17376 ;; esac); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): parameter expansion with ')' inside \$(...) does not close substitution early" \
    "x=\$(echo \${foo:-a)b}; cd $B17376); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): nested \$(...) interior cd does not move tracked cwd" \
    "x=\$(echo \$(:; cd $B17376); cd $C17376); echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"
assert_deny_reason_matches "write-confinement (#17376): multi-line \$(...) interior cd does not move tracked cwd" \
    "x=\$(
cd $B17376
)
echo hi > probe.txt" \
    "write to '$_C17376_MAIN_RE/probe\\.txt' resolves to the main repository checkout" "$WT_REPO_LINKED"

assert_allow "write-confinement (#17376 control): cd after closed \$(...) still tracks" \
    "x=\$(:; echo hi); cd $B17376 && echo hi > probe.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#17376 control): cd after closed backticks still tracks" \
    "x=\`:; echo hi\`; cd $B17376 && echo hi > probe.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#17376 control): cd after closed \$((...)) still tracks" \
    "x=\$(( 1 + 2 )); cd $B17376 && echo hi > probe.txt" "$WT_REPO_LINKED"
assert_allow "write-confinement (#17376 control): interior cd to MAIN inside \$(...) does not leak into worktree write" \
    "x=\$(:; cd \"$WT_REPO_LINKED\"); echo hi > src/inside.txt" "$WT_LINKED_DIR"

rm -rf "$OUT17077"
# Literal ACK bytes must reach the scan unchanged, including after a child
# heredoc (#16890). The ACK bytes and trailing dots form a literal directory
# name, keeping the target inside the worktree.
ACKNAME=$'\006'1$'\006'..
assert_allow "write-confinement (#16890): literal ACK-digit-ACK filename bytes are kept with no heredoc (control)" \
    "echo hi > \"$WT_LINKED_DIR/${ACKNAME}/../evil.sh\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): literal ACK-digit-ACK filename bytes are kept after an unrelated child heredoc" \
    "bash <<'EOF'
echo child
EOF
echo hi > \"$WT_LINKED_DIR/${ACKNAME}/../evil.sh\"" "$WT_LINKED_DIR"

# A single literal ACK byte must also reach the deny reason unchanged when
# there is no heredoc or the child heredoc body is empty.
ACKB=$'\006'
assert_deny_reason_matches "write-confinement (#16890): literal ACK byte is kept exactly with no heredoc (reason names the exact bytes)" \
    "echo hi > \"$WT_REPO_LINKED/a${ACKB}b.sh\"" "a${ACKB}b\\.sh'" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16890): literal ACK byte is kept exactly after an EMPTY child heredoc" \
    "bash <<'EOF'
EOF
echo hi > \"$WT_REPO_LINKED/a${ACKB}b.sh\"" "a${ACKB}b\\.sh'" "$WT_LINKED_DIR"
# A descriptor duplication that restores the heredoc stream, and a producer
# whose stdout is redirected, both make ownership uncertain.
#     Outer X is inside the worktree; the body (which bash DOES run in the
#     current shell) rebinds it to the main checkout -- the write must deny.
assert_deny "write-confinement (#16890): 'source /dev/stdin <<EOF 3<&0 0<&3' keeps the body's rebinding of \$X (dup restores stdin)" \
    "X=$WT_LINKED_DIR/src
source /dev/stdin <<EOF 3<&0 0<&3
X=$WT_REPO_LINKED
EOF
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"
# Outer X is the main checkout; the capture's stdout is discarded so eval runs
# nothing and X is unchanged -- the write must deny, not resolve to the body's value.
assert_deny "write-confinement (#16890): 'eval \"\$(cat <<EOF >/dev/null ...)\"' discards the body, so \$X keeps the outer value" \
    "X=$WT_REPO_LINKED
eval \"\$(cat <<EOF >/dev/null
X=$WT_LINKED_DIR/src
EOF
)\"
cat > \"\$X/y.txt\"" "$WT_LINKED_DIR"

# Scope metadata must leave the target bytes identical in both spellings.
assert_deny_reason_matches "write-confinement (#16890): a heredoc body names the exact report target" \
    "bash <<'EOF'
echo sample > $WT_REPO_LINKED/report.txt
EOF" "/report\\.txt'" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16890): the continued spelling names the same report target" \
    "bash <<'EOF'
echo sample > $WT_REPO_LINKED/repor\\
t.txt
EOF" "/report\\.txt'" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a continued worktree path still resolves inside the worktree" \
    "bash <<'EOF'
echo sample > $WT_REPO_LINKED/.loom/worktrees/iss\\
ue-1/src/report.txt
EOF" "$WT_LINKED_DIR"

# These commands are only scanned. REPORT_FILE starts unbound, so it can
# resolve the later target only when the body contributes a caller binding.
assert_allow "write-confinement (#16890): captured stdout supplies the eval body" \
    "eval \"\$(cat <<'EOF'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
EOF
)\"
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): stdout redirected before the heredoc does not supply the eval body" \
    "eval \"\$(cat >/dev/null <<'EOF'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
EOF
)\"
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): stdout redirected after the heredoc does not supply the eval body" \
    "eval \"\$(cat <<'EOF' >/dev/null
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
EOF
)\"
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): the source builtin binds the caller variable" \
    "builtin source /dev/stdin <<'EOF'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
EOF
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"

# A tab-indented delimiter is an ordinary body line for << and a
# terminator for <<-. The plain bodies use true as a harmless command.
assert_allow "write-confinement (#16890): a tab-indented lookalike stays in a plain child heredoc" \
    "REPORT_FILE=$WT_LINKED_DIR/src/report.txt
bash <<'true'
${_T16890}true
REPORT_FILE=$WT_LINKED_DIR/src/child-report.txt
true
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a plain nested heredoc ends at the unindented delimiter" \
    "source /dev/stdin <<'OUTER'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
bash <<'true'
${_T16890}true
REPORT_FILE=$WT_LINKED_DIR/src/child-report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a nested <<- heredoc ends at its tab-indented delimiter" \
    "source /dev/stdin <<'OUTER'
bash <<-'INNER'
${_T16890}REPORT_FILE=$WT_LINKED_DIR/src/child-report.txt
${_T16890}INNER
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"

assert_allow "write-confinement (#16890): single-quoted text in a sourced body cannot open a nested heredoc" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' '<<true'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): double-quoted text in a sourced body cannot open a nested heredoc" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' \"\$REPORT_LABEL <<true\"
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a multiline single-quoted word keeps its heredoc lookalike literal" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' 'first line
<<true
last line'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a multiline double-quoted word keeps its heredoc lookalike literal" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' \"first line
<<true
last line\"
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): an escaped apostrophe keeps a multiline ANSI-C quote open" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' \$'it\\'s the first line
<<true
last line'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16890): a real child heredoc after a multiline quote still isolates its bindings" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' 'first line
last line'; bash <<'INNER'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
INNER
OUTER
echo sample > \"\$REPORT_FILE\"" 'unexpanded shell variable' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): escaped angle brackets in a sourced body cannot open a nested heredoc" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' \\<\\<true
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a comment in a sourced body cannot open a nested heredoc" \
    "source /dev/stdin <<'OUTER'
: # ; <<true
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): arithmetic shifts in a sourced body cannot open a nested heredoc" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' \"\$((1 << true))\"
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
true
OUTER
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"

assert_deny "write-confinement (#16890): a path to an executable named source does not bind the caller variable" \
    "./source /dev/stdin <<'EOF'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
EOF
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): a path to an executable named builtin does not invoke the source builtin" \
    "./builtin source /dev/stdin <<'EOF'
REPORT_FILE=$WT_LINKED_DIR/src/report.txt
EOF
echo sample > \"\$REPORT_FILE\"" "$WT_LINKED_DIR"

# Review follow-ups at bd5f41980.
assert_allow "write-confinement (#16890): printed multiline text containing 'bash <<EOF' is not a heredoc scope at the top level" \
    "printf '%s\n' 'usage:
bash <<EOF
more'
REPORT=$WT_LINKED_DIR/src/report.txt
cat <<EOF
x
EOF
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a longer quoted example keeps top-level heredoc scope unchanged" \
    "printf '%s\n' 'usage:
one example follows
bash <<EOF
more'
REPORT=$WT_LINKED_DIR/src/report.txt
cat <<EOF
x
EOF
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a longer quoted example keeps nested heredoc scope unchanged" \
    "source /dev/stdin <<'OUTER'
printf '%s\n' 'usage:
one example follows
bash <<EOF
more'
REPORT=$WT_LINKED_DIR/src/report.txt
cat <<EOF
x
EOF
OUTER
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a heredoc redirected onto a brace group that sources stdin binds the caller" \
    "{ printf '%s\n' loading; source /dev/stdin; } <<'BODY'
REPORT=$WT_LINKED_DIR/src/report.txt
BODY
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16890): a brace group reading a header before source cannot bind the header as shell code" \
    "{ IFS= read -r header; source /dev/stdin; } <<'BODY'
COLOR=$WT_LINKED_DIR/src/color.txt
STATUS=$WT_LINKED_DIR/src/loaded.txt
BODY
echo sample > \"\$COLOR\"" 'unexpanded shell variable' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#16890): uncertain brace-group input invalidates an earlier binding the sourced remainder may change" \
    "STATUS=$WT_LINKED_DIR/src/previous.txt
{ IFS= read -r header; source /dev/stdin; } <<'BODY'
COLOR=$WT_LINKED_DIR/src/color.txt
STATUS=$WT_LINKED_DIR/src/loaded.txt
BODY
echo sample > \"\$STATUS\"" 'unexpanded shell variable' "$WT_LINKED_DIR"
assert_deny_reason_matches "write-confinement (#17007): a possibly sourced declaration can affect the first assignment to a name" \
    "{ IFS= read -r header; source /dev/stdin; } <<'BODY'
metadata
declare -u COLOR
BODY
COLOR=src
printf sample > \"\$COLOR/color.log\"" 'unexpanded shell variable' "$WT_LINKED_DIR"
assert_deny "write-confinement (#16890): a brace group running a child shell on stdin does not bind the caller" \
    "{ bash; } <<'BODY'
REPORT=$WT_LINKED_DIR/src/report.txt
BODY
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a quoted '--' before source's stdin file is still the option terminator" \
    "source '--' /dev/stdin <<'BODY'
REPORT=$WT_LINKED_DIR/src/report.txt
BODY
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16890): a quoted '--' after eval is still the option terminator" \
    "eval '--' \"\$(cat <<'BODY'
REPORT=$WT_LINKED_DIR/src/report.txt
BODY
)\"
echo sample > \"\$REPORT\"" "$WT_LINKED_DIR"

# Directory-stack joins keep each working directory paired with its stack, and
# prospective directories are retained when confinement follows from an
# existing ancestor (including a build directory created in the same command).
mkdir -p "$WT_LINKED_DIR/src"
assert_allow "write-confinement (#16962): failed-push handler then popd returns to the starting directory" \
    "dirs -c; pushd ./src || pwd; popd; mkdir -p ." "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): unchecked pushd then popd round trip keeps the starting directory" \
    "git status --short; pushd ./src; popd; mkdir -p ." "$WT_LINKED_DIR"
assert_write_cwds "write-confinement (#16962): a stack-only pop drops the saved entry in each history" \
    'dirs -c; pushd ./src || pwd; popd -n; popd; mkdir -p artifacts' \
    "$WT_LINKED_DIR" artifacts "$WT_LINKED_DIR" "$WT_LINKED_DIR/./src"
assert_allow "write-confinement (#16962): a stack-only pop in a subshell preserves the parent histories" \
    'dirs -c; pushd ./src || pwd; (popd -n); popd; mkdir -p .' "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): first-run build directory created then pushd allows a child write" \
    "mkdir -p new-build; pushd ./new-build; mkdir -p generated" "$WT_LINKED_DIR"
assert_allow "write-confinement (#16962): a build directory may have multiple missing components" \
    'mkdir -p first-run/build; pushd ./first-run/build; mkdir -p generated' "$WT_LINKED_DIR"
ln -s src "$WT_LINKED_DIR/src-link-16962"
ln -s absent-16962 "$WT_LINKED_DIR/dangling-16962"
for candidate in .loom-managed .loom-managed/child src-link-16962 src-link-16962/child dangling-16962 dangling-16962/child; do
    assert_deny_reason_matches "write-confinement (#16962): $candidate cannot establish a prospective cwd" \
        "git status --short; pushd ./$candidate; mkdir -p ." 'Unknown working directories' "$WT_LINKED_DIR"
done
mkdir "$WT_LINKED_DIR/search-only-16962"
chmod 100 "$WT_LINKED_DIR/search-only-16962"
if [[ ! -r "$WT_LINKED_DIR/search-only-16962" ]]; then
    assert_deny_reason_matches "write-confinement (#16962): an unreadable listing cannot prove a missing suffix" \
        'git status --short; pushd ./search-only-16962/child; mkdir -p .' 'Unknown working directories' "$WT_LINKED_DIR"
fi
chmod 700 "$WT_LINKED_DIR/search-only-16962"
assert_allow "write-confinement (#16962): pushd .. from an existing child keeps both candidates known" \
    "cd ./src || exit; git status --short; pushd ..; mkdir -p ." "$WT_LINKED_DIR"
assert_deny "write-confinement (#16962): the same round trip from the main checkout still denies" \
    "dirs -c; pushd ./src || pwd; popd; mkdir -p ." "$WT_REPO_LINKED"

rm -rf "$HOME_FIXTURE_OUTSIDE"
rm -rf "$WT_REPO" "$WT_REPO_NOWT" "$WT_REPO_OFF" "$WT_REPO_LINKED"

echo ""

# =========================================================================

print_summary
