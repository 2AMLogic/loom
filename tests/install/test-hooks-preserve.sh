#!/usr/bin/env bash
# Test suite for install.sh::install_hooks_and_cli() hook preservation (#3625).
#
# Usage: ./tests/install/test-hooks-preserve.sh
#
# Verifies that the quick-install path does NOT silently clobber an existing
# (possibly downstream-tuned/forked) hook — most importantly a customized
# guard-destructive.sh with a hand-tuned rm allowlist. Preservation mirrors the
# skip-unless-force behavior in scripts/install-loom.sh:1099-1116; the previous
# install.sh implementation did an unconditional cp overwrite.
#
# Load the installer's hook functions in isolation with stub logging helpers.
#
# The same function decides whether the vendored generic guard is skippable
# (#4041). That verdict must match the guard-destructive.sh dispatcher's for
# every canonical guard, so Test 11 runs every subset of the shared marker list
# (defaults/hooks/guard-destructive.sh) through both (#17473).
#
# Exit code 0 = all tests pass, 1 = failures detected.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

source "$SCRIPT_DIR/lib/assert.sh"

# Stub logging helpers so the extracted function has them in scope.
info()    { :; }
success() { :; }
warning() { WARNINGS+="$*"$'\n'; }
WARNINGS=""
error()   { echo "error: $*" >&2; return 1; }

source "$SCRIPT_DIR/lib/quick-install-hooks.sh" || exit 1

# Read the shared predicate as install.sh does (#17473).
# shellcheck source=../../defaults/scripts/lib/guard-probes.sh
source "$REPO_ROOT/defaults/scripts/lib/guard-probes.sh" || exit 1
_guard_dispatcher_matches_probes "$REPO_ROOT/defaults/hooks/guard-destructive.sh" || {
    echo "Dispatcher fixture does not match the shared probe definition" >&2
    exit 1
}

# Build a fake loom_root whose defaults/hooks ships a canonical guard hook (the
# dispatcher stand-in) plus the vendored generic guard (#4041).
make_loom_root() {
  local root="$1"
  mkdir -p "$root/defaults/hooks"
  printf '%s\n' '#!/usr/bin/env bash' '# CANONICAL guard-destructive.sh' > \
    "$root/defaults/hooks/guard-destructive.sh"
  printf '%s\n' '#!/usr/bin/env bash' '# VENDORED-GENERIC guard' > \
    "$root/defaults/hooks/guard-destructive-generic.sh"
}

# A loom_root whose defaults/hooks are the REAL dispatcher and vendored engine,
# so a target installed from it can be run end to end.
make_real_loom_root() {
  local root="$1"
  mkdir -p "$root/defaults/hooks"
  cp "$REPO_ROOT/defaults/hooks/guard-destructive.sh" \
     "$REPO_ROOT/defaults/hooks/guard-destructive-generic.sh" "$root/defaults/hooks/"
}

# Stage the repo-root resolver beside the per-repo hook (#16397).
stage_repo_root_helper() {
  local target="$1"
  mkdir -p "$target/.loom/scripts/lib"
  cp "$REPO_ROOT/defaults/scripts/lib/repo-root.sh" "$target/.loom/scripts/lib/"
}

# Install the canonical Repo Skills guard (carrying EVERY marker in the shared
# probe list in the dispatcher — generated from the list, so the fixture
# cannot fall behind a probe added there; #17473) into a target so
# omit_vendored_guard() returns true for it. Any marker named after the
# target is left out, which makes a build that lacks exactly those.
install_canonical_repo_skills_guard() {
  local target="$1"
  shift
  local marker
  mkdir -p "$target/.claude/skills/repo/hooks"
  {
    printf '%s\n' '#!/usr/bin/env bash' '# canonical Repo Skills guard'
    for marker in "${LOOM_CANONICAL_GUARD_MARKERS[@]}"; do
      [[ " $* " == *" $marker "* ]] || printf '# marker: %s\n' "$marker"
    done
    printf '%s\n' 'echo CANON-RAN' 'exit 0'
  } > "$target/.claude/skills/repo/hooks/guard-destructive.sh"
}

