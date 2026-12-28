<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/champion-critical-file-hold.md for skill loom-champion.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

> **Part 2 of 2** of [`champion-critical-file-hold.md`](./champion-critical-file-hold.md).

## Handoff for a released PR (#13321, #18013)

The release is the human decision; the merge is mechanical. A released PR that
nobody merges is a stall with no surface but its own comment: on 2026-12-28 four
approved, green, mergeable PRs across the fleet had waited up to ten days after a
release. On a `merge-queue`
repo the operator cannot even finish it (`merge-pr.sh` holds for the missing
`loom/merge-authorization` context, which only the queue handoff posts). So when
the tick prints `CF-RELEASED-HANDOFF pr=N head=<sha> mode=<queue|direct>`
(`CF_HANDOFF=1`), `champion-pr-merge.md` treats `critical-files` as passed **for
this pass only**, runs the remaining criteria as usual, and Step 3 merges pinned
to the released head: `forge merge-queue step --approved-sha <sha>` hands a
`queue` repo to the queue, and a `direct` answer falls through to
`merge-pr.sh --expected-head <sha>`. It adds no flag or config key, and nothing
else changes:

- **A release needs evidence**: the latest `loom:blocked` transition in the PR's events is
  a person's removal after the latest hold notice. An absent label alone is not one.
- **A release needs an operator's instruction**: a comment after the latest hold notice
  opening `clear the hold — <why>` (or another release instruction) from an account with
  operator authority (`isOperator` on `forge trusted-comments --gh-shape`). A bare label
  removal is `unconfirmed` for as long as it stays bare: an automated release may state
  its basis late or never, so no timer turns silence into a decision. A trusted service
  account's instruction decides nothing.
- **Unreleased is never merged**: a `held` or never-held state, a `rearm`, `hold`,
  `stands` or `defer` action, an untrusted or unreadable marker read, or `loom:blocked`
  present (it is shared with the `merge-risk` hold) all leave `CF_HANDOFF=0`.
- **A moved head re-arms**: the handoff exists only at the head the release record names,
  or one proven equivalent by the same #9416/#13114 rules, re-recorded first.
- **An unproven mode hands nothing off**: anything but a literal `mode=queue` or
  `mode=direct` answer (an older daemon, a failed read) leaves `CF_HANDOFF=0` and the
  operator merges with `merge-pr.sh`. In Step 3 an older daemon's compat path never
  merges a handoff either.
- **Anything else waits for a person (#18013)**: a release naming a standing authorization,
  or a bare removal, leaves `CF_HANDOFF=0` and gets the *waiting for a person*
  acknowledgement (first line `champion:critical-file-release-waiting`). The daemon reads
  that notice as the hold still standing, over any earlier release acknowledgement, and the
  Held-PR Census lists the PR. On a FAIL no class covers the PR, so a named authorization
  cannot apply; the comment's author is no evidence of that, because `/fleet:decide --yolo`
  posts under a person's account. The notice records the instruction it assessed, so only a
  later one changes the answer. An unread class set (including `tier=unresolved`) or an
  unread operator flag (an older daemon) acknowledges nothing.

A cleared notice ends an episode; a later FAIL is a **fresh** episode, never a
permanent exemption. A re-arm is likewise a new hold notice: no marker comment is
ever rewritten or deleted.

Regression: `defaults/scripts/tests/test-critical-file-hold-tick.sh` runs this tick;
`test-champion-merge-queue-step-no-fallthrough.sh` runs Step 3's side.
