#!/usr/bin/env bash
# guard-destructive.sh — PreToolUse guard DISPATCHER (Loom-specific glue, #4041)
#
# The generic destructive-command pattern list this file used to contain has its
# canonical home in Repo Skills (https://github.com/rjwalters/repo), installed
# into consumer repos at .claude/skills/repo/hooks/guard-destructive.sh. That
# canonical guard carries the rjwalters/repo#29 curl-pipe false-positive fix and
# is the general-by-design tool installed in many non-Loom repos, so Loom defers
# to it instead of shipping (and separately maintaining) a second generic guard.
#
# This dispatcher decides at RUNTIME which generic guard to run:
#   1. The canonical Repo Skills guard, IF it is present AND compatible — it
#      passes EVERY probe in the shared list (lib/guard-probes.sh). This is the
#      preferred path in a repo that has Repo Skills installed.
#   2. Otherwise the vendored generic guard shipped alongside this file
#      (guard-destructive-generic.sh), so standalone-Loom repos WITHOUT Repo
#      Skills — and any repo whose canonical guard fails any probe — keep full
#      destructive-command coverage.
#
# THE PROBE LIST IS NOT HERE (#17473). It used to be, alongside a private copy
# in each installer (install.sh, scripts/install/manifest.sh) and in
# defaults/scripts/resync-installed.sh, and the copies drifted: 4 / 4 / 3 / 3.
# An installer that accepted a canonical guard this dispatcher refused skipped
# the vendored fallback the dispatcher still needed, and the repo was left with
# no generic guard at all — "neither guard available" below, a fail-open ALLOW.
# The markers, and the reasoning behind each probe (#4894, #5916, #5974), now
# live in ONE place, defaults/scripts/lib/guard-probes.sh, sourced below and
# read by every one of those consumers. To add or drop a probe, edit that file;
# nothing here changes.
#
# Any probe failing routes to the vendored fallback, which always carries all
# of them, so the dispatcher only ever defers to a canonical guard that
# genuinely offers equal-or-better coverage.
#
# Exactly one generic guard runs; never zero. That includes the window of the
# upgrade that first ships the probe library, when an older resync has installed
# this dispatcher but not yet the library: with no vendored copy either, the
# canonical guard runs unverified rather than no guard at all. Because the
# choice is made here at runtime rather than by rewriting .claude/settings.json,
# this file stays the
# `${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-destructive.sh` entry in settings —
# so Loom-ownership detection, the settings.json merge, and uninstall are all
# preserved, and there is never a window with zero generic guard wired even when
# Repo Skills' own coexistence-aware installer defers to Loom's entry.
#
# Loom-specific enforcement (the `gh pr merge` → merge-pr.sh redirect, the
# worktree pip-install block) lives in the separate guard-loom-workflow.sh hook;
# worktree path confinement lives in guard-worktree-paths.sh. Those stay
# Loom-owned and are unaffected by this dispatcher.
#
# Contract (same as any guard): reads the PreToolUse JSON on stdin, MUST never
# exit non-zero, and either `exec`s the resolved guard (which emits the
# deny/ask/allow decision from the same stdin) or exits 0 (allow) when no guard
# is available. Fail-open on any unexpected error.

# Fail-open: any unexpected error resolves to allow (exit 0), never breaks the
# tool call or wedges Claude Code in a retry loop.
trap 'exit 0' ERR

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd 2>/dev/null || echo ".")"

# Resolve the consuming repo's root, so CANONICAL_GUARD (below) points at the
# right `.claude/skills/repo/hooks/...` regardless of WHERE this dispatcher
# itself lives. One rule, in lib/repo-root.sh (#16397):
#
#   - $LOOM_PROJECT_ROOT, when the hook wiring resolved it. Both wirings pass
#     it: the project-level settings.json entry / hook-wiring.sh, and the
#     user-scope wrapper (provision-hooks.sh, Epic #3835 Phase 5, #4262) that
#     runs this dispatcher from the shared checkout for a consuming repo.
#   - else the cwd's git root.
#
# Never SCRIPT_DIR/../..: that is the repo root only for a project-level
# copy-mode install — the shared checkout for machine-level wiring, and the
# Loom payload for a linked install. With no root at all (not a git checkout,
# no env), the cwd is the best remaining guess for the consuming repo.
#
# VENDORED_GUARD is always a SCRIPT_DIR-relative sibling — correct in every
# layout, since guard-destructive-generic.sh ships alongside this dispatcher.
# shellcheck source=/dev/null
source "$SCRIPT_DIR/../scripts/lib/repo-root.sh" 2>/dev/null || true
CANONICAL_ROOT="$(_find_guard_root 2>/dev/null || echo "${LOOM_PROJECT_ROOT:-$PWD}")"
CANONICAL_GUARD="$CANONICAL_ROOT/.claude/skills/repo/hooks/guard-destructive.sh"
# Vendored copy of the canonical guard, shipped by Loom for standalone repos.
VENDORED_GUARD="$SCRIPT_DIR/guard-destructive-generic.sh"

# The shared compatibility predicate (#17473 — see the header). It ships beside
# this file in every layout, at ../scripts/lib/: <defaults>/scripts/lib/ in a
# checkout or the machine-level install, .loom/scripts/lib/ in a per-repo copy
# (populated by the same install that copied this file). If it cannot be
# sourced (a torn install), the canonical guard stays unverified and the
# vendored fallback runs instead; only when that is missing too does the
# canonical guard run unverified (the last resort below).
# shellcheck source=../scripts/lib/guard-probes.sh
source "$SCRIPT_DIR/../scripts/lib/guard-probes.sh" 2>/dev/null || true

# Prefer the canonical guard only when it passes every shared probe. The
# predicate's first test is the cheap bash-builtin `[[ -r ]]` (zero forks), so
# a repo without Repo Skills pays no extra process — preserving the guard's
# #3687 read-only fast path in that common case. In a dual-install repo the
# marker greps cost at most one fork per marker per command before the
# canonical guard's own fast path runs; each grep -qF short-circuits at the
# first match, and each later probe only runs once the earlier one has matched.
if declare -F _canonical_guard_compatible >/dev/null 2>&1; then
    # The list is available, so it is authoritative: the canonical guard runs
    # only when it passes every shared probe.
    if _canonical_guard_compatible "$CANONICAL_GUARD"; then
        exec bash "$CANONICAL_GUARD"
    fi
elif [[ ! -r "$VENDORED_GUARD" && -r "$CANONICAL_GUARD" ]]; then
    # Last resort, for one window only: this dispatcher is installed but its
    # library is not. That is the upgrade that introduces the library, seen
    # from a dual-install repo. The previous release's resync decides by its
    # own inline probes, removes the vendored copy because the canonical guard
    # passes them, installs this dispatcher in its hooks walk, and installs the
    # library only in the later scripts walk. Failing open here would leave a
    # repo that HAS a working canonical guard with no engine at all until the
    # library lands — or forever, if that run is interrupted. So, with nothing
    # else to run, the canonical guard runs unverified: it may lack a Loom-only
    # category, which is still more coverage than none. With the library
    # present the branch above is authoritative again, refusal included.
    exec bash "$CANONICAL_GUARD"
fi

# Fall back to the vendored generic guard (standalone-Loom repos, a repo whose
# Repo Skills copy fails any shared probe — #4894, #5916, #5974 — or one whose
# copy could not be verified at all).
if [[ -r "$VENDORED_GUARD" ]]; then
    exec bash "$VENDORED_GUARD"
fi

# Neither guard is available — allow (fail-open).
exit 0