# Install a canonical guard that carries ONLY the repo#29 version marker, NOT
# the write-confinement capability marker (the Repo Skills 0.7.0 shape, #4894)
# — omit_vendored_guard() must return FALSE for it, so the vendored copy
# stays installed as the dispatcher's fallback.
install_capability_gap_canonical_guard() {
  local target="$1"
  mkdir -p "$target/.claude/skills/repo/hooks"
  printf '%s\n' '#!/usr/bin/env bash' '# canonical, carries repo#29 fix only' > \
    "$target/.claude/skills/repo/hooks/guard-destructive.sh"
}

# Install a canonical guard that carries the repo#29 version marker AND the
# write-confinement capability marker, but NOT the search/jq-mask capability
# markers (today's real-world Repo Skills shape, #5916) — omit_vendored_guard()
# must return FALSE for it, so the vendored copy stays installed as the
# dispatcher's fallback.
install_search_jq_mask_gap_canonical_guard() {
  local target="$1"
  mkdir -p "$target/.claude/skills/repo/hooks"
  printf '%s\n' '#!/usr/bin/env bash' '# canonical, carries repo#29 fix' \
    '# implements worktree-write-confinement' > \
    "$target/.claude/skills/repo/hooks/guard-destructive.sh"
}

TUNED_MARKER='# TUNED-FORK: downstream rm allowlist'

# ============================================================================
# Test 1: existing tuned hook is preserved (no force)
# ============================================================================
echo ""
echo "=== install_hooks_and_cli preserves an existing tuned hook ==="

LOOM_ROOT_DIR="$(mktemp -d)"
TARGET_DIR="$(mktemp -d)"
trap 'rm -rf "$LOOM_ROOT_DIR" "$TARGET_DIR"' EXIT
make_loom_root "$LOOM_ROOT_DIR"

mkdir -p "$TARGET_DIR/.loom/hooks"
printf '%s\n' '#!/usr/bin/env bash' "$TUNED_MARKER" > \
  "$TARGET_DIR/.loom/hooks/guard-destructive.sh"

install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR"

assert_eq "tuned hook preserved (default, no force)" \
  "yes" \
  "$(grep -qF "$TUNED_MARKER" "$TARGET_DIR/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"

# ============================================================================
# Test 2: existing tuned hook IS overwritten when force=true
# ============================================================================
echo ""
echo "=== install_hooks_and_cli overwrites when force=true ==="

TARGET_DIR2="$(mktemp -d)"
mkdir -p "$TARGET_DIR2/.loom/hooks"
printf '%s\n' '#!/usr/bin/env bash' "$TUNED_MARKER" > \
  "$TARGET_DIR2/.loom/hooks/guard-destructive.sh"

install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR2" "true"

assert_eq "tuned hook overwritten with force=true" \
  "no" \
  "$(grep -qF "$TUNED_MARKER" "$TARGET_DIR2/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"
assert_eq "canonical hook installed with force=true" \
  "yes" \
  "$(grep -qF 'CANONICAL' "$TARGET_DIR2/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"
rm -rf "$TARGET_DIR2"

# ============================================================================
# Test 3: fresh target (no existing hook) installs the canonical hook
# ============================================================================
echo ""
echo "=== install_hooks_and_cli installs on a fresh target ==="

TARGET_DIR3="$(mktemp -d)"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR3"

assert_eq "hook installed on fresh target" \
  "yes" \
  "$([[ -f "$TARGET_DIR3/.loom/hooks/guard-destructive.sh" ]] && grep -qF 'CANONICAL' "$TARGET_DIR3/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"
assert_eq "installed hook is executable" \
  "yes" \
  "$([[ -x "$TARGET_DIR3/.loom/hooks/guard-destructive.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR3"

