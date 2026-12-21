#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — decision log.
#
# One slice of the former monolithic tests/hooks/test-guard-destructive.sh,
# split per #7741. Shared fixtures, assertions and catastrophic-phrase payloads
# live in tests/hooks/lib/guard-destructive-harness.sh.
#
# Usage: ./tests/hooks/test-guard-destructive-decision-log.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Multi-line documentation-text false positive (#3898) ---${NC}"
# =========================================================================
#
# strip_literal_text() now slurps the WHOLE (possibly multi-line) command before
# redacting, so a dangerous phrase quoted inside a MULTI-LINE --body value (e.g.
# an issue body that merely MENTIONS a recursive-force-remove) is redacted as one
# span and no longer trips the catastrophic scan. Genuinely dangerous commands
# (and command-substitution smuggling inside such a value) must still DENY.

# Danger phrase assembled at runtime so this very test file never contains the
# literal string a naive scan of the harness's own Bash call would flag.
_DANGER="rm -r""f /"

# The demonstrated meta false-positive: a multi-line issue body mentioning the
# danger must be ALLOWED (this is the case that blocked filing #3898).
assert_allow "#3898: multi-line --body mentioning a dangerous command is allowed" \
    "$(printf 'gh issue create --title x --body "Context line\nprose about %s obliterating root\ntrailing line"' "$_DANGER")"

# A single-line body was already allowed (#3679) — regression guard.
assert_allow "#3898: single-line --body mentioning a dangerous command is allowed" \
    "gh issue create --body \"docs mention $_DANGER here\""

# SAFETY FLOOR: a real dangerous command is NOT inside a text-carrying flag and
# must still DENY (multi-line slurp must not swallow actual commands).
assert_deny "#3898: a real dangerous command still denies" \
    "$_DANGER"

# SAFETY FLOOR: command substitution inside a multi-line --body keeps the span
# ACTIVE (not redacted) so a smuggled dangerous command still DENIES.
assert_deny "#3898: command-substitution inside a multi-line --body still denies" \
    "$(printf 'gh issue create --body "safe intro\nwrap $(%s)\ntrailing"' "$_DANGER")"

# A multi-line body mentioning a force-push-to-main phrase is likewise allowed.
assert_allow "#3898: multi-line --body mentioning force-push-to-main is allowed" \
    "$(printf 'gh pr comment 1 --body "note line one\ndo not run git push --force origin main\nline three"')"

echo ""

# =========================================================================
echo -e "${YELLOW}--- forceScope=protected autonomous default (#3898 / #3674) ---${NC}"
# =========================================================================
#
# guards.forceScope:"protected" (the Loom-recommended autonomous default) lets an
# agent force-push / hard-reset its OWN working branch without a stall, while a
# force op targeting a protected branch (main/master/default) must still be
# flagged. The unconditional main/master force-push HARD DENY (ALWAYS_BLOCK) is
# NOT weakened by protected mode.

# Force-push to main HARD-DENIES in protected mode (ALWAYS_BLOCK, unaffected).
assert_deny_env "#3898: force-push to main still HARD-DENIES in protected mode" \
    "LOOM_FORCE_SCOPE=protected" "git push --force origin main"

assert_deny_env "#3898: force-push to master still HARD-DENIES in protected mode" \
    "LOOM_FORCE_SCOPE=protected" "git push -f origin master"

# Own working-branch force ops pass through (no stall) in protected mode. Pin to a
# SYNTHETIC feature-branch fixture repo rather than REPO_ROOT (#3913): a bare
# `git reset --hard` resolves the *checked-out* branch of the cwd, so using
# REPO_ROOT made this assertion checkout-branch-sensitive — it spuriously failed
# when the test was run from a checkout that happened to be on `main`/`master`
# (where a hard-reset correctly stays protected → ASK). The fixture is always on
# `feature/work`, making the assertion checkout-independent.
FS_FEATURE_REPO=$(make_sql_repo '{"guards":{"forceScope":"protected"}}')
git -C "$FS_FEATURE_REPO" checkout -q -b feature/work 2>/dev/null || \
    git -C "$FS_FEATURE_REPO" checkout -q -b feature/work
