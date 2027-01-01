# ADR-0029: Unattended merge batches are Judge-reviewed candidates

## Status

Accepted as a design record (#17952, first child of #17951). **Nothing here is switched on.** The selection, construction and graph-check core exists (#17953, `loom-daemon/src/merge_pr/batch.rs`), and so does publication: one candidate per repository, member reservations, recovery and abort (#17954, `loom-daemon merge-pr batch-publish`, off unless `champion.mergeBatch` is set). Nothing lands a batch yet (#17955). The existing merge rules stay in force until the implementation lands, and no repository may enable batching without the further operator ruling in §7. This record grants no permission and changes no ruleset.

## Context

On a repository with slow CI, merging approved PRs one at a time can fall behind, and the backlog then stops new work (#17951). A **batch** merges several individually approved PRs into one **candidate** branch, tests it once, and lands it. Members are expected to be independent; they are grouped for throughput, not because they are related.

[ADR-0023](0023-combined-pr-consolidation-contract.md) covers **consolidation**: a small, related group of PRs that a caller combines on purpose. It does not define unattended selection, skipping a conflicting PR, replacing a candidate, or showing members as merged. This record defines those for batches.

## Decision

### 1. The candidate gets its own Judge verdict

[Operator ruling, 2026-12-29](https://github.com/2AMLogic/loom/issues/17952#issuecomment-8198195711) (round `decide-20261229T1805Z`, question `L-loom-17952`): option `candidate-review`, not `verified-members`.

- A batch lands only with a fresh Judge verdict on the combined candidate's **exact head**, from a Judge step that did not construct it.
- Member approvals decide which PRs may be selected. **They are not a substitute** for the candidate verdict.
- A rebuilt or otherwise changed candidate head needs a new verdict. No verdict is copied or carried over to another head (#9416 equivalence is not used).
- **Nothing waives this:** no config key, environment variable, label, flag, hold release, retry, resume or recovery step.
- Every ordinary PR, and every batch member, still needs its own Judge approval on its own exact head. A PR with no review of its own is never selected.

This overrides #17951 where it proposes that the batch PR needs no second review. To reverse the ruling, amend this ADR before any rollout.

### 2. Relation to ADR-0023

ADR-0023 is unchanged and still governs ordinary consolidation in full. A batch is a second kind of candidate with these rules:

| ADR-0023 rule | Batch rule |
|---|---|
| Candidate has its own verdict and CI (§3, §9) | **Same** (§1) |
| `loom:sequenced` reservations (§1) | **Same primitive**, `plan=batch-<8 hex>` |
| Holds, claims, existing reservation, order (E1–E7) | **Apply**, plus the batch exclusions in §4 |
| Related files and a recorded rationale (E8) | **Not required**; members need not be related |
| 4 components, 800 lines (E9) | Replaced by the batch bounds (§4) |
| Any construction conflict aborts (E10) | Replaced: skip the member (§5) |
| No `.github/workflows/**` edits (E4) | **Same**, checked per member and on the combined diff |
| Any push aborts the attempt (§3) | **Same.** A batch may then build a replacement by itself, within §8's bound |
| No automatic retry or bisection | Replaced: bounded replacement and attribution (§8) |
| Loom closes component PRs (§6) | Replaced: the forge must mark members **merged** (§9) |
| Ordering pass alone releases reservations on landing (§4) | **Same** |

### 3. Configuration

Batching is **off by default** and set per repository under `champion.mergeBatch`, resolved env > config > default like `champion.mergeMode`. With it off, behaviour is exactly today's.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Turn batching on |
| `minMembers` | `3` | Do not build a smaller batch |
| `maxMembers` | `8` (ceiling `50`) | Member bound |
| `maxDiffLines` | `1500` | Added plus deleted lines of the combined diff |
| `maxAgeHours` | `12` | Abort an unlanded batch after this long |
| `maxConsecutiveAborts` | `3` | Pause batching after this many aborts in a row |

The defaults are unmeasured starting values. `LOOM_MERGE_BATCH` can only turn batching off. An unknown key or an invalid value is an error: batching does not run.

| `enabled` | `champion.mergeMode` | Default branch | Result |
|---|---|---|---|
| false | any | any | Today's behaviour |
| true | `direct` | No `merge_queue` rule; merge commits allowed | Direct route |
| true | `queue` | `merge_queue` rule with method `MERGE`; `loom/merge-authorization` bound to the writer App | Queue route |
| true | `direct` | Has a `merge_queue` rule | Refused (it would need a bypass) |
| true | `queue` | No `merge_queue` rule | Refused |
| true | any | Squash or rebase would be used, rules unreadable, or a non-GitHub forge | Refused |

Batching is also refused while the fleet version floor (`loom_min_version`) is below the first batch-aware release, because an older daemon would treat the candidate as an ordinary PR and ignore member holds. "Refused" means no batch is built, the reason is reported, and ordinary per-PR merging continues under its existing rules.

The only landing method is a **merge commit**. Both routes use the existing merge paths; neither adds a merge call or a bypass actor.

### 4. Selection and size

A PR may be a member only if all of these hold on fresh reads:

- Open, non-draft, targets the default branch, not stacked, not already queued, and its head branch is in the same repository (the candidate's CI must not run fork code with the repository's secrets).
- `loom:pr` with a trusted verdict marker for the current head, and required checks successful on that head.
- No hold, claim, contradicting verdict label, `loom:ci-failure`, `loom:merge-conflict` or existing reservation.
- Every Champion criterion that would stop it merging alone passes, including merge-risk, critical-file, protected-file, ratification and release holds. **A PR that needs a human is never a member.**
- No change under `.github/workflows/**`.

Members are taken by priority (`loom:very-important`, `loom:important`, none), then PR number.

**Size.** The Judge must read the whole combined diff and approve the whole head, so both the member count and the combined line count are bounded. A member that would exceed either bound is left out. Member reviews are context for the candidate review, not a reason to sample it: a Judge that cannot review the whole diff posts no approval. The batches of about 50 that #17951 describes are not reachable at the defaults. Raising the bounds is a per-repository choice to be justified by measured review time and findings.

The candidate is also subject to every existing merge criterion, exactly as any PR.

### 5. Construction and conflicts

The base is the default branch tip, read fresh. For each selected member in order, construction merges the recorded head into the current tip as a new merge commit with parents `[previous tip, member head]`.

- The **expected tree** of each step is the mechanical merge of those two parents. It must not depend on host-local merge drivers, `rerere` or other local configuration (this repository's `merge=ours` driver is one such setting), and nothing is resolved by hand.
- **Base conflict** (the member alone conflicts with the base): leave it out and route it through the existing approved-PR conflict path (`loom:merge-conflict`).
- **Intra-batch conflict** (it conflicts only with earlier members): leave it out of this batch. No label or verdict changes; it is eligible again later.
- Fewer than `minMembers` left: no batch.

**Graph check.** From the candidate head, the first-parent chain back to the base is exactly one merge commit per member, second parents equal the recorded heads in order, each tree equals the recomputed mechanical merge, and nothing else is present. It is computed from git objects, never from the PR body, at construction, review and landing.

### 6. Evidence, and when authority is withdrawn

The candidate PR body records the batch: id `batch-<8 hex>` (SHA-256 over the base SHA and the ordered `number:head` pins), base SHA, members, expected trees and candidate head. It is a claim to be re-verified, read only from a trusted author.

| Evidence | Must be bound to | Stale or insufficient when |
|---|---|---|
| Base | The recorded base SHA | Direct: the tip differs. Queue: the base is no longer an ancestor of the tip |
| Member approval | The recorded member head | Head, label, verdict or hold state changed |
| Expected trees | The base and ordered heads | The graph check fails |
| Candidate head | The ledger | The live head differs |
| Candidate Judge verdict | A trusted verdict marker naming the candidate head | Missing, withdrawn, or for another head |
| Combined CI | Every required check on the candidate head (queue: also on the merge-group commit) | Failed, cancelled, timed out, missing, pending or unreadable |
| Reservations | This batch id on every member | Removed, voided or expired |

A **confirmed** change withdraws authority and aborts the batch: a member pushed, closed, made draft, unapproved, held, claimed, newly contradicted or newly caught by a §4 exclusion; a lost reservation; a changed candidate head or withdrawn candidate verdict; a moved base on the direct route; batching disabled; or `maxAgeHours` exceeded. A hold on the candidate itself is different: nothing lands and Loom leaves the candidate alone until a human releases or closes it, without applying the age bound.

**Unknown is not permission.** If any evidence is unreadable, nothing lands and nothing is concluded from a cached value. The batch waits, and aborts only on a later confirmed change or the age bound.

### 7. Landing, and the window that stays open

One landing gate re-reads or recomputes every row of §6 immediately before the merge is requested.

**Direct route.** After the gate, `merge-pr.sh` merges the candidate with its head pinned, so the forge refuses a changed candidate head. GitHub's merge call cannot pin the base or a member. A base move, member hold or member push between the final read and the merge does not stop it.

**Queue route.** The candidate is enqueued as **one entry** through the existing handoff, with its grant bound to the candidate head. Members are never enqueued.

- **Base drift** needs no new verdict because the candidate head is unchanged. The merge group tests the candidate on the current base and any entries ahead, and that group commit's checks must pass.
- **Member drift** is not visible to today's group check, which reads only queue entries. It must treat a batch entry as carrying its members: run the graph check and evaluate the candidate **and every member**, concluding last, with unknown as failure. The queue paths must also refuse a reserved member; today their authorization facts do not read `loom:sequenced`.
- **Withdrawal** of any member revokes the candidate's grant, re-fails every live group containing it, then dequeues it.

**Check-to-merge window.** GitHub can merge a fully green group between the final evaluation and a withdrawal reaching it, and a withdrawal can fail while the status API is unreachable and the dequeue fails. No Loom step closes this (`INVARIANT_FULLY_DEMONSTRATED` is `false`), and with a batch it exposes every member at once.

**Activation is therefore blocked on both routes.** The guarantee "a member whose authority was withdrawn before the merge never lands" cannot be met by either. Enabling batching in a repository needs an explicit operator ruling that names the repository and route and accepts that window, recorded before the pilot (#17960). Neither the 2026-12-29 ruling nor the single-PR queue pilot acceptance (#10257) does so. A new permission, bypass or ruleset change needs its own operator approval as well. Without these rulings, batching stays off.

### 8. Lifecycle and recovery

**One batch in flight per repository, across hosts.** The candidate branch has one fixed name, `loom/batch/<default-branch>`, created with a push that succeeds only if the ref does not exist. That atomic create is the lock; `champion.mergeConcurrencyPerRepo` and peer counts are not. All state is on the forge, so any host can resume. Every step re-reads it, and ref deletion is conditional on the SHA just observed. A ref with no PR after 30 minutes is deleted. If the forge deletes the ref on merge, the next construction first finishes any merged, unreconciled batch.

```text
constructing -> open (awaiting verdict + CI) -> approved -> landing -> landed -> reconciled
any state before landed -> aborted
```

| Event | Action |
|---|---|
| Push to the candidate or any member | Abort. A replacement includes a pushed member only after its new head is approved |
| Hold or approval removed on a member | Abort; the replacement excludes it |
| Base moves | Direct: abort and rebuild. Queue: continue |
| Candidate conflicts with the base | Abort; the next construction applies §5, routing any member that conflicts on its own |
| Judge rejects the candidate | Abort |
| A required check fails on a completed run | Attribute (below), then abort |
| Run cancelled, timed out, lost to infrastructure or otherwise inconclusive | **No member verdict.** Rerun in place once, then abort with no exclusions |

**Abort**, idempotent and in order: on the queue route revoke, re-fail and dequeue; close the candidate; release only this batch's reservations; cancel superseded **PR-branch** runs for that candidate head; delete the ref. A candidate is never repaired in place. A replacement is a new head, so it needs new CI and a new verdict.

**A rejected candidate** changes no member's label or approval. Judge findings stay on the candidate and are linked from the members they name; a member's verdict changes only by a Judge verdict on its own head. So that the same set is not retried, its members are not batched again until their heads change. They remain ordinary PRs.

**Failure attribution.** A member is a confirmed culprit only when a completed run of the base plus that member alone fails the required check and a completed run of the base passes it. Diagnostic runs use branches that are never landable candidates, hold the batch slot, and number at most `2 × ceil(log2 members)`. A passing subset is not a verdict: it lands only as a new candidate. A confirmed culprit goes to `loom:changes-requested` with the evidence; the others are released and eligible. If nothing is confirmed (an interaction, a flake, or the bound), no member is labelled and that set is treated like a rejected candidate. A red base attributes nothing and pauses batching.

After `maxConsecutiveAborts`, batching pauses for `maxAgeHours` and says so once. Ordinary merging continues throughout, and non-members are never held.

**Automation must leave batches alone.** The ordering pass treats `batch-` reservations like `cons-` ones (not retired as automatic ordering, not stall-released). Candidates are excluded from the ordering pass, Doctor queues, stale-PR routing and batch selection; a candidate dropped by the queue follows the table above.

### 9. Verifying the landing

Reconciliation is resumable and idempotent, and finishes before the ref is deleted. After confirming that the candidate merged:

1. **Reached the default branch:** on a fresh fetch, each recorded member head and its construction merge commit are ancestors of the tip. Also check that the landed base and member heads are the recorded ones; report any difference left by the §7 window.
2. **Marked merged:** the forge reports each member PR as merged. If it does not within a bounded wait, report it and ask the operator. Loom never closes a member and calls that merged. A member pushed after landing began stays open with its new commits.
3. **Linked issues:** for each member with a valid closing reference, confirm its issue closed, or close it through the existing reference analysis and issue-close gate. Partial increments and unmet acceptance criteria stay open. The candidate body carries no closing keywords.
4. **Bookkeeping:** the existing post-merge steps run once per member.
5. **Revertible:** each member has its own merge commit whose second parent is its head, so `git revert -m 1 <that commit>` reverts it. A later member may depend on it, so the revert is not guaranteed to apply cleanly.

### 10. Started merge-group runs

Cancelling a started merge-group run, even a provably obsolete one, **would need a policy exception, and none has been granted**. [`ci-principles.md`](../../defaults/docs/ci-principles.md) rules 2 and 11 and the `merge_group_ci::main_cancel` lint stand. Loom cancels no `merge_group` run, including a queued one, which could start during the request. It may dequeue a candidate and cancel superseded `pull_request` runs after verifying the run belongs to that candidate head. #17958 is limited to this until an operator rules otherwise.

### 11. Implementation

All new logic is Rust in `loom-daemon`: selection, construction and graph check (#17953), one candidate per repository with recovery (#17954), landing and reconciliation (#17955), attribution (#17957), obsolete-run cleanup (#17958), build back-off and measurement (#17959), and the attended pilot (#17960). Measurement covers at least batch size, skips and aborts by cause, review time and findings, CI time and PRs merged per hour.

## Consequences

### Positive

- Several approved PRs can share one review and CI cycle while keeping their own history and revert unit.
- Ordinary merging and consolidation are unchanged, and it is always available when a batch cannot proceed.

### Negative

- The candidate review costs a Judge step and bounds batch size well below what #17951 asked for.
- One member's push or hold discards the batch's CI and verdict. On a busy `direct` repository, base movement may abort many batches.
- One bad member can push a whole set back to per-PR merging.
- Neither route can be enabled without a further operator ruling.

## Alternatives Considered

- **Verified members:** land on member approvals plus the graph check, with no candidate verdict. Rejected by the operator ruling.
- **Raise ADR-0023's limits and reuse consolidation:** its eligibility, abort and closure rules describe a different operation.
- **Use the per-repository merge concurrency setting as the lock:** it can exceed 1 and peer counting is best effort.
- **Direct merge past a merge queue with a bypass actor:** a new permission that removes the group check.
- **Repair a candidate in place:** the changed head would carry reservations and a verdict that no longer describe it.

## References

- #17951 (tracker), #17952 (this record), #9063, #9378 (reservation gate), #9978, #10255, #10256, #10257 (merge queue), klayout-tools#11415 (a manual batch whose members GitHub marked merged; not tested under a queue)
- [ADR-0023](0023-combined-pr-consolidation-contract.md), [ADR-0022](0022-merge-commit-default.md)
- [Merge-queue authorization](../../defaults/docs/merge-queue-authorization.md), [merge-queue CI](../../defaults/docs/merge-queue-ci.md), [CI principles](../../defaults/docs/ci-principles.md)
