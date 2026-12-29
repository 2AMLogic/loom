<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/champion-pr-merge.md for skill loom-champion.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

> **Part 7 of 12** of [`champion-pr-merge.md`](./champion-pr-merge.md).

## Held-PR Health Pass (#6720)

**A merge-risk hold governs *merging*. It does not suspend *health reporting*.**
`recency`'s stale route is the only path from `loom:pr` to Doctor (held: only if
`HELD_CI_FAILING=true`, #6852), so a held PR whose mechanical state goes bad must still be reported.

### When this pass runs

Whenever `MERGE_BLOCKED_BY_HOLD=true` — set by the `merge-risk` criterion on **either** hold
outcome:

- the **sticky** hold (`PRIOR_HOLD=true`, no `RELEASE_REASON`), and
- a **fresh** hold posted this tick (any red axis, or "unsure on any axis").

Both block the merge identically, so both get the health pass identically. Do
not implement this for the sticky case only — a first-tick hold rots exactly the
same way.

### What runs, and what does not

| Criterion | Under a hold | Why |
|---|---|---|
| `judge-approval` | Already ran (it gates entry to `merge-risk`) | — |
| `merge-risk` | **Held** — this is the block | The hold itself |
| `critical-files` | **Skipped** | Pure merge gate: it has no remedy and no routing consequence, so evaluating it under a hold would only burn a paginated file read |
| `mergeable` | **Runs** | Mechanical state with a remedy (rebase); must be surfaced |
| `ci-green` | **Runs** | Mechanical state; a held PR whose CI broke underneath it must not do so silently — and it is also the signal `recency` reads to tell a **hold-only** stale PR from a **hold-plus-feedback** one (#6852) |
| `recency` | **Runs** | Mechanical state with a remedy (route to Doctor) — but ONLY when the PR also carries genuine unresolved feedback (`HELD_CI_FAILING=true`, set by `ci-green`). A stale PR whose *only* blocker is the hold itself is left in place, not routed (#6852) |
| Step 2 / Step 3 (pre-merge comment + merge) | **Skipped** | The PR is not merging this pass |

Evaluate `mergeable`, then `ci-green`, then `recency` — in that order. #6852 reorders `recency` and `ci-green` from
their original #6720 sequence: the conflict diagnosis lands first, then CI
status is known, so the routing decision at `recency` can tell a hold-only stale PR
from a hold-plus-feedback one before it acts on either.

### `mergeable` under a hold — surface the conflict, idempotently

```bash
PR_NUMBER=<number>
# The same "0. PR facts" value the mergeable criterion already read.
CHAMPION_KEY=$(git rev-parse --path-format=absolute --git-common-dir | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-12)
MERGEABLE=$(jq -r '.mergeable' "/tmp/loom-champion/$CHAMPION_KEY/facts-pr-$PR_NUMBER.json")

if [ "$MERGEABLE" = "CONFLICTING" ] && [ "${MERGE_BLOCKED_BY_HOLD:-false}" = true ]; then
  CONFLICT_MARKER="<!-- champion:held-pr-conflict-notice -->"
  # Idempotency guard — same discipline as the hold / stale-PR / verdict-janitor
  # notices: one comment per conflict episode, not one per 10-minute tick.
  # `startswith`, not a bare substring match (#5371): a later comment quoting
  # this marker in prose must never suppress the real notice.
  # Cached ("$GH_READ") — a marker grep only answers "did I already post this?".
  if [ "$("$GH_READ" pr view "$PR_NUMBER" --json comments --jq "[.comments[].body] | any(startswith(\"$CONFLICT_MARKER\"))")" = "true" ]; then
    echo "Held-PR conflict notice already posted for #$PR_NUMBER — skipping"
  else
    ./.loom/scripts/post-comment.sh "$PR_NUMBER" --pr --body "$CONFLICT_MARKER
**Champion: Held PR Has Drifted Into Conflict**

This PR is on a merge-risk hold (see the \`champion:merge-risk-hold\` notice above) **and** \`main\` has since moved: \`mergeable\` now reads \`CONFLICTING\`.

The hold is unchanged and still governs the merge — this notice reports *health*, not permission. It is posted so the conflict is visible without anyone enumerating \`mergeable\` by hand.

**What happens next, without any human action:**
- The hold keeps binding; Champion will not auto-merge a conflicted PR either way (the mergeable criterion).
- The PR waits on the hold; it goes to Doctor (\`loom:changes-requested\`, hold kept) only if CI also fails (#6852).

**What a human can do now**, if this should not keep waiting:
- Rebase it yourself, or
- Clear the hold (start a comment with \`clear the hold — <why>\`) and let the normal conflict/Doctor flow take over.

---
*Automated by Champion role*"
    "$GH_READ" --clear-cache   # your own write must not be masked by your own cache
    echo "Posted held-PR conflict notice on #$PR_NUMBER"
  fi
fi
```

**Why a notice and not an immediate route to Doctor.** Doctor's *Priority 1*
queue is exactly "`loom:pr` + `CONFLICTING`", and it excludes every park —
`loom:blocked` (the hold's label since #11861) included — so autonomous Finding
Work never rebases and force-pushes a held PR. That exclusion stands: a
held+conflicting PR is *surfaced* here, and only becomes Doctor's work through
the recency route below (only if `HELD_CI_FAILING=true`, #6852), which lands it
on `loom:changes-requested` (Doctor's *Priority 2* queue, which serves
`loom:changes-requested` + `loom:blocked` with a standing trusted Champion hold
marker, #11861). Conflict alone is a report; conflict plus staleness is a route.

### `ci-green` under a hold — report a broken build, and flag genuine feedback (#6852)

Run the `ci-green` criterion here (ahead of `recency` — see the reordered table above) and capture
its outcome in `HELD_CI_FAILING`, which `recency` below reads to decide whether this is
a **hold-only** stale PR (suspend the route) or a **hold-plus-feedback** one
(route unchanged from #6720):

```bash
PR_NUMBER=<number>
read_ci_checks "$PR_NUMBER"   # from the ci-green criterion's own Verification command

if [ "$NO_CHECKS" = "true" ] || [ "$NO_CHECKS" = "unknown" ]; then
  # No checks configured, or an ambiguous/still-pending read: neither is a
  # CONFIRMED genuine failure. Treating "unknown" as feedback would recreate
  # the treadmill via a different signal — a transient forge blip or a still-
  # running check must not by itself force a rebase-to-Doctor route.
  HELD_CI_FAILING=false
else
  FAILING_CHECKS=$(printf '%s\n' "$CHECKS" | jq -r '.[] | select(.bucket == "fail" or .bucket == "cancel") | .name')
  if [ -n "$FAILING_CHECKS" ]; then
    HELD_CI_FAILING=true
  else
    HELD_CI_FAILING=false
  fi
fi
```

If `HELD_CI_FAILING=true` (failing/cancelled checks on a held PR), post the
ordinary rejection comment from "PR Rejection Workflow → Rejection Comment"
with `CRITERION_KEY="ci-status"`. That path's `REASON_KEY` is already the sorted
list of failing check names, so it comments once per distinct failure and stays
silent across ticks while the failure is unchanged (#4818). Change no labels
here: a broken build on a held PR is a report, and the hold plus the `ci-green` criterion
both already prevent the merge.

`SKIP` outcomes (pending checks, or the ambiguous-empty-read fail-closed of
#6211) produce **no** comment on this path — they are transient by construction
and resolve themselves, and (per the block above) they do **not** count as
`HELD_CI_FAILING=true` either.

### `recency` under a hold — route to Doctor only when there is ALSO genuine feedback (#6852)

Run the recency check exactly as the `recency` criterion specifies. On failure, the route
depends on `HELD_CI_FAILING` from `ci-green` above:

- **Hold-plus-feedback** (`HELD_CI_FAILING=true`): this PR is stale AND carries
  a real, unrelated problem. Use the **"Stale PR (recency check failed),
  hold-plus-feedback or unheld"** block in "PR Rejection Workflow" below — it is
  hold-aware and keys off `MERGE_BLOCKED_BY_HOLD`, and it reuses this same run's `$LAST_ACTIVITY` as
  the notice marker's per-episode key (#6860), and its behavior is byte-for-byte
  what #6720 shipped: route to Doctor, keep the hold.
- **Hold-only** (`HELD_CI_FAILING=false`, or unset because `ci-green` never ran a fresh
  read this pass): this PR's *only* blocker is the standing hold itself — no
  failing check, no other red safety criterion. Routing it to Doctor buys
  nothing: `main` will keep moving faster than the human merge decision
  resolves, so the PR would simply go conflicting and stale again next round —
  the "rebase treadmill" (#6848/#6852). Use the **"Hold-only Stale PR —
  suspend the route"** block in "PR Rejection Workflow" below instead: it
  reports the state once per episode and changes **no label at all**.

Two invariants apply on **both** branches, both load-bearing:

1. **The `<!-- champion:merge-risk-hold -->` marker is preserved.** Never delete,
   edit, or minimize the hold comment on either path. The marker is what makes
   `PRIOR_HOLD=true` on the tick *after* the hold is eventually released or
   Doctor's rebase returns the PR to the merge queue — which in turn is what
   makes Step 2's reversal comment **mandatory** if the PR ever does merge.
   Clearing it would launder a held PR into a never-held one and re-open the
   exact silent-reversal hole #4742 closed. (Doctor's push is a legitimate
   release signal under "Sticky holds" path (c) — the diff genuinely moved, so
   the axes get re-judged. That is re-judgment, not laundering: if blast radius
   is still red the PR is simply re-held, and the idempotency guard keeps that
   silent. What must never happen is the *marker* disappearing.) On the
   hold-only branch this is automatic: nothing on that branch ever touches the
   marker.
2. **`loom:blocked` stays on** — see the decision below.

### `loom:blocked` on the held-and-stale route: KEEP it (#11861)

The route never removes `loom:blocked`, so the PR is never a plain approval
while the hold stands and `merge-pr.sh` refuses it throughout. Doctor and then
Judge still reach it: `pr-queue` serves `loom:changes-requested` (Doctor) and
then `loom:review-requested` (Judge) beside `loom:blocked` when a trusted
Champion hold marker stands. Judge's re-approval restores `loom:pr` +
`loom:blocked`, the janitor exception, and the precheck re-judges the hold
(the push is release (c)). Only a human removes the label.

### What this pass must never do

- **Never merge.** `MERGE_BLOCKED_BY_HOLD=true` means Steps 2 and 3 do not run,
  full stop. Nothing in this section is a release signal.
- **Never clear the hold.** The four release signals in "Sticky holds" are the
  only ones there are, and Champion cannot release its own hold.
- **Never remove or rewrite the hold comment.**
- **Never re-post the hold notice.** The hold-notice idempotency guard still
  governs; this pass adds its own separately-keyed markers precisely so it does
  not collide with it.

---

## Held-PR Census (report every pass, #6720)

A hold is invisible unless someone counts them. The 21-deep pile above was found
only because an operator inspected PR labels by hand. Run this once per Champion
pass — one `gh pr list` call — and put its output in the completion summary
(`champion-common.md` → "Completion Report").

**Counts every Champion hold kind (#6879).** The query keys on the label pair
`loom:pr` + `loom:blocked` (#11861), not on a marker, so critical-file holds
([`champion-critical-file-hold.md`](./champion-critical-file-hold.md)) and
ratification holds ([`champion-ratification-hold.md`](./champion-ratification-hold.md),
#12992) count too; read "Merge-risk holds" (kept for dashboard continuity) as
"Champion-held PRs".
A pre-#11861 hold still on `loom:operator` (not yet migrated by `labels migrate
--holds`) is counted by the second query.

**A hand-released hold is listed, not dropped (#11416).** A merge-risk hold
whose `loom:blocked` a human removed is released (precheck (e)) and merges
next tick unless the `critical-files`, `mergeable`, `recency` and `ci-green` criteria block it; a critical-file one merges
next tick too, pinned to the released head (#13321, #18013) — unless its release
comment named a standing authorization no class confirms, in which case it
**waits for a person** and is listed on the `Released holds waiting on a person`
line (#18013), keyed on the `champion:critical-file-release-waiting`
marker its acknowledgement carries; a ratification
one is released when the trusted keys pass the gate at the current head, or when a trusted person posts the `clear the hold —` instruction
(`champion-ratification-hold.md`, #12992) — the label's absence never releases
it, so `RELEASED` keys on its latest marker being
`champion:ratification-release-respected` (a still-standing marker gets the
label re-armed by the precheck, not listed). Either way the
PR no longer carries the label, so `RELEASED` below lists every open `loom:pr`
PR still bearing a hold marker without it — never silently plain approved
(a critical-file or ratification hold whose last family marker is `-cleared`
was auto-cleared, not listed; a released ratification hold — last marker
`ratification-release-respected`, #14117 — IS listed, since "only a human
releases this, then merges by hand" is exactly its design). A sticky hold
missing its label with no removal on record gets the label back
(precheck), so it stays in `HELD_COUNT`.

```bash
# Cached ("$GH_READ") — an observation scan, never a merge gate.
# `--label` ANDs: loom:pr + loom:blocked is Champion's hold (#11861). A held
# PR out at Doctor keeps loom:blocked beside loom:changes-requested; it is
# counted with its standing marker (a Doctor-cycle-cap park has none).
#
# #13930 degraded census: every "$GH_READ" call is bounded by gh-cached's
# LOOM_GH_TIMEOUT_S — a stalled query fails fast (exit 124, diagnostic on
# stderr) instead of hanging this pass. Any failed census read — the two
# bulk holds queries, the at-Doctor count, or the released list (#14011) —
# contributes nothing and raises HELD_STRUCTURAL_UNAVAILABLE; the Per-PR
# Digest below then marks structural fields unavailable instead of silently
# dropping the digest.
# Never issue a second bulk `pr list` to "recover" — the deliberate
# single-read pin stands; a degraded digest beats a duplicated census read.
HELD_JSON=""
HELD_STRUCTURAL_UNAVAILABLE=0
for H in loom:blocked loom:operator; do
  if ! H_OUT=$("$GH_READ" pr list --label "loom:pr" --label "$H" --search "-label:loom:frozen" \
      --state open --limit 500 --json number,title,createdAt,updatedAt,mergeable,labels,mergeStateStatus,headRefOid,files); then
    HELD_STRUCTURAL_UNAVAILABLE=1   # census query stalled/failed (#13930) — degrade, don't hang
    continue
  fi
  HELD_JSON="${HELD_JSON}${H_OUT}
"
done
HELD_JSON=$(printf '%s' "$HELD_JSON" | jq -s 'add // [] | unique_by(.number)')
# Same marker set as Step 1's $HOLD_TABLE below (#13885) and RELEASED's
# per-kind selectors (#13875) — extend all three together when a hold kind is
# added. Each kind's "no longer standing" markers: merge-risk clears via a
# contains() block (embedded in the pre-merge comment), critical-file and
# ratification clear/release via standalone notices (the same set doctor.md's
# CHAMPION_HELD_CONFLICT uses).
# #14117: a marker being present is not that hold standing — count the PR
# when ANY kind stands (per kind, the hold marker's latest comment index
# must outdate the kind's latest cleared/released notice: the MR_STANDS
# rindex idiom from champion-critical-file-hold.md). The previous selector
# excluded a PR on ANY cleared marker, dropping a held PR whose *other*
# hold still stands.
if ! HELD_AT_DOCTOR=$("$GH_READ" pr list --label "loom:changes-requested" --label "loom:blocked" --state open --limit 500 --json number,labels,comments \
  --jq '[.[] | select(any(.labels[]?.name; . == "loom:frozen") | not) | select(
      ([.comments[].body] | (map(startswith("<!-- champion:merge-risk-hold -->")) | rindex(true)) as $h | (map(contains("<!-- champion:merge-risk-hold-cleared -->")) | rindex(true)) as $c | $h != null and ($c == null or $h > $c))
      or ([.comments[].body] | (map(startswith("<!-- champion:critical-file-hold -->")) | rindex(true)) as $h | (map(startswith("<!-- champion:critical-file-hold-cleared -->")) | rindex(true)) as $c | $h != null and ($c == null or $h > $c))
      or ([.comments[].body] | (map(startswith("<!-- champion:ratification-hold -->")) | rindex(true)) as $h | (map(startswith("<!-- champion:ratification-hold-cleared -->") or startswith("<!-- champion:ratification-release-respected -->")) | rindex(true)) as $c | $h != null and ($c == null or $h > $c)))] | length'); then
  HELD_STRUCTURAL_UNAVAILABLE=1   # the at-Doctor read stalled too (#14011) — the 0 below is degraded, not a fact
  HELD_AT_DOCTOR=0   # never feed a failed read's partial stdout to the arithmetic
fi
HELD_AT_DOCTOR=${HELD_AT_DOCTOR:-0}   # a bounded-but-failed read degrades to 0, never breaks the arithmetic (#13930)

HELD_COUNT=$(( $(printf '%s\n' "$HELD_JSON" | jq 'length') + HELD_AT_DOCTOR ))
HELD_CONFLICTING=$(printf '%s\n' "$HELD_JSON" | jq '[.[] | select(.mergeable == "CONFLICTING")] | length')
# Oldest by PR creation — the age of the head of the pile.
OLDEST_CREATED=$(printf '%s\n' "$HELD_JSON" | jq -r 'min_by(.createdAt) | .createdAt // empty')
if [ -n "$OLDEST_CREATED" ]; then
  OLDEST_TS=$(date -u -j -f "%Y-%m-%dT%H:%M:%SZ" "$OLDEST_CREATED" +%s 2>/dev/null || \
              date -d "$OLDEST_CREATED" +%s 2>/dev/null)
  OLDEST_DAYS=$(( ($(date +%s) - OLDEST_TS) / 86400 ))
else
  OLDEST_DAYS=0
fi

HELD_NOTE=""
[ "$HELD_STRUCTURAL_UNAVAILABLE" = 1 ] && HELD_NOTE=" — census read stalled: enumeration may be partial, structural fields unavailable (#13930)"
echo "Merge-risk holds: $HELD_COUNT open PR(s) — $HELD_CONFLICTING conflicting, $HELD_AT_DOCTOR out at Doctor, oldest ${OLDEST_DAYS}d${HELD_NOTE}"
# #14117: the ratification family is listed here too — its released state is
# a LATEST `ratification-release-respected` marker (the one hold kind whose
# design is "only a human releases this, then merges by hand"); a ratification
# hold whose last family marker is `-cleared` was auto-cleared, not listed.
# #16698: enumerate open `loom:pr` candidates via bounded, paginated REST pages
# (filtering ordinary issues and blocked/operator/frozen PRs before reading any
# comments), then read each surviving PR's trusted comments across all comment
# pages via `loom-daemon forge trusted-comments --fetch N`. Replaces the bulk
# GraphQL `pr list --json number,comments` query (HTTP 502 on 152+ PRs) and
# evaluates release markers chronologically on trusted comments only. Any
# failed candidate or comment page discards the partial list and raises
# HELD_STRUCTURAL_UNAVAILABLE (#14011).
RELEASED=""
RELEASED_WAITING=""   # #18013: of RELEASED, the ones whose release named a standing authorization no class confirms — Champion merges none of them
RELEASED_OK=1
RELEASED_CANDIDATES=""
RELEASED_PAGE=1
while :; do
  # Count the full REST page for pagination, including loom:frozen PRs.
  # RELEASED_PAGE_NUMS filters them out before any comment fetch.
  if ! RELEASED_PAGE_JSON=$("$GH_READ" api "repos/{owner}/{repo}/issues?state=open&labels=loom:pr&per_page=100&page=$RELEASED_PAGE"); then
    RELEASED_OK=0
    break
  fi
  if ! RELEASED_PAGE_COUNT=$(printf '%s\n' "$RELEASED_PAGE_JSON" | jq -r 'if type == "array" then length else error("expected array") end' 2>/dev/null); then
    RELEASED_OK=0
    break
  fi
  case "$RELEASED_PAGE_COUNT" in
    ''|*[!0-9]*) RELEASED_OK=0; break ;;
  esac
  if ! RELEASED_PAGE_NUMS=$(printf '%s\n' "$RELEASED_PAGE_JSON" | jq -r '.[] | select(.pull_request != null and (any(.labels[]?.name; . == "loom:blocked" or . == "loom:operator" or . == "loom:frozen") | not)) | .number | select(type == "number" and . == floor)' 2>/dev/null); then
    RELEASED_OK=0
    break
  fi
  if [ -n "$RELEASED_PAGE_NUMS" ]; then
    RELEASED_CANDIDATES="${RELEASED_CANDIDATES}${RELEASED_PAGE_NUMS}
"
  fi
  if [ "$RELEASED_PAGE_COUNT" -lt 100 ]; then break; fi
  RELEASED_PAGE=$((RELEASED_PAGE + 1))
done
if [ "$RELEASED_OK" = 1 ]; then
  RELEASE_DEFS='
  def lead: sub("^[[:space:]]+"; "") | split("\n")[0]
    | match("^[^.?!]*[.?!]?").string
    | sub("^@[A-Za-z0-9_-]+[[:space:]]+"; "")
    | sub("^please[[:space:]]*,?[[:space:]]*"; ""; "i");
  def is_release_instruction: lead as $l
    | ($l | test("\\?[[:space:]]*$") | not)
    and ($l | test("^(clear|clearing|cleared|lift|lifting|lifted|override|overriding)([[:space:]]+(this[[:space:]]+|the[[:space:]]+)?hold\\b|[[:space:]]*[:,.—-]|[[:space:]]*$)|^merge[[:space:]]+(it[[:space:]]+)?anyway\\b|^ok[[:space:]]+to[[:space:]]+merge\\b|^proceed[[:space:]]+with[[:space:]]+(the[[:space:]]+)?merge\\b"; "i"));
'
# `release_basis`: what one comment says about who decided (#18013). "" unless it is a
# release instruction on the trusted thread by neither a bot nor Champion; `authorization`
# when it cites a standing authorization, names a configured class ($classes, matched
# literally), or says it was auto-selected; else `decision`, only from an operator
# (`isOperator`, the daemon's authority test: a trusted service account decides nothing).
# `release_state`: the episode's answer, the one rule the tick and the census share.
# A waiting notice records the instruction it assessed (`release-assessed at=`), so
# only LATER instructions can change it, wherever they sit in the thread. No
# instruction at all is `unconfirmed`.
BASIS_DEFS='
  def release_basis($classes):
    select(((.author.login // "") | test("\\[bot\\]$") | not)
      and (.body | test("^<!-- champion:|Automated by [A-Za-z]+ role") | not))
    | . as $m | .body | select(is_release_instruction) | . as $b
    | if test("standing[ -]?authorization|auto[ -]?selected|not an operator ruling|--yolo"; "i")
         or any($classes[]; . as $id | ($b | split($id)) as $p
              | any(range(1; $p | length); . as $n
                  | ($p[$n - 1] | test("[A-Za-z0-9_-]$") | not) and ($p[$n] | test("^[A-Za-z0-9_-]") | not)))
      then "authorization"
      elif $m.isOperator == true then "decision"
      elif $m.isOperator == false then empty
      else error("operator authority unread") end;
  # `$head` is the current head, `$since` the latest re-apply of the label: an
  # older decision or acknowledgement belongs to an earlier label episode.
  def audited($head):
    .isOperator == true and (.body | startswith("**Champion hold released by operator** @")
      and contains("<!-- champion:hold-released-by-operator head=" + $head + " -->"));
  def release_state($classes; $head; $since):
    . as $c
    | ([range(0; $c | length) | select($c[.].body | startswith("<!-- champion:critical-file-hold -->"))] | last // -1) as $i
    | ([$c[($i + 1):][] | select($since == "" or (.createdAt // "") > $since)] ) as $ep
    | ([$ep[].body | select(startswith("<!-- champion:critical-file-release-waiting -->"))] | last) as $w
    | ((($w // "") | [capture("champion:release-assessed at=(?<a>[^ ]*) ")][0].a) // "") as $seen
    | ([$ep[] | select($w == null or (.createdAt // "") > $seen) | . as $m
        | (if audited($head) then "decision" else release_basis($classes) end)
        | {state: ., at: ($m.createdAt // "")}] | last)
      // {state: (if (($w // "") | contains("release-basis state=authorization-uncovered")) then "authorization" else "unconfirmed" end), at: $seen};
'
# The configured class ids. A failed read, or a seat that does not know the set
# (`tier=unresolved`, which still exits 0), leaves this empty, never `[]`.
CF_CLASSES=$(loom-daemon config get champion.standingAuthorizations --json 2>/dev/null \
  | jq -c --arg private "${LOOM_PRIVATE_WORKSPACE:-}" 'if .tier == "unresolved" or ($private == "1" and .tier != "dispatcher") then empty
      else [(.value // [])[] | .id // empty | tostring | select(length > 0)] end' 2>/dev/null)
  RELEASED_CANDIDATES=$(printf '%s' "$RELEASED_CANDIDATES" | awk 'NF && !seen[$0]++')
  for RELEASED_PR in $RELEASED_CANDIDATES; do
    if ! RELEASED_COMMENTS=$(loom-daemon forge trusted-comments --fetch "$RELEASED_PR" --gh-shape </dev/null); then
      RELEASED_OK=0
      break
    fi
    if ! RELEASED_MATCH=$(printf '%s\n' "$RELEASED_COMMENTS" | jq -r '
      if type != "array" then error("expected array") else
        [.[].body // ""] | "<!-- champion:critical-file-hold" as $cf |
        (any(.[]; startswith("<!-- champion:merge-risk-hold -->"))
          or ([.[] | select(startswith($cf))] | last // "" | startswith($cf + " -->"))
          or ([.[] | select(startswith("<!-- champion:ratification-hold") or startswith("<!-- champion:ratification-release-respected"))] | last // "" | startswith("<!-- champion:ratification-release-respected -->")))
      end' 2>/dev/null); then
      RELEASED_OK=0
      break
    fi
    case "$RELEASED_MATCH" in
      true)  RELEASED="${RELEASED:+$RELEASED }#$RELEASED_PR"
             # #18013: does it still wait for a person? In an open episode, anything but
             # an operator's decision (`release_state`, the tick's own rule) does,
             # whatever an older acknowledgement says. With the class set or the
             # operator flag unread the line is unavailable, never `none`.
             # The same boundary as the tick: the current head, and the latest re-apply of the label.
             if [ -z "$CF_CLASSES" ]; then
               RELEASED_WAITING_UNREAD="standing-authorization classes unread"
             elif ! RELEASED_HEAD=$(gh pr view "$RELEASED_PR" --json headRefOid -q .headRefOid </dev/null) \
               || ! RELEASED_SINCE=$(gh api "repos/{owner}/{repo}/issues/$RELEASED_PR/events" --paginate --jq \
                 '.[] | select(.event == "labeled" and .label.name == "loom:blocked") | .created_at' </dev/null); then
               RELEASED_WAITING_UNREAD="head or label events unread"
             elif RELEASED_SINCE=$(tail -n1 <<<"$RELEASED_SINCE")
               RELEASED_HOLD_AT=$(jq -r '[.[] | select(.body | startswith("<!-- champion:critical-file-hold -->"))] | last | .createdAt // ""' <<<"$RELEASED_COMMENTS" 2>/dev/null)
               [[ "$RELEASED_SINCE" > "$RELEASED_HOLD_AT" ]] || RELEASED_SINCE=""
               ! RELEASED_WAITS=$(printf '%s\n' "$RELEASED_COMMENTS" | jq -r --argjson classes "$CF_CLASSES" --arg head "$RELEASED_HEAD" --arg since "$RELEASED_SINCE" "$RELEASE_DEFS$BASIS_DEFS"'
               ([.[].body | select(startswith("<!-- champion:critical-file-hold -->") or startswith("<!-- champion:critical-file-hold-cleared -->"))]
                 | last // "" | startswith("<!-- champion:critical-file-hold -->"))
                 and (release_state($classes; $head; $since).state != "decision")' 2>/dev/null); then
               RELEASED_WAITING_UNREAD="operator authority unread"
             elif [ "$RELEASED_WAITS" = true ]; then
               RELEASED_WAITING="${RELEASED_WAITING:+$RELEASED_WAITING }#$RELEASED_PR"
             fi ;;
      false) ;;
      *)     RELEASED_OK=0; break ;;
    esac
  done
fi
[ -z "${RELEASED_WAITING_UNREAD:-}" ] || RELEASED_WAITING="unavailable ($RELEASED_WAITING_UNREAD)"
if [ "$RELEASED_OK" != 1 ]; then
  HELD_STRUCTURAL_UNAVAILABLE=1   # a candidate or comment page failed (#14011, #16698) — "none" below may be an artifact, not a fact
  RELEASED=""   # never echo a failed read's partial list
  RELEASED_WAITING="unavailable (released-hold scan failed)"
fi
echo "Released holds, not yet merged: ${RELEASED:-none}"
echo "Released holds waiting on a person: ${RELEASED_WAITING:-none}"
```

**Report it even when it is zero** — the command above already emits
`Merge-risk holds: 0 open PR(s) — 0 conflicting, 0 out at Doctor, oldest 0d` for
an empty set (and `Released holds, not yet merged: none`, `Released holds
waiting on a person: none`); copy them verbatim rather than omitting them. A line that
only appears when something is wrong is a line nobody learns to read; the point
is that a *growing* pile shows up in the ordinary summary. Never state these
numbers from memory or a previous pass — run the query in the pass you report
it in.

**A released critical-file PR merges by itself (#18013).** Since the handoff
covers direct-mode repositories, a release at the current head is merged by
Champion's next pass; the two `Released` lines are what is left. `not yet
merged` names a PR whose merge is still pending (a queue, or a remaining
criterion not yet green); `waiting on a person` names one Champion will never
merge on its own — a release with no operator instruction, or one citing a
standing authorization that does not cover the PR — and is the operator's queue: each needs a comment of
their own opening `clear the hold — <why>` (naming no authorization), or a
re-applied `loom:blocked`.