# ============================================================================
# Test 4 (#4041): canonical guard present → vendored generic NOT installed,
# but the dispatcher (guard-destructive.sh) IS installed.
# ============================================================================
echo ""
echo "=== canonical present: vendored generic skipped, dispatcher installed ==="

TARGET_DIR4="$(mktemp -d)"
install_canonical_repo_skills_guard "$TARGET_DIR4"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR4"

assert_eq "dispatcher (guard-destructive.sh) installed when canonical present" \
  "yes" \
  "$([[ -f "$TARGET_DIR4/.loom/hooks/guard-destructive.sh" ]] && echo yes || echo no)"
assert_eq "vendored generic NOT installed when canonical present" \
  "no" \
  "$([[ -f "$TARGET_DIR4/.loom/hooks/guard-destructive-generic.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR4"

# ============================================================================
# Test 5 (#4041): canonical guard present → a STALE vendored generic from a
# prior install is removed (converge to "canonical only").
# ============================================================================
echo ""
echo "=== canonical present: stale vendored generic removed ==="

TARGET_DIR5="$(mktemp -d)"
install_canonical_repo_skills_guard "$TARGET_DIR5"
mkdir -p "$TARGET_DIR5/.loom/hooks"
printf '%s\n' '#!/usr/bin/env bash' '# STALE vendored generic' > \
  "$TARGET_DIR5/.loom/hooks/guard-destructive-generic.sh"

install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR5"

assert_eq "stale vendored generic removed when canonical present" \
  "no" \
  "$([[ -f "$TARGET_DIR5/.loom/hooks/guard-destructive-generic.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR5"

# ============================================================================
# Test 6 (#4041): canonical guard ABSENT → vendored generic IS installed
# (standalone-Loom repo keeps generic coverage).
# ============================================================================
echo ""
echo "=== canonical absent: vendored generic installed ==="

TARGET_DIR6="$(mktemp -d)"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR6"

assert_eq "vendored generic installed when canonical absent" \
  "yes" \
  "$([[ -f "$TARGET_DIR6/.loom/hooks/guard-destructive-generic.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR6"

# ============================================================================
# Test 7 (#4894): canonical guard has the repo#29 VERSION marker but NOT the
# write-confinement CAPABILITY marker (the Repo Skills 0.7.0 shape) → the
# vendored generic guard must STAY installed, since the runtime dispatcher
# will fall back to it. Before #4894 this returned canonical_guard_present()
# == true off the version marker alone, so the vendored fallback the
# dispatcher actually needed was skipped/removed here — leaving zero
# destructive-command coverage once the dispatcher (correctly) declined to
# exec the capability-deficient canonical guard.
# ============================================================================
echo ""
echo "=== canonical has version marker but not capability marker: vendored generic stays installed (#4894) ==="

TARGET_DIR7="$(mktemp -d)"
install_capability_gap_canonical_guard "$TARGET_DIR7"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR7"

assert_eq "vendored generic STAYS installed when canonical lacks write-confinement marker" \
  "yes" \
  "$([[ -f "$TARGET_DIR7/.loom/hooks/guard-destructive-generic.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR7"

# ============================================================================
# Test 8 (#5916): canonical guard has repo#29 + write-confinement markers but
# NOT the search/jq-mask capability markers (today's real-world Repo Skills
# shape) → the vendored generic guard must STAY installed, since the runtime
# dispatcher will fall back to it. Mirrors Test 7's #4894 regression coverage
# for the new probe (c).
# ============================================================================
echo ""
echo "=== canonical has version + write-confinement markers but not search/jq-mask markers: vendored generic stays installed (#5916) ==="

TARGET_DIR8="$(mktemp -d)"
install_search_jq_mask_gap_canonical_guard "$TARGET_DIR8"
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR8"

assert_eq "vendored generic STAYS installed when canonical lacks search/jq-mask markers" \
  "yes" \
  "$([[ -f "$TARGET_DIR8/.loom/hooks/guard-destructive-generic.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR8"

