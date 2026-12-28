#!/usr/bin/env bash
# Test suite for the guard-destructive.sh DISPATCHER (issue #4041, #4894, #5916, #5974, #17473).
#
# Usage: ./tests/hooks/test-guard-destructive-dispatcher.sh
#
# guard-destructive.sh is a thin dispatcher that chooses which generic guard to
# run at runtime, requiring ALL FOUR of the following probes to pass before it
# defers to the canonical Repo Skills guard (#4894, #5916, #5974):
#   1. VERSION probe — the canonical guard (.claude/skills/repo/hooks/
#      guard-destructive.sh) exists AND carries the `repo#29` marker.
#   2. CAPABILITY probe (b) — the canonical guard ALSO carries the
#      `worktree-write-confinement` decision tag, i.e. it actually implements
#      the Loom-only Bash-tool write-confinement category (issue #4178), not
#      just the unrelated repo#29 curl-pipe fix.
#   3. CAPABILITY probe (c, #5916) — the canonical guard ALSO carries BOTH the
#      `--comment|--search` AND `--arg|--argjson` regex-alternation substrings,
#      i.e. it masks `gh --search` and `jq --arg`/`--argjson` quoted values
#      before the catastrophic/ask substring scans (the #5797/#5803/#5809 fix),
#      not just the version/write-confinement fixes.
#   4. CAPABILITY probe (d, #5974) — the canonical guard ALSO carries the
#      `gh-comment-body-literal-at` decision tag, i.e. it actually ports the
#      ungated hard deny on `gh pr comment`/`gh issue comment --body @path`
#      (issue #4523), not just the unrelated version/write-confinement/
#      search-mask fixes.
# If any probe fails, the dispatcher falls back to the vendored generic
# guard (guard-destructive-generic.sh) shipped alongside it, which always
# carries all four.
#
# Before #4894 only the version probe existed, so a canonical guard that
# picked up `repo#29` WITHOUT write-confinement (Repo Skills 0.7.0) was
# exec'd anyway and the Bash-tool worktree-isolation category silently
# stopped running. Cases 6-7 below are the regression tests for that gap.
# Before #5916 only probes (a)-(b) existed, so a canonical guard that picked up
# `repo#29` and write-confinement WITHOUT the search/jq masking fix was exec'd
# anyway and false-DENYed commands like `gh issue list --search "..." --jq
# '... | ...'`. Cases 8-9 below are the regression/positive tests for that gap.
# Before #5974 only probes (a)-(c) existed, so a canonical guard that picked up
# `repo#29`, write-confinement, and search/jq masking WITHOUT the `--body
# @path` literal-string hard deny was exec'd anyway and silently dropped that
# protection. Cases 10-11 below are the regression tests for that gap.
#
# These tests build an isolated fake repo tree, drop the real dispatcher +
# vendored generic into <repo>/.loom/hooks/, and stub the canonical guard so we
# can assert which one the dispatcher execs across the marker-present / marker-
# absent / canonical-absent cases. Exit 0 = all pass, 1 = failures.
#
# The dispatcher defines the probes for the installers and resync (#17473).
# The subset matrix at the end runs every combination of its markers.

set -uo pipefail

# Every case but 15 tests the choice between the bash guards. Case 15 (#17242)
# selects the engine itself, with a stub daemon.
export LOOM_GUARD_ENGINE=bash
unset REPO_GUARD_ENGINE

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
DISPATCHER_SRC="$REPO_ROOT/defaults/hooks/guard-destructive.sh"
GENERIC_SRC="$REPO_ROOT/defaults/hooks/guard-destructive-generic.sh"

# shellcheck source=../../defaults/scripts/lib/guard-probes.sh
source "$REPO_ROOT/defaults/scripts/lib/guard-probes.sh" || exit 1
_guard_dispatcher_matches_probes "$DISPATCHER_SRC" || {
    echo "Dispatcher fixture does not match the shared probe definition" >&2
    exit 1
}
N_MARKERS="${#LOOM_CANONICAL_GUARD_MARKERS[@]}"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m'
PASS=0
FAIL=0

check() {
  local desc="$1" expected="$2" actual="$3"
  if [[ "$expected" == "$actual" ]]; then
    echo -e "  ${GREEN}PASS${NC}: $desc"
    PASS=$((PASS + 1))
  else
    echo -e "  ${RED}FAIL${NC}: $desc (expected '$expected', got '$actual')"
    FAIL=$((FAIL + 1))
  fi
}

# A dangerous payload assembled so no literal appears in this file (which would
# trip a running guard when the file is edited/scanned elsewhere).
DANGER="rm -r""f /"

# Each engine appends its name here when it starts (#17680), so a run whose
# output the dispatcher discards still counts. run_dispatcher empties it.
ENGINE_RUNS="$(mktemp)"
export ENGINE_RUNS
trap 'rm -f "$ENGINE_RUNS"' EXIT

