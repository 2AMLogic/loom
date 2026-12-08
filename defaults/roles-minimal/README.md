# Minimal Loom Role Contracts (`LOOM_PROMPT_PROFILE=minimal`)

Concise (<2 KB, ~250–320 word) descriptive role contracts inspired by *Freehand: The Bitter Lesson Comes to Agent Harnesses* (`arXiv:2612.02442`).

## Design Principle

Loom's mechanical invariants live in `loom-daemon` and `.loom/scripts/` (`forge check-claim`, `worktree.sh`, `preflight`, `create-pr.sh`, `post-verdict.sh`, `curation-complete`), not in 100–250 KB of procedural prompt prose.

For frontier models, these contracts state **only**:
1. **Outcome & quality bar** (including anti-accretion authority: prefer simplifying or removing harmful scaffolding over layering new special cases).
2. **Mechanical state-transition commands** (whose own exit codes and error messages enforce preconditions).
3. **Hard verification gates** (`buildGate` / tests / CI).

How to explore the codebase, write scripts, structure tests, and debug failures is left entirely to the model.

## Enabling

Set `LOOM_PROMPT_PROFILE=minimal` when dispatching through `spawn-worker.sh`, `spawn-claude.sh`, `spawn-codex.sh`, `spawn-freehand.sh`, or `loom-daemon spawn-worker`. Default (`unset` or `stock`) preserves the legacy `defaults/roles/*.md` prompts unchanged.