# ============================================================================
# Test 9 (#13801): hooks written earlier in the same run (not in the pre-init
# snapshot) are silent; a hook that predates the run still warns + is preserved.
# ============================================================================
echo ""
echo "=== snapshot: fresh-run hook silent, pre-existing hook warns (#13801) ==="

TARGET_DIR9="$(mktemp -d)"
mkdir -p "$TARGET_DIR9/.loom/hooks"
cp "$LOOM_ROOT_DIR/defaults/hooks/guard-destructive-generic.sh" "$TARGET_DIR9/.loom/hooks/"
printf '%s\n' '#!/usr/bin/env bash' "$TUNED_MARKER" > "$TARGET_DIR9/.loom/hooks/guard-destructive.sh"
WARNINGS=""
# Snapshot lists only guard-destructive.sh; generic was "written by init".
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR9" false "guard-destructive.sh"

assert_eq "pre-existing hook warns" "1" \
  "$(grep -c 'Preserving existing hook: guard-destructive.sh' <<<"$WARNINGS")"
assert_eq "same-run hook is silent" "0" \
  "$(grep -c 'guard-destructive-generic.sh' <<<"$WARNINGS" || true)"
assert_eq "warning names --confirm-reinstall" "1" \
  "$(grep -c -- '--confirm-reinstall' <<<"$WARNINGS")"
assert_eq "pre-existing tuned hook still preserved" "yes" \
  "$(grep -qF "$TUNED_MARKER" "$TARGET_DIR9/.loom/hooks/guard-destructive.sh" && echo yes || echo no)"

TARGET_DIR10="$(mktemp -d)"
mkdir -p "$TARGET_DIR10/.loom"
cp -r "$LOOM_ROOT_DIR/defaults/hooks" "$TARGET_DIR10/.loom/hooks"
WARNINGS=""
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR10" false ""
assert_eq "empty snapshot: no warnings" "" "$WARNINGS"
rm -rf "$TARGET_DIR9" "$TARGET_DIR10"

# ============================================================================
# Test 10 (#17473): a canonical guard carrying every marker EXCEPT the
# `--body @path` one — the three-probe shape install.sh and
# scripts/install/manifest.sh used to accept on their own private lists — is
# NOT compatible (the dispatcher's fourth probe fails), so the vendored copy
# must be installed. Before #17473 canonical_guard_present() answered "present"
# for exactly this shape and skipped the vendored copy, leaving the dispatcher
# with neither guard: a fail-open ALLOW with no generic guard at all.
# ============================================================================
echo ""
echo "=== canonical guard with the old installers' three-probe shape: vendored generic installed (#17473) ==="

TARGET_DIR11="$(mktemp -d)"
install_canonical_repo_skills_guard "$TARGET_DIR11" 'gh-comment-body-literal-at'
install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR11"

assert_eq "vendored generic installed when the canonical guard lacks the --body @path marker" \
  "yes" \
  "$([[ -f "$TARGET_DIR11/.loom/hooks/guard-destructive-generic.sh" ]] && echo yes || echo no)"
rm -rf "$TARGET_DIR11"

# ============================================================================
# Test 11 (#17473): the installer's verdict and the dispatcher's agree on EVERY
# subset of the shared marker list — so this test fails if the dispatcher and
# this installer site disagree on any marker. For each of the 2^N subsets:
# install a canonical guard carrying exactly that subset, run the real
# Quick-Install helper against a loom_root whose hooks are the REAL dispatcher
# and vendored engine, then run that dispatcher on the installed target with a
# destructive payload. Exactly one engine must decide: the canonical guard when
# the subset is complete (the helper skipped the vendored copy), the vendored
# engine otherwise (the helper installed it). Never none — the zero-engine
# window this issue is about — and never both.
# ============================================================================
echo ""
echo "=== installer and dispatcher agree on every subset of the shared marker list (#17473) ==="

