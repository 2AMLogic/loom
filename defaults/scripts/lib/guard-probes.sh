#!/usr/bin/env bash
# guard-probes.sh — the ONE compatibility predicate for the canonical Repo
# Skills guard (issue #17473).
#
# Source this file (do not exec). It defines LOOM_CANONICAL_GUARD_MARKERS and
# _canonical_guard_compatible, and nothing else: no other variables, no side
# effects, no output.
#
# Four consumers decide which generic guard protects a repo, and they must give
# the same answer for the same canonical guard
# (.claude/skills/repo/hooks/guard-destructive.sh):
#   * defaults/hooks/guard-destructive.sh — the runtime DISPATCHER, which
#     `exec`s the canonical guard only when it is compatible, else the vendored
#     guard shipped beside it;
#   * install.sh (canonical_guard_present / install_hooks_and_cli) — the Quick
#     Install path, which skips, and removes, the vendored copy when it is;
#   * scripts/install/manifest.sh — the installed-files manifest's #4041 skip;
#   * defaults/scripts/resync-installed.sh — which removes the untracked
#     vendored copy when it is.
#
# They used to carry a private copy of this list each, and the copies drifted:
# four probes in the dispatcher and resync, three in the installers (#17473).
# That is not a cosmetic gap. A canonical guard the installers accepted but the
# dispatcher refused made them skip the vendored fallback the dispatcher still
# needed, so the dispatcher found "neither guard available" and failed open: no
# generic guard ran at all. The list therefore lives here alone. To add or drop
# a probe, edit ONLY the array below. Every consumer reads it, and so do the
# subset matrices that cross-check them
# (tests/hooks/test-guard-destructive-dispatcher.sh,
# tests/hooks/test-guard-install-matrix.sh, tests/install/test-hooks-preserve.sh
# and defaults/scripts/tests/test-resync-installed.sh), so a probe cannot land
# in one site and not the others again.
#
# Reachability: every consumer sources it from beside itself —
# <defaults>/scripts/lib/ in a checkout or the machine-level install,
# .loom/scripts/lib/ in a per-repo install — which is also how the INSTALLED
# copy of resync-installed.sh reaches it. A consumer that cannot source it
# treats the canonical guard as NOT compatible, the direction that keeps the
# vendored fallback in place.
#
# resync-installed.sh consults TWO copies: the one beside itself (the release
# already installed) and the one in the source tree it is installing from (the
# release whose dispatcher this run installs). The canonical guard counts as
# compatible only when both agree, so an upgrade that adds a marker never
# strips the fallback the incoming dispatcher is about to need.

# EVERY marker is required; none is either/or. Each is matched as a fixed
# string (grep -F), so a marker may contain regex metacharacters (`|`) without
# meaning alternation.
#
# Four probes, (a)-(d). Probe (c) is two markers, both required.
#
# The canonical guard is preferred only when it genuinely offers equal-or-
# better coverage than the vendored guard, which always carries all of these.
# Probe (a) alone used to be sufficient, but it only proves the canonical
# guard picked up an unrelated upstream fix — it says nothing about whether the
# Loom-only categories actually run — so each of (b)-(d) pins one capability
# that would otherwise silently stop running (the Repo Skills 0.7.0 shape:
# repo#29 WITHOUT write-confinement, #4894).
LOOM_CANONICAL_GUARD_MARKERS=(
    # (a) VERSION probe (#4041). The canonical guard carries the
    #     rjwalters/repo#29 curl-pipe false-positive fix, detected by the
    #     marker comment standing in for "has the fix" (no semver arithmetic).
    'repo#29'
    # (b) CAPABILITY probe (#4894). The Bash-tool write-confinement category
    #     (`>`/`>>` redirection, `tee`, `sed -i`, `cp`/`mv` into a worktree-
    #     isolated main checkout, issue #4178), detected by the same stable
    #     decision-tag the vendored guard emits for that category. Loom's
    #     release-time re-vendoring preserves that section (including the tag)
    #     verbatim, so this only passes once the canonical guard genuinely
    #     implements the category — never as a side effect of an unrelated
    #     upstream change.
    'worktree-write-confinement'
    # (c) CAPABILITY probe (#5916), first marker: `gh --search` masking
    #     (#5797). See the note below the array for why two.
    '--comment|--search'
    # (c) CAPABILITY probe (#5916), second marker: `jq --arg`/`--argjson`
    #     masking (#5797/#5803).
    '--arg|--argjson'
    # (d) CAPABILITY probe (#5974). The ungated hard deny on
    #     `gh pr comment`/`gh issue comment --body @path` (issue #4523: this
    #     shape posts the literal string `@path` instead of expanding the
    #     file), detected by the stable decision-tag the vendored guard passes
    #     to its own deny() call for that rule. One marker for a four-tag rule
    #     family — see the note below the array.
    'gh-comment-body-literal-at'
)

