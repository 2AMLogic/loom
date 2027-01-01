# The protected-file (kept-set) gate

A PR that changes a **protected file** merges only with approvals from two
different runtimes, or an operator's release, at the head being merged. Since
#17672 that rule is code on the merge path itself, asked for every merge:

- `merge-pr.sh` calls `loom-daemon merge-pr kept-set` after its other gates and
  checks the head, base ref and base commit around the evidence reads. It
  compares the base, labels and description with that state before every
  direct merge request, including retries with another credential after a
  GitHub permission error. A change or an unreadable PR returns exit `5` for
  a fresh evaluation. The forge pins only the head, so the rest can still
  change after the last read.
- `loom-daemon forge merge-queue step` asks the same function before it
  enqueues a PR. It reports `reason=kept_set` for a recorded hold,
  `reason=kept_set_unavailable` when it needs to retry a read or write, and
  `reason=head_moved` when Champion needs to evaluate the new head. The
  queue's required check also enforces the gate.

The gate enforces the operator ruling on #16708 and #16712 across Champion profiles.

## What is protected

The list is `KEPT_SET` in
`loom-daemon/src/fleet_sync/workspace_resync/waiver.rs`, the same one as
`KEPT_SET_PATTERNS` in `champion-pr-merge.md`: the merge gate and its prompts,
guard hooks, credential and token selection, installers and updaters, worktree
and branch deletion, label schema, migrations. Both the new and the **previous**
name of a renamed file count. No config narrows the list.

The patterns are broad on purpose (`*guard*`, `*account*`), and they match
against the whole path, so in a consumer repo a product file such as
`src/account_page.ts` is protected too.

## What lets a protected PR merge

Checked in this order, at the exact head SHA the merge call is pinned to:

| Basis | What it needs |
|---|---|
| `operator-release` | An operator's comment (not merely a trusted account) recording a release of this head (below), or of a head this one was reached from only by clean merges of the base branch |
| `resync-waiver` | `forge resync-waiver` finds the PR a byte-exact Loom resync (#13096) |
| `additive-migrations` | An opted-in `additiveMigrations` class clears the PR, and migrations are its only protected files (#13102) |
| `two-runtimes` | Two Judge approvals of this head, bound to sessions on different runtimes (`forge distinct-runtime-approvals`, #16709), and no permission increase |

The fallback PR opened by `land-resync-commit.sh` names the Loom version in
the pushed commit’s install metadata. The waiver still verifies the release and
the changed files. An unstamped commit follows ordinary protected-file review.

A permission increase (`forge grant-widening`) is the operator's alone: it is
asked before either waiver, over the whole diff, and two approvals do not lift
it. Unreadable permission evidence waives nothing. The migrations class comes
from the dispatcher's policy (none when that is unresolved). Neither waiver is
available on Gitea. An approval of an older head never counts. A PR with
no protected file is admitted without any of these reads.

`loom:auto-merge-ok` and `--allow-unapproved` are **not** exceptions, and there
is no flag that skips the gate. It does not ask for the post-merge revert watch
(#16710) or `forge revert-safety`: Champion's full prompt still does, for its
own admission.

## What a refusal does

| Outcome | `merge-pr.sh` | Written on the PR |
|---|---|---|
| Held: the evidence is not there, or the forge truncated the file list | exit `10`, `LOOM-KEPT-SET-HELD pr=N` | The hold, once per head |
| An independent park is present at the final gate | exit `10`, `LOOM-KEPT-SET-HELD pr=N` | The existing park stays in place |
| Held, but a hold write failed | exit `5`, `LOOM-KEPT-SET-UNRECORDED pr=N` | Whatever landed; the next attempt finishes it |
| Unreadable: a read failed | exit `5`, `LOOM-KEPT-SET-UNREADABLE pr=N` | Nothing |
| The head moved | exit `3` | Nothing |
| The daemon has no `kept-set` verb | exit `1`, with the roll command | Nothing |

The daemon emits the bare first line `LOOM-KEPT-SET-HELD` or
`LOOM-KEPT-SET-UNREADABLE`, followed by the explanation. The shell adds
`pr=N` when reporting either result. A hold the daemon could not record also
starts `LOOM-KEPT-SET-HELD` and exits `10`; the shell recognises it by "The hold
could not be recorded on the PR:" and reports `UNRECORDED`, so Champion
re-queues. One case is missed on daemons without that line for it: a truncated
file list together with a permission widening still exits `10`.

After a merge, the shell records the decision only if a fresh read shows the
decided head merged into the decided base. Otherwise it reports that nothing was
recorded. It ends the hold only if the labels and description are still the
admitted ones, so a park added meanwhile keeps `loom:blocked`.

The hold is the ordinary Champion hold: `loom:blocked` beside `loom:pr`, a
reason-only park record, and a notice with a `champion:protected-merge` marker.
In that state the dispatcher sends a Judge on a runtime that has not approved
yet, and `--release-hold` accepts the PR. Another pass at the same head posts
nothing.

A hold the gate opened (`<!-- champion:kept-set-gate -->`) is the gate's to end:
when the evidence arrives, the next merge attempt admits the PR and clears it.
`loom-daemon champion-hold classify` prints `detail=kept-set` for one, which
tells Champion the merge is worth attempting. On a hold Champion opened itself,
the gate only records the new head and Champion's release rules still apply.
The final gate checks who owns any `loom:blocked` label even when the PR
started unblocked. An independent park still stops the merge if the head
already has an operator release.
The queue removes the gate's label before posting the clearance, so a retry
can finish either write without clearing an independent hold.

Removing `loom:blocked` by hand releases nothing. The next attempt reads the
evidence again and puts the label back.

## Releasing one as the operator

```bash
./.loom/scripts/merge-pr.sh <N> --release-hold
```

It records the release and merges. Where that flag is unavailable (Gitea), post
a comment with this line on its own, then run `merge-pr.sh <N>`:

```
<!-- champion:hold-released-by-operator head=<full head SHA> -->
```

The gate reads standalone release lines outside Markdown examples from an
operator's comment ([comment trust](comment-trust.md)). To carry the release
across a clean base merge, it verifies the merged parent's ancestry against
the base commit reported by the PR's forge.

On a single-runtime install, protected changes outside the two waivers need an
operator release. On Gitea every protected change needs that release, because
permission evidence and the waivers are available only on GitHub.

## The decision record

After every merge `merge-pr.sh` comments what let the PR through:

```
<!-- loom:merge-decision head=<sha> kept-set=<basis> -->
```

`<basis>` is `none` for a PR with no protected file, else a name from the table
above. The queue records the decision on enqueue and when an existing entry
receives a grant for its new head. Retrying the same grant is idempotent. If it
could not be posted, the merge step prints
`merge decision was NOT recorded` with the text; the merge stands.

## Rollout

The verb ships in `loom-daemon` 0.20.202. An older daemon refuses **every** merge
through the new script, protected or not, and prints the roll command, so confirm
every fleet host runs v0.20.202 or later **before** merging the script change.