REAL_ROOT="$(mktemp -d)"
make_real_loom_root "$REAL_ROOT"
# Assembled so no literal appears in this file (which would trip a running
# guard when the file is edited/scanned elsewhere).
DANGER="rm -r""f /"
CLEAN_ENV=(env -u LOOM_FORCE_SCOPE -u LOOM_GUARD_OVERRIDE -u LOOM_GUARD_DECISION_LOG \
              -u LOOM_HOOKS_HOME -u LOOM_WORKTREE_PATH -u LOOM_ROLE \
              -u LOOM_GUARD_WORKTREE_ISOLATION -u LOOM_PROJECT_ROOT)

# engine_in_target <target> -> canonical | vendored | none | MULTI
# (none includes the dispatcher's own no-engine deny, #17668)
engine_in_target() {
  local target="$1" out canonical=no vendored=no
  printf '{"tool_input":{"command":"%s"},"cwd":"%s"}\n' "$DANGER" "$target" > "$REAL_ROOT/payload.json"
  out="$("${CLEAN_ENV[@]}" LOOM_GUARD_ENGINE=bash LOOM_PROJECT_ROOT="$target" bash "$target/.loom/hooks/guard-destructive.sh" \
          < "$REAL_ROOT/payload.json" 2>/dev/null || true)"
  if grep -q 'No generic command guard can run' <<<"$out"; then echo none; return; fi
  grep -q 'CANON-RAN' <<<"$out" && canonical=yes
  grep -q '"permissionDecision"[[:space:]]*:[[:space:]]*"deny"' <<<"$out" && vendored=yes
  if [[ "$canonical" == yes && "$vendored" == yes ]]; then echo MULTI
  elif [[ "$canonical" == yes ]]; then echo canonical
  elif [[ "$vendored" == yes ]]; then echo vendored
  else echo none; fi
}