# The real vendored engine, recording its run on line 2.
stage_vendored() { # <hooks-dir>
  {
    head -n 1 "$GENERIC_SRC"
    echo 'echo vendored >> "$ENGINE_RUNS"'
    tail -n +2 "$GENERIC_SRC"
  } > "$1/guard-destructive-generic.sh"
  chmod +x "$1/guard-destructive-generic.sh"
}

# Build an isolated fake repo; returns its path on stdout.
#
# Stage just the two hooks. The compatibility check lives in the dispatcher.
stage_dispatcher() { # <hooks-dir>
  local hooks_dir="$1"
  mkdir -p "$hooks_dir"
  cp "$DISPATCHER_SRC" "$hooks_dir/guard-destructive.sh"
  chmod +x "$hooks_dir/guard-destructive.sh"
  stage_vendored "$hooks_dir"
}

make_repo() {
  local repo
  repo="$(mktemp -d)"
  mkdir -p "$repo/.claude/skills/repo/hooks"
  stage_dispatcher "$repo/.loom/hooks"
  printf '%s' "$repo"
}

# Stub canonical guard carrying every shared marker EXCEPT the ones named
# (#17473). With no names it is exactly "a canonical guard with the whole probe
# list"; with one or more it is a build that lacks precisely those.
write_canonical() { # <repo> [omit-marker ...]
  local repo="$1"
  shift
  local marker
  {
    echo '#!/usr/bin/env bash'
    for marker in "${LOOM_CANONICAL_GUARD_MARKERS[@]}"; do
      [[ " $* " == *" $marker "* ]] || echo "# marker: $marker"
    done
    echo 'echo canonical >> "$ENGINE_RUNS"'
    echo 'echo CANON-RAN'
    echo 'exit 0'
  } > "$repo/.claude/skills/repo/hooks/guard-destructive.sh"
  chmod +x "$repo/.claude/skills/repo/hooks/guard-destructive.sh"
}

# Same as make_repo, but ALSO a real git repo carrying a Loom-managed worktree
# fixture (<repo>/.loom/worktrees/issue-1/.loom-managed) — the shape
# guard-destructive-generic.sh's write-confinement category needs to derive a
# main-checkout root via `git rev-parse --git-common-dir` and see at least one
# managed worktree. Used by the #4894 capability-probe regression cases below.
make_repo_gitwt() {
  local repo
  repo="$(make_repo)"
  # Canonicalize (mktemp -d can return a macOS /var/folders symlink whose real
  # target is /private/var/folders; the guard's git-resolved root is always
  # the symlink-resolved form, so comparisons must start from the same form).
  local real_repo
  real_repo="$(cd "$repo" && pwd -P)"
  if [[ "$real_repo" != "$repo" ]]; then
    rm -rf "$repo"
    repo="$real_repo"
    mkdir -p "$repo/.claude/skills/repo/hooks"
    stage_dispatcher "$repo/.loom/hooks"
  fi
  git -C "$repo" init -q >/dev/null 2>&1
  mkdir -p "$repo/.loom/worktrees/issue-1/src" "$repo/defaults/hooks"
  : > "$repo/.loom/worktrees/issue-1/.loom-managed"
  printf '%s' "$repo"
}

# Run the dispatcher in $1 with command $2; print its stdout.
run_dispatcher() {
  local repo="$1" cmd="$2"
  : > "$ENGINE_RUNS"
  printf '{"tool_input":{"command":"%s"},"cwd":"%s"}\n' "$cmd" "$repo" \
    | LOOM_PROJECT_ROOT="$repo" bash "$repo/.loom/hooks/guard-destructive.sh" 2>/dev/null
}

# Same as run_dispatcher, but JSON-encodes $2 via jq -n so a command containing
# literal double/single quotes (e.g. Case 9's `gh --search "..." --jq '...'`)
# round-trips safely instead of corrupting the hand-built JSON above.
run_dispatcher_json() {
  local repo="$1" cmd="$2"
  jq -n --arg cmd "$cmd" --arg cwd "$repo" \
    '{tool_input: {command: $cmd}, cwd: $cwd}' \
    | LOOM_PROJECT_ROOT="$repo" bash "$repo/.loom/hooks/guard-destructive.sh" 2>/dev/null
}

# engine_of_out <stdout of the last run_dispatcher> -> the engine that decided
# for DANGER: canonical (the stub's sentinel), vendored (a deny), blocked (the
# dispatcher's own deny because no engine can run, #17668), none (no engine ran
# and no decision) or MULTI (more than one ran, whether or not each one
# answered). Anything else, such as an engine that ran and gave no answer, is
# spelled out.
engine_of_out() {
  local out="$1" runs canonical vendored
  runs="$(paste -sd, "$ENGINE_RUNS")"
  if [[ -z "$runs" ]] && grep -q 'No generic command guard can run' <<<"$out"; then
    echo blocked
    return
  fi
  canonical="$(grep -o 'CANON-RAN' <<<"$out" | grep -c . || true)"
  vendored="$(grep -oE '"permissionDecision"[[:space:]]*:[[:space:]]*"deny"' <<<"$out" | grep -c . || true)"
  case "$runs $canonical $vendored" in
    *,*) echo MULTI ;;
    "canonical 1 0") echo canonical ;;
    "vendored 0 1") echo vendored ;;
    " 0 0") echo none ;;
    *) echo "ran [$runs], answers: $canonical canonical, $vendored vendored" ;;
  esac
}

