# merge-pr-review-signal-guards-retired.sh — the frozen copy of merge-pr.sh's
# three review-signal guards (`_check_loom_pr_label` with
# `_trusted_pr_comments` and `_check_champion_hold_state_staleness`,
# `_release_champion_hold`, `_check_verdict_label_contradiction`) and the
# order the script invoked them in, as they stood immediately before the
# #8191 slice that ported the sequence to `loom-daemon merge-pr
# review-signal-guards` (loom-daemon/src/merge_pr/review_signal_guards.rs).
#
# Sourced, never executed. The five functions are VERBATIM from
# defaults/scripts/merge-pr.sh at commit b172f0a01; the three calls at the end
# of `_retired_review_signal_guards` are the script's own top-level
# invocations, in its order, with the script's own `_HOLD_RELEASE_PENDING`
# initialisation ahead of them. The differential
# (loom-daemon/tests/merge_pr_review_signal_guards_differential.rs) drives
# both this and the live `_run_review_signal_guards` wrapper against the same
# compiled verbs, the same stub `gh` and the same recording forge-write stub,
# and compares every warning, refusal, forge call, forge write, the deferred
# hold release, the label set and the exit code.

# The globals the functions read (PR_*, REPO_*, DRY_RUN, …) are the driver's,
# and _HOLD_RELEASE_*, PR_LABELS and _LOOM_PR_OVERRIDE_COMMENTED are the
# driver's to read back. forge_gh_comment_rl_safe is the driver's recording
# stub. _mp_daemon_roll_hint is only reached on a verb fault, which a real
# binary never produces here, and is the driver's no-op.
# shellcheck disable=SC2034,SC2154

