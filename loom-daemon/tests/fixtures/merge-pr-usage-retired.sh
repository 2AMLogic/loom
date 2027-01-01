#!/usr/bin/env bash
# FROZEN COPY of merge-pr.sh's `show_help` as it stood immediately before
# #8191's slice moved its text to `loom-daemon merge-pr usage`
# (loom-daemon/src/merge_pr/usage.rs + usage.txt).
#
# This is a TEST FIXTURE, not a live script. Nothing sources it in production.
#
# WHAT IS VERBATIM, AND WHAT IS NOT
#
# Per defaults/docs/verification-recipes.md §6 ("say explicitly WHICH
# implementation it models"):
#
#   * VERBATIM, character for character: the whole `show_help` function —
#     its name, its four-space indent, the UNQUOTED `cat << EOF` heredoc and
#     every body line, copied from merge-pr.sh at the parent of this slice's
#     commit, except at the DELIBERATE REVISIONS listed below.
#   * RECONSTRUCTED: nothing. Only this header was added. The retired caller
#     (`if [[ $1 == --help || $1 == -h ]]; then show_help; exit 0; fi`) is
#     not copied: tests/merge_pr_usage_differential.rs calls `show_help`
#     directly and compares its stdout with the port's.
#
# DELIBERATE REVISIONS
#
# The body is no longer byte-identical to the pre-#8191 heredoc where a
# later issue deliberately changed the help text. Each one is applied to
# this body and to usage.txt in the SAME commit, so the differential keeps
# pinning the port to ONE frozen text and still fails on an edit to either
# file alone:
#
#   * #15258: scoped the --no-cleanup-* and LOOM_PRESERVE_WORKTREE caveats
#     to what each one controls.
#   * #15749: stated the no-daemon case from #15714 — the two --no-cleanup-*
#     flags, and a LOOM_PRESERVE_WORKTREE=1 in the script's own environment,
#     apply on GitHub's default path when no running loom-daemon watches the
#     workspace.
#   * #17273: documented --allow-missing-required <context> beside
#     --allow-red-required <context>.
#   * #17672: added exit 10 (the protected-file gate holds the PR) and named
#     that gate's unreadable evidence under exit 5.
#
# DO NOT "fix" anything here. If the Rust should diverge from this, that is a
# deliberate behaviour change that belongs in its own issue: land it by
# editing this body and usage.txt together, as the revisions above were, with
# a comment in tests/merge_pr_usage_differential.rs saying why.
# Function to show help
show_help() {
    cat << EOF
Loom PR Merge - Worktree-safe merge using forge API (GitHub or Gitea)

Usage: ./.loom/scripts/merge-pr.sh <pr-number> [options]

Merges a PR via the forge API (not 'gh pr merge') to avoid
"already used by worktree" errors when merging from inside a worktree.

Supports both GitHub and Gitea forges. Forge detection is automatic
(see forge-helpers.sh for details).

Options:
  --no-cleanup-worktree  Skip local worktree AND local branch cleanup
                         after merge. It has no effect on GitHub's default
                         path (no --worktree-path, no --remove-ignored) while
                         a loom-daemon that watches this workspace is running:
                         the daemon's merge-observation pass owns cleanup there
                         (#14905) and cannot see this flag. With no such daemon
                         the script cleans up inline and the flag applies
                         (#15714). On a non-GitHub forge, or alongside
                         --worktree-path or --remove-ignored, it skips only this
                         script's own inline cleanup; on GitHub the daemon's
                         pass can still clean up when it observes the merge.
                         LOOM_PRESERVE_WORKTREE=1 in the daemon's environment
                         makes that merge-observation pass skip cleanup (the
                         periodic reapers have their own settings).
  --cleanup-worktree     (no-op, worktree cleanup is now the default)
  --worktree-path <dir>  Explicit worktree path to clean up. Bypasses the
                         .loom-managed sentinel guard (caller asserts
                         responsibility — this is the documented opt-in
                         for removing non-Loom worktrees). Also deletes
                         the matching local branch via 'git branch -d'
                         (Git refuses on unmerged commits).
  --remove-ignored       With --worktree-path: also remove the worktree when it
                         holds gitignored files that are not regenerable build
                         artifacts (#13599). Without it such a worktree is kept
                         and the files are listed with their total size.
                         node_modules, target, .venv, __pycache__ and Loom's own
                         markers never count.
  --dry-run              Show what would happen without merging
  --auto                 No-op (#12063): merge-pr no longer waits for checks;
                         GitHub's required checks gate the merge call itself.
  --allow-stacked-children
                         Bypass the pre-merge merge-ordering guard's remaining
                         hard-block path. By default (#7982) the guard pins
                         the parent's tip to refs/loom/parent/<branch> and
                         WARNS instead of blocking when open stacked CHILD PRs
                         target the parent branch (feature/issue-N) — see
                         #3747 item 2. It still hard-blocks only when the tip
                         could not be pinned; this flag skips past that.
                         Operator asserts responsibility, mirroring
                         --worktree-path.
  --allow-red-tree       Proceed past a failing repo-declared merge.treeChecks
                         gate (checks run on base + PR head, #10026). Warns and
                         records an audit PR comment. Operator asserts
                         responsibility.
  --allow-red-required <context>
                         Repeatable. Merge over a red REQUIRED status-check
                         context, for exactly the named context(s). Otherwise
                         a merge refuses (exit 1) on any red required context
                         and holds (exit 5) on a missing or pending one, even
                         with a token that could bypass branch protection
                         (#10688). Warns and, on a real merge, records an
                         audit PR comment.
  --allow-missing-required <context>
                         Repeatable. Merge over a missing (not reported) or
                         pending REQUIRED status-check context, for exactly the
                         named context(s) — e.g. during a GitHub Actions outage
                         when required workflows never start (#17273). Does NOT
                         override red/failing contexts; any other missing or
                         pending context still holds (exit 5). Warns and, on a
                         real merge, records an audit PR comment.
  --allow-unapproved     Bypass the pre-merge loom:pr review-signal guard.
                         By default the script refuses to merge (exit 1) a
                         PR whose current head does not carry the loom:pr
                         label — the only forge-visible signal Judge
                         reviewed that head (it may have been cleared by a
                         staleness guard, e.g. after a Doctor rebase). This
                         flag bypasses that block; the operator asserts
                         responsibility, mirroring --allow-stacked-children.
                         The bypass is always logged as a warning and, on a
                         real (non-dry-run) merge, best-effort recorded as a
                         PR comment audit trail too.
  --merge-method M       Request squash|merge|rebase instead of auto-detect; validated via loom-daemon against the repo's actually-allowed strategies — fails rather than silently falling back to squash if disallowed (#8845).
  --no-cleanup-primary   Skip automatic primary-checkout branch cleanup (#5015).
                         When the merged branch is checked out in the PRIMARY
                         repo checkout (not a worktree), the script normally
                         auto-checks-out the default branch and force-deletes
                         it there ONLY when provably safe (clean tree, no
                         stash entries, tip matches the merged PR head SHA).
                         Pass this to always print manual instructions instead.
                         Like --no-cleanup-worktree it has no effect on
                         GitHub's default path (no --worktree-path, no
                         --remove-ignored) while a loom-daemon that watches
                         this workspace is running: the daemon's
                         merge-observation pass owns primary-checkout cleanup
                         there (#14905) and cannot see the flag. With no such
                         daemon the script cleans up inline and the flag
                         applies (#15714). On a non-GitHub forge, or
                         alongside --worktree-path or --remove-ignored, it
                         skips only this script's own inline cleanup; on
                         GitHub the daemon's pass can still clean up when it
                         observes the merge.
                         LOOM_PRESERVE_WORKTREE=1 in the daemon's environment
                         makes that merge-observation pass skip cleanup (the
                         periodic reapers have their own settings).
  --cleanup-primary      (no-op, primary-checkout cleanup is the default)
  --expected-head <sha>  Fail-closed head pin (#11859): refuse with exit 8 unless
                         the PR head is exactly this full commit SHA, and gate
                         the forge merge call on it. Any later head move exits
                         3 (the #8164 self-sync retry is declined under the
                         pin). A targeted Champion passes the head it evaluated.
  -h, --help             Show this help and exit

By default, the local worktree AND the local branch it held are cleaned up
after a successful merge (#4100). Pass --no-cleanup-worktree to skip both
(e.g., when other terminals may have their CWD inside the worktree, or you
want to keep a branch with unpushed commits) wherever this script runs the
cleanup itself: a non-GitHub forge, --worktree-path / --remove-ignored, or
a GitHub checkout that no running loom-daemon watches (#15714). On GitHub's
default path, while such a daemon is running, the flag has no effect (see
"Cleanup ownership" below).

Cleanup is restricted to Loom-managed worktrees (those under
.loom/worktrees/issue-N that contain a .loom-managed sentinel file written
by worktree.sh). User-provisioned worktrees at other paths are never
removed by the default code path. Set LOOM_PRESERVE_WORKTREE=1 in the
script's environment to skip its inline cleanup.

Cleanup ownership on GitHub (#14905): while a loom-daemon that watches this
workspace is running, and unless --worktree-path or --remove-ignored is
passed, this script runs no cleanup itself. The daemon's merge-observation
pass removes the worktree, deletes its local branch and auto-cleans the
primary checkout on its own later tick, under the same safety gates. It
cannot see --no-cleanup-worktree or --no-cleanup-primary, so both flags have
no effect there, and neither does a LOOM_PRESERVE_WORKTREE=1 set only for
this script: the pass reads that variable from the daemon's own
environment, which is that pass's one opt-out. It does not control the
periodic worktree and primary-checkout reapers, which have their own enable
settings and eligibility checks and can still reap an eligible merged
worktree after its grace period. With no such daemon the script runs the
cleanup itself, and both flags and a LOOM_PRESERVE_WORKTREE=1 in its own
environment apply (#15714).

Local branch deletion (#4100): every cleanup path — including the case
where no worktree exists at all — attempts to delete the merged PR's local
branch. Safety is determined by comparing the local branch tip to the
merged PR's head SHA (not 'git branch --merged', which is always false for
a squash merge): a matching tip uses 'git branch -D'; a non-matching tip
(unpushed local work) falls back to 'git branch -d', which keeps the
branch and reports it instead of force-deleting. The branch currently
checked out (main worktree or any other) is never deleted, and the repo's
default branch is never a delete target.

Primary-checkout auto-cleanup (#5015): the one exception to "checked out
branches are never deleted" is when the branch is checked out in the repo's
PRIMARY checkout specifically (not a linked worktree) AND it is provably
safe — the tip-matches-head safety check above passed, the primary
checkout's working tree is clean, and it has no stash entries. In that case
the script checks out the default branch there and force-deletes the merged
branch automatically instead of just printing instructions. Pass
--no-cleanup-primary to always print the manual instructions instead. On
GitHub's default path it has no effect while a loom-daemon that watches this
workspace is running (see "Cleanup ownership" above); with no such daemon
the script cleans up inline and the flag applies (#15714).

When --worktree-path <dir> is passed explicitly, the operator is taking
responsibility for the cleanup decision: the sentinel guard is bypassed
for that one path. The path is validated against 'git worktree list'
and rejected if it is not a worktree of this repository.

Discovery fallback: if neither .loom/worktrees/issue-N/ nor
.loom/worktrees/pr-<PR_NUMBER>/ exists, the script walks
'git worktree list --porcelain' looking for a worktree whose branch
matches the merged PR head branch. It NEVER auto-removes a discovered
user-owned worktree; it only logs the path and suggests re-running with
--worktree-path <found-path>.

Precedence (highest wins) for cleanup this script runs itself:
  1. LOOM_PRESERVE_WORKTREE=1     (always skip cleanup)
  2. --no-cleanup-worktree        (always skip cleanup; warns if combined
                                  with --worktree-path)
  3. --worktree-path <dir>        (explicit path; bypasses sentinel)
  4. default: .loom/worktrees/issue-N or pr-N + sentinel guard
On GitHub's default path (see "Cleanup ownership" above), while a
loom-daemon that watches this workspace is running, no --no-cleanup-* flag
applies: the daemon's merge-observation pass cleans up on its own, and
LOOM_PRESERVE_WORKTREE=1 in the daemon's environment is that pass's only
opt-out (the periodic reapers are separate). With no such daemon this
script runs the cleanup itself and the precedence above applies (#15714).

Exit codes:
  0 = merged (or --help) · 1 = failed
  3 = PR head moved past the SHA this attempt gated on (#5579) · 5 = held: a required status check is missing, pending or red on this head (#10688, #12063), or the protected-file gate must retry after a base change, unreadable evidence or a failed hold write (#17672) — neither is a failure; retry later
  4 = retired (#12063): no longer emitted
  7 = held by a sequencing order, loom:pr + loom:sequenced only (#11330; prints LOOM-SEQUENCED-HOLD pr=N after=M) — nothing written; retry later
  8 = --expected-head refused: the PR head is not the SHA the caller evaluated (#11859; prints LOOM-EXPECTED-HEAD-MISMATCH pr=N expected=S actual=S) — nothing written; re-evaluate, never retry blind
  10 = held: the PR changes a protected file and this head has neither two Judge approvals from different runtimes nor an operator release (#17672). A second Judge or --release-hold can clear that hold. An independent park at the final gate also stops the merge. Both print LOOM-KEPT-SET-HELD pr=N

Examples:
  ./.loom/scripts/merge-pr.sh 123
    Merges PR #123 (squash), deletes remote branch, cleans up worktree

  ./.loom/scripts/merge-pr.sh 123 --dry-run
    Shows what would happen without merging

  ./.loom/scripts/merge-pr.sh 123 --no-cleanup-worktree
    Merges PR but skips this script's own inline worktree cleanup (a
    non-GitHub forge, --worktree-path, --remove-ignored, or a GitHub
    checkout that no running loom-daemon watches). On GitHub the
    daemon's merge-observation pass can still remove the worktree and
    branch when it observes the merge, regardless of this flag; to make
    that pass skip cleanup, set LOOM_PRESERVE_WORKTREE=1 in the daemon's
    environment (the periodic reapers have their own settings).

  ./.loom/scripts/merge-pr.sh 123 --worktree-path ../adhoc-wt
    Merges PR #123 and removes the worktree at ../adhoc-wt plus its
    matching local branch (bypasses the .loom-managed sentinel guard).

  ./.loom/scripts/merge-pr.sh 123 --no-cleanup-primary
    Merges PR but always prints manual instructions instead of
    auto-cleaning a branch checked out in the primary repo checkout during
    this script's own inline cleanup (a non-GitHub forge, --worktree-path,
    --remove-ignored, or a GitHub checkout that no running loom-daemon
    watches). On GitHub the daemon's merge-observation pass can still
    switch the primary checkout to the default branch and delete the
    merged branch when it observes the merge, regardless of this flag.

  ./.loom/scripts/merge-pr.sh 123 --allow-unapproved
    Merges PR #123 even though it does not carry loom:pr (no forge-visible
    Judge review signal for the current head). Logs a warning and posts a
    PR comment recording the override.
EOF
}