# --- Case 1: canonical absent → vendored generic denies the dangerous payload ---
echo "Case 1: canonical absent → vendored generic runs"
REPO="$(make_repo)"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "dangerous payload denied via vendored generic" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
OUT="$(run_dispatcher "$REPO" "ls -la")"
check "benign command allowed (empty output)" "" "$OUT"
rm -rf "$REPO"

# --- Case 2: canonical present but NO marker → still uses vendored generic ---
echo "Case 2: canonical present without repo#29 marker → vendored generic runs"
REPO="$(make_repo)"
printf '#!/usr/bin/env bash\necho CANON-RAN\nexit 0\n' \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "canonical without marker is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "dangerous payload still denied via vendored generic" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# --- Case 3: canonical present WITH ALL FOUR markers → dispatcher execs canonical ---
echo "Case 3: canonical present with repo#29 marker, write-confinement marker, search/jq-mask markers, AND body-literal-at marker → canonical runs"
REPO="$(make_repo)"
# assemble the marker so this file itself has no literal 'repo#29' token
MARK="repo#""29"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\n# masks --comment|--search and --arg|--argjson\n# denies gh-comment-body-literal-at\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "canonical guard is exec'd (all four probes pass)" "CANON-RAN" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
rm -rf "$REPO"

# --- Case 8: canonical has repo#29 + write-confinement but NOT search/jq-mask markers (#5916) → still vendored ---
# This is the exact real-world shape that motivated #5916: as of this writing
# rjwalters/repo has not ported the #5797/#5803/#5809 search/jq masking fix
# upstream, so a canonical guard can pass probes (a) and (b) yet still
# false-DENY `gh --search`/`jq --arg`/`--argjson` commands. Probe (c) closes
# this the same way probe (b) closed the #4894 gap.
echo "Case 8: canonical has repo#29 + write-confinement markers but NOT search/jq-mask markers → vendored generic runs (#5916)"
REPO="$(make_repo)"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "canonical WITHOUT search/jq-mask markers is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "dangerous payload still denied via vendored generic" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# --- Case 9: regression AC (#5916) — search/jq-mask capability gap must not defeat #5797/#5803/#5809 ---
# With a canonical guard that carries repo#29 + write-confinement but NOT the
# search/jq-mask markers (today's real-world Repo Skills shape), the
# dispatcher's own issue-#5916 repro command — a `gh --search` value followed
# by a trailing single-quoted `jq --jq`/`.[] | .number` argument — must ALLOW
# through the dispatcher, proving the vendored fallback's already-fixed
# strip_literal_text() ran, not the stub canonical guard.
echo "Case 9: search/jq-mask capability-gap canonical guard → gh --search + jq pipe command still allowed through dispatcher (#5916 regression)"
REPO="$(make_repo)"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
SEARCH_CMD='gh issue list --search "docker system prune" --jq '"'"'.[] | .number'"'"''
OUT="$(run_dispatcher_json "$REPO" "$SEARCH_CMD")"
check "search/jq-mask capability-gap canonical guard is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "gh --search + jq pipe command allowed (not denied) via vendored generic's masking fix" "" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# --- Case 10: canonical has probes (a)-(c) but NOT the body-literal-at marker (#5974) → still vendored ---
# This is the exact real-world shape #5974 identified: a canonical guard can
# satisfy the version, write-confinement, and search/jq-mask probes yet never
# have ported the `--body @path` literal-string hard deny (issue #4523), so
# the dispatcher used to exec it anyway and silently drop that protection.
echo "Case 10: canonical has repo#29 + write-confinement + search/jq-mask markers but NOT the body-literal-at marker → vendored generic runs (#5974)"
REPO="$(make_repo)"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\n# masks --comment|--search and --arg|--argjson\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "canonical WITHOUT body-literal-at marker is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "dangerous payload still denied via vendored generic" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# --- Case 11: regression AC (#5974) — body-literal-at capability gap must not defeat #4523 ---
# With a canonical guard that carries probes (a)-(c) but NOT the
# body-literal-at marker (a plausible future real-world Repo Skills shape once
# it eventually ports probes (a)-(c) without also porting issue #4523's
# --body @path rule), a `gh pr comment --body @/some/path.txt`-shaped command
# run through the dispatcher must still deny — proving the vendored
# fallback's --body @path hard deny ran, not the stub canonical guard.
echo "Case 11: body-literal-at capability-gap canonical guard → 'gh pr comment --body @path' still denies through dispatcher (#5974 regression)"
REPO="$(make_repo)"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\n# masks --comment|--search and --arg|--argjson\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
BODY_AT_CMD='gh pr comment 123 --body @/some/path.txt'
OUT="$(run_dispatcher_json "$REPO" "$BODY_AT_CMD")"
check "body-literal-at capability-gap canonical guard is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "'gh pr comment --body @path' still denied via vendored generic's literal-string hard deny" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# --- Case 6: canonical has repo#29 but NOT write-confinement (#4894) → still vendored ---
# This is the exact Repo Skills 0.7.0 shape that motivated #4894: the version
# probe alone used to be sufficient, so the dispatcher would exec a canonical
# guard that never implements the Loom-only Bash-tool write-confinement
# category, silently dropping that coverage. The capability probe closes this.
echo "Case 6: canonical has repo#29 marker but NOT the write-confinement marker → vendored generic runs (#4894)"
REPO="$(make_repo)"
printf '#!/usr/bin/env bash\n# fixed per %s\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "canonical WITHOUT write-confinement marker is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "dangerous payload still denied via vendored generic" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# --- Case 7: regression AC (#4894) — capability gap must not defeat #4178 ---
# With a canonical guard that carries the version marker but NOT the
# write-confinement marker (the Repo Skills 0.7.0 shape), AND a Loom-managed
# worktree present, a Bash-tool write into the main checkout must still
# produce a deny — proving the vendored fallback's real write-confinement
# category ran, not the stub canonical guard.
echo "Case 7: capability-gap canonical guard + managed worktree present → Bash-tool write to main checkout still denies (#4894 regression)"
REPO="$(make_repo_gitwt)"
printf '#!/usr/bin/env bash\n# fixed per %s\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "echo hi > $REPO/defaults/hooks/f.sh")"
check "capability-gap canonical guard is NOT run" "" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
check "Bash-tool write to main checkout still denied (worktree-write-confinement, #4178)" \
  "deny" \
  "$(printf '%s' "$OUT" | jq -r '.hookSpecificOutput.permissionDecision' 2>/dev/null)"