N_MARKERS="${#LOOM_CANONICAL_GUARD_MARKERS[@]}"
PARITY_DIR="$(mktemp -d)"
matrix_fail=0
first_failure=""
mask=0
while (( mask < (1 << N_MARKERS) )); do
  omit=()
  for ((i = 0; i < N_MARKERS; i++)); do
    if (( (mask & (1 << i)) == 0 )); then omit+=("${LOOM_CANONICAL_GUARD_MARKERS[i]}"); fi
  done
  target="$PARITY_DIR/$mask"
  mkdir -p "$target"
  install_canonical_repo_skills_guard "$target" ${omit[@]+"${omit[@]}"}
  stage_repo_root_helper "$target"
  install_hooks_and_cli "$REAL_ROOT" "$target"
  engine="$(engine_in_target "$target")"
  if (( ${#omit[@]} == 0 )); then want=canonical; else want=vendored; fi
  if [[ "$engine" != "$want" ]]; then
    matrix_fail=$((matrix_fail + 1))
    [[ -n "$first_failure" ]] || first_failure="a canonical guard lacking [${omit[*]-}] got '$engine', want '$want'"
  fi
  mask=$((mask + 1))
done
rm -rf "$PARITY_DIR" "$REAL_ROOT"
TOTAL=$((TOTAL + 1))
if [[ "$matrix_fail" -eq 0 ]]; then
  PASS=$((PASS + 1))
  echo -e "${GREEN}PASS${NC}: $((1 << N_MARKERS)) marker subsets — installer and dispatcher agree, exactly one engine each"
else
  FAIL=$((FAIL + 1))
  echo -e "${RED}FAIL${NC}: installer and dispatcher disagree on $matrix_fail of $((1 << N_MARKERS)) marker subsets ($first_failure)"
fi

# ============================================================================
# Test 12 (#17668): a LINKED compatible canonical guard never replaces the
# vendored one, whatever state the vendored one starts in. The guard behind
# `.claude/skills/repo` belongs to the machine, so the repo needs its own.
# ============================================================================
echo ""
echo "=== linked canonical guard: vendored generic stays in place (#17668) ==="

GENERIC=".loom/hooks/guard-destructive-generic.sh"
commit_all() {
  git -C "$1" add -A
  git -C "$1" -c user.name=t -c user.email=t@example.test commit -qm fixture
}
has_generic() { [[ -f "$1/$GENERIC" ]] && echo yes || echo no; }

for state in tracked untracked missing; do
  TARGET_DIR12="$(mktemp -d)"
  CHANNEL="$(mktemp -d)"
  git init -q "$TARGET_DIR12"
  install_canonical_repo_skills_guard "$CHANNEL"
  mkdir -p "$TARGET_DIR12/.claude/skills" "$TARGET_DIR12/.loom/hooks"
  ln -s "$CHANNEL/.claude/skills/repo" "$TARGET_DIR12/.claude/skills/repo"
  [[ "$state" == missing ]] || echo '# vendored' > "$TARGET_DIR12/$GENERIC"
  [[ "$state" != tracked ]] || commit_all "$TARGET_DIR12"
  install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR12"
  assert_eq "linked canonical guard, $state vendored generic: in place after Quick Install" \
    "yes" "$(has_generic "$TARGET_DIR12")"
  rm -rf "$TARGET_DIR12" "$CHANNEL"
done

# ============================================================================
# Test 13 (#17668): a COPIED compatible canonical guard does not make Quick
# Install delete a vendored guard the target tracks in git (the 2AMLogic/vibesql
# removal). An untracked one in the same git repo is still removed (Test 5).
# ============================================================================
echo ""
echo "=== copied canonical guard: git-tracked vendored generic kept (#17668) ==="

for force in false true; do
  TARGET_DIR13="$(mktemp -d)"
  git init -q "$TARGET_DIR13"
  install_canonical_repo_skills_guard "$TARGET_DIR13"
  mkdir -p "$TARGET_DIR13/.loom/hooks"
  cp "$LOOM_ROOT_DIR/defaults/hooks/guard-destructive-generic.sh" "$TARGET_DIR13/$GENERIC"
  chmod +x "$TARGET_DIR13/$GENERIC"
  commit_all "$TARGET_DIR13"
  install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR13" "$force"
  assert_eq "tracked vendored generic kept, force=$force" "yes" "$(has_generic "$TARGET_DIR13")"
  assert_eq "tracked vendored generic unchanged in git, force=$force" "" \
    "$(git -C "$TARGET_DIR13" status --porcelain -- "$GENERIC")"
  git -C "$TARGET_DIR13" rm -q --cached "$GENERIC"
  install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR13" "$force"
  assert_eq "untracked vendored generic still removed, force=$force" "no" "$(has_generic "$TARGET_DIR13")"
  rm -rf "$TARGET_DIR13"
done

# ============================================================================
# Test 14 (#17668): an inherited GIT_DIR, which spawned agents set to their own
# worktree, must not decide whether the TARGET tracks the vendored guard.
# ============================================================================
echo ""
echo "=== inherited GIT_DIR: the target's own index decides (#17668) ==="

TARGET_DIR14="$(mktemp -d)"
OTHER_DIR14="$(mktemp -d)"
git init -q "$TARGET_DIR14"
git init -q "$OTHER_DIR14"
install_canonical_repo_skills_guard "$TARGET_DIR14"
mkdir -p "$TARGET_DIR14/.loom/hooks"
echo '# vendored' > "$TARGET_DIR14/$GENERIC"
commit_all "$TARGET_DIR14"
(
  export GIT_DIR="$OTHER_DIR14/.git" GIT_WORK_TREE="$OTHER_DIR14"
  install_hooks_and_cli "$LOOM_ROOT_DIR" "$TARGET_DIR14"
)
assert_eq "tracked vendored generic kept despite another repo's GIT_DIR" "yes" "$(has_generic "$TARGET_DIR14")"
rm -rf "$TARGET_DIR14" "$OTHER_DIR14"

# ============================================================================
# Summary
# ============================================================================
echo ""
echo "=========================================="
echo -e "Results: ${PASS} passed, ${FAIL} failed, ${TOTAL} total"
echo "=========================================="

if [[ $FAIL -gt 0 ]]; then
  exit 1
fi
exit 0