assert_allow_env "#3898: hard-reset on own working branch is allowed in protected mode" \
    "LOOM_FORCE_SCOPE=protected" "git reset --hard HEAD~1" "$FS_FEATURE_REPO"

assert_allow_env "#3898: force-push to a non-protected branch is allowed in protected mode" \
    "LOOM_FORCE_SCOPE=protected" "git push --force origin feature/some-work" "$FS_FEATURE_REPO"

# "all" mode still ASKS on own-branch force ops regardless of branch. Force the
# mode explicitly via env and pin cwd to the synthetic feature-branch fixture
# (#3913): the previous form relied on an env-absent `run_guard` against
# REPO_ROOT, which was doubly environment-sensitive — an ambient LOOM_FORCE_SCOPE
# (e.g. the `protected` autonomous-daemon default, #3898) overrode the intended
# "all" resolution, and the outcome then depended on REPO_ROOT's checked-out
# branch. Forcing LOOM_FORCE_SCOPE=all against a fixture that is always on a
# feature branch proves the intended property (all-mode asks even on a
# non-protected branch) independent of ambient env and the runner's checkout.
assert_ask_env "#3898: all mode still ASKS on own-branch hard-reset (branch-independent)" \
    "LOOM_FORCE_SCOPE=all" "git reset --hard HEAD~1" "$FS_FEATURE_REPO"

echo ""

# =========================================================================
echo -e "${YELLOW}--- Decision telemetry log (#3771) ---${NC}"
# =========================================================================
#
# guard-destructive.sh appends one JSONL record per deny/ask decision to a
# decision log — default .loom/logs/guard-decisions.log (SCRIPT_DIR-relative,
# so distinct from hook-errors.log in the same dir) — gated by
# guards.decisionLog / the LOOM_GUARD_DECISION_LOG env (default OFF). `allow`
# (including the #3687 fast-path silent allow) is never logged. Writes are
# best-effort / fail-open. The LOOM_GUARD_DECISION_LOG_FILE test seam overrides
# the write path so these tests inspect records without touching a real install
# log. The record schema is the STABLE contract #3772 stacks on:
#   {"ts","decision","pattern","tier","command"}.

DL_DIR="$(mktemp -d)"
DL_LOG="$DL_DIR/guard-decisions.log"

# dl_assert <description> <status: 0=pass> [detail-on-fail]
#
# Every record fetch below tolerates a MISSING log file (`|| true`): under
# `set -e` a bare `tail -1` on a file the guard never wrote killed the suite
# before print_summary (rc 1, no FAIL line), hiding the very assertion it was
# about to report (#16469 -- the first shape a guard without a logged decision
# takes against this suite).

# (a) A deny-triggering command writes a JSONL record with decision=deny,
# tier=catastrophic, and non-empty pattern + command, when the toggle is on.
rm -f "$DL_LOG"
make_input "rm -rf /" "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
_dl_rec="$(tail -1 "$DL_LOG" 2>/dev/null || true)"
if [[ -f "$DL_LOG" ]] && \
   [[ "$(printf '%s' "$_dl_rec" | jq -r '.decision' 2>/dev/null)" == "deny" ]] && \
   [[ "$(printf '%s' "$_dl_rec" | jq -r '.tier' 2>/dev/null)" == "catastrophic" ]] && \
   [[ -n "$(printf '%s' "$_dl_rec" | jq -r '.pattern' 2>/dev/null)" ]] && \
   [[ -n "$(printf '%s' "$_dl_rec" | jq -r '.command' 2>/dev/null)" ]] && \
   [[ -n "$(printf '%s' "$_dl_rec" | jq -r '.ts' 2>/dev/null)" ]]; then
    dl_assert "deny logs a JSONL record (decision=deny, tier=catastrophic, ts/pattern/command present)" 0
else
    dl_assert "deny logs a JSONL record (decision=deny, tier=catastrophic, ts/pattern/command present)" 1 "record: ${_dl_rec:-<none>}"
fi

