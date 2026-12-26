# Role-prompt benchmark comparison

- **A**: `judge-verdict-codex12-before-2026-12-26`: 1 cells, 12 trials, repeats=12, Loom commit `3a37aab346d2`, complete=True
- **B**: `judge-verdict-codex12-after-2026-12-26`: 1 cells, 12 trials, repeats=12, Loom commit `36fd49aa754d`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `3a37aab346d2` | 23,490 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `36fd49aa754d` | 23,490 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (4 of 156)

- `defaults/.claude/commands/loom/judge-rebase.md`: removed (536 B)
- `defaults/.claude/commands/loom/judge.md`: 20,745 B -> 20,664 B (sha256 `40e29e8b6351` -> `9f0bbe48ef41`)
- `defaults/roles/judge-rebase.md`: removed (536 B)
- `defaults/roles/judge.md`: 20,745 B -> 20,664 B (sha256 `40e29e8b6351` -> `9f0bbe48ef41`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| step_outcome/judge_targeted_verdict/codex/gpt-6.2-sol/stock | 7/12 (0.58) | 0.58 | 12 | 0 | 661,103 | 3,668 | 91.5 | 6/12 (0.50) | 0.50 | 12 | 0 | 581,231 | 3,558 | 87.4 |  |

## Totals over the 1 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 7/12 (0.58) | 12 | 0 | 661,103 | 3,668 | 91.5 | $2.11 |
| B | 6/12 (0.50) | 12 | 0 | 581,231 | 3,558 | 87.4 | $1.93 |

Cells flagged "not enough runs": 0 of 1.
