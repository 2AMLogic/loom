# roleDraw: escalating on named outcome reasons (#14235)

**Status**: decided, **no-go**. Design only; no code or config change.
**Question**: should a `roleDraw` attempt table carry an optional condition
naming the outcome reasons that advance the attempt, so that "try the cheap
runtime, escalate on a named failure" can be expressed?
**Read against**: `origin/main` @ `d759acccb` (2026-12-25). Statements about
behaviour come from reading the cited files; none was run.

## Verdict

**No-go.** Do not add the condition, and do not build the step failure feed for
it.

- The two reasons with the clearest gap, rate limits and provider exhaustion,
  are already handled by mechanisms that act on the provider's own state. An
  attempt number does not know when a key resets.
- The two that might have justified it, a length cap and a plain non-zero exit,
  are not outcome reasons. Both are normally recorded as `unclassified`, so a
  condition on reason names could not select either.
- The snapshot is observational and does not separate a runtime change from
  elapsed time or from which runtime had failed.

## Current behaviour

- **Attempts.** A role tick's attempt is one plus the consecutive failed or
  blocked launched ticks of that role in that workspace, whatever the cause
  ([`role-draw.md`](../../defaults/docs/role-draw.md), "Attempts"). The count is
  in daemon memory
  ([`attempts.rs`](../../loom-daemon/src/runtime_preference/role_draw/attempts.rs)).
- **Stage steps.** No step outcome feeds that count. A step reads it, though:
  [`runtime_preflight.rs`](../../loom-daemon/src/role_runner/runtime_preflight.rs)
  resolves steps with `role_tick: true`, so a step of a role that also runs
  ticks (Champion `--non-item`) can draw past attempt 1. The docs say a step
  always draws attempt 1; #17838 tracks the difference.
- **Runtime changes without escalation.** The draw seed includes the minute
  (`role-draw.md`, "Reproducibility and telemetry"), and the walk passes over a
  tap with no usable credential (same file, "Resolution"). Either can change the
  runtime between two steps.

## Evidence