# (b) An ask-triggering command likewise writes decision=ask, tier=ask.
rm -f "$DL_LOG"
make_input "git clean -fd" "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
_dl_rec="$(tail -1 "$DL_LOG" 2>/dev/null || true)"
if [[ -f "$DL_LOG" ]] && \
   [[ "$(printf '%s' "$_dl_rec" | jq -r '.decision' 2>/dev/null)" == "ask" ]] && \
   [[ "$(printf '%s' "$_dl_rec" | jq -r '.tier' 2>/dev/null)" == "ask" ]]; then
    dl_assert "ask logs a JSONL record (decision=ask, tier=ask)" 0
else
    dl_assert "ask logs a JSONL record (decision=ask, tier=ask)" 1 "record: ${_dl_rec:-<none>}"
fi

# (b-#4216) The patterns retiered from catastrophic deny to the ungated ask tier
# emit decision=ask, tier=ask in the decision log — the audit-trail AC. Pins both
# the raw-pattern move (aws iam delete) and the segment-parser split (az delete).
for _dl_retier in "aws iam delete-access-key --access-key-id AKIA --user-name bob" "az group delete my-rg --yes"; do
    rm -f "$DL_LOG"
    make_input "$_dl_retier" "$REPO_ROOT" | \
        env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
    _dl_rec="$(tail -1 "$DL_LOG" 2>/dev/null || true)"
    if [[ -f "$DL_LOG" ]] && \
       [[ "$(printf '%s' "$_dl_rec" | jq -r '.decision' 2>/dev/null)" == "ask" ]] && \
       [[ "$(printf '%s' "$_dl_rec" | jq -r '.tier' 2>/dev/null)" == "ask" ]]; then
        dl_assert "#4216 retiered pattern logs decision=ask, tier=ask ($_dl_retier)" 0
    else
        dl_assert "#4216 retiered pattern logs decision=ask, tier=ask ($_dl_retier)" 1 "record: ${_dl_rec:-<none>}"
    fi
done

# (c) An allow-only command (full-path, non-matching) writes NO record even with
# the toggle on. `cargo build` is not fast-pathed and matches no deny/ask rule.
rm -f "$DL_LOG"
make_input "cargo build --workspace" "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
if [[ ! -f "$DL_LOG" ]] || [[ "$(wc -l < "$DL_LOG" 2>/dev/null || echo 0)" -eq 0 ]]; then
    dl_assert "allow-only command writes NO decision record (toggle on)" 0
else
    dl_assert "allow-only command writes NO decision record (toggle on)" 1 "unexpected: $(cat "$DL_LOG")"
fi

# (d) The #3687 fast-path silent-allow (git status) writes NO record — it exits
# before any deny/ask, so the decision log is never even touched.
rm -f "$DL_LOG"
make_input "git status" "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
if [[ ! -f "$DL_LOG" ]]; then
    dl_assert "fast-path silent-allow (git status) writes NO decision record" 0
else
    dl_assert "fast-path silent-allow (git status) writes NO decision record" 1 "unexpected: $(cat "$DL_LOG")"
fi

# (e) The decision log is a SEPARATE file from hook-errors.log: a clean deny
# writes to the decision log and does NOT append to the hook error log.
#
# The error log counted here is a PRIVATE one. Without LOOM_PROJECT_ROOT the
# guard logs to the checkout's own .loom/logs/hook-errors.log, one file shared
# by every guard suite under run-ci-suites.sh's concurrent run, so a
# neighbour's write (rm-scope: "cwd does not exist: /opt/vendor") could land
# inside this window (#16810). LOOM_PROJECT_ROOT only names the log directory
# and decides no verdict; the env-unset log-dir resolution is exercised by
# (n)-(o) below.
_dl_logroot="$DL_DIR/logroot"
_dl_hookerr="$_dl_logroot/.loom/logs/hook-errors.log"
_dl_err_before="$( [[ -f "$_dl_hookerr" ]] && wc -l < "$_dl_hookerr" || echo 0 )"
rm -f "$DL_LOG"
make_input "rm -rf /" "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" \
        LOOM_PROJECT_ROOT="$_dl_logroot" "$GUARD" >/dev/null 2>&1 || true
