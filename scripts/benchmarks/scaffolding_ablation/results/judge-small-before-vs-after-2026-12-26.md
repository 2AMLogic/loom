# Role-prompt benchmark comparison

- **A**: `judge-small-before-2026-12-26`: 2 cells, 6 trials, repeats=3, Loom commit `3a37aab346d2`, complete=True
- **B**: `judge-small-after-2026-12-26`: 2 cells, 6 trials, repeats=3, Loom commit `36fd49aa754d`, complete=True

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
| step_outcome/judge_targeted_noop/claude/sonnet/auto | 3/3 (1.00) | 1.00 | 3 | 0 | 42,796 | 574 | 6.7 | 3/3 (1.00) | 1.00 | 3 | 0 | 42,720 | 476 | 8.3 |  |
| step_outcome/judge_targeted_noop/codex/gpt-6.2-sol/auto | 0/3 (0.00) | 0.80 | 3 | 0 | 80,876 | 422 | 15.5 | 0/3 (0.00) | 0.80 | 3 | 0 | 97,103 | 428 | 23.6 |  |

## Totals over the 2 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 3/6 (0.50) | 6 | 0 | 61,836 | 498 | 11.1 | $0.15 |
| B | 3/6 (0.50) | 6 | 0 | 69,912 | 452 | 15.9 | $0.15 |

Cells flagged "not enough runs": 0 of 2.
