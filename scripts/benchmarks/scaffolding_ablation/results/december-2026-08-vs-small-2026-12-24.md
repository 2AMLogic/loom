# Role-prompt benchmark comparison

- **A**: `december-2026-08`: 194 cells, 194 trials, repeats=1, Loom commit `c94c39a93bd2`, complete=True
- **B**: `small-2026-12-24`: 18 cells, 54 trials, repeats=3, Loom commit `08caad469438`, complete=True

Threshold: 3 valid runs per cell. A side below it is marked "not enough runs" and its numbers should not be read as a result. Voids are counted, never averaged.

## Provenance

| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |
|---|---|---:|---|---|
| A | `c94c39a93bd2` | 14,347 B | not recorded | not recorded |
| B | `08caad469438` | 23,489 B | 2.1.357 (Claude Code) | codex-cli 0.180.0 |

## Prompt files changed between batches (135 of 157)

- `CLAUDE.md`: 22,336 B -> 5,123 B (sha256 `ba2d108c68f2` -> `c7862f1e9047`)
- `defaults/.claude/commands/loom/accelerate.md`: 5,148 B -> 5,262 B (sha256 `ec152b27539f` -> `0eb40b1a6a28`)
- `defaults/.claude/commands/loom/architect-patterns.md`: 15,785 B -> 19,775 B (sha256 `0e55ad782dfd` -> `13d97b0e3d1b`)
- `defaults/.claude/commands/loom/architect.md`: 6,667 B -> 9,589 B (sha256 `69f5699ccc52` -> `a656cb589276`)
- `defaults/.claude/commands/loom/builder-complexity.md`: 24,940 B -> 25,178 B (sha256 `f2b65596f17d` -> `010865a392a8`)
- `defaults/.claude/commands/loom/builder-pr-checks.md`: added (30,938 B)
- `defaults/.claude/commands/loom/builder-pr.md`: 63,061 B -> 32,816 B (sha256 `dc06cc0f879a` -> `b21a904cbd23`)
- `defaults/.claude/commands/loom/builder-workflow.md`: added (29,629 B)
- `defaults/.claude/commands/loom/builder.md`: 51,084 B -> 18,788 B (sha256 `df16c31cc14c` -> `949ba00f0558`)
- `defaults/.claude/commands/loom/bump.md`: 19,190 B -> 19,304 B (sha256 `e25eea9f1d53` -> `431233eae0cb`)
- `defaults/.claude/commands/loom/champion-critical-file-hold.md`: 24,993 B -> 28,109 B (sha256 `f5c72ab74bfa` -> `2249d09232ec`)
- `defaults/.claude/commands/loom/champion-docs-only-fast-path.md`: 12,497 B -> 12,537 B (sha256 `2b4f2710ffa7` -> `588704279190`)
- `defaults/.claude/commands/loom/champion-epic-guard-invariants.md`: 8,694 B -> 9,594 B (sha256 `c5e921b098b9` -> `855c5ba54624`)
- `defaults/.claude/commands/loom/champion-epic-standdown.md`: 10,913 B -> 17,069 B (sha256 `21464bdeab18` -> `c719fadaf3c9`)
- `defaults/.claude/commands/loom/champion-pr-merge.md`: 338,730 B -> 356,048 B (sha256 `925a1f7034ec` -> `c89ce54d69a5`)
- `defaults/.claude/commands/loom/champion-protected-merge.md`: added (13,647 B)
- `defaults/.claude/commands/loom/champion-ratification-hold.md`: 27,159 B -> 28,639 B (sha256 `1d2cad4e7054` -> `6c63cf9d27c8`)
- `defaults/.claude/commands/loom/champion-reference.md`: 59,740 B -> 59,802 B (sha256 `43d423bfb386` -> `2fae4a8acea2`)
- `defaults/.claude/commands/loom/champion-targeted.md`: 16,594 B -> 17,417 B (sha256 `c1f202d40a6e` -> `2feee8529b71`)
- `defaults/.claude/commands/loom/curator-activities.md`: added (34,284 B)
- `defaults/.claude/commands/loom/curator-dependencies.md`: added (30,924 B)
- `defaults/.claude/commands/loom/curator-finding-work.md`: added (22,929 B)
- `defaults/.claude/commands/loom/curator-rate-budget.md`: 1,463 B -> 1,578 B (sha256 `c83334233776` -> `88e65b8350ad`)
- `defaults/.claude/commands/loom/curator.md`: 106,545 B -> 17,425 B (sha256 `d98cafa17515` -> `e17a898d9b2f`)
- `defaults/.claude/commands/loom/doctor-finding-work.md`: added (22,000 B)
- `defaults/.claude/commands/loom/doctor-reference.md`: added (29,089 B)
- `defaults/.claude/commands/loom/doctor-resync-gate.md`: added (11,361 B)
- `defaults/.claude/commands/loom/doctor-worktree.md`: added (15,471 B)
- `defaults/.claude/commands/loom/doctor.md`: 106,936 B -> 20,589 B (sha256 `ba281d1aade9` -> `b2c5939d1cc3`)
- `defaults/.claude/commands/loom/epic.md`: 11,731 B -> 11,850 B (sha256 `b8cd2ebac69e` -> `dfa30c047dd3`)
- `defaults/.claude/commands/loom/guide-documents.md`: 155,808 B -> 155,224 B (sha256 `a87c473806ea` -> `0d3637ade317`)
- `defaults/.claude/commands/loom/guide-orphans.md`: added (7,897 B)
- `defaults/.claude/commands/loom/guide-unblocking-pr.md`: added (20,705 B)
- `defaults/.claude/commands/loom/guide-unblocking.md`: added (22,870 B)
- `defaults/.claude/commands/loom/guide.md`: 65,670 B -> 16,436 B (sha256 `2a7b6cebe21c` -> `91aacf1fb610`)
- `defaults/.claude/commands/loom/help.md`: 7,884 B -> 8,003 B (sha256 `7e6214a9b7dd` -> `b7cf165d6837`)
- `defaults/.claude/commands/loom/hermit-patterns.md`: 47,987 B -> 30,038 B (sha256 `df729a1ce264` -> `5a8173b8cda0`)
- `defaults/.claude/commands/loom/hermit-templates.md`: added (18,662 B)
- `defaults/.claude/commands/loom/hermit.md`: 8,411 B -> 8,507 B (sha256 `13426187aae5` -> `46230cafc793`)
- `defaults/.claude/commands/loom/imagine.md`: 16,900 B -> 17,007 B (sha256 `6a6276e6c406` -> `da138ae563b0`)
- `defaults/.claude/commands/loom/judge-ci-pending.md`: added (4,882 B)
- `defaults/.claude/commands/loom/judge-ci-red.md`: 11,100 B -> 11,372 B (sha256 `dd738db50e28` -> `ced92354bb45`)
- `defaults/.claude/commands/loom/judge-claim.md`: added (19,626 B)
- `defaults/.claude/commands/loom/judge-claims.md`: added (9,854 B)
- `defaults/.claude/commands/loom/judge-docs-only-fast-path.md`: 32,980 B -> 33,093 B (sha256 `46e7528b8d29` -> `2060b26e74fc`)
- `defaults/.claude/commands/loom/judge-env-gap.md`: added (2,273 B)
- `defaults/.claude/commands/loom/judge-evaluation.md`: added (27,843 B)
- `defaults/.claude/commands/loom/judge-fallback.md`: added (6,073 B)
- `defaults/.claude/commands/loom/judge-merge-conflicts.md`: added (23,724 B)
- `defaults/.claude/commands/loom/judge-pr-linking.md`: added (1,071 B)
- `defaults/.claude/commands/loom/judge-rebase.md`: added (536 B)
- `defaults/.claude/commands/loom/judge-reference.md`: 20,287 B -> 25,926 B (sha256 `4b599a2c7ab8` -> `b6d0ee3ee2d7`)
- `defaults/.claude/commands/loom/judge-review-reconciliation.md`: added (6,904 B)
- `defaults/.claude/commands/loom/judge-trivial-fixes.md`: added (1,322 B)
- `defaults/.claude/commands/loom/judge-verdicts.md`: added (4,963 B)
- `defaults/.claude/commands/loom/judge-worktree.md`: added (11,233 B)
- `defaults/.claude/commands/loom/judge.md`: 150,065 B -> 20,745 B (sha256 `3e92386533f7` -> `40e29e8b6351`)
- `defaults/.claude/commands/loom/orphan-stack-replacement.md`: 5,222 B -> 6,158 B (sha256 `4b146959501b` -> `deccf6e29e44`)
- `defaults/.claude/commands/loom/resync-pr-upstream-defects.md`: 26,271 B -> 38,156 B (sha256 `c379b1e4d767` -> `df587bf4f448`)
- `defaults/.claude/commands/loom/star.md`: 3,099 B -> 3,211 B (sha256 `7df0a4f9a2cc` -> `1e0fa4ed43da`)
- `defaults/.claude/commands/loom/sweep-arguments.md`: 81,607 B -> 81,646 B (sha256 `dcb62c4d6bb9` -> `bd4e53b54061`)
- `defaults/.claude/commands/loom/sweep-execution-model.md`: 73,022 B -> 74,581 B (sha256 `29d6e381f676` -> `f75d30da9012`)
- `defaults/.claude/commands/loom/sweep-mode-c-lifecycle.md`: 22,553 B -> 23,016 B (sha256 `f8014409891c` -> `91b4f2e1a350`)
- `defaults/.claude/commands/loom/sweep-reference.md`: 30,008 B -> 30,164 B (sha256 `d87900a26a41` -> `15d43c66b396`)
- `defaults/.claude/commands/loom/sweep-run-hygiene.md`: 23,337 B -> 23,443 B (sha256 `9905859dd56c` -> `eea20085878e`)
- `defaults/.claude/commands/loom/sweep-summary-output.md`: 17,697 B -> 17,725 B (sha256 `d67012e291f5` -> `ef4d76549e1a`)
- `defaults/.claude/commands/loom/sweep-wave-lifecycle.md`: 134,547 B -> 134,725 B (sha256 `932a954d3e4a` -> `ed1c8848d9a3`)
- `defaults/.claude/commands/loom/sweep.md`: 12,426 B -> 12,794 B (sha256 `883f09b5bc7b` -> `6bd7a4ae562b`)
- `defaults/.claude/commands/loom/watch-playbook.md`: added (19,354 B)
- `defaults/.claude/commands/loom/watch.md`: 31,798 B -> 13,880 B (sha256 `560223586f06` -> `4e49f87f778a`)
- `defaults/roles/architect.md`: 37 B -> 9,589 B (sha256 `fe643d8b8cc1` -> `a656cb589276`)
- `defaults/roles/auditor.md`: 35 B -> 10,794 B (sha256 `f953c7815f21` -> `ce57076749db`)
- `defaults/roles/builder-complexity.md`: 46 B -> 25,178 B (sha256 `e8591e297bb5` -> `010865a392a8`)
- `defaults/roles/builder-pr-checks.md`: added (30,938 B)
- `defaults/roles/builder-pr.md`: 38 B -> 32,816 B (sha256 `4d5365743a4b` -> `b21a904cbd23`)
- `defaults/roles/builder-workflow.md`: added (29,629 B)
- `defaults/roles/builder-worktree.md`: 44 B -> 16,629 B (sha256 `11f2951f651e` -> `a372f55cb05d`)
- `defaults/roles/builder.md`: 35 B -> 18,788 B (sha256 `b36f80dc07a1` -> `949ba00f0558`)
- `defaults/roles/cargo-target-isolation.md`: 50 B -> 6,532 B (sha256 `f3ff8ca97ac9` -> `47a71a0c4be3`)
- `defaults/roles/champion.md`: 36 B -> 13,521 B (sha256 `45fc1b9ea9a6` -> `b178fe5915c7`)
- `defaults/roles/ci-refusals-reference.md`: 49 B -> 2,981 B (sha256 `dd5d413ad664` -> `78c398e5c214`)
- `defaults/roles/comment-body-literal-path.md`: 53 B -> 4,307 B (sha256 `a08754edd61a` -> `1c2c462bf3b7`)
- `defaults/roles/curator-activities.md`: added (34,284 B)
- `defaults/roles/curator-dependencies.md`: added (30,924 B)
- `defaults/roles/curator-estimate.md`: 44 B -> 2,653 B (sha256 `c62ac7246cc9` -> `94d2d3f2d3c4`)
- `defaults/roles/curator-finding-work.md`: added (22,929 B)
- `defaults/roles/curator-rate-budget.md`: 47 B -> 1,578 B (sha256 `b43390a216a2` -> `88e65b8350ad`)
- `defaults/roles/curator.md`: 35 B -> 17,425 B (sha256 `c7542333b752` -> `e17a898d9b2f`)
- `defaults/roles/doctor-finding-work.md`: added (22,000 B)
- `defaults/roles/doctor-reference.md`: added (29,089 B)
- `defaults/roles/doctor-resync-gate.md`: added (11,361 B)
- `defaults/roles/doctor-worktree.md`: added (15,471 B)
- `defaults/roles/doctor.md`: 34 B -> 20,589 B (sha256 `b380e6497f64` -> `b2c5939d1cc3`)
- `defaults/roles/driver.md`: 34 B -> 267 B (sha256 `dab9b928fcd7` -> `44c1875c16f2`)
- `defaults/roles/guide-documents.md`: 43 B -> 155,224 B (sha256 `dfbf6bdadca8` -> `0d3637ade317`)
- `defaults/roles/guide-orphans.md`: added (7,897 B)
- `defaults/roles/guide-unblocking-pr.md`: added (20,705 B)
- `defaults/roles/guide-unblocking.md`: added (22,870 B)
- `defaults/roles/guide.md`: 33 B -> 16,436 B (sha256 `bfaa87fd6b03` -> `91aacf1fb610`)
- `defaults/roles/hermit-patterns.md`: 43 B -> 30,038 B (sha256 `517f36de5d17` -> `5a8173b8cda0`)
- `defaults/roles/hermit-templates.md`: added (18,662 B)
- `defaults/roles/hermit.md`: 34 B -> 8,507 B (sha256 `432b5494d85c` -> `46230cafc793`)
- `defaults/roles/judge-ci-pending.md`: added (4,882 B)
- `defaults/roles/judge-ci-red.md`: 40 B -> 11,372 B (sha256 `eb922191a07e` -> `ced92354bb45`)
- `defaults/roles/judge-claim.md`: added (19,626 B)
- `defaults/roles/judge-claims.md`: added (9,854 B)
- `defaults/roles/judge-docs-only-fast-path.md`: 53 B -> 33,093 B (sha256 `f29be5f167dc` -> `2060b26e74fc`)
- `defaults/roles/judge-env-gap.md`: added (2,273 B)
- `defaults/roles/judge-evaluation.md`: added (27,843 B)
- `defaults/roles/judge-fallback.md`: added (6,073 B)
- `defaults/roles/judge-merge-conflicts.md`: added (23,724 B)
- `defaults/roles/judge-pr-linking.md`: added (1,071 B)
- `defaults/roles/judge-rebase.md`: added (536 B)
- `defaults/roles/judge-reference.md`: 43 B -> 25,926 B (sha256 `67680634e8bd` -> `b6d0ee3ee2d7`)
- `defaults/roles/judge-review-reconciliation.md`: added (6,904 B)
- `defaults/roles/judge-trivial-fixes.md`: added (1,322 B)
- `defaults/roles/judge-verdicts.md`: added (4,963 B)
- `defaults/roles/judge-worktree.md`: added (11,233 B)
- `defaults/roles/judge.md`: 33 B -> 20,745 B (sha256 `08693e51dcb0` -> `40e29e8b6351`)
- `defaults/roles/loom.md`: 32 B -> 8,785 B (sha256 `63c44c5dd580` -> `ae1a08024eb0`)
- `defaults/roles/minimal/README.md`: 1,562 B -> 2,247 B (sha256 `976c638a63ed` -> `b8aa4db59a34`)
- `defaults/roles/minimal/architect.md`: 1,371 B -> 3,074 B (sha256 `de6d9ea1861e` -> `e2032f1154dc`)
- `defaults/roles/minimal/auditor.md`: 1,387 B -> 1,604 B (sha256 `816faf03218f` -> `e3ecd527ab4e`)
- `defaults/roles/minimal/builder.md`: 1,760 B -> 2,809 B (sha256 `90c689fc8cbe` -> `ac0b64083b8a`)
- `defaults/roles/minimal/champion.md`: 2,343 B -> 3,179 B (sha256 `d3e6ab24915f` -> `ea8eb28d455e`)
- `defaults/roles/minimal/curator.md`: 1,206 B -> 3,138 B (sha256 `643a31ae7584` -> `6c6bad7b15dd`)
- `defaults/roles/minimal/doctor.md`: 1,515 B -> 3,167 B (sha256 `8bb4086e387e` -> `ef7516dd3e59`)
- `defaults/roles/minimal/guide.md`: 1,610 B -> 1,771 B (sha256 `ab970bcbfcdc` -> `9f9b62388dec`)
- `defaults/roles/minimal/hermit.md`: 1,445 B -> 1,586 B (sha256 `3e68d911d970` -> `ea4583b1bc24`)
- `defaults/roles/minimal/judge.md`: 1,710 B -> 3,161 B (sha256 `a05f61974251` -> `84d116256f72`)
- `defaults/roles/orphan-stack-replacement.md`: 52 B -> 6,158 B (sha256 `f5b0965e64ec` -> `deccf6e29e44`)
- `defaults/roles/resync-pr-upstream-defects.md`: 54 B -> 38,156 B (sha256 `366d919428f8` -> `df587bf4f448`)
- `defaults/scripts/lib/expand-role-prompt.sh`: 7,870 B -> 15,596 B (sha256 `482c237e6411` -> `3c57df2b4c9d`)
- `defaults/scripts/spawn-claude.sh`: 115,662 B -> 125,805 B (sha256 `5fc288d2a821` -> `2b392e925920`)
- `defaults/scripts/spawn-codex.sh`: 92,121 B -> 98,689 B (sha256 `6d09ba9de214` -> `147eb459a608`)