_dl_err_after="$( [[ -f "$_dl_hookerr" ]] && wc -l < "$_dl_hookerr" || echo 0 )"
if [[ -f "$DL_LOG" ]] && [[ "$DL_LOG" != "$_dl_hookerr" ]] && [[ "$_dl_err_before" -eq "$_dl_err_after" ]]; then
    dl_assert "decision log is separate from hook-errors.log (clean deny does not grow the error log)" 0
else
    dl_assert "decision log is separate from hook-errors.log (clean deny does not grow the error log)" 1 "err_before=$_dl_err_before err_after=$_dl_err_after"
fi

# (f) A secret-bearing -m value that triggers a deny logs a REDACTED command —
# the secret must not appear anywhere in the log. The force-push-to-main deny
# fires on the post-&& segment; strip_literal_text() redacts the -m value.
rm -f "$DL_LOG"
make_input 'git commit -m "leak sk-ant-SEKRIT-value" && git push --force origin main' "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
_dl_cmd="$(tail -1 "$DL_LOG" 2>/dev/null | jq -r '.command' 2>/dev/null || true)"
if [[ -f "$DL_LOG" ]] && ! grep -q "SEKRIT" "$DL_LOG" && [[ -n "$_dl_cmd" ]]; then
    dl_assert "deny with a secret -m value logs a REDACTED command (secret absent)" 0
else
    dl_assert "deny with a secret -m value logs a REDACTED command (secret absent)" 1 "logged command: ${_dl_cmd:-<none>}"
fi

# (g) Toggle OFF (the default) produces no log growth. Use a non-repo cwd so
# REPO_ROOT is empty and no config can flip it on — the env is unset here.
_dl_norepo="$(mktemp -d)"
rm -f "$DL_LOG"
make_input "rm -rf /" "$_dl_norepo" | \
    env LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
if [[ ! -f "$DL_LOG" ]]; then
    dl_assert "toggle default OFF: deny writes NO decision record" 0
else
    dl_assert "toggle default OFF: deny writes NO decision record" 1 "unexpected: $(cat "$DL_LOG")"
fi
rm -rf "$_dl_norepo"

# (h) Config toggle: guards.decisionLog:true in .loom/config.json enables the log
# with no env var set (covers the config precedence tier).
_dl_cfg_repo="$(mktemp -d)"
git -C "$_dl_cfg_repo" init -q >/dev/null 2>&1
mkdir -p "$_dl_cfg_repo/.loom"
printf '%s' '{"guards":{"decisionLog":true}}' > "$_dl_cfg_repo/.loom/config.json"
rm -f "$DL_LOG"
make_input "rm -rf /" "$_dl_cfg_repo" | \
    env LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
if [[ -f "$DL_LOG" ]] && [[ "$(tail -1 "$DL_LOG" | jq -r '.decision' 2>/dev/null)" == "deny" ]]; then
    dl_assert "config guards.decisionLog:true enables the log (no env)" 0
else
    dl_assert "config guards.decisionLog:true enables the log (no env)" 1 "record: $(tail -1 "$DL_LOG" 2>/dev/null)"
fi

# (i) Env-over-config precedence: LOOM_GUARD_DECISION_LOG=0 overrides config-on.
rm -f "$DL_LOG"
make_input "rm -rf /" "$_dl_cfg_repo" | \
    env LOOM_GUARD_DECISION_LOG=0 LOOM_GUARD_DECISION_LOG_FILE="$DL_LOG" "$GUARD" >/dev/null 2>&1 || true
if [[ ! -f "$DL_LOG" ]]; then
    dl_assert "env LOOM_GUARD_DECISION_LOG=0 overrides config-on (no record)" 0
else
    dl_assert "env LOOM_GUARD_DECISION_LOG=0 overrides config-on (no record)" 1 "unexpected: $(cat "$DL_LOG")"
fi
rm -rf "$_dl_cfg_repo"

