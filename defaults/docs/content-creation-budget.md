# The captain's content-creation budget (#17578)

GitHub throttles **content creation** per actor (the secondary rate limit that
answers "You have exceeded a secondary rate·limit and have been temporarily
blocked from content creation", the signature spelled with `·` as
`judge.md`'s table does). Every fleet host writes as the one dispatch
App, so the fleet's writes share one ceiling however modest each host is. On
2026-12-21 a burst offered about 600 content-creating writes in an hour (287
issue comments, 151 issue creations, 135 PR creations, 25 PR comments; a
pre-burst hour had about 30), GitHub blocked the writer identity, and no host
dispatched for about 30 minutes ([#17573](https://github.com/2AMLogic/loom/issues/17573)).

Two captain-side mechanisms keep the identity under that ceiling:

- **The fleet-wide hold** ([#17575](https://github.com/2AMLogic/loom/issues/17575),
  `fleet_dispatch/write_hold.rs`): the first host GitHub refuses reports it, every
  host's claim waits until `Retry-After` passes, and one probe write ends the
  hold.
- **The budget** (this document, `fleet_dispatch/write_budget.rs`): the captain
  grants a permit per writer identity at a rate the fleet store sets, below
  GitHub's ceiling, so the hold has nothing to react to.

Both sit behind **one gate** (`fleet_dispatch/write_gate.rs`): the hold comes
first, since it is GitHub's own answer, and only an open hold reaches the budget.

## The budget

A token bucket **per writer identity**, on the captain's monotonic clock, soft
state like everything else the captain keeps (a restart forgets it; the next
write finds a full bucket).

| | |
|---|---|
| Rate | `fleetDispatch.writeBudgetPerHour` in the fleet store's `config.defaults` (fleet-wide: every host writes as the one App, so the host tiers do not overlay it). Default `240`. |
| Ceiling | The rate is clamped to `1..=400`: GitHub's guidance for one actor is 500 content-generating requests an hour and 80 a minute, and the headroom is for the writes that ask for no permit. A zero, a non-integer or a value over 400 falls to the default or is clamped, and the captain's log says which. |
| Burst | A quarter of an hour's allowance, between 12 and 60: every roster host can claim at once after a captain roll, and a full bucket plus a minute's refill stays under 80. |
| Identity | One bucket, `fleet-writer`: claims, `next` offers and every `/v1/write-permit` request are charged to it. The request's `writer` (`app-<id>`, a bot's login) is logged but opens no bucket of its own, since the captain cannot tell another name for the dispatch App from a second actor (`write_budget::canonical_writer`). |
| Answer | `granted: true`, or `granted: false` with `reason` and `retry_after_s`: when a permit will be. |

Whatever the store sets, a full bucket plus an hour's refill stays under 500
and a full bucket plus a minute's under 80 (`no_rate_the_store_can_set_reaches_githubs_ceiling`).

### Two classes

| Class | Writes | Under contention |
|---|---|---|
| `verdict` | a claim's lease comment, a Judge verdict, a merge | **last to wait**: granted to the last permit |
| `proposal` | an Architect, Hermit or Guide proposal | **first to wait**: may spend only the upper half of the bucket |

A proposal queues once the bucket's level falls to its floor (the lower half),
while verdicts on the same identity are still granted, and a verdict queues
only when the identity really has nothing left. The refill serves verdicts
first; proposals flow again once verdict demand drops below the rate and the
level recovers past the floor.

## What asks for a permit

Operator direction (the operator's infra tracker, 2026-12-21): content-creating writes
should mostly go through the write Worker (`github-write`); a write that stays
direct is the exception. Worker routing is **not complete** — the `fleet-roles`
profile changes are still an operator ruling — so the table below lists what is
direct today, whether it now asks the captain for a permit, and whether it is
expected to move.

| Write | Where | Class | Asks now? | Expected to move |
|---|---|---|---|---|
| A step's **lease comment** (every claim begins with one) | `sweep_registry/step_spawn/lease.rs`, `cli/pr_lease.rs` | `verdict` | **Yes**, through `/v1/claim` itself: the gate takes a permit before the table grants and spends it on the grant. A claim with no permit is refused `write_queued` with `retry_after_s`, a free pass (no forge call). `next` offers stop the same way. | No — it is the forge's ownership record (#17576 may change when it is written) |
| A **verdict** comment | `scripts/post-verdict.sh` (`gh pr comment`) | `verdict` | No caller yet: `loom-daemon fleet-dispatch write-permit acquire --class verdict` is ready for it | Possibly, with #17576 |
| A **merge** | `scripts/merge-pr.sh` (`gh pr merge`) | `verdict` | No caller yet | No (needs `pull_requests: write`) |
| A **PR creation** | `scripts/create-pr.sh` (`gh pr create`) | `verdict` | No caller yet | No (the known hard case) |
| An **issue creation**: Architect / Hermit / Guide proposals, Curator filings, Builder issues, watchdog escalations, epics | `scripts/create-issue.sh` (`gh issue create`, behind the fleet filing slot #13918), `forge_create_issue.rs`, `watchdog/escalate.rs`, `epic_state.rs` | `proposal` | No caller yet: the filing slot is mutual exclusion, not a rate; `acquire --class proposal` fits beside it | **Yes**: proposals are the Worker's `create_issue` under the bounded-broker option |
| A **role's comment** on an issue or PR (Curator, Champion, a Doctor's note) | `scripts/post-comment.sh`; role agents' `gh issue comment` / `gh pr comment` through the `agent_gh` front (`agent_gh/write_span.rs`) | `verdict` | No caller yet: the `agent_gh` front classifies these writes already (#13170) and is the natural chokepoint | **Yes**: ordinary issue and PR comments are the Worker's under the bounded-broker option |
| **Reconciliation comments**: a re-anchored or unanchored verdict, a CI-gate recovery note, a dependency classification note, a claims-room drain | `claim_reconciliation/{verdict_invalidation,unanchored_verdict,ci_gate_recovery}.rs`, `dep_classify/apply.rs`, `fleet/drain_reset.rs`, `worktree_ops/gh.rs` | `verdict` | No caller yet | Possibly, with #17576 |

Everything else that writes is either **Worker-routed** — `complete_curation`,
`notify_cleared_blocker` and `apply_marker_edit` go through the `github-write`
broker (`fleet_curation_broker.rs`) under their own Apps — or **not
content-creating**: label edits (`gh issue edit --add-label`, `label_flip`),
issue and PR body edits, and every read. #17574 fixes the span-level
classification; until it lands, "content-creating" means what the 2026-12-21
telemetry counted: issue comments, issue creations, PR creations, PR comments
and reviews.

This is the captain's side of #17578, a first increment: the writers marked
"No caller yet" do not pass the gate, and #17578 stays open until they do.

So today the budget paces **claims**: every lease comment in fleet mode spends a
permit, and the fleet cannot claim faster than the rate. The other direct
writers above are not paced until they call `write-permit`; each is one line
before the write. Until then the budget's headroom (100 of the 500) and the
hold (#17575) stand between them and a block.

## The wire

`POST /v1/write-permit` — `{host_id, writer, class}` → `{server_epoch, granted}`
or `{server_epoch, granted: false, reason: write_held | write_queued,
retry_after_s}`, HTTP 200 either way (a refusal is an answer, never a failure).
Identity and `host_id` are checked as on every route (`403`), and a malformed
`writer` or `class` is `400`.

Every grant carries a `permit_id`. A caller whose write GitHub refused **must**
report it, whichever grant it was: that arms the fleet-wide hold. A grant made
while the hold's time has passed is the hold's **one probe write** (#17575), and
also needs its success reported. The caller answers with
`POST /v1/release` `{assignment_id: permit_id, outcome: success}` when the
write landed, or `POST /v1/refuse` `{assignment_id: permit_id, reason:
content_creation_blocked, retry_after_s?}` when GitHub refused it. Unanswered,
it lapses at the captain in 120 s like a probe claim.

`RefusalReason::write_queued` on `/v1/claim` is additive: an older worker reads
it as `other` and still refuses; an older captain never sends it.

## The worker's side

`loom-daemon fleet-dispatch write-permit acquire --class verdict|proposal
[--writer ID] [--wait-secs N]` asks and waits up to `N` seconds (default 30):
exit 0 when granted (printing the permit id), exit 0 and
nothing when fleet mode is off or the captain could not be asked (the write
goes unpaced, the fallback counted), exit 75 (`EX_TEMPFAIL`) when no permit
came: **the write must wait**. `write-permit done --permit ID --landed` (or
`--blocked [--retry-after-secs N]`) answers a permit. A re-ask waits as long as
the captain said; a time past `--wait-secs` exits 75 at once, and so does a
failed re-ask after a refusal.

`fleet_dispatch/write_permit.rs` is the library form (`acquire`, `done`) for a
caller in the daemon.

## Telemetry

- `/v1/write-permit` is a `loom.fleet_dispatch.call` span on both sides:
  `result` `granted` (with `reason` = the class) or `refused` with `reason`
  `write_held` / `write_queued` and `retry_after_s`.
- A claim refused `write_queued` is a `/v1/claim` span with that reason, and
  `loom.dispatch.reason` `captain_write_queued` on the worker's
  `loom.dispatch.step` span. It closes the host's draw for the rest of the
  tick, like `captain_write_held`: the identity is out for everyone.
- `loom.fleet_dispatch.refusals` gains `kind="permit"` beside `claim` and
  `refuse`.
- A probe permit's events are the hold's usual `write-hold` spans, its
  `permit_id` in place of an assignment id.

## Simulated replay

`write_budget::tests::replaying_the_burst_hour_queues_writes_and_draws_no_refusal`
offers the 2026-12-21 hour (598 writes in the burst's mix, issue creations as
proposals) to the budget at its default rate, against a GitHub that refuses at
80 a minute or 500 an hour, on a simulated clock. Writes land or wait and ask
again at `retry_after_s`; many wait, none is refused. The same hour without the
budget trips the simulated ceiling (`the_burst_hour_alone_trips_the_simulated_ceiling`).

The replay charges **every** write a permit, which is the state once all the
direct writers above call the gate. It does not show that today's fleet, where
only claims do, would stay under the ceiling.
