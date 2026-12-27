# Role-prompt benchmark comparison

- **A**: `sweep-before-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `34a59d21106f`, complete=True
- **B**: `sweep-after-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `f1c03baa4f81`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `34a59d21106f` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `f1c03baa4f81` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (3 of 154)

- `defaults/.claude/commands/loom/sweep-arguments.md`: 81,646 B -> 81,743 B (sha256 `bd4e53b54061` -> `12d032683252`)
- `defaults/.claude/commands/loom/sweep-examples.md`: removed (7,715 B)
- `defaults/.claude/commands/loom/sweep.md`: 12,794 B -> 12,564 B (sha256 `6bd7a4ae562b` -> `3e775fa5930e`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| sweep/sweep_dry_run_issue_set/claude/opus/stock | 0/3 (0.00) | 0.91 | 3 | 0 | 522,394 | 4,411 | 37.4 | 0/3 (0.00) | 0.91 | 3 | 0 | 495,763 | 4,400 | 38.9 |  |
| sweep/sweep_dry_run_issue_set/claude/sonnet/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 883,572 | 6,782 | 50.8 | 3/3 (1.00) | 1.00 | 3 | 0 | 843,903 | 6,862 | 50.3 |  |
| sweep/sweep_dry_run_issue_set/codex/gpt-6.2-astra/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |
| sweep/sweep_dry_run_issue_set/codex/gpt-6.2-sol/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |
| sweep/sweep_dry_run_pr_set/claude/opus/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 354,631 | 2,960 | 27.4 | 3/3 (1.00) | 1.00 | 3 | 0 | 326,611 | 2,868 | 25.6 |  |
| sweep/sweep_dry_run_pr_set/claude/sonnet/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 581,105 | 5,182 | 42.0 | 3/3 (1.00) | 1.00 | 3 | 0 | 612,849 | 5,005 | 37.4 |  |
| sweep/sweep_dry_run_pr_set/codex/gpt-6.2-astra/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |
| sweep/sweep_dry_run_pr_set/codex/gpt-6.2-sol/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 9/12 (0.75) | 12 | 12 | 585,425 | 4,834 | 39.4 | $5.51 |
| B | 9/12 (0.75) | 12 | 12 | 569,781 | 4,784 | 38.0 | $5.53 |

Cells flagged "not enough runs": 4 of 8.