# (j) Fail-open: an unwritable decision-log path never changes the deny decision
# and never causes a non-zero exit (the guard still emits its deny JSON, exit 0).
_dl_out=""
_dl_rc=0
_dl_out="$(make_input "rm -rf /" "$REPO_ROOT" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="/nonexistent-dir-3771/a/b/decisions.log" "$GUARD" 2>/dev/null)" || _dl_rc=$?
if [[ "$_dl_rc" -eq 0 ]] && \
   [[ "$(printf '%s' "$_dl_out" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)" == "deny" ]]; then
    dl_assert "fail-open: unwritable decision log still denies and exits 0" 0
else
    dl_assert "fail-open: unwritable decision log still denies and exits 0" 1 "rc=$_dl_rc out=$_dl_out"
fi

# Clean up the decision-telemetry temp dir.
[[ -n "$DL_DIR" && "$DL_DIR" != "/" && -d "$DL_DIR" ]] && rm -rf "$DL_DIR"

echo ""

# =========================================================================
echo -e "${YELLOW}--- Decision-log DEFAULT path: consumer-side, never under the hook's own tree (#7882, #16394) ---${NC}"
# =========================================================================
#
# With no LOOM_GUARD_DECISION_LOG_FILE override, the default log path must land
# in <consumer>/.loom/logs/ — the repo the guard is deciding ABOUT — never in a
# directory derived from the guard's own location, whatever that location is:
# an INSTALLED copy (.loom/hooks/), a SOURCE copy (defaults/hooks/, the
# VENDORED tree that is copy-installed into every consumer repo and scanned by
# scripts/check-vendored-private-refs.sh — #7882), or a `.loom/hooks` SYMLINK
# into a read-only host install (linked install mode, #16394), where a write
# under the hook's own tree would be a write into the link root.
#
# The consumer root is named by LOOM_PROJECT_ROOT (hook-wiring.sh and the
# settings.json launcher set it), then CLAUDE_PROJECT_DIR; with neither, the
# guard resolves the git main checkout lazily, on the first log write only.
#
# The cwd is a NON-repo dir, so the guard's REPO_ROOT is empty and only the env
# toggle decides whether logging is on (no config tier involved).

_dl_nonrepo="$(mktemp -d)"
_dl_resolver="$REPO_ROOT/defaults/scripts/lib/config-resolver.sh"
# _dl_entries_under <dir> -> number of filesystem entries (files, dirs, links) under <dir>
_dl_entries_under() { find "$1" 2>/dev/null | wc -l | tr -d ' '; }
_dl_last_decision() { tail -1 "$1" 2>/dev/null | jq -r '.decision' 2>/dev/null || true; }
_dl_home="$(mktemp -d)"

# (k) SOURCE layout: <root>/defaults/hooks/ logs to <consumer>/.loom/logs/ and
# must not create <root>/defaults/logs/ at all.
_dl_src_root="$(mktemp -d)"
mkdir -p "$_dl_src_root/defaults/hooks" "$_dl_src_root/defaults/scripts/lib"
cp "$GUARD" "$_dl_src_root/defaults/hooks/guard-destructive-generic.sh"
cp "$_dl_resolver" "$_dl_src_root/defaults/scripts/lib/config-resolver.sh" 2>/dev/null || true
make_input "rm -rf /" "$_dl_nonrepo" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_PROJECT_ROOT="$_dl_src_root" \
        "$_dl_src_root/defaults/hooks/guard-destructive-generic.sh" >/dev/null 2>&1 || true
if [[ ! -e "$_dl_src_root/defaults/logs" ]] && \
   [[ "$(_dl_last_decision "$_dl_src_root/.loom/logs/guard-decisions.log")" == "deny" ]]; then
    dl_assert "#7882: source layout (defaults/hooks/) logs to the consumer's .loom/logs/, never defaults/logs/" 0
else
    dl_assert "#7882: source layout (defaults/hooks/) logs to the consumer's .loom/logs/, never defaults/logs/" 1 \
        "defaults/logs present: $( [[ -e "$_dl_src_root/defaults/logs" ]] && echo yes || echo no ); record: $(tail -1 "$_dl_src_root/.loom/logs/guard-decisions.log" 2>/dev/null)"