_retired_review_signal_guards() {
_HOLD_RELEASE_PENDING=false; _HOLD_RELEASE_OP=""; _HOLD_RELEASE_COMMENT=""
_trusted_pr_comments() {
  local nwo="$1" pr="$2" comments
  if [[ "${FORGE_TYPE:-github}" == "gitea" ]]; then
    echo "trusted-comments: comment authorship cannot be authenticated on Gitea yet (#9548) — comments read as absent" >&2
    return 0
  fi
  comments="$(gh api "repos/$nwo/issues/$pr/comments" --paginate 2>/dev/null || true)"
  [[ -n "$comments" ]] || return 0
  local filtered
  filtered="$(printf '%s\n' "$comments" | "${LOOM_DAEMON_BIN:-loom-daemon}" forge trusted-comments 2>/dev/null)" || {
    echo "trusted-comments: could not authenticate comment authors ('loom-daemon forge trusted-comments' failed); comments read as absent (#9548)" >&2
    return 0
  }
  [[ -n "$filtered" ]] || return 0
  printf '%s\n' "$filtered" | jq -r '.[].body' 2>/dev/null || true
}

_check_champion_hold_state_staleness() {
  local comments msg rc=0
  # #9548: the champion:hold-state marker is a control phrase (it records
  # which tree Champion's hold/approval state was recorded against) and counts
  # only from a trusted author. _trusted_pr_comments emits bodies of
  # trusted-authored comments only; an untrusted or unattributed marker counts
  # as ABSENT -- it can neither raise a stale-hold warning nor mask a real
  # one. Gitea listings filter to absence (the helper says so on stderr).
  #
  # Advisory, so it fails OPEN, unchanged from #8191: a filter that cannot run
  # has not found a reason to stop the merge, and turning "could not warn"
  # into a refusal would make an advisory note more fatal than the gates. The
  # fault is still said out loud rather than swallowed.
  comments="$(_trusted_pr_comments "$REPO_NWO" "$PR_NUMBER")"
  [[ -n "$comments" ]] || return 0
  msg="$(printf '%s\n' "$comments" | "${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr hold-state --pr "$PR_NUMBER" --head-sha "$PR_HEAD_SHA" 2>/dev/null)" || rc=$?
  [[ $rc -eq 0 ]] || { warning "The champion:hold-state staleness check (#7419) did not run — '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr hold-state' exited $rc (a loom-daemon predating #8191's slice has no such verb). Advisory only: the merge is NOT blocked by this, but nothing verified that Champion's recorded hold head matches the head being merged. Build or install loom-daemon (cargo build --release -p loom-daemon, or re-run the Loom installer) to restore it."; return 0; }
  [[ "$msg" == "LOOM-HOLD-STATE-CLEAN" || -z "$msg" ]] || warning "$msg"
}

_check_loom_pr_label() {
  local msg rc=0 flags=()
  [[ "$ALLOW_UNAPPROVED" == "true" ]] && flags+=(--allow-unapproved)
  msg="$(printf '%s\n' "$PR_LABELS" | "${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr loom-pr-guard --pr "$PR_NUMBER" --head-sha "$PR_HEAD_SHA" ${flags[@]+"${flags[@]}"} 2>/dev/null)" || rc=$?
  if [[ $rc -eq 0 && "$msg" == "LOOM-PR-GUARD-CLEAN" ]]; then
    _check_champion_hold_state_staleness
    return 0
  fi
  if [[ $rc -eq 0 && "$ALLOW_UNAPPROVED" == "true" && "$msg" == "loom:pr guard:"* ]]; then
    warning "$msg"
    # #8896: the audit comment is posted AT MOST ONCE per merge-pr.sh run. On
    # the --auto path this guard runs twice against the same merge — once at
    # queue time, once from _revalidate_merge_guards() after the settle-wait —
    # and an --allow-unapproved run with no loom:pr posted the identical
    # "Merge Proceeded Without loom:pr" comment both times. The warning above
    # is unconditional (it is the log record, and the second evaluation is a
    # real re-check worth logging); only the durable forge comment is deduped.
    # The flag is set only once the comment actually LANDS, so a failed first
    # post still leaves the post-wait re-check free to record the override.
    if [[ "$DRY_RUN" != "true" && "${_LOOM_PR_OVERRIDE_COMMENTED:-false}" != "true" ]]; then
      # The body is `loom-daemon merge-pr loom-pr-override-comment` (Rust,
      # loom-daemon/src/merge_pr/loom_pr_guard.rs, `override_comment` -- #8191
      # slice), byte-frozen from this shell. Same LOOM-MERGE-PR-COMMENT
      # sentinel protocol the retired `_mp_post_partial_comment` used, inlined here rather
      # than reused because this comment posts on $PR_NUMBER itself, not an
      # issue. Fails OPEN with a warning naming the gap: the merge and the
      # override both already happened, so a missing body costs only the note.
      local _lpoc_out _lpoc_rc=0 nl=$'\n'
      _lpoc_out="$(printf '%s\n' "$PR_LABELS" | "${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr loom-pr-override-comment --pr "$PR_NUMBER" --head-sha "$PR_HEAD_SHA" 2>/dev/null)" || _lpoc_rc=$?
      if [[ $_lpoc_rc -eq 0 && "$_lpoc_out" == "LOOM-MERGE-PR-COMMENT$nl"* ]]; then
        if forge_gh_comment_rl_safe "$REPO_NWO" "$PR_NUMBER" "${_lpoc_out#LOOM-MERGE-PR-COMMENT"$nl"}" 2>/dev/null; then _LOOM_PR_OVERRIDE_COMMENTED=true; else warning "Could not post loom:pr override audit comment on PR #$PR_NUMBER (merge proceeds anyway; the warning above is still the log record)"; fi
      else
        warning "The loom:pr override audit comment for PR #$PR_NUMBER (#7419) was NOT posted — 'merge-pr loom-pr-override-comment' exited $_lpoc_rc without the LOOM-MERGE-PR-COMMENT sentinel (a loom-daemon predating #8191's slice has no such verb). Advisory only: the merge and the override both already happened — only this explanatory note is missing, and an empty comment is never posted in its place. $(! declare -F _mp_daemon_roll_hint >/dev/null || _mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)")"
      fi
    fi
    return 0
  fi
  [[ $rc -eq 1 && "$msg" == "Merge blocked:"* ]] || msg="Merge blocked: PR #$PR_NUMBER's loom:pr review-signal guard (#7419) could not run — '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr loom-pr-guard' exited $rc without a recognized verdict. A guard that cannot run refuses the merge rather than passing it: a caller cannot tell 'reviewed' from 'never checked', so only a positive signal is accepted. $(_mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)")"
  if [[ "$DRY_RUN" == "true" ]]; then
    warning "[dry-run] Would BLOCK merge of PR #$PR_NUMBER: $msg"
    return 0
  fi
  error "$msg"
}

