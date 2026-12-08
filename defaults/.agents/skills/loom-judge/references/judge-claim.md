<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/judge-claim.md for skill loom-judge.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

# Judge — Cached Reads, Claim Arbitration, CAS Recheck, Verdict Markers & Fallback Queue

> **Reference file for [`judge.md`](../SKILL.md)**.

### Cached Forge Reads (`gh-cached`)

Concurrent Judges, sweep-dispatched Judges, and the 5-minute cron tick all
share **one** personal `gh` rate-limit budget (#4665), and they re-poll the
same queue listing over and over. Route those repeated reads through the
short-TTL cache wrapper; leave every correctness-critical read on plain `gh`.

Resolve the wrapper **once**, at the start of the session (immediately after
the environment check above):

```bash
# Falls back to plain `gh` when the wrapper is absent or its Python runtime is
# broken — the same probe merge-pr.sh uses. Nothing below depends on the cache
# existing; it is a budget optimization, never a correctness mechanism.
GH_READ="gh"
_ghc="$(git rev-parse --show-toplevel 2>/dev/null)/.loom/scripts/gh-cached"
if [[ -x "$_ghc" ]] && "$_ghc" --version >/dev/null 2>&1; then GH_READ="$_ghc"; fi
```

**Route through `$GH_READ` (cached, 30s TTL):**

- `gh pr list --label="loom:review-requested" …` — the primary queue, at every
  occurrence in this document (Label Workflow, Primary Queue step 1, the
  fallback-queue example).
- The fallback queue's unlabeled-PR listing (`gh pr list --state=open …`).
- `gh issue list --search …` when repairing a PR description.

**Writes stay literal `gh` (or `post-verdict.sh`, which calls it) — then clear
the cache.** Never wrap `gh pr comment` / `gh pr edit` / `post-verdict.sh` in
`"$GH_READ"`: the destructive-command guard hooks pattern-match the *literal*
command text (e.g. the hard deny on `gh pr comment --body @path`, added after
that shape destroyed a Judge review on PR #4457), and a wrapped form slips
past them. Instead, drop the cache right
after your own mutation so your next cached read cannot return your own
pre-write state:

```bash
# After the guarded verdict command in Label Workflow succeeds:
"$GH_READ" --clear-cache   # local /tmp sweep — zero API cost
```

**Keep on plain `gh` (deliberately uncached — do NOT wrap these):**

| Read | Why it must be live |
|---|---|
| Pre-Iteration Environment Check (`gh repo view`) | Liveness probe — a cached success hides a broken environment |
| Stale `loom:reviewing` Claim Check (`claim-staleness.sh`: claim timeline + comment reads) | Claim arbitration — 30s of staleness is exactly the window a competing claim lands in (the script makes these reads itself; never re-issue them through the cache) |
| **Verdict-Time CAS Recheck** (`gh pr view $N --json labels`) | The entire mechanism is "observe writes that landed *during* my review"; a cached label set defeats it |
| `loom-daemon forge wait-checks` / `gh pr checks` + `gh pr view --json mergeStateStatus` before a verdict | Verdict gating — never approve on a stale green |

`gh pr checks` and `gh repo view` are passthrough inside the wrapper anyway, so
those two hold even if wrapped by accident; the rest rely on this list.

Full policy, TTL/invalidation semantics, and the manual verification steps:
`.loom/docs/gh-cached.md` (source: `defaults/docs/gh-cached.md`).

---

### Stale `loom:reviewing` Claim Check (Step 2)

Run this **before** claiming a PR in step 2 above. `gh pr list
--label="loom:review-requested"` can surface a PR that another Judge already
claimed (`loom:review-requested` and `loom:reviewing` coexist while a review
is in progress) — including one whose claiming Judge's process died mid-review
(parent sweep crash). Without this check, that dead claim blocks the PR from
ever being reviewed again. This is the minutes-scale analog of the
`loom:building` staleness convention (`LOOM_STALE_BUILDING_HOURS`,
`loom-daemon/src/claim_reconciliation.rs`) — reviews run 5–15 minutes in
practice, not hours, so the grace period is minutes, not hours.

**If the PR does NOT carry `loom:reviewing`:** claim it (step 2).

**If the PR DOES carry `loom:reviewing`:** evaluate the claim with the shared
staleness evaluator. **Do not hand-roll the timeline/comment arithmetic** —
`judge.md`, `doctor.md` and `curator.md` all drive the same script so the three
lanes cannot drift apart, and it is unit-tested
(`.loom/scripts/tests/test-claim-staleness.sh`, #6514):

```bash
N=<pr-number>
# Every read the script makes is a live `gh api` call, never "$GH_READ": this is
# claim arbitration, and a 30s-stale timeline or comment list is exactly the
# window in which a competing Judge's claim (or its stand-down) lands.
eval "$(./.loom/scripts/claim-staleness.sh check --number "$N" --label loom:reviewing)"
echo "$CLAIM_STATE — claim age ${CLAIM_AGE_MINUTES}m, idle ${IDLE_MINUTES}m, stand-down streak ${STANDDOWN_COUNT}"
```

`eval` is safe here: the script emits only `KEY=VALUE` lines built from a fixed
enum, validated RFC3339 timestamps and integers — never forge text — so no
comment body can reach your shell. Use `--json` instead if you prefer `jq`.

Then decide on `$CLAIM_STATE`:

| `$CLAIM_STATE` | Meaning | Action |
|---|---|---|
| `unclaimed` | the PR does not actually carry `loom:reviewing` right now | Claim it (step 2). |
| `fresh` | a Judge is plausibly still working this PR | **Do not stomp the claim.** Record a stand-down (see below), then skip this PR and continue the batch to the next candidate PR. |
| `stale` | no *claimant* activity for ≥ `LOOM_STALE_REVIEWING_MINUTES` (default **45**) — the claiming Judge's process almost certainly died mid-review | Reclaim (see below), then proceed with the normal review from step 3. |
| `stale-bounded-fallback` | the stand-down streak reached `LOOM_MAX_STANDDOWN_STREAK` (default **3**) **and** the claim's own age is ≥ `LOOM_STALE_REVIEWING_MINUTES` | Force-reclaim (see below) — the livelock breaker. |
| `unknown` | a timeline/label read failed, or its markers could not be authenticated (#9548) | **Fail safe: treat exactly like `fresh`.** Never stomp a claim on API failure or missing data. |

**What counts as claimant activity (#6514)**: only a trusted author's (#9548) comment carrying *this
claim's* activity marker —

```
<!-- loom:claim-activity claim=$CLAIMED_AT -->
```

Every other comment is ignored: it neither pins nor extends the claim (the PR #6513 livelock: a
routine Builder post-push note used to pin a claim "fresh" forever). Claimant activity only **resets
the idle clock**, so a genuine heartbeat buys another
`LOOM_STALE_REVIEWING_MINUTES`.

The script also asks the daemon (`forge claim-liveness`, #10235) for a trusted Judge-progress comment
(`loom:verdict-sha`, `loom:review-reconciliation`, ...; not `loom:ac-verified`, which Builders also post) or your own force-push of the PR head, so both sides agree;
without that verb only the marker below counts.

**If your review runs long** (esp. before a CI wait), post a progress comment ending
with that marker so the next pass can see you are alive. The script prints the
marker for the live claim, so you never hand-assemble it:

```bash
gh pr comment $N --body "Judge: running scoped checks (step 7) — review in progress.
$(./.loom/scripts/claim-staleness.sh marker --number "$N" --label loom:reviewing)"
```

**Stand-down marker convention (#4618)**: a "standing down, not stomping"
comment is evidence of **no activity** — a *later* pass declined to touch the
claim. Stand-down comments carry their own marker and count into the streak,
never into liveness (counting them made claims look eternally fresh, PR #4614).

**Recording a stand-down** (the `fresh` and `unknown` rows):

```bash
./.loom/scripts/claim-staleness.sh standdown --number "$N" --label loom:reviewing
# then skip this PR and continue the batch
```

It posts the marked stand-down comment the first time, and on every later pass
**edits that same comment in place**, bumping `seq=` in its marker:

```
<!-- loom:standdown claim=$CLAIMED_AT seq=2 -->
```

**This keeps the bounded fallback reachable (#6514)**: the streak accumulates
without near-identical comments (#5123). A legacy marker with no `seq=` counts as
`seq=1`. Staleness is still re-verified on **every** pass.

**Bounded fallback (AC3, #4618/#4798/#6514)**: the streak counts stand-down
passes against *this exact* `$CLAIMED_AT` (a genuine reclaim resets it). A
streak alone measures peer arrival rate, not liveness (#4790), so the fallback
fires only once **both** hold: `LOOM_MAX_STANDDOWN_STREAK` passes against the
same claim, **and** the claim's own age (not the idle clock, so a looping
claimant cannot hold it forever) is ≥ `LOOM_STALE_REVIEWING_MINUTES`. Use this
reclaim comment:

```bash
# The lease first: a live peer lease (exit 4) means stand down, label untouched.
[[ -n "$CLAIMED_AT" ]] && loom-daemon lease pr claim $N --role judge --watch-pid "${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}"; [[ $? =~ ^[02]$ ]] &&
gh pr edit $N --remove-label "loom:reviewing" &&
gh pr comment $N --body "Reclaiming loom:reviewing claim: $STANDDOWN_COUNT stand-down passes against claim $CLAIMED_AT (age ≥ ${LOOM_STALE_REVIEWING_MINUTES:-45}m) with no actual review progress (bounded fallback, LOOM_MAX_STANDDOWN_STREAK=${LOOM_MAX_STANDDOWN_STREAK:-3}) — breaking the livelock.
<!-- loom:reclaim claim=$CLAIMED_AT -->" &&
gh pr edit $N --add-label "loom:reviewing"
# Continue to step 3 (Check merge state) and evaluate normally
```

**Reclaiming a stale claim** (the ordinary idle-clock path):

```bash
# The lease first: a live peer lease (exit 4) means stand down, label untouched.
[[ -n "$CLAIMED_AT" ]] && loom-daemon lease pr claim $N --role judge --watch-pid "${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}"; [[ $? =~ ^[02]$ ]] &&
gh pr edit $N --remove-label "loom:reviewing" &&
gh pr comment $N --body "Reclaiming stale loom:reviewing claim (idle ${IDLE_MINUTES}m > ${LOOM_STALE_REVIEWING_MINUTES:-45}m with no claimant activity) — the prior Judge likely died mid-review.
<!-- loom:reclaim claim=$CLAIMED_AT -->" &&
gh pr edit $N --add-label "loom:reviewing"
# Continue to step 3 (Check merge state) and evaluate normally
```

**Both reclaim comments end with the `loom:reclaim` claim marker
keyed to `$CLAIMED_AT` (#15044)**: the forge timeline can lag the label remove + re-add above,
and `claim-staleness.sh` then matches this marker against the stale verdict it
computed from the pre-reclaim timestamp — so your replacement claim reads
`fresh` while you are active and is not reclaimed in turn (and `unknown`, never
stale, once you go idle).

**Env vars**: `LOOM_STALE_REVIEWING_MINUTES` (default **45**) — named to
mirror `LOOM_STALE_BUILDING_HOURS` (`loom-daemon/src/claim_reconciliation.rs`,
the analogous no-record staleness threshold for `loom:building` claims), but
on a **minutes**, not hours, scale, since review turnaround (5–15 minutes) is
two orders of magnitude faster than a build. `LOOM_MAX_STANDDOWN_STREAK`
(default **3**) — the AC3 bounded-fallback cap described above. The script
reads both itself; `--stale-minutes` / `--max-standdown-streak` override them.

**If `.loom/scripts/claim-staleness.sh` is missing** (an older install that has
not been resynced yet): fall back to the **age-only** rule — read the latest
`labeled` event for `loom:reviewing` from
`repos/{owner}/{repo}/issues/$N/timeline`, reclaim when it is older than
`LOOM_STALE_REVIEWING_MINUTES`, and treat a failed or empty read as fresh. Do
**not** reintroduce a "any comment after the claim means fresh" test — that is
precisely the defect this section exists to fix.

**Daemon backstop (#4367/#4618)**: `loom-daemon`'s `claim_reconciliation`
pass also reclaims stale `loom:reviewing` (and `loom:treating`) on its tick,
with the same env vars and defaults, aged from the label's own `labeled`
event. See [`daemon-reference.md`'s "Stale-claim reconciliation"
section](https://github.com/2AMLogic/loom/blob/main/defaults/docs/daemon-reference.md#stale-claim-reconciliation--the-sweep-journal-3953-fixed-3975-extended-to-pr-side-claims-4367).

**Applies everywhere a Judge claims a PR from a multi-PR pass** — not just
this single-PR narrative. This same check-then-claim rule governs the batch
loop in "Autonomous mode (configured with targetInterval)" under Completion
below, and any cron-invoked pass over `loom:review-requested` PRs: a
cron-invoked Judge and a `/loom-sweep`-dispatched Judge must apply the
identical rule so neither stomps the other's fresh claim nor stalls behind a
dead one.

### PR Lease (Step 2, #9401)

A label is not a mutex: adding one already present is a silent no-op, so two
Judges could both "hold" `loom:reviewing` (#10994). `lease pr claim` publishes
a role-keyed lease comment (a Doctor's never contends), orders live leases by
comment id, and renews yours while your session lives
(`lease-record.md` § "PR-phase leases"). Same `--watch-pid` every call.

- **claim** exit **0** = held: add `loom:reviewing` (**2** = an older
  `loom-daemon` without `lease pr`: label alone, as before). **4** = a peer's
  live lease wins (a lost race posts your yield record), **5** = unreadable,
  any other code (**1** = `loom-daemon` failed to start) = unknown: never
  "label-only" — stand down before any worktree or label action; next PR.
- **fence** is in the Verdict-Time CAS Recheck below and before every push.
- **release** after the verdict write or any stand-down:
  `loom-daemon lease pr release <n> --role judge --watch-pid …`
  (pending CI: `--skip-reason ci-pending`).

### Verdict-Time CAS Recheck (MANDATORY immediately before every verdict-label write)

The Stale Claim Check above closes the race window at **claim time** (step 2).
It does not close the window that opens **while you review**: a full
evaluation (rebase, tests, CI wait) can run several minutes, and GitHub's
label API has no compare-and-swap — two Judges can each pass their own claim
check and then both still write a verdict label, because nothing re-validates
the PR's label state in between claim and write. This is exactly what
happened in the PR #4560 incident (2026-07-30): Judge B's approval write
landed 8 minutes into Judge A's still-fresh `loom:reviewing` claim, leaving
the PR carrying `loom:pr` **and** `loom:changes-requested` simultaneously
until Judge A manually corrected it — a state that would have let Champion
auto-merge a PR with an open rejection (see the mutual-exclusion invariant in
`.github/labels.yml`).

**Immediately before running ANY verdict-label-writing command in this
document** — the primary approve/reject write (Label Workflow, Step 11), the
DIRTY/merge-conflict fallback writes, the CI-failure rejection, the fast-track
approval, the minor-PR-description-fix approval, and the trivial-fix approval
— re-read the PR's current labels one more time:

```bash
: "${N:?claimed PR number required}"
# MUST be plain `gh` — NEVER "$GH_READ", and never a value carried over from an
# earlier read in this session. This recheck exists to observe label writes that
# landed WHILE you were reviewing; answering it from a 30s-old cache entry (or
# from memory) reinstates exactly the race it closes. See "Cached Forge Reads".
# One read serves both arms: the label state AND the head SHA your verdict is
# about to be stamped with (#5686).
# Lease fence first (row 2 below).
loom-daemon lease pr fence $N --role judge --watch-pid "${LOOM_AGENT_SESSION_PID:-${CLAUDE_PID:-$PPID}}"; [[ $? =~ ^[02]$ ]] || { echo "CLAIM LOST" >&2; exit 1; }
CURRENT=$(gh pr view $N --json labels,headRefOid,baseRefOid) || exit 1
CURRENT_LABELS=$(printf '%s\n' "$CURRENT" | jq -r '[.labels[].name] | join(",")')
VERDICT_SHA=$(printf '%s\n' "$CURRENT" | jq -r '.headRefOid')
VERDICT_BASE_SHA=$(printf '%s\n' "$CURRENT" | jq -r '.baseRefOid')
```

Then decide:

| Condition | Verdict | Action |
|-----------|---------|--------|
| `loom:reviewing` is still present (your claim intact), neither `loom:pr` nor `loom:changes-requested` has appeared, **and** `$VERDICT_SHA` equals the head SHA you actually reviewed | **Safe** | Proceed with the verdict write as planned, stamping `$VERDICT_SHA` into the verdict comment's marker (see "Verdict SHA Marker" below). |
| The lease fence printed `CLAIM LOST`, or `loom:reviewing` was removed or replaced (e.g. reclaimed as stale by another Judge while you were still working) | **Claim lost** | **ABORT.** Discard your verdict — do not write any label. Post a short standing-down note (see below). Do NOT re-add `loom:reviewing`. |
| A verdict label (`loom:pr` or `loom:changes-requested`) is already present that you did not just write — except the `loom:pr` an independent second review was drawn for (Argument Handling step 2, #16709): it is not a race while it is still the only verdict label and `$VERDICT_SHA` is still the head that review checked | **Raced** | **ABORT.** Another Judge's verdict landed first. Discard your verdict and post a short note citing the label you observed — do NOT overwrite their verdict, even if you disagree with it (raise disagreement as a plain PR comment, not a second label write). |
| `$VERDICT_SHA` differs from the head SHA you checked out and evaluated (someone pushed or force-pushed while you reviewed) | **Tree moved (#5686)** | **ABORT.** Your verdict is about a tree that is no longer here — writing it would create exactly the stale verdict this whole convention exists to prevent. Do not write any label. Post the tree-moved note below, drop `loom:reviewing`, and let a fresh pass evaluate the current head. |
| The `gh pr view` call fails or returns empty | **Unknown — fail safe** | Treat as raced/claim-lost: do NOT write the verdict. Retry the recheck once; if it still fails, abort and note the API failure rather than guessing. |

Use the `REVIEW_HEAD_SHA` captured before step 4b for both full reviews and docs-only approvals. A changed head requires a fresh evaluation from the start.

**Standing down** (claim lost or raced):

```bash
gh pr comment $N --body "Standing down: re-checked labels immediately before writing my verdict and found <loom:reviewing removed | loom:pr or loom:changes-requested already present> — another Judge's verdict raced mine. Discarding my review; not writing any label. <!-- loom:judge-note -->"
```

**Standing down** (tree moved — do NOT stamp a verdict marker on this note; it
is not a verdict):

```bash
gh pr comment $N --body "Standing down: the PR head moved from \`$REVIEW_HEAD_SHA\` to \`$VERDICT_SHA\` while I was reviewing. A review verdict is a statement about a specific tree, so I am discarding mine rather than labelling a tree I did not evaluate. Leaving the PR on \`loom:review-requested\` for a fresh pass. <!-- loom:judge-note -->"
gh pr edit $N --remove-label "loom:reviewing"
```

This shrinks the race window from the full review duration (minutes) to the
gap between the recheck and the write (seconds). It is not a new mechanism —
it is the existing Stale Claim Check re-run one more time, at the point that
actually matters (the write), not just at claim entry. Doctor applies the
analogous recheck (label state, not just head SHA) immediately before its own
completion write — see `doctor.md`'s "Verdict-Time CAS Recheck".

**Pre-approval checklist** (verify before executing approval commands):
- [ ] I am posting my verdict through `./.loom/scripts/post-verdict.sh`, NOT a
      bare `gh pr comment`, NOT a bare `gh pr edit --add-label "loom:pr"`,
      and NOT `gh pr review` — it is the sole merge-gating writer (#12136)
- [ ] I understand `gh pr review --approve` WILL fail with "cannot approve your own PR"
- [ ] All CI checks pass (verified via `loom-daemon forge wait-checks`)
- [ ] Merge state is CLEAN or BEHIND (verified via `gh pr view --json mergeStateStatus`; BEHIND is reviewed as-is, see "BEHIND: review as-is")
- [ ] I will NEVER call `gh pr review` in any form
- [ ] `post-verdict.sh` exited 0 (it applied the verdict label; exit 8 = run its repair command)
- [ ] If my review body came from a scratch file, the filename is namespaced by
      the PR/issue number (`review-<N>.md`, never a fixed name like
      `review.md` — wave subagents share one scratchpad, #6381), I passed it
      via `--body-file <path>` (`post-verdict.sh` also accepts `-` for stdin) —
      NEVER `--body @<path>` / `@-` (see the anti-pattern warning above —
      `post-verdict.sh` refuses those, and any empty, `-` or under-20-char
      body, #9258; do not rely on that as the review step) — and I re-fetched the posted comment (`gh pr view
      <number> --comments` or `gh api .../issues/<number>/comments`) to verify
      it renders my actual review prose, not a literal path string
- [ ] I passed the SHA from the Verdict-Time CAS Recheck above as
      `post-verdict.sh`'s third argument — the script stamps the
      `<!-- loom:verdict-sha ... -->` marker itself (see "Verdict SHA Marker"
      below); I do not need to (and should not) type the marker by hand

### Verdict SHA Marker (MANDATORY on every verdict comment)

A review verdict is a statement about **a specific tree**, not about a PR.
`loom:changes-requested` means "*this* code needs changes"; `loom:pr` means
"*this* code is approved". Neither claim survives the head SHA moving — but
before #5686 the *label* did, because nothing recorded which tree it covered.

**Incident this closes (rjwalters/repo#192, 2026-08-08)**: a correct
`loom:changes-requested` survived a rebase+force-push that made CI green, and
nothing re-queued the PR until an operator cleared the label by hand. The
inverse is the direction to fear: a `loom:pr` approval that survives a
force-push lets Champion auto-merge a tree **nobody approved**.

**Canonical spelling**: the marker's `verdict=` token is `approved` or
`changes-requested`; `post-verdict.sh` accepts and writes only those. Readers
(the staleness guard, `extract_latest_verdict_sha`) are lenient and also
tolerate `approve` / `request-changes` in a hand-posted marker (#12104) — never
emit those spellings yourself.

Use the [verdict writer in Label Workflow](../SKILL.md#label-workflow) for every merge-gating decision (#6382). Every **approval** also passes
`--review-started "$REVIEW_STARTED"` and one `--issue-body-sha "N=$HASH"` per linked issue
(the [Stale-Read Gate](./judge-reference.md#stale-read-gate-12614), #12614). `$VERDICT_SHA` is the `headRefOid` read
in the Verdict-Time CAS Recheck immediately above the write; `post-verdict.sh`
appends the marker itself —

```
<!-- loom:verdict-sha sha=<sha> verdict=approved -->
```

(or `verdict=changes-requested`) — so it is never typed as prose and cannot be
dropped by mistake. Same HTML-comment convention as `<!-- loom:standdown ... -->`
and `<!-- loom:fallback-evaluated ... -->`; it records **which tree this verdict
describes** and is what makes the verdict invalidatable later.

**This applies to EVERY verdict-label write in this file**, not just the two
in Label Workflow: the DIRTY/merge-conflict rejection, the CI-failure
rejection, the fast-track approval, the minor-PR-description-fix approval,
and the trivial-fix approval. A verdict written without a marker is
`UNVERIFIABLE` to every consumer below — it fails **safe** (the verdict is
kept, never force-cleared), which means an unmarked stale approval keeps
exactly the pre-#5686 danger. Route every one of them through
`post-verdict.sh` — do not hand-write the comment for "just this one" site.

**Routing through `post-verdict.sh` closes the *typo/omission* failure mode,
not the *bypass* one (#6382).** The marker was once compliance-by-memory and
was dropped on roughly one verdict in four (#6319) — a compliance *rate*, not
a stale prompt. Once posted through `post-verdict.sh` the marker is an
argument, not prose, so there is no "forgot to append it" outcome. What
remains possible is deviating from this document and calling raw `gh pr
comment` (or a bare `gh pr edit --add-label "loom:pr"`) instead; the
pre-approval checklist above exists to catch that. Two backstops catch what
gets through: the stale-verdict sweep below (guard `--clear --anchor`) and
`loom-daemon`'s `reconcile_pr_verdicts` tick. A markerless **approval** is
re-queued (`loom:pr` → `loom:review-requested`), **never anchored** (#9258);
only a markerless rejection is anchored at the head *as of that run*.

**Neither backstop knows which tree you reviewed**, so a markerless approval
is **lost work that HARD-STALLS the PR** (#12136): it never merges until
re-posted through `post-verdict.sh`, the only path that lands an approval.
Bypassing it is never a shortcut. Use it.

**Only stamp genuine verdicts.** Stand-down notes, progress comments,
fallback-queue notes, and the stale-verdict notice itself are not verdicts and
must NOT carry this marker — stamping one would make a non-verdict look like a
verdict about the current tree.

**Not to be confused with `<!-- loom:ac-verified sha=... -->` (#6883).** That is
a separate marker with separate rules: it asserts that an **out-of-band
acceptance-criteria step was actually performed** against a tree, it is read by
Champion's Step 4 close gate rather than by the verdict-staleness machinery, and
whoever performed it (Builder, operator, Judge) posts it — counted only from a
trusted author (#9548). It
is neither a substitute for nor a component of a verdict marker — a comment may
carry one, the other, or both. See "Live Verification and the Circular-Fixture
Smell" for when a Judge stamps it.

### Stale-Verdict Sweep (run BEFORE the primary queue, every pass)

The marker above only helps if something acts on it. A PR whose verdict has
gone stale is, by construction, **not** in your primary queue — it carries
`loom:pr` or `loom:changes-requested`, not `loom:review-requested` — so
nothing would ever look at it again. Sweep those two queues first:

```bash
# Report-and-act gate; one call per candidate PR. Exit codes:
#   0 = FRESH (verdict matches current head), 10 = no verdict label,
#   11 = UNVERIFIABLE (no marker AND could not anchor — fail safe, kept),
#   12 = STALE (head moved, or an unmarked approval, #9258; re-queued on --clear),
#   13 = ANCHORED (unmarked changes-requested only; stamped at current head, #6319),
#   1 = gh/env error.
UNANCHORED=""; ANCHORED=""
for PR in $("$GH_READ" pr list --state=open --limit 200 --json number,labels \
    --jq '.[] | select([.labels[].name] | any(. == "loom:pr" or . == "loom:changes-requested")) | select(any(.labels[]?.name; . == "loom:frozen" or . == "loom:operator") | not) | .number'); do
  ./.loom/scripts/verdict-staleness-guard.sh "$PR" --clear --anchor
  case "$?" in
    13) ANCHORED="$ANCHORED #$PR" ;;
    11) UNANCHORED="$UNANCHORED #$PR" ;;
  esac
done
[ -n "$ANCHORED" ] && echo "ANCHORED (marker was missing, stamped at current head):$ANCHORED"
[ -n "$UNANCHORED" ] && echo "UNVERIFIABLE (still unanchored — do NOT trust these verdicts):$UNANCHORED"
```

**Do not write `|| true` here (#6319).** That is what this loop used to do,
and it discarded the one outcome that looks like success and is not:
`UNVERIFIABLE` means a verdict label is standing that *nothing can ever
invalidate*. Passing `--anchor` fixes most of them (the guard stamps the
marker on a rejection, writing no labels; an unmarked *approval* is STALE
and re-queued, never anchored, #9258), and the residual `11`s are exactly the PRs an operator
needs named — typically ones on a `loom:blocked` / `loom:operator` /
`loom:frozen` hold, where the guard deliberately declines to comment.

The guard removes the stale verdict label (plus its per-tree companions
`loom:ci-failure` / `loom:merge-conflict`), adds `loom:review-requested`, and
posts a comment naming the old and new SHAs so the transition is auditable
rather than a silent label flip. It refuses to clear a PR carrying
`loom:blocked` / `loom:operator` / `loom:frozen` — those are deliberate
holds, and un-parking them is not yours (or the guard's) to do; it still
reports `STALE` so you know not to trust the verdict. One hold is Champion's
own — `loom:pr` + `loom:blocked` with a standing `champion:hold-state` record
— and there the guard retires the stale approval and re-queues the PR with
`loom:blocked` left on (#15867): that is review work, served to you as
described under "Label Workflow" (review it normally, leave the hold on).

**Any head-SHA change invalidates the verdict** — there is deliberately no
force-push-vs-fast-forward detector. For a statement about a tree, an appended
commit is as much "not the tree I reviewed" as a rebase is.

**A PR the guard re-queues is now ordinary `loom:review-requested` work** —
pick it up through the normal primary queue on this same pass, with a full
fresh evaluation. Do not carry over any conclusion from the cleared verdict.

**Daemon backstop**: `loom-daemon`'s `claim_reconciliation` pass runs the same
decision (`reconcile_pr_verdicts`) on its periodic tick, so a stale verdict is
cleared even when no Judge pass happens to run. It also runs the same
anchoring remediation and counts every `UNVERIFIABLE` verdict it sees, so an
unmarked verdict cannot survive more than one tick unanchored (#6319; kill
switch `LOOM_VERDICT_ANCHOR=0`). This sweep is the fast path, not the only
path — see `daemon-reference.md` → "Stale-verdict reconciliation".

**This is a distinct concern from the stand-down/claim logic above.** Claim
staleness asks "is the *reviewer* still alive?"; verdict staleness asks "is
the *tree* still the one that was reviewed?". Do not conflate them, and do not
change the stand-down behavior to accommodate this sweep.

### Fallback Queue (Review Only)

`pr-queue --role judge` lists fallback beside labeled work for trusted interactive PRs (preference on) and, after labeled rows, unlabeled same-repo `feature/issue-<N>` PRs. Other shapes and forks wait for an empty labeled queue. Fallback review never adds labels or authorizes branch changes/automated landing.

**Incident this section guards against (#5455)**: PR #4972 — a 2-line
Dependabot `Cargo.lock` bump — accumulated **199 fallback-mode Judge
comments over 37 hours** without ever leaving the fallback queue. The
SHA-based dedup below (#5058) is correct in spec, but before #5455 the
*entire* decision (dedup, cap, structural exclusion) lived in prompt-embedded
bash an LLM had to faithfully re-derive on every pass; a fleet
propagation-lag window (some hosts still running the pre-#5058 prompt) let
~21h of comments through even after the dedup fix had merged. **The
skip/evaluate decision itself is now a real script,
`.loom/scripts/judge-fallback-guard.sh`** — correctness no longer depends on
the model re-deriving multi-step bash from prose each pass.

**Fallback search**:
```bash
# Find PRs without any loom: labels (cached — see "Cached Forge Reads")
"$GH_READ" pr list --state=open --limit 500 --json number,title,labels \
  --jq '.[] | select(([.labels[].name | select(startswith("loom:"))] | length) == 0) | "#\(.number) \(.title)"'
```

**Per-PR gate — `judge-fallback-guard.sh`**: for each candidate PR number
from the search above, run:

```bash
./.loom/scripts/judge-fallback-guard.sh <PR>
```

It prints `KEY=VALUE` lines and exits with a code that names the decision:

| Exit | `DECISION` | Meaning |
|------|------------|---------|
| `0`  | `EVALUATE` | Use the guard's `HEAD_SHA` as `REVIEW_HEAD_SHA` for checkout and the fallback comment. Continue in review-only mode. |
| `10` | `SKIP` | PR author is a bot (`is_bot: true` — Dependabot, Renovate, `github-actions[bot]`, …). Outside the Loom label workflow by construction: the fallback path never labels it, so it can never leave this query's result set through any Loom-side action. Skipped **permanently**, checked **before** the cap. |
| `11` | `SKIP` | **Lifetime cap reached** — `MARKER_COUNT` (total `loom:fallback-evaluated` markers across the PR's *entire* comment history, **not scoped to the current head SHA**) has reached `--cap` (default 20). See "Why the cap is per-PR-lifetime, not per-SHA" below. |
| `12` | `SKIP` | SHA dedup (#5058) — the most recent marker's SHA already equals the current head SHA; nothing changed since the last evaluation. |
| `1`  | — | Environment/`gh` error — treat exactly like any other fallback-queue `gh` failure (see the Pre-Iteration Environment Check in `judge.md`); **never** interpret this as "no work available". |

Also read `VELOCITY_ALERT` from the output — **independent of `DECISION`**: if
`VELOCITY_ALERT=1` (the PR's marker-comment count within the trailing
`--velocity-window-hours`, default 4h, meets or exceeds `--velocity-threshold`,
default 8), surface it loudly regardless of whether the PR was evaluated or
skipped — e.g. a fleet handoff (`.loom/scripts/fleet-send.sh --type handoff`)
or a one-line note in your own turn's output naming the PR and `VELOCITY_COUNT`.
This is a backstop distinct from the cap: it exists so a bug in the cap/dedup
logic itself is loud, not discovered 199 comments later.

**Why the cap is per-PR-lifetime, not per-SHA**: #4972's 199 comments
accumulated on a *single, unchanged* head SHA over 37 hours, so a per-SHA cap
alone would have bounded that specific incident — but a per-SHA-only cap does
not bound a PR that repeatedly force-pushes trivial commits, each reset
resetting a per-SHA counter back to zero. `judge-fallback-guard.sh` counts
markers across the PR's *entire* comment history regardless of how many times
the head SHA has changed, so the lifetime total only ever goes up. The
SHA-based dedup (exit `12`) still runs on top of the lifetime cap for its
original purpose (skip re-evaluation of an unchanged PR between ticks) — it
no longer has to be the *only* bound.

**IMPORTANT: Fallback mode behavior**:
- **DO evaluate the code** thoroughly with same standards as labeled PRs
- **DO provide feedback** via comments
- **DO NOT add workflow labels** (`loom:pr`, `loom:changes-requested`) to unlabeled PRs
- **DO NOT update PR labels** at all - these may be external contributor PRs outside the Loom workflow

**Queue selection (every pass):**
```bash
QUEUE=$(loom-daemon pr-queue --role judge) || exit 1
# Walk EVERY row in order; a held/claimed/pending row never ends the pass.
printf '%s\n' "$QUEUE" | jq -r '.[] | [.number, .mode, .origin, .priorityReason] | @tsv'
```

For each `workflow` row, run the normal claim, CI, evaluation and verdict
workflow above. For each `fallback` row, re-run `judge-fallback-guard.sh <PR>`
immediately before evaluation. The queue already uses this guard for discovery;
the fresh check closes the intervening head/comment race. Exit 10/11/12 means
continue to the next row, exit 1 is an environment failure. Surface its velocity
alert as described above. Evaluate in a PR worktree and post a comment containing
`<!-- loom:fallback-evaluated sha=<evaluated-head> -->`; **do not add Loom workflow
labels, change the contributor branch, or call the normal verdict-label path**.
The same restrictions apply to interactive agent PRs. If a preferred PR needs
a human response or cannot advance, continue to the next candidate.


---

<!-- toc:begin generated by scripts/check-doc-tocs.sh --fix; do not edit by hand -->
**Contents**

- [Independent Second Review (#16709)](#independent-second-review-16709)
<!-- toc:end -->

## Independent Second Review (#16709)

**Independent second review (#16709).** A protected PR (Champion's hold) needs two approvals of one head from two different runtimes, and the daemon draws a Judge step for a `loom:pr` PR whose proof is still one runtime short, on a runtime other than the first. So with `loom:pr` (alone of the verdict labels, `loom:blocked` beside it or not), run `loom-daemon forge verdict-proof <n>`. Its line `LOOM-VERDICT-PROOF INCOMPLETE … head=<sha> runtimes=<list> awaiting-second-runtime…` (exit 10), with `$LOOM_RUNTIME` set and not in `<list>`, makes this pass the second review: claim exactly as step 2 (PR lease, then add `loom:reviewing`), review `<sha>` (the live head; it is the one approved), and post through `post-verdict.sh`, whose gate posts a different-runtime approval of the same head instead of deduping it. Changes requested are posted as usual. Any other answer (COMPLETE, another reason, your runtime listed, no `$LOOM_RUNTIME`, exit 1 or 2) keeps the no-op. Only a daemon-dispatched Judge counts toward the proof: an approval counts only when a daemon Judge step lease on the PR records the session and runtime, so an in-session run reviews for the record but never completes it.
