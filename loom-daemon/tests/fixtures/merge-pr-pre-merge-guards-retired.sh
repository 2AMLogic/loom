# merge-pr-pre-merge-guards-retired.sh — the frozen copy of merge-pr.sh's three
# pre-merge policy guards (`_check_no_open_stacked_children`,
# `_check_defaults_version_bump_collision`, `_check_workflow_scope`) and the
# order the script invoked them in, as they stood immediately before the #8191
# slice that ported the sequence to `loom-daemon merge-pr pre-merge-guards`
# (loom-daemon/src/merge_pr/pre_merge_guards.rs).
#
# Sourced, never executed. The three functions are VERBATIM from
# defaults/scripts/merge-pr.sh at commit 045dadf9e; the three calls at the end
# of `_retired_pre_merge_guards` are the script's own top-level invocations, in
# its order. The differential
# (loom-daemon/tests/merge_pr_pre_merge_guards_differential.rs) drives both
# this and the live `_run_pre_merge_guards` wrapper against the same compiled
# verbs, the same stub `gh` and the same repository, and compares every
# warning, refusal, forge call, pin ref and exit code.

# The globals the functions read (PR_*, REPO_*, DRY_RUN, …) are the driver's,
# and STACKED_CHILDREN_PIN_WRITTEN is the driver's to read back.
# shellcheck disable=SC2034,SC2154

_retired_pre_merge_guards() {
_check_no_open_stacked_children() {
  # Only GitHub can have Loom-style stacked children; the parent-branch shape
  # gate is the Rust side's (it returns before any forge call).
  [[ "$FORGE_TYPE" == "github" ]] || return 0
  local out rc=0 level text warn="" blk="" flags=()
  [[ "${DRY_RUN:-false}" != "true" ]] || flags+=(--dry-run)
  [[ "${ALLOW_STACKED_CHILDREN:-false}" != "true" ]] || flags+=(--allow-stacked-children)
  out="$("${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr stacked-children --repo "$REPO_NWO" --repo-root "$REPO_ROOT" --branch "$PR_BRANCH" --head-sha "$PR_HEAD_SHA" --pr "$PR_NUMBER" ${flags[@]+"${flags[@]}"})" || rc=$?
  while IFS=$'\t' read -r level text; do case "$level" in
    PIN-WRITTEN) STACKED_CHILDREN_PIN_WRITTEN=true ;;
    WARNING) warn+="${warn:+$'\n'}$text" ;;
    BLOCK) blk+="${blk:+$'\n'}$text" ;;
  esac; done <<< "$out"
  [[ -z "$warn" ]] || warning "$warn"
  [[ $rc -ne 1 || -z "$blk" ]] || error "$blk"
  [[ $rc -eq 0 ]] || warning "The merge-ordering guard (#3747 item 2) did not run — '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr stacked-children' exited $rc (a loom-daemon predating #8191's slice has no such verb). Proceeding, because this guard establishes a postcondition for the POST-merge stacked reconcile rather than judging this tree: a skip costs at most one manual './.loom/scripts/reconcile-stack.sh <child-pr> $PR_BRANCH' against tip $PR_HEAD_SHA, never a wrong merge. Restore it by rolling this host: ${SCRIPT_DIR:-.loom/scripts}/cli/loom-daemon-update.sh --fetch. $(! declare -F _mp_daemon_roll_hint >/dev/null || _mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)")"
  return 0
}


_check_defaults_version_bump_collision() {
  local out rc=0 level text blk="" dry=(); [[ "${DRY_RUN:-false}" != "true" ]] || dry=(--dry-run)
  out="$("${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr version-policy --repo-root "$REPO_ROOT" --default-branch "${DEFAULT_BRANCH_NAME:-}" --branch "${PR_BRANCH:-}" --head-sha "${PR_HEAD_SHA:-}" --pr "${PR_NUMBER:-}" ${dry[@]+"${dry[@]}"})" || rc=$?
  while IFS=$'\t' read -r level text; do case "$level" in WARNING) warning "$text" ;; BLOCK) blk+="${blk:+$'\n'}$text" ;; esac; done <<< "$out"
  [[ $rc -ne 1 || -z "$blk" ]] || error "$blk"
  [[ $rc -eq 0 ]] || warning "Version policy guard (#7827) did not run — '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr version-policy' exited $rc (a loom-daemon predating #8191's slice has no such verb). Skipping, as for any guard fault: CI's defaults-version-bump-check job still enforces the policy. $(! declare -F _mp_daemon_roll_hint >/dev/null || _mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)")"
  return 0
}


_check_workflow_scope() { local out rc=0; [[ "${FORGE_TYPE:-github}" == "github" ]] || return 0; out="$("${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr workflow-scope --repo "$REPO_NWO" --pr "$PR_NUMBER" 2>/dev/null)" || rc=$?; [[ $rc -eq 1 ]] || return 0; [[ "${DRY_RUN:-false}" != "true" ]] || { warning "[dry-run] Would BLOCK: $out"; return 0; }; error "$out"; }

  _check_no_open_stacked_children
  _check_defaults_version_bump_collision
  _check_workflow_scope
}
