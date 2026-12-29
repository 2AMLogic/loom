# Fleet Captain Dispatch: Workers Ask, the Captain Assigns (Issue #12447)

This is the Phase 0 spec for **captain-assigned dispatch**. Today every fleet host gathers every repo and draws its own items, and the forge lease decides who wins. In fleet mode a worker asks the fleet captain before it claims (Phase 1), and then for its next assignments from **one fleet queue** (Phase 2). The forge lease comment stays the **only** record of who works an item. The captain keeps a soft table that stops hosts from racing for the same items, and becomes the home for the fleet-wide signals the peer-claim channel used to carry.

**Status: Draft for operator review (2026-10-16).** Nothing here is built. The Phase 1 contract (section 5) is fixed and its issues are filed (section 13.5). Phases 2 and 3 are proposals: merging this doc is not approval to build them, and their issues are filed only after the operator reviews it. A design review (GO-WITH-CHANGES) is folded in; see the [review log](#18-review-log).

This is a repo-local design doc under `docs/design/`. It is never installed into consumer repos. The format follows [`work-finder-step-dispatch.md`](work-finder-step-dispatch.md), whose step tick this design keeps.

**Source SHA.** Citations are against `b8e70ef28` (`main`, 2026-10-16), or name a module and symbol, which do not drift. Paths without a prefix are under `loom-daemon/src/`. Paths under `defaults/` and `docs/` are written in full.

**Contents**

- [1. Fixed input: operator direction](#1-fixed-input-operator-direction)
- [2. Problem](#2-problem)
- [3. What already exists](#3-what-already-exists)
- [4. The model](#4-the-model)
- [5. Protocol](#5-protocol)
- [6. Leases, TTLs and the forge record](#6-leases-ttls-and-the-forge-record)
- [7. Scheduling policy](#7-scheduling-policy)
- [8. What the peer channel carried, and where it goes](#8-what-the-peer-channel-carried-and-where-it-goes)
- [9. Fail-open](#9-fail-open)
- [10. The fleet queue: change stream, refresh, staleness](#10-the-fleet-queue-change-stream-refresh-staleness)
- [11. Security](#11-security)
- [12. Telemetry](#12-telemetry)
- [13. Rollout, phases and follow-up issues](#13-rollout-phases-and-follow-up-issues)
- [14. Relation to #12304](#14-relation-to-12304)
- [15. Failure matrix and edge cases](#15-failure-matrix-and-edge-cases)
- [16. Scale](#16-scale)
- [17. Alternatives considered and open questions](#17-alternatives-considered-and-open-questions)
- [18. Review log](#18-review-log)

## 1. Fixed input: operator direction

Given 2026-10-16 and not reopened here.

1. **Fleet mode.** A worker's tick calls `next(host, free_capacity, constraints)`. The captain returns assignments, each with a repo, item, step, assignment id and TTL. Eligibility comes from the fleet config; the worker reports its live capacity.
2. **One fleet queue** in the captain, with a full refresh about every 10 minutes (configurable in the fleet config). Its source is #12304's mirror, not another gather. Mirror events update and invalidate entries between refreshes.
3. **Staleness is the worker's to catch.** The worker's existing per-item pre-check stays. A stale entry is refused, reported back and dropped.
4. **Forge lease comments stay authoritative.** A captain assignment is advisory, with a TTL, and is re-assigned on expiry. **Amended 2026-12-29 (operator ruling on #18047, option a):** in fleet mode the captain's record is to become the ownership record, and a claimed step is to stop creating a lease comment. The change lands in the ruled order — the readers of lease comments move to the captain's record first (§5.7 is the first), then a config switch stops the comments, so it can be turned back — and until that switch lands this item stands as written. Sections 6, 9 and 15 are reviewed with the switch: a captain restart, an unreachable captain and a `grace` refusal all rely on the forge lease today, and each needs its answer before the comments stop. **The first switch (#18065, §5.8)** does this for Curator and promotion claims only; it is off by default, and this item still holds for every other claim.
5. **Fail-open.** If the captain is unreachable or slow, the worker dispatches on its own, with forge leases still authoritative. A captain outage never stops dispatch.
6. **Auth is the tailnet**, with `whois` caller identity and no per-host credentials.
7. **Packaging.** A `loom-daemon` subcommand on the captain host, rolled by the version floor, configured from the fleet config.
8. **Telemetry** over OTLP: assignments, refusals, fallbacks, queue age and refresh cost.
9. **Keep it simple.** The only capacity cap is the host's own `maxConcurrent` (`free_slots` is `maxConcurrent` less what the host already runs), enforced by the worker: it asks only for the slots it has free. The captain applies no capacity limit; it offers the next most important eligible work (operator, 2026-10-19, #12864). No knob the design does not need.

## 2. Problem

Measured on the operator's fleet, 2026-10-16 (six dispatching hosts at the time of the claim measurement; the fleet has **eight** dispatchers counting two operator workstations, and the design is sized for that):

| Measure | Value |
|---|---|
| Step draws that ended `claim_lost` | 30–43% |
| Ticks on 0.19.1172 that stopped on `pass_limit` | most, with slots still empty |
| CPU per agent session | about 1% (sessions are I/O-bound) |
| A 16-vCPU host at 20–30 sessions | 15–25% CPU, plenty of RAM free |
| Per-host gather, concurrency 8 | about 20 s of a tick |
| A tick with many spawns | 100–140 s |

**Every host draws from the same pool, so they draw the same items.** The step draw (`step_dispatch/tick.rs`, `loom-draw/v3`) seeds per host, but the weights are the same everywhere, so the heavy items come up on every host at once.

**This baseline is a degraded state, not the steady one.** Before the draw, `sweep_registry/step_spawn/draw_claims.rs` removes every item a peer advertises on the peer-claim channel (`peer_claims.rs`). That channel has carried nothing since early October, so the 30–43% is advisory dedup switched off. Reviving it would only narrow the race again: it is eventually consistent by its own module doc. And it carried more than claims (section 8); those signals are also dark today.

**The forge budget drain is the lost claim, not discovery.** With #12304 each host reads one ETagged mirror worklist per tick at zero forge quota, so discovery is already off the forge budget. A lost race is not: a step pre-claim (`sweep_registry/step_spawn/lease.rs`, the `lease pr claim` verb) reads the lease comments, posts a lease, re-reads to confirm order (`resolve_lease_order`) and posts a yield, all on the forge owner's **writer** installation; a Builder loss also flips the label twice. On the measured fleet, losses ran at roughly 850 in three hours, about **1,500 writer calls an hour spent on races**. The budget goal is therefore **zero writer calls on a lost race**, and Phase 1 delivers it.

**The pass budget runs out before the slots fill.** A loss is free only up to `MAX_FREE_CLAIM_LOST_PER_TICK`, then it spends `MAX_PASSES_PER_TICK`. #12435 (0.19.1172) made losses cheap passes; #12448 (0.19.1173) is the further stopgap (free losses 16 → 128, passes 32 → 48). Neither stops the race.

**Hosts could run far more sessions.** At about 1% CPU per session a host is limited by how fast its tick finds work, not by compute. The queue must be able to feed about **100 concurrent sessions per host**.

## 3. What already exists

The design builds on these and must not duplicate them.

| Concern | Exists in | Note |
|---|---|---|
| The captain | `fleet_captain.rs`, `cli/fleet_captain_cmd.rs` (#8848, #8901) | A **placement gate**, not a service. `fleet.captain: "<host id>"` names one host; `resolve_gate` returns `Armed` / `Refused` / `NoCaptainDeclared`, fail-closed, exact match on `sweep_registry::host_identity`. `arm_singleton_job` records in-daemon jobs. **It listens on nothing.** No election, no failover (#8902 is an alert, not failover). |
| Hand-rolled HTTP servers | `serve.rs` + `cli/serve_cmd.rs`, `worker_spawn/egress_proxy/server.rs`, `observability/otlp/relay/server.rs` | No HTTP framework. `serve::validate_bind` defaults to loopback, needs an explicit opt-in otherwise, and refuses a wildcard bind. The relay authenticates before reading a body and caps connections. |
| The step tick | `step_dispatch/tick.rs` (#11909, #12298, #12410) | Rounds of draws, one per repo per round, gates, `StepSpawner::spawn_batch`. Stops are a closed set (`TickStop`, `loom.dispatch.stop`). |
| The draw and its weights | `step_dispatch/item_draw.rs` (#11896, #12185) | `iw = actionable × priority × age`; pool weight `w_repo × iw × S_r^(α−1) × (1 + in_flight_repo)^(−β)`; seeded, without replacement, replayable from `pick.decision` (`observability/pick_decision.rs`). Very-important cap: `work_finder/vi_cap.rs`. |
| Classification | `work_finder/step_item.rs` | Item state → step or pass. |
| Outcome ledger | `step_dispatch/outcome_ledger.rs` (#11900) | `(item, step)` → cooldown / repeat cap from the step's outcome class. Per host today. |
| Session ledger | `step_dispatch/session_ledger.rs` (#11913) | Soft host affinity: a later step on an item may resume the session that ran there. |
| Discovery | `discovery/` (#12306, #12311) | One `TickSnapshot` per tick. Mirror tier: one ETagged `GET /v1/mirror/worklist`; gateway and `gh` tiers capped at the backstop pace (`discovery/fallback.rs`). Never serves claim, lease, label or merge reads. |
| Mirror change stream | `forge_mirror/wake.rs` (#10892) | Pulls `GET /v1/changes` with a persisted per-repo cursor; each change becomes a wake prompt. |
| Gate-read invariant | ADR-0021 invariants 1–3 (the `poll_gate` module was removed, #12809) | An event is a prompt, not a truth; polling is the floor; reads that gate a decision are never held. |
| Forge call purpose | `gh_invocation/purpose.rs` (#12310) | `loom.forge.purpose` = discovery \| gate \| write on every forge call. The measure for this design. |
| Issue lease | `defaults/docs/lease-record.md`, `defaults/docs/lease-renewal.md` | `<!-- loom:lease host=… sweep=… -->`; liveness is the comment's forge `updated_at`; TTL 15 min (`claim_reconciliation::resolve_lease_ttl_minutes`), renewed about every 5 min. **Four writers**: daemon dispatch, in-session sweeps, `worktree.sh`, hand claims. |
| Step (PR-phase) lease | `sweep_registry/step_spawn/lease.rs` (#11906, #9401) | `<!-- loom:pr-lease role=… host=… sweep=… step=… -->`: pre-claim, renew while the session lives, reap at step end. |
| Claim order | `sweep_registry/guards.rs` (`resolve_lease_order`, `LEASE_ORDER_LOOKBACK_SECS = 90`), `sweep_registry/lease_episode.rs` (#6287, #8840) | Earliest forge comment id wins; a renewed lease within the TTL still counts; a loser yields before touching a worktree. |
| Per-item pre-checks | `sweep_registry/preflip_labels.rs`, `sweep_registry/landed_guard.rs`, `work_finder::landed_prefilter`, the step resolvers | The live label read, the closed-issue read (`already_closed` / `already_landed`), the landed pre-filter, the role's own head check. |
| Peer channel | `peer_claims.rs` and `peer_claims/` (`steps.rs`, `brakes.rs`, `noop_streak_tally.rs`, `fast_fail_tally.rs`), `sweep_registry/pool_hold_broadcast.rs`, `sweep_registry/heartbeat_broadcast.rs`, `SweepRegistry::readvertise_peer_claims` | Claims, step claims, merge-in-flight, brakes, tallies, heartbeat. Silent since early October. |
| Host fit | `host_affinity.rs` (#7456), `capability.rs` (#6893, #11861) | `loom:host:<id>` / `<!-- loom:requires-host=… -->`; `<!-- loom:capability=… -->`. |
| Fleet config | `fleet_store/` (`compiled.rs`, `roster.rs`, `render.rs`, `state.rs`, `floor.rs`) | `fleet.json`: one fleet-wide roster with per-repo `weight` and `fleet: true \| maintain`, `firewall` exclusion, per-host config tiers, run state, `loom_min_version`. Fails closed. No per-host repo list in the roster today. |

## 4. The model

Two things live in the captain, and both are **soft**: lost on restart, rebuilt from the workers and the mirror, never persisted.

- **The assignment table.** One row per `(repo, item)` some host is about to work or works: host, step, assignment id, state (`granted`, `claimed`, `held`), and a deadline on the captain's **monotonic clock**. It is built from the captain's own grants and from every worker's live set. It is the same table in every phase: Phase 1 fills it from `claim` calls, Phase 2 from `next`.
- **The fleet queue** (Phase 2). The classified, weighted pool of every dispatchable item, derived from the mirror. It is a cache of the forge's state, refused freely by workers whose live pre-check disagrees.

Plus the **fleet ledger**: the per-`(item, step)` outcome state the per-host outcome ledger and the peer brakes kept (section 8), so cooldowns and streaks count fleet-wide.

Amended 2026-12-22 (operator ruling on #17576, option `defer-write`, §18): for a merge, a review or a fix the captain's grant starts the step and the forge lease comment follows it. Item 4 stands — the comment stays the ownership record — and §5.3 bounds the window in which it is missing.

What the captain is **not**: an owner of work, a forge writer, or a second lease record. The forge lease comment is the only ownership record (for a step whose comment is deferred, §5.3, the table alone holds the claim until the comment lands). A grant says "nobody else in fleet mode will try this right now"; it does not stop an attended session, a hand claim or a fallback worker, and the forge decides those races as today.

## 5. Protocol

**The Phase 1 contract below is fixed** (2026-10-16). It is stated verbatim in the Phase 1 issues #12449 (server) and #12450 (client), which build against it in parallel; this section must match them, and any change goes through those issues first. Section 5.6 (`next`) is a Phase 2 proposal for review.

### 5.1 Transport and identity

- **HTTP/1.1 JSON over the tailnet.** The server binds the captain's tailnet address on a configurable port, with a hand-rolled listener in the style of `serve.rs` and the OTLP relay: identity checked before the body is read, a size cap, a connection cap, short head timeouts, strict parsing, never a panic on a malformed request. No new heavy dependency.
- **Identity.** The server resolves the caller with the Tailscale LocalAPI `whois` (remote address → tailnet node), then maps the node to a fleet `host_id` through an **explicit optional `tailnet_node` field on each host record** in the fleet config (node name → `host_id`; the `dispatchers` list stays plain host ids). It never assumes the node name equals the `host_id`; they diverge for operator machines and re-imaged hosts. A node not in that map is **refused with `403`**. The body's `host_id` must match the mapped one, or the request is refused. Identity resolution sits behind a trait, so tests inject identities (section 11).
- **All endpoints are `POST`** with JSON bodies, and **every response carries `server_epoch`**, which changes on every restart, so a worker can tell its table entries were rebuilt.

| Endpoint | Phase | Purpose |
|---|---|---|
| `POST /v1/heartbeat` | 1 | The host's live set, free slots and runnable roles. The server rebuilds its table from these. |
| `POST /v1/write-permit` | #17578 | A content-creating write that stays direct asks for its permit, through the one gate a claim's lease comment passes. |
| `POST /v1/role-pass`, `/v1/role-pass-done` | #18026 | One Champion or Guide pass per fleet for an unchanged queue: the captain keeps, per repo and role, the fingerprint of the last successful pass (standing for 6 h) and the passes in flight (35 min), in memory. A worker with no answer runs the pass. |
| `POST /v1/claim` | 1 | "May I claim this item I drew?" Grant or refuse. |
| `POST /v1/refuse` | 1 | The worker's pre-check or forge claim refused a granted item. |
| `POST /v1/release` | 1 | The step ended. |
| `POST /v1/next` | 2 (proposal) | Up to the host's free slots in assignments from the fleet queue. |
| `POST /v1/park_ended` | 2 (#13919) | `{"host_id", "repo", "item", "cause"}`: a worker's park of the item ended or it made none. `cause` is `expired` (TTL expiry, no park made; the default when absent) or `cleared` (operator `quarantine clear`). Either way the captain forgets the item's fast-fail streak and park order; only `cleared` also lifts its no-progress hold, for every step (#14047, ADR-0027 amendment). |
| `POST /v1/held` | #18047 | `{"host_id", "repo", "item"}`: a reader asks who the captain's record holds the item for. Read-only; the first reader of the table in place of a lease comment (§5.7). |

### 5.2 `heartbeat`

```json
{"host_id": "<fleet host id>",
 "live": [{"repo": "owner/name", "item": 123, "step": "judge", "assignment_id": "a-…"}],
 "free_slots": 12,
 "roles_ok": ["builder", "judge", "doctor", "curator", "champion"]}
```

→ `{"server_epoch": "…", "grace": false}`

- A worker sends it **every 30 s**, riding the existing reaper heartbeat (the cadence `SweepRegistry::readvertise_peer_claims` runs on), so a host with a long tick still renews.
- **`live`** is every step the host runs, including ones the captain never granted (fallback, attended). `assignment_id` is present only for granted ones. This is how the table is rebuilt after a restart. An optional `started_at` (RFC 3339 UTC, #12873) gives each step's start, for the captain's `oldest_live_age_sec` gauge; an older peer omits or ignores it.
- **`free_slots`** is the worker's own count, `maxConcurrent - occupied` (`step_dispatch/driver.rs`), bounded only by its own `maxConcurrent`. The worker enforces its capacity by asking only for those slots; a full worker does not ask. The server applies no capacity limit of its own (#12864): it once refused a host whose rows reached `min(free_slots + live, maxConcurrent)`, but its rows outlive the work they stand for (until a release or the row TTL), so that count ran above what hosts were running and stalled hosts with free slots.
- **`roles_ok`** is host-local state the captain cannot know: a role whose token pool is exhausted is left out. Phase 1 reports pool exhaustion only: a role behind the load brake or a disk back-off stays in, and local admission handles it after a grant. Static fit comes from the fleet config (section 7).

### 5.3 `claim`

`{"host_id", "repo", "item", "step", "defer_lease"?, "record_only"?, "daemon_version"?}` → one of:

- `{"granted": true, "assignment_id": "a-…", "ttl_s": 1200}`: run today's pre-claim and forge lease path, unchanged. With `"lease_deferred": true` (#17576) the grant wrote nothing: the step starts on this grant and its lease comment is written afterwards (below). A **duplicate claim from the same host for the same `(item, step)`** is an idempotent re-grant: the same `assignment_id`, with the TTL refreshed. A claim for a **different** step on an item the host already holds is a new assignment: it goes through the full policy (the per-repo Champion merge lock, `roles_ok`), and only a grant replaces the old row, under a new `assignment_id`.
- `{"granted": false, "reason": "held" | "grace" | "not_eligible" | "cap", "held_by": "<host id>"?, "retry_after_s": 60}`: for `held` and `not_eligible`, a **free pass with zero forge calls**; the item leaves this tick's pool. `grace` is the exception (below). A refusal by a no-progress hold that stored a step kind (section 5.4) also carries it as `hold_kind`, so the worker can report which step armed the hold (#17408, `gate_arming_step` on `eta.dispatch_state`). It is optional both ways: a time-only hold and an older captain send none, an older worker ignores it, and it changes no decision.

| Reason | Meaning |
|---|---|
| `held` | another live assignment holds the `(repo, item)`, or another host holds the repo's Champion merge step; `held_by` names the host when known |
| `grace` | the server is in its start-up grace window (section 15.1). The worker treats it as **fail-open for that one call**: it takes today's local forge-lease path for that claim. It does **not** count toward the fallback hysteresis (section 9), since it is expected after every roll. |
| `not_eligible` | in Phase 1, the step's role is not in the host's `roles_ok`, and nothing else; Phase 2 adds the per-host fit of section 7.2 |
| `cap` | legacy: never sent since #12864 (the captain applies no capacity limit, 5.2). It stays in the wire enum so a newer worker reads an older captain in a mixed-version fleet; a worker that receives it ends its tick's draws (`captain_cap`). |
| `write_held` | the fleet-wide hold on content-creating writes stands (#17575): a host's lease comment was refused because GitHub blocked content creation, so every claim — which begins with that write — waits, whoever asks. `retry_after_s` is the hold's remaining time, or the short wait while the one probe write is in flight. A worker records it as `captain_write_held`, a free pass like `held`. Not sent to a claim that asks to defer its lease comment and may (below). |
| `write_queued` | the writer identity's content-creation budget has no permit free (#17578): a claim begins with a lease comment, so it waits for one like any direct write. `retry_after_s` is when a permit will be. A worker records it as `captain_write_queued`, a free pass like `held` that ends the tick's draws, since the identity is out for everyone. Not sent to a claim that asks to defer its lease comment and may. |

**The write hold (#17575, slice 2 of #17573).** A `refuse` whose token is `content_creation_blocked` (the worker's lease comment was refused with "temporarily blocked from content creation") arms the hold: every `claim` is refused `write_held` and `next` answers empty for `Retry-After` — or `fleet-dispatch serve --write-hold-secs` (default 60, capped at 15 min) when the refusal named none — then the next granted claim is the one probe write, every other claim waiting behind it. The probe's own blocked refusal re-arms the hold; its `release`, or a `refuse` for any other reason (its write landed), lifts it; a probe whose host answers neither way within `120 s` lapses and lifts it too. The hold is soft state like the rest: a restart forgets it. Only the host's re-claim of its own live grant passes the gate (it renews, and writes nothing).

**A deferred lease comment (#17576, operator ruling of 2026-12-22: `defer-write`).** A merge, a review or a fix — `champion_merge`, `judge`, `doctor`; [`defers_lease`](../../loom-daemon/src/fleet_dispatch/proto.rs) — does not need its lease comment before it starts: the claim is the captain's table's. So such a claim asks with `"defer_lease": true`, and when the gate would refuse it (`write_held`, or a probe in flight, or `write_queued`) the captain grants it anyway, with `"lease_deferred": true`: no permit is spent, no write is made, and the grant is never the probe. Every other claim is gated as before: a Builder's whatever its worker asks, since its label flip is idempotent and the lease comment's forge order is its only cross-host mutex; a Curator's or a promotion's, which the ruling does not name; and any claim from an older worker, which sends no `defer_lease` (an older captain ignores the field and refuses as before, so a mixed fleet only loses the deferral). Once the gate is open the same claim is granted normally — comment and all, and as the probe after a hold — since nothing is left to defer. `next` answers the same way: while the gate stands, a worker that sends `defer_lease` is offered only the steps that may defer, each with `lease_deferred`, and any other worker is answered empty as before.

The worker's side, in `sweep_registry/step_spawn`: the pre-claim runs every check of `lease pr claim` and writes nothing (`--lease-deferred`), the spawn records the deferral where the session will read it, and once the child exists the daemon writes the comment itself (`lease pr claim --write-deferred --watch-pid <child>`), asking the gate for the write's own permit on `/v1/write-permit` and retrying while the step runs. The comment lands as an ordinary lease — the same marker, the same claim-then-verify-order, the same renewer — only later. Until it lands, the step's claim is the captain's table alone: a reader of the forge finds no lease for it. That is the audit trail's degradation during a hold, and it is bounded: `lease pr check` says `deferred`, `post-verdict.sh` refuses an approval until the record lands (#13055), a session's `fence` still stops at a peer's live lease, and a daemon that restarts mid-hold leaves the comment unwritten and says so in its log ([`lease-record.md`](../../defaults/docs/lease-record.md) § "PR-phase leases"). A Doctor drawn under a cycle grant is not deferred: the grant is consumed only once the step holds its lease.

**The content-creation budget (#17578, slice 3 of #17573).** After the [hold check](../../loom-daemon/src/fleet_dispatch/write_gate.rs), the captain uses a [token bucket](../../loom-daemon/src/fleet_dispatch/write_budget.rs) to pace permits at the fleet's configured rate. A fresh claim spends one permit on its lease comment. The gate checks before the table grants and spends the permit on the grant. When no permit is available, the captain refuses the claim with `write_queued` and `retry_after_s`. The same check pauses `next` offers.

The captain reads `fleetDispatch.writeBudgetPerHour` from the fleet store's `config.defaults` on reload. A positive whole number sets the hourly rate, up to 10000. The default of 1800 allows headroom over the 2026-12-21 21:00Z replay workload (#17602). GitHub's limit for the App is unknown. With `false` or `"off"`, budget queuing stops while the hold still applies and grants retain their IDs. A malformed value falls to the default with a warning and cannot switch pacing off. The burst is a quarter of an hour's allowance (12 to 60). Two classes: `verdict` (a claim, a verdict, a merge) is granted to the last permit; `proposal` (an Architect, Hermit or Guide proposal) may spend only the bucket's upper half, so under contention proposals queue first and verdicts last. A direct write asks on `/v1/write-permit` (`{host_id, writer, class}` → `{granted}` or `{granted: false, reason: write_held | write_queued, retry_after_s}`); every grant carries a `permit_id` its caller answers by `/v1/refuse` (GitHub blocked the write, which arms the hold) or `/v1/release` (it landed); a grant past the hold's time is the one probe. All names are charged to the one fleet bucket. Which writes ask today is [`content-creation-budget.md`](../../defaults/docs/content-creation-budget.md).

### 5.4 `refuse` and `release`

- `{"host_id", "assignment_id", "reason"}` on `/v1/refuse`: the worker's live pre-check or its forge claim refused a granted item. `reason` is the existing refusal token. **`claim_lost` holds the item for the forge lease TTL** (someone outside fleet mode owns it, section 6); a stale reason (`already_closed`, `already_landed`, `claimed`, `head_moved`, …) **drops** it. **`ci_pending` drops it and arms the `ci_wait` hold** on its `(repo, item, step)` (the same flat 5 min hold as a `ci_wait` release, below): the worker refused the step at spawn because CI is still running at its head (#15972), so the item is a wait, not stale state, and the captain must not re-offer it every tick until CI ends (#15981). An older captain ignores the reason and just drops the row; an older worker never sends it. **`content_creation_blocked` drops the row, tombstones nothing (the item did not fail), and arms the write hold** (5.3, #17575); it may carry `retry_after_s`, the refusal's `Retry-After`, which the hold then lasts. An older worker never sends the reason or the field; an older captain ignores both.
- `{"host_id", "writer", "class"}` on `/v1/write-permit` (#17578): a content-creating write that stays direct asks for its permit. `writer` is the identity GitHub counts the write against (1 to 64 bytes of letters, digits, `.`, `_`, `-`; `400` otherwise), `class` is `verdict` or `proposal`. The answer is `{granted: true}` — plus `permit_id`, which the caller answers through `/v1/release` (`outcome: success`) or `/v1/refuse` (`content_creation_blocked`) naming it as `assignment_id` — or `{granted: false, reason, retry_after_s}` with `write_held` or `write_queued`. HTTP 200 either way; not gated on the grace window.
- `{"host_id", "assignment_id", "outcome"}` on `/v1/release`: the step ended. `outcome` is the step's outcome (#11868's class, `verdict | noop | refused | failed`), the input Phase 2's fleet ledger folds. Two optional fields ride beside it (#17966): `gate`, the bounded gate a Champion `requeued` / `skipped` stop named (`step_verdict::champion::stop_reason`), which the outcome word alone does not carry; and `daemon_version`, the releasing worker's `MAJOR.MINOR.PATCH`. Both are absent from an older worker and ignored by an older captain. `daemon_version` also rides `claim` and `next`, from the asking worker.
- **No-progress hold (#12541, a Phase 1 hotfix ahead of the Phase 2 ledger).** A `release` whose outcome is not progress (anything but `verdict`) holds its `(repo, item, step)`: every host's next `claim` for it is refused `cooldown` (span reason `no_progress_cooldown`; a worker records it as `captain_cooldown`, distinct from `captain_held`, another host's live claim) until the hold ends. It escalates per consecutive no-progress release of the triple, 30 min, 2 h, 6 h, then 24 h (`fleet-dispatch serve --no-progress-cooldown-secs`), and a `verdict` release of any step on the item clears every hold on it. A Champion step's class is its `CHAMPION-STEP` line folded (`outcome_ledger::champion_outcome`). A step that ended waiting on CI (Judge `noop` `ci_pending`, Champion `requeued`) releases as `ci_wait` (#12551): a flat 5 min hold that neither climbs the ladder nor clears other holds, so the item's next step is drawn within minutes of CI finishing. Only a refusal by the hold itself counts as `no_progress_cooldown`. Soft state: a captain restart forgets the holds.
- **Input-aware no-progress hold (#16722, under #16719).** A no-progress (`noop` / `refused`) or `ci_wait` `release` may carry `kind` (the step's wire name, e.g. `champion_hold_reevaluate`, since `step` is only the launch role several kinds share; a kind outside the scoped set `judge` / `doctor` / `champion_merge` / `champion_hold_reevaluate` is dropped, so the hold stores nothing for it and the span carries no `hold_kind`) and `fingerprint` (`loom-daemon/src/step_dispatch/input_fingerprint.rs`: head SHA; base SHA for the ordinary merge and the Doctor, and not for a hold re-evaluation (#17692, "A held PR and its base branch" below); labels with retired names folded and claim labels dropped; the check rollup at the head; the trusted comments, each named by id, edit time and body digest, lease and claim bookkeeping left out unless quoted; the trusted formal reviews, each by id and state; the effective standing-authorization digest for a hold re-evaluation). The hold stores both. A `claim` carrying the same two fields for the same kind is compared with them: **equal** refuses `unchanged` with no launch (span reason `unchanged_inputs`; a worker records `skipped_unchanged`), and if the hold had already ended it is re-armed at the next rung of the ladder, so unchanged draws back off exponentially. The backoff is bounded: once a hold at the last rung (24 h) ends, the claim is decided by time alone and granted, so an unchanged item still gets one run per last rung, the time-only ladder's own cadence there, and an input the fingerprint does not read delays a run by the ladder at most; **changed** drops the triple's hold and streak and goes on, even before the hold's time is up. A verified transition from hold re-evaluation to ordinary merge also clears the cooldown when the labels changed and both fingerprints are complete. A `champion_held` release records the release evidence Champion evaluated. A first hold sends no pre-hold inputs. Either Champion kind can lift that timer with a new verified release. The worker, forge rung and captain compare the same evidence even when CI is unavailable. Repeated evidence with an incomplete fingerprint leaves the timer in place. An ordinary merge's evidence also names the trusted thread around the release (#17697): Champion's hold notices and the trusted comments that are not Champion's own output, never its acknowledgement of a release. A second operator release at the same head, told apart by a new hold notice or a new trusted comment, lifts the hold; the same thread, or one a side did not read, keeps the timer. Other cooldowns still require complete inputs for comparison. Environment releases (`host_lost`, `provider_exhausted`, `rate_limited`, `sandbox_unavailable`, `broker_unavailable`, `seat_busy`) store nothing, a failure (`failed`, `fast_fail`) keeps its hold time-only so a crash never parks the item until something changes, and a progressing release still clears every hold on the item. A `ci_wait` hold never climbs: on unchanged inputs it is re-armed at the same flat 5 min with its streak kept, because CI changes the rollup on its own schedule and a refused host re-checks only when its refusal's retry ends, so the next step is still drawn within minutes of CI finishing. It is bounded too: once 2 h (`CI_WAIT_INPUT_CAP`) have passed since a release armed it, an ended `ci_wait` hold is decided by time alone and granted, because some waits end on time rather than on an input (a head whose CI never starts keeps the same summary, and the Judge re-triggers or parks it only once the head is older than 2 h, `judge.md` §"Pending is not always running"), so no hold kind holds an item forever. The check also runs on a same-step re-grant, so an item `next` offered (which carries no inputs) is refused when the worker's own claim of it shows no change. Kept as is beside it: the #15985 per-head operator bound and the #15983/#16012 CI gates.

- **A hold the worker caused (#17966).** A no-progress release at a bounded worker gate (`facts_unread`, `broker_unavailable`, `pin_missing`, `guard_refused`, `host_checkout_required`) keeps the existing streak. A skip uses the first rung and a requeue such as `pin_missing` uses the flat 5 min wait. The hold records the gate and the releasing daemon version and discards PR fingerprints. It expires by time or when `claim` or `next` **grants** the item to a newer daemon. Versions compare numerically. If either side omits a version or supplies an unparseable one, the timer decides. A genuine CI wait retains its input comparison and existing cap. A placement miss that is the release outcome itself still uses its neutral release.
- **The rate-limit relaunch hold (#16601).** A `rate_limited` release with `relaunch_in_s` reserves the row for the host that has the worktree. The field gives the wait until that host can reclaim the same assignment. The captain keeps the reservation for up to five minutes after that deadline, capped at 24 hours total. A peer claiming at the deadline still gets `held`. A transient spawn refusal can carry a new `relaunch_in_s` from the local ledger. An external `claim_lost` still installs the forge lease hold. While the row is reserved, a delayed heartbeat from the old session cannot renew it. If the host misses the pickup window, the captain counts an expired hold and records `released` in the assignment lineage. The worker prunes expired reservations and releases outstanding ones on `host_lost`. A rate limit without a key mark ends the row immediately.
  **The worker side.** A worker computes the fingerprint at claim time from what its step draw already read (`step_dispatch/gather.rs` `fill_step_inputs`), carries it on the spawn request into `claim`, keeps it on the grant, and sends the value with a no-progress `release` its kind lists (`INPUT_RELEASES`: the Judge's `ci_pending` (`ci_wait`), `already_judged` and `fallback_skip`; the Doctor's `no_fix_needed` with a receipt for its evidence comment at the reviewed head; a Champion `requeued` at a gate whose wait ends on an input the fingerprint reads (`INPUT_GATES`: `ci_pending`, `sequenced_hold` when the guard identifies a predecessor and the claim’s label set included `loom:sequenced`), and a hold re-evaluation that kept its hold (`held`); never a failure, a peer's claim, a moved head, the Stale-Read Gate ending, a Champion stop at any other gate (a failed read, a placement or guard miss, a wait on time, a first hold or a `skipped` stop, none of which establishes an unchanged PR), or an unknown reason). Claim labels and lease records are bookkeeping. Doctor extends its claim-time comment digest with the ID, edit timestamp and body digest from the forge’s response when it posts the proof. Every other trusted comment, including a concurrent reply, remains visible to the next claim. A missing receipt keeps the retry on its timer. Two endings turn on CI, and each sends inputs only when the claim's own CI read showed the state the ending rests on (`release_ci_requirement`). A `ci_pending` wait (the Judge's, or a Champion `requeued` at that gate) needs the claim to have read CI as pending: a claim drawn on a settled summary before a re-run started would compare equal once the re-run ends, so that wait keeps the flat timer. A Doctor `no_fix_needed` needs the claim to have read CI as green: beside any other state the stop may rest on a failure inherited from the base branch, which a re-run there clears without moving any input. The Doctor also leaves the proof marker off a stop that rests on anything outside the PR, so no receipt exists for it. A grant `next` offered still posts its claim when the step has inputs. The four kinds share one reader. It uses the worklist's check summary when available. Otherwise it requires complete, settled CI facts read at that head during the current gather. Judge gets first use of the four-head CI read budget and independent second reviews stay time-only. The existing `loom.dispatch.judge_inputs.*` counters still count Judge steps alone. The other kinds report the same set and skip reasons under their own names.

  The step's row supplies its labels and may supply a comment count. A known count must match the complete thread before the worker uses its trusted comments or caches hold markers. Where the comments endpoint advertises its own total (Gitea), that total is the check instead: Gitea adds formal reviews to the row's count, and the comments endpoint never returns them. A complete thread can also supply this evidence when the row omits the count. The six fresh input reads per repository per tick include each comment page, each formal-review page and each base-tip request. Retries also spend a slot. GitHub uses REST pagination for comments and GraphQL cursors for reviews. Gitea reads threads and branch tips from its configured API. Its review total also counts another reviewer's unsubmitted draft, which the caller is not shown, and it filters each page after paging the full set. The walk therefore ends where the total is covered (pages read times the widest page seen), not at a short or empty page; without a total it walks to an empty page. Visible drafts and Gitea review assignments count toward pagination. Only submitted reviews contribute release evidence. The cache keys include the forge endpoint and repository. A GitHub endpoint is the API host (`GH_HOST`, else `github.com`), which every request names; the remote URL's host may be an SSH alias and is not used. Comment, marker and review caches also follow the trust policy digest and row revision. The worker refreshes base tips and reviews after ten minutes, and applies that limit to comment and marker data when the row lacks revision metadata or its revision does not cover a comment edit. GitHub's row update time moves when a comment is edited. Gitea's does not, so there the thread is re-read every ten minutes and the hold markers are derived from it on every tick; a failed refresh keeps only the standing hold's identity (its head, authorization, time and thread digest, and a recorded Doctor cap), which leaves Champion eligible for its timed retry. Everything else the last thread said is unknown until a refresh succeeds, including whether a stacked PR has been replaced.

  Budget exhaustion saves the next page for a later tick. Every pass that reads comment threads against a shared page budget (hold markers, the Judge backstop, the no-change hold release, the step fingerprints) reads the threads that last had budget longest ago first, so a long thread whose row keeps changing cannot take every slot of every tick. The no-change hold's label and record are written through `gh`, so its release reads only a thread `gh` supplied: on any other forge that hold stands until a person lifts it. Held PRs that have waited longest for a review read get the first slots on the next tick, including when the previous listing finished at the budget limit. A failed continuation discards its partial records and retries one page per tick so other PRs can spend the remaining slots. A partial listing that restarts because its row changed reads one page in that tick for the same reason, and continues at full pace if the row then holds still. An empty complete listing counts as an observation. Failed, malformed and partial listings leave the relevant inputs unavailable. A trusted formal review enters the fingerprint by ID, state, body digest and the edit time when the forge supplies it. The held-PR check orders a review against the hold by the latest of its submission, edit and update times: Gitea reports a draft's creation as its submission time and the submission itself only as an update.

  **Rolling upgrades.** The worker puts the comment and review digests in a versioned `trusted` field. For a hold re-evaluation it also includes the effective standing authorization. An older captain compares this opaque field and sees either kind of change. A newer captain recognizes the old comment-only format and uses the time-only rule for those fingerprints. A captain that predates `champion_held` applies its ordinary timed cooldown to that outcome. The new captain also recognizes a prior worker’s `champion_first_hold`. The release's thread identity (#17697) is a field of `hold_observation`; a worker or captain without it reads the field as absent, which settles nothing, so a mixed fleet holds a second release at the same head on the timer until both sides run the new build, and a marker written before it is read the same way. The rung's input hash is named for the same reason (#17692): it travels as `inputs2`, where a build that hashed the base for a hold re-evaluation wrote `inputs`, and each build reads the other's name as no hash ("Old and new daemons together" below).

  **Held PRs.** At the recorded head, a release label, changed recorded authorization, newer trusted comment or a trusted formal review submitted at or after the record makes the hold eligible for re-evaluation. A dismissed review also reaches the captain because its submission timestamp cannot date its dismissal. An earlier trusted comment updated in or after the hold’s timestamp is eligible even on a worker’s first observation. When creation and edit times tie, its body digest distinguishes a new edit from a release Champion already evaluated. When the forge supplies no edit clock for an older review, its retry stays timed. Champion notices and dispatch bookkeeping are excluded. A missing record time or unread review listing leaves the step eligible with no fingerprint. With complete evidence that nothing changed, discovery skips the session. Protected holds awaiting a safeguard and ratification holds awaiting a Doctor handoff retry on the timer. Both check for a newer trusted review before applying the next rung. A pending Doctor handoff also compares the effective ratification keys for this repository, PR and head with the pair recorded in the notice. A changed pair releases the rung once. Merge exit 5 also retries on the timer. The worklist observes neither revert-watch registration nor the individual required contexts behind exit 5. A re-evaluation that keeps the hold records comment and authorization evidence, the revision of any formal reviews that may postdate the hold, and any complete input fingerprint on the forge ladder rung. A later review can lift the rung even when an earlier comment already triggered a run and CI supplies no rows. The weighted draw lifts both the shared rung and its local mirror when that evidence changes. A cached captain refusal yields to a changed fingerprint or new verified release, while independent failure windows still apply. Last-good listings and stale mirror watermarks can supply discovery candidates. Verifying the head for a hold or fingerprint requires a current pull listing. Doctor handback continues to use its own release rule.

  **A held PR and its base branch (#17692).** A merge to the base branch is not a release of a Champion hold, so the base SHA is not an input of `champion_hold_reevaluate`: the worker does not read the base tip for that kind, its fingerprint carries none, and neither the hash on the forge rung nor either of the captain's checks (the fingerprint comparison, and the release evidence that carries the same hash) moves with it. While it was an input, every merge to the base lifted the rung and dropped the captain's hold and streak of each held PR that had a trusted comment after its notice (such a comment stays newer than the notice for as long as the hold stands, so the PR is always a candidate), and for the ten minutes a base tip is cached two hosts could name different tips and each read the other's as a change. A held PR whose thread has nothing after the notice was never affected: discovery passes it at its recorded head before any comparison.

  No hold kind keeps the base. All three (merge-risk, critical-file, ratification) end on what the list above names, which is on the PR. One Champion rule does read base content: the resync waiver proves `.github/labels.yml` and `.gitignore` at the head against the base's copy of each (`champion-pr-merge.md`, "Resync waiver for the kept-set hold"). It runs inside a pass that something else started and has no wake-up of its own to lose: a kept-set hold with nothing newer on it was not drawn for a base move before this either, and one that is waiting on a safeguard retries on its timer with no fingerprint. A base change that would turn that proof around reaches a held PR through the rung's own timer, or at once through a push, a comment or a release.

  The ordinary merge and the Doctor still compare the base. That includes the `champion_merge` step drawn after an operator takes `loom:blocked` off a held PR: its fingerprint and the hash on the rung it writes include the base tip.

  **Old and new daemons together.** The rung's hash is shared through the PR body, and two daemons that hash different fields would each read the other's hash as a change. So the hash is written under a name that changes with its fields: `inputs2=` in the marker and `inputs2` in the claim's release evidence, where a daemon from before this wrote `inputs`. Each side ignores the other's name, reads no hash, and decides that rung by its release and review evidence and its timer. During the rollout, and for an older marker until the next run rewrites it, a new head, a newer trusted comment or review, a release and a changed authorization still lift a rung at once; a label or CI change alone waits for the rung's timer. A new captain ignores the base and the old hash in an old worker's claim, so it stops granting base moves for every worker as soon as it is upgraded (an old worker's rung still lifts and it still asks; the new captain answers `unchanged`, or keeps it on its timer when the stored hold has no inputs to compare). An old captain reads a new worker's hold re-evaluation, which names no base, as incomplete and decides it by time.

**A row ends only by `refuse`, `release` or its TTL.** A row missing from a host's `live` set is **not** released early: a claim granted between one heartbeat and the spawn is legitimately absent from that heartbeat, and ending it on absence would let a second host be granted the same item. A lost `refuse` / `release` or a crashed host therefore costs one TTL (section 6).

**Worker-hold rollout check.** The local ledger records a bounded worker-stop
window without charging the repeat cap. A captain's cooldown refusal carries
optional `hold_daemon_version`, so a peer can persist the releasing version
with its cached hold. Both windows are discarded on restart into a newer
daemon. Existing unversioned windows keep their recorded deadlines.

For an approved PR that remains eligible, take the old refusal's
`loom.fleet_dispatch.hold_until` from the captain's `no_progress_cooldown`
span for that PR. Query SigNoz for the next successful Champion launch,
substituting the old stop time, deadline and known upgraded daemon version.

```sql
SELECT timestamp AS started_at,
       attributes_string['loom.sweep_id'] AS sweep,
       attributes_string['loom.daemon.version'] AS daemon_version
FROM signoz_traces.signoz_index_v3
WHERE name = 'loom.dispatch.step'
  AND attributes_string['loom.repo'] = '2AMLogic/loom'
  AND attributes_string['loom.pr_number'] = '<PR>'
  AND attributes_string['loom.step.role'] = 'champion_merge'
  AND attributes_string['loom.dispatch.admission_result'] = 'spawned'
  AND attributes_string['loom.daemon.version'] = '<newer version>'
  AND timestamp > parseDateTime64BestEffort('<old stop time>')
  AND timestamp < parseDateTime64BestEffort('<old hold deadline>')
ORDER BY timestamp
LIMIT 1
```

### 5.5 Failures, from the worker's side

Unreachable, a timeout (short, about 2 s) or a `5xx` is a **failure** and counts toward fallback (section 9). A `403` (the host is not in the node map, or its `host_id` does not match) also fails open and counts toward the hysteresis, and the worker logs it at `ERROR`, so a mapping mistake is loud rather than a silent permanent fallback. A `claim` refusal is an answer, never a failure; a `grace` refusal sends that one claim down today's forge-lease path without counting as a failure. Nothing is retried within the tick.

### 5.6 `next` (Phase 2; contract accepted 2026-10-19, built in #12817)

`{"host_id", "free_slots", "roles_ok"}` (the heartbeat's host state) → `{"server_epoch", "queue_age_s", "assignments": [{"assignment_id", "repo", "item", "step", "ttl_s", "seed"}]}`.

- An **empty** list is an answer: nothing fits this host now. The worker does **not** draw locally on an empty answer; that would bring the race back exactly when work is scarce.
- **When a worker asks.** There is no fixed polling period. A worker asks when capacity becomes available, with at most one request in flight and capacity notifications coalesced into one. An empty answer schedules the next request with exponential backoff: nominal delays 30, 60, 120 s, 120 s after that, each multiplied by `(1 − jitter·u)` (`u` uniform in `[0,1)`, independent per host and per delay), so the actual delay never exceeds 120 s and keeps its spread at the cap. The first request after start waits a random `[0, startupSecs)`. Receiving work resets the backoff; repeated capacity checks do not; no free slots stops requests. A rise in free slots may bring the next request forward, but never closer than `initial·(1 − jitter)` to the previous one. A failed call is not an empty answer: it neither escalates nor resets the backoff, and the fallback hysteresis of §9 owns it. Keys, validation and reload behavior: `fleetDispatch.request.*` in `defaults/docs/daemon-reference.md`; tune them through fleet-gitops. This is local capacity scheduling, not a dashboard or event wake: the captain still follows GitHub through the Cloudflare mirror.
- The captain answers from the queue (§10) as a `claim` would: it skips an item that already has a row, one the host's `roles_ok` does not cover, one a hold refuses, and answers empty in the grace window. The request may carry `"defer_lease": true` (#17576): while the write gate stands, the captain then offers only the steps that may start without their lease comment (`judge`, `doctor`, `champion_merge`), each with `"lease_deferred": true` on its assignment and spending no permit; a worker that sends none is answered empty while the gate stands, as before. It fills up to `free_slots` in rounds of at most one item per repo, and each offered item is granted (a row, as for `claim`). `queue_age_s` is absent until the first full worklist read.
- `seed` (`loom-draw/v3` minute, tick and draw index) lets `pick.decision` replay the draw from the captain's record.
- Each assignment goes through the same path as a drawn item: gates, live pre-check, pre-claim, `spawn_batch`. An assignment is a candidate, never a reason to skip a check. `refuse` and `release` close it as in Phase 1. The step tick asks at its own cadence: each tick reports its free slots to the request loop, which sends a request only when its schedule says one is due, so a request goes out at the first tick on or after its due time (a tick is the wake; there is no separate timer). An offered item that is in the tick's gated pool is taken out of the pool before the draw and spawned first, using the grant from `next` as its claim (no second `claim` call); it holds one of the tick's free slots and is not a draw. An offered item the gates left out (labelled, already claimed, held, wrong role or repo) is never spawned, and its grant is refused back to the captain at the end of the tick (`not_eligible`) so its row does not sit out its TTL.

### 5.7 `held` (#18047)

`{"host_id", "repo", "item"}` → `{"server_epoch", "held": bool, "host"?, "step"?, "assignment_id"?, "state"?, "grace": bool, "record_only"?: bool, "record_only_ended_s"?: int}` (the last two: §5.8).

A **read** of the assignment table, the first of the readers the 2026-12-29 ruling on #18047 moves off the lease comments (§1 item 4). It grants, renews and ends nothing, so a reader can neither keep an item held nor flip a claim, and it is identity-checked like every route (`403` for a caller outside the roster or a body naming another host, `400` for a malformed body or one naming no repository). An older captain answers `404`, which a reader must take as *no answer*, never as an item nobody holds.

- `held` is true whenever a row stands for `(repo, item)`, whatever its state, and the fields name it: `host` (absent for a `held` row, whose owner is outside fleet mode), `step`, `assignment_id` and `state` — `granted`, `live`, `held` or `relaunch`, the row states of §6 by name. A row past its deadline is dropped before the answer, as for any other call.
- `held` is false with no row fields when no row stands. **`grace` says whether that is final.** The read is not gated on the start-up grace window — a reader must get an answer — so during the window (§15.1) the table may still be rebuilding from heartbeats, and a `false` may only mean "not heard yet". A row found during the window stands (it came from a heartbeat); its absence does not. A reader that needs a yes-or-no treats `held: false, grace: true` as unknown.
- **The worker's read** ([`worker::held`](../../loom-daemon/src/fleet_dispatch/worker.rs)) asks only in fleet mode and outside fallback: the heartbeat is fallback's probe, and a reconciler's question must not feed the hysteresis. `None` is no answer — fleet mode off, fallback, a failed call, a `404`, a held row naming no step or state — and `Rebuilding` is the grace case above; the caller falls back to the forge lease on both.
- **The first reader**: claim reconciliation's liveness for a `loom:reviewing` / `loom:treating` claim (`claim_reconciliation/liveness.rs`). Once a claim has aged it asks the captain before the lease comments; a row is `LivenessSignal::Captain`, anchored at the read, and spares the forge read. With no answer the lease comment decides as before, so with the switch off the pass reclaims exactly what it reclaimed.

### 5.8 Record-only claims (#18065)

A Curator or promotion claim creates one lease comment and nothing needs it before the step starts but ownership. With `fleetDispatch.recordOnlyClaims` on (§13.4), in fleet mode, the two steps `curator` and `champion_promote` run on the captain's record alone: no lease comment is created, by the daemon or by the step's session. Builder, Judge, Doctor and merge claims are unchanged.

- **The wire.** A worker with the switch on sends `"record_only": true` on `claim` and `next`. The captain answers such a claim of one of the two steps with `"record_only": true`: the gate neither refuses it (`write_held`, `write_queued`) nor spends a permit on it, since it creates nothing, and it is never the hold's probe. The worker says `record_only` on each such step in its heartbeat's `live`, so a restarted captain rebuilds the row as record-only, and `held` reports it.
- **Mixed versions: granted only when asked.** An older worker never asks, so it keeps writing its comment, and it is refused `held` while a record-only row stands. An older captain ignores the field and answers without `record_only`, so the worker takes the comment path. What an older worker cannot see is a record-only row when its captain does not answer it (§9, `grace`): it then has only the forge, which shows the session's claim label and no lease. **Turn the switch on once every host in the fleet runs a version with it.**
- **Never fail-open.** An unreachable captain, fallback or `grace` leaves a record-only claim waiting (`captain_unanswered`, `captain_grace`); no local claim is taken. A short delay to a curation or a promotion is acceptable; two owners is not. A by-hand `lease pr claim` of these roles with no `--step` waits too (exit 5) when its host has the switch on.
- **A by-hand or in-session claim is still honoured.** It posts its lease comment as before. Before the post it asks `held`, and stands down to a record-only row without writing; after the post it asks again, and withdraws if a grant appeared. The other order is covered by the daemon's pre-claim, which still reads the thread for a peer's live lease (and writes nothing). Since the captain grants before the pre-claim reads, either that read sees the hand claim's comment or the hand claim's second question sees the row.
- **The step's own session** finds a record-only file beside its lease file, written by the daemon before the spawn: its `lease pr claim` posts nothing and `check` says `held-self`.
- **Readers.** `held` carries `record_only`, and, for an item with no row, `record_only_ended_s`: how long ago its last record-only row ended (kept in memory, bounded). The step reaper's release, the roll release and `loom:curating` reclaim ask `held` first for these two roles and touch nothing another claimant holds; reclaim also keeps a claim the captain cannot answer for, and reads an ended record-only row the way it reads a released lease. The PR-lease reaper lists nothing for a record-only claim, so it has nothing to reap. `lease pr check` says `held-peer` for another claimant's record-only row, so `claim-staleness.sh` reads such a claim as fresh.
- **Restarts and loss.** A restart of the captain forgets the ended record: a dead host's `loom:curating` whose row ended before the restart, and was not yet reclaimed, then has no evidence either way and stays until an operator or a later claim clears it. That is a delay, never a second owner.

## 6. Leases, TTLs and the forge record

| | Captain row | Forge lease |
|---|---|---|
| Where | captain memory | an issue or PR comment |
| Says | "host H is assigned item I" | "host H's sweep S works item I" |
| Ends | `release`, `refuse`, or TTL; never on absence from `live` | release or reap, or TTL |
| TTL | `resolve_lease_ttl_minutes() + 5` min (20 by default) from the last heartbeat that renewed it | 15 min (`LOOM_LEASE_TTL_MINUTES`) from the last renewal |
| Clock | captain's monotonic clock | forge `updated_at` |
| Authoritative | no | **yes** |

**The record is to change hands (operator ruling on #18047, option a, 2026-12-29).** In fleet mode the captain's record is to become the ownership record and the lease comment is to stop being created per claim: the comments were over half of what the dispatch App posted, and a content-creation block on 2026-12-29 stopped dispatch behind them. The row above holds until the switch lands. The ruled order is readers first — Judge pass records and holds, Doctor cycle counts, session bindings, claim liveness, the reapers — then the comments stop behind a config switch that can be turned back; §5.7 is the first reader. The review that goes with the switch: a row's **soft state** (a restart, §15.1, and a host that has not heartbeated by the end of the grace window), **fail-open** (§9: an unreachable captain and a `grace` refusal both take the forge-lease path today), and **mixed versions** during a roll. Until then the forge lease settles every one of them, as written. For Curator and promotion claims under `fleetDispatch.recordOnlyClaims`, §5.8 is that review: the row is the authoritative record, soft state is covered by the heartbeat's `record_only` and the grace wait, fail-open is withdrawn, and mixed versions are covered by granting only when asked.

**The captain never re-assigns before the forge lease could have lapsed.** The row TTL is the forge TTL plus a margin: `claim_reconciliation::resolve_lease_ttl_minutes() + 5` minutes, 20 at today's default. A host that dies after posting its forge lease leaves a renewed lease that out-ranks any new claimant in claim-then-verify-order (`lease_episode.rs` leg 2) until it ages out; re-assigning sooner only buys a wasted pre-claim. The TTL is derived from the forge TTL, not a new knob.

**Renewal is the heartbeat.** Every heartbeat that lists an assignment in `live` renews its row. A row ends early only by `release` or `refuse`; a row the host stops listing simply stops being renewed and ends by TTL (section 5.4 gives the race this avoids).

**`claim_lost` after a grant is a first-class outcome.** It means someone outside fleet mode (a fallback worker, an attended session, `worktree.sh`, a hand claim) won the forge order. The captain marks the row `held` for the forge TTL and assigns it to nobody; the forge lease's owner has it. A `held` row ends early if the mirror shows the item leaving its stage.

**Times never come from workers.** Deadlines run on the captain's monotonic clock from the moment it receives a call; worker clocks are never compared (the peer channel's "TTL against local receipt" rule, moved to one place).

**No new marker.** The forge lease comment is unchanged. The assignment id travels in telemetry only.

## 7. Scheduling policy

The captain runs **the same classifier and the same draw** a worker runs, over the fleet's items instead of one host's. It adds no second policy.

### 7.1 The pool

The captain classifies every item of every dispatchable roster repo (`fleet: true`; a `fleet: maintain` repo is registered but never dispatched into, and a `firewall` repo is never in the roster; `fleet_store/roster.rs`) with `work_finder::step_item::classify`, applies the very-important cap (`work_finder/vi_cap.rs`), and weighs with `item_draw::pool_weights`. Priority, stage age, the roster `weight`, α and β are unchanged. `in_flight_repo` becomes the fleet-wide count from the assignment table, exact rather than reconstructed from peer adverts. An item's weight is 0 while the fleet ledger has its `(item, step)` cooling down.

### 7.2 Per-host fit

A draw for a host is restricted to items that host fits:

- **the repo**: the roster is fleet-wide today (every host registers every desired repo), so every dispatchable repo, unless the host's tier of the fleet config holds it;
- **affinity and capability**: a host-affinity constraint (`host_affinity.rs`) names it, and a capability item's markers (`capability.rs`) are ones its fleet config grants;
- **runtime and toolchain**: a step needs a runtime or toolchain the host's fleet config says it has. Today host affinity markers carry toolchain needs; adding host-tier fields for this is a Phase 2 question, not a Phase 1 need;
- **the role**: the step's role is in the host's `roles_ok`;
- **not taken**: no row for the item in the table.

### 7.3 Exact fleet-wide rules

- **One Champion merge per repo**, fleet-wide. The step-dispatch design's §6 serialisation was best-effort across hosts; the table makes it exact.
- **One step per item.** No two rows for one item.
- **The `(item, step)` ledger** (section 8): cooldowns, repeat caps and streaks count every host's outcomes.

There is no new per-repo or per-host quota. **Exact per-repo concurrency was considered and declined**: the operator removed per-repo caps, and the host's own `maxConcurrent`, enforced by the worker, is the only cap. The busy term β keeps doing what it does, now on exact counts.

### 7.4 Rounds, fairness and starvation

- A `next` fills up to `free_slots` in rounds, at most one item per repo per round, as the tick's rounds do (#12298). A host asking for 100 slots gets them spread over the repos it fits.
- Every repo with `weight > 0` and an actionable item keeps a non-zero share, and its age term grows until it is drawn. A low-priority repo is drawn less, never starved.
- Calls are answered in arrival order. The worker's request bounds what it takes: it asks only for its own free capacity, and the captain does not check it (#12864). A host with more free slots gets more work; there is no per-host quota, and the captain does not pick hosts by load. The only host targeting is session affinity (a later stage goes back to the host that ran the earlier one, #11913) and explicit host or capability markers (7.2).
- An item only some hosts fit enters only those hosts' draws; it does not shrink anyone else's share.

### 7.5 Session affinity

From `release` the captain knows which host last ran each `(item, role)` (the session ledger's key, #11913). When that host calls and the item is eligible, the item is offered to it first. It is a preference, not a reservation: another host draws it if the first does not call within its normal tick. Lost on restart, which only costs a resume.

### 7.6 Who calls

A host is in fleet mode when its fleet config tier names the captain (section 13.4). Operator workstations opt out by not being configured; they keep the local path and the forge lease, and their claims show up in the table through `claim_lost` and the mirror.

## 8. What the peer channel carried, and where it goes

The peer channel was more than claims. Each of its signals either moves to the captain or is stated to die; none is left without a home by accident.

| Signal | Today | Under captain dispatch |
|---|---|---|
| Claim / step claim ads (`Advertise`/`Retract`, `peer_claims/steps.rs`) | the draw's peer exclusion (`draw_claims.rs`) | **The assignment table.** |
| Merge in flight (`peer_claims/steps.rs`) | best-effort one merge per repo | **The table**, exact (7.3). |
| Step cooldown (`StepCooldownArmed`, #11900) | per-host ledger + broadcast | **The fleet ledger**, fed by `release`. |
| No-op cooldown (`NoopCooldownArmed`, #7477) and no-op streak (`noop_streak_tally.rs`, #12024) | broadcast window + per-host tallies | **The fleet ledger**: one streak per item, counted from every host's `release`. |
| Dispatch backoff (`DispatchBackoffArmed`) and fast-fail streak (`fast_fail_tally.rs`, `fast_fail_fleet.rs`, #11930) | broadcast window + summed count | **The fleet ledger.** The park itself stays a forge write by the worker, as today. |
| PR-less retry tally (`PrlessReleaseArmed`, #9292) | per-host count, summed | **The fleet ledger.** |
| Pool-exhaustion hold (`PoolHoldArmed`/`Cleared`, `pool_hold_broadcast.rs`, #8001) | broadcast per token pool | **Host state.** A host leaves the role out of `roles_ok`. A pool shared by several hosts is reported by each; no fleet copy needed. |
| Completion narration (`ClaimKind::Completed`, #6352) | stops two hosts narrating the same public-feed completion | **Not a dispatch signal; not moved.** It is dark with the channel today. This design does not host it; Phase 3 deletes only the channel's dispatch use, and its owner decides its home. |
| Issue-filing lock (`ClaimKind::FilingLock` / `FilingUnlock`, #6714) | fleet-wide hold on `gh issue create` bursts | **The captain hosts it (#13918, operator ruling 2026-11-15).** Not a dispatch signal, but the last machine signal the claims room carried. One in-memory slot with the assignment rows' TTL expiry, behind `/v1/filing-lock` and `/v1/filing-unlock`: identity from the same `whois`, release scoped to the holder, the same holder re-asking refreshes the TTL. A worker takes it after its host-local lock and fails open to that lock plus its pacing (counted), as for claims (§9). The room broadcast and `ClaimKind::FilingLock` go with the claims-room retirement (#13945). |
| Heartbeat (`heartbeat_broadcast.rs`, #8736) | liveness ad | **Dies** for dispatch: every captain call is a heartbeat. Other consumers of host liveness keep their telemetry source. |

Workers keep their local copies of these for the fallback path, so a fallback tick still honours its own host's cooldowns. In Phase 3 the broadcasts are deleted; the local ledgers stay.

## 9. Fail-open

**In Phase 1 the fallback is today's local tick with a reduced draw budget.** Phase 1 changes only the claim, so the worker's own discovery and draw are still running every tick and there is nothing else to fall back to.

**From Phase 2 on**, the fallback must not need the per-host gather that Phase 3 retires, so it is **the #12304 discovery chain at its capped backstop pace** (`discovery/fallback.rs`), which stays for standalone installs anyway, feeding the same local draw.

**A record-only claim is the exception (§5.8):** it waits wherever this section or a `grace` refusal would claim locally.

1. **A `grace` refusal is not a failure.** After a captain start, `grace` sends that one claim down today's local forge-lease path, and the hysteresis counter is untouched: a roll is routine and must not push hosts into fallback or stall dispatch for the window.
2. **Enter on 3 consecutive failures** (section 5.5), not on one. A single failed call claims as today for that item, and the worker tries the captain again on the next one.
3. **In fallback**, each tick:
   - discovers as the worker does today (Phase 1), or through the worker's own chain at the backstop pace (Phase 2 on);
   - runs the local draw with a **reduced budget**: one round (`spawn_concurrency` items at most) per tick and no free `claim_lost` allowance, so a captain blip does not restart an eight-way race at full rate;
   - honours its local ledgers and every forge gate, as today;
   - keeps sending heartbeats, which are its probes.
4. **Leave** after **5 minutes of successful probes**; **any failure resets the 5-minute timer**, so a flapping captain does not flip modes every tick.
5. **Alert** when the fleet's fallback share passes 5% of ticks over an hour. Fail-open is safe for correctness, which is exactly why it can hide a broken captain.

The counts (3 failures, 5 min, one round) are constants, not knobs, until telemetry shows they are wrong.

**Split-brain.** While a worker is in fallback, the captain may assign an item that worker draws locally. Both run the pre-claim; the forge lease decides; the later one yields. If the captain's host lost, it `refuse`s with `claim_lost` and the row goes `held` (section 6). Nothing new is needed for correctness; the refusals counter's `reason=claim_lost` counts it.

**A bad release.** The captain rolls on the same version floor as the workers. A release that breaks the captain sends workers to fallback, which is the existing tick code; a release that breaks the tick breaks today's dispatch too, with or without a captain.

## 10. The fleet queue: change stream, refresh, staleness

### 10.1 The change stream drives it

The captain follows the mirror's `/v1/changes` stream, the pull and cursor `forge_mirror/wake.rs` already implements. A change to a repo re-reads that repo's worklist rows and re-classifies just those items. Per `poll_gate.rs` invariant 1, an event is a prompt, not a truth: it triggers a re-read, never an edit from the event's contents. For the captain this needs #12311 and #12319 as **library code it can host** (the `discovery` chain and the wake pull over a fleet-wide repo set), not only as a per-host loop.

### 10.2 The full refresh is the backstop

Every `queueRefreshSecs` (default 600) the captain re-reads the whole worklist (ETag-conditional; a `304` only advances the age). This is invariant 2's correctness floor: a lossy change stream costs at most one refresh of staleness. The worklist is keyed "every repo the caller's key may read", so the captain needs a mirror key that spans the fleet's repos.

The per-item facts the gather still reads outside the worklist (hold markers, CI at Judge heads, landed verdicts, stage entry; `step_dispatch/gather.rs`) are read **once per change or refresh by the captain**, under the gather's existing budgets, instead of once per host per tick. As #12317 moves them into the worklist, the captain's queue needs no forge read.

### 10.3 Staleness: live pre-check, refuse, drop

The costly stale transitions, and what catches each:

| Transition | Cost if missed | Caught by |
|---|---|---|
| Item closed or merged | a wasted session start | the closed-issue read (`landed_guard.rs`) |
| Stage label moved | the wrong step | the live label read (`preflip_labels.rs`) |
| PR head moved | a review of the wrong head | Judge and Champion's own `head-moved` refusal |
| Builder on an issue whose PR has landed | a duplicate PR | `landed_prefilter` at spawn, kept |

The pre-check stays a **live** read of labels and state (invariant 3), never served from the queue. On a refusal:

1. The worker `refuse`s with the existing token.
2. The captain drops the entry and **tombstones** `(repo, item, updated_at)`: a refresh showing the same `updated_at` does not re-admit it, a newer one does. A stale mirror cannot feed the same refused item back every refresh.
3. The worker's mirror recheck report (#12318) still goes to the mirror, so the mirror corrects itself.

## 11. Security

- **Tailnet only.** The listener binds the captain's tailnet address, never a wildcard (the `serve::validate_bind` rule).
- **An access-policy grant.** The tailnet's access policy admits the fleet's dispatching hosts to the captain's port and nothing else, the same pattern the fleet already uses for its telemetry reader.
- **Identity is `whois` plus an explicit roster map.** For each connection the captain asks its local tailnet daemon who the peer is (the Tailscale LocalAPI `whois` for the remote address; the captain process needs read access to the tailnet daemon's local socket). It maps the returned node to a `host_id` through the optional `tailnet_node` field on each host record in the fleet config (the `dispatchers` list stays plain host ids), and never by assuming node name == `host_id` (they diverge for operator machines and re-imaged hosts). A node not in the map is refused `403` even if the access policy lets it connect, and the mapped `host_id` must equal the body's. Nothing in the daemon crate does this today (`git grep whois` finds nothing); it is new, small and local.
- **No new credential.** No token, key or JWT is issued for this. Nothing to rotate or leak. A compromised worker already holds a forge writer credential, so the captain adds no blast radius. The captain applies no capacity cap (5.2, #12864), so such a worker could claim more than it runs; per-host fit (7.2) bounds what it can be granted, its rows age out at the row TTL, and every assignment still meets the forge lease.
- **The captain holds no forge write.** It reads the mirror and, until #12317, the gather's reads. It never posts a label, comment or merge. Every bad assignment it could hand out still meets the worker's live pre-check and the forge lease.

## 12. Telemetry

All signals go out over OTLP with the daemon's existing exporter, with `loom.repo` / `loom.issue` where an item is involved.

| Signal | Where | Meaning |
|---|---|---|
| `loom.fleet_dispatch.call` span, one per call | worker and captain | `host`, endpoint, latency, granted or refused, `reason`, `server_epoch` (Phase 2 adds `queue_age_s` and queue size) |
| Refusal and hold attributes on the call span (#12707) | worker and captain | `step`, `retry_after_s`, `held_by` (when the captain names a holder), and for a no-progress hold `hold_until` (RFC 3339 UTC wall clock); the captain's span adds `hold_rung`, `hold_set_by_outcome`, `hold_set_by_assignment_id`, `hold_kind` (the step kind an input-aware hold stored, #16722), and on a live-row `held` refusal `holder_assignment_id` (#12740). A refused `loom.dispatch.step` carries `loom.dispatch.held_by` / `retry_after_s` / `hold_until`. Stable names for ETA queries; key on `reason`, since a hold has no `held_by` |
| `loom.assignment.id` attribute | the existing `loom.dispatch.step` span | joins assign → pre-check → claim → outcome |
| `claim_lost` after a grant (**derived**, not a new signal) | captain | the existing refusals counter with `reason=claim_lost`, which only a `refuse` after a grant can carry; the split-brain and attended-claim measure |
| `loom.fleet_dispatch.refusals` counter | captain | refusals by reason: `claim` refusals and `refuse` tokens |
| `loom.fleet_dispatch.expired` counter | captain | assignments that hit their TTL |
| `loom.fleet_dispatch.fallback_ticks` counter | worker | fallback ticks per host (the entry reason only if #12450 records one on it; no separate signal) |
| `loom.fleet_dispatch.queue_refresh` span (Phase 2) | captain | full or change-driven, bytes, `304` or not, items, forge reads by `loom.forge.purpose` |
| writer calls per spawned step | derived | `loom.forge.purpose = write` per step spawn; the Phase 1 headline |
| `loom.dispatch.stop` distribution, occupancy at cap | worker (existing) | the tick SLIs this design must move |
| `pick.decision` | captain (Phase 2) | the existing record, written where the draw now happens |

## 13. Rollout, phases and follow-up issues

### 13.1 Phase 1: the claims table (the minimal slice; contract fixed, issues filed)

- **Server** (#12449): `loom-daemon fleet-dispatch serve` on the captain host, in a new `fleet_dispatch/` module: `proto.rs` (the section 5 serde types, shared with the client), `server.rs`, `table.rs` (the assignment table and its policy, pure, tested with an injected monotonic clock) and `identity.rs` (the identity trait and a LocalAPI `whois` implementation). The host roster comes from the fleet store's `fleet.json` dispatchers, and #12449's `fleet_store` loader reads the tailnet **node** (`tailnet_node`) from each dispatcher's host record (node name → `host_id`, section 11). The join from dispatcher to host record is by host name: loom-ui resolves a dispatcher by name or `host_id`, while the loader resolves by name only, which fails safe (an unmatched dispatcher is unresolved, `403`). It is its own subcommand because `fleet-captain <JOB_NAME>` takes its first argument as a job name; it should run only on the declared captain (the `fleet_captain` gate is the existing way to say so).
- **Client** (#12450): `fleet_dispatch/client.rs` on `reqwest` (already a dependency) with short timeouts, hooked into the step claim path before the forge pre-claim (`sweep_registry/step_spawn/lease.rs`). A refusal is a free pass with **zero forge calls**; a grant runs today's lease path unchanged and carries `assignment_id` to the `loom.dispatch.step` span and to `release` / `refuse`. The heartbeat rides the 30 s reaper heartbeat. The fallback state machine (section 9) is a pure function. With the flag off, behaviour is byte-identical to today.
- **Deployment wiring** (the deployment-wiring issue in the operator's infra repo): the tailnet access-policy grant, the captain's service unit, the `tailnet_node` field on the host records of the captain and the trial workers, and the per-host flag on **two workers**; the rest are the control group.
- The table is the one `next` uses in Phase 2.

**Exit, on the flagged hosts against the control group:** `claim_lost` under 5% of step draws; no `pass_limit` stops with free slots; occupancy at `maxConcurrent`; writer calls per spawned step down; no ownership incident against attended sessions or hand claims.

### 13.2 Phase 2: the captain assigns from the fleet queue

The queue (section 10), the fleet ledger (section 8) and `next`. Configured workers call `next` when capacity becomes available, with jittered exponential backoff on empty answers (§5.6), not on a tick; `claim` remains for fallback and older workers. Roll out host by host.

**Exit:** over a week, `claim_lost` near 0 on captain-sourced ticks; few `pass_limit` / `slot_draws` stops with free slots; worker discovery at the backstop pace only; a host able to hold about 100 sessions reaches it when the backlog allows.

### 13.3 Phase 3: retire

When fallback is rare (proposed: under 1% of ticks fleet-wide over 14 days, and no captain outage longer than one refresh in that window), delete in fleet mode: the per-tick gather on workers, the peer-channel broadcasts (section 8), `draw_claims.rs`'s peer half, and the #12448 free-`claim_lost` allowance. Kept forever: the forge lease and claim-then-verify-order, the backstop-paced discovery chain (fallback and standalone), and the local ledgers.

### 13.4 Config

Phase 1 adds two per-host keys, live-reloadable and set from the fleet config's host tier:

- `fleetDispatch.enabled` (bool): this host uses the captain. Off by default and on every standalone install.
- `fleetDispatch.url`: the captain's tailnet URL.
- `fleetDispatch.recordOnlyClaims` (bool, #18065): Curator and promotion claims run on the captain's record alone (§5.8). Off by default; read on every claim, so it applies without a restart; no effect outside fleet mode.
- `fleetDispatch.writeBudgetPerHour` (#17578, #17602): the captain's content-creation budget, a **fleet** key read from `config.defaults` alone (every host writes as the one dispatch App, so the host tiers do not overlay it). A positive whole number of content-creating writes an hour per writer identity, `1..=10000` (default 1800, sized above a replay workload for an ordinary hour; a larger value is clamped with a warning), or `false` / `"off"` to stop pacing while the fleet-wide hold stands. Absent is the default; a zero, a non-integer or any other malformed value falls to the default with a warning and never switches pacing off. Applied on every roster reload.

Setting them on two hosts is the Phase 1 A/B; setting them in the fleet defaults puts every host in fleet mode. Phase 2 proposes one more, `fleetDispatch.queueRefreshSecs` (the full-refresh period, default 600), read by the captain, and adds the worker's work-request backoff block `fleetDispatch.request.{initialBackoffSecs, maxBackoffSecs, jitter, startupSecs}` (defaults 30, 120, 0.5, 30; #12817, §5.6).

### 13.5 Follow-up issues

**Phase 1 (filed 2026-10-16, built against the section 5 contract):**

| Issue | Scope |
|---|---|
| A: #12449 | The captain server, `loom-daemon fleet-dispatch serve`: claim arbiter, soft state, roster auth. Reads the host records' `tailnet_node` field in the `fleet_store` loader. |
| B: #12450 | The worker client: `claim` before the forge pre-claim, `heartbeat`/`refuse`/`release`, fail-open with hysteresis and a reduced budget. |
| C: the deployment-wiring issue in the operator's infra repo | The tailnet access-policy grant, the captain unit, the host records' `tailnet_node` field in the fleet config, the per-host flag on two workers. |

**Phases 2 and 3 (proposals; filed only after the operator reviews this doc):**

| Phase | Proposed issue | Scope |
|---|---|---|
| 2 | Discovery and wake as hostable library code | #12311 / #12319 over a fleet-wide repo set; a fleet-spanning mirror key. |
| 2 | Fleet queue | Change-stream updates, full-refresh backstop, captain-side classify and weigh, tombstones. |
| 2 | Fleet ledger | Cooldowns, streaks and tallies from `release` (section 8). |
| 2 | `next` and worker fleet mode | Per-host fit, rounds, session affinity, `fleetDispatch.queueRefreshSecs`. |
| 3 | Retire per-tick discovery in fleet mode | Workers keep the backstop-paced chain only. |
| 3 | Retire the peer channel's dispatch use | Delete the broadcasts, the draw-claims peer half, the #12448 allowance. |

## 14. Relation to #12304

One design, not two. #12304 makes discovery one mirror read per tick **per host**; this design makes the dispatch decision once **for the fleet**, in the captain, on top of what #12304 builds.

| #12304 part | Under captain dispatch |
|---|---|
| Mirror worklist endpoint, freshness by continuity, `/v1/changes` | **Stays.** The queue's source and its update stream. |
| Discovery interface and mirror backend (#12311) | **Stays**, as library code the captain hosts. Workers in fleet mode stop reading it **per tick** and read it at the backstop pace for fallback and the non-dispatch readers. |
| Direct backend (#12312) | **Stays**: standalone installs, and the fallback tiers. |
| Snapshot consumers: `queue_blocked`, quarantine, claim reconciliation (#12313–#12315) | **Stay on the worker's snapshot.** They are per-host reconcilers, not draws. |
| Gather per-item reads into the snapshot (#12317) | **Stays**; it takes the captain's queue to zero forge reads. |
| Claim refusal recheck (#12318) | **Stays**: the worker still tells the mirror. |
| Wakes on change (#12319) | **Moves to the captain** in fleet mode, as hostable library code. Workers keep it for fallback and standalone. |
| Per-host per-tick worklist read | **Replaced** by the captain's queue in fleet mode. |

The GitHub saving is #12304's (discovery) plus this design's (no writer calls on a lost race). What the captain saves on top of #12304 is mirror load (one reader instead of N per tick) and the gather's remaining per-item forge reads until #12317 lands.

## 15. Failure matrix and edge cases

| Case | What happens |
|---|---|
| Captain down | Workers enter fallback after 3 failures (section 9); dispatch continues at the reduced budget. |
| Captain slow | Each call has a 2 s timeout; a slow call is a failure; 3 in a row is fallback. |
| Captain partitioned from some hosts | Those hosts fall back; the others keep fleet mode; the forge lease settles overlaps, and the captain marks losses `held`. |
| Split brain (captain assigns, fallback host draws) | Forge lease decides; the loser yields; counted as refusals with `reason=claim_lost`. |
| Attended or hand claim | Same as split brain: `claim_lost`, row `held` for the forge TTL. |
| Clock skew | None to handle: captain deadlines are monotonic on the captain; forge liveness uses forge `updated_at`; no worker timestamp is compared. |
| Captain restart or roll | New `server_epoch` and a grace window; 15.1. |
| Worker dies holding an assignment | 15.2. |
| Stale entry, item already closed | 15.3. |
| Fleet config change | Picked up on the captain's next fleet-store reload; applies from the next draw. |
| Worker on an older version | Draws locally, a permanent fallback host; the version floor removes it. |

### 15.1 Captain restart mid-assignment

**Nothing is persisted.** On start the captain takes a new `server_epoch` and opens a **grace window**: 90 s by default, ending early once every **fleet-mode** host (`fleetDispatch.enabled`, not every roster host) has heartbeated. During it `claim` is answered `{"granted": false, "reason": "grace", "retry_after_s": …}` (and, in Phase 2, `next` returns nothing), while heartbeats and their `live` sets are accepted, so the table is rebuilt from the workers before anything is granted. The worker takes today's local forge-lease path for each `grace`-refused claim, without counting it toward fallback, so a captain roll is never a 90 s dispatch stall; during the window the forge lease settles races as it does today. A record-only claim (§5.8) instead waits the window out. In Phase 2 the captain also reads the worklist and builds the queue during the window.

Grants outstanding at the crash are lost. Each was either claimed (the host's next `live` set puts it back in the table), refused, or never tried. A new grant of an item someone claimed in the gap ends in that host's pre-claim yielding. Persisting the table would add a second record that can disagree with the forge after a crash.

### 15.2 A worker dies holding an assignment

Its heartbeats stop. Its rows live out their TTL (`resolve_lease_ttl_minutes() + 5`, 20 min by default), which is longer than its forge lease's 15 min, so when the item returns to the queue the dead lease has aged out of claim-then-verify-order and the next claimant wins. Existing reclamation (`claim_reconciliation.rs`) restores labels on the forge side on the same TTL. If it died before posting a forge lease, the cost is the same 20 min of an idle item: the price of never re-assigning before a lease could have lapsed.

### 15.3 A stale entry whose item is already closed

The worker's closed-issue read refuses it with `already_closed` (or `already_landed`) before any forge write. The worker `refuse`s; the captain drops and tombstones the entry; the change stream (or the next refresh) brings the closed state and the item leaves the queue. Cost: one live read the worker would have made anyway.

## 16. Scale

- **Request rate.** Eight dispatchers, each one `next` or `claim` burst per tick plus a heartbeat every 30 s: a few requests a second at most. Each call is a filtered weighted draw over a few thousand items. The captain is not a bottleneck at any plausible fleet size.
- **Feeding 100 sessions per host.** A host's free slots are filled in one `next`, in rounds, not one draw per tick pass. Sessions take minutes, so a 100-slot host frees a few slots a minute and asks on its next tick.
- **The captain's own forge use** is bounded by the change rate and the refresh, not by host count or requests: the change stream and ETag-conditional worklist reads (no forge quota), plus, until #12317, one budgeted gather's worth of per-item reads per change or refresh. It makes no claim, lease, label or merge call.
- **Workers' forge use** falls to the reads and writes of the steps they actually start. A refused `claim` costs zero forge calls.
- **Memory.** One snapshot plus small tables; a few MB.

## 17. Alternatives considered and open questions

### 17.1 Alternatives

- **Revive the peer-claim channel.** Eventually consistent, so it only narrows the race, and it has gone dark once. Rejected.
- **Per-host credentials or a JWT.** The tailnet identifies the host; a token adds rotation and leak surface for no gain. Rejected.
- **Shard repos across hosts.** Removes the race but strands work when a host is down or full, and fights per-host fit.
- **Persist captain state.** A second record of who works what that can disagree with the forge. Soft state rebuilt in one warm-up is enough.
- **The captain posts the forge claim.** It would need writer credentials and would claim for a host that may never start the step.
- **Full 10-minute refresh as the only source.** Up to 10 minutes of wrong steps and wasted starts; the change stream is already there.

### 17.2 Open questions for the operator

1. **Runtime and toolchain fit.** Are host affinity markers enough for Phase 2, or should the host tier gain explicit runtime/toolchain fields?
2. **Phase 3 threshold.** Is under 1% fallback ticks over 14 days the right gate?
3. **Fallback constants.** 3 failures in, 5 minutes of successful probes out, one round per tick, a 5% fallback-share alert: acceptable as starting constants?
4. **Heartbeat consumers.** Does anything besides dispatch read the peer heartbeat (#8736), and does it need a replacement?
5. **Non-dispatch peer signals.** Completion narration (#6352) is dark with the peer channel and not moved by this design. **Resolved (#13918, operator ruling 2026-11-15): the captain hosts the issue-filing lock (#6714)** (§8). Its broadcast is deleted by #13945.

## 18. Review log

| Date | Reviewer | Point | Resolution |
|---|---|---|---|
| 2026-10-16 | Design review (Fable), verdict GO-WITH-CHANGES | The forge-budget win was misattributed: #12304 already makes discovery quota-free; the drain is lost claims. | §2 restates the goal as zero writer calls on a lost race; Phase 1 delivers it; measured with `loom.forge.purpose` (§12). |
| 2026-10-16 | same | The baseline is the dead peer channel, which also carried cooldowns, merge serialisation, pool holds, tallies, brakes. | §2 caveat; §8 gives every signal a home or says it dies. |
| 2026-10-16 | same | Fail-open contradicted Phase 3 (local draw needs the gather). | §9: fallback is #12304's chain at backstop pace, with hysteresis, a reduced budget and a fallback-share alert. |
| 2026-10-16 | same | An assignment is not ownership. | §4, §5.5 (`refuse`), §6: `claim_lost` after a grant holds the item for the forge TTL; row TTL = forge TTL + margin. |
| 2026-10-16 | same | Captain state must be soft, on a monotonic clock, with a grace window. | §4, §6, §15.1. |
| 2026-10-16 | same | The change stream should drive the queue, the full refresh as backstop; keep the live pre-check and `landed_prefilter`. | §10. |
| 2026-10-16 | same | Host-local constraints, server-side caps, exact merge serialisation, a fleet `(item, step)` ledger, session affinity, eight dispatchers. | §5.2, §7, §8, §2. |
| 2026-10-16 | same | Auth: `whois` plus roster mapping plus an access-policy grant; no JWT. | §11. |
| 2026-10-16 | same | Nits: stopgap versions; a fleet-spanning worklist key; #12311/#12319 as hostable library code. | §2, §10.1–10.2, §13.5, §14. |
| 2026-10-16 | same | Minimal first slice: `fleet-dispatch serve`, two flagged workers, `claim` before the pre-claim, exit criteria. | §13.1 is that slice. |
| 2026-10-16 | Phase 1 build session, by agreement | Open question: should a `grace` refusal stall the claim? | Settled: `grace` is fail-open for that one call (today's forge-lease path) and does not count toward hysteresis. §5.3, §5.5, §9, §15.1. |
| 2026-10-16 | same | Open question: is the tailnet node name the `host_id`? | Settled: no. Each dispatcher entry carries an explicit node field; `whois` → node → `host_id`; unmapped nodes get `403`. §5.1, §11. |
| 2026-10-16 | Judge (changes requested at `c0af4bcf`) | §5.4 and §6 disagreed on a row missing from `live`. | One rule: rows end only by `refuse`, `release` or TTL; absence never ends a row (it races a grant made between heartbeat and spawn). §5.4, §6. |
| 2026-10-16 | same | §9 described the Phase 3 fallback. | Phase 1 fallback is today's local tick with a reduced budget; backstop-pace discovery is Phase 2 on. §9. |
| 2026-10-16 | same | `claim_lost_after_grant` and a fallback entry reason were not in #12449's contract. | Both are derived: refusals with `reason=claim_lost`; the entry reason only if #12450 records one on the fallback counter. §9, §12, §15. |
| 2026-10-16 | same | §8 used `roles_runnable` and missed `Completed` (#6352) and `FilingLock`/`FilingUnlock` (#6714). | Renamed to `roles_ok`; rows added (not dispatch signals, not moved). §8, §17.2. |
| 2026-10-16 | same | The node field's owners were unstated. | #12449's `fleet_store` loader reads it; the deployment-wiring change adds it to the fleet config. §13.1, §13.5. |
| 2026-10-16 | Phase 1 build | The node field was specified on dispatcher entries, but the dispatcher list is plain host ids. | Moved to an optional `tailnet_node` field on host records (the `dispatchers` list is unchanged), matching #12449. §5.1, §11, §13. |
| 2026-10-16 | same (recommended, all taken) | TTL value; grace end; `403`; duplicate claims; Phase 1 `not_eligible`; fallback exit timer; per-repo concurrency. | TTL = `resolve_lease_ttl_minutes() + 5` min; grace ends once every fleet-mode host has heartbeated; `403` fails open, logs `ERROR`, counts toward hysteresis; a same-host duplicate claim is an idempotent re-grant; Phase 1 `not_eligible` is `roles_ok` only; any failure resets the 5-min exit timer; exact per-repo concurrency considered and declined. §5.3, §5.5, §6, §7.3, §9, §15.1. |
| 2026-10-16 | Judge (changes requested at `d8b31aa3`, on #12465) | A claim from a row's own host for a different step was re-granted, rewriting the row's step and skipping the merge lock and `roles_ok`. | Only the same `(item, step)` is re-granted; a different step runs the full policy and, if granted, replaces the row under a new id. §5.3. |
| 2026-10-16 | Operator (on #12465) | Where the node field lives: `dispatch.dispatchers` objects would break the store's schema, render step, dashboard and shell readers, which take strings. | `dispatch.dispatchers` stays host-name strings; the node is `hosts[].tailnet_node` on the host record, joined by name. A dispatcher with no record or node is unresolved (`403`, startup warning). §5.1, §11, §13.1. |
| 2026-10-19 | Operator (attended session, #12864) | "this captain_cap is unwanted; the captain should offer the next important work (unless we are targeting a particular host because it ran an earlier stage) and limits should only be enforced on the crew node side" | The captain's `cap` refusal is removed; capacity is the worker's own request. `cap` stays in the wire enum as legacy. §1, §5.2, §5.3, §7.4, §11. |
| 2026-12-22 | Operator (`/fleet:decide` round `20261222-r47`, `r47-n07`, on #17576) | The write hold gates every claim, so a content-creation block stops merges, reviews and fixes that need no new content to start. Option `defer-write`: "Merge, review and fix steps start on the captain's claim and write the forge lease comment afterwards." | A claim that may start without its lease comment asks `defer_lease` and is granted `lease_deferred` through a closed gate, spending nothing; the worker writes the comment afterwards through `/v1/write-permit`. Builder claims stay gated. §5.3, §5.6; audit degradation in `lease-record.md`. |
| 2026-12-29 | Operator (attended session, on #18047) | "In fleet mode, rely on the captain's record for claims and stop creating a forge comment for each one." Option **a** of three (a reusable per-item comment edited per claim; or no code and a lower write budget). The builder still has to settle a captain restart, an unreachable captain, claimants outside fleet mode and the readers of released lease comments. | §1 item 4 amended; §6 names the hand-over and its review. Ruled order: readers first, then a config switch that stops the comments. First reader, claim reconciliation's liveness, and the read it uses, `/v1/held`: §5.7. |
