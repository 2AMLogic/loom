# Champion's Critical-File Durable Hold — Rationale and History

Reference material for
`defaults/.claude/commands/loom/champion-critical-file-hold.md`, which carries
the normative rules and the tick itself. Nothing here is an instruction; this
file exists so the prompt that *is* inlined into every Champion session does not
have to carry the incident narrative that explains it (issues #6879, #9016,
#9416; same motivation as `champion-file-split-history.md`).

## Why a durable hold and not a transient retry (#6879)

The `judge-approval`, `mergeable`, `recency` and `ci-green` criteria of `champion-pr-merge.md` → "Safety Criteria" are mechanical
failures: they clear on their own, or on the next push, so they use the shared
"Transient failures" template in that file's "PR Rejection Workflow". A
critical-file FAIL is not like them. It is a **one-way terminal state** —
nothing about a diff's critical-file-ness changes without a human decision or a
later push that narrows the diff — so it gets a durable hold on the `merge-risk` criterion's
pattern instead: `loom:blocked` with a reason-only park record (#11861; it was
`loom:operator` before that label became a no-op for every role).

It does **not** need the `merge-risk` criterion's sticky-hold judgment-call machinery (#4742).
That machinery exists because `merge-risk` is a judgment call that a later re-read might
answer differently, so a hold has to be pinned lest it "silently evaporate".
The `critical-files` criterion's check-loop is a deterministic file-pattern match: the same diff
always produces the same verdict, and nothing but the file list can change it.

## Why the operator's release is the label's ABSENCE (#9016)

The hold's whole purpose is "a human decides this one". The decision used to
end in a hand merge (#18013 made the merge after a release Champion's own), and
until #9016 even that path did not work, for a reason that is worth recording
because the fix had two plausible shapes and only one was safe:

The hold keeps `loom:pr` (Judge really did approve) and adds the hold label
(`loom:operator` until #11861, `loom:blocked` since).
`merge-pr.sh` refuses any PR carrying both at once — the verdict-contradiction
guard #8112, which has **no** override flag by design. So the operator's only
route was to remove the label and merge; but the next Champion tick
re-added it, because the `critical-files` criterion verdict is deterministic and nothing on the
PR recorded that a human had already decided. On merge train #8996 (2026-09-26)
the label came back 1m42s after the operator's release comment; the PR merged
only by removing the label and running `merge-pr.sh` in the *same* shell command.

The tempting fix — relax #8112 — was rejected: that guard is the thing standing
between the fleet and a merge of a PR whose verdict state contradicts itself.
#9016 left it exactly as strict and made the **release** durable instead: a
hand-removed hold label, while the episode is open and the change the PR
makes has not moved, *is* the release signal. Champion records it, stands down on
the label, and says so once.

That inference is sound because Champion never removes the hold label while
an episode is open: since #11861 the label is `loom:blocked` and it stays on
through a Doctor round-trip too, so "an open episode + the label absent" can
only mean a human removed it.

The label staying on through that round-trip had a second consequence (#14833):
with the label present, a FAIL tick used to stand silent even when the head had
moved, so no `champion:hold-state` record ever named the new head and
`merge-pr.sh --release-hold` refused the release forever (the only way through
was stripping `loom:blocked` by hand, unaudited). The `stands` answer is now
head-scoped: a FAIL with the label on and the latest state marker at an older
(or unrecorded) head posts the hold notice again for the current head — one
notice per held head, no equivalence carry, the label's presence being the
operator's standing decision.

### Two other shapes that were rejected

- **Dropping `loom:pr` while on hold.** Its human path is `merge-pr.sh
  --allow-unapproved`, which asserts "nobody reviewed this". That is false here:
  Judge did approve, and the hold is about the *file list*, not the review.
- **A distinct `loom:critical-file-hold` label.** A new fleet-wide label plus a
  `merge-pr.sh` guard change, to carry state the existing marker and label
  already carry between them.

## Why the release survives an equivalent head move (#9416)

#9016 scoped the release to a head SHA. That was one step too literal: it made
every tree-identical re-date push (#8248's freshness remedy, #8508, retired by
#12063) re-arm a hold
the operator had already released on a byte-identical diff. #9348 paid that tax
four times to land one PR on 2026-09-28.

The `critical-files` criterion verdict is a pure function of the PR's **file list**, so the
operator's decision is a decision about the *change*, not about a commit id. The
release is therefore scoped to the change, and whether the change survived a head
move is re-derived from the repository by `loom-daemon forge verdict-equivalent`
— the same evidence function the Judge-verdict staleness machine uses
(`loom-daemon/src/verdict_equivalence/`, exposed to shell callers as one verb so
no second comparison can drift from it; that drift is exactly what #9576 cost).

An audit of 16 merged PRs whose heads moved after approval found six moved
heads: four clean fleet merges of `main`, two rebases, all six with
byte-identical patches.

### Unreadable compares and the requested-change carry (#13114)

Two further cases cost operators a second release for the same concern:

- **An unreadable forge compare.** `patch_identity` retries a compare that gives
  no parsable answer twice (fixed short backoff, no loop) before answering
  "could not tell", then (#13359) compares the two heads' merge-base-relative
  patches from local git (hunk headers ignored; equal non-empty patches keep the
  release, anything else is "could not tell"). Only when both reads fail does the
  hold re-arm (fail closed), naming each failed read, and its reason line carries `equivalence=unread`, and the re-arm's
  `hold.transition` record uses the trigger `champion_role_equivalence_unread`,
  so an outage is countable apart from a real change. An unreadable PR base
  branch likewise carries `equivalence=base-unread` and the trigger
  `champion_role_equivalence_base_unread` (#13149); any other `equivalence=…`
  text maps to plain `champion_role`, never to the raw string.
- **A Doctor push that makes only the requested change.** A trusted human
  comment (the #9548 rule; never a bot or Champion) posted after the hold may
  carry one `release-scope: <path> [<path>...]` line naming the paths the Doctor
  was asked to change. The tick passes them as `forge verdict-equivalent
  [--repo "$LOOM_REPO"] --allowed-paths`; the verb answers `EQUIVALENCE_KIND=requested-change` only
  when the per-file delta between the two three-dot compares is non-empty and
  lies wholly inside that set. The release comment records the kind and the
  paths so the Judge's re-verdict can confirm the change. Any other delta, no
  line, or either kill switch (`LOOM_VERDICT_EQUIVALENCE`,
  `LOOM_VERDICT_TREE_CARVEOUT`) re-arms as before. Judge verdicts never carry on
  this kind (`verdict-staleness-guard.sh` passes no paths), and CI is not
  exempted.

Three properties are not negotiable, and the prompt restates each one:

1. **Evidence, never shape.** No commit message, author, or ref-update shape is
   read, and a marker is never evidence — on a public repo an outsider or a
   foreign Loom install can write any marker (#9548).
2. **Fail closed.** Only a literal `EQUIVALENCE_KIND=` line respects the release.
   An absent binary, a daemon predating the verb, a `gh` outage, a shallow clone,
   a missing object, a `merge-tree` conflict, or either kill switch re-arms the
   hold — the pre-#9416 behavior, which costs one extra operator removal and
   never an unreviewed merge. The re-arm notice quotes the verb's one-line
   reason (#10875), so "could not compare" is never mistaken for a real change.
3. **The hold is what is exempted, never a check.** CI re-runs against the new
   head regardless of which equivalence carried the release.

The conservative arm is still needed for what evidence cannot settle: a push that
really did change the diff between the operator's removal and the next tick.
Re-arming costs one more removal; reading it as a release for an unseen diff
would cost a critical-file change merged with nobody having looked at it.

## Re-dates around a merge, and untrusted reads (#10875)

On #10857 (2026-10-08) a released hold re-armed twice. The trace from the
trusted comments, the label timeline and the recorded vs live heads showed both
re-arms were fail-closed on real evidence: one span carried a Doctor commit that
edited `ci.yml`, the other a merge of `main` with a hand-resolved conflict. Each
re-arm landed minutes after a re-date push, so it looked like the re-date
re-armed it. The trace also showed a real gap. That history (no-op, no-op,
merge, no-op, no-op) could never be proven even when the merge was clean,
because `clean-merge` accepted only `head = merge(recorded, base)`. That kind
now peels tree-identical single-parent commits on either side of each merge,
and through earlier clean merges, using git objects only. A real commit, a
hand edit or a conflict anywhere in the chain still refutes.

When `forge trusted-comments` cannot run, the tick reads the raw comments. Those
may hold but never release: a `none`/`respect` decision on an unfiltered read
becomes `defer` (no write), so a forged release marker can neither suppress a
hold durably nor be re-recorded as one. Coverage:
`defaults/scripts/tests/test-critical-file-hold-tick.sh` executes the shipped
tick, and `verdict_equivalence/noop_chain_tests.rs` covers the proof.

## The audit trail

A respected release posts a `<!-- champion:critical-file-release-respected -->`
comment carrying two further markers:

- `<!-- champion:hold-state head=<sha> -->` — the same marker the `merge-risk` criterion
  records and `merge-pr.sh` reads back at merge time (#7419), so an operator
  merging some other head already gets a staleness warning for free. On an
  equivalent head move this line is **re-anchored** at the new head, which is
  also what lets the next tick take the cheap same-head arm with no API call.
- `<!-- champion:hold-equivalence kind=<kind> [from=<sha> to=<sha>] -->` — which
  equivalence carried the release (`tree`, `clean-merge`,
  `rebase-patch-identical`, or `same-head`). An audit record only: no code path
  reads it back as evidence, for the #9548 reason above.

No marker comment is ever rewritten or deleted. A cleared notice ends an episode;
a later FAIL is a fresh episode, never a permanent exemption.

## Handoff for a released PR (#13321, #18013)

The release is the operator's decision; the merge is mechanical. A released PR
that nobody merges is a stall whose only record is a comment on the PR. On
2026-12-28 four approved, green, mergeable PRs across the fleet had waited up
to ten days after a release: on a `merge-queue` repo the operator cannot even
finish the merge (`merge-pr.sh` holds, exit 5, for lack of the
`loom/merge-authorization` context that only the queue handoff posts, and
`forge merge-queue step` needs the status-posting credential, which lives on
fleet hosts by design); on a direct-mode repo the rule said "releasing hands the
merge to the operator", the release acknowledgement said `merge-pr.sh <N>`, and
nobody came back. The issue was found by hand (#18013).

So when the tick finds `loom-daemon forge merge-queue mode` answering a literal
`mode=queue` or `mode=direct`, a **released** PR is merged by Champion, exactly
as an ordinary approved PR is: the tick prints
`CF-RELEASED-HANDOFF pr=N head=<sha> mode=<queue|direct>`, `critical-files` is
treated as passed for that pass, the other criteria run as usual, and Step 3
merges pinned to the released head — `forge merge-queue step --approved-sha <sha>`
hands a queue repo to the queue; a `DIRECT` answer falls through to
`merge-pr.sh --auto --expected-head <sha>`. Step 2's critical-file bullet records
the release (`champion:critical-file-release head=<sha>`) instead of claiming
no critical file was modified. No new flag or config key: the existing release
record is the evidence.

The handoff is gated, each leg failing closed:

| Case | Result |
|---|---|
| `released` at the current head (or carried there by #9416/#13114 equivalence), trusted record, `loom:blocked` absent, the release comment names no standing authorization | handoff |
| `held`, `none`, `stands`, `rearm`, `defer` (untrusted or unreadable marker read) | no handoff |
| `loom:blocked` present (it is shared with the `merge-risk` hold) | no handoff |
| head moved after the release and not provably equivalent | re-armed hold, no handoff; Step 3 also re-reads the head and refuses a mismatch |
| no operator instruction (a bare removal), or one naming a standing authorization no class confirms | no handoff; acknowledged as *waiting for a person* (#18013, below) |
| the step draw's Champion re-evaluation ladder: a `champion_merge` rung not yet due, for the evaluated head | no Champion step is dispatched, so no row above runs: no handoff and no comment. The daemon log names the PR, its head and the due time, once per rung: `champion_merge not drawn at head <sha>: re-evaluation ladder rung <n> holds until <time> (#16798)` |
| a rung for an earlier head | the draw checks the remaining gates. Its log names the blocking reason, or records dispatch when Champion receives the PR |
| an older daemon, an unreadable `mode` answer | no handoff; the operator merges with `merge-pr.sh`, as before. Step 3 never takes an older daemon's compat path for a handoff |

The two ladder rows are a gate **before** the tick: nothing in `champion-critical-file-hold.md` runs until the step draw dispatches the PR. Every Champion step that ends `held` writes its next rung into the PR body, beside the park record: `<!-- loom:reeval step=champion_merge rung=<n> next=<time> head=<sha> -->`, 1 h doubling to 7 d. Before #16798, a PR on rung 7 waited until the next day even after approval at a new head and an operator release. Champion reports the commit it evaluated on its final `held` line. A later push lifts that rung and its local mirror. Other cooldowns and queue checks still apply. An outcome or marker without a head keeps its time-based delay. A release at the same head lifts the rung at once, and once: the rung records the release it evaluated.

A second release at the same head (#17697). The first release can end `held` again — Champion respects the critical-file release, then another criterion holds the PR and the label returns. Removing the label once more is a new release, but the removal itself leaves nothing the tick can read: `RestIssue` carries the labels as they are now and no label events. So an ordinary merge also records which release it evaluated from the trusted thread around it, as `thread=<hex>` on the same rung marker: Champion's hold notices, and the trusted comments that are not Champion's own output. The rung, its local mirror and the captain's hold all compare that value (`HoldObservation::changed_since`), so they agree on whether a release is new:

| On the PR since the run that ended `held` | The next removal of `loom:blocked` is |
|---|---|
| a new Champion hold notice, or a trusted comment that is not Champion's own (a release comment, a Judge verdict) | a **new release**: the rung lifts and the captain grants before its timer, on any crew |
| Champion's `<!-- champion:critical-file-release-respected -->` (or a ratification release) alone | the **same release**: the rung lifts, because the comment is a new trusted input, but the captain keeps its timer |
| nothing new | the **same release**: the rung holds until `next` |
| a base move alone | not a release: the rung lifts, the captain keeps its timer |

One release still buys one run. A removal that leaves nothing new on the PR has nothing to be told apart by, and waits for `next` and for the captain's timer; a release comment with the removal is what makes it seen. A claim whose inputs could not be completed (CI, the base tip or the formal reviews unread, or a comment listing that does not match the row's comment count) carries the step and the head alone, with no thread: a first release is still granted on those, and a second is not read as new. Bookkeeping comments (lease, claim and stand-down records) never count.

Step 3 merges a handed-off PR only on the protocol's own answer for the released
head: the queue on a queue outcome, `merge-pr.sh --expected-head <sha>` on a proven
`DIRECT`, and never an older daemon's compat path. Who may release and the hold
criteria are unchanged. A released PR that fails a remaining criterion (CI pending,
for instance) is re-evaluated next pass like any other approved PR; the release does
not expire.

### A release that names a standing authorization (#18013)

Two of the four PRs above were released by a `/fleet:decide` round under `--yolo`:
it removed `loom:blocked` and posted, under the operator's own account, a comment
opening `clear the hold — the standing authorization \`locked-deps-only\` … covers
this critical-file hold`, marked *auto-selected, not an operator ruling*. The class
did not cover either PR (each added registry packages to `Cargo.lock`), Champion's
acknowledgement said so in a correction paragraph, and then recorded "Released by
Operator … your release". The label's absence was read as a person's decision
because the comment's author is a person; the stated basis said otherwise.

A release is evidenced only by the **latest** `loom:blocked` transition: a person's
removal after the hold notice. An earlier removal does not outlive a re-applied
label. The label alone does not say who decided, and an automated release may
remove it before, or without, stating its basis. So a bare removal is
`unconfirmed`: it waits for an operator's own instruction, with no timer.

So the tick reads the basis, mechanically. Of the non-bot, non-Champion comments
on the trusted thread posted after the latest hold notice, the latest **release
instruction** decides. "Instruction" is the merge-risk precheck's question-aware
predicate (`RELEASE_DEFS`: "OK to merge?" is none). It makes the basis
`authorization` when it says `standing authorization`, names a configured class
id (matched literally), or says it was auto-selected (`--yolo`, "not an operator
ruling"); otherwise it makes it `decision`, but only from an account with operator
authority (`isOperator`, the daemon's `TrustPolicy::is_operator`; a trusted
service account's instruction is ignored). No instruction makes it `unconfirmed`.
If the class set or the operator flag cannot be read, nothing is acknowledged and
nothing hands off. A waiting notice records the instruction it assessed
(`champion:release-assessed at=`), so only a later one changes the answer, wherever
it sits in the thread, and retiring the named class changes nothing. The census
derives its answer from the same rule (`release_state`), not from which
acknowledgement was posted last. On a FAIL no class covers the PR — otherwise this
criterion would have passed — so an `authorization` release names something that
does not apply. Anything but `decision` gets:

- no handoff, so no merge by Champion, in either mode;
- the acknowledgement is **Champion: Critical-File Hold Released — Waiting for a
  Person**, opening `<!-- champion:critical-file-release-waiting -->`
  beside the usual `hold-state` record (so the episode stays `released` at that
  head and the label is never re-added), asking the person for a comment of their
  own opening `clear the hold — <why>` (see below) and quoting the evaluator's
  `STANDING_AUTH_WHY` when the shell has it;
- the Held-PR Census lists the PR, while no operator has decided, on its
  `Released holds waiting on a person`
  line (and the pinned digest's **Released, waiting on a person** row), copied
  into every Champion completion report — the one released population with no
  automated exit.

An acknowledgement written before this rule says "released"; the tick
records the wait once at that head (`none` row), so the two live PRs surface without
another release. A later release instruction that names no authorization is a
person's decision: it gets the ordinary acknowledgement (which the daemon's queue
clear gate reads; the waiting one is not a clear), hands off (in direct and queue
repos) and leaves the census line. That comment is the supported personal release here, because
`merge-pr.sh --release-hold` requires `loom:blocked` and so refuses while the
label is off. A question that merely mentions an
authorization is not a release instruction; a bot's or an outsider's comment is
nobody's basis; the queue's clear gate reads the waiting notice as the hold
still standing, over any earlier release acknowledgement; and a re-armed hold opens a new episode whose window starts at
its own notice. A release that cites a class which *does* cover the PR never
reaches the tick: `standing_auth_eval` passes the criterion and the ordinary
PASS row closes the episode.

**A release needs evidence.** The handoff also requires a person's removal of
`loom:blocked` after the latest hold notice, read from the PR's events: the notice
posts before the label add and a failed add is silent. A hold whose label is off
with no removal on record is asserted again; an unread events list changes nothing.

## Workflow files need the `workflow` token scope (#10539)

A hold whose PR touches `.github/workflows/` ends in a human `merge-pr.sh`, and
GitHub 403s that merge unless the operator's `gh` token has the `workflow` scope
(see `github-authentication.md`). The hold comment therefore appends the fix
(`gh auth refresh -h github.com -s workflow`) for such PRs, and only for them;
`merge-pr.sh` also refuses up front with the same command.

## Where the release decision binds (#18013)

- **Without the label.** `champion-hold classify` answers `champion-hold detail=critical-file` for a `loom:pr` PR whose latest critical-file record is a hold or waiting notice, or an acknowledgement that has no decision basis, names another head, or predates a re-apply of `loom:blocked`. The default Champion profile and Step 3 both merge only on `clear`.
- **One label episode.** Re-applying `loom:blocked` expires earlier decisions, in the tick and in the census.
- **Scope.** Only an operator's `release-scope:` line carries a changed diff.
- **Audited release.** An operator's `merge-pr.sh --release-hold` record for the current head is a decision, so a merge that failed after it is retried.
