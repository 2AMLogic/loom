# Role-prompt benchmark comparison

- **A**: `sweep-before-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `34a59d21106f`, complete=True, resumed 1 time
- **B**: `sweep-after-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `f1c03baa4f81`, complete=True, resumed 1 time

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
| sweep/sweep_dry_run_issue_set/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.76 | 3 | 0 | 426,355 | 1,166 | 42.9 | 0/3 (0.00) | 0.82 | 3 | 0 | 456,110 | 1,277 | 42.7 |  |
| sweep/sweep_dry_run_issue_set/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.82 | 3 | 0 | 657,188 | 2,136 | 62.7 | 0/3 (0.00) | 0.85 | 3 | 0 | 587,852 | 2,578 | 70.4 |  |
| sweep/sweep_dry_run_pr_set/claude/opus/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 354,631 | 2,960 | 27.4 | 3/3 (1.00) | 1.00 | 3 | 0 | 326,611 | 2,868 | 25.6 |  |
| sweep/sweep_dry_run_pr_set/claude/sonnet/stock | 3/3 (1.00) | 1.00 | 3 | 0 | 581,105 | 5,182 | 42.0 | 3/3 (1.00) | 1.00 | 3 | 0 | 612,849 | 5,005 | 37.4 |  |
| sweep/sweep_dry_run_pr_set/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.77 | 3 | 0 | 359,497 | 1,080 | 40.5 | 0/3 (0.00) | 0.80 | 3 | 0 | 327,232 | 1,039 | 37.1 |  |
| sweep/sweep_dry_run_pr_set/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.90 | 3 | 0 | 480,431 | 1,336 | 41.0 | 0/3 (0.00) | 0.87 | 3 | 0 | 434,230 | 1,277 | 38.8 |  |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 9/24 (0.38) | 24 | 0 | 533,146 | 3,132 | 43.1 | $9.40 |
| B | 9/24 (0.38) | 24 | 0 | 510,569 | 3,163 | 42.7 | $9.40 |

Cells flagged "not enough runs": 0 of 8.