# Probe (c) has no dedicated decision-tag to grep for: the #5797/#5803/#5809
# search/jq-value masking fix lives entirely inside strip_literal_text()'s
# flag-value redaction regex, which never calls deny() with a stable tag, and
# rjwalters/repo has not (yet) ported an equivalent fix upstream, so there is
# no established canonical marker text either. The cheapest reliable proxy is
# two independent substring checks for the adjacent flag pairs that appear
# ONLY inside that regex alternation (the `re =` assignment in
# guard-destructive-generic.sh's strip_literal_text()). BOTH must match: a
# canonical guard that masks only one of the two flag shapes still leaves the
# other false-DENYing, so partial coverage does not count.
#
# False-positive risk: near-zero — a guard would need to independently
# reproduce this exact regex-alternation shape (not just mention
# --search/--arg/--argjson individually) to satisfy both. False-negative risk:
# an upstream port that fixes the same false-DENY with a differently shaped
# regex (different flag ordering or a restructured alternation) would NOT be
# detected, and the vendored fallback would keep being preferred even though
# the canonical guard is fixed. That is the safe failure direction (never worse
# than today; always at least the vendored guard's coverage) — but this marker
# text is expected to need revisiting once rjwalters/repo ports a matching fix.
# Probe (c) is INERT today (never yet passing) for that reason: as of
# 2026-08-10 every real-world canonical guard fails it, so every repo with Repo
# Skills installed runs the vendored guard. That is intended — the dispatcher
# must not exec a canonical guard that still has this false-DENY — and the
# probe starts discriminating only once the fix is ported.
#
# Probe (d) gates on `gh-comment-body-literal-at` ALONE. It does NOT add
# separate probes for the three companion decision-tags the vendored guard
# also emits for the same underlying hazard (`gh-edit-body-literal-at` for
# `gh pr/issue edit --body @path`, and the `-var` suffixed tags for the same
# two rules reached through a shell-variable indirection, #4601/PR #4600). All
# four tags are added, changed and removed together in
# guard-destructive-generic.sh's history — one feature (issue #4523's
# `--body @path` protection) implemented as four deny() call sites, never
# edited independently — so a single marker is an adequate, low-maintenance
# proxy for "did this canonical guard port issue #4523's fix at all", with the
# same safe failure direction as probe (c): a guard that somehow ported only a
# subset fails this probe and routes to the vendored fallback, never the
# reverse.

# _canonical_guard_compatible <guard-path>
#   Returns 0 when <guard-path> is readable and carries EVERY marker in
#   LOOM_CANONICAL_GUARD_MARKERS; returns 1 otherwise — absent, unreadable, or
#   missing any one marker. Prints nothing.
#
#   Safe under `set -euo pipefail` and in an `if` condition. The `[[ -r ]]`
#   test is a bash builtin, so a repo without Repo Skills costs no fork; each
#   grep runs only once the one before it matched, and each short-circuits at
#   its first match (at most one fork per marker).
_canonical_guard_compatible() {
    local guard="$1" marker
    [[ -n "$guard" && -r "$guard" ]] || return 1
    for marker in "${LOOM_CANONICAL_GUARD_MARKERS[@]}"; do
        grep -qF -- "$marker" "$guard" 2>/dev/null || return 1
    done
    return 0
}