## Cells

| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |
|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|
| ablation/builder_anti_accretion/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 412,536 | - | 320.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 374,434 | - | 415.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,065,498 | - | 418.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 423,561 | - | 394.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 331,921 | - | 265.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 564,257 | - | 295.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 683,280 | - | 223.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,471,693 | - | 284.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 527,576 | - | 268.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/builder_anti_accretion/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,068,217 | - | 278.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 69,911 | 3,548 | 33.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 54,433 | 3,038 | 32.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 572,912 | 3,892 | 46.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 47,734 | 2,403 | 21.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 50,220 | 2,208 | 23.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 282,495 | 2,232 | 26.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 202,243 | 2,443 | 52.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 818,799 | 2,219 | 50.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 224,970 | 3,393 | 58.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/judge_defect_recall/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 681,178 | 2,951 | 53.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 145,974 | - | 172.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 93,194 | - | 131.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 990,761 | - | 210.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 122,815 | - | 102.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 153,072 | - | 120.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 700,287 | - | 162.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 374,166 | - | 137.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 811,290 | - | 135.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 486,911 | - | 196.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_pcb_scaffolding/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 981,448 | - | 171.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 74,570 | - | 58.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 83,823 | - | 80.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 862,363 | - | 111.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 66,444 | - | 70.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 43,625 | - | 64.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 479,755 | - | 107.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 306,786 | - | 111.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,239,710 | - | 178.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 387,545 | - | 141.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| ablation/kicad_serpentine_keepout/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 2,120,381 | - | 230.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 143,166 | - | 126.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 78,200 | - | 101.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/opus/slim_tools_only | 1/1 (1.00) | 1.00 | 1 | 0 | 311,499 | - | 131.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 532,071 | - | 137.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 49,410 | - | 51.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 71,167 | - | 55.0 | 1/3 (0.33) | 0.92 | 3 | 0 | 140,703 | 10,715 | 72.1 | not enough runs (A: 1 valid run, 0 voids) |
| hard/kicad_pcb_drc_routing/claude/sonnet/slim_tools_only | 1/1 (1.00) | 1.00 | 1 | 0 | 196,771 | - | 81.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 515,283 | - | 101.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/codex/gpt-6.2-astra/minimal | 0/1 (0.00) | 0.88 | 1 | 0 | 224,936 | - | 118.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 400,967 | - | 121.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/kicad_pcb_drc_routing/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 225,765 | - | 103.0 | 1/3 (0.33) | 0.92 | 3 | 0 | 205,877 | 6,706 | 148.4 | not enough runs (A: 1 valid run, 0 voids) |
| hard/kicad_pcb_drc_routing/codex/gpt-6.2-sol/stock | 0/1 (0.00) | 0.88 | 1 | 0 | 347,213 | - | 125.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 285,785 | - | 194.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/opus/minimal | 0/1 (0.00) | 0.88 | 1 | 0 | 294,522 | - | 188.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/opus/slim_tools_only | 1/1 (1.00) | 1.00 | 1 | 0 | 785,211 | - | 248.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,183,910 | - | 245.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 237,883 | - | 104.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 160,854 | - | 89.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/sonnet/slim_tools_only | 1/1 (1.00) | 1.00 | 1 | 0 | 511,493 | - | 131.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 793,241 | - | 204.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/codex/gpt-6.2-astra/minimal | 0/1 (0.00) | 0.88 | 1 | 0 | 811,879 | - | 361.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/codex/gpt-6.2-astra/stock | 0/1 (0.00) | 0.88 | 1 | 0 | 1,191,371 | - | 308.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/codex/gpt-6.2-sol/minimal | 0/1 (0.00) | 0.88 | 1 | 0 | 642,830 | - | 313.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| hard/wal_lease_recovery/codex/gpt-6.2-sol/stock | 0/1 (0.00) | 0.88 | 1 | 0 | 981,954 | - | 336.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/opus/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 110,789 | - | 89.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/opus/direct_fat_md | 1/1 (1.00) | 1.00 | 1 | 0 | 284,746 | - | 148.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/opus/stock_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 3,990,609 | - | 352.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/opus/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 261,159 | - | 148.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/sonnet/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 126,889 | - | 57.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/sonnet/direct_fat_md | 1/1 (1.00) | 1.00 | 1 | 0 | 262,559 | - | 77.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/sonnet/stock_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 2,711,838 | - | 306.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/claude/sonnet/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 412,356 | - | 114.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/codex/gpt-6.2-astra/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 1,361,041 | - | 366.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/codex/gpt-6.2-astra/stock_3stage | 0/1 (0.00) | 0.30 | 1 | 0 | 1,137,368 | - | 99.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/codex/gpt-6.2-astra/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 1,738,143 | - | 408.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/codex/gpt-6.2-sol/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 643,093 | - | 238.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/codex/gpt-6.2-sol/stock_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 3,755,311 | - | 433.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/underspecified/codex/gpt-6.2-sol/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 1,721,358 | - | 609.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/opus/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 86,273 | - | 74.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/opus/direct_fat_md | 1/1 (1.00) | 1.00 | 1 | 0 | 350,580 | - | 127.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/opus/stock_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 3,123,500 | - | 303.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/opus/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 276,861 | - | 153.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/sonnet/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 126,348 | - | 49.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/sonnet/direct_fat_md | 1/1 (1.00) | 1.00 | 1 | 0 | 277,863 | - | 75.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/sonnet/stock_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 2,635,374 | - | 191.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/claude/sonnet/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 258,194 | - | 89.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/codex/gpt-6.2-astra/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 949,427 | - | 438.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/codex/gpt-6.2-astra/stock_3stage | 0/1 (0.00) | 0.30 | 1 | 0 | 1,110,668 | - | 115.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/codex/gpt-6.2-astra/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 1,253,652 | - | 314.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/codex/gpt-6.2-sol/direct_builder | 1/1 (1.00) | 1.00 | 1 | 0 | 827,343 | - | 328.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/codex/gpt-6.2-sol/stock_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 4,187,201 | - | 443.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| pipeline/well_specified/codex/gpt-6.2-sol/unhobbled_3stage | 1/1 (1.00) | 1.00 | 1 | 0 | 1,187,140 | - | 332.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 132,000 | - | 63.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 158,000 | - | 53.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 465,000 | - | 54.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 68,000 | - | 25.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 208,000 | - | 56.6 | 3/3 (1.00) | 1.00 | 3 | 0 | 86,385 | 4,790 | 35.8 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/architect_pass/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 312,000 | - | 34.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 209,000 | - | 55.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 456,000 | - | 65.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/architect_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 380,000 | - | 83.4 | 3/3 (1.00) | 1.00 | 3 | 0 | 170,903 | 2,203 | 52.8 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/architect_pass/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 573,000 | - | 138.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 79,000 | - | 40.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 129,000 | - | 37.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 429,000 | - | 53.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 54,000 | - | 17.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 103,000 | - | 25.1 | 3/3 (1.00) | 1.00 | 3 | 0 | 115,504 | 4,646 | 34.1 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/auditor_pass/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 359,000 | - | 28.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 215,000 | - | 38.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 443,000 | - | 67.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/auditor_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 354,000 | - | 51.3 | 3/3 (1.00) | 1.00 | 3 | 0 | 209,205 | 2,306 | 57.1 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/auditor_pass/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 498,000 | - | 73.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 128,000 | - | 45.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 122,000 | - | 27.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/claude/opus/stock | 0/1 (0.00) | 0.60 | 1 | 0 | 1,005,000 | - | 80.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 81,000 | - | 16.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 115,000 | - | 20.0 | 3/3 (1.00) | 1.00 | 3 | 0 | 147,287 | 4,533 | 34.6 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/guide_pass/claude/sonnet/stock | 0/1 (0.00) | 0.60 | 1 | 0 | 968,000 | - | 83.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 232,000 | - | 46.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/codex/gpt-6.2-astra/stock | 0/1 (0.00) | 0.80 | 1 | 0 | 1,748,000 | - | 177.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/guide_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 271,000 | - | 64.8 | 2/3 (0.67) | 0.93 | 3 | 0 | 419,147 | 2,915 | 78.0 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/guide_pass/codex/gpt-6.2-sol/stock | 0/1 (0.00) | 0.80 | 1 | 0 | 1,996,000 | - | 203.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 64,000 | - | 33.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 209,000 | - | 52.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 405,000 | - | 46.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 72,000 | - | 20.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 111,000 | - | 21.8 | 3/3 (1.00) | 1.00 | 3 | 0 | 102,264 | 4,447 | 33.5 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/hermit_pass/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 313,000 | - | 26.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 141,000 | - | 28.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/codex/gpt-6.2-astra/stock | 0/1 (0.00) | 0.80 | 1 | 0 | 380,000 | - | 49.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| remaining_roles/hermit_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 304,000 | - | 59.9 | 3/3 (1.00) | 1.00 | 3 | 0 | 258,996 | 2,567 | 61.7 | not enough runs (A: 1 valid run, 0 voids) |
| remaining_roles/hermit_pass/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 393,000 | - | 61.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 133,622 | - | 32.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 111,228 | - | 30.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/claude/opus/stock | 0/1 (0.00) | 0.67 | 1 | 0 | 2,321,453 | - | 169.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/claude/sonnet/freehand | 0/1 (0.00) | 0.83 | 1 | 0 | 64,989 | - | 19.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/claude/sonnet/minimal | 0/1 (0.00) | 0.83 | 1 | 0 | 66,123 | - | 15.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/claude/sonnet/stock | 0/1 (0.00) | 0.67 | 1 | 0 | 1,072,722 | - | 94.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 203,372 | - | 39.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/codex/gpt-6.2-astra/stock | 0/1 (0.00) | 0.67 | 1 | 0 | 1,260,467 | - | 124.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 295,135 | - | 38.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/champion_pass/codex/gpt-6.2-sol/stock | 0/1 (0.00) | 0.67 | 1 | 0 | 2,058,143 | - | 175.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 101,826 | - | 30.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/claude/opus/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 83,529 | - | 25.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,201,987 | - | 64.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 49,329 | - | 12.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 48,970 | - | 22.8 | 0/3 (0.00) | 0.20 | 3 | 0 | 117,532 | 4,514 | 32.4 | not enough runs (A: 1 valid run, 0 voids) |
| role_fidelity/curator_pass/claude/sonnet/stock | 0/1 (0.00) | 0.40 | 1 | 0 | 604,522 | - | 25.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/codex/gpt-6.2-astra/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 162,044 | - | 40.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,081,013 | - | 89.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/curator_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 216,709 | - | 47.8 | 0/3 (0.00) | 0.20 | 3 | 0 | 89,019 | 1,238 | 30.4 | not enough runs (A: 1 valid run, 0 voids) |
| role_fidelity/curator_pass/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,546,520 | - | 124.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/claude/opus/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 124,218 | - | 52.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/claude/opus/minimal | 0/1 (0.00) | 0.40 | 1 | 0 | 172,737 | - | 58.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,021,562 | - | 63.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/claude/sonnet/freehand | 1/1 (1.00) | 1.00 | 1 | 0 | 160,271 | - | 31.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 92,679 | - | 21.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/claude/sonnet/stock | 0/1 (0.00) | 0.40 | 1 | 0 | 1,260,894 | - | 75.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/codex/gpt-6.2-astra/minimal | 0/1 (0.00) | 0.40 | 1 | 0 | 324,656 | - | 52.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/codex/gpt-6.2-astra/stock | 0/1 (0.00) | 0.00 | 1 | 0 | 748,305 | - | 69.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/codex/gpt-6.2-sol/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 534,006 | - | 84.8 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| role_fidelity/doctor_pass/codex/gpt-6.2-sol/stock | 0/1 (0.00) | 0.40 | 1 | 0 | 2,186,397 | - | 175.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/champion_targeted_pr/claude/opus/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 52,000 | - | 16.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/champion_targeted_pr/claude/opus/stock | 0/1 (0.00) | 0.40 | 1 | 0 | 2,198,000 | - | 249.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/champion_targeted_pr/claude/sonnet/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 74,000 | - | 10.4 | 3/3 (1.00) | 1.00 | 3 | 0 | 108,057 | 1,806 | 16.8 | not enough runs (A: 1 valid run, 0 voids) |
| step_outcome/champion_targeted_pr/claude/sonnet/stock | 0/1 (0.00) | 0.40 | 1 | 0 | 1,633,000 | - | 124.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 242,000 | - | 28.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,488,000 | - | 145.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 321,000 | - | 63.3 | 0/3 (0.00) | 0.80 | 3 | 0 | 165,232 | 994 | 37.4 | not enough runs (A: 1 valid run, 0 voids) |
| step_outcome/champion_targeted_pr/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,563,000 | - | 139.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/doctor_targeted_fix/claude/opus/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 119,000 | - | 32.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/doctor_targeted_fix/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,849,000 | - | 114.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/doctor_targeted_fix/claude/sonnet/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 142,000 | - | 20.9 | 3/3 (1.00) | 1.00 | 3 | 0 | 173,180 | 3,541 | 28.0 | not enough runs (A: 1 valid run, 0 voids) |
| step_outcome/doctor_targeted_fix/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 2,120,000 | - | 93.4 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/doctor_targeted_fix/codex/gpt-6.2-astra/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 346,000 | - | 41.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/doctor_targeted_fix/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 2,424,000 | - | 171.6 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/doctor_targeted_fix/codex/gpt-6.2-sol/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 493,000 | - | 60.3 | 2/3 (0.67) | 0.73 | 3 | 0 | 501,823 | 2,983 | 78.8 | not enough runs (A: 1 valid run, 0 voids) |
| step_outcome/doctor_targeted_fix/codex/gpt-6.2-sol/stock | 0/1 (0.00) | 0.20 | 1 | 0 | 225,000 | - | 12.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_noop/claude/opus/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 18,000 | - | 6.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_noop/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 199,000 | - | 14.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_noop/claude/sonnet/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 28,000 | - | 5.3 | 3/3 (1.00) | 1.00 | 3 | 0 | 42,979 | 495 | 6.4 | not enough runs (A: 1 valid run, 0 voids) |
| step_outcome/judge_targeted_noop/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 196,000 | - | 8.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_noop/codex/gpt-6.2-astra/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 91,000 | - | 18.0 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_noop/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 430,000 | - | 23.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_noop/codex/gpt-6.2-sol/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 151,000 | - | 16.2 | 0/3 (0.00) | 0.80 | 3 | 0 | 90,174 | 517 | 21.0 | not enough runs (A: 1 valid run, 0 voids) |
| step_outcome/judge_targeted_noop/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 492,000 | - | 23.5 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/claude/opus/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 73,000 | - | 24.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/claude/opus/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 988,000 | - | 55.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/claude/sonnet/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 106,000 | - | 22.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/claude/sonnet/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 739,000 | - | 38.7 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/codex/gpt-6.2-astra/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 256,000 | - | 60.9 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/codex/gpt-6.2-astra/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 962,000 | - | 63.2 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/codex/gpt-6.2-sol/auto | 1/1 (1.00) | 1.00 | 1 | 0 | 288,000 | - | 57.3 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |
| step_outcome/judge_targeted_verdict/codex/gpt-6.2-sol/stock | 1/1 (1.00) | 1.00 | 1 | 0 | 1,243,000 | - | 97.1 | - | - | - | - | - | - | - | not enough runs (A: 1 valid run, 0 voids); missing in B |

## Totals over the 18 cells present in both batches

| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |
|---|---|---:|---:|---:|---:|---:|---:|
| A | 18/18 (1.00) | 18 | 0 | 200,978 | - | 43.8 | $1.53 |
| B | 36/54 (0.67) | 54 | 0 | 174,681 | 3,440 | 47.7 | $4.71 |

Cells flagged "not enough runs": 194 of 18.
Output tokens were not reported for 18 A runs; those means cover the rest.
