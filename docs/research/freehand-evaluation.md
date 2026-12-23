# Evaluating Freehand for Loom: harness presets, role prompts and a `freehand` runtime

**Type**: Research / evaluation
**Status**: Complete (documentation only; no runtime, role, hook or config change)
**Source issue**: [#17275](https://github.com/2AMLogic/loom/issues/17275)
**Subject**: *Freehand: The Bitter Lesson Comes to Agent Harnesses*, Zeng et al., 2026-12-01,
[arXiv:2612.02442v1](https://arxiv.org/html/2612.02442v1). Code at `microsoft/FreeHand` (not cloned, not run).
**Paper version**: `v1`, retrieved 2026-12-07 from the HTML rendering. A later version may renumber
tables; every citation below is to `v1`.
**Review date**: 2026-12-07. Loom facts are read from this repository at `acf7a5c44` (`origin/main`
when the branch was cut). Fleet-policy facts are from the model policy of the fleet's configuration
repository, [`2AMLogic/2am/docs/llm-policy.md`](https://github.com/2AMLogic/2am/blob/main/docs/llm-policy.md),
read the same day through `gh api`; "rule N" below refers to its numbered rules. Script paths are the
tracked `defaults/scripts/` sources, which install as `.loom/scripts/`.

How each claim was established: **paper** claims carry the section or table they come from; **read**
means the cited file's text was read at `acf7a5c44`; **inferred** marks a conclusion drawn from what
was read and not tested. The issue body's figures were treated as unverified and re-derived; where
they differ from the paper, the difference is listed in "Corrections to the issue's summary". This
follows the shape of [`flywheel-evaluation.md`](flywheel-evaluation.md).

## TL;DR

**Verdict: defer the `freehand` runtime. Do not pilot it now.** Three reasons, grounded in Loom's
own configuration and fleet policy:

1. **The paper's cost result cannot reach this fleet.** Freehand's 49% saving is measured at API list
   prices (paper Appendix C). Loom's Claude and Codex draws run on subscriptions, and the model policy
   forbids metered per-token Claude API calls (rule 2). A Freehand loop is itself the API client, so
   on Claude it needs the key the policy withholds. The one metered route the fleet did run, the
   Gemini pilot, ended on 2026-12-06 over spend (rule 6, "Outcome").
2. **The accuracy result points the wrong way for part of the fleet.** The paper's own reversal:
   first-party harnesses beat Freehand by 5.1 to 6.7 pp on three lower-tier models (Table 7), and
   Claude Sonnet 5.5 is one of the losing rows, at p = 0.023 (Table 12). The model policy picks Sonnet
   or Opus per use case (rule 3), so a single runtime would, on the paper's numbers, hurt the Sonnet
   draw while the Opus gain is itself not significant (+7.0 pp, p = 0.060, Table 11).
3. **It would be a new model-calling surface, not another adapter.** Every Loom runtime launches a
   vendor CLI (`defaults/runtimes/*.json`, `defaults/scripts/spawn-<runtime>.sh`). Freehand is the loop.
   Loom would take on provider clients, retries, prompt caching and usage journaling, and a
   model-authored `transcript.json` would sit under an evidence model that reads usage and outcomes
   from records the model does not write.

**Take the cheap transfers instead.** The paper's controlled ablation attributes the accuracy loss to
restoring prescribed workflow and tool rules (Section 5.2). For Loom that is #17278, already open,
plus one lever the paper shows and Loom hard-codes: the 600 s ceiling on the guarded `loom_bash` tool
(`loom-daemon/src/native_tools/mcp.rs:92`). Both are listed as follow-ups below. Neither needs a
`freehand` runtime.

**The issue's Gemini hypothesis is already answered on the fleet side.** The pilot record states
"Gemini showed no quality advantage" (rule 6, "Outcome"), and the `agy` comparison it proposed was
never run: #16159 was closed not planned on 2026-12-07.

## Scope and method

- The Curator rescoped the issue to this write-up. The `agy` adapter (#17277, #17276) and the prompt
  diet (#17278) are open and `loom:building` as of 2026-12-07; they are referenced, not redone.
- The paper was read in full, including Appendices A to H. Freehand was not installed or run, and no
  number was recomputed from trajectories. Every figure is the paper's own claim at the cited location.
- **Not done**: any Loom-side measurement. Nothing here says a lean Loom prompt or a longer tool
  timeout does anything on Loom's own work. Those are the follow-ups.
- Expected diff: this one file. Follow-ups are listed as titles, not filed.

## 1. What the paper claims

### 1.1 The three axes (paper Section 2, Table 1)

The authors audited eight harnesses (Codex, Gemini CLI, Claude Code, DeepSeek Harness, OpenCode, Pi,
GitHub Copilot CLI, Aider) and group what they fix before a task into three axes.

| Axis | What mainstream harnesses fix | Audited figures |
|---|---|---|
| A1 behavioural guidance | system prompts that prescribe a workflow; mid-run reminders | Gemini CLI: a ~3.9K-word prompt with a Research → Strategy → Execution lifecycle. Codex ~3.3K-word, OpenCode ~1.5K-word (Section 2, A1). Claude Code injects 38 to 199 runtime reminders per task across benchmarks (Section 5.3). |
| A2 action and observation interfaces | wrapped tools; fixed command timeouts | OpenCode 10 tools, ~5.2K-token static prefix; Codex 23, ~15.1K; DeepSeek Harness 34, ~6.5K; Pi 4, ~1.2K (Table 1). A 30 s cutoff turned one Terminal-Bench 4 wait into 334 polling calls (Section 1; Section 5.4, case 2). |
| A3 context management | append-only history; threshold compaction | Codex summarises at 90% of the context window; DeepSeek Harness at 80% pressure; Claude Code near the window limit (Table 1; Section 2, A3). |

### 1.2 What Freehand is (paper Section 3; Appendix B)

- A ~200-word prompt that describes the loop and prescribes no workflow (Appendix B.1, verbatim).
- One tool, `bash(command, timeout_s?)`, run through `bash -lc`. Default timeout 120 s; the model may
  set 1 to 86,400 s. A reply without a tool call ends the task (Appendix B.2).
- The conversation is rewritten after each turn to `transcript.json` under `$FREEHAND_SESSION`
  (default `/freehand`) in the provider's native message format. If the model edits the file, the
  edited array is what is sent next (Appendix B.3).
- A one-line footer after each turn: turn number, context size, cumulative tokens in (cached) and
  out, cost, elapsed minutes (Appendix B.3).
- Permissions, sandboxing and total budgets stay with the environment (Impact Statement).

### 1.3 Results, with the per-setting tests the headline omits

Setup: GPT-6-astra and Claude Opus 5.5 on five benchmarks, plus Gemini 4 Carbon on Terminal-Bench 4.
That is 11 settings, all at high reasoning effort, 191 rounds (Section 4.1; Appendix C).

| Claim | Headline | Per-setting tests |
|---|---|---|
| Accuracy vs first-party harnesses | +5.1 pp, 95% CI [+3.3, +7.0], p < 0.001 over 11 settings (Table 9) | Counted from Table 11: 9 of the 42 score comparisons, and 3 of the 11 first-party ones, are significant after the 42-test Holm correction. On Terminal-Bench 4 (N = 63) none is: Opus +7.0 pp, p = 0.060, Holm 1.00; Gemini Carbon +7.6 pp, p = 0.047, Holm 0.856; Astra +2.5 pp, p = 0.414. The paper calls 2 to 6 pp leads on the two small suites "underpowered individually" (Appendix G, Summary 3). |
| Cost vs first-party harnesses | −49.2%, CI [41.5%, 54.9%], p < 0.001 (Table 9) | Holds nearly everywhere: 41 of 42 comparisons survive Holm under the Wilcoxon test, all 11 first-party ones at p < 0.0001 (Appendix G, Summary 2). Some baseline usage records were incomplete lower bounds, Gemini CLI on Terminal-Bench 4 among them, which makes the saving conservative (Appendix G.1). |
| Runtime vs first-party harnesses | "runs fastest on average" (Abstract) | The aggregate normalised difference is −1.2 min, p = 0.380: not significant (Table 9). The lockstep rerun, in which each other harness takes 17 to 62% longer, covers 44 common tasks and 440 trials (Appendix H.2, Table 14), and Freehand is not fastest in every cell: on Terminal-Bench 4, Codex takes 0.73× its time (Table 15). |
| Input tokens vs first-party harnesses | −44% to −91% across the 11 settings (Section 5.1; Table 5) | Same records as the cost rows. |

**Gemini 4 Carbon on Terminal-Bench 4.** Freehand 57.1 ± 4.0 at $8.76 with 3.89M input tokens; Gemini
CLI 49.5 ± 4.0 at $13.72 with 6.94M (Table 2; Table 5). The cost ratio is 0.64, p < 0.001; the score
difference is the Holm 0.856 row above; runtime does not differ, +0.7 min, p = 0.905 (Table 11).

**OpenCode on Claude Opus 5.5.** OpenCode scores 48.9 ± 7.2 on Terminal-Bench 4 against Claude Code's
54.9 ± 2.7; 39.5 against 54.3 on TB-Science; 70.9 against 74.9 on OSWorld 2.1 (Table 2; Table 5).
Freehand beats OpenCode on the first two by +13.0 pp (Holm 0.047) and +15.7 pp (Holm 0.010) (Table 11).
Pi outscores OpenCode on four of the five Opus benchmarks, counted from Table 2; the exception is
Agents' Last Exam, 62.1 against 63.7. Section 5.4 case 1 attributes OpenCode's deficit to its `read`
tool loading a whole 78-page filing into context. That is a single run; the paper says so of Figure 7.

### 1.4 Where the gain comes from (paper Section 5.2; Table 6; Table 12)

Every arm modifies Freehand's own loop, on GPT-6-astra only.

| Arm | Terminal-Bench 4, 5 rounds | Agents' Last Exam, 3 rounds |
|---|---|---|
| Freehand | 57.1 ± 3.0, $3.12 | 67.5 ± 0.4, $1.92 |
| without self-management (90% auto-compaction) | 56.8 ± 2.1, $3.35. Δ −0.3 pp, p = 1.00; cost ratio 1.07, p = 0.058 | 67.7 ± 1.0, $2.28. Δ +0.3 pp, p = 0.820; cost ratio 1.19, p < 0.001 |
| plus Codex prompt and tools | 54.6 ± 2.9, $4.78. Δ −2.5 pp, CI [−8.9, +3.5], p = 0.428; cost ratio 1.54, p < 0.001 | 63.7 ± 1.0, $3.23. Δ −3.8 pp, CI [−7.6, −0.5], p = 0.016; cost ratio 1.68, p < 0.001 |

Read the arms with care. Restoring Codex's prompt and tools costs accuracy significantly on Agents'
Last Exam only, and cost significantly on both. Removing self-management leaves accuracy inside the
±3 pp equivalence margin on Agents' Last Exam only (90% CI [−2.0, +2.6]); on Terminal-Bench 4 the
interval is [−5.1, +4.4], too wide to call it equal (Table 12). Context editing is used on 0.2% of
AutomationBench tasks and 58.6% to 64.3% of TB-Science tasks (Table 8), so the A3 lever matters on
long tasks only.

mini-swe-agent, bash-only but with a six-step template and a 30 s timeout, scores 53.7 ± 5.5 against
Freehand's 57.1 ± 3.0: +3.5 pp, CI [−3.5, +10.5], p = 0.312; cost ratio 0.74, p = 0.025 (Table 6;
Table 11).

### 1.5 The crutch-to-cage reversal (paper Section 5.2; Table 7; Table 11; Table 13)

Terminal-Bench 4, 63 tasks, 5 rounds per arm.

| Model | First-party harness | Freehand | Freehand minus first-party |
|---|---|---|---|
| GPT-6 Sol | Codex 34.9 ± 1.9 | 29.2 ± 5.2 | −5.7 pp, CI [−13.0, +1.3], p = 0.057 (Table 12) |
| Claude Sonnet 5.5 | Claude Code 41.6 ± 6.3 | 34.9 ± 3.2 | −6.7 pp, CI [−13.7, +0.3], p = 0.023 (Table 12) |
| DeepSeek V4.1 Flash | DeepSeek Harness 28.9 ± 7.3 | 23.8 ± 6.3 | no test row in Table 12 |
| GPT-6-astra | Codex 54.6 ± 1.8 | 57.1 ± 3.0 | +2.5 pp, p = 0.414 (Table 11) |
| Claude Opus 5.5 | Claude Code 54.9 ± 2.7 | 61.9 ± 1.6 | +7.0 pp, p = 0.060 (Table 11) |
| Gemini 4 Carbon | Gemini CLI 49.5 ± 4.0 | 57.1 ± 4.0 | +7.6 pp, p = 0.047 (Table 11) |

The difference-in-differences test confirms the reversal for the Claude family (+13.7 pp, CI
[+4.1, +23.5], p < 0.001) and pooled across families (+11.0 pp, CI [+3.7, +18.6], p < 0.001). The
GPT-6 family alone is borderline: +8.3 pp, CI [−1.6, +18.1], p = 0.052 (Table 13).

### Corrections to the issue's summary

| The issue body says | The paper says |
|---|---|
| "17–62% faster in lockstep reruns" | Each other harness takes 17 to 62% *longer* (Abstract; Appendix H.2), on 44 common tasks. Same direction, not the same quantity, and the aggregate runtime test is not significant (Table 9). |
| self-management cuts cost "by an extra 7–19% (−41% to −64% input tokens on multi-hour tasks)" | Removing it raises cost 7% (Terminal-Bench 4) and 19% (Agents' Last Exam); on Terminal-Bench 4 that is p = 0.058. Removing it raises input tokens 41% and 56%; the −64% figure is one Opus TB-Science total, 24.54M to 8.92M (Section 5.1; Section 5.2). |
| "30s/120s cutoffs … at 12–15× cost" | 12× is mini-swe-agent's five-round mean on one task, ctr-optimization, $45.99 against $3.92; 15× is Codex's on the same task, $58.68 (Section 5.4, case 2). Single-task case studies. |
| "Freehand itself is a ~300-line loop" | **Not verified.** The paper gives no line count. |
| Freehand "talks directly to … Gemini GenerateContent APIs" | **Partly verified.** Appendix B names OpenAI Responses, Anthropic and Chat Completions message formats and no Gemini-specific endpoint. |
| first-party harnesses "beat Freehand by +5.1 to +6.7 pp" | Correct as a range (Figure 5). Per model the tests are weaker: Sol p = 0.057, Sonnet p = 0.023 (Table 12); the GPT-6-family reversal is p = 0.052 (Table 13). |
| "Frontier Dominance Across All 11 … (p < 0.001)" | True of the aggregate (Table 9). Not true per setting on the two small suites (Table 11). |
| role prompts `judge.md` ~151 KB, `doctor.md` ~108 KB, `curator.md` ~107 KB | Matches at `acf7a5c44`: 150,065, 106,936 and 106,545 bytes (`defaults/roles/`, symlink targets measured with `stat -L`). |

## 2. The three axes against what Loom enforces outside the prompt

Read at `acf7a5c44`.

| Axis | What Loom already enforces outside the prompt | What is still decided for the model, and where |
|---|---|---|
| A1 behavioural guidance | Much of the coordination contract is machine-checked. `loom-daemon forge check-claim` refuses a claim with a token (`CLOSED`, `TRACKER`, `OPEN_PR`, `BUILDING`, `LEASE_ALREADY_HELD`, `BRANCH_EXISTS`, …). `create-pr.sh` refuses a `HEAD` without a pre-flight receipt (`defaults/scripts/create-pr.sh:427`). `post-verdict.sh` re-reads CI before an approval is posted (`defaults/scripts/post-verdict.sh:564`). `defaults/scripts/sweep-lease-fence.sh` `check` fences the lease before a push. | The role prompts. `defaults/roles/builder.md` is 51,084 bytes, `judge.md` 150,065, `doctor.md` 106,936, `curator.md` 106,545. `builder.md` with `CLAUDE.md` and `AGENTS.md` is 73,751 bytes; adding the three sub-docs a Builder reads on the way to a PR (`builder-pr.md`, `builder-worktree.md`, `builder-complexity.md`) brings it to 178,381, before any tool schema or transcript. The paper's audited Claude Code prefix is ~8.5K tokens (Table 1). Bytes and tokens are not comparable directly; the ratio is large on any conversion. |
| A2 action interfaces and timeouts | For OpenCode and Pi, Loom-managed launches disable the harness's own tools and expose four guarded tools, `loom_read`, `loom_write`, `loom_edit` and `loom_bash`, served by `loom-daemon runtime-tool` behind the worktree, destructive-command and workflow policies. Kimi has the same binding but no live guarded canary ([`guardrail-parity-native.md`](../../defaults/docs/guardrail-parity-native.md); [`defaults/runtimes/opencode.json`](../../defaults/runtimes/opencode.json), [`pi.json`](../../defaults/runtimes/pi.json), [`kimi.json`](../../defaults/runtimes/kimi.json)). Claude sessions get `PreToolUse` guard hooks ([`guard-hooks.md`](../../defaults/docs/guard-hooks.md)). | The timeout. The guarded `loom_bash` schema caps `timeout` at 600 s ([`loom-daemon/src/native_tools/mcp.rs`](../../loom-daemon/src/native_tools/mcp.rs), line 92). `defaults/roles/builder.md` lines 100 to 131 prescribe the workaround: background the job and poll every 30 s for up to 1,800 s. `defaults/roles/judge.md:295` tells the Judge that a long build needs one long wait such as `forge wait-checks --timeout 1800`, "never a loop of 20 s polls", while `post-verdict.sh` runs its own bounded 20 s wait. The paper's lever, the model setting the wait, is here a fixed ceiling plus prompt text. |
| A3 context management | Nothing. Loom manages no model context; each harness's own compactor applies. What Loom externalises is orchestrator state, not model memory: the forge labels, and the runtime checkpoint `.loom/sweep-checkpoint/issue-<N>.json` that `defaults/scripts/sweep-checkpoint.sh` writes, which lets a step be re-dispatched fresh. Usage is read from transcripts and run records after the fact ([`native-runtime-usage-attribution.md`](../../defaults/docs/native-runtime-usage-attribution.md)). | Everything, by default. There is no model-facing meter; usage attribution feeds the fleet feed, not the session. |

The other half of the paper's thesis, boundaries enforced by the environment, is where Loom already
stands, with one qualification:

- **Container level, opt-in.** A seat runs a private clone on a named volume with a read-only rootfs,
  all capabilities dropped, no-new-privileges and a private `/tmp`. The only bind mounts are the
  account's `CODEX_HOME` (read-write) and an optional `gh` configuration directory (read-only)
  ([`docker/worker/MOUNT-CONTRACT.md`](../../docker/worker/MOUNT-CONTRACT.md)). Containment is
  verified per launch and turned into runtime-admission evidence
  ([`loom-daemon/src/tokens_pool/private_workspace/containment.rs`](../../loom-daemon/src/tokens_pool/private_workspace/containment.rs);
  [`private-session-dispatch.md`](../../defaults/docs/private-session-dispatch.md);
  [ADR-0017](../adr/0017-session-container-architecture.md)). Private sessions are opt-in, not the
  fleet default: `private-session-dispatch.md` opens with that and notes "no fleet default changes".
- **Hook level, by default.** Outside a seat, confinement is the `PreToolUse` guard hooks above. They
  act at the harness's own tool boundary, which is harness control in the paper's terms (its
  Appendix A, "A4"), not an environment boundary.
- **Forge access.** Reads go through the `github-read` gateway, a transparent read relay; writes never
  use it ([`loom-daemon/src/forge_gateway.rs`](../../loom-daemon/src/forge_gateway.rs)).
- **The build gate.** `loom-daemon preflight` writes a receipt and `create-pr.sh` refuses a `HEAD`
  without one ([`build-gate.md`](../../defaults/docs/build-gate.md)).

**Where Loom is already near Freehand, and where it should not follow.** On A2, the tier-2 native
runtimes already expose a four-tool surface, which is Pi's count (Table 1). What remains different
between Loom's Pi and OpenCode is each vendor's prompt and compactor; those were not compared here.
On A3, the model-authored transcript is the part Loom should not copy even in a pilot: the rule is
that the forge post-state and daemon-written records decide an outcome, not what a session says about
itself ([`targeted-role-invocation.md`](../../defaults/docs/targeted-role-invocation.md)). A runtime
whose memory the model rewrites would need its usage and outcome records written by the loop.

## 3. Recommendation: defer the `freehand` runtime

Not a pilot, and not a rejection.

**Why not pilot.**

1. **No model the paper shows winning is reachable with a bare loop today.** Freehand calls provider
   APIs directly. The model policy:
   Claude on subscriptions with "no metered per-token API" (rule 2); "No Gemini" (rule 1); OpenCode
   for z.ai, with Pi out of fleet scope (rule 5). Of the three models the paper shows winning, Opus 5.5
   is closed to a bare API loop by rule 2 and Gemini 4 Carbon by rule 1. For GPT-6-astra the policy
   has no rule either way, but the fleet's Codex draws run on a subscription (rule 6, "Outcome"), so a
   bare loop would swap a flat fee for metered use. The one third-party route policy admits, rule 5,
   names OpenCode for a model family the paper does not evaluate.
2. **The metered route was tried and priced.** The Gemini pilot's recorded outcome: $14,519 for
   2026-12-01 to 2026-12-06 17:36 UTC, Neon $9,887 and Carbon $4,632, for about 1,900 agent-hours a
   week, against about 6,700 agent-hours on flat seat fees across the Claude, Codex and Z.ai
   subscriptions. The same paragraph records "no quality advantage", with Judge and Doctor failure
   rates similar or higher (rule 6, "Outcome"). All 59 roleDraw rows dropped Gemini (.loom#815).
3. **The fleet's models sit on both sides of the reversal.** Sonnet 5.5 loses 6.7 pp without its
   first-party harness (Table 7); Opus 5.5 gains 7.0 pp, at p = 0.060 (Table 11). The model policy picks
   Sonnet or Opus per use case (rule 3), so the runtime would have to be routed per model, and the
   evidence for the helpful side is underpowered on the small suites.
4. **Cost of the build.** **Inferred** from the adapter set: eight manifests under `defaults/runtimes/`
   each launch a vendor CLI, and none owns a provider client. There is no `freehand.json` under
   `defaults/runtimes/` and no `spawn-freehand.sh` under `defaults/scripts/`. The loop would bring
   provider authentication, retries, caching, effort mapping and usage journaling into Loom. Usage
   journaling is the known gap for any bare loop: the equivalent work for the `agy` CLI is #16152,
   open and parked until the 2026-12-09 cap reset.

**Why not reject.** The finding is replicated across two model families, and the part Loom can use,
that prescribed workflow text costs accuracy on capable models, is cheap to test here. Rejection would
also have to predict that no metered frontier route is ever admitted, and that is an operator
decision.

**What would change the call.** To pilot, all three of:

1. An operator ruling admits a metered route for a frontier model and its budget: an exception to
   rule 2 for Claude, a reversal of rule 1 for Gemini, or a decision to pay metered rates for a bare
   loop on a model the fleet today reaches only through a subscription CLI.
2. Follow-up 1 below has run and the lean-prompt arm did not lose on Sonnet-class draws. It tests the
   paper's hypothesis on Loom's own role work for the price of a measurement. If the lean arm loses,
   the crutch regime holds for role work and Freehand should be rejected, not deferred.
3. A bare loop can journal usage and outcomes the daemon trusts: the work #16152 describes, done for
   the loop rather than for a CLI.

To reject outright: follow-up 1 shows no gain from leaning the prompts on any draw, or the operator
rules that no metered route will be admitted.

## Follow-up issues (titles only; not filed)

1. Measure the role-prompt diet on Loom's own cohort: paired Builder steps on current and lean
   prompts, reporting PR-opened rate, Judge first-pass approval and tokens per step, split by model.
   This is the paper's Section 5.2 method. Run it once #17278's split lands and before a fleet-wide
   rollout; the Sonnet row of Table 7 is the risk it checks.
2. Guarded `loom_bash` timeout: count block-poll turns per Builder step, then raise or self-time the
   600 s ceiling in `loom-daemon/src/native_tools/mcp.rs`. Measure first: the paper's polling
   evidence is from 30 s and 120 s cutoffs, and Loom's ceiling is 600 s.

Not recommended: the `agy`-versus-`opencode` Gemini comparison the issue proposes. Its runtime work
is #17277's, and it has no model to run on while rule 1 stands. It should be reopened only with the
pilot, if the pilot returns.

## What was not verified

- Freehand was not run, cloned or read. Every behavioural claim is the paper's. The paper is an arXiv
  `v1` preprint; its peer-review status and the licence of `microsoft/FreeHand` were not checked.
- The issue's "~300-line loop" and "Gemini GenerateContent" claims (see the corrections table).
- That a `SKILL.md` size cap affects Antigravity's preload, the issue's "24 KB": no such figure is in
  this repository at `acf7a5c44`, and #17278's 22,000-byte cap is not evaluated here.
- Token counts for Loom's role prompts. Only bytes were measured; the comparison with the paper's
  token prefixes is by ratio only.
- How often Builder steps hit the 600 s ceiling and what the polling costs. Not measured; follow-up 2
  exists for that.
- Whether Loom's Pi and OpenCode adapters differ in outcome. Same guarded tool surface, different
  vendor prompt and compactor; not compared.
- Whether the four `loom_*` tools change what the paper measured for OpenCode and Pi, whose own tool
  suites Loom's adapters disable. The paper did not test that configuration.
