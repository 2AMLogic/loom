# Role-prompt benchmark comparison

- **A**: `champion-pr-merge-shrink-before-2026-12-26`: 8 cells, 24 trials, repeats=3, Loom commit `None`, complete=True, resumed 1 time
- **B**: `champion-pr-merge-shrink-after-2026-12-26`: 8 cells, 24 trials, repeats=3, Loom commit `31ed8de8b8ba`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `None` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `31ed8de8b8ba` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (1 of 156)

- `defaults/.claude/commands/loom/champion-pr-merge.md`: 359,944 B -> 326,039 B (sha256 `6309b71b4868` -> `4b518ce8ba19`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| role_fidelity/champion_pass/claude/opus/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 922,554 | 12,696 | 138.5 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,320,885 | 14,323 | 127.5 |  |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 2,278,233 | 24,613 | 201.7 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,440,883 | 25,468 | 176.2 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,357,666 | 6,187 | 198.4 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,520,593 | 6,694 | 194.7 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,912,679 | 7,866 | 234.0 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,895,570 | 7,513 | 205.6 |  |
| step_outcome/champion_targeted_pr/claude/opus/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 992,758 | 9,904 | 99.6 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,238,751 | 11,740 | 101.6 |  |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,777,058 | 17,981 | 177.9 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,187,609 | 13,892 | 100.0 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.20 | 3 | 0 | 354,092 | 1,778 | 55.7 | 0/3 (0.00) | 0.20 | 3 | 0 | 330,467 | 1,347 | 40.6 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/stock | 1/3 (0.33) | 0.47 | 3 | 0 | 1,023,297 | 4,084 | 125.6 | 0/3 (0.00) | 0.20 | 3 | 0 | 347,112 | 1,571 | 47.3 |  |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 1/24 (0.04) | 24 | 0 | 1,327,292 | 10,639 | 153.9 | $19.22 |
| B | 0/24 (0.00) | 24 | 0 | 1,285,234 | 10,318 | 124.2 | $20.26 |

Cells flagged "not enough runs": 0 of 8.
