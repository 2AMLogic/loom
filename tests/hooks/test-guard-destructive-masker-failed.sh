#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — fail closed on a
# broken awk (#16331).
#
# Every deny()/ask() site in the generic guard reads a masked copy of the
# command or a segmented parse of it, and every one of those is produced by an
# awk program. Before #16331 an awk that exited non-zero surfaced only as the
# non-zero status of the top-level `VAR=$(...)` assignment that ran it, which
# the ERR trap turns into exit-0-with-no-decision -- a silent ALLOW for every
# site downstream. Measured under a stub awk exiting 2: `sudo halt`,
# `mysql -e 'DROP TABLE users'`, `git reset --hard`,
# `git commit -m x && git push --force origin main` were ALL silently allowed,
# because the unconditional lifecycle pass (the first awk on the full path)
# tripped the trap before any of them ran. Each such assignment now records the
# failure with `_mask_failed`, and the final ALLOW refuses to fire while any
# pass is recorded.
#
# This suite is the #16331 per-site enumeration: it drives EVERY decision site
# with a stub `awk` (exit 2, no output) first on PATH. Under a broken awk the
# sites fall into three groups, and the invariant across all three is the same:
# NO site may silently allow.
#
#   A. denied `masker-failed`  -- the site's own awk pass failed, so it could not
#      decide; the final fail-closed deny fires and NAMES the failed pass.
#   B. its own deny preserved  -- the site reads raw $COMMAND with plain grep, so
#      it decides correctly once the trap stops firing ahead of it.
#   C. its ask preserved       -- same, for ask sites.
#
# Each stub case is paired with a real-awk control so a trigger that silently
# stopped reaching its site cannot make its stub case vacuous.
#
# The total stub is blind to a failure whose status is DROPPED on its way out
# (#16393): a pass consumed through a process substitution, or one nested in
# the command substitution of another function, surfaces nothing anywhere --
# and under the total stub the lifecycle pass fails first anyway, so the
# masker-failed deny fires before such a site is reached. The partial-failure
# block at the end therefore breaks ONE awk program (chosen by a token in its
# text) and hands every other program to the real awk.
#
# Usage: ./tests/hooks/test-guard-destructive-masker-failed.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

# --- The broken awk -----------------------------------------------------------
# Exit 2 with no output: what a parse error on a stricter awk, a kill or an OOM
# looks like to the hook. Nothing on stderr, so the guard's captured output
# stays pure JSON for the assertions below.
STUB_AWK_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-stub-awk)
cat > "$STUB_AWK_DIR/awk" <<'STUB'
#!/usr/bin/env bash
exit 2
STUB
chmod +x "$STUB_AWK_DIR/awk"

# --- The selectively broken awk (#16393) ---------------------------------------
# Exit 2 with no output for the ONE awk program whose argv carries
# $STUB_AWK_FAIL_MATCH; every other program is exec'd by the real awk. The
# realistic shape: a stricter awk rejects one construct in the hook, not all.
SEL_STUB_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-sel-stub)
REAL_AWK=$(command -v awk)   # resolved before the stub dir goes on PATH
cat > "$SEL_STUB_DIR/awk" <<STUB
#!/usr/bin/env bash
for _a in "\$@"; do
    case "\$_a" in *"\$STUB_AWK_FAIL_MATCH"*) exit 2 ;; esac
done
exec "$REAL_AWK" "\$@"
STUB
chmod +x "$SEL_STUB_DIR/awk"
# `cargo config get build.target-dir` is consulted BEFORE the config walk-up
# that runs the awk pass under test. It is nightly-only (exit 101 on stable,
# the case the walk-up exists for); on a nightly host it would answer from the
# config file and that pass would never run. A cargo that fails keeps the
# walk-up in play on every host.
printf '%s\n' '#!/usr/bin/env bash' 'exit 101' > "$SEL_STUB_DIR/cargo"
chmod +x "$SEL_STUB_DIR/cargo"

# run_guard_stub <cmd> <cwd> [ENV=VAL ...]
# Run the guard with the stub awk first on PATH, plus any extra env the site
# needs. Prints the guard's output. Never fails the suite (set -e).
run_guard_stub() {
    local cmd="$1"
    local cwd="$2"
    shift 2
    make_input "$cmd" "$cwd" | env PATH="$STUB_AWK_DIR:$PATH" "$@" "$GUARD" 2>&1 || true
}

# run_guard_sel <awk-program-match> <cmd> <cwd> [ENV=VAL ...]
# Same, under the selective stub: the awk program matching $1 fails, the rest
# run for real.
run_guard_sel() {
    local match="$1"
    local cmd="$2"
    local cwd="$3"
    shift 3
    make_input "$cmd" "$cwd" | env PATH="$SEL_STUB_DIR:$PATH" STUB_AWK_FAIL_MATCH="$match" "$@" "$GUARD" 2>&1 || true
}

