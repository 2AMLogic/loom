<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/champion-pr-merge.md for skill loom-champion.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

> **Part 12 of 13** of [`champion-pr-merge.md`](./champion-pr-merge.md).

## PR Rejection Workflow

If ANY safety criterion fails, do NOT merge. How the failure is handled depends on whether it is **transient** (clears on its own or on the next push — pending CI, `UNKNOWN` mergeability), a **merge conflict** (the daemon hands the PR to Doctor), **terminal** (the PR has gone stale and cannot clear without a rebase), a **merge-risk hold** (the `merge-risk` criterion judged the PR to need a human merge), or a **critical-file hold** (the `critical-files` criterion matched a critical-file pattern).

**Merge-risk holds** keep `loom:pr` like a transient failure, but comment **once** behind the `<!-- champion:merge-risk-hold -->` idempotency marker because the condition does not clear on its own, and additionally carry `loom:blocked` with a reason-only park record (#11861; `loom:operator` before, #5502), added alongside the marker and removed alongside its reversal. Beside `loom:pr` with the marker it is the one allowed approval + park pair, which `pr-queue --role champion` keeps serving so the hold is re-evaluated (see workspace `.loom/docs/label-state-machine.md`). Unlike a transient failure, the hold is **sticky**: later ticks re-check it against the release conditions (`loom:auto-merge-ok`, an explicit operator clearing comment, a new push, a new Judge review) rather than re-deriving it from a fresh axis read, and any merge that reverses one carries a mandatory reversal comment (#4742). The exact commands live with the criterion itself — see "Safety Criteria → 2. Merge-Risk Judgment → Sticky holds / Hold behavior"; do not duplicate them here.

**Critical-file holds** work the same way (#6879): a FAIL keeps `loom:pr`, comments once behind `<!-- champion:critical-file-hold -->` (distinct from `champion:merge-risk-hold`), and carries `loom:blocked` with a reason-only park record (#11861). No sticky-hold precheck (the file-pattern match is deterministic); it releases when the diff leaves every critical-file pattern, or (#9016) the operator hand-removes `loom:blocked` at the held head — durable, which is what lets the `merge-pr.sh` human-merge path pass the #8112 guard. `loom:auto-merge-ok` does **not** release it (the `merge-risk` criterion only). Commands: [`champion-critical-file-hold.md`](./champion-critical-file-hold.md); do not duplicate them here.

### Transient failures — keep `loom:pr`, retry next tick

Add a comment explaining why, and **keep the `loom:pr` label** so the PR is re-evaluated on the next Champion tick once the blocking condition clears.

**A merge conflict uses the same comment block but is not retried (#17691).** Post it with `CRITERION_KEY=merge-conflict` and leave every label alone. Once Champion ends the PR as `rejected`, the daemon re-reads `mergeable` and swaps `loom:pr` for `loom:changes-requested` + `loom:merge-conflict`, which is Doctor's queue. The PR comes back through a Judge: after Doctor pushes, or as `loom:review-requested` if the conflict clears at the same head. A held PR keeps `loom:pr` (see "Held-PR Health Pass").

**Idempotency guard (mirrors the stale-PR pattern above, #4586; keyed on a stable
identity rather than freeform prose, #4818).** A static failing criterion (e.g. a
size check that cannot pass without a new push) is guaranteed to fail identically on
every re-evaluation, and closely-spaced Champion ticks (cron + daemon role runner, or
a busy period with multiple ticks in flight) can hit the same PR several times before
the condition changes — left unguarded, this reposts a near-identical rejection
comment on every single tick (8 duplicates in 5 minutes was observed on PR #4540, all
citing the identical static size-check failure). An earlier version of this guard
(#4586/#4754) compared the freeform `$REASON` sentence verbatim against the most
recently posted comment — but `$REASON` is composed fresh by the LLM on every tick,
so its wording drifts even when the underlying failure hasn't changed at all (PR
#4796 collected 4 differently-worded "CI check X is failing" comments in 42 minutes,
all for the same never-changing check — see #4818). Key the marker on a **stable
identity** instead: the failing criterion (`$CRITERION_KEY`) *plus* a deterministic
`$REASON_KEY` built mechanically from the failure data — never freeform prose — so
near-duplicate wording for the *same* underlying failure is recognized and
suppressed, while a genuinely different failure (a different check name, a different
set of missing labels, …) produces a fresh comment. **Known limitation:** the guard
only compares against the single most-recently-posted marker for the criterion, so
it cannot represent "this criterion passed at some intervening tick" (a passing tick
posts no marker) — if the identical `$REASON_KEY` reappears after clearing and
re-failing, it is still treated as a duplicate and the comment is suppressed. This
is accepted: it under-notifies on a re-flapped check rather than spamming, and
doesn't affect merge/safety decisions (#4835):

- **ci-status**: the sorted, comma-joined list of currently failing/cancelled check
  names (`echo "$FAILING_CHECKS" | sort | paste -sd, -`) — not the prose sentence
  describing them.
- **label-check**: the sorted, comma-joined list of missing/conflicting label names.
- **size-check / merge-conflict**: nothing about these failures varies tick to tick
  (the whole PR is over the line, or has a conflict) — use `$CRITERION_KEY` itself as
  `$REASON_KEY`.

```bash
PR_NUMBER=<number>
# Slug for the criterion that failed: label-check | size-check | merge-conflict
# | ci-status. (Recency-check failures use the dedicated Stale PR path below,
# and critical-file failures use their own durable-hold path in Safety
# Criteria → critical-files — see "Critical-file holds" above — neither uses this one.)
CRITERION_KEY="<CRITERION_SLUG>"
# Deterministic identity of THIS failure, built mechanically from the check/label/file
# data above (see the per-criterion list) — never the freeform prose sentence. Must
# not contain a newline or "-->".
REASON_KEY="<STABLE_IDENTITY>"
REJECT_MARKER="<!-- champion:reject:$CRITERION_KEY:$REASON_KEY -->"
REASON="<SPECIFIC_REASON>"  # human-readable prose for the comment body — free to vary
                            # tick to tick; no longer load-bearing for dedup
WHAT_NEXT="Keeping \`loom:pr\` label. Champion will retry on the next tick once the blocking condition clears."
if [ "$CRITERION_KEY" = merge-conflict ]; then
  WHAT_NEXT="Champion will not retry while the conflict stands. The daemon moves this PR to \`loom:changes-requested\` + \`loom:merge-conflict\` for Doctor."
fi

# Idempotency guard: find the most recently posted rejection comment for this
# criterion (any REASON_KEY) and compare its marker line, verbatim, against the
# marker for the CURRENT failure. Skip re-commenting only when the identity is
# unchanged. A different REASON_KEY (a different failing check, a different missing
# label, …) always gets a fresh comment. Known limitation: because this only looks
# at the single most-recently-posted marker, a REASON_KEY that reappears after the
# criterion cleared (passed) and then failed again with the same identity is
# indistinguishable from "never cleared" and is still suppressed as a duplicate
# (#4835) — acceptable since it under-notifies rather than spams and doesn't affect
# merge/safety decisions.
LAST_MARKER=$(gh pr view "$PR_NUMBER" --json comments --jq '.comments' \
  | jq -r --arg prefix "<!-- champion:reject:$CRITERION_KEY:" \
  '[.[] | select(.body | startswith($prefix))] | last | .body // "" | split("\n")[0]')

if [ "$LAST_MARKER" = "$REJECT_MARKER" ]; then
  echo "Rejection identity for $CRITERION_KEY unchanged since last comment on #$PR_NUMBER — skipping duplicate comment"
else
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$REJECT_MARKER
**Champion: Cannot Auto-Merge**

Cannot auto-merge:

- <CRITERION_NAME>: $REASON

**Next steps:**
- <SPECIFIC_ACTION_1>
- <SPECIFIC_ACTION_2>

$WHAT_NEXT

---
*Automated by Champion role*"
  echo "Posted rejection comment for $CRITERION_KEY on #$PR_NUMBER"
fi
```

**Do NOT remove the `loom:pr` label yourself, for a transient failure or a merge conflict** — the next tick retries a transient failure, and the daemon relabels a conflict. This guard only gates the *comment*, never the retry itself — a still-failing PR is still re-evaluated (and, once the condition clears, still eligible to merge) on every tick; only the redundant comment is suppressed.

### Stale PR (recency check failed), hold-plus-feedback or unheld — comment once, route to Doctor

A stale PR (>24h) will never clear on its own, and under the 10-minute cron a bare "keep the label + comment" loop would re-comment on the same PR **every tick forever**. Instead, **comment once (idempotently)** and **swap `loom:pr` → `loom:changes-requested`** so the PR leaves the auto-merge queue and is picked up by Doctor for a rebase/refresh. This is the single, authoritative stale-PR policy — `champion-reference.md` Edge Case 5 defers to it.

**This path fires from a held state too (#6720)** — it is reached from the
Held-PR Health Pass as well as from an ordinary `recency` criterion failure, and it is
the *only* automated route from `loom:pr` to Doctor. Gating it behind a hold is
what produced the 20-of-21-conflicting pile. The block below is hold-aware in
one place, keyed on `MERGE_BLOCKED_BY_HOLD`: the notice text. **The
`champion:merge-risk-hold` marker comment, the park record and `loom:blocked`
are never touched on either variant** — the hold must survive the round-trip
(#11861).

**Not reached for a hold-only stale PR (#6852).** When `MERGE_BLOCKED_BY_HOLD=true`
and `HELD_CI_FAILING` (set by the Held-PR Health Pass's `ci-green` step, above) is not
`true`, use the **"Hold-only Stale PR — suspend the route"** block below
instead — this block is for the unheld path (unchanged from #5802) and the
held-**plus-feedback** path (unchanged from #6720):

```bash
PR_NUMBER=<number>
# From the merge-risk criterion (sticky precheck or a fresh hold posted this pass); false
# / unset on the ordinary unheld path.
HELD="${MERGE_BLOCKED_BY_HOLD:-false}"
# From the Held-PR Health Pass's ci-green step (only meaningful when HELD=true).
CI_FAILING="${HELD_CI_FAILING:-false}"

# Guard, defense-in-depth (#6852): this block must never run the swap below
# for a hold-only stale PR — that PR belongs to the "Hold-only Stale PR" block
# instead. This should be unreachable if the routing decision in the Held-PR
# Health Pass's recency section was followed, but fail closed rather than silently
# routing a hold-only PR if it is ever reached anyway.
if [ "$HELD" = true ] && [ "$CI_FAILING" != true ]; then
  echo "PR #$PR_NUMBER is hold-only stale — use 'Hold-only Stale PR' below, not this block" >&2
  return 0 2>/dev/null || exit 0
fi

# Episode key: $LAST_ACTIVITY, the same value the recency criterion's recency check
# (above) just computed to decide this PR is stale in the first place —
# mirrors the reject/park markers' own per-episode keying
# ($CRITERION_KEY:$REASON_KEY and $LATEST_REJECTION_ID above), neither of
# which this marker had (#6860). A staleness *episode* ends only when
# something REAL happens — a new commit, or a comment from anyone/anything
# other than Champion (#6843/#6844's own definition of "real activity") —
# which is exactly what should reopen eligibility for a fresh notice if the
# PR then goes stale again. This is safe from self-triggering: #6843/#6844
# already made LAST_ACTIVITY exclude Champion's own comments (matched via
# `champion:|Automated by Champion role`) and Loom's machine-written PR-lease
# records (`loom:pr-lease`, `-yield`, `-renewed`, `-released`; #13921), and
# the notice posted below is itself a Champion comment, so posting it does
# NOT advance LAST_ACTIVITY and does not fabricate a "new" episode on the
# very next tick.
STALE_MARKER="<!-- champion:stale-pr-notice:$LAST_ACTIVITY -->"

if [ "$HELD" = true ]; then
  STALE_HOLD_NOTE="

**This PR is on a merge-risk hold, and the hold is preserved.** Routing it to Doctor addresses staleness only — it is not a release signal and does not clear the hold. The \`champion:merge-risk-hold\` marker stays on this PR, so if a later tick merges it, Champion must still post the mandatory hold-reversal comment naming what changed (#4742). Rebasing a held PR does not make it an unheld one.

\`loom:blocked\` stays on, so this PR cannot be merged while the hold stands; Doctor works it by the hold marker, and a human releases the hold by removing the label (#11861)."
else
  STALE_HOLD_NOTE=""
fi

# Idempotency guard: only comment + relabel once PER EPISODE (same
# LAST_ACTIVITY). If a prior tick already posted the stale notice for THIS
# EXACT LAST_ACTIVITY value, do nothing (prevents per-tick comment spam
# within one still-stale episode). A notice posted for an OLDER
# LAST_ACTIVITY — a past episode that later cycled back through Doctor ->
# Judge with real new activity and has now gone stale again — does NOT match
# and must produce a fresh notice (#6860); marker-existence alone (ever, any
# episode) is not the right test.
# Cached ("$GH_READ") — idempotency-marker grep.
# `startswith`, not a bare substring match — a later comment discussing or
# quoting this marker must never be mistaken for the notice's own comment
# and wrongly suppress the real post (#5371).
if [ "$("$GH_READ" pr view "$PR_NUMBER" --json comments --jq "[.comments[].body] | any(startswith(\"$STALE_MARKER\"))")" = "true" ]; then
  echo "Stale-PR notice already posted for #$PR_NUMBER for this episode (last activity $LAST_ACTIVITY) — skipping"
else
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$STALE_MARKER
**Champion: PR Is Stale**

Not updated within the recency window (24h) — routed out of the auto-merge queue for a rebase/refresh.

**Next steps:**
- Rebase onto the latest \`main\` and resolve any drift
- Re-request Judge review to return it to the auto-merge queue
$STALE_HOLD_NOTE

---
*Automated by Champion role*"
  # Route to Doctor: leave the auto-merge queue. Identical on both variants —
  # the hold changes what the PR carries, never whether it gets routed. A held
  # PR keeps loom:blocked (#11861): Doctor works it by its trusted marker.
  gh pr edit "$PR_NUMBER" --remove-label "loom:pr" --add-label "loom:changes-requested"
  echo "Routed stale PR #$PR_NUMBER to Doctor (loom:pr → loom:changes-requested)"
fi
```

**Never delete or edit the `champion:merge-risk-hold` comment here** (or
anywhere else). Preserving the marker is what keeps `PRIOR_HOLD=true` on the
tick after Doctor's rebase returns the PR to the merge queue, which is what
makes Step 2's hold-reversal comment mandatory if it ever merges. A rebase is a
legitimate release *signal* — the axes get re-judged against a diff that
genuinely moved — but it must never erase the *record* that a hold existed.

### Hold-only Stale PR — suspend the route, report once (#6852)

Reached only when `MERGE_BLOCKED_BY_HOLD=true` and `HELD_CI_FAILING` is not
`true` (see the Held-PR Health Pass's `recency` section, above): this PR's *only*
blocker is the standing hold itself — it went stale purely because `main` moved
faster than the pending human merge decision, not because of any problem the PR
itself has. Routing it to Doctor would not resolve anything the hold isn't
already the resolution for, and `main` would keep moving in the meantime — the
"rebase treadmill" (#6848/#6852). So **this block changes no label at all**:
`loom:pr` stays, `loom:blocked` stays (never touched, so trivially preserved),
and the `champion:merge-risk-hold` marker stays (also never touched). The PR
remains fully visible — it is still counted by the Held-PR Census below, like a
PR that did route to Doctor (counted there by its marker).

```bash
PR_NUMBER=<number>
SUSPEND_MARKER="<!-- champion:held-stale-suspended -->"

# Idempotency guard — same discipline as every other notice on this path: one
# comment per suspended episode, not one per 10-minute tick. `startswith`, not
# a bare substring match (#5371).
# Cached ("$GH_READ") — a marker grep only answers "did I already post this?".
if [ "$("$GH_READ" pr view "$PR_NUMBER" --json comments --jq "[.comments[].body] | any(startswith(\"$SUSPEND_MARKER\"))")" = "true" ]; then
  echo "Hold-only stale suspension notice already posted for #$PR_NUMBER — skipping"
else
  ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$SUSPEND_MARKER
**Champion: Held PR Is Stale, But the Rebase Cycle Is Suspended**

This PR is on a merge-risk hold and \`main\` has moved past the recency window (24h) — but this PR carries no other blocker: CI is passing (or has no checks configured) and no other safety criterion is red. Its only outstanding blocker is the standing hold itself.

Routing a hold-only PR to Doctor for a rebase would not resolve anything the hold isn't already the resolution for: the human merge decision is still outstanding, and \`main\` will keep moving in the meantime, producing the same conflict/stale cycle again next round (the \"rebase treadmill\", #6852). So this PR is **not** being routed to Doctor this tick. It stays on \`loom:pr\`, still held, and is still counted in every Held-PR Census (\`loom:blocked\` is unaffected).

**What happens next:**
- If \`main\`'s drift ever produces a real problem on this PR — a failing required check — the next Champion pass routes it to Doctor exactly as before (#6720's hold-plus-feedback path, unchanged).
- A human can rebase it directly at any time, or clear the hold (start a comment with \`clear the hold — <why>\`) to have the axes re-judged.

---
*Automated by Champion role*"
  "$GH_READ" --clear-cache   # your own write must not be masked by your own cache
  echo "Held-only stale PR #$PR_NUMBER: suspended the automatic rebase route, kept loom:pr (#6852)"
fi
```

**Never swap labels or touch the hold marker on this path.** The whole point of
this block is that nothing routes — a hold-only PR's next state change comes
from a human (a rebase, a hold-clearing comment) or from `main`'s drift finally
producing a genuine, unrelated problem (`HELD_CI_FAILING` flips `true`), never
from this block itself.

---
