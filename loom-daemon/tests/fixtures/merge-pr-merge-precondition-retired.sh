# Frozen shell for loom-daemon/tests/merge_pr_merge_precondition_differential.rs
# (#8191 merge-precondition slice). This is `defaults/scripts/merge-pr.sh`'s
# merge-precondition block and the two functions it called, verbatim, as the
# script stood when `loom-daemon merge-pr merge-precondition` replaced them.
# Never edit: it is the reference the Rust orchestrator is compared against.
# The functions `_check_expected_head`, `_check_required_checks` and
# `_apply_champion_hold_release` are one-liners in the script and stay here in
# that form.
#
# Expects the caller's globals (REPO_NWO, PR_NUMBER, PR_HEAD_SHA, GH, ...),
# `error`, `warning`, `info`, `success`, `RED`, `NC`, the forge helpers and
# `jq`, exactly as the script provided them. Exits 8, 5 or 0 where the script
# did; returns after handing MERGE_PRECONDITION_SHA back when the merge was to
# go on.
_check_expected_head() { [[ -z "$EXPECTED_HEAD_SHA" || "$1" == "$EXPECTED_HEAD_SHA" ]] && return 0; echo "LOOM-EXPECTED-HEAD-MISMATCH pr=$PR_NUMBER expected=$EXPECTED_HEAD_SHA actual=${1:-unknown}"; echo -e "${RED}Error: Merge refused: PR #$PR_NUMBER head is ${1:-unreadable}, not the --expected-head $EXPECTED_HEAD_SHA the caller evaluated (#11859). Nothing was merged or written; re-evaluate the current head.${NC}" >&2; exit 8; }
_check_required_checks() { [[ "$FORGE_TYPE" == "github" ]] || return 0; local msg rc=0 a f=() has_am=0 base_ref; base_ref="$(echo "$PR_JSON" | jq -r '.base.ref // empty')"; for a in ${ALLOW_RED_REQUIRED[@]+"${ALLOW_RED_REQUIRED[@]}"}; do f+=(--allow-red-required "$a"); done; for a in ${ALLOW_MISSING_REQUIRED[@]+"${ALLOW_MISSING_REQUIRED[@]}"}; do f+=(--allow-missing-required "$a"); has_am=1; done; [[ "$DRY_RUN" != "true" ]] || f+=(--dry-run); msg="$("${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr required-checks --pr "$PR_NUMBER" --repo "$REPO_NWO" --head-sha "${MERGE_PRECONDITION_SHA:-$PR_HEAD_SHA}" --base-ref "${base_ref:-${DEFAULT_BRANCH_NAME:-main}}" ${f[@]+"${f[@]}"})" || rc=$?; case "$rc:$msg" in "0:LOOM-REQUIRED-CHECKS-CLEAN") return 0 ;; "0:LOOM-REQUIRED-CHECKS-BYPASSED "*) warning "${msg#LOOM-REQUIRED-CHECKS-BYPASSED }"; return 0 ;; "3:LOOM-REQUIRED-CHECKS-HOLD "*) msg="Merge held: PR #$PR_NUMBER — ${msg#LOOM-REQUIRED-CHECKS-HOLD }"; [[ "$DRY_RUN" != "true" ]] || { warning "[dry-run] Would HOLD merge of PR #$PR_NUMBER (exit 5): $msg"; return 0; }; warning "$msg" >&2; warning "Exiting 5: not merged this pass (#10688). Re-attempt on a later pass." >&2; [[ "${RELEASE_HOLD:-}" != "true" ]] || warning "--release-hold: the Champion hold on PR #$PR_NUMBER was NOT released (loom:blocked left in place, no audit comment). The hold stands, so nothing merges on its own: clear it with a 'clear the hold — <why>' comment or apply loom:auto-merge-ok, then re-run --release-hold once the required context reports." >&2; exit 5 ;; "1:Merge blocked:"*) ;; "2:LOOM-REQUIRED-CHECKS-UNREADABLE "*) msg="Merge blocked: PR #$PR_NUMBER's required-context conclusion gate (#10688) could not read the forge: ${msg#LOOM-REQUIRED-CHECKS-UNREADABLE }. An unreadable gate is not permission to merge; re-run once the forge API is healthy." ;; *) if [[ $has_am -eq 1 ]]; then msg="Merge blocked: PR #$PR_NUMBER passed --allow-missing-required, but '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr required-checks' did not recognize it (exit $rc${msg:+: $msg}). Refusing rather than skipping the gate and audit comment (#17273); roll loom-daemon to a build carrying --allow-missing-required."; else warning "Required-context conclusion gate (#10688) did not run ('merge-pr required-checks' exited $rc${msg:+: $msg}); proceeding with branch protection as the only check. Roll loom-daemon to a build carrying 'merge-pr required-checks' to restore it."; return 0; fi ;; esac; [[ "$DRY_RUN" != "true" ]] || { warning "[dry-run] Would BLOCK merge of PR #$PR_NUMBER: $msg"; return 0; }; error "$msg"; }
_apply_champion_hold_release() { [[ "$_HOLD_RELEASE_PENDING" == "true" ]] || return 0; forge_gh_comment_rl_safe "$REPO_NWO" "$PR_NUMBER" "$_HOLD_RELEASE_COMMENT" 1 || error "--release-hold: could not post the audit comment on PR #$PR_NUMBER; loom:blocked was NOT removed."; forge_gh_remove_label_rl_safe "$REPO_NWO" "$PR_NUMBER" "loom:blocked" || error "--release-hold: audit comment posted but could not remove loom:blocked from PR #$PR_NUMBER; remove it and re-run."; success "Released Champion hold on PR #$PR_NUMBER as @$_HOLD_RELEASE_OP"; _HOLD_RELEASE_PENDING=false; }

_retired_merge_precondition() {
MERGE_PRECONDITION_SHA="$PR_HEAD_SHA"
_MPS_JSON="$(forge_get_pr_nocache "$REPO_NWO" "$PR_NUMBER" "$GH" 2>/dev/null || echo '{}')"
_MPS_FRESH_SHA="$(echo "$_MPS_JSON" | jq -r '.head.sha // empty' 2>/dev/null || echo '')"
# #11859: under --expected-head the fresh read must equal the caller's SHA, and the caller's SHA is what the forge merge call is gated on.
[[ -n "$_MPS_FRESH_SHA" ]] && MERGE_PRECONDITION_SHA="$_MPS_FRESH_SHA"; _check_expected_head "$MERGE_PRECONDITION_SHA"; MERGE_PRECONDITION_SHA="${EXPECTED_HEAD_SHA:-$MERGE_PRECONDITION_SHA}"
unset _MPS_JSON _MPS_FRESH_SHA; _check_required_checks
_apply_champion_hold_release  # #14101: release writes only once the required-context gate passed
[[ "$DRY_RUN" != "true" && "${STACKED_CHILDREN_PIN_WRITTEN:-}" == "true" && "$MERGE_PRECONDITION_SHA" != "$PR_HEAD_SHA" ]] && { git -C "$REPO_ROOT" update-ref "refs/loom/parent/$PR_BRANCH" "$MERGE_PRECONDITION_SHA" 2>/dev/null || true; }

if [[ "$DRY_RUN" == "true" ]]; then
  info "[dry-run] Would merge PR #$PR_NUMBER ($REPO_MERGE_METHOD) and delete remote branch '$PR_BRANCH'"
  if [[ "$CLEANUP_WORKTREE" == "true" ]]; then
    info "[dry-run] Would clean up local worktree"
    if git -C "$REPO_ROOT" show-ref --verify --quiet "refs/heads/$PR_BRANCH"; then
      info "[dry-run] Would delete local branch '$PR_BRANCH'"
    fi
  else
    info "[dry-run] --no-cleanup-worktree: would leave local worktree and local branch '$PR_BRANCH' in place"
  fi
  exit 0
fi
}
