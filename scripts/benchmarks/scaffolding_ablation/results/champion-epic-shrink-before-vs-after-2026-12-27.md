# Role-prompt benchmark comparison

- **A**: `champion-epic-shrink-before-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `None`, complete=True
- **B**: `champion-epic-shrink-after-2026-12-27`: 8 cells, 24 trials, repeats=3, Loom commit `None`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `None` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `None` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (1 of 154)

- `defaults/.claude/commands/loom/champion-epic.md`: 74,938 B -> 68,541 B (sha256 `4e011d80a084` -> `8a7439e208a5`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| role_fidelity/champion_pass/claude/opus/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,177,718 | 12,440 | 107.5 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,001,875 | 13,563 | 117.8 |  |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 2,261,294 | 19,787 | 140.3 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,137,638 | 21,988 | 156.4 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,658,699 | 6,890 | 210.6 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,354,756 | 6,975 | 191.8 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,240,505 | 6,376 | 167.3 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,756,220 | 8,524 | 203.3 |  |
| step_outcome/champion_targeted_pr/claude/opus/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,172,133 | 10,485 | 140.9 | 0/3 (0.00) | 0.40 | 3 | 0 | 999,265 | 10,975 | 115.8 |  |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,404,449 | 13,536 | 197.5 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,540,074 | 12,236 | 84.9 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 615,320 | 2,395 | 71.4 | 0/3 (0.00) | 0.40 | 3 | 0 | 650,769 | 2,363 | 72.6 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/stock | 1/3 (0.33) | 0.73 | 3 | 0 | 819,503 | 2,576 | 171.8 | 1/3 (0.33) | 0.60 | 3 | 0 | 1,023,434 | 3,663 | 117.1 |  |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 1/24 (0.04) | 24 | 0 | 1,293,703 | 9,311 | 150.9 | $19.99 |
| B | 1/24 (0.04) | 24 | 0 | 1,308,004 | 10,036 | 132.5 | $20.02 |

Cells flagged "not enough runs": 0 of 8.
