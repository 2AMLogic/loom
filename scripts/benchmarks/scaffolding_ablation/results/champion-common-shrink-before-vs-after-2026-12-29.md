# Role-prompt benchmark comparison

- **A**: `champion-common-shrink-before-2026-12-29`: 4 cells, 12 trials, repeats=3, Loom commit `None`, complete=True
- **B**: `champion-common-shrink-after-2026-12-29`: 4 cells, 12 trials, repeats=3, Loom commit `None`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `None` | 24,138 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |
| B | `None` | 24,138 B | 2.1.358 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (1 of 153)

- `defaults/.claude/commands/loom/champion-common.md`: 37,527 B -> 31,946 B (sha256 `36f35bd7087c` -> `86cfc6c493dd`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| role_fidelity/champion_pass/claude/opus/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 1,241,976 | 13,703 | 126.2 | 0/3 (0.00) | 0.67 | 3 | 0 | 1,053,807 | 12,905 | 113.7 |  |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/3 (0.00) | 0.67 | 3 | 0 | 2,700,696 | 21,270 | 156.7 | 0/3 (0.00) | 0.67 | 3 | 0 | 2,061,308 | 21,818 | 156.7 |  |
| step_outcome/champion_targeted_pr/claude/opus/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,029,002 | 10,383 | 91.3 | 1/3 (0.33) | 0.60 | 3 | 0 | 767,539 | 7,725 | 167.2 |  |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/3 (0.00) | 0.40 | 3 | 0 | 1,404,293 | 14,498 | 110.0 | 0/3 (0.00) | 0.40 | 3 | 0 | 1,644,984 | 13,911 | 101.4 |  |

## Totals over the 4 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 0/12 (0.00) | 12 | 0 | 1,593,992 | 14,964 | 121.1 | $11.69 |
| B | 1/12 (0.08) | 12 | 0 | 1,381,909 | 14,090 | 134.8 | $10.47 |

Cells flagged "not enough runs": 0 of 4.
