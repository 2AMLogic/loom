# Role-prompt benchmark comparison

- **A**: `champion-reference-shrink-before-2026-12-28`: 8 cells, 24 trials, repeats=3, Loom commit `None`, complete=True
- **B**: `champion-reference-shrink-after-2026-12-28`: 8 cells, 24 trials, repeats=3, Loom commit `None`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `None` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `None` | 23,923 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (1 of 153)

- `defaults/.claude/commands/loom/champion-reference.md`: 60,115 B -> 53,617 B (sha256 `072df68e3a97` -> `704f204e6370`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| role_fidelity/champion_pass/claude/opus/stock | 0/3 (0.00) | 0.72 | 3 | 0 | 997,512 | 12,764 | 106.8 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,000,430 | 12,837 | 111.1 |  |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 2,715,973 | 22,672 | 163.6 | 0/3 (0.00) | 0.72 | 3 | 0 | 2,329,205 | 21,109 | 153.8 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,278,241 | 6,636 | 179.0 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,363,462 | 6,581 | 182.9 |  |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,914,299 | 7,988 | 190.6 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,043,105 | 8,551 | 218.5 |  |
| step_outcome/champion_targeted_pr/claude/opus/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 894,065 | 8,882 | 112.1 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,098,182 | 10,400 | 90.0 |  |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,302,412 | 13,621 | 110.0 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,765,726 | 13,667 | 104.1 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 711,369 | 2,762 | 81.9 | 0/3 (0.00) | 0.40 | 3 | 0 | 603,980 | 2,111 | 67.6 |  |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 947,884 | 3,118 | 101.6 | 1/3 (0.33) | 0.60 | 3 | 0 | 1,254,078 | 4,936 | 163.6 |  |

## Totals over the 8 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 0/24 (0.00) | 24 | 0 | 1,345,219 | 9,805 | 130.7 | $19.95 |
| B | 1/24 (0.04) | 24 | 0 | 1,432,271 | 10,024 | 136.5 | $20.42 |

Cells flagged "not enough runs": 0 of 8.