The snapshot is
[this comment on #14235](https://github.com/2AMLogic/loom/issues/14235#issuecomment-8069085978):
8 days to 2026-12-25. Share of next steps that reached a verdict:

| Role | Previous step ended | Runtime changed | Runtime unchanged |
|---|---|---|---|
| Builder | rate-limited | 276/290 (95%) | 36/2,700 (1%) |
| Builder | provider-exhausted | 55/59 (93%) | 153/447 (34%) |
| Builder | length-capped | 17/17 (100%) | 37/232 (16%) |
| Builder | exit-1 | 21/26 (81%) | 165/292 (57%) |
| Judge | exit-1 | 138/150 (92%) | 51/92 (55%) |
| Judge | ci_pending | 57/80 (71%) | 153/218 (70%) |

Role ticks by attempt:

| Attempt | Succeeded | Failed | Success |
|---|---|---|---|
| 2 | 502 | 79 | 86% |
| 3 | 28 | 45 | 38% |

Percentages are computed from the snapshot's counts.

### Limits

- It is a summary. The queries and raw tables are not attached.
- It uses the runtime in place of the draw pick, and the failure class where the
  step reason was empty.
- It is observational: a runtime change was not assigned at random.
- **Elapsed time is a confounder.** A step that ran on another runtime may also
  have run later, after a quota reset or an outage ended.
- It does not say which runtime the previous step ran on. "Changed" and
  "unchanged" may hold different mixes of failing runtimes, and a move off a
  weak runtime would look like a benefit of changing as such.
- The role-tick figures have no outcome reason and no same-runtime comparison.
  They do not show that a different table caused a success, and only ticks that
  had already failed twice reach attempt 3.
- [#16601](../../loom-daemon/src/step_dispatch/rate_limit_retry.rs) merged on
  2026-12-22, so it can affect only about the last three days of the window.

## What #16601 and #16802 already cover

**Rate limits (#16601,
[`rate_limit_retry.rs`](../../loom-daemon/src/step_dispatch/rate_limit_retry.rs)).**
A rate-limited step waits out the key's cooldown and relaunches on the same
runtime, on the same host, where its worktree is. After
`SAME_RUNTIME_RELAUNCHES` (3) rate-limited relaunches it moves to the next
eligible runtime. This is already escalation on a named reason, with a wait that
a table cannot express. "Changed" and "unchanged" rate-limit rows are therefore
not comparable groups: a step held on this retry changes runtime only after
repeated refusals, or through the #16802 pin below.

**GLM to Codex (#16802,
[`glm_escalation.rs`](../../loom-daemon/src/step_dispatch/glm_escalation.rs)).**
After two failed Builder attempts on the OpenCode route, the issue's next
Builder draw is pinned to Codex. Every `failed` reason counts, as do
`rate_limited` and `provider_exhausted`, so it covers length caps and exits on
that route. The pin outranks a pending #16601 relaunch
([`step_spawn.rs`](../../loom-daemon/src/sweep_registry/step_spawn.rs)). The
streak is daemon-written and survives a restart. It covers neither Judge nor
Builder runs on other runtimes.

## Per reason

The snapshot's labels are `loom.failure_class` values from the step's span
([`span.rs`](../../loom-daemon/src/sweep_registry/step_spawn/span.rs)) or
ledger reasons
([`outcome_ledger.rs`](../../loom-daemon/src/step_dispatch/outcome_ledger.rs)).
A condition evaluated by the daemon would see the ledger reason.

| Snapshot label | Ledger reason | Decision | Why |
|---|---|---|---|
| `rate-limited` | `rate_limited` | **Do not escalate** (by table) | #16601 waits, retries, then changes runtime; #16802 moves a GLM Builder sooner. The 1% same-runtime figure does not measure #16601, which was on `main` for at most the last three days of the window. |
| `provider-exhausted` | `provider_exhausted` | **Do not escalate** (by table) | The seat is marked to its reset and the walk passes over a runtime with nothing usable. Another seat on the same runtime can serve (34% did). #16802 covers repeats on GLM. |
| `no-outcome-line-length-capped` | `unclassified` | **Insufficient evidence** | 17 changed cases, some possibly #16802's own pin. Only OpenCode runs are classed this way ([`capture.rs`](../../loom-daemon/src/sweep_registry/step_spawn/capture.rs)), where #16802 already acts at the second failure. Nothing shows acting at the first would be better. |
| `exit-1` (Builder) | normally `unclassified` | **Insufficient evidence** | 26 changed cases, and an exit status does not name a cause. |
| `exit-1` (Judge) | normally `unclassified` | **Insufficient evidence** | The largest gap not already covered (92% against 55%), but still an exit status over mixed causes, with the time and runtime-mix confounders above. |
| `ci_pending` | `ci_pending` | **Do not escalate** | 71% against 70%. It is a wait for CI, not a failure of the runtime, and the ledger does not count it as a run. |
| role ticks (no reason) | none | **Insufficient evidence** | Tick semantics stay as they are: any failed or blocked launched tick advances. Changing them is out of scope. |

## Why not build it anyway

The condition is inert for stage steps until a step failure feed exists. That
means a durable per-item count, reset rules and a config grammar. Even then, the
count in
[`outcome_ledger.rs`](../../loom-daemon/src/step_dispatch/outcome_ledger.rs) is
per host and not broadcast, so a retry drawn on another host would not see it.
No row above names a reason that both has support and is not already handled.

## What would reopen this

A new issue would need all of:

1. The same comparison over a window wholly after #16601 reached the fleet, with
   the queries attached, split by the previous step's runtime and the time
   between steps.
2. For exit failures, a split by `loom.step.failure_category`
   ([`telemetry-schema.md`](../../defaults/docs/telemetry-schema.md)) showing one
   cause that changing runtime helps.
3. A daemon-written ledger reason for that cause, as `memory_ceiling` is today.

If a cause then qualifies, the smaller change is probably a rule shaped like
#16802: a streak the daemon writes to the step ledger, persisted with the pair
and reset by a verdict or new inputs.