fi

# (l) INSTALLED layout regression: <consumer>/.loom/hooks/ still logs to
# <consumer>/.loom/logs/ — through LOOM_PROJECT_ROOT, and equally through
# CLAUDE_PROJECT_DIR when the launcher did not set the former.
_dl_inst_root="$(mktemp -d)"
mkdir -p "$_dl_inst_root/.loom/hooks" "$_dl_inst_root/.loom/scripts/lib"
cp "$GUARD" "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh"
cp "$_dl_resolver" "$_dl_inst_root/.loom/scripts/lib/config-resolver.sh" 2>/dev/null || true
make_input "rm -rf /" "$_dl_nonrepo" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_PROJECT_ROOT="$_dl_inst_root" \
        "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh" >/dev/null 2>&1 || true
if [[ "$(_dl_last_decision "$_dl_inst_root/.loom/logs/guard-decisions.log")" == "deny" ]]; then
    dl_assert "#7882: installed layout (.loom/hooks/) logs to the consumer's .loom/logs/ via LOOM_PROJECT_ROOT" 0
else
    dl_assert "#7882: installed layout (.loom/hooks/) logs to the consumer's .loom/logs/ via LOOM_PROJECT_ROOT" 1 \
        "record: $(tail -1 "$_dl_inst_root/.loom/logs/guard-decisions.log" 2>/dev/null)"
fi
rm -f "$_dl_inst_root/.loom/logs/guard-decisions.log"
make_input "rm -rf /" "$_dl_nonrepo" | \
    env LOOM_GUARD_DECISION_LOG=1 CLAUDE_PROJECT_DIR="$_dl_inst_root" \
        "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh" >/dev/null 2>&1 || true
if [[ "$(_dl_last_decision "$_dl_inst_root/.loom/logs/guard-decisions.log")" == "deny" ]]; then
    dl_assert "#16394: installed layout logs to the consumer's .loom/logs/ via CLAUDE_PROJECT_DIR too" 0
else
    dl_assert "#16394: installed layout logs to the consumer's .loom/logs/ via CLAUDE_PROJECT_DIR too" 1 \
        "record: $(tail -1 "$_dl_inst_root/.loom/logs/guard-decisions.log" 2>/dev/null)"
fi

# (m) #16394: a READ-ONLY hooks tree — the linked-install shape, where
# `.loom/hooks` is a symlink into a host install nothing may write to — still
# logs the DECISION record and the ERROR record to the consumer, the decision
# itself is unchanged, and nothing appears under the host tree.
_dl_host_root="$(mktemp -d)"
_dl_host="$_dl_host_root/missing link root/loom/versions/0.20.68"
mkdir -p "$_dl_host/hooks" "$_dl_host/scripts/lib"
cp "$GUARD" "$_dl_host/hooks/guard-destructive-generic.sh"
cp "$_dl_resolver" "$_dl_host/scripts/lib/config-resolver.sh" 2>/dev/null || true
chmod -R a-w "$_dl_host"
_dl_consumer="$(mktemp -d)"
mkdir -p "$_dl_consumer/.loom"
ln -s "$_dl_host/hooks" "$_dl_consumer/.loom/hooks"
_dl_host_before="$(_dl_entries_under "$_dl_host")"
_dl_out="$(make_input "rm -rf /" "$_dl_nonrepo" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_PROJECT_ROOT="$_dl_consumer" \
        "$_dl_consumer/.loom/hooks/guard-destructive-generic.sh" 2>/dev/null)" || true
make_input "rm -rf /" "/nonexistent-cwd-16394" | \
    env LOOM_GUARD_DECISION_LOG=1 LOOM_PROJECT_ROOT="$_dl_consumer" \
        "$_dl_consumer/.loom/hooks/guard-destructive-generic.sh" >/dev/null 2>&1 || true
