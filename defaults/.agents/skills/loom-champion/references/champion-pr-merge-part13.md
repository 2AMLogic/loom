<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/champion-pr-merge.md for skill loom-champion.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

> **Part 13 of 13** of [`champion-pr-merge.md`](./champion-pr-merge.md).

## Capped-PR Recovery Pass (`loom:blocked` + `loom:changes-requested`)

**Scope**: open PRs carrying **both** `loom:blocked` and `loom:changes-requested`. This is the parked state `/loom-sweep` writes when a PR exhausts `sweep.max_doctor_cycles` (`PR #P blocked: doctor cycle exhausted after <k> Doctor→Judge round(s); human attention required`). Without this pass that state is **terminal for automation** — the work-finder skips blocked items and Mode C pre-flight skips blocked PRs — so a PR whose Doctor was making real, distinct progress is never reconsidered (issue #4574, PR #4543 incident, 2026-07-30). (Whoever applies this park should also record it as a park record — see `.loom/docs/park-record.md`.)

This pass **never merges or closes anything**. For each parked PR it makes exactly one of three decisions, each with a mandatory rationale comment: **grant one more Doctor→Judge cycle**, **keep parked**, or **recommend closing** (routed to the operator). Run it after the auto-merge queue has been drained — it is the lowest-priority Champion work.

### Step 1: Find capped PRs

`gh pr list` ANDs repeated `--label` values, so this returns exactly the parked set:

```bash
# Cached ("$GH_READ") — queue discovery; each parked PR is re-read live
# before any action is taken on it. Operator holds: champion-common.md "Hold set".
OP_HOLDS=$(loom-daemon labels list --property operator_gate --with-retired 2>/dev/null || echo loom:operator); export OP_HOLDS
"$GH_READ" pr list \
  --label "loom:blocked" \
  --label "loom:changes-requested" \
  --state open \
  --limit 500 \
  --json number,title,updatedAt,labels,comments \
  --jq '($ENV.OP_HOLDS | split("\n")) as $o | .[] | select(any(.labels[]?.name; . == "loom:frozen" or IN($o[])) | not) | "#\(.number) \(.title)"'
```

**A Champion-held PR (a standing trusted hold marker, #11861) is the
human's**: only a human releases its `loom:blocked`. If it also hit the
Doctor-cycle cap (a trusted `<!-- loom:doctor-cycle-cap -->` comment, or a
legacy `doctor cycle exhausted` line, after the hold), Doctor no longer works
it. Route it to the operator inbox once per cap episode (#11905, #17616); never remove
`loom:blocked`, never grant a cycle, skip the steps below:

```bash
REC="<!-- champion:capped-hold-recommendation -->"  # a human may remove loom:operator
# Once per cap episode, read off the trusted thread (#17616): `route` on a
# first cap, and again when Doctor was admitted since the last routing (an
# operator grant, a fresh hold notice) and the PR is capped again. The verb
# re-reads the live PR, so one released, frozen, closed or routed since
# discovery answers `ineligible`. Any other answer, an unread thread or an
# older loom-daemon writes nothing.
#
# One pass at a time (#17616): interval passes overlap, and two can read
# `route` before either writes. The PR's Champion lease covers the decision,
# both writes and the recovery: the answer is read again under it, a refused
# claim (a peer holds it, or the leases were unreadable) writes nothing, and
# the lease is released on every path. `--step` makes the claim verified: one
# whose order cannot be read back after its POST is withdrawn and refused.
WATCH="${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}"
if [ "$(loom-daemon champion-hold capped-routing --pr "$PR_NUMBER")" = route ] &&
  loom-daemon lease pr claim "$PR_NUMBER" --role champion --step champion_merge --watch-pid "$WATCH" >/dev/null; then
  ROUTING_RC=0
  if [ "$(loom-daemon champion-hold capped-routing --pr "$PR_NUMBER")" = route ]; then
    # Label first: a failed label write leaves no marker, so the next pass
    # retries. A comment that fails or is deferred (exit 75) may still have
    # landed (a lost response), so the label is never taken back blind. The
    # daemon re-reads the thread and the label's events: only `stray-operator`
    # (the fleet applied it and no routing answers this episode) takes it off,
    # so the query above selects the PR again. Any other answer, a failed read
    # included, leaves the label alone.
    gh pr edit "$PR_NUMBER" --add-label "loom:operator" &&
    { ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$REC
**Champion: Held PR at the Doctor-cycle cap**

<WHY_DOCTOR_CANNOT_FINISH_IT> A human should review it, close it, remove both \`loom:blocked\` and \`loom:operator\` to release the hold, or grant **one scoped Doctor cycle**: comment \`<!-- loom:doctor-cycle-grant head=<sha> -->\` (the PR's current head) followed by the scope, and the daemon admits exactly one Doctor pass at that head (\`label-state-machine.md\` → \"The operator's one-cycle Doctor grant\"). Removing only \`loom:operator\` clears the inbox item and releases nothing.

---
*Automated by Champion role*" || {
      case "$(loom-daemon champion-hold classify --pr "$PR_NUMBER" 2>/dev/null)" in
        *" state=stray-operator "*) gh pr edit "$PR_NUMBER" --remove-label "loom:operator" ;;
      esac
      false; }; }
    ROUTING_RC=$?
  fi
  loom-daemon lease pr release "$PR_NUMBER" --role champion --watch-pid "$WATCH" >/dev/null
  [ "$ROUTING_RC" -eq 0 ]
fi
```

**The query skips any PR with an operator hold**: it is already routed to a human. Process the rest oldest first.

**Why a held PR is routed again.** An operator's grant or a fresh hold notice
admits Doctor once more, and a blocking review then parks the PR under a new
cap record. That is a new episode and gets one routing: the grant close puts
`loom:operator` back when the consumption took it off (the receipt reads
`routing=removed`, then `routing=restored`), and this pass routes it when the
label was already off (`routing=kept`). On a re-route,
`<WHY_DOCTOR_CANNOT_FINISH_IT>` names what capped the PR this time (the
blocking review that ended the granted cycle, or the cap under the new hold).
A second cap record for the same park, and a human's removal of
`loom:operator`, never cause another routing. Neither does a second pass that
read `route` at the same moment: the block holds the PR's Champion lease from
its second read to its last write, so the later pass finds the episode routed.

**The one-cycle grant is a human's to give** (#17447). On a held capped PR the
recommendation above names it beside release and closure: an operator comments
`<!-- loom:doctor-cycle-grant head=<sha> -->` followed by the scope, and the
daemon's step engine admits exactly one scoped Doctor pass at that head,
reserving the grant under the Doctor lease and spending it when Doctor launches. Champion never writes that marker
(an automation identity's grant is not one), never removes the `loom:operator`
a grant supersedes (the consumption does), and needs no step of its own when a
grant stands: the PR is Champion's again only once the pass is over.

Two more entry guards, checked against the thread in Step 2 before any decision is made:

- **Only PRs parked by the Doctor-cycle cap are in scope.** The label pair alone is not proof. If the history shows no cap block (no `<!-- loom:doctor-cycle-cap -->` comment or `doctor cycle exhausted` line, or fewer than two Judge rejections), this PR was blocked for some other reason — keep it parked and say so.
- **A human hold is authoritative.** If a human comment holds the PR — instruction-shaped phrasing such as `hold until`, `wait until`, `defer`, `not before`, `do not start` (not a bare `hold`/`wait` substring, mirroring the sweep's explicit-hold convention) — never grant. Keep it parked, quoting the hold.

### Step 2: Read the full rejection history

```bash
PR_NUMBER=<number>
gh pr view "$PR_NUMBER" --comments
```

Read the **whole** thread (the post-mortem view is why this decision lives here, not in the sweep that parked it). Identify:

- Every Judge rejection (Judge rejections start with `❌ **Changes Requested**`), in order.
- The Doctor work between them (fix comments, pushed commits) — evidence that a previous rejection's defects were actually addressed.
- Any prior grants from this pass, marked `<!-- champion:capped-pr-grant -->`:

```bash
# How many extra cycles this pass has already granted (0 for a first-time decision).
# `startswith`, not a bare substring match — a comment that merely quotes
# this marker while discussing a grant must not be double-counted as a
# genuine grant (#5371).
PRIOR_GRANTS=$("$GH_READ" pr view "$PR_NUMBER" --json comments \
  --jq '[.comments[] | select(.body | startswith("<!-- champion:capped-pr-grant -->"))] | length')
```

The two comments the decision turns on are the **latest** Judge rejection and the **immediately preceding** one.

### Step 3: Apply the forward-progress test

This is the **same test** as the sweep's in-sweep distinct-defect exception ([Doctor-cycle cap](../../loom-sweep/references/sweep-execution-model-part2.md#doctor-cycle-cap-sweepmax_doctor_cycles-issue-3668) → "Distinct-defect exception"), applied at a different decision point: periodic, post-mortem, with the full history instead of the dying sweep's local context.

**Grant only when ALL of these hold:**

1. There are **at least two** Judge rejections to compare (nothing to compare = no grant).
2. The latest rejection names defects **demonstrably distinct** from the previous rejection's defects: the previous defects are not re-raised, the Doctor's fix for them visibly landed, and the new findings were reachable only *because* that fix landed. Judge saying so explicitly ("the Doctor made real progress") is strong evidence.
3. The new defects look **fixable by one Doctor cycle** — a bounded code change, not a design disagreement or a scope renegotiation.
4. Read as a whole, the chain is **converging**: each earlier grant also produced fresh progress, and the defect list is not migrating around the same area with no end in sight.

**Never grant when:**

- The latest rejection **re-litigates** a defect already named in a prior rejection — the same underlying disagreement restated, even in different words. This is thrash, exactly what the cap exists to stop, and it stays parked no matter how many grants preceded it.
- The comparison is **ambiguous** — the rejections partly overlap, or the comments do not make clear whether the prior fix actually landed. **Ambiguity is not a grant**; fall through to keep-parked (or recommend-closing).
- The rejection is about the **approach** rather than the implementation — no number of Doctor cycles fixes a wrong design.
- The chain is long and each round buys less than the one before it, even if every individual step technically moved forward. Park it and say so.

**No hard grant cap.** Champion may grant repeatedly across ticks as long as *each* new rejection shows fresh forward progress. The anti-thrash guarantee comes from applying this test **every round**, not from a counter — so do not add one, and do not treat a high `PRIOR_GRANTS` as automatic grounds for either granting or parking. The `<!-- champion:capped-pr-grant -->` comments are the audit trail that makes a long chain reviewable at a glance.

**No double-grant with the sweep-side exception.** A PR reaches `loom:blocked` only *after* the sweep's single-use grace cycle was consumed or inapplicable, so this pass never stacks on it; neither caps the other.

**Checkpoints are not this pass's business.** Do not write `.loom/sweep-checkpoint/` state: the terminal rejection left the last `doctor-done` checkpoint and its `attempt`, so the next Doctor cycle increments from there and the escalation ladder keeps progressing across grants.

### Step 4a: Outcome — grant another Doctor cycle

A scoped operator grant controls recovery at its granted head and its handback
head, including a sweep park with no Champion hold or inbox label. Read the
live grant state before applying the forward-progress exception.

Remove **only** `loom:blocked`. `loom:changes-requested` stays, and it is what routes the PR back to Doctor via the normal flow (the fleet role runner, or the next `/loom-sweep --prs` at C1b). Do **not** add `loom:pr` or `loom:review-requested`, and do not dispatch anything yourself — there is no new dispatch surface here.

```bash
PR_NUMBER=<number>
GRANT_MARKER="<!-- champion:capped-pr-grant -->"
# PRIOR_GRANTS from Step 2 (0 on a first-time decision).

# Only an affirmative live read permits this automatic grant.
if RECOVERY=$(loom-daemon champion-hold capped-recovery --pr "$PR_NUMBER") && [ "$RECOVERY" = eligible ]; then
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$GRANT_MARKER
**Champion: Extra Doctor Cycle Granted**

Parked at the Doctor-cycle cap; the latest rejection shows forward progress, so it is returned to the Doctor→Judge flow for one more bounded cycle.

- **Previous rejection**: <DEFECTS_NAMED_IN_PRIOR_REJECTION>
- **Latest rejection**: <DEFECTS_NAMED_IN_LATEST_REJECTION>
- **Why this is forward progress**: <WHY_THE_LATEST_DEFECTS_ARE_DISTINCT_AND_ONLY_REACHABLE_AFTER_THE_PRIOR_FIX_LANDED>
- **Grants so far on this PR (including this one)**: $((PRIOR_GRANTS + 1))

Removing \`loom:blocked\`; \`loom:changes-requested\` stays, so Doctor picks this up on the normal path. If the next rejection re-litigates a defect already raised here, this PR parks again regardless of history.

---
*Automated by Champion role*"

  # Remove ONLY loom:blocked — never touch loom:changes-requested here.
  gh pr edit "$PR_NUMBER" --remove-label "loom:blocked" &&
    echo "Granted an extra Doctor cycle on #$PR_NUMBER (loom:blocked removed)"
else
  echo "Keeping #$PR_NUMBER parked: operator cycle active or grant state unavailable."
fi
```

A granted PR leaves the parked set at once, so this outcome is self-idempotent.

### Step 4b: Outcome — keep parked

Comment the **specific** reason a human is still needed (not a generic "still blocked"), and change no labels. Because the parked PR stays in the query, the verdict is guarded per rejection **episode** — skip while a keep-parked verdict already covers the newest rejection — so the 10-minute cron does not re-post the same verdict every tick while a genuinely new rejection still gets a fresh decision:

```bash
PR_NUMBER=<number>

# Per-episode idempotency key: the newest Judge rejection comment. Champion's
# own capped-PR comments are excluded from the match so this pass's output can
# never become its own key (which would re-post forever).
LATEST_REJECTION_ID=$(gh pr view "$PR_NUMBER" --json comments \
  --jq '[.comments[]
         | select((.body | contains("champion:capped-pr")) | not)
         | select(.body | test("Changes Requested"; "i"))]
        | last | .id // "none"')
# The key written into the marker is informational only — suppression never
# matches on its spelling (#13903, #13880): on gf180-parasynth#647 four passes
# keyed on four spellings of one head SHA, so the exact-match guard never fired
# and five identical verdicts landed on one rejection. Prefer the rejection id
# printed by the command above (`none` when there is no rejection) for the
# audit trail.
PARK_MARKER="<!-- champion:capped-pr-parked:$LATEST_REJECTION_ID -->"

# Key-spelling-tolerant guard (#13903) — this is the ONLY suppression guard.
# Skip if ANY comment starting with `<!-- champion:capped-pr-parked:` was
# posted at or after the newest Judge rejection's last EDIT time (REST
# `updated_at`: `gh pr view --json comments` has no edit time, and an edited
# rejection with changed findings must still get a fresh verdict). A rejection
# newer than every park marker never matches. There is no separate exact-key
# arm: an edit does not change a comment's id, so a correctly-keyed marker
# still matched `PARK_MARKER` verbatim after a rejection edit and
# re-suppressed the fresh verdict the episode check had correctly cleared
# (removed in the #13968 review).
# `startswith`, not a bare substring match — a later comment quoting the
# marker in prose must never be mistaken for a park marker and wrongly
# suppress the real post (#5371).
# The read is uncached `gh api --paginate` on purpose: it needs REST
# `updated_at` (edit time), which the cached `gh pr view` read cannot see,
# and Champion's 10-minute cron draws on the independent REST pool, which
# has headroom.
# `$rejected` takes `updated_at | max` across ALL rejections, deliberately
# NOT the key's `last`: an older rejection edited today also opens a fresh
# episode, which errs toward posting — do not "align" the two selectors.
# No rejection in the thread at all ($rejected == null — a PR parked without
# any Judge rejection, where the marker key reads `none`): no new episode can
# start, so ANY existing park comment suppresses and none has posted yet
# allows one. Without this arm the whole guard is false on such PRs and the
# 10-minute cron re-posts the same verdict every tick (#13880, observed shape:
# gf180-parasynth#534).
PARKED_SINCE_REJECTION=$(gh api --paginate "repos/{owner}/{repo}/issues/$PR_NUMBER/comments" --jq '.[]' \
  | jq -s '([.[]
             | select((.body | contains("champion:capped-pr")) | not)
             | select(.body | test("Changes Requested"; "i"))
             | .updated_at] | max) as $rejected
           | any(.[]; (.body | startswith("<!-- champion:capped-pr-parked:"))
                      and (($rejected == null) or (.created_at >= $rejected)))')

if [ "$PARKED_SINCE_REJECTION" = "true" ]; then
  echo "Keep-parked verdict already posted for #$PR_NUMBER on this rejection — skipping"
else
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$PARK_MARKER
**Champion: Keeping This PR Parked**

Reviewed the rejection history against the forward-progress test; no qualifying Doctor cycle.

- **Reason**: <SAME_DEFECT_RE_LITIGATED | AMBIGUOUS_COMPARISON | ONLY_ONE_REJECTION | CHAIN_NOT_CONVERGING | APPROACH_DISAGREEMENT | NOT_CAP_PARKED | HUMAN_HOLD>
- **Specifics**: <WHICH_DEFECT_REPEATS_ACROSS_REJECTIONS_OR_WHAT_IS_UNCLEAR>
- **What a human needs to decide**: <THE_SPECIFIC_JUDGMENT_AUTOMATION_CANNOT_MAKE>
- **How this park releases** (no new Judge rejection can land on a parked PR, so nothing re-opens it by itself):
  - **Inherited-CI park only** — the verdict was a CI-only rejection AND every red check on the head fails the same way on the PR's merge base while being green on the default branch: once the default branch's required checks are green, the daemon's CI-gate recovery pass merges the recovered default branch into this PR's branch (a merge commit, never a force-push) and returns the PR to review once the new head's checks are verified exactly green (#10178, #14813). If that update conflicts, the PR is handed to Doctor's conflict lane (\`loom:merge-conflict\`) instead.
  - **Every other reason above** — release needs exactly the condition or decision the Reason/Specifics lines name: a human decision for \`HUMAN_HOLD\`, a qualifying forward-progress record for the cap reasons. State that condition here; do not promise a re-evaluation that cannot happen.

Labels unchanged (\`loom:blocked\` + \`loom:changes-requested\`).

---
*Automated by Champion role*"
  echo "Kept #$PR_NUMBER parked (rationale posted)"
fi
```

### Step 4c: Outcome — recommend closing (route to the operator)

Use this when the history shows the **approach itself** is not viable — repeated rejections on the design, a superseded change, or a PR whose premise a merged change invalidated. **Champion is the router here, not the closer**: do not close the PR. File a ranked decision with `loom-daemon operator-decision apply` (adds `loom:operator`; a genuine human ruling is needed here, not a self-clearing wait; see `.loom/docs/label-state-machine.md` → "Routing to a human"), keeping `loom:blocked` + `loom:changes-requested` so the PR leaves the automation queue for good — Mode C pre-flight skips `loom:blocked` PRs and Doctor's queue excludes them — and state the recommendation plainly for the human.

```bash
PR_NUMBER=<number>
CLOSE_MARKER="<!-- champion:capped-pr-close-recommended -->"

# Cached ("$GH_READ") — idempotency-marker grep.
# `startswith`, not a bare substring match — a later comment quoting this
# marker in prose must never be mistaken for the recommendation's own
# comment and wrongly suppress the real post (#5371).
if [ "$("$GH_READ" pr view "$PR_NUMBER" --json comments --jq "[.comments[].body] | any(startswith(\"$CLOSE_MARKER\"))")" = "true" ]; then
  echo "Close recommendation already posted for #$PR_NUMBER — skipping"
else
  # Options (operator-decision.md): close this PR / return it to the recovery pass.
  loom-daemon operator-decision apply "$PR_NUMBER" --input /tmp/decision-"$PR_NUMBER".json \
    && ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$CLOSE_MARKER
**Champion: Recommending Closure — Operator Decision Required**

Parked at the Doctor-cycle cap; the approach, not the implementation, looks non-viable. Ranked options are in the body.

- **Rejection history**: <SHORT_SUMMARY_OF_THE_ROUNDS>
- **Why more Doctor cycles will not help**: <WHY_THE_APPROACH_NOT_THE_IMPLEMENTATION_IS_THE_PROBLEM>

---
*Automated by Champion role*"
  echo "Routed #$PR_NUMBER to the operator with a close recommendation"
fi
```

**Never** `gh pr close` from this pass, and never close the PR's linked issue — a still-pending human decision is routed, not resolved.

---

## PR Auto-Merge Batch Processing

**Process all qualifying PRs in one iteration — drain the full queue.**

Evaluate `loom-daemon pr-queue --role champion` rows in order (`.loom/docs/pr-planning.md`). Continue past holds and CI/dependency waits.

After each completed/skipped PR, refresh the queue and take the next unvisited row; keep a per-pass visited set. Continue past individual merge failures.

**Congestion signal, report-only.** At the start of the pass, run
`loom-daemon forge pr-congestion` from the repo root and copy its verdict
line into the pass summary — measurement only, never a merge-order input.
Full policy: `.loom/docs/pr-congestion-signal.md`.

**Priority PRs first (`loom:very-important`, then `loom:important`, #11103).** The shared queue puts them
ahead of interactive work, then ordinary work (oldest first within each class). Priority changes order only: all
Safety Criteria, the Verdict-State Janitor, and every hold (merge-risk,
critical-file, `loom:operator`, `loom:blocked`, `loom:frozen`) apply unchanged. A priority
PR that passes is merged this pass. A priority PR on a hold stays held and is
never merged — it is listed first in the hold digest (Step 1 sorts it to the
top, marked ⭐). A failed merge (exit 1, not the 3-7 re-queues below) on a
priority PR is retried **once** this pass; if that fails too, post the "Merge
Failed" comment with the concrete refusal and do
not retry it again this pass. A PR's priority label is copied from its issue; set priority on the issue.

The **Capped-PR Recovery Pass** drains the same way (oldest first, one decision per parked PR, continue past individual failures), but only after the `loom:pr` merge queue is empty — merging approved work always outranks reconsidering parked work.

---

## Error Handling

If the merge fails for any reason:

1. **Capture error message**
2. **Add comment to PR** with error details — **once per head** (#11932)
3. **Do NOT remove `loom:pr` label**
4. **Report error in completion summary**
5. **Continue to next PR** (don't abort entire iteration)

The comment, marker-guarded: `merge-failed-marker` prints the marker only
while no trusted notice for this head stands; otherwise nothing is posted.

```bash
PR_NUMBER=<number>
HEAD_SHA=$(gh pr view "$PR_NUMBER" --json headRefOid -q .headRefOid)
MF=$(loom-daemon champion-hold merge-failed-marker --pr "$PR_NUMBER" --head "$HEAD_SHA") &&
./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$MF
**Champion: Merge Failed**

Auto-merge failed:

\`\`\`
<ERROR_MESSAGE>
\`\`\`

This PR met all safety criteria but the merge operation failed. A human will need to investigate and merge manually.

---
*Automated by Champion role*"
```

### Exception: exit codes 3-7 — not merged, re-queue, not a failure (#5579, #8896, #10256)

Never the failure exit **1**; each means "the merge did not happen":

- **3** — the head moved between the fresh head-SHA read and the merge call.
- **4** — retired (#12063 slice 1): `merge-pr.sh` no longer re-dates checks, so
  it never emits 4. Still re-queued if seen, for mixed versions mid-roll.
- **5** — a required status check is missing or pending on this head (#10688), or
  the forge refused the merge call over a pending/red one (#12063). Nothing
  waits; re-queuing is cheap. On a base that requires up-to-date branches
  (#17231) the script may first have updated the PR branch from base once;
  the verdict carries across that clean merge (#9416), so the next pass merges
  the new head once its checks are green.
- **7** — If `merge-pr.sh` ran, the sequencing guard reported
  `LOOM-SEQUENCED-HOLD` (#11330). Use `reason=sequenced_hold` only when the
  signal names this PR and a numeric predecessor. Step 3 also returns 7
  when `merge-queue step` gives no direct verdict (#10256). QUEUED / DROPPED / HANDED-OFF /
  MERGED is the queue working; anything else (UNDETERMINED, REFUSED, bad mode,
  a too-old `loom-daemon`) is a **stall** Step 3 already surfaced
  (`CHAMPION-MERGE-QUEUE-STALL`, #10628): name it in the summary, no error.
  One REFUSED result is not a stall: `reason=broker_unavailable` (#16588),
  which Step 3 surfaces as `CHAMPION-MERGE-QUEUE-BROKER-UNAVAILABLE` — this
  session's checkout cannot resolve or probe the status broker the repository
  requires, so nothing was granted, posted or enqueued and no PR notice is
  posted. The step ends `requeued` with `reason=broker_unavailable`
  (`champion-targeted.md`), never an unspecified skip.
- **9** — Step 3's `CHAMPION-PIN-MISSING` (`--pr N`, #11859, #11861): the block
  lacked the `EXPECTED_HEAD` its live pin names, so nothing ran. The pin was
  lost, not the merge.
- **10** — Step 3's `CHAMPION-HOLD-SKIP` (#11932): not `state=clear`, so no
  merge attempt (a hold or another actor's park).

**Do not follow the 5 failure steps above for any of these outcomes:**

- Do **not** post "Merge Failed": the PR is still Judge-approved.
- Do **not** count it as an error in the completion summary.
- Leave `loom:pr`, move on. A later pass re-evaluates its safety criteria
  (`updatedAt`, CI) first.

**`loom:pr` left after exit 3 does NOT carry the approval to the new head
(#5686)**: the next pass's Verdict-State Janitor Part 2 resolves it; never
re-merge on a later tick without it. Exits 6-7 move no head; a 5 moves it only
when `merge-pr.sh` itself updated the branch from base on a strict base
(#17231).

**No exit code at all (#9096) is different**: the silence above assumes an
outcome to be silent about. A killed call (no `CHAMPION-MERGE-OUTCOME`
sentinel), once a re-read confirms it is not merged, gets one head-keyed
**"Champion: Merge Outcome Unknown"** notice (`champion:merge-outcome-unknown`),
never "Merge Failed" (an unobserved error that parks a mergeable PR on a
human), and re-queues. It never fires on 3-7.

Rationale (5's contract, why 3-7 stay silent, 7's old-daemon
path), the unknown-outcome recipe, and the merge-ancestry trap that defeats
`git merge-base --is-ancestor` here:
`merge-pr-exit-code-exceptions.md` (workspace `.loom/docs/merge-pr-exit-code-exceptions.md`).

---

## Return to Main Champion File

After completing PR merge work, return to the main champion.md file for completion reporting.