rm -rf "$REPO"

# check_no_engine <label> <stdout> <expected problem>: the dispatcher denies with
# ONE valid PreToolUse document naming the problem, the repair and the way out.
check_no_engine() {
  local label="$1" out="$2" problem="$3" reason
  check "$label: one valid PreToolUse deny on stdout" "PreToolUse deny" \
    "$(jq -rs 'if length == 1 then .[0].hookSpecificOutput | "\(.hookEventName) \(.permissionDecision)" else "\(length) documents" end' <<<"$out" 2>/dev/null)"
  reason="$(jq -r '.hookSpecificOutput.permissionDecisionReason' <<<"$out" 2>/dev/null)"
  local want
  for want in "$problem" ".loom/scripts/resync-installed.sh" "LOOM_GUARD_WIRING_FAILOPEN=1"; do
    check "$label: the reason names '$want'" "yes" "$([[ "$reason" == *"$want"* ]] && echo yes || echo no)"
  done
}

# --- Case 4: neither guard available → deny, never a silent allow (#17668) ---
echo "Case 4: no guard available → deny that names the problem and the repair (#17668)"
REPO="$(mktemp -d)"
mkdir -p "$REPO/.loom/hooks"
cp "$DISPATCHER_SRC" "$REPO/.loom/hooks/guard-destructive.sh"
chmod +x "$REPO/.loom/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
RC=$?
check_no_engine "no guard" "$OUT" "there is no Repo Skills guard"
check "no guard → exit 0" "0" "$RC"
OUT="$(LOOM_GUARD_WIRING_FAILOPEN=1 run_dispatcher "$REPO" "$DANGER")"
check "LOOM_GUARD_WIRING_FAILOPEN=1: allowed, with a warning on stdout" "null yes" \
  "$(jq -r '"\(.hookSpecificOutput.permissionDecision) \(if (.systemMessage | contains("No generic command guard can run")) then "yes" else "no" end)"' <<<"$OUT" 2>/dev/null)"
# An empty script exits 0 with no decision, so it is not an engine either.
: > "$REPO/.loom/hooks/guard-destructive-generic.sh"
check_no_engine "empty vendored guard" "$(run_dispatcher "$REPO" "$DANGER")" "there is no Repo Skills guard"
rm -f "$REPO/.loom/hooks/guard-destructive-generic.sh"
mkdir "$REPO/.loom/hooks/guard-destructive-generic.sh"
check_no_engine "a directory in its place" "$(run_dispatcher "$REPO" "$DANGER")" "there is no Repo Skills guard"
rm -rf "$REPO"


