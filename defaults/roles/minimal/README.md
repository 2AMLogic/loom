# Minimal Loom Role Contracts (`defaults/roles/minimal/`)

Concise contracts for all 9 autonomous Loom roles (`builder`, `judge`, `curator`, `doctor`, `champion`, `guide`, `auditor`, `architect`, `hermit`), inspired by *Freehand* (`arXiv:2612.02442`) and validated across 94 paired trials (`docs/research/scaffolding-ablation-2026-12.md`).

## Design Principle

Mechanical invariants live in `loom-daemon`, `.loom/hooks/`, and `.loom/scripts/` (`forge check-claim`, `worktree.sh`, `preflight`, `create-pr.sh`, `post-verdict.sh`, `doctor-handback`, `merge-pr.sh`, `curation-complete`), not procedural prompt prose.

These contracts state **only**:
1. **Outcome & quality bar** (prefer simplifying or removing harmful scaffolding over layering special cases).
2. **Mechanical state-transition commands** (whose exit codes and error messages enforce preconditions).
3. **Hard verification gates** (`buildGate` / tests / CI).

How to explore the codebase, write scripts, structure tests, and debug failures is left to the model.

## Enabling

Default `runtimes.promptProfile` is `"auto"`, running the contract here for `/loom:<role>` launches that have one and leaving other launches (no prompt, free-form prompts, `/loom:sweep*`, roles without a contract) on stock prompts and tools.

Override via `runtimes.promptProfile` (or `runtimes.rolePromptProfiles.<role>`) to `"minimal"`, `"freehand"`, `"slim-tools"`, or `"stock"` in `.loom/config.json`, or `LOOM_PROMPT_PROFILE`:

```json
{ "runtimes": { "promptProfile": "stock" } }
```

On Claude Code, `auto` routes Frontier models to `Bash`-only `freehand` and Executor models to six-tool `minimal`; see [`runtime-adapters.md`](../../docs/runtime-adapters.md#runtimespromptprofile-and-runtimesrolepromptprofiles). Installed copies sync to `.loom/roles/minimal/*.md`.