_release_champion_hold() { [[ "$RELEASE_HOLD" == "true" ]] || return 0; local op out rc=0 cm base_ref sg=(); op="$(gh api user --jq '.login // empty' 2>/dev/null)" || op=""; cm="$(_trusted_pr_comments "$REPO_NWO" "$PR_NUMBER")"; base_ref="$(echo "$PR_JSON" | jq -r '.base.ref // empty')"; [[ "${ALLOW_STALE_CHECKS:-false}" != "true" ]] || sg=(--allow-stale-checks); out="$(printf '%s\n' "$cm" | "${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr release-hold --pr "$PR_NUMBER" --head-sha "$PR_HEAD_SHA" --operator "$op" --labels "$PR_LABELS" --repo "$REPO_NWO" --base-ref "${base_ref:-${DEFAULT_BRANCH_NAME:-main}}" ${sg[@]+"${sg[@]}"} 2>/dev/null)" || rc=$?; if [[ $rc -ne 0 || "${out%%$'\n'*}" != "LOOM-HOLD-RELEASE-OK" ]]; then [[ $rc -eq 1 && "$out" == "Merge blocked:"* ]] || out="Merge blocked: --release-hold refused for PR #$PR_NUMBER: '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr release-hold' exited $rc without the LOOM-HOLD-RELEASE-OK signal (a loom-daemon predating #13517 has no such verb, or predating #16144 its --repo/--base-ref). Nothing was written. $(_mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)" release-hold)"; if [[ "$DRY_RUN" == "true" ]]; then warning "[dry-run] Would BLOCK merge of PR #$PR_NUMBER: $out"; return 0; fi; error "$out"; fi; [[ "${ALLOW_STALE_CHECKS:-false}" != "true" ]] || warning "--allow-stale-checks: PR #$PR_NUMBER is being released WITHOUT the stale-check guard (#16144); the audit comment records the override."; if [[ "$DRY_RUN" == "true" ]]; then warning "[dry-run] Would release the Champion hold on PR #$PR_NUMBER as @$op (comment + remove loom:blocked), then merge"; else _HOLD_RELEASE_PENDING=true; _HOLD_RELEASE_OP="$op"; _HOLD_RELEASE_COMMENT="${out#*$'\n'}"; fi; PR_LABELS="$(printf '%s\n' "$PR_LABELS" | grep -vx 'loom:blocked' || true)"; }
_check_verdict_label_contradiction() { local msg rc=0; msg="$(printf '%s\n' "$PR_LABELS" | LOOM_SEQUENCED_HOLD_REPO="${REPO_NWO:-}" "${LOOM_DAEMON_BIN:-loom-daemon}" merge-pr verdict-contradiction --pr "$PR_NUMBER" --head-sha "$PR_HEAD_SHA" 2>/dev/null)" || rc=$?; [[ $rc -eq 0 && "$msg" == "LOOM-VERDICT-CLEAN" ]] && return 0; if [[ $rc -eq 7 && "$msg" == "LOOM-SEQUENCED-HOLD "* ]]; then [[ "$DRY_RUN" != "true" ]] || { warning "[dry-run] Would HOLD merge of PR #$PR_NUMBER (exit 7): $msg"; return 0; }; echo "${msg%%$'\n'*}"; warning "${msg#*$'\n'}" >&2; warning "Exiting 7: held by a sequencing order (#11330); nothing was written. Re-queue — never a failure comment." >&2; exit 7; fi; [[ $rc -eq 1 && "$msg" == "Merge blocked:"* ]] || msg="Merge blocked: PR #$PR_NUMBER's verdict-label contradiction guard (#8112) could not run — '${LOOM_DAEMON_BIN:-loom-daemon} merge-pr verdict-contradiction' exited $rc without the LOOM-VERDICT-CLEAN signal. A guard that cannot run refuses the merge rather than passing it: a caller cannot tell 'found nothing' from 'never ran', so only a positive clean signal is accepted. $(_mp_daemon_roll_hint merge-pr "$(command -v "${LOOM_DAEMON_BIN:-loom-daemon}" 2>/dev/null || true)")"; if [[ "$DRY_RUN" == "true" ]]; then warning "[dry-run] Would BLOCK merge of PR #$PR_NUMBER: $msg"; return 0; fi; error "$msg"; }

_check_loom_pr_label
_release_champion_hold
_check_verdict_label_contradiction
}