# --- Case 5: machine-level layout (Epic #3835 Phase 5, #4262) --------------
# When the dispatcher runs from a checkout (SCRIPT_DIR does NOT sit at
# <repo>/.loom/hooks), the SCRIPT_DIR-relative "../../" resolution would point
# outside the consuming repo entirely. The user-scope command wrapper
# resolves the repo root itself and passes it via LOOM_PROJECT_ROOT — confirm
# the dispatcher prefers that over its SCRIPT_DIR-relative fallback.
echo "Case 5: LOOM_PROJECT_ROOT env fallback resolves canonical guard from a checkout-shaped SCRIPT_DIR"
CHECKOUT="$(mktemp -d)"
stage_dispatcher "$CHECKOUT/defaults/hooks"
REPO="$(mktemp -d)"
mkdir -p "$REPO/.claude/skills/repo/hooks"
MARK="repo#""29"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\n# masks --comment|--search and --arg|--argjson\n# denies gh-comment-body-literal-at\necho CANON-RAN\nexit 0\n' "$MARK" \
  > "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
OUT="$(printf '{"tool_input":{"command":"%s"},"cwd":"%s"}\n' "$DANGER" "$REPO" \
  | LOOM_PROJECT_ROOT="$REPO" bash "$CHECKOUT/defaults/hooks/guard-destructive.sh" 2>/dev/null)"
check "canonical guard resolved via LOOM_PROJECT_ROOT (checkout-shaped SCRIPT_DIR, all four probes pass)" "CANON-RAN" \
  "$(printf '%s' "$OUT" | grep -o 'CANON-RAN' | head -1)"
rm -rf "$CHECKOUT" "$REPO"

# During the first upgrade an older resync can remove the vendored engine
# before it renames the dispatcher into place. With only the dispatcher
# installed, it must distinguish a compatible canonical guard from one
# missing a required capability.
echo "Case 13: the dispatcher verifies a compatible canonical guard on its own (#17473)"
REPO="$(make_repo)"
rm -f "$REPO/.loom/hooks/guard-destructive-generic.sh"
write_canonical "$REPO"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
RC=$?
check "first upgrade: exactly one engine, the compatible canonical guard" "canonical" "$(engine_of_out "$OUT")"
check "first upgrade: exit 0" "0" "$RC"
rm -rf "$REPO"

echo "Case 13b: an incompatible canonical guard stays unexecuted without the vendored engine (#17473)"
REPO="$(make_repo)"
rm -f "$REPO/.loom/hooks/guard-destructive-generic.sh"
write_canonical "$REPO" 'gh-comment-body-literal-at'
OUT="$(run_dispatcher "$REPO" "$DANGER")"
RC=$?
check "first upgrade: the incompatible canonical guard never runs" "blocked" "$(engine_of_out "$OUT")"
check_no_engine "first upgrade" "$OUT" "lacks a check Loom requires"
check "first upgrade: existing no-engine exit status" "0" "$RC"
stage_vendored "$REPO/.loom/hooks"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "restored fallback: the vendored guard decides" "vendored" "$(engine_of_out "$OUT")"
rm -rf "$REPO"

# Linked Repo Skills (#17668): `.claude/skills/repo` is a committed symlink, so
# the guard behind it changes, or disappears, without any change to the repo.
echo "Case 13c: a linked canonical guard without the vendored engine (#17668)"
REPO="$(make_repo)"
rm -f "$REPO/.loom/hooks/guard-destructive-generic.sh"
CHANNEL="$(mktemp -d)"
mv "$REPO/.claude/skills/repo" "$CHANNEL/repo"
ln -s "$CHANNEL/repo" "$REPO/.claude/skills/repo"
write_canonical "$REPO"
check "compatible version behind the link: it decides" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
write_canonical "$REPO" 'gh-comment-body-literal-at'
check_no_engine "version behind the link lacks a marker" "$(run_dispatcher "$REPO" "$DANGER")" "lacks a check Loom requires"
rm -rf "$CHANNEL"
check_no_engine "dangling link" "$(run_dispatcher "$REPO" "$DANGER")" "leads to no guard on this machine"
stage_vendored "$REPO/.loom/hooks"
check "dangling link with the vendored engine: it decides" "vendored" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
rm -rf "$REPO"

# Control: the list is satisfiable, and by the vendored engine itself. Placed
# as the canonical guard, guard-destructive-generic.sh carries every marker —
# the premise behind "the vendored fallback always carries all of them".
echo "Control: the vendored engine itself passes every shared marker"
REPO="$(make_repo)"
cp "$GENERIC_SRC" "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
check "vendored engine as the canonical guard reads as compatible" "compatible" \
  "$(_canonical_guard_compatible "$REPO/.claude/skills/repo/hooks/guard-destructive.sh" && echo compatible || echo incompatible)"
rm -rf "$REPO"