if [[ "$(_dl_last_decision "$_dl_consumer/.loom/logs/guard-decisions.log")" == "deny" ]] \
    && grep -q "cwd does not exist" "$_dl_consumer/.loom/logs/hook-errors.log" 2>/dev/null; then
    dl_assert "#16394: read-only linked hooks tree — decision AND error records land in the consumer's .loom/logs/" 0
else
    dl_assert "#16394: read-only linked hooks tree — decision AND error records land in the consumer's .loom/logs/" 1 \
        "decision: $(_dl_last_decision "$_dl_consumer/.loom/logs/guard-decisions.log"); errors: $(cat "$_dl_consumer/.loom/logs/hook-errors.log" 2>/dev/null)"
fi
if [[ "$(printf '%s' "$_dl_out" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)" == "deny" ]]; then
    dl_assert "#16394: read-only linked hooks tree — the deny decision itself is unchanged" 0
else
    dl_assert "#16394: read-only linked hooks tree — the deny decision itself is unchanged" 1 "out=$_dl_out"
fi
_dl_host_after="$(_dl_entries_under "$_dl_host")"
if [[ "$_dl_host_after" == "$_dl_host_before" && ! -e "$_dl_host/logs" ]]; then
    dl_assert "#16394: read-only linked hooks tree — nothing is written or created under the hooks tree" 0
else
    dl_assert "#16394: read-only linked hooks tree — nothing is written or created under the hooks tree" 1 \
        "entries before=$_dl_host_before after=$_dl_host_after"
fi

# (n) #16394: with neither env var set, the git fork that resolves the consumer
# root is LAZY — it lives inside _loom_hook_log_dir(), reachable only from
# log_hook_error() / log_guard_decision(). The #3687 read-only fast path never
# logs, so it must never reach that function: pinned on the bash -x trace,
# which names the function (a PATH shim could not tell this fork from the
# champion-state `git rev-parse` the guard already runs before the fast path,
# #13180). The full path (which does log) shows the trace can see it.
_dl_trace="$(make_input "git status" "$_dl_nonrepo" | \
    env -u LOOM_PROJECT_ROOT -u CLAUDE_PROJECT_DIR LOOM_GUARD_DECISION_LOG=1 HOME="$_dl_home" \
        bash -x "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh" 2>&1 >/dev/null)" || true
if [[ "$_dl_trace" != *"+ _loom_hook_log_dir"* && "$_dl_trace" != *"+ log_hook_error "* && "$_dl_trace" != *"+ log_guard_decision "* ]]; then
    dl_assert "#16394: the read-only fast path never resolves the log dir (lazy consumer-root resolution, no log write)" 0
else
    dl_assert "#16394: the read-only fast path never resolves the log dir (lazy consumer-root resolution, no log write)" 1 \
        "$(printf '%s\n' "$_dl_trace" | grep -E '^\+ (_loom_hook_log_dir|log_hook_error|log_guard_decision) ' | head -3)"
fi
_dl_trace="$(make_input "rm -rf /" "$_dl_nonrepo" | \
    env -u LOOM_PROJECT_ROOT -u CLAUDE_PROJECT_DIR LOOM_GUARD_DECISION_LOG=1 HOME="$_dl_home" \
        bash -x "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh" 2>&1 >/dev/null)" || true
if [[ "$_dl_trace" == *"+ _loom_hook_log_dir"* ]]; then
    dl_assert "fixture: a logging (non-fast-path) run does resolve the consumer root lazily" 0
else
    dl_assert "fixture: a logging (non-fast-path) run does resolve the consumer root lazily" 1 "function never reached"
fi

# (o) #16394: neither env var set — from a NON-repo cwd the log goes to
# $HOME/.loom/logs; from inside a linked WORKTREE it goes to the main
# checkout's .loom/logs. Never under SCRIPT_DIR.
( cd "$_dl_nonrepo" && make_input "rm -rf /" "$_dl_nonrepo" | \
    env -u LOOM_PROJECT_ROOT -u CLAUDE_PROJECT_DIR LOOM_GUARD_DECISION_LOG=1 HOME="$_dl_home" \
        "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh" >/dev/null 2>&1 ) || true
