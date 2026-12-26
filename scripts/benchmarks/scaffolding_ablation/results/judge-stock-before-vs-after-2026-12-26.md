# Role-prompt benchmark comparison

- **A**: `judge-stock-before-2026-12-26`: 6 cells, 18 trials, repeats=3, Loom commit `3a37aab346d2`, complete=True
- **B**: `judge-stock-after-2026-12-26`: 6 cells, 18 trials, repeats=3, Loom commit `36fd49aa754d`, complete=True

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
| ablation/judge_defect_recall/claude/sonnet/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 171,928 | 4,786 | 113.5 | 3/3 (1.00) | 1.00 | 3 | 0 | 145,870 | 4,684 | 37.1 |  |
| ablation/judge_defect_recall/codex/gpt-6.2-sol/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 280,021 | 2,340 | 101.8 | 3/3 (1.00) | 1.00 | 3 | 0 | 272,898 | 2,519 | 86.7 |  |
| step_outcome/judge_targeted_noop/claude/sonnet/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 99,381 | 539 | 33.0 | 3/3 (1.00) | 1.00 | 3 | 0 | 99,184 | 467 | 6.2 |  |
| step_outcome/judge_targeted_noop/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.80 | 3 | 0 | 134,595 | 377 | 46.1 | 0/3 (0.00) | 0.80 | 3 | 0 | 144,977 | 513 | 27.4 |  |
| step_outcome/judge_targeted_verdict/claude/sonnet/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 371,473 | 4,988 | 98.3 | 3/3 (1.00) | 1.00 | 3 | 0 | 380,590 | 4,521 | 34.9 |  |
| step_outcome/judge_targeted_verdict/codex/gpt-6.2-sol/stock | 2/3 (0.67) | 0.67 | 3 | 0 | 817,063 | 3,669 | 133.3 | 0/3 (0.00) | 0.00 | 3 | 0 | 453,741 | 1,932 | 67.0 |  |

## Totals over the 6 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 14/18 (0.78) | 18 | 0 | 312,410 | 2,783 | 87.7 | $2.12 |
| B | 12/18 (0.67) | 18 | 0 | 249,543 | 2,439 | 43.2 | $1.87 |

Cells flagged "not enough runs": 0 of 6.
