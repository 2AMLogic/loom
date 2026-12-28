# Role-prompt benchmark comparison

- **A**: `champion-issue-promo-shrink-before-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `None`, complete=True
- **B**: `champion-issue-promo-shrink-after-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `2adeecc039a8`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `None` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `2adeecc039a8` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (1 of 154)

- `defaults/.claude/commands/loom/champion-issue-promo.md`: 83,435 B -> 74,177 B (sha256 `bcbae44e5696` -> `0cc24f88af7e`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| role_fidelity/champion_pass/claude/opus/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,220,397 | 12,981 | 107.3 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,096,270 | 13,019 | 111.5 |  |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 2,354,781 | 21,615 | 143.2 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,524,171 | 21,071 | 141.0 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |
| step_outcome/champion_targeted_pr/claude/opus/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,039,602 | 10,555 | 88.9 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,014,190 | 9,184 | 77.0 |  |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,518,253 | 15,159 | 104.2 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,809,727 | 17,923 | 121.8 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/stock | 0/0 | - | 0 | 3 | - | - | - | 0/0 | - | 0 | 3 | - | - | - | not enough runs (A: 0 valid runs, 3 voids); not enough runs (B: 0 valid runs, 3 voids) |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 0/12 (0.00) | 12 | 12 | 1,533,258 | 15,077 | 110.9 | $11.93 |
| B | 0/12 (0.00) | 12 | 12 | 1,611,089 | 15,300 | 112.8 | $11.96 |

Cells flagged "not enough runs": 4 of 8.