# Control: "exactly one engine" must count runs, not answers (#17680). Each
# dispatcher here first runs the other engine and discards its output.
echo "Control: a second engine run with its output discarded reads as MULTI (#17680)"
REPO="$(make_repo)"
write_canonical "$REPO"
sed 's|^\( *\)_run_bash_guard "$CANONICAL_GUARD"$|\1bash "$VENDORED_GUARD" </dev/null >/dev/null 2>\&1; &|' \
  "$DISPATCHER_SRC" > "$REPO/.loom/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "silent vendored run before the canonical guard: only one answer" "CANON-RAN" "$OUT"
check "silent vendored run before the canonical guard: MULTI" "MULTI" "$(engine_of_out "$OUT")"
write_canonical "$REPO" 'gh-comment-body-literal-at'
sed 's|^\( *\)_run_bash_guard "$VENDORED_GUARD"$|\1bash "$CANONICAL_GUARD" </dev/null >/dev/null 2>\&1; &|' \
  "$DISPATCHER_SRC" > "$REPO/.loom/hooks/guard-destructive.sh"
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "silent canonical run before the vendored guard: MULTI" "MULTI" "$(engine_of_out "$OUT")"
rm -rf "$REPO"

# Subset matrix: every subset of the shared list, built from the list itself
# (2^N stubs; a marker added to the dispatcher extends this automatically). Only
# the complete set may be exec'd; every other subset must route to the vendored
# engine — and every subset, complete or not, must leave exactly ONE engine.
echo "Subset matrix: every subset of the shared marker list (#17473)"
REPO="$(make_repo)"
matrix_fail=0
first_failure=""
mask=0
while (( mask < (1 << N_MARKERS) )); do
  omit=()
  for ((i = 0; i < N_MARKERS; i++)); do
    if (( (mask & (1 << i)) == 0 )); then omit+=("${LOOM_CANONICAL_GUARD_MARKERS[i]}"); fi
  done
  write_canonical "$REPO" ${omit[@]+"${omit[@]}"}
  OUT="$(run_dispatcher "$REPO" "$DANGER")"
  engine="$(engine_of_out "$OUT")"
  if (( ${#omit[@]} == 0 )); then want=canonical; else want=vendored; fi
  if [[ "$engine" != "$want" ]]; then
    matrix_fail=$((matrix_fail + 1))
    [[ -n "$first_failure" ]] || first_failure="a guard lacking [${omit[*]-}] got '$engine', want '$want'"
  fi
  mask=$((mask + 1))
done
rm -rf "$REPO"
check "$((1 << N_MARKERS)) subsets: complete set exec'd, every other subset falls back, never none or MULTI" "0" "$matrix_fail"
[[ -z "$first_failure" ]] || echo "    first failure: $first_failure"

# guards.genericGuard: "vendored" keeps a repository on the engine Loom ships,
# whatever Repo Skills install it carries (#17633). The canonical guard is
# reached through a symlink, as a committed linked-mode `.claude/skills/repo` is.
make_linked_repo() { # -> repo whose .claude/skills/repo is a link to a full-marker stub
  local repo payload
  repo="$(make_repo)"
  payload="$(mktemp -d)"
  mv "$repo/.claude/skills/repo" "$payload/repo"
  ln -s "$payload/repo" "$repo/.claude/skills/repo"
  write_canonical "$repo"
  printf '%s' "$repo"
}
pin() { # <repo> <file> <json>
  mkdir -p "$(dirname "$1/$2")"
  printf '%s\n' "$3" > "$1/$2"
}
echo "Case 14: guards.genericGuard vendored + compatible linked canonical guard → vendored generic runs (#17633)"
REPO="$(make_linked_repo)"
check "no key: the linked canonical guard is the one engine" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
pin "$REPO" .loom/config.json '{"guards":{"forceScope":"protected","genericGuard":"auto"}}'
check "any other value: still the canonical guard" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
pin "$REPO" .loom/config.json '{"note":"genericGuard vendored","guards":{"forceScope":"protected"}}'
check "the words outside the key/value pair: still the canonical guard" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
pin "$REPO" .loom/config.json '{
  "guards": {
    "forceScope": "protected",
    "genericGuard" : "vendored"
  }
}'
OUT="$(run_dispatcher "$REPO" "$DANGER")"
check "pinned in .loom/config.json: exactly one engine, the vendored guard" "vendored" "$(engine_of_out "$OUT")"
check "pinned: benign command allowed with no canonical output" "" "$(run_dispatcher "$REPO" "ls -la")"
pin "$REPO" .loom-project/project.json '{"guards":{"genericGuard":"auto"}}'
check ".loom-project/project.json names the key first and decides" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
pin "$REPO" .loom-project/project.json '{"guards":{"genericGuard":"vendored"}}'
pin "$REPO" .loom/config.json '{}'
check "pinned in .loom-project/project.json alone: the vendored guard" "vendored" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"

# Only guards.genericGuard in valid JSON counts (<label> <expected> <config> [<project tier>]).
pin_case() {
  rm -rf "$REPO/.loom-project"
  pin "$REPO" .loom/config.json "$3"
  [[ -z "${4:-}" ]] || pin "$REPO" .loom-project/project.json "$4"
  check "$1" "$2" "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
}
PINNED='{"guards":{"genericGuard":"vendored"}}'
pin_case "the pair under another key does not pin" canonical '{"example":{"genericGuard":"vendored"}}'
pin_case "truncated JSON does not pin" canonical '{"guards":{"genericGuard":"vendored"'
pin_case "a non-object guards value does not pin" canonical '{"guards":"genericGuard"}'
pin_case "a JSON-escaped value pins" vendored '{"guards":{"genericGuard":"\u0076endored"}}'
pin_case "a JSON-escaped key is not recognized (documented, #17680)" canonical '{"guards":{"\u0067enericGuard":"vendored"}}'
pin_case "two documents, the pin in the first: does not pin (#17680)" canonical "$PINNED {}"
pin_case "two documents, the pin in the second: does not pin (#17680)" canonical "{} $PINNED"
pin_case "a complete pin followed by malformed text does not pin (#17680)" canonical "$PINNED {\"x\":"
pin_case "two documents in the project tier do not mask the pin (#17680)" vendored "$PINNED" '{"guards":{"genericGuard":"auto"}} {}'
pin_case "a note naming the key in the project tier does not mask the pin" vendored "$PINNED" '{"note":"genericGuard"}'
pin_case "the key elsewhere in the project tier does not mask the pin" vendored "$PINNED" '{"x":{"genericGuard":"auto"}}'
pin_case "an invalid project tier does not mask the pin" vendored "$PINNED" '{"guards":{"genericGuard":"auto"'
pin_case "null in the project tier has the key and decides" canonical "$PINNED" '{"guards":{"genericGuard":null}}'
rm -rf "$REPO/.loom-project"

# The hook event on stdin belongs to the engine. This jq drains stdin whenever
# it is given a file, as the config read does.
JQ_DIR="$(mktemp -d)"
cat > "$JQ_DIR/jq" <<EOF
#!/usr/bin/env bash
if [[ -f "\${!#}" ]]; then cat >/dev/null; fi
exec "$(command -v jq)" "\$@"
EOF
chmod +x "$JQ_DIR/jq"
pin "$REPO" .loom/config.json "$PINNED"
check "the config read leaves the hook event for the vendored guard (#17680)" "vendored" \
  "$(engine_of_out "$(PATH="$JQ_DIR:$PATH" run_dispatcher "$REPO" "$DANGER")")"
rm -rf "$JQ_DIR"

echo "Case 14b: pinned, but no usable vendored engine → the compatible canonical guard still decides (#17633)"
# A damaged engine can be a valid script that exits 0 without checking anything
# (#17680). Each is tried with a plain and with a JSON-escaped setting value.
damaged_case() { # <label>; the damaged engine on stdin
  cat > "$REPO/.loom/hooks/guard-destructive-generic.sh"
  pin "$REPO" .loom/config.json "$PINNED"
  check "pinned, vendored engine $1: canonical" "canonical" \
    "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
  pin "$REPO" .loom/config.json '{"guards":{"genericGuard":"\u0076endored"}}'
  check "pinned by an escaped value, vendored engine $1: canonical" "canonical" \
    "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
}
damaged_case "with only a shebang and comments" <<<$'#!/usr/bin/env bash\n# a comment\n# another'
damaged_case "cut to its own leading comment block" < <(awk '!/^#/ { exit } { print }' "$GENERIC_SRC")
damaged_case "cut to its first 1000 lines" < <(head -n 1000 "$GENERIC_SRC")
pin "$REPO" .loom/config.json "$PINNED"
: > "$REPO/.loom/hooks/guard-destructive-generic.sh"
check "pinned, empty vendored engine: canonical, never none" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
rm -f "$REPO/.loom/hooks/guard-destructive-generic.sh"
mkdir "$REPO/.loom/hooks/guard-destructive-generic.sh"
check "pinned, a directory in its place: canonical, never none" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
rmdir "$REPO/.loom/hooks/guard-destructive-generic.sh"
check "pinned, no vendored engine: canonical, never none" "canonical" \
  "$(engine_of_out "$(run_dispatcher "$REPO" "$DANGER")")"
rm -rf "$(dirname "$(readlink "$REPO/.claude/skills/repo")")" "$REPO"

echo "Case 15: guards.engine picks who decides; only exit 10 is a Rust decision (#17242)"
REPO="$(make_repo)"
write_canonical "$REPO"
STUB="$REPO/loom-daemon"
stub_daemon() { # <shell body>; reads stdin first, as the real binary does
  printf '#!/usr/bin/env bash\ncat >/dev/null\n%s\n' "$1" > "$STUB"
  chmod +x "$STUB"
}
# Print what the dispatcher did for DANGER with the stub as the daemon. Extra
# arguments are environment for it; no engine is selected unless one says so.
engine_case() { # <label> <want> [VAR=value ...]
  local label="$1" want="$2" out
  shift 2
  : > "$ENGINE_RUNS"
  out="$(printf '{"tool_input":{"command":"%s"},"cwd":"%s"}\n' "$DANGER" "$REPO" \
    | env -u LOOM_GUARD_ENGINE LOOM_PROJECT_ROOT="$REPO" LOOM_DAEMON_SELF_BIN="$STUB" "$@" \
        bash "$REPO/.loom/hooks/guard-destructive.sh" 2>/dev/null)"
  if [[ "$out" == RUST ]]; then check "$label" "$want" rust; else check "$label" "$want" "$(engine_of_out "$out")"; fi
}
stub_daemon 'echo RUST; exit 10'
engine_case "default: Rust decides, a compatible Repo Skills guard installed" rust
engine_case "LOOM_GUARD_ENGINE=rust" rust LOOM_GUARD_ENGINE=rust
engine_case "LOOM_GUARD_ENGINE=bash" canonical LOOM_GUARD_ENGINE=bash
engine_case "REPO_GUARD_ENGINE wins over LOOM_GUARD_ENGINE" canonical LOOM_GUARD_ENGINE=rust REPO_GUARD_ENGINE=bash
engine_case "an unknown value is an opt-out" canonical LOOM_GUARD_ENGINE=off
pin "$REPO" .loom/config.json '{"guards":{"engine":"bash"}}'
engine_case "guards.engine bash in .loom/config.json" canonical
engine_case "the environment wins over the config" rust LOOM_GUARD_ENGINE=rust
pin "$REPO" .loom-project/project.json '{"guards":{"engine":"rust"}}'
engine_case "the project tier wins over .loom/config.json" rust
pin "$REPO" .loom-project/project.json '{"guards":{"engine":"bash","genericGuard":"vendored"}}'
engine_case "genericGuard still picks between the bash guards" vendored
rm -rf "$REPO/.loom-project" "$REPO/.loom/config.json"
# A run that did not decide goes to the bash guard, with the hook event intact:
# the vendored guard reads it, and denies.
rm -rf "$REPO/.claude"
stub_daemon 'exit 10'
engine_case "exit 10 and no output is an allow" none
stub_daemon 'exit 0'
engine_case "exit 0 (an older binary, or its deadline) is not an allow" vendored
stub_daemon 'echo RUST; exit 0'
engine_case "output without exit 10 is discarded" vendored
engine_case "an INPUT in the environment is not the hook event" vendored LOOM_GUARD_ENGINE=bash INPUT='{}'
stub_daemon 'exit 2'
engine_case "a usage error" vendored
stub_daemon 'kill -KILL $$'
engine_case "a crash" vendored
engine_case "a missing binary" vendored LOOM_DAEMON_SELF_BIN="$REPO/absent"
# On that path a Repo Skills guard must not start its own Rust engine.
mkdir -p "$REPO/.claude/skills/repo/hooks"
write_canonical "$REPO"
sed -i.bak 's/^echo CANON-RAN$/[[ "$REPO_GUARD_ENGINE" == bash ]] \&\& echo CANON-RAN/' \
  "$REPO/.claude/skills/repo/hooks/guard-destructive.sh"
engine_case "the fallback tells a Repo Skills guard to use bash" canonical REPO_GUARD_ENGINE=rust
rm -rf "$REPO"

# One definition means no private copy survives. A marker literal may appear in
# a consumer only in a comment — never in code, where it would be a probe the
# other sites do not share. (The live sites are proven equal by the matrices
# here, in tests/install/test-hooks-preserve.sh and in
# defaults/scripts/tests/test-resync-installed.sh; this also covers
# scripts/install/manifest.sh, whose skip is unreachable today (#4262) and so
# cannot be observed.)
echo "Single source: no consumer carries a marker outside a comment (#17473)"
leaks=""
for site in "$REPO_ROOT/install.sh" "$REPO_ROOT/scripts/install/manifest.sh" \
            "$REPO_ROOT/defaults/scripts/resync-installed.sh"; do
  for marker in "${LOOM_CANONICAL_GUARD_MARKERS[@]}"; do
    while IFS= read -r hit; do
      leaks+="${site#"$REPO_ROOT/"}:$hit"$'\n'
    done < <(grep -nF -- "$marker" "$site" | grep -Ev '^[0-9]+:[[:space:]]*#')
  done
done
check "install.sh, manifest.sh and resync-installed.sh mention a marker in comments only" "" "$leaks"
[[ -z "$leaks" ]] || printf '%s' "$leaks" | sed 's/^/    /'

echo ""
echo "========================================="
echo -e "Results: ${PASS} passed, ${FAIL} failed"
echo "========================================="
[[ "$FAIL" -eq 0 ]] || exit 1