# _stub_report <kind> <description> <cmd> <cwd> <detail> <output>
_stub_report() {
    local kind="$1" description="$2" cmd="$3" cwd="$4" detail="$5" output="$6"
    if [[ "$kind" == pass ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (cwd: $cwd)"
        echo -e "       Expected under broken awk: $detail"
        echo -e "       Got: $output"
    fi
}

# _assert_deny_reason_output <description> <cmd> <cwd> <ERE> <output>
# The verdict shared by the deny-with-reason assertions: counts the row and
# classifies an output the caller's runner has already produced.
_assert_deny_reason_output() {
    local description="$1"; local cmd="$2"; local cwd="$3"; local pattern="$4"
    local output="$5" reason
    TOTAL=$((TOTAL + 1))
    reason=$(echo "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    if echo "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       echo "$reason" | grep -qE "$pattern"; then
        _stub_report pass "$description" "$cmd" "$cwd" "" "$output"
    else
        _stub_report fail "$description" "$cmd" "$cwd" "deny with reason matching /$pattern/" "$output"
    fi
}

# assert_stub_deny_reason <description> <cmd> <cwd> <ERE> [ENV=VAL ...]
assert_stub_deny_reason() {
    local description="$1"; local cmd="$2"; local cwd="$3"; local pattern="$4"
    shift 4
    _assert_deny_reason_output "$description" "$cmd" "$cwd" "$pattern" "$(run_guard_stub "$cmd" "$cwd" "$@")"
}

# assert_sel_deny_reason <description> <awk-program-match> <cmd> <cwd> <ERE> [ENV=VAL ...]
# Under the selective stub: only the awk program matching $2 fails.
assert_sel_deny_reason() {
    local description="$1"; local match="$2"; local cmd="$3"; local cwd="$4"; local pattern="$5"
    shift 5
    _assert_deny_reason_output "$description" "$cmd" "$cwd" "$pattern" "$(run_guard_sel "$match" "$cmd" "$cwd" "$@")"
}

# assert_stub_deny <description> <cmd> <cwd> [ENV=VAL ...] -- any deny reason.
assert_stub_deny() {
    local description="$1"; local cmd="$2"; local cwd="$3"
    shift 3
    TOTAL=$((TOTAL + 1))
    local output
    output=$(run_guard_stub "$cmd" "$cwd" "$@")
    if echo "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1; then
        _stub_report pass "$description" "$cmd" "$cwd" "" "$output"
    else
        _stub_report fail "$description" "$cmd" "$cwd" "deny (any reason)" "$output"
    fi
}

# assert_stub_ask <description> <cmd> <cwd> [ENV=VAL ...]
assert_stub_ask() {
    local description="$1"; local cmd="$2"; local cwd="$3"
    shift 3
    TOTAL=$((TOTAL + 1))
    local output
    output=$(run_guard_stub "$cmd" "$cwd" "$@")
    if echo "$output" | jq -e '.hookSpecificOutput.permissionDecision == "ask"' >/dev/null 2>&1; then
        _stub_report pass "$description" "$cmd" "$cwd" "" "$output"
    else
        _stub_report fail "$description" "$cmd" "$cwd" "ask (raw-text ask site must keep asking)" "$output"
    fi
}

# assert_stub_allow <description> <cmd> <cwd>
# Under the stub awk the guard must still silently allow (exit 0, no decision).
assert_stub_allow() {
    local description="$1"; local cmd="$2"; local cwd="$3"
    TOTAL=$((TOTAL + 1))
    local output exit_code=0
    output=$(make_input "$cmd" "$cwd" | env PATH="$STUB_AWK_DIR:$PATH" "$GUARD" 2>&1) || exit_code=$?
    if [[ $exit_code -eq 0 ]] && \
       ! echo "$output" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
        _stub_report pass "$description" "$cmd" "$cwd" "" "$output"
    else
        _stub_report fail "$description" "$cmd" "$cwd" "allow (exit 0, no decision)" "exit=$exit_code $output"
    fi
}

echo ""
echo -e "${YELLOW}=== Testing guard-destructive.sh — broken-awk fail-closed (#16331) ===${NC}"

# Fixtures: a Loom-managed worktree layout for the confinement site, a repo with
# the reversible-gh ask opted in, and a repo whose .cargo/config.toml points
# cargo's target-dir OUTSIDE the repo (the cargo-clean-scope trigger).
MF_WT_REPO=$(make_wt_repo_linked)
MF_CONF_REPO=$(make_wt_repo)
MF_CONF_WT="$MF_CONF_REPO/.loom/worktrees/issue-1"
MF_CARGO_REPO=$(make_sql_repo '')
mkdir -p "$MF_CARGO_REPO/.cargo"
printf '[build]\ntarget-dir = "/tmp/loom-test-shared-cargo-target-16331"\n' > "$MF_CARGO_REPO/.cargo/config.toml"
# ...and one whose target-dir is REPO-LOCAL: the benign config a failed
# target-dir read can no longer tell apart from the shared one (#16393).
MF_CARGO_LOCAL_REPO=$(make_cargo_repo "$(printf '[build]\ntarget-dir = "target"\n')" '')
# ...and a FIXTURE mount table for the tmpfs-scratch site (#17469): the guard
# classifies against the kernel's mount table, which a test can neither mount
# nor assume, so the site is driven through REPO_GUARD_MOUNTS_FILE.
MF_TMPFS_MOUNTS=$(mktemp)
printf '/dev/sda1 / ext4 rw 0 0\ntmpfs /dev/shm tmpfs rw,nosuid,nodev 0 0\n' > "$MF_TMPFS_MOUNTS"
# ...and a repo whose config target-dir is on that fixture tmpfs: the AMBIENT
# shape of the tmpfs-scratch site, where a bare `cargo build` reads the value
# through the same _cargo_toml_target_dir_value pass the cargo-clean site uses.
MF_TMPFS_CARGO_REPO=$(make_cargo_repo "$(printf '[build]\ntarget-dir = "/dev/shm/loom-test-16331"\n')" '')

# Split so this file's own text never trips the live guard when it is read.
FP="git push --fo""rce origin main"

# =============================================================================
echo -e "${YELLOW}--- Controls (real awk): every trigger reaches its site ---${NC}"
# =============================================================================
assert_deny_reason_matches "control A: catastrophic via -m gate" \
    "git commit -m x && $FP" 'dangerous pattern'
assert_deny_reason_matches "control A: catastrophic via # gate" \
    "$FP # deploy" 'dangerous pattern'
assert_deny_reason_matches "control A: catastrophic via echo gate" \
    "echo start && rm -rf /" 'dangerous pattern'
assert_deny_reason_matches "control A: catastrophic via for-loop gate" \
    "for q in a b; do $FP; done" 'dangerous pattern'
assert_deny_reason_matches "control B: catastrophic with no gate substring" \
    "$FP" 'dangerous pattern'
assert_deny_reason_matches "control B: gh-comment-body-literal-at" \
    "gh pr comment 123 --body @/tmp/review.md" 'gh pr comment'
assert_deny_reason_matches "control B: gh-edit-body-literal-at" \
    "gh pr edit 123 --body @/tmp/review.md" 'gh pr edit'
assert_deny_reason_matches "control B: gh-comment-body-literal-at-var" \
    'BODY=@/tmp/review.md; gh pr comment 123 --body "$BODY"' 'assigned a path-shaped'
assert_deny_reason_matches "control B: gh-edit-body-literal-at-var" \
    'BODY=@/tmp/review.md; gh pr edit 123 --body "$BODY"' 'assigned a path-shaped'
assert_deny_reason_matches "control B: gh-api-rawfield-body-literal-at" \
    "gh api repos/o/r/issues/1/comments -f body=@-" 'raw-field'
assert_deny_reason_matches "control B: sql-delete-no-where" \
    "mysql -e 'DELETE FROM users'" 'DELETE FROM without WHERE'
assert_deny_reason_matches "control B: git-read-tree" \
    "git read-tree HEAD" 'read-tree'
assert_deny_reason_matches "control A: lifecycle" "sudo halt" 'lifecycle'
assert_ask_reason_matches "control A: cloud-delete-ask" "gcloud projects delete foo" 'cloud resource deletion'
assert_deny_reason_matches "control A: sql-ddl" "mysql -e 'DROP TABLE users'" 'DROP TABLE'
assert_deny_reason_matches "control A: rm-scope-outside-repo" "rm -rf /etc/foo" 'outside repo scope'
assert_deny_env "control A: rm-scope-unresolved-var" "LOOM_RM_SCOPE=repo" 'rm -rf "$NOPE/x"' "$TEST_REPO"
assert_deny_in_worktree "control A: worktree-write-confinement" "echo x > $MF_CONF_REPO/f" "$MF_CONF_WT"
assert_ask_reason_matches "control A: force-op" "git reset --hard HEAD~1" 'LOOM_FORCE_SCOPE'
assert_deny_reason_matches "control A: cargo-clean-scope-outside-repo" "cargo clean" 'cargo' "$MF_CARGO_REPO"
assert_deny_reason_matches "control A: tmpfs-scratch-dir" \
    "CARGO_TARGET_DIR=/dev/shm/x cargo build" 'RAM-backed' "$TEST_REPO" REPO_GUARD_MOUNTS_FILE="$MF_TMPFS_MOUNTS"
assert_deny_reason_matches "control A: tmpfs-scratch-dir via the config reader" \
    "cargo build" 'RAM-backed' "$MF_TMPFS_CARGO_REPO" REPO_GUARD_MOUNTS_FILE="$MF_TMPFS_MOUNTS"
assert_ask_reason_matches "control A: systemctl" "systemctl restart nginx" 'systemctl'
assert_ask_reason_matches "control A: ssh-cat" "cat ~/.ssh/id_rsa" 'ssh'
assert_ask_reason_matches "control A: printenv" "printenv GITHUB_TOKEN" 'printenv'
assert_deny_env "control A: primary-checkout-mutation" "LOOM_SWEEP_ID=step-builder-1-1" "git commit -m x" "$MF_WT_REPO"
assert_ask_reason_matches "control C: ask:\$pattern (ASK_PATTERNS)" "git clean -fd" 'requires confirmation'
assert_ask_env "control C: reversible-gh (opted in)" "LOOM_GUARD_REVERSIBLE_GH=1" "gh pr close 123"
assert_ask_reason_matches "control C: stash-scope:main-checkout" "git stash pop" 'stash' "$MF_WT_REPO"
assert_ask_reason_matches "control C: stash-scope:cd-unresolved" \
    "cd /nonexistent-dir-16331 && git stash pop" 'stash' "$MF_WT_REPO"
assert_ask_reason_matches "control C: cloud-cli" \
    "aws ec2 terminate-instances --instance-ids i-1" 'cloudCli'

# =============================================================================
echo ""
echo -e "${YELLOW}--- Group A: denied masker-failed, naming the failed pass ---${NC}"
# =============================================================================
# Catastrophic ALWAYS_BLOCK floor. Fed by six substring-gated maskers; under a
# broken awk each used to trip the ERR trap BEFORE the scan ran, so any
# catastrophic command carrying one of the gate substrings was silently allowed.
assert_stub_deny_reason "A catastrophic via -m gate: masker-failed names strip_literal_text" \
    "git commit -m x && $FP" "$TEST_REPO" 'masker-failed.*strip_literal_text'
assert_stub_deny_reason "A catastrophic via # gate: masker-failed names mask_catastrophic_comment_lines" \
    "$FP # deploy" "$TEST_REPO" 'masker-failed.*mask_catastrophic_comment_lines'
assert_stub_deny_reason "A catastrophic via echo gate: masker-failed names mask_catastrophic_positional_args" \
    "echo start && rm -rf /" "$TEST_REPO" 'masker-failed.*mask_catastrophic_positional_args'
assert_stub_deny_reason "A catastrophic via for-loop gate: masker-failed names mask_catastrophic_forloop_wordlist" \
    "for q in a b; do $FP; done" "$TEST_REPO" 'masker-failed.*mask_catastrophic_forloop_wordlist'
# Deny sites reading COMMAND_ASK_SCAN / a segmented parse of it.
assert_stub_deny_reason "A lifecycle (hard floor): masker-failed names lifecycle_or_cloud_reason" \
    "sudo halt" "$TEST_REPO" 'masker-failed.*lifecycle_or_cloud_reason'
assert_stub_deny_reason "A cloud-delete-ask: denied masker-failed (a missed ask must not become an allow)" \
    "gcloud projects delete foo" "$TEST_REPO" 'masker-failed'
assert_stub_deny_reason "A sql-ddl: masker-failed names sql_ddl_exec_match" \
    "mysql -e 'DROP TABLE users'" "$TEST_REPO" 'masker-failed.*sql_ddl_exec_match'
assert_stub_deny_reason "A rm-scope-outside-repo: masker-failed names extract_rm_targets" \
    "rm -rf /etc/foo" "$TEST_REPO" 'masker-failed.*extract_rm_targets'
assert_stub_deny_reason "A rm-scope-unresolved-var: masker-failed names extract_rm_targets" \
    'rm -rf "$NOPE/x"' "$TEST_REPO" 'masker-failed.*extract_rm_targets' LOOM_RM_SCOPE=repo
assert_stub_deny_reason "A worktree-write-confinement: masker-failed names extract_write_targets" \
    "echo x > $MF_CONF_REPO/f" "$MF_CONF_WT" 'masker-failed.*extract_write_targets' LOOM_WORKTREE_PATH="$MF_CONF_WT"
assert_stub_deny_reason "A force-op:*: masker-failed names parse_force_ops" \
    "git reset --hard HEAD~1" "$TEST_REPO" 'masker-failed.*parse_force_ops'
assert_stub_deny_reason "A cargo-clean-scope-outside-repo: masker-failed names cargo_clean_scope_match" \
    "cargo clean" "$MF_CARGO_REPO" 'masker-failed.*cargo_clean_scope_match'
assert_stub_deny_reason "A tmpfs-scratch-dir: masker-failed names tmpfs_scratch_assignments" \
    "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TEST_REPO" 'masker-failed.*tmpfs_scratch_assignments' \
    REPO_GUARD_MOUNTS_FILE="$MF_TMPFS_MOUNTS"
# ...and the ambient path's command-word anchor, on a bare `cargo` invocation
# that carries no assignment for tmpfs_scratch_assignments() to find.
assert_stub_deny_reason "A tmpfs-scratch-dir (ambient): masker-failed names tmpfs_cargo_command_present" \
    "cargo build" "$TEST_REPO" 'masker-failed.*tmpfs_cargo_command_present' \
    REPO_GUARD_MOUNTS_FILE="$MF_TMPFS_MOUNTS"
# Ask sites whose parser failed: denied rather than silently allowed. In a
# headless session an ask blocks anyway, so deny is the same outcome with a
# reason that names the cause.
assert_stub_deny_reason "A systemctl ask: masker-failed names systemctl_ask_reason" \
    "systemctl restart nginx" "$TEST_REPO" 'masker-failed.*systemctl_ask_reason'
assert_stub_deny_reason "A ssh-cat ask: masker-failed names ssh_cat_ask_reason" \
    "cat ~/.ssh/id_rsa" "$TEST_REPO" 'masker-failed.*ssh_cat_ask_reason'
assert_stub_deny_reason "A printenv ask: masker-failed names printenv_ask_reason" \
    "printenv GITHUB_TOKEN" "$TEST_REPO" 'masker-failed.*printenv_ask_reason'
# The -m gate's masker runs ahead of this site on COMMAND_NO_LITERAL_TEXT.
assert_stub_deny_reason "A primary-checkout-mutation: masker-failed (-m gate runs ahead of the site)" \
    "git commit -m x" "$MF_WT_REPO" 'masker-failed' LOOM_SWEEP_ID=step-builder-1-1

# =============================================================================
echo ""
echo -e "${YELLOW}--- Group B: sites that read raw \$COMMAND keep their own deny ---${NC}"
# =============================================================================
# These decide with plain grep on text no awk produced (raw $COMMAND, or
# COMMAND_NO_COMMENT / COMMAND_GH_API_RAWFIELD_SCAN while they still equal it).
# Before #16331 they were silently allowed anyway -- the --body gate's masker
# or the unconditional lifecycle pass tripped the trap ahead of them. Now the
# trap stays quiet, they reach their own site, and the SPECIFIC deny stands,
# which is stronger than the generic masker-failed one.
assert_stub_deny_reason "B gh-comment-body-literal-at: still its own deny (--body gate ran awk ahead of it)" \
    "gh pr comment 123 --body @/tmp/review.md" "$TEST_REPO" 'gh pr comment'
assert_stub_deny_reason "B gh-edit-body-literal-at: still its own deny" \
    "gh pr edit 123 --body @/tmp/review.md" "$TEST_REPO" 'gh pr edit'
assert_stub_deny_reason "B gh-comment-body-literal-at-var: still its own deny" \
    'BODY=@/tmp/review.md; gh pr comment 123 --body "$BODY"' "$TEST_REPO" 'assigned a path-shaped'
assert_stub_deny_reason "B gh-edit-body-literal-at-var: still its own deny" \
    'BODY=@/tmp/review.md; gh pr edit 123 --body "$BODY"' "$TEST_REPO" 'assigned a path-shaped'
assert_stub_deny_reason "B gh-api-rawfield-body-literal-at: still its own deny" \
    "gh api repos/o/r/issues/1/comments -f body=@-" "$TEST_REPO" 'raw-field'
assert_stub_deny_reason "B sql-delete-no-where: still its own deny" \
    "mysql -e 'DELETE FROM users'" "$TEST_REPO" 'DELETE FROM without WHERE'
assert_stub_deny_reason "B git-read-tree: still its own deny" \
    "git read-tree HEAD" "$TEST_REPO" 'read-tree'
# No gate substring -> no awk runs at all -> the floor is untouched by the fix.
assert_stub_deny_reason "B catastrophic with no gate substring: still the specific deny (no awk involved)" \
    "$FP" "$TEST_REPO" 'dangerous pattern'
# The `<<` gate's masker is swallowed inside its own function (it returns the
# buffer unchanged), so the raw heredoc body reaches the floor and over-denies.
# Over-deny is the safe direction; the point is that it never allows.
assert_stub_deny "B catastrophic via << gate: denied (over-denies on the unmasked body; never allows)" \
    "cat > /tmp/mf-16331-f.md <<'EOF'
$FP
EOF" "$TEST_REPO"

# =============================================================================
echo ""
echo -e "${YELLOW}--- Group C: raw-text ask sites keep asking ---${NC}"
# =============================================================================
assert_stub_ask "C ask:\$pattern (ASK_PATTERNS): still asks" \
    "git clean -fd" "$TEST_REPO"
assert_stub_ask "C reversible-gh (opted in): still asks" \
    "gh pr close 123" "$TEST_REPO" LOOM_GUARD_REVERSIBLE_GH=1
assert_stub_ask "C stash-scope:main-checkout: still asks" \
    "git stash pop" "$MF_WT_REPO"
assert_stub_ask "C stash-scope:cd-unresolved: still asks" \
    "cd /nonexistent-dir-16331 && git stash pop" "$MF_WT_REPO"
assert_stub_ask "C cloud-cli: still asks" \
    "aws ec2 terminate-instances --instance-ids i-1" "$TEST_REPO"

# =============================================================================
echo ""
echo -e "${YELLOW}--- Blast radius, stated: what a broken-awk host may still run ---${NC}"
# =============================================================================
# The #3687 read-only fast path runs no awk at all, so read-only commands keep
# flowing. Everything else that reaches a pass is denied -- the consciously
# accepted cost of fail-closed (.loom/docs/fail-closed.md), pinned here so a
# future change to the fast path cannot silently widen it.
assert_stub_allow "fast path: ls -la still allows under a broken awk (no awk pass runs)" \
    "ls -la" "$TEST_REPO"
assert_stub_allow "fast path: git status still allows under a broken awk" \
    "git status" "$TEST_REPO"
assert_stub_deny_reason "accepted cost: a benign non-fast-pathed command is denied masker-failed" \
    "cargo build" "$TEST_REPO" 'masker-failed'
assert_stub_deny_reason "accepted cost: git commit -m x is denied masker-failed (the -m gate runs awk)" \
    "git commit -m x" "$TEST_REPO" 'masker-failed'

# =============================================================================
echo ""
echo -e "${YELLOW}--- Partial awk failure (#16393): one program fails, the rest run ---${NC}"
# =============================================================================
# Two passes feed a deny site from inside a construct that DROPS an exit
# status, so neither the ERR trap nor _mask_failed saw the failure, and each
# was a silent allow when only its own program failed:
#   resolve_primary_mutations    -- consumed through a process substitution
#   _cargo_toml_target_dir_value -- two command substitutions deep
# Each token below is carried by exactly one awk program in the hook, so the
# stub breaks that pass and nothing else. The cross rows are what prove the
# stub is selective: the site that does NOT read the broken program keeps the
# decision its control row above records.
PCM_AWK='PCM_LCTX'
TOML_AWK='in_build'
assert_sel_deny_reason "P primary-checkout-mutation: only resolve_primary_mutations' program fails -> masker-failed names it" \
    "$PCM_AWK" "git commit -m x" "$MF_WT_REPO" 'masker-failed.*resolve_primary_mutations' LOOM_SWEEP_ID=step-builder-1-1
assert_sel_deny_reason "P cargo-clean-scope-outside-repo: only _cargo_toml_target_dir_value's program fails -> masker-failed names it" \
    "$TOML_AWK" "cargo clean" "$MF_CARGO_REPO" 'masker-failed.*_cargo_toml_target_dir_value'
assert_sel_deny_reason "P cross: primary-checkout-mutation keeps its own deny while the cargo reader's program fails" \
    "$TOML_AWK" "git commit -m x" "$MF_WT_REPO" 'PRIMARY checkout' LOOM_SWEEP_ID=step-builder-1-1
assert_sel_deny_reason "P cross: cargo-clean-scope-outside-repo keeps its own deny while resolve_primary_mutations' program fails" \
    "$PCM_AWK" "cargo clean" "$MF_CARGO_REPO" 'target-dir is shared'
# Fail-closed cost, as in the blast-radius block: a config the pass can no
# longer read is not PROVEN repo-local, so it is denied rather than waved
# through unread. It was a silent allow before #16393.
assert_sel_deny_reason "P accepted cost: a repo-LOCAL target-dir is denied masker-failed, not allowed unread" \
    "$TOML_AWK" "cargo clean" "$MF_CARGO_LOCAL_REPO" 'masker-failed.*_cargo_toml_target_dir_value'
# The same reader feeds the tmpfs-scratch site's ambient shape (#17469): a
# bare `cargo build` resolving a PRE-EXISTING config target-dir. An unreadable
# value is neither proven RAM-backed nor proven on-disk, so it is denied with
# the pass named; the cross row shows the stub is selective.
assert_sel_deny_reason "P tmpfs-scratch-dir (ambient config): only _cargo_toml_target_dir_value's program fails -> masker-failed names it" \
    "$TOML_AWK" "cargo build" "$MF_TMPFS_CARGO_REPO" 'masker-failed.*_cargo_toml_target_dir_value' \
    REPO_GUARD_MOUNTS_FILE="$MF_TMPFS_MOUNTS"
assert_sel_deny_reason "P cross: tmpfs-scratch-dir keeps its own deny while resolve_primary_mutations' program fails" \
    "$PCM_AWK" "cargo build" "$MF_TMPFS_CARGO_REPO" 'RAM-backed' REPO_GUARD_MOUNTS_FILE="$MF_TMPFS_MOUNTS"
# A successful resolve_primary_mutations that found no mutation prints nothing.
# Its output is now captured so the status is observable, and the capture must
# not turn "nothing found" into a failure record or an empty-line record:
# `foo` is neither a keyword nor a launcher, so `git commit` after it in the
# same segment is not a mutation record, and the guard allows.
assert_allow_env "P empty mutation list (real awk): allowed, not masker-failed" \
    "LOOM_SWEEP_ID=step-builder-1-1" "foo git commit -m x" "$MF_WT_REPO"

echo ""
echo -e "${YELLOW}--- Scratch temp-file creation/write failures (#17390) ---${NC}"
_SCR_BASE=$(mktemp -d 2>/dev/null || mktemp -d -t loom-scratch-17390)
_SCR_AWK_BIN="$_SCR_BASE/awk-bin"
_SCR_AWK_TMP="$_SCR_BASE/awk-tmp"
_SCR_NOENT="$_SCR_BASE/does-not-exist"
_SCR_RO="$_SCR_BASE/readonly-tmp"
_SCR_FULL_TMP="$_SCR_BASE/full-tmp"
_SCR_FULL_BIN="$_SCR_BASE/full-bin"
_SCR_LIMIT_TMP="$_SCR_BASE/limit-tmp"
_SCR_ROFILE_TMP="$_SCR_BASE/rofile-tmp"
_SCR_ROFILE_BIN="$_SCR_BASE/rofile-bin"
_SCR_WARN_TMP="$_SCR_BASE/warn-tmp"
_SCR_WARN_BIN="$_SCR_BASE/warn-bin"
mkdir -p "$_SCR_AWK_BIN" "$_SCR_AWK_TMP" "$_SCR_RO" "$_SCR_FULL_TMP" "$_SCR_FULL_BIN" "$_SCR_LIMIT_TMP" \
    "$_SCR_ROFILE_TMP" "$_SCR_ROFILE_BIN" "$_SCR_WARN_TMP" "$_SCR_WARN_BIN"
chmod 555 "$_SCR_RO"

_assert_scratch_diag() {
    local desc="$1" output="$2" errlog="$3" expected_op="$4" expected_dir="$5" expected_os_err="$6" expected_pass="$7"
    local reason="" log_text=""
    TOTAL=$((TOTAL + 1))
    reason=$(echo "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    log_text=$(cat "$errlog" 2>/dev/null || true)
    if echo "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       printf '%s' "$reason" | grep -Fq "failed to ${expected_op} temporary awk program file" && \
       printf '%s' "$reason" | grep -Fq "$expected_dir" && \
       printf '%s' "$reason" | grep -Fq "$expected_os_err" && \
       printf '%s' "$reason" | grep -Fq "$expected_pass" && \
       ! printf '%s' "$reason" | grep -Fq "__LOOM_AWK_SCRATCH_ERR__" && \
       ! printf '%s' "$reason" | grep -qE 'an awk pass of this hook|exited without output|rejected a construct' && \
       printf '%s' "$log_text" | grep -Fq "$expected_dir" && \
       printf '%s' "$log_text" | grep -Fq "$expected_os_err" && \
       ! printf '%s' "$log_text" | grep -qE 'awk pass .* exited [0-9]+ with no output'; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $desc"
        echo -e "       Expected deny with op=${expected_op}, dir=${expected_dir}, err=${expected_os_err}, pass=${expected_pass}"
        echo -e "       Got output: $output"
        echo -e "       Got hook-errors.log: $log_text"
    fi
}

cat > "$_SCR_WARN_BIN/mktemp" <<'STUB'
#!/usr/bin/env bash
: > "$TEST_MKTEMP_CALLED"
printf '%s\n' 'mktemp audit: creating scratch file' >&2
exec "$TEST_REAL_MKTEMP" "$@"
STUB
chmod +x "$_SCR_WARN_BIN/mktemp"
_SCR_READ="sed -n '150,345p' file.md"
_SCR_WARN_RC=0
_SCR_OUT_WARN=$(make_input "$_SCR_READ" "$MF_CONF_WT" \
    | env TMPDIR="$_SCR_WARN_TMP" PATH="$_SCR_WARN_BIN:$PATH" \
      TEST_REAL_MKTEMP="$(command -v mktemp)" TEST_MKTEMP_CALLED="$_SCR_BASE/mktemp-called" \
      LOOM_WORKTREE_PATH="$MF_CONF_WT" LOOM_PROJECT_ROOT="$_SCR_BASE/log-warn" "$GUARD" 2>&1) || _SCR_WARN_RC=$?
_SCR_LEAK_WARN=$(find "$_SCR_WARN_TMP" -mindepth 1 -maxdepth 1 -print)
TOTAL=$((TOTAL + 1))
if [[ -f "$_SCR_BASE/mktemp-called" && $_SCR_WARN_RC -eq 0 && -z "$_SCR_OUT_WARN" && -z "$_SCR_LEAK_WARN" ]]; then
    _stub_report pass "S successful mktemp with stderr allows the read and leaves scratch empty" "$_SCR_READ" "$MF_CONF_WT" "" ""
else
    _stub_report fail "S successful mktemp with stderr allows the read and leaves scratch empty" "$_SCR_READ" "$MF_CONF_WT" \
        "allow (exit 0, no output, empty scratch directory)" "exit=$_SCR_WARN_RC output=$_SCR_OUT_WARN remaining=$_SCR_LEAK_WARN"
fi

_SCR_LOG_LIMIT="$_SCR_BASE/log-limit"
# The limit allows creating the scratch file but is smaller than the awk program.
_run_limited_read() {
    make_input "$_SCR_READ" "$MF_CONF_WT" \
        | (ulimit -Sf 8 && exec env LC_ALL=C TMPDIR="$_SCR_LIMIT_TMP" LOOM_WORKTREE_PATH="$MF_CONF_WT" \
          LOOM_PROJECT_ROOT="$1" LOOM_GUARD_DECISION_LOG=1 "$GUARD") 2>&1
}
_SCR_OUT_LIMIT=$(_run_limited_read "$_SCR_LOG_LIMIT")
_assert_scratch_diag \
    "S file-size limit: denied with scratch dir and File too large" \
    "$_SCR_OUT_LIMIT" "$_SCR_LOG_LIMIT/.loom/logs/hook-errors.log" \
    "write" "$_SCR_LIMIT_TMP" "File too large" "extract_write_targets"

# Either best-effort append can hit the limit before the hook emits its decision.
for _SCR_CAPPED_LOG in hook-errors.log guard-decisions.log; do
    _SCR_LOG_ROOT="$_SCR_LOG_LIMIT/$_SCR_CAPPED_LOG-case"
    mkdir -p "$_SCR_LOG_ROOT/.loom/logs"
    dd if=/dev/zero of="$_SCR_LOG_ROOT/.loom/logs/$_SCR_CAPPED_LOG" bs=1024 count=8 2>/dev/null
    _SCR_DESC="S file-size limit: a full $_SCR_CAPPED_LOG preserves the scratch denial"
    TOTAL=$((TOTAL + 1))
    if _SCR_OUT_LIMIT=$(_run_limited_read "$_SCR_LOG_ROOT") && \
       jq -es --arg dir "$_SCR_LIMIT_TMP" 'length == 1 and (.[0].hookSpecificOutput |
           .permissionDecision == "deny" and (.permissionDecisionReason |
           contains($dir) and contains("File too large")))' <<< "$_SCR_OUT_LIMIT" >/dev/null; then
        _stub_report pass "$_SCR_DESC" "$_SCR_READ" "$MF_CONF_WT" "" ""
    else
        _stub_report fail "$_SCR_DESC" "$_SCR_READ" "$MF_CONF_WT" "exit 0 and one JSON denial with File too large" "$_SCR_OUT_LIMIT"
    fi
done

_SCR_LEAK_LIMIT=$(find "$_SCR_LIMIT_TMP" -mindepth 1 -maxdepth 1 -print)
TOTAL=$((TOTAL + 1))
if [[ -z "$_SCR_LEAK_LIMIT" ]]; then
    _stub_report pass "S file-size limit: scratch directory stays empty" "$_SCR_READ" "$MF_CONF_WT" "" ""
else
    _stub_report fail "S file-size limit: scratch directory stays empty" "$_SCR_READ" "$MF_CONF_WT" \
        "empty scratch directory" "$_SCR_LEAK_LIMIT"
fi

cat > "$_SCR_AWK_BIN/awk" <<'STUB'
#!/usr/bin/env bash
for arg in "$@"; do
    if [[ "$arg" == -f ]]; then
        if [[ -n "${TEST_AWK_FILE_CALLED:-}" ]]; then
            : > "$TEST_AWK_FILE_CALLED"
        fi
        exit "$TEST_AWK_FILE_RC"
    fi
done
exec "$TEST_REAL_AWK" "$@"
STUB
chmod +x "$_SCR_AWK_BIN/awk"
for _SCR_AWK_RC in 2 73 74 126; do
    _SCR_LOG_AWK="$_SCR_BASE/log-awk-$_SCR_AWK_RC"
    _SCR_DEC_AWK="$_SCR_BASE/dec-awk-$_SCR_AWK_RC.log"
    _SCR_OUT_AWK=$(make_input "$_SCR_READ" "$MF_CONF_WT" \
        | env LC_ALL=C TMPDIR="$_SCR_AWK_TMP" PATH="$_SCR_AWK_BIN:$PATH" \
          TEST_AWK_FILE_RC="$_SCR_AWK_RC" TEST_REAL_AWK="$REAL_AWK" LOOM_WORKTREE_PATH="$MF_CONF_WT" \
          LOOM_PROJECT_ROOT="$_SCR_LOG_AWK" LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$_SCR_DEC_AWK" \
          "$GUARD" 2>&1) || true
    _SCR_REASON_AWK=$(echo "$_SCR_OUT_AWK" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    _SCR_LOGTXT_AWK=$(cat "$_SCR_LOG_AWK/.loom/logs/hook-errors.log" 2>/dev/null || true)
    TOTAL=$((TOTAL + 1))
    if echo "$_SCR_OUT_AWK" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       printf '%s' "$_SCR_REASON_AWK" | grep -qE 'an awk pass of this hook \(.*extract_write_targets.*\) exited without output' && \
       ! printf '%s' "$_SCR_REASON_AWK" | grep -Fq "temporary awk program file" && \
       printf '%s' "$_SCR_LOGTXT_AWK" | grep -Fq "awk pass 'extract_write_targets' exited $_SCR_AWK_RC with no output" && \
       grep -Fq '"pattern":"masker-failed"' "$_SCR_DEC_AWK" 2>/dev/null; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: S awk -f exit $_SCR_AWK_RC keeps the existing masker-failed message, log, and tag"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: S awk -f exit $_SCR_AWK_RC expected the existing masker-failed message, log, and tag"
        echo -e "       Got output: $_SCR_OUT_AWK"
        echo -e "       Got log: $_SCR_LOGTXT_AWK"
        echo -e "       Got decision: $(cat "$_SCR_DEC_AWK" 2>/dev/null || true)"
    fi
done

_SCR_LOG_NOENT="$_SCR_BASE/log-noent"
_SCR_DEC_NOENT="$_SCR_BASE/dec-noent.log"
_SCR_OUT_NOENT=$(make_input "sed -n '150,345p' .agents/skills/loom-champion/references/champion-issue-promo.md" "$MF_CONF_WT" \
    | env LC_ALL=C TMPDIR="$_SCR_NOENT" LOOM_WORKTREE_PATH="$MF_CONF_WT" \
      LOOM_PROJECT_ROOT="$_SCR_LOG_NOENT" LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$_SCR_DEC_NOENT" \
      "$GUARD" 2>&1) || true
_assert_scratch_diag \
    "S nonexistent TMPDIR on sed read (extract_write_targets): denied with scratch dir and ENOENT" \
    "$_SCR_OUT_NOENT" "$_SCR_LOG_NOENT/.loom/logs/hook-errors.log" \
    "create" "$_SCR_NOENT" "No such file" "extract_write_targets"

TOTAL=$((TOTAL + 1))
if grep -Fq '"pattern":"masker-failed:scratch-file"' "$_SCR_DEC_NOENT" 2>/dev/null; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: S nonexistent TMPDIR: decision log records masker-failed:scratch-file tag"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: S nonexistent TMPDIR: expected masker-failed:scratch-file tag in decision log"
    echo -e "       Got decision: $(cat "$_SCR_DEC_NOENT" 2>/dev/null || true)"
fi

_SCR_LOG_FORCE="$_SCR_BASE/log-force"
_SCR_OUT_FORCE=$(make_input "git reset --hard HEAD~1" "$TEST_REPO" \
    | env LC_ALL=C TMPDIR="$_SCR_NOENT" LOOM_PROJECT_ROOT="$_SCR_LOG_FORCE" "$GUARD" 2>&1) || true
_assert_scratch_diag \
    "S nonexistent TMPDIR on parse_force_ops: denied with scratch dir and ENOENT" \
    "$_SCR_OUT_FORCE" "$_SCR_LOG_FORCE/.loom/logs/hook-errors.log" \
    "create" "$_SCR_NOENT" "No such file" "parse_force_ops"

if [[ "$(id -u)" -ne 0 ]]; then
    _SCR_LOG_RO="$_SCR_BASE/log-ro"
    _SCR_OUT_RO=$(make_input "sed -n '150,345p' file.md" "$MF_CONF_WT" \
        | env LC_ALL=C TMPDIR="$_SCR_RO" LOOM_WORKTREE_PATH="$MF_CONF_WT" \
          LOOM_PROJECT_ROOT="$_SCR_LOG_RO" "$GUARD" 2>&1) || true
    _assert_scratch_diag \
        "S read-only TMPDIR (chmod 555): denied with scratch dir and Permission denied" \
        "$_SCR_OUT_RO" "$_SCR_LOG_RO/.loom/logs/hook-errors.log" \
        "create" "$_SCR_RO" "Permission denied" "extract_write_targets"

    cat > "$_SCR_ROFILE_BIN/mktemp" <<'STUB'
#!/usr/bin/env bash
target="${1%XXXXXX}$$"
: > "$target"
chmod 444 "$target"
printf '%s\n' "$target"
STUB
    chmod +x "$_SCR_ROFILE_BIN/mktemp"
    _SCR_LOG_ROFILE="$_SCR_BASE/log-rofile"
    _SCR_OUT_ROFILE=$(make_input "cat <<'EOF'
hello
EOF" "$TEST_REPO" \
        | env LC_ALL=C TMPDIR="$_SCR_ROFILE_TMP" PATH="$_SCR_ROFILE_BIN:$PATH" \
          LOOM_PROJECT_ROOT="$_SCR_LOG_ROFILE" "$GUARD" 2>&1) || true
    _assert_scratch_diag \
        "S write failure on read-only temp file (ask_scan_heredoc_mask): denied with scratch dir and Permission denied" \
        "$_SCR_OUT_ROFILE" "$_SCR_LOG_ROFILE/.loom/logs/hook-errors.log" \
        "write" "$_SCR_ROFILE_TMP" "Permission denied" "ask_scan_heredoc_mask"

    _SCR_LEAK_ROFILE=$(find "$_SCR_ROFILE_TMP" -maxdepth 1 -name 'loom-guard-awk.*' 2>/dev/null)
    TOTAL=$((TOTAL + 1))
    if [[ -z "$_SCR_LEAK_ROFILE" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: S write failure (read-only file): no loom-guard-awk.* temp file leaked"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: S write failure (read-only file): leaked temp file: $_SCR_LEAK_ROFILE"
    fi
fi

if [[ -c /dev/full ]]; then
    cat > "$_SCR_FULL_BIN/mktemp" <<'STUB'
#!/usr/bin/env bash
if [[ -n "${TEST_FULL_ONCE:-}" ]]; then
    if [[ -f "$TEST_FULL_ONCE" ]]; then
        exec "$TEST_REAL_MKTEMP" "$@"
    fi
    : > "$TEST_FULL_ONCE"
fi
target="${1%XXXXXX}$$"
ln -sf /dev/full "$target"
printf '%s\n' "$target"
STUB
    chmod +x "$_SCR_FULL_BIN/mktemp"
    _SCR_LOG_FULL="$_SCR_BASE/log-full"
    _SCR_OUT_FULL=$(make_input "sed -n '150,345p' .agents/skills/loom-champion/references/champion-issue-promo.md" "$MF_CONF_WT" \
        | env LC_ALL=C TMPDIR="$_SCR_FULL_TMP" PATH="$_SCR_FULL_BIN:$PATH" \
          LOOM_WORKTREE_PATH="$MF_CONF_WT" LOOM_PROJECT_ROOT="$_SCR_LOG_FULL" "$GUARD" 2>&1) || true
    _assert_scratch_diag \
        "S full scratch filesystem (ENOSPC write via /dev/full): denied with scratch dir and No space left on device" \
        "$_SCR_OUT_FULL" "$_SCR_LOG_FULL/.loom/logs/hook-errors.log" \
        "write" "$_SCR_FULL_TMP" "No space left on device" "extract_write_targets"

    _SCR_LEAK_FULL=$(find "$_SCR_FULL_TMP" -maxdepth 1 -name 'loom-guard-awk.*' 2>/dev/null)
    TOTAL=$((TOTAL + 1))
    if [[ -z "$_SCR_LEAK_FULL" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: S full scratch filesystem: no loom-guard-awk.* temp file leaked"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: S full scratch filesystem: leaked temp file: $_SCR_LEAK_FULL"
    fi

    # The first target scan hits ENOSPC. The later double-quote span pass
    # creates its program successfully and then fails in awk with exit 2.
    _SCR_LOG_MIXED="$_SCR_BASE/log-mixed"
    _SCR_OUT_MIXED=$(make_input 'sed -n "150,345p" "$(printf file.md)"' "$MF_CONF_WT" \
        | env LC_ALL=C TMPDIR="$_SCR_FULL_TMP" PATH="$_SCR_FULL_BIN:$_SCR_AWK_BIN:$PATH" \
          TEST_FULL_ONCE="$_SCR_BASE/full-once" TEST_REAL_MKTEMP="$(command -v mktemp)" \
          TEST_AWK_FILE_RC=2 TEST_AWK_FILE_CALLED="$_SCR_BASE/awk-called" TEST_REAL_AWK="$REAL_AWK" \
          LOOM_GUARD_READONLY_FASTPATH=0 LOOM_WORKTREE_PATH="$MF_CONF_WT" \
          LOOM_PROJECT_ROOT="$_SCR_LOG_MIXED" "$GUARD" 2>&1) || true
    _assert_scratch_diag \
        "S later awk exit 2 preserves the earlier ENOSPC diagnostic for extract_write_targets" \
        "$_SCR_OUT_MIXED" "$_SCR_LOG_MIXED/.loom/logs/hook-errors.log" \
        "write" "$_SCR_FULL_TMP" "No space left on device" "extract_write_targets"
    [[ -f "$_SCR_BASE/awk-called" ]]
fi

chmod 755 "$_SCR_RO" 2>/dev/null || true
rm -rf "$_SCR_BASE"

rm -rf "$STUB_AWK_DIR" "$SEL_STUB_DIR" "$MF_WT_REPO" "$MF_CONF_REPO" "$MF_CARGO_REPO" "$MF_CARGO_LOCAL_REPO" /tmp/mf-16331-f.md
echo ""

# =========================================================================

print_summary
