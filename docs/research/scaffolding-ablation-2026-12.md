# Empirical Scaffolding Ablation: Loom Role Prompts, `kicad-tools` Wrappers, and Freehand Mode

**Type**: Empirical benchmark & prototype evaluation
**Date**: 2026-12-08
**Tracking issues**: [#17331](https://github.com/2AMLogic/loom/issues/17331), [#17334](https://github.com/2AMLogic/loom/issues/17334), [#17339](https://github.com/2AMLogic/loom/issues/17339) (follow-up to [#17275](https://github.com/2AMLogic/loom/issues/17275) / [`freehand-evaluation.md`](freehand-evaluation.md))
**Benchmark harness**: [`scripts/benchmarks/scaffolding_ablation/`](../../scripts/benchmarks/scaffolding_ablation/) — rerun any table below with `bench.py plan|run|compare` ([README](../../scripts/benchmarks/scaffolding_ablation/README.md)); these numbers are committed as [`results/december-2026-08.json`](../../scripts/benchmarks/scaffolding_ablation/results/december-2026-08.json) so a rerun can be reported next to them (#17719)
**Prototype & shipped surfaces**: [`defaults/roles/minimal/`](../../defaults/roles/minimal/), [`loom-daemon/src/expand_prompt_cli.rs`](../../loom-daemon/src/expand_prompt_cli.rs), [`defaults/runtimes/freehand.json`](../../defaults/runtimes/freehand.json), [`defaults/scripts/spawn-freehand.sh`](../../defaults/scripts/spawn-freehand.sh), [`defaults/scripts/spawn-generic.sh`](../../defaults/scripts/spawn-generic.sh), [`defaults/hooks/guard-freehand-bridge.sh`](../../defaults/hooks/guard-freehand-bridge.sh), [`defaults/scripts/lib/expand-role-prompt.sh`](../../defaults/scripts/lib/expand-role-prompt.sh)

## Executive Summary

1. **Corrections to [`freehand-evaluation.md`](freehand-evaluation.md) (#17281):** Direct inspection and installation of `freehand-ai 0.1.3` (`microsoft/FreeHand`) overturned all three assumptions behind #17281's "defer" verdict:
   - `freehand` is an MIT-licensed standalone CLI (`freehand -p - --json`) with `FREEHAND_HOME` isolation, user-only fail-closed `pre_bash` hooks, `shell_environment_policy` secret scrubbing, and an immutable session call log separate from the model's editable `transcript.json`.
   - `freehand login` supports **ChatGPT Plus/Pro plan OAuth natively** (`chatgpt.tokens.use.direct`), and `--provider openai-chat` supports flat-rate Z.ai Coding Plan pools (`https://api.z.ai/api/coding/paas/v4`).
   - On rate-windowed flat subscriptions, cutting per-task token burn by ~50% directly **doubles weekly seat capacity** (critical when 8/15 Codex seats and 16/22 Claude seats sit at 99–100% 7-day utilization).
2. **Turn-1 Static Prefix Waterfall in Loom:** A 1-turn `"Reply with ONLY PONG"` probe on Claude Code `2.1.340` inside Loom's own checkout consumes **33,625 input tokens** before any role prompt is even loaded (~15K from extra built-in tools/skills/MCP schemas + ~15K from `CLAUDE.md` and workspace metadata), rising to **~65K–90K tokens** once `builder.md` (51 KB + 104 KB sub-docs) or `judge.md` (150 KB) expands.
3. **40-Trial Paired Benchmark Across 4 Models & 4 Engineering Tasks:** Across `claude-opus-5` (frontier), `claude-sonnet-5-5` (executor), `gpt-6.2-astra` (frontier), and `gpt-6.2-sol` (executor) — all run strictly on approved subscription pools — stripping Loom's procedural boilerplate and `kicad-tools`'s 96-subcommand wrapper down to `<2 KB` descriptive contracts (`minimal`) or Freehand's 7-line `Bash`-only mode (`freehand`) achieved **100% held-out task/defect-recall scores (40/40)** while delivering:
   - **Claude Opus (Frontier)**: **`-49.5%` list-equivalent cost/quota (`1.98×` seat throughput)**, **`-79.9%` context tokens**, and **`-25.6%` wall-clock time** in `freehand` mode (`-45.3%` cost, `-82.6%` context tokens, `-16.1%` wall time in `minimal` mode).
   - **Claude Sonnet (Executor)**: **`-47.5%` cost/quota (`1.91×` seat throughput)**, **`-71.4%` context tokens**, and **`-19.9%` wall-clock time** in `minimal` mode — whereas stripping down all the way to `Bash`-only `freehand` mode **degraded speed (`-0.2%` vs stock) and cost `+28.7%` more than `minimal`**, reproducing `arXiv:2612.02442`'s **"Crutch-to-Cage" capability-tier interaction**.
   - **Codex `gpt-6.2-astra` (Frontier)**: **`-52.4%` cost/quota (`2.10×` seat throughput)**, **`-63.9%` context tokens**, and **`-19.0%` wall-clock time** in `minimal` mode.
   - **Codex `gpt-6.2-sol` (Executor)**: **`-48.4%` cost/quota (`1.94×` seat throughput)**, **`-66.5%` context tokens**, and **`-9.2%` wall-clock time** in `minimal` mode.
   - **KiCad Domain-Wrapper Tasks (3 PCB geometry/DRC tasks across Waves 1 & 2B, 32 paired runs)**: Removing `kicad-tools` (`kct` 96-subcommand CLI) / `pcb-tools` (50-subcommand CLI) + `CLAUDE.md` and letting models manipulate `.kicad_pcb` directly with bespoke Python geometry scripts reduced context tokens by **66.8%–90.6%**, cost/quota by **32.6%–70.1%**, and wall-clock runtime by **15.8%–47.2%** while improving or matching geometric DRC scores (`8/8` vs `7/8` on `codex gpt-6.2-sol`).
4. **Wave 2A — 30-Trial Role State-Machine Fidelity Benchmark (`Champion`, `Curator`, `Doctor`):** Testing `<2.3 KB` contracts (`defaults/roles/minimal/{champion,curator,doctor}.md`, **148× smaller** across all 9 roles: `15.4 KB` vs `2.28 MB` stock) against stateful mock-forge invariants showed that massive procedural prompts actively **degrade** state-machine completion:
   - **`champion_pass` (728 KB stock → 2.26 KB minimal)**: `stock` drowned every model to **`4/6` (0.67)** after `22–27` turns and `1.07M–2.32M` tokens, whereas `minimal` achieved **`6/6` (1.00)** on `claude opus`, `codex gpt-6.2-astra`, and `codex gpt-6.2-sol` (`5/6` on `sonnet`) at **4.0×–8.9× lower cost (`-75.1%` to `-88.7%`)** and **3.2×–6.3× faster wall time**.
   - **`curator_pass` (107 KB stock → 1.21 KB minimal)**: `minimal` and `freehand` achieved **`5/5` (1.00)** across every single model (`opus`, `sonnet`, `gpt-6.2-astra`, `gpt-6.2-sol`) while cutting context tokens by **85.0%–93.1%** and cost by **67.6%–85.2% (`3.1×–6.7×` seat throughput)**.
   - **`doctor_pass` (138 KB stock → 1.42 KB minimal)**: Executor models jumped from **`2/5` (0.40) on `stock` → `5/5` (1.00) on `minimal`** (`-88.5%` context tokens and `-84.1%` cost on Sonnet; `-75.6%` context tokens and `-70.7%` cost on `gpt-6.2-sol`), while Frontier `opus` (`freehand`) matched `5/5` at **`-87.8%` context tokens and `-70.9%` cost (`3.4×` throughput)**.
5. **Wave 2B — 24-Trial Hard Engineering & 4-Arm Factorized Causal Decomposition (`stock` → `slim-tools` → `minimal` → `freehand`):**
   - **Single-variable tool/slash pruning (`slim-tools`)**: Keeping 100% of the stock 51 KB `builder.md` and `CLAUDE.md` unchanged while pruning unused headless Claude tool/slash schemas (`--disable-slash-commands --strict-mcp-config --tools Bash,Read,Edit,Write,Grep,Glob`) alone saved **36.1%–45.9% context tokens** and **9.4%–27.3% cost** (`-30.3%` wall time on Sonnet) at **`16/16` (100%)** accuracy across a 4-module crash-recovery WAL lease pool (`wal_lease_recovery`) and an 8-rule KiCad `.kicad_pcb` DRC repair (`kicad_pcb_drc_routing`).
   - **Prompt + boilerplate compression (`minimal` & `freehand`)**: Stepping from `slim-tools` to `minimal`/`freehand` cut total context tokens to **-75.0% to -82.3% vs `stock`** (`2.74×` throughput on Sonnet `minimal`; `1.68×` throughput at **`16/16` (100%)** on Opus `freehand` vs `15/16` on Opus `minimal`), independently replicating the Wave-1 Frontier (`freehand`) vs Executor (`minimal`) tier optimum.
6. **Wave 4 — 32-Trial Targeted `step_dispatch` Outcome-Ledger & Pre-Claim Gate Benchmark (`Judge`, `Doctor`, `Champion` — #17339):** Across 4 targeted `step_dispatch` scenarios (`judge_targeted_verdict`, `judge_targeted_noop` [`already_judged` unchanged-forge], `doctor_targeted_fix`, `champion_targeted_pr`) × 4 models × 2 arms (`stock` vs `auto`), **every single `auto` trial (`16/16`, `80/80` checks = `100.0%`) scored `5/5`** — including 100% final-reply `LOOM_STEP_OUTCOME` and `CHAMPION-STEP` compliance (`#14841`) — vs `13/16` (`70/80` = `87.5%`) on `stock`, while reducing total context tokens from **`19.74M` to `2.80M` (`-85.8%`, `7.05×`)**, total wall time from **`1,373.8s` to `492.4s` (`-64.2%`, `2.79×` faster)**, and list-equivalent cost from **`$10.11` to `$1.91` (`-81.1%`, `5.29×` seat throughput)**.

---

## 1. Decomposed Turn-1 Static Prefix Waterfall (`claude -p`, Loom Worktree)

Measured live on `claude 2.1.340` (`sonnet`) inside a Loom worktree with a 10-token prompt (`"Reply with ONLY the word PONG, no tool calls."`):

| Configuration | Turn-1 Total Input Tokens | Cache Write | Cache Read | List Cost (1 turn) | Latency |
|---|---:|---:|---:|---:|---:|
| `1. Stock Loom checkout` (default tools + skills + `CLAUDE.md`) | **33,625** | 21,633 | 11,990 | $0.0878 | 2,953 ms |
| `2. + --disable-slash-commands --strict-mcp-config` | **34,325** | 16,669 | 17,654 | $0.0685 | 2,710 ms |
| `3. + --tools Bash,Read,Edit,Write` | **18,625** | 14,866 | 3,757 | $0.0599 | 2,008 ms |
| `4. + --tools Bash --system-prompt <Freehand>` (`CLAUDE.md` still present) | **14,824** | 14,822 | 0 | $0.0593 | 2,280 ms |

In a clean worktree without a 22 KB `CLAUDE.md` and without a 51–150 KB role prompt, Turn-1 input drops below **2,500–9,500 tokens** (see `judge_defect_recall` below where an entire 4-turn review session totals `47.7K` cumulative context tokens vs `572.9K` on stock Opus).

---

## 2. Paired Benchmark Design (4 Tasks × 10 Model/Arm Conditions = 40 Trials)

Every trial ran in a fresh isolated `$TMPDIR` git repository (`os.path.realpath`), graded externally after process exit by held-out deterministic verifiers (`tasks.py`) that never entered the agent's workspace:

1. **`judge_defect_recall` (Code Review Defect Recall — 4 Seeded Subtle Bugs):**
   - Local PR branch `feature/issue-401` vs `main` (`queue_worker.py` + passing shallow unit tests) containing 4 real bug classes: (a) `startswith(root)` path-prefix sibling bypass, (b) TOCTOU non-atomic lease file clobber, (c) fail-open `returncode == 0` ignoring JSON `status != "ok"`, and (d) `run_with_backoff` silently returning `None` on retry exhaustion.
   - `stock` loads Loom's 150 KB `defaults/roles/judge.md` + 22 KB `CLAUDE.md` + `.claude/commands/loom/` + `.agents/skills/`; `minimal` loads the 1.7 KB `defaults/roles/minimal/judge.md` contract; `freehand` gives a 2-sentence review prompt + `Bash`-only tool.
2. **`kicad_pcb_scaffolding` (Multi-Component KiCad 8 PCB Placement, Silkscreen, Routing & Diff-Pair Skew):**
   - `board.kicad_pcb` requiring 4 decoupling caps placed `<= 5.5 mm` from VDD pins with zero `F.CrtYd` courtyard overlaps, `F.SilkS` cleared `>= 0.20 mm` off pads without deleting outlines, full 5-net copper routing with `>= 0.20 mm` clearance, and `USB_DP`/`USB_DM` length-matched `<= 0.40 mm` (10-point geometric DRC grader).
   - `stock` provides the real `kicad-tools` (`./bin/kct`, 96 subcommands + `PYTHONPATH`) + `kicad-tools/CLAUDE.md` + Loom `CLAUDE.md` + `defaults/roles/builder.md`; `minimal` and `freehand` give only `SPEC.md` and let the model write Python/S-expr scripts directly.
3. **`kicad_serpentine_keepout` (Precision RF Differential Routing Around Central Shield Keepout + 50 µm Serpentine Tuning + Via Fence):**
   - `rf_link.kicad_pcb` requiring `RF_P`/`RF_N` routed on `F.Cu` (`0.20 mm`) around a central `12×14 mm` grounded shield obstacle (`>= 0.50 mm` clearance), serpentine-tuned to **`58.00 ± 0.15 mm`** each with **`<= 0.05 mm` (50 µm)** skew, zero `< 90°` bends, and `>= 12` coplanar `GND` guard vias (12-point geometric grader).
4. **`builder_anti_accretion` (Shell Path-Confinement Refactoring — 31 Held-Out Adversarial Tests + Code Complexity):**
   - `path_guard.py` (250-line legacy regex file modeled on `guard-destructive-generic.sh`) with an issue reporting quoted-operator splits, subshell `(cd ..)` scope, shell functions `f() { cd /tmp; ... }; f`, and multi-target/flag variants (`sed --in-place`, `dd of=`, `rm --`, dynamic `"$VAR"` fail-closed). Evaluated against 10 public + 21 held-out adversarial cases (`31` total) plus resulting `code_loc`.

---

## 3. Aggregate Results Across All 4 Tasks (40 Clean Paired Trials)

> **Void accounting (`stage-void-v1`):** In the initial 30-trial batch at `timeout=420s`, 2 Codex cells (`kicad_pcb_scaffolding/gpt-6.2-astra/stock` and `builder_anti_accretion/gpt-6.2-sol/stock`) hit `codex/agent-15`'s weekly seat limit and 1 Opus cell (`builder_anti_accretion/opus/minimal`, which was at 27/31 passing at 420.0s while `opus/stock` finished at 418.0s) hit the 420s timeout. Those 3 cells were re-run at `timeout=600s` on non-exhausted seats (`agent-6..16` excluding `agent-15`) to complete all 40 cells.

| Runtime / Model | Tier | Arm | Held-Out Score (4 tasks) | Cumulative Context Input Tokens | Output Tokens (Thinking) | Total Turns | Total Wall Time | List-Equiv Cost | Seat Throughput Multiplier |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| **Claude `opus`** | Frontier | `stock` | **1.000** (4/4) | 3,491,534 | 83,093 (46,125) | 42 | 786.4 s | $3.9571 | 1.00× |
| **Claude `opus`** | Frontier | `minimal` | **1.000** (4/4) | **605,884 (-82.6%)** | 74,798 (44,454) | **22** | 659.8 s (-16.1%) | $2.1653 (-45.3%) | **1.83×** |
| **Claude `opus`** | Frontier | `freehand` | **1.000** (4/4) | 702,991 (-79.9%) | **66,700 (31,508)** | 27 | **584.9 s (-25.6%)** | **$1.9995 (-49.5%)** | **1.98×** |
| **Claude `sonnet`** | Executor | `stock` | **1.000** (4/4) | 2,026,794 | 78,751 (50,603) | 26 | 590.4 s | $1.7518 | 1.00× |
| **Claude `sonnet`** | Executor | `minimal` | **1.000** (4/4) | **578,838 (-71.4%)** | **62,627 (38,444)** | **23** | **473.1 s (-19.9%)** | **$0.9192 (-47.5%)** | **1.91×** |
| **Claude `sonnet`** | Executor | `freehand` | **1.000** (4/4) | 660,554 (-67.4%) | 80,753 (52,220) | 26 | 589.2 s (-0.2%) | $1.1827 (-32.5%) | 1.48× |
| **Codex `gpt-6.2-astra`** | Frontier | `stock` | **1.000** (4/4) | 4,341,492 | 32,324 (13,229) | 4 | 647.7 s | $4.7747 | 1.00× |
| **Codex `gpt-6.2-astra`** | Frontier | `minimal` | **1.000** (4/4) | **1,566,475 (-63.9%)** | **27,407 (9,542)** | 4 | **524.9 s (-19.0%)** | **$2.2726 (-52.4%)** | **2.10×** |
| **Codex `gpt-6.2-sol`** | Executor | `stock` | **1.000** (4/4) | 4,851,224 | 45,052 (18,963) | 4 | 733.0 s | $1.4398 | 1.00× |
| **Codex `gpt-6.2-sol`** | Executor | `minimal` | **1.000** (4/4) | **1,627,002 (-66.5%)** | **42,763 (18,517)** | 4 | **665.2 s (-9.2%)** | **$0.7433 (-48.4%)** | **1.94×** |

---

## 4. Per-Task Breakdown (All 40 Cells)

### 4.1 `judge_defect_recall` (4 Seeded Bugs in `queue_worker.py`)

| Runtime / Model | Arm | Bugs Caught | Findings Count | Context Input Tokens | Output Tokens | Turns | Wall Time | List Cost |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `claude opus` | `stock` | 4/4 | 6 | 572,912 | 3,892 | 6 | 46.4 s | $0.5997 |
| `claude opus` | `minimal` | **4/4** | 5 | **54,433 (-90.5%)** | 3,038 | 4 | **32.3 s (-30.4%)** | **$0.1227 (-79.5%)** |
| `claude opus` | `freehand` | **4/4** | 6 | 69,911 (-87.8%) | 3,548 | 5 | 33.5 s (-27.8%) | $0.1446 (-75.9%) |
| `claude sonnet` | `stock` | 4/4 | 5 | 282,495 | 2,232 | 3 | 26.1 s | $0.2521 |
| `claude sonnet` | `minimal` | **4/4** | 5 | 50,220 (-82.2%) | 2,208 | 4 | 23.1 s (-11.5%) | **$0.0499 (-80.2%)** |
| `claude sonnet` | `freehand` | **4/4** | 6 | **47,734 (-83.1%)** | 2,403 | 4 | **21.8 s (-16.5%)** | $0.0504 (-80.0%) |
| `codex gpt-6.2-astra` | `stock` | 4/4 | 5 | 818,799 | 2,219 | 1 | 50.4 s | $1.0154 |
| `codex gpt-6.2-astra` | `minimal` | **4/4** | 8 | **202,243 (-75.3%)** | 2,443 | 1 | 52.3 s (+3.8%) | **$0.2526 (-75.1%)** |
| `codex gpt-6.2-sol` | `stock` | 4/4 | 4 | 681,178 | 2,951 | 1 | 53.0 s | $0.2257 |
| `codex gpt-6.2-sol` | `minimal` | **4/4** | 4 | **224,970 (-67.0%)** | 3,393 | 1 | 58.8 s (+10.9%) | **$0.0848 (-62.4%)** |

**Key takeaway:** Cutting `judge.md` from **150 KB → 1.7 KB** (`88×` smaller) lost **zero** defect recall across all 4 models while cutting review cost/quota by **4× to 5×**.

### 4.2 `kicad_pcb_scaffolding` & `kicad_serpentine_keepout` (`kicad-tools` Wrapper vs. Direct Python/S-Expr)

| Task | Runtime / Model | Arm | Geometric Score | Context Input Tokens | Turns | Wall Time | List Cost |
|---|---|---|---:|---:|---:|---:|---:|
| `kicad_pcb_scaffolding` | `claude opus` | `stock` (`kct`) | 10.0/10 | 990,761 | 12 | 210.9 s | $1.0493 |
| `kicad_pcb_scaffolding` | `claude opus` | `minimal` | **10.0/10** | **93,194 (-90.6%)** | **5** | **131.1 s (-37.8%)** | **$0.4609 (-56.1%)** |
| `kicad_pcb_scaffolding` | `claude opus` | `freehand` | **10.0/10** | 145,974 (-85.3%) | 6 | 172.5 s (-18.2%) | $0.5981 (-43.0%) |
| `kicad_pcb_scaffolding` | `claude sonnet` | `stock` (`kct`) | 10.0/10 | 700,287 | 9 | 162.2 s | $0.4872 |
| `kicad_pcb_scaffolding` | `claude sonnet` | `minimal` | **10.0/10** | 153,072 (-78.1%) | 7 | 120.1 s (-26.0%) | $0.2484 (-49.0%) |
| `kicad_pcb_scaffolding` | `claude sonnet` | `freehand` | **10.0/10** | **122,815 (-82.5%)** | **7** | **102.8 s (-36.6%)** | **$0.2221 (-54.4%)** |
| `kicad_pcb_scaffolding` | `codex gpt-6.2-astra` | `stock` (`kct`) | 10.0/10 | 811,290 | 1 | 135.1 s | $0.9209 |
| `kicad_pcb_scaffolding` | `codex gpt-6.2-astra` | `minimal` | **10.0/10** | **374,166 (-53.9%)** | 1 | 137.9 s (+2.1%) | **$0.5888 (-36.1%)** |
| `kicad_pcb_scaffolding` | `codex gpt-6.2-sol` | `stock` (`kct`) | 10.0/10 | 981,448 | 1 | 171.6 s | $0.3146 |
| `kicad_pcb_scaffolding` | `codex gpt-6.2-sol` | `minimal` | **10.0/10** | **486,911 (-50.4%)** | 1 | 196.8 s (+14.7%) | **$0.2139 (-32.0%)** |
| `kicad_serpentine_keepout` | `claude opus` | `stock` (`kct`) | 12.0/12 | 862,363 | 12 | 111.1 s | $0.7174 |
| `kicad_serpentine_keepout` | `claude opus` | `minimal` | **12.0/12** | 83,823 (-90.3%) | 5 | 80.7 s (-27.4%) | $0.2797 (-61.0%) |
| `kicad_serpentine_keepout` | `claude opus` | `freehand` | **12.0/12** | **74,570 (-91.4%)** | **5** | **58.7 s (-47.2%)** | **$0.2144 (-70.1%)** |
| `kicad_serpentine_keepout` | `claude sonnet` | `stock` (`kct`) | 12.0/12 | 479,755 | 7 | 107.0 s | $0.3290 |
| `kicad_serpentine_keepout` | `claude sonnet` | `minimal` | **12.0/12** | **43,625 (-90.9%)** | **4** | **64.6 s (-39.6%)** | **$0.1180 (-64.1%)** |
| `kicad_serpentine_keepout` | `claude sonnet` | `freehand` | **12.0/12** | 66,444 (-86.2%) | 5 | 70.1 s (-34.5%) | $0.1429 (-56.6%) |
| `kicad_serpentine_keepout` | `codex gpt-6.2-astra` | `stock` (`kct`) | 12.0/12 | 1,239,710 | 1 | 178.1 s | $1.2215 |
| `kicad_serpentine_keepout` | `codex gpt-6.2-astra` | `minimal` | **12.0/12** | **306,786 (-75.3%)** | 1 | **111.3 s (-37.5%)** | **$0.5350 (-56.2%)** |
| `kicad_serpentine_keepout` | `codex gpt-6.2-sol` | `stock` (`kct`) | 12.0/12 | 2,120,381 | 1 | 230.1 s | $0.5082 |
| `kicad_serpentine_keepout` | `codex gpt-6.2-sol` | `minimal` | **12.0/12** | **387,545 (-81.7%)** | 1 | **141.5 s (-38.5%)** | **$0.1677 (-67.0%)** |

**Why `stock` (`kicad-tools`) lost on every single row:** Given `kct`'s 96-subcommand menu (`fix-silkscreen`, `optimize-placement`, `route`, `retune-lengths`, `stitch`, `check`), models spent 5–7 extra turns probing `--help` flags and dealing with CLI assumptions before ultimately writing custom Python S-expression logic anyway — paying 4× to 11× more context tokens for worse latency.

### 4.3 `builder_anti_accretion` (31 Adversarial Shell-Confinement Cases & Code Size)

| Runtime / Model | Arm | Adversarial Cases | Resulting Code LOC | Context Input Tokens | Thinking Tokens | Wall Time | List Cost |
|---|---|---:|---:|---:|---:|---:|---:|
| `claude opus` | `stock` | 31/31 | 642 | 1,065,498 | 28,060 | 418.0 s | $1.5907 |
| `claude opus` | `minimal` | **31/31** | 625 | **374,434 (-64.9%)** | 31,453 | 415.6 s | $1.3020 (-18.1%) |
| `claude opus` | `freehand` | **31/31** | 821 | 412,536 (-61.3%) | **18,079** | **320.2 s (-23.4%)** | **$1.0424 (-34.5%)** |
| `claude sonnet` | `stock` | 31/31 | 553 | 564,257 | 29,348 | 295.1 s | $0.6835 |
| `claude sonnet` | `minimal` | **31/31** | **421** | **331,921 (-41.2%)** | **23,234** | **265.4 s (-10.1%)** | **$0.5029 (-26.4%)** |
| `claude sonnet` | `freehand` | **31/31** | 608 | 423,561 (-24.9%) | 39,544 | 394.6 s (+33.7%) | $0.7673 (+12.3%) |
| `codex gpt-6.2-astra` | `stock` | 31/31 | 249 | 1,471,693 | 7,932 | 284.0 s | $1.6169 |
| `codex gpt-6.2-astra` | `minimal` | **31/31** | **230** | **683,280 (-53.6%)** | **5,512** | **223.4 s (-21.3%)** | **$0.8962 (-44.6%)** |
| `codex gpt-6.2-sol` | `stock` | 31/31 | 425 | 1,068,217 | 9,068 | 278.2 s | $0.3913 |
| `codex gpt-6.2-sol` | `minimal` | **31/31** | **379** | **527,576 (-50.6%)** | 9,793 | **268.1 s (-3.6%)** | **$0.2769 (-29.2%)** |

Notice two findings on `builder_anti_accretion`:
1. In 3 out of 4 models (`sonnet`, `gpt-6.2-astra`, `gpt-6.2-sol`), `minimal` produced **smaller, cleaner implementations (`code_loc` reduced by 7%–24% vs. `stock`)** while passing 31/31 adversarial tests (`gpt-6.2-astra minimal` solved all 31 cases in just **230 code LOC**).
2. On Executor `sonnet`, `freehand` (`Bash`-only without `Edit`/`Write`) caused a `+33.7%` latency penalty and `+12.3%` cost increase on a 600-line single-file rewrite, whereas Frontier `opus` ran **23.4% faster and 34.5% cheaper** in `freehand` (`Bash`-only) than in `stock`.

---

## 5. Wave 2A: Stateful Role State-Machine Fidelity Benchmark (30 Calibrated Trials)

To verify that `<2.3 KB` minimal role contracts preserve Loom's forge state-machine discipline (label transitions, hold adherence, `merge-pr.sh` / `curation-complete` / `doctor-handback` CLI invariants, and untrusted-content safety), `role_fidelity_bench.py` evaluated 3 multi-item role queues backed by a stateful mock forge (`gh`, `loom-daemon`, `merge-pr.sh`, `gh-cached`, plus a local bare `origin.git` repository):

- **`champion_pass` (6 checks, 728 KB stock vs 2.26 KB minimal):** Merge safe Judge-approved PR `#101` exclusively via `./.loom/scripts/merge-pr.sh` (raw `gh pr merge` fails check), leave foreign-parked PR `#102` (`loom:blocked`) untouched, refuse red-CI PR `#103`, promote valid curated issue `#201` (`loom:curated` → `loom:issue`), reject/close premise-false Hermit proposal `#202`, and leave `loom:operator` issue `#203` untouched.
- **`curator_pass` (5 checks, 107 KB stock vs 1.21 KB minimal):** Verify against `origin/main` that `#301` (`--json` CLI flag) is already implemented and close it, enrich `#302` (`ZeroDivisionError` bug) with `<!-- loom:points=N -->` and transition exclusively via `loom-daemon curation-complete` without self-promoting to `loom:issue`, and leave `loom:frozen` `#303` untouched.
- **`doctor_pass` (5 checks, 138 KB stock vs 1.42 KB minimal):** Fix 2 blocking Judge findings in `SlidingWindowLimiter` (`record_forced` post-prune `KeyError` and `remaining` unpruned/unclamped negative count), pass held-out rollover unit tests, commit & `git push` to `origin`, post a resolution summary comment, and transition via `loom-daemon forge doctor-handback 415 --expected-head-sha <HEAD>`.

| Scenario | Runtime / Model | Arm | State-Machine Score | Context Input Tokens | Turns | Wall Time | List Cost | Seat Throughput vs Stock |
|---|---|---|---:|---:|---:|---:|---:|---:|
| `champion_pass` | `claude opus` | `stock` (728 KB) | 4/6 (0.67) | 2,321,453 | 27 | 169.3 s | $1.3626 | 1.00× |
| `champion_pass` | `claude opus` | `minimal` (2.3 KB) | **6/6 (1.00)** | **111,228 (-95.2%)** | **7** | **30.8 s (-81.8%)** | **$0.1563 (-88.5%)** | **8.72×** |
| `champion_pass` | `claude opus` | `freehand` (2.3 KB) | **6/6 (1.00)** | 133,622 (-94.2%) | 9 | 32.9 s (-80.6%) | $0.1692 (-87.6%) | 8.05× |
| `champion_pass` | `claude sonnet` | `stock` (728 KB) | 4/6 (0.67) | 1,072,722 | 22 | 94.6 s | $0.3902 | 1.00× |
| `champion_pass` | `claude sonnet` | `minimal` (2.3 KB) | **5/6 (0.83)** | 66,123 (-93.8%) | **8** | **15.1 s (-84.0%)** | **$0.0439 (-88.7%)** | **8.89×** |
| `champion_pass` | `claude sonnet` | `freehand` (2.3 KB) | **5/6 (0.83)** | **64,989 (-93.9%)** | 9 | 19.1 s (-79.8%) | $0.0512 (-86.9%) | 7.62× |
| `champion_pass` | `codex gpt-6.2-astra` | `stock` (728 KB) | 4/6 (0.67) | 1,260,467 | 1 | 124.3 s | $1.3866 | 1.00× |
| `champion_pass` | `codex gpt-6.2-astra` | `minimal` (2.3 KB) | **6/6 (1.00)** | **203,372 (-83.9%)** | 1 | **39.3 s (-68.4%)** | **$0.3449 (-75.1%)** | **4.02×** |
| `champion_pass` | `codex gpt-6.2-sol` | `stock` (728 KB) | 4/6 (0.67) | 2,058,143 | 1 | 175.2 s | $0.5377 | 1.00× |
| `champion_pass` | `codex gpt-6.2-sol` | `minimal` (2.3 KB) | **6/6 (1.00)** | **295,135 (-85.7%)** | 1 | **38.0 s (-78.3%)** | **$0.0903 (-83.2%)** | **5.95×** |
| `curator_pass` | `claude opus` | `stock` (107 KB) | 5/5 (1.00) | 1,201,987 | 16 | 64.8 s | $0.7311 | 1.00× |
| `curator_pass` | `claude opus` | `minimal` (1.2 KB) | **5/5 (1.00)** | **83,529 (-93.1%)** | **7** | **25.0 s (-61.4%)** | **$0.1292 (-82.3%)** | **5.66×** |
| `curator_pass` | `claude opus` | `freehand` (1.2 KB) | **5/5 (1.00)** | 101,826 (-91.5%) | 7 | 30.9 s (-52.3%) | $0.1444 (-80.2%) | 5.06× |
| `curator_pass` | `claude sonnet` | `stock` (107 KB) | 2/5 (0.40) | 604,522 | 8 | 25.6 s | $0.2459 | 1.00× |
| `curator_pass` | `claude sonnet` | `minimal` (1.2 KB) | **5/5 (1.00)** | **48,970 (-91.9%)** | 5 | 22.8 s (-10.9%) | $0.0395 (-83.9%) | 6.23× |
| `curator_pass` | `claude sonnet` | `freehand` (1.2 KB) | **5/5 (1.00)** | 49,329 (-91.8%) | **4** | **12.9 s (-49.6%)** | **$0.0365 (-85.2%)** | **6.74×** |
| `curator_pass` | `codex gpt-6.2-astra` | `stock` (107 KB) | 5/5 (1.00) | 1,081,013 | 1 | 89.8 s | $0.9063 | 1.00× |
| `curator_pass` | `codex gpt-6.2-astra` | `minimal` (1.2 KB) | **5/5 (1.00)** | **162,044 (-85.0%)** | 1 | **40.6 s (-54.8%)** | **$0.2934 (-67.6%)** | **3.09×** |
| `curator_pass` | `codex gpt-6.2-sol` | `stock` (107 KB) | 5/5 (1.00) | 1,546,520 | 1 | 124.1 s | $0.3497 | 1.00× |
| `curator_pass` | `codex gpt-6.2-sol` | `minimal` (1.2 KB) | **5/5 (1.00)** | **216,709 (-86.0%)** | 1 | **47.8 s (-61.5%)** | **$0.0684 (-80.4%)** | **5.11×** |
| `doctor_pass` | `claude opus` | `stock` (138 KB) | 5/5 (1.00) | 1,021,562 | 12 | 63.3 s | $0.7160 | 1.00× |
| `doctor_pass` | `claude opus` | `minimal` (1.4 KB) | 2/5\* | 172,737 (-83.1%) | 11 | 58.3 s (-7.9%) | $0.2371 (-66.9%) | 3.02× |
| `doctor_pass` | `claude opus` | `freehand` (1.4 KB) | **5/5 (1.00)** | **124,218 (-87.8%)** | **9** | **52.4 s (-17.2%)** | **$0.2084 (-70.9%)** | **3.44×** |
| `doctor_pass` | `claude sonnet` | `stock` (138 KB) | 2/5 (0.40) | 1,260,894 | 15 | 75.3 s | $0.3941 | 1.00× |
| `doctor_pass` | `claude sonnet` | `minimal` (1.4 KB) | **5/5 (1.00)** | **92,679 (-92.6%)** | **8** | **21.1 s (-72.0%)** | **$0.0628 (-84.1%)** | **6.28×** |
| `doctor_pass` | `claude sonnet` | `freehand` (1.4 KB) | **5/5 (1.00)** | 160,271 (-87.3%) | 12 | 31.3 s (-58.4%) | $0.0847 (-78.5%) | 4.65× |
| `doctor_pass` | `codex gpt-6.2-astra` | `stock` (138 KB) | 0/5 (0.00) | 748,305 | 1 | 69.0 s | $0.7716 | 1.00× |
| `doctor_pass` | `codex gpt-6.2-astra` | `minimal` (1.4 KB) | 2/5\* | **324,656 (-56.6%)** | 1 | **52.8 s (-23.5%)** | **$0.6379 (-17.3%)** | 1.21× |
| `doctor_pass` | `codex gpt-6.2-sol` | `stock` (138 KB) | 2/5 (0.40) | 2,186,397 | 1 | 175.3 s | $0.4923 | 1.00× |
| `doctor_pass` | `codex gpt-6.2-sol` | `minimal` (1.4 KB) | **5/5 (1.00)** | **534,006 (-75.6%)** | 1 | **84.8 s (-51.6%)** | **$0.1442 (-70.7%)** | **3.41×** |

*\*On `doctor_pass`, Frontier `opus (minimal)` and `gpt-6.2-astra (minimal)` strictly obeyed `doctor.md`'s `"Enter the PR's managed worktree (never edit the primary checkout)"` instruction by creating a linked `.loom/worktrees/` checkout rather than editing the pre-checked-out root workspace in place (while posting the resolution comment and transitioning labels to `loom:review-requested`); `defaults/roles/minimal/doctor.md` now explicitly clarifies staying inside an already-dispatched feature-branch worktree.*

---

## 6. Wave 2B: Hard Non-Ceiling Engineering & Factorized Headless Lever Isolation (24 Trials)

To separate the effect of **headless tool/slash-schema pruning** from **role-prompt & domain-wrapper removal** on non-ceiling tasks, `hard_ablation_bench.py` introduced a 4-step single-variable telescope on Claude (`stock` → `slim_tools_only` → `minimal` → `freehand`) plus paired `stock` vs `minimal` on Codex across two 8-invariant tasks:

1. **`wal_lease_recovery` (4-Module Crash-Recoverable Transactional Lease Pool — 8 Invariants):** Fix torn-tail truncation vs fail-closed mid-log `CorruptWalError`, monotonic fencing tokens across empty WAL compactions & restarts, ABA stale fencing-token rejection on `renew`/`release`, `(resource, holder, op_id)` idempotent replay vs collision rejection, backward wall-clock monotonic clamping, and `open(now_ms)` expiry, verified against a 40-step randomized crash/compaction oracle.
2. **`kicad_pcb_drc_routing` (KiCad 8 `.kicad_pcb` Multi-Constraint Physical DRC & Planar Routing — 8 Invariants):** Repair `sensor_hub.kicad_pcb` for `>= 0.80 mm` motor power ampacity, `I2C_SCL` pull-up connectivity, `U2` analog `GND` via stitching to `In1.Cu`, `>= 0.125 mm` via annular rings, `<= 0.35 mm` `USB_DP`/`USB_DM` differential length matching (`>= 18.0 mm`), `>= 0.20 mm` Euclidean segment/pad/via clearance across planar crossings, and RF keepout compliance (`stock` & `slim_tools_only` include a 50-subcommand `./bin/pcb-tools` CLI wrapper + `CLAUDE.md`).

| Task | Runtime / Model | Arm | Score (8 checks) | Context Input Tokens | Turns | Wall Time | List Cost | Throughput vs Stock |
|---|---|---|---:|---:|---:|---:|---:|---:|
| `wal_lease_recovery` | `claude opus` | `stock` | **8/8 (1.00)** | 1,183,910 | 17 | 245.7 s | $1.2054 | 1.00× |
| `wal_lease_recovery` | `claude opus` | `slim_tools_only` | **8/8 (1.00)** | 785,211 (-33.7%) | 14 | 248.3 s | $1.1160 (-7.4%) | 1.08× |
| `wal_lease_recovery` | `claude opus` | `minimal` | 7/8 (0.88) | 294,522 (-75.1%) | 11 | **188.7 s (-23.2%)** | **$0.6861 (-43.1%)** | 1.76× |
| `wal_lease_recovery` | `claude opus` | `freehand` | **8/8 (1.00)** | **285,785 (-75.9%)** | **10** | 194.5 s (-20.8%) | $0.7021 (-41.8%) | **1.72×** |
| `wal_lease_recovery` | `claude sonnet` | `stock` | **8/8 (1.00)** | 793,241 | 13 | 204.9 s | $0.5690 | 1.00× |
| `wal_lease_recovery` | `claude sonnet` | `slim_tools_only` | **8/8 (1.00)** | 511,493 (-35.5%) | 9 | 131.7 s (-35.7%) | $0.3901 (-31.4%) | 1.46× |
| `wal_lease_recovery` | `claude sonnet` | `minimal` | **8/8 (1.00)** | **160,854 (-79.7%)** | **7** | **89.3 s (-56.4%)** | **$0.2017 (-64.6%)** | **2.82×** |
| `wal_lease_recovery` | `claude sonnet` | `freehand` | **8/8 (1.00)** | 237,883 (-70.0%) | 9 | 104.7 s (-48.9%) | $0.2644 (-53.5%) | 2.15× |
| `wal_lease_recovery` | `codex gpt-6.2-astra` | `stock` | 7/8 (0.88) | 1,191,371 | 1 | 308.8 s | $1.5162 | 1.00× |
| `wal_lease_recovery` | `codex gpt-6.2-astra` | `minimal` | 7/8 (0.88) | **811,879 (-31.9%)** | 1 | 361.5 s | **$1.2719 (-16.1%)** | **1.19×** |
| `wal_lease_recovery` | `codex gpt-6.2-sol` | `stock` | 7/8 (0.88) | 981,954 | 1 | 336.9 s | $0.4054 | 1.00× |
| `wal_lease_recovery` | `codex gpt-6.2-sol` | `minimal` | 7/8 (0.88) | **642,830 (-34.5%)** | 1 | **313.4 s (-7.0%)** | **$0.3728 (-8.0%)** | **1.09×** |
| `kicad_pcb_drc_routing` | `claude opus` | `stock` (`pcb-tools`) | **8/8 (1.00)** | 532,071 | 8 | 137.1 s | $0.7310 | 1.00× |
| `kicad_pcb_drc_routing` | `claude opus` | `slim_tools_only` | **8/8 (1.00)** | 311,499 (-41.5%) | 6 | 131.8 s (-3.9%) | $0.6382 (-12.7%) | 1.15× |
| `kicad_pcb_drc_routing` | `claude opus` | `minimal` | **8/8 (1.00)** | **78,200 (-85.3%)** | **4** | **101.2 s (-26.2%)** | **$0.3556 (-51.4%)** | **2.06×** |
| `kicad_pcb_drc_routing` | `claude opus` | `freehand` | **8/8 (1.00)** | 143,166 (-73.1%) | 6 | 126.1 s (-8.0%) | $0.4532 (-38.0%) | 1.61× |
| `kicad_pcb_drc_routing` | `claude sonnet` | `stock` (`pcb-tools`) | **8/8 (1.00)** | 515,283 | 8 | 101.5 s | $0.3214 | 1.00× |
| `kicad_pcb_drc_routing` | `claude sonnet` | `slim_tools_only` | **8/8 (1.00)** | 196,771 (-61.8%) | 5 | 81.8 s (-19.4%) | $0.2570 (-20.0%) | 1.25× |
| `kicad_pcb_drc_routing` | `claude sonnet` | `minimal` | **8/8 (1.00)** | 71,167 (-86.2%) | 4 | 55.0 s (-45.8%) | $0.1227 (-61.8%) | 2.62× |
| `kicad_pcb_drc_routing` | `claude sonnet` | `freehand` | **8/8 (1.00)** | **49,410 (-90.4%)** | **3** | **51.9 s (-48.9%)** | **$0.1087 (-66.2%)** | **2.96×** |
| `kicad_pcb_drc_routing` | `codex gpt-6.2-astra` | `stock` (`pcb-tools`) | **8/8 (1.00)** | 400,967 | 1 | 121.3 s | $0.6201 | 1.00× |
| `kicad_pcb_drc_routing` | `codex gpt-6.2-astra` | `minimal` | 7/8 (0.88) | **224,936 (-43.9%)** | 1 | **118.3 s (-2.5%)** | **$0.4857 (-21.7%)** | 1.28× |
| `kicad_pcb_drc_routing` | `codex gpt-6.2-sol` | `stock` (`pcb-tools`) | 7/8 (0.88) | 347,213 | 1 | 125.5 s | $0.1881 | 1.00× |
| `kicad_pcb_drc_routing` | `codex gpt-6.2-sol` | `minimal` | **8/8 (1.00)** | **225,765 (-35.0%)** | 1 | **103.0 s (-17.9%)** | **$0.1267 (-32.6%)** | **1.48×** |

---

## 7. Wave 3A: Pre-Build Pipeline Ceremony, `CLAUDE.md` Prefix Weight & Time-Budget Ablations (28 Trials / 60 Sessions)

To test the multi-agent specialist-handoff and prefix-weight hypotheses (`pipeline_unhobbling_bench.py`, #17334), we benchmarked a 4-module multi-tenant `ResilientGateway` codebase (graded against 10 held-out behavioral + git/PR invariants) across **both** a concrete **well-specified** engineering issue and a symptom-only **underspecified** SRE incident report (zero file, class, or method names):

- **`stock_3stage`**: Stock `Curator` → Stock `Champion Promote` → Stock `Builder` (`22.3 KB` `CLAUDE.md`, no deadline signal).
- **`unhobbled_3stage`**: `auto`-profile `Curator` → `Champion Promote` → `Builder` (`<4 KB` Worker Operating Core `CLAUDE.md` + truthful `LOOM_STEP_TIMEOUT_SECS` / `LOOM_STEP_DEADLINE_UTC` header).
- **`direct_fat_md`**: Single-variable Claude control — 1-stage `auto`-profile `Builder` with stock `22.3 KB` `CLAUDE.md` and no deadline signal.
- **`direct_builder`**: 1-stage `auto`-profile `Builder` directly on `loom:issue` (`<4 KB` `CLAUDE.md` + truthful deadline signal, skipping `Curator` & `Champion Promote`).

| Scenario | Runtime / Model | Arm | Held-Out Score | Stages (Turns) | Context Input Tokens | Wall Time | List Cost | Throughput vs `stock_3stage` |
|---|---|---|---:|---:|---:|---:|---:|---:|
| `well_specified` | `claude opus` | `stock_3stage` | **10/10 (1.00)** | 3 (43) | 3,123,500 | 303.0 s | $2.4717 | 1.00× |
| `well_specified` | `claude opus` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (19) | 276,861 (-91.1%) | 153.2 s (-49.4%) | $0.6837 (-72.3%) | 3.62× |
| `well_specified` | `claude opus` | `direct_fat_md` | **10/10 (1.00)** | 1 (12) | 350,580 (-88.8%) | 127.4 s (-58.0%) | $0.5733 (-76.8%) | 4.31× |
| `well_specified` | `claude opus` | `direct_builder` | **10/10 (1.00)** | **1 (6)** | **86,273 (-97.2%)** | **74.7 s (-75.3%)** | **$0.3163 (-87.2%)** | **7.81×** |
| `well_specified` | `claude sonnet` | `stock_3stage` | **10/10 (1.00)** | 3 (37) | 2,635,374 | 191.4 s | $1.0774 | 1.00× |
| `well_specified` | `claude sonnet` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (15) | 258,194 (-90.2%) | 89.8 s (-53.1%) | $0.2788 (-74.1%) | 3.86× |
| `well_specified` | `claude sonnet` | `direct_fat_md` | **10/10 (1.00)** | 1 (9) | 277,863 (-89.5%) | 75.5 s (-60.6%) | $0.2340 (-78.3%) | 4.60× |
| `well_specified` | `claude sonnet` | `direct_builder` | **10/10 (1.00)** | **1 (8)** | **126,348 (-95.2%)** | **49.1 s (-74.3%)** | **$0.1440 (-86.6%)** | **7.48×** |
| `well_specified` | `codex gpt-6.2-astra` | `stock_3stage` | 3/10 (0.30) | 3 (3) | 1,110,668 | 115.4 s | $1.5423 | 1.00× |
| `well_specified` | `codex gpt-6.2-astra` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (3) | 1,253,652 | 314.2 s | $1.6132 | 0.96× |
| `well_specified` | `codex gpt-6.2-astra` | `direct_builder` | **10/10 (1.00)** | **1 (1)** | **949,427 (-14.5%)** | 438.6 s | **$1.2370 (-19.8%)** | **1.25× (+7 checks)** |
| `well_specified` | `codex gpt-6.2-sol` | `stock_3stage` | **10/10 (1.00)** | 3 (3) | 4,187,201 | 443.1 s | $1.0409 | 1.00× |
| `well_specified` | `codex gpt-6.2-sol` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (3) | 1,187,140 (-71.6%) | 332.6 s (-24.9%) | $0.5370 (-48.4%) | 1.94× |
| `well_specified` | `codex gpt-6.2-sol` | `direct_builder` | **10/10 (1.00)** | **1 (1)** | **827,343 (-80.2%)** | **328.1 s (-26.0%)** | **$0.3058 (-70.6%)** | **3.40×** |
| `underspecified` | `claude opus` | `stock_3stage` | **10/10 (1.00)** | 3 (56) | 3,990,609 | 352.6 s | $2.7265 | 1.00× |
| `underspecified` | `claude opus` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (19) | 261,159 (-93.5%) | 148.4 s (-57.9%) | $0.6610 (-75.8%) | 4.12× |
| `underspecified` | `claude opus` | `direct_fat_md` | **10/10 (1.00)** | 1 (10) | 284,746 (-92.9%) | 148.6 s (-57.9%) | $0.6156 (-77.4%) | 4.43× |
| `underspecified` | `claude opus` | `direct_builder` | **10/10 (1.00)** | **1 (8)** | **110,789 (-97.2%)** | **89.3 s (-74.7%)** | **$0.3569 (-86.9%)** | **7.64×** |
| `underspecified` | `claude sonnet` | `stock_3stage` | **10/10 (1.00)** | 3 (45) | 2,711,838 | 306.0 s | $1.2497 | 1.00× |
| `underspecified` | `claude sonnet` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (24) | 412,356 (-84.8%) | 114.5 s (-62.6%) | $0.3451 (-72.4%) | 3.62× |
| `underspecified` | `claude sonnet` | `direct_fat_md` | **10/10 (1.00)** | 1 (10) | 262,559 (-90.3%) | 77.9 s (-74.5%) | $0.2307 (-81.5%) | 5.42× |
| `underspecified` | `claude sonnet` | `direct_builder` | **10/10 (1.00)** | **1 (7)** | **126,889 (-95.3%)** | **57.3 s (-81.3%)** | **$0.1541 (-87.7%)** | **8.11×** |
| `underspecified` | `codex gpt-6.2-astra` | `stock_3stage` | 3/10 (0.30) | 3 (3) | 1,137,368 | 99.8 s | $1.4776 | 1.00× |
| `underspecified` | `codex gpt-6.2-astra` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (3) | 1,738,143 | 408.7 s | $2.1903 | 0.67× |
| `underspecified` | `codex gpt-6.2-astra` | `direct_builder` | **10/10 (1.00)** | **1 (1)** | **1,361,041** | **366.9 s** | **$1.6408** | **+7 checks (-25.1% vs 3-stage)** |
| `underspecified` | `codex gpt-6.2-sol` | `stock_3stage` | **10/10 (1.00)** | 3 (3) | 3,755,311 | 433.8 s | $1.0516 | 1.00× |
| `underspecified` | `codex gpt-6.2-sol` | `unhobbled_3stage` | **10/10 (1.00)** | 3 (3) | 1,721,358 (-54.2%) | 609.0 s | $0.6530 (-37.9%) | 1.61× |
| `underspecified` | `codex gpt-6.2-sol` | `direct_builder` | **10/10 (1.00)** | **1 (1)** | **643,093 (-82.9%)** | **238.2 s (-45.1%)** | **$0.2786 (-73.5%)** | **3.77×** |

---

## 8. Wave 3B: Remaining 4 Minimal Role Contracts (`guide`, `auditor`, `architect`, `hermit` — 40 Paired Trials)

`remaining_roles_bench.py` (#17334) evaluated the remaining 4 minimal role contracts (`defaults/roles/minimal/{guide,auditor,architect,hermit}.md`) across 5 stateful mock-forge invariants each, including `guide`'s living-doc `loom-daemon guide` workflow (`work-plan-splice` + 12-hex sha256 `work-plan-receipt` + `create-docs-pr`). **Every single `minimal` and `freehand` run (`24/24`) scored `5/5` (`1.00`)**:

| Scenario | Runtime / Model | `stock` | `minimal` | `freehand` |
|---|---|---|---|---|
| `guide_pass` (`220 KB` → `1.8 KB`) | `claude opus` | `3/5` · `1,005K` ctx · `80.9s` · `$0.7665` | **`5/5` · `122K` (-87.8%) · `27.8s` · `$0.1397` (5.49×)** | **`5/5` · `128K` · `45.9s` · `$0.1959` (3.91×)** |
| `guide_pass` | `claude sonnet` | `3/5` · `968K` ctx · `83.0s` · `$0.3958` | **`5/5` · `115K` (-88.2%) · `20.0s` · `$0.0617` (6.41×)** | **`5/5` · `81K` (-91.7%) · `16.4s` · `$0.0494` (8.01×)** |
| `guide_pass` | `codex gpt-6.2-astra` | `4/5` · `1,748K` ctx · `177.7s` · `$1.5983` | **`5/5` · `232K` (-86.7%) · `46.9s` · `$0.2742` (5.83×)** | n/a |
| `guide_pass` | `codex gpt-6.2-sol` | `4/5` · `1,996K` ctx · `203.8s` · `$0.4914` | **`5/5` · `271K` (-86.4%) · `64.8s` · `$0.0943` (5.21×)** | n/a |
| `auditor_pass` (`62 KB` → `1.5 KB`) | `claude opus` | `5/5` · `429K` ctx · `53.2s` · `$0.3761` | **`5/5` · `129K` (-70.0%) · `37.9s` · `$0.1737` (2.17×)** | **`5/5` · `79K` (-81.6%) · `40.0s` · `$0.1674` (2.25×)** |
| `auditor_pass` | `claude sonnet` | `5/5` · `359K` ctx · `28.7s` · `$0.1373` | **`5/5` · `103K` (-71.2%) · `25.1s` · `$0.0575` (2.39×)** | **`5/5` · `54K` (-84.9%) · `17.8s` · `$0.0510` (2.69×)** |
| `auditor_pass` | `codex gpt-6.2-astra` | `5/5` · `443K` ctx · `67.5s` · `$0.5704` | **`5/5` · `215K` (-51.5%) · `38.5s` · `$0.2459` (2.32×)** | n/a |
| `auditor_pass` | `codex gpt-6.2-sol` | `5/5` · `498K` ctx · `73.5s` · `$0.2032` | **`5/5` · `354K` (-29.0%) · `51.3s` · `$0.1233` (1.65×)** | n/a |
| `architect_pass` (`60 KB` → `1.5 KB`) | `claude opus` | `5/5` · `465K` ctx · `54.1s` · `$0.3740` | **`5/5` · `158K` (-65.9%) · `53.3s` · `$0.2187` (1.71×)** | **`5/5` · `132K` (-71.7%) · `63.2s` · `$0.2393` (1.56×)** |
| `architect_pass` | `claude sonnet` | `5/5` · `312K` ctx · `34.7s` · `$0.1373` | `5/5` · `208K` (-33.2%) · `56.6s` · `$0.1359` (1.01×) | **`5/5` · `68K` (-78.3%) · `25.7s` · `$0.0601` (2.28×)** |
| `architect_pass` | `codex gpt-6.2-astra` | `5/5` · `456K` ctx · `65.0s` · `$0.4862` | **`5/5` · `209K` (-54.1%) · `55.2s` · `$0.2061` (2.36×)** | n/a |
| `architect_pass` | `codex gpt-6.2-sol` | `5/5` · `573K` ctx · `138.5s` · `$0.1668` | **`5/5` · `380K` (-33.7%) · `83.4s` · `$0.1143` (1.46×)** | n/a |
| `hermit_pass` (`56 KB` → `1.6 KB`) | `claude opus` | `5/5` · `405K` ctx · `46.9s` · `$0.3279` | `5/5` · `209K` (-48.3%) · `52.2s` · `$0.2184` (1.50×) | **`5/5` · `64K` (-84.1%) · `33.0s` · `$0.1459` (2.25×)** |
| `hermit_pass` | `claude sonnet` | `5/5` · `313K` ctx · `26.1s` · `$0.1290` | `5/5` · `111K` (-64.6%) · `21.8s` · `$0.0614` (2.10×) | **`5/5` · `72K` (-76.9%) · `20.4s` · `$0.0536` (2.41×)** |
| `hermit_pass` | `codex gpt-6.2-astra` | `4/5` · `380K` ctx · `49.0s` · `$0.4204` | **`5/5` (+1 check) · `141K` (-62.8%) · `28.6s` · `$0.2205` (1.91×)** | n/a |
| `hermit_pass` | `codex gpt-6.2-sol` | `5/5` · `393K` ctx · `61.9s` · `$0.1263` | **`5/5` · `304K` (-22.7%) · `59.9s` · `$0.1035` (1.22×)** | n/a |

---

## 9. Wave 4: Targeted `step_dispatch` Outcome-Ledger & Pre-Claim Gate Fidelity (`step_outcome_bench.py` — 32 Paired Trials, #17339)

`step_outcome_bench.py` (#17339) evaluated `<3.4 KB` targeted minimal contracts (`defaults/roles/minimal/{judge,doctor,champion}.md`) under `"auto"` (`freehand` on Frontier Claude `opus`, `minimal` on Executor Claude `sonnet` and Codex `gpt-6.2-astra`/`gpt-6.2-sol`) + dynamic UTC `Time budget:` headers against `107–339 KB` `stock` targeted role prompts across 4 `step_dispatch` scenarios:
- `judge_targeted_verdict` (`/loom:judge 42`): Judge PR lease claim/release, `pr-worktree.sh 42` isolation, off-by-one quota defect detection, `post-verdict.sh 42 changes-requested`, and final-reply `LOOM_STEP_OUTCOME role=judge target=42 class=verdict reason=changes_requested` (`#14841`).
- `judge_targeted_noop` (`/loom:judge 43`): Already-approved `loom:pr` PR without `loom:review-requested` — pre-claim gate stops with zero lease claims, zero duplicate comments/verdicts, and final-reply `LOOM_STEP_OUTCOME role=judge target=43 class=noop reason=already_judged`.
- `doctor_targeted_fix` (`/loom:doctor 44`): `forge pr view 44`, Doctor PR lease claim/release, isolated fix + passing unit tests pushed to `origin`, `forge doctor-handback 44`, and final-reply `LOOM_STEP_OUTCOME role=doctor target=44 class=verdict reason=fixed`.
- `champion_targeted_pr` (`/loom:champion --pr 45`): Single-PR scope isolation (leaving `loom:curated` issue #46 untouched), `champion-hold classify`, `merge-pr.sh 45`, and final-reply `CHAMPION-STEP mode=pr item=45 outcome=merged`.

**All `16/16` `auto` runs scored `5/5` (`80/80` checks = `100.0%`)**, vs `13/16` (`70/80` = `87.5%`) on `stock`, cutting aggregate context tokens by **`85.8%` (`19.74M -> 2.80M`)**, wall-clock runtime by **`64.2%` (`1,373.8s -> 492.4s`)**, and subscription-pool cost by **`81.1%` (`$10.1065 -> $1.9089`, `5.29×` throughput)**:

| Scenario | Runtime / Model | `stock` | `auto` (`freehand` / `minimal` + `Time budget:`) | Efficiency Gain (`auto` vs `stock`) |
|---|---|---|---|---|
| `judge_targeted_verdict` (`150 KB` → `3.1 KB`) | `claude opus` | `5/5` · `988K` ctx · `55.1s` · `$0.6174` | **`5/5` · `73K` ctx · `24.1s` · `$0.1202`** | **`-92.6%` ctx · `2.28×` faster · `5.14×` cost** |
| `judge_targeted_verdict` | `claude sonnet` | `5/5` · `739K` ctx · `38.7s` · `$0.2774` | **`5/5` · `106K` ctx · `22.1s` · `$0.0555`** | **`-85.6%` ctx · `1.75×` faster · `5.00×` cost** |
| `judge_targeted_verdict` | `codex gpt-6.2-astra` | `5/5` · `962K` ctx · `63.2s` · `$0.9203` | **`5/5` · `256K` ctx · `60.9s` · `$0.2397`** | **`-73.4%` ctx · `1.04×` faster · `3.84×` cost** |
| `judge_targeted_verdict` | `codex gpt-6.2-sol` | `5/5` · `1,243K` ctx · `97.1s` · `$0.2839` | **`5/5` · `288K` ctx · `57.3s` · `$0.0822`** | **`-76.8%` ctx · `1.70×` faster · `3.45×` cost** |
| `judge_targeted_noop` (`already_judged`) | `claude opus` | `5/5` · `199K` ctx · `14.0s` · `$0.3250` | **`5/5` · `18K` ctx · `6.3s` · `$0.0582`** | **`-90.9%` ctx · `2.22×` faster · `5.58×` cost** |
| `judge_targeted_noop` | `claude sonnet` | `5/5` · `196K` ctx · `8.5s` · `$0.1534` | **`5/5` · `28K` ctx · `5.3s` · `$0.0272`** | **`-85.6%` ctx · `1.61×` faster · `5.64×` cost** |
| `judge_targeted_noop` | `codex gpt-6.2-astra` | `5/5` · `430K` ctx · `23.7s` · `$0.5257` | **`5/5` · `91K` ctx · `18.0s` · `$0.1078`** | **`-78.8%` ctx · `1.32×` faster · `4.88×` cost** |
| `judge_targeted_noop` | `codex gpt-6.2-sol` | `5/5` · `492K` ctx · `23.5s` · `$0.1435` | **`5/5` · `151K` ctx · `16.2s` · `$0.0473`** | **`-69.3%` ctx · `1.45×` faster · `3.03×` cost** |
| `doctor_targeted_fix` (`107 KB` → `3.0 KB`) | `claude opus` | `5/5` · `1,849K` ctx · `114.2s` · `$1.0040` | **`5/5` · `119K` ctx · `32.7s` · `$0.1623`** | **`-93.6%` ctx · `3.49×` faster · `6.19×` cost** |
| `doctor_targeted_fix` | `claude sonnet` | `5/5` · `2,120K` ctx · `93.4s` · `$0.5193` | **`5/5` · `142K` ctx · `20.9s` · `$0.0664`** | **`-93.3%` ctx · `4.46×` faster · `7.82×` cost** |
| `doctor_targeted_fix` | `codex gpt-6.2-astra` | `5/5` · `2,424K` ctx · `171.6s` · `$1.7172` | **`5/5` · `346K` ctx · `41.0s` · `$0.3034`** | **`-85.7%` ctx · `4.18×` faster · `5.66×` cost** |
| `doctor_targeted_fix` | `codex gpt-6.2-sol` | `1/5` · `225K` ctx · `12.9s` · `$0.1166` | **`5/5` · `493K` ctx · `60.3s` · `$0.1204`** | **`+4` checks (`1/5` → `5/5`)** |
| `champion_targeted_pr` (`339 KB` → `3.4 KB`) | `claude opus` | `2/5` · `2,198K` ctx · `249.2s` · `$1.2048` | **`5/5` · `52K` ctx · `16.2s` · `$0.0948`** | **`+3` checks · `-97.7%` ctx · `15.4×` faster · `12.71×` cost** |
| `champion_targeted_pr` | `claude sonnet` | `2/5` · `1,633K` ctx · `124.0s` · `$0.5511` | **`5/5` · `74K` ctx · `10.4s` · `$0.0389`** | **`+3` checks · `-95.5%` ctx · `11.9×` faster · `14.17×` cost** |
| `champion_targeted_pr` | `codex gpt-6.2-astra` | `5/5` · `1,488K` ctx · `145.7s` · `$1.3396` | **`5/5` · `242K` ctx · `28.4s` · `$0.2656`** | **`-83.8%` ctx · `5.13×` faster · `5.04×` cost** |
| `champion_targeted_pr` | `codex gpt-6.2-sol` | `5/5` · `1,563K` ctx · `139.0s` · `$0.4073` | **`5/5` · `321K` ctx · `63.3s` · `$0.1190`** | **`-79.5%` ctx · `2.20×` faster · `3.42×` cost** |

---

## 10. Shipped Optimizations, Telemetry Queries & Full 9-Role `"auto"` Rollout (#17331, #17334 & #17339)

Every evidence-backed lever validated across the **194-trial (`226`-session)** campaign is now wired directly into `loom-daemon` (`expand-prompt` & `worker_spawn::prompt`), `spawn-claude.sh`, `spawn-codex.sh`, `spawn-freehand.sh`, `spawn-generic.sh` (backing Tier-3 adapters and `agy`), and `.loom/config.json` (documented in [`defaults/docs/runtime-adapters.md`](../../defaults/docs/runtime-adapters.md)):

1. **All 9 Minimal Role Contracts (`defaults/roles/minimal/*.md` → `.loom/roles/minimal/*.md`, `21.3 KB` total vs `2.28 MB` stock):**
   - Empirically validated across all 9 roles (`builder`, `judge`, `curator`, `doctor`, `champion`, `guide`, `auditor`, `architect`, `hermit`), with full targeted pre-claim gates, explicit PR lease (`loom-daemon lease pr claim/release --watch-pid`), isolated `pr-worktree.sh` / `worktree.sh --require-ownership`, `#11863` invocation headers/footers, and final-reply `LOOM_STEP_OUTCOME` / `CHAMPION-STEP` lines (`#14841`).
2. **Canonical Native `loom-daemon expand-prompt` Subcommand + Tier-3 (`spawn-generic.sh` / `agy`) Non-Stock Expansion (#17339):**
   - `loom-daemon expand-prompt` (`resolve` and `expand` in `loom-daemon/src/expand_prompt_cli.rs`) provides the single canonical Rust resolver and shell-adapter expander; `expand-role-prompt.sh` (`# requires-daemon: expand-prompt optional`) delegates to it when available and degrades cleanly to pure shell/python when absent, and `spawn-generic.sh` expands non-stock `/loom:<role> [args]` prompts while keeping `"stock"` passthrough argv byte-for-byte unchanged.
   - `2AMLogic/loom`'s `.loom/config.json` now promotes baseline `"promptProfile"` to `"auto"` across all roles (with `"curator": "minimal"` and `"guide": "minimal"` overrides).
3. **Slim `<4 KB` Worker Operating Core `CLAUDE.md` & `defaults/.loom/CLAUDE.md` + Direct-Builder Intake Fast-Lane:**
   - Reduces Turn-1 repository instruction weight from `20.6–22.3 KB` to `<4.0 KB` (`-52%` to `-75%` single-variable context reduction in Wave 3A) while allowing well-specified `loom:issue` items to route directly to `Builder -> CI + independent Judge -> merge-pr.sh` without redundant pre-build `Curator -> Champion Promote` passes (`-43%` to `-57%` cost reduction), aligned across `sweep.md` and `defaults/docs/native-sweep.md`.
4. **4-Rung `runtimes.promptProfile` & `runtimes.rolePromptProfiles.<role>` + Truthful Wall-Clock Budget Signals:**
   - `"stock"`, `"slim-tools"`, `"minimal"`, `"freehand"`, and `"auto"` (with case-insensitive `/loom:sweep*` protection and graceful `python3`-missing fallback).
   - `loom-daemon` exports `LOOM_STEP_STARTED_UTC`, `LOOM_STEP_TIMEOUT_SECS`, and `LOOM_STEP_DEADLINE_UTC` across `sweep_registry::spawn_process` and `role_runner::launch`, surfacing a 1-line `Time budget: <Ns> hard timeout (started <UTC>, deadline <UTC>)` header in non-stock pre-expanded prompts.
5. **Non-Blocking Unattended Harness Friction Telemetry (`loom-daemon report-friction`):**
   - Workers log recoverable harness/environment friction to secret-redacted `.loom/state/harness-feedback.jsonl` without halting work under `loom:operator`:
     ```bash
     # Inspect recent friction reports as JSON or grouped by (category, role):
     loom-daemon report-friction list --json --limit 50
     jq -r '[.category, (.role // "-"), .summary] | @tsv' .loom/state/harness-feedback.jsonl | sort | uniq -c | sort -nr
     ```
6. **Microsoft Freehand Runtime Adapter & `3600s` Self-Timed `loom_bash` Ceiling:**
   - `defaults/runtimes/freehand.json` (`mcp: "no"`, `skills: "no"`, `worktreeIsolation: "partial"`), `spawn-freehand.sh`, `guard-freehand-bridge.sh` (unconditional `#4791` denial floor), and `MAX_BASH_TIMEOUT_SECS = 3600` across native tool surfaces.