if [[ "$(_dl_last_decision "$_dl_home/.loom/logs/guard-decisions.log")" == "deny" ]] \
    && [[ ! -e "$_dl_inst_root/.loom/hooks/logs" ]]; then
    dl_assert "#16394: no env, non-repo cwd — logs to \$HOME/.loom/logs, never under the hooks dir" 0
else
    dl_assert "#16394: no env, non-repo cwd — logs to \$HOME/.loom/logs, never under the hooks dir" 1 \
        "record: $(_dl_last_decision "$_dl_home/.loom/logs/guard-decisions.log")"
fi
_dl_main="$(mktemp -d)"
git -C "$_dl_main" init -q
git -C "$_dl_main" -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m init
git -C "$_dl_main" worktree add -q "$_dl_main-wt" -b wt 2>/dev/null
( cd "$_dl_main-wt" && make_input "rm -rf /" "$_dl_main-wt" | \
    env -u LOOM_PROJECT_ROOT -u CLAUDE_PROJECT_DIR LOOM_GUARD_DECISION_LOG=1 HOME="$_dl_home" \
        "$_dl_inst_root/.loom/hooks/guard-destructive-generic.sh" >/dev/null 2>&1 ) || true
if [[ "$(_dl_last_decision "$_dl_main/.loom/logs/guard-decisions.log")" == "deny" ]] \
    && [[ ! -e "$_dl_main-wt/.loom" ]]; then
    dl_assert "#16394: no env, inside a linked worktree — logs to the MAIN checkout's .loom/logs" 0
else
    dl_assert "#16394: no env, inside a linked worktree — logs to the MAIN checkout's .loom/logs" 1 \
        "main record: $(_dl_last_decision "$_dl_main/.loom/logs/guard-decisions.log")"
fi

for _dl_fixture in "$_dl_src_root" "$_dl_inst_root" "$_dl_nonrepo" "$_dl_home" "$_dl_consumer" "$_dl_main" "$_dl_main-wt" "$_dl_host_root"; do
    if [[ -n "$_dl_fixture" && "$_dl_fixture" != "/" && -d "$_dl_fixture" ]]; then
        chmod -R u+w "$_dl_fixture" 2>/dev/null || true
        rm -rf "$_dl_fixture"
    fi
done

echo ""

echo -e "${YELLOW}--- Toggle-naming lines in ask/deny messages (#10434) ---${NC}"
# =========================================================================
# Toggleable categories name the env var (Claude Code settings "env") and the
# config key; none suggests an inline env prefix; floor denials name no toggle.
assert_ask_reason_matches "#10434: cloud-cli ask names LOOM_GUARD_CLOUD and guards.cloudCli" \
    "aws ec2 terminate-instances --instance-ids i-1234" \
    'Toggle: set LOOM_GUARD_CLOUD=0 in Claude Code settings "env", or "guards.cloudCli": false in .loom/config.json'
assert_deny_reason_matches "#10434: sql-ddl deny names LOOM_GUARD_SQL and guards.sqlDdl" \
    "psql -c 'DROP TABLE users;'" \
    'Toggle: set LOOM_GUARD_SQL=0 .*"guards.sqlDdl": false'
_t_out=$(run_guard "aws ec2 terminate-instances --instance-ids i-1234" || true)
_t_reason=$(echo "$_t_out" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty')
if grep -qE '(^|[[:space:]])LOOM_GUARD_[A-Z_]+=[^[:space:]]+ (aws|git|rm|psql)' <<<"$_t_reason"; then
    dl_assert "#10434: message never suggests an inline env prefix" 1 "$_t_reason"
else
    dl_assert "#10434: message never suggests an inline env prefix" 0
fi
_t_out=$(run_guard "gh repo delete myrepo --yes" || true)
_t_reason=$(echo "$_t_out" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty')
if grep -q 'Toggle:' <<<"$_t_reason"; then
    dl_assert "#10434: ungated-floor denial names no toggle" 1 "$_t_reason"
else
    dl_assert "#10434: ungated-floor denial names no toggle" 0
fi
echo ""

# =========================================================================

print_summary
