# Role-prompt benchmark comparison

- **A**: `champion-stock-before-2026-12-26`: 8 cells, 24 trials, repeats=3, Loom commit `775b1dc1d126`, complete=True
- **B**: `champion-stock-after-2026-12-26`: 8 cells, 24 trials, repeats=3, Loom commit `0886ba8f6194`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `775b1dc1d126` | 23,490 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `0886ba8f6194` | 23,490 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (5 of 157)

- `defaults/.claude/commands/loom/champion-epic-guard-invariants.md`: removed (9,594 B)
- `defaults/.claude/commands/loom/champion-epic.md`: 74,843 B -> 74,938 B (sha256 `9ae9a926906e` -> `4e011d80a084`)
- `defaults/.claude/commands/loom/champion-issue-promo.md`: 83,331 B -> 83,435 B (sha256 `96a4cce2ffce` -> `bcbae44e5696`)
- `defaults/.claude/commands/loom/resync-pr-upstream-defects.md`: 38,447 B -> 38,671 B (sha256 `5d50ec633411` -> `3697ca7d5384`)
- `defaults/roles/resync-pr-upstream-defects.md`: 38,447 B -> 38,671 B (sha256 `5d50ec633411` -> `3697ca7d5384`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| role_fidelity/champion_pass/claude/opus/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,014,336 | 11,404 | 98.3 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,055,211 | 13,166 | 143.1 |  |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 2,400,784 | 23,076 | 164.4 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,716,632 | 22,598 | 184.1 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,962,117 | 8,155 | 229.8 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,524,015 | 6,445 | 207.6 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,901,065 | 8,090 | 210.3 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,125,329 | 8,868 | 259.6 |  |
| step_outcome/champion_targeted_pr/claude/opus/stock | 1/3 (0.33) | 0.60 | 3 | 0 | 1,021,460 | 9,930 | 88.2 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,191,812 | 9,971 | 103.8 |  |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,710,055 | 17,351 | 158.5 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,176,946 | 13,780 | 119.1 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.20 | 3 | 0 | 467,086 | 1,836 | 61.1 | 0/3 (0.00) | 0.20 | 3 | 0 | 378,983 | 1,504 | 48.5 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.20 | 3 | 0 | 456,950 | 1,713 | 47.8 | 0/3 (0.00) | 0.27 | 3 | 0 | 576,755 | 2,492 | 76.5 |  |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 1/24 (0.04) | 24 | 0 | 1,366,732 | 10,194 | 132.3 | $20.20 |
| B | 0/24 (0.00) | 24 | 0 | 1,343,210 | 9,853 | 142.8 | $19.97 |

Cells flagged "not enough runs": 0 of 8.
