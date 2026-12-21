# merge-pr-merge-exec-retired.sh — the frozen copy of merge-pr.sh's synchronous
# merge-retry loop + post-merge verification (`MAX_MERGE_RETRIES=…` through
# `success "PR #$PR_NUMBER merged successfully"`), as it stood immediately
# before the #8191 slice that ported the merge execution loop to
# `loom-daemon merge-pr merge-exec` (loom-daemon/src/merge_pr/merge_exec.rs).
#
# Sourced, never executed. The body below is VERBATIM from defaults/scripts/merge-pr.sh
# lines 1448-1534 (at commit 06ac20558) apart from a two-space re-indent and
# wrapping in `_retired_merge_exec()`, so the differential
# (loom-daemon/tests/merge_pr_merge_exec_differential.rs) can drive it with
# recording stubs for `forge_merge_pr`, `forge_get_pr_nocache`, `sleep`,
# `info`/`warning`/`success`/`error`/`error_head_moved` and compare every side
# effect, message, `merged_at`, and exit code against the Rust orchestrator.

_retired_merge_exec() {
  MAX_MERGE_RETRIES=3; MERGE_RETRY_DELAY=5

  for MERGE_ATTEMPT in $(seq 1 $MAX_MERGE_RETRIES); do
    MERGE_RESPONSE=$(forge_merge_pr "$REPO_NWO" "$PR_NUMBER" "$MERGE_PRECONDITION_SHA" "$REPO_MERGE_METHOD" 2>&1) && break  # Success, exit loop

    # Check if it merged despite error (race condition)
    RECHECK_JSON=$(forge_get_pr_nocache "$REPO_NWO" "$PR_NUMBER" "$GH" 2>/dev/null || echo '{}')
    RECHECK=$(echo "$RECHECK_JSON" | jq -r '.merged // false')
    if [[ "$RECHECK" == "true" ]]; then
      warning "Merge reported error but PR is merged (race condition)"
      break
    fi

    MERGE_RESPONSE_KIND="$(_classify_merge_response "$MERGE_RESPONSE")" || error "Merge blocked: PR #$PR_NUMBER's merge-response classifier could not run — '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr classify-response' returned no LOOM-MERGE-RESPONSE verdict (missing binary, or one predating the subcommand). The routes it chooses between are not interchangeable: one retries after syncing the base, and one must NEVER retry a head that moved past the approved SHA (#5579). An unobtainable classification therefore refuses rather than guesses. This is a helper failure, NOT a merge verdict — nothing about this PR was rejected. The forge reported: $MERGE_RESPONSE. $(_mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)")"

    if [[ "$MERGE_RESPONSE_KIND" == "head-mismatch" ]]; then
      _CURRENT_HEAD_SHA=""; _CHR_JSON="$(forge_get_pr_nocache "$REPO_NWO" "$PR_NUMBER" "$GH" 2>/dev/null || echo '{}')"; _CURRENT_HEAD_SHA="$(echo "$_CHR_JSON" | jq -r '.head.sha // empty' 2>/dev/null || echo '')"
      error_head_moved "PR #$PR_NUMBER: $MERGE_RESPONSE" "$MERGE_PRECONDITION_SHA" "$_CURRENT_HEAD_SHA"
    fi

    if [[ "$MERGE_RESPONSE" =~ [Rr]equired\ status\ check ]]; then
      warning "Merge held: PR #$PR_NUMBER has a required status check the forge has not accepted: ${MERGE_RESPONSE:0:300}"; warning "Exiting 5: not merged this pass. Re-attempt on a later pass." >&2; exit 5
    fi

    _MR="$(printf '%s' "$MERGE_RESPONSE" | "${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr merge-route --kind "$MERGE_RESPONSE_KIND" --attempt "$MERGE_ATTEMPT" --max "$MAX_MERGE_RETRIES" --delay "$MERGE_RETRY_DELAY" --pr "$PR_NUMBER" 2>/dev/null)" || _MR=""
    [[ "$_MR" == "LOOM-MERGE-ROUTE "* ]] || { warning "PR #$PR_NUMBER: 'merge-pr merge-route' gave no route (missing/older loom-daemon); routing on the classified kind '$MERGE_RESPONSE_KIND' alone. Roll this host: $SCRIPT_DIR/cli/loom-daemon-update.sh --fetch"; _MR="FAIL"; [[ "$MERGE_RESPONSE_KIND" != merge-in-progress ]] || _MR="AWAIT 5"; [[ "$MERGE_RESPONSE_KIND" != base-modified || $MERGE_ATTEMPT -ge $MAX_MERGE_RETRIES ]] || _MR="SYNC $MERGE_RETRY_DELAY $((MERGE_RETRY_DELAY * 2))"; [[ "$_MR" != FAIL ]] || _MR+=$'\n'"Failed to merge PR #$PR_NUMBER: $MERGE_RESPONSE"; _MR="LOOM-MERGE-ROUTE $_MR"; }
    read -r _ _MR_ROUTE _MR_SLEEP _MR_NEXT_DELAY <<<"${_MR%%$'\n'*}"
    case "$_MR_ROUTE" in
      AWAIT)
        info "$(_mr_say BEFORE)"; sleep "$_MR_SLEEP"
        RECHECK_JSON=$(forge_get_pr_nocache "$REPO_NWO" "$PR_NUMBER" "$GH" 2>/dev/null || echo '{}')
        RECHECK=$(echo "$RECHECK_JSON" | jq -r '.merged // false')
        if [[ "$RECHECK" == "true" ]]; then success "$(_mr_say MERGED)"; break; fi
        warning "$(_mr_say PENDING)"; continue ;;
      SYNC)
        info "$(_mr_say BEFORE)"; sleep "$_MR_SLEEP"
        MERGE_RETRY_DELAY="$_MR_NEXT_DELAY"; continue ;;
    esac
    error "${_MR#*$'\n'}"
  done

  # Verify merge
  VERIFY_JSON=$(forge_get_pr_nocache "$REPO_NWO" "$PR_NUMBER" "$GH" 2>/dev/null || echo '{}')
  VERIFY_MERGED=$(echo "$VERIFY_JSON" | jq -r '.merged // false')
  if [[ "$VERIFY_MERGED" != "true" ]]; then
    sleep 2
    VERIFY_JSON=$(forge_get_pr_nocache "$REPO_NWO" "$PR_NUMBER" "$GH" 2>/dev/null || echo '{}')
    VERIFY_MERGED=$(echo "$VERIFY_JSON" | jq -r '.merged // false')
    if [[ "$VERIFY_MERGED" != "true" ]]; then
      error "Merge API call returned but PR #$PR_NUMBER is not merged"
    fi
  fi

  success "PR #$PR_NUMBER merged successfully"
}
