<!-- loom-managed-skill -->
<!-- GENERATED FILE — DO NOT EDIT DIRECTLY.
     Produced by `loom-daemon generate-agent-skills` from
     defaults/.claude/commands/loom/guide-documents.md for skill loom-guide.
     See runtime-adapters.md §5. To change this file, edit the source above
     and re-run the generator; CI (`loom-daemon generate-agent-skills
     --check`) fails if this file is stale. -->

> **Part 5 of 5** of [`guide-documents.md`](./guide-documents.md).

```bash
# #13923: every `- **#N**: title` bullet in $1 must match the title the pinned
# repo reports for #N (issues and PRs share the `issues/N` endpoint). Existence
# is NOT enough — a foreign render's numbers can all exist, closed, under
# unrelated titles. Zero bullets passes; a failed lookup fails closed.
#
# SUFFIX LOCKSTEP: Approved rows append ` — closes #A, #B` for the PR's
# sorted closing refs, then the approved_hold_suffix() hold marker (#15325;
# Operator Attention rows are title + that marker alone). "Issues with Open PRs (Not Dispatchable)" rows
# (#14785) append the open_pr_annotation() suffix, verified against a fresh
# inventory read through the SAME helper the render used. Other sections may
# append one section tag (` *(curated)*` / ` *(architect)*` / ` *(hermit)*`)
# then ` *(held)*`. Compare the complete title and suffix literally: either
# can be title text.
# Keep these rules paired with the render in test-guide-work-plan-provenance.sh.
verify_plan_provenance() {
  local body="$1" line num rest got tag ok bad=0 approved=0 openpr=0 opatt=0 approved_json="" openpr_inv="" ann refs hsfx
  while IFS= read -r line; do
    case "$line" in
      '## Approved (Awaiting Merge)') approved=1; openpr=0; opatt=0; continue ;;
      '## Issues with Open PRs (Not Dispatchable)') openpr=1; approved=0; opatt=0; continue ;;
      '## Operator Attention: Merge-Risk-Hold Pileup') opatt=1; approved=0; openpr=0; continue ;;
      '## '*) approved=0; openpr=0; opatt=0; continue ;;
    esac
    num="${line#- **#}"; num="${num%%\**}"
    rest="${line#*\*\*: }"
    got="$("$GH_READ" api "repos/$GUIDE_REPO/issues/$num" --jq '.title' 2>/dev/null)" || got=""
    if [ -z "$got" ]; then
      echo "provenance: cannot fetch title of #$num from $GUIDE_REPO" >&2; bad=1
      continue
    fi
    if [ "$openpr" -eq 1 ]; then
      # #14785: the annotation must be exactly what open_pr_annotation()
      # derives for #num from a fresh open-PR inventory — the same helper,
      # the same linkage — so a drifted (or stale) listing fails here just
      # like a wrong title would.
      if [ -z "$openpr_inv" ]; then
        openpr_inv=$("$GH_READ" pr list --state open --limit 200 \
          --json number,title,labels,isDraft,headRefName,isCrossRepository,body,closingIssuesReferences \
          --jq 'sort_by(.number)') || return 1
        [[ "$openpr_inv" =~ [^[:space:]] ]] || {
          echo "provenance: cannot verify open-PR linkage of #$num in $GUIDE_REPO" >&2; return 1; }
      fi
      ann="$(printf '%s' "$openpr_inv" | open_pr_linkage_rows | open_pr_annotation "$num")"
      if [ "$rest" != "$got$ann" ]; then
        echo "provenance: #$num open-PR annotation differs from $GUIDE_REPO" >&2; bad=1
      fi
      continue
    fi
    if [ "$approved" -eq 1 ] || [ "$opatt" -eq 1 ]; then
      # Fetch once on the first Approved / Operator Attention row, even a
      # plain one: omitting every ref must fail just as changing a single
      # number does. `body` rides along for approved_hold_suffix() (#15325).
      if [ -z "$approved_json" ]; then
        approved_json=$("$GH_READ" pr list --label "loom:pr" --state open --limit 200 --json number,labels,body,closingIssuesReferences \
          --jq '[.[] | select(any(.labels[]?.name; . == "loom:frozen") | not)]') || return 1
      fi
      # jq 1.6 exits 0 on zero-byte or whitespace-only input without consuming
      # a JSON value, which would leave refs empty and accept a bare title:
      # require an actual JSON value for the matching PR first (#14575).
      [[ "$approved_json" =~ [^[:space:]] ]] || {
        echo "provenance: cannot verify closing refs of #$num in $GUIDE_REPO" >&2; return 1
      }
      refs=$(jq -er --argjson n "$num" '.[] | select(.number == $n) | .closingIssuesReferences
        | arrays | select(all(.[]; .number | type == "number")) | map(.number) | sort | map("#" + tostring) | join(", ")' <<<"$approved_json") || {
        echo "provenance: cannot verify closing refs of #$num in $GUIDE_REPO" >&2; return 1
      }
      # #15325: the hold suffix is re-derived through the SAME helper the
      # render used, from the fresh PR object (labels + body), so a tampered
      # or dropped ` *(held…)*` fails like a wrong closes list does. The
      # Operator Attention section carries the suffix but never the closes
      # list (held rows stay `title` + suffix).
      hsfx="$(jq -c --argjson n "$num" '.[] | select(.number == $n)' <<<"$approved_json" | approved_hold_suffix)" || return 1
      if [ "$opatt" -eq 1 ]; then
        if [ -z "$hsfx" ] || [ "$rest" != "$got$hsfx" ]; then
          echo "provenance: #$num Operator Attention row does not match a held approval in $GUIDE_REPO" >&2; bad=1
        fi
      elif [ "$rest" != "$got${refs:+ — closes $refs}$hsfx" ]; then
        echo "provenance: #$num Approved title, closing refs or hold suffix differ from $GUIDE_REPO" >&2; bad=1
      fi
      continue
    fi
    # Plain string equality only: a `${var% \*(x)\*}` strip is a no-op under
    # zsh (the shell an interactive Guide may run this in), so never strip.
    ok=0
    for tag in '' ' *(curated)*' ' *(architect)*' ' *(hermit)*'; do
      if [ "$rest" = "$got$tag" ] || [ "$rest" = "$got$tag *(held)*" ]; then ok=1; fi
    done
    if [ "$ok" -ne 1 ]; then
      echo "provenance: #$num title mismatch in $GUIDE_REPO (rendered '$rest', forge '$got')" >&2; bad=1
    fi
  done < <(printf '%s\n' "$body" | grep -E '^(## |- \*\*#[0-9]+\*\*: )')
  return "$bad"
}

# #13923: write $1 between the plan-body markers of "$DOCS_WT/WORK_PLAN.md"
# through `loom-daemon guide work-plan-splice` (body on stdin). The verb owns
# the scratch file and the atomic replace, refuses with the file untouched
# when either marker is missing, and leaves nothing behind on success or
# failure. A thin wrapper so the call site in update_work_plan() is unchanged;
# the awk splice semantics it replaces live in the verb
# (loom-daemon/src/cli/guide_work_plan.rs) — #15219 moved it out of the pasted
# block because its inline mktemp/rm/redirect shapes were denied by the
# default guard before execution.
splice_plan_body() {
  printf '%s\n' "$1" | loom-daemon guide work-plan-splice --docs-worktree "$DOCS_WT"
}
```

The section set rendered above must stay in lockstep with the committed
`WORK_PLAN.md`: if the file carries a section `render_plan_body` does not emit,
that section is silently deleted on the next tick (and vice versa, the
comparison mismatches until the file catches up). Adding a section means editing
`render_plan_body` **and** the committed file in the same change.

**Receipt (#14204, file-backed by #14259).** `update_work_plan()` records its
outcome and render hash in `$DOCS_WT/.loom-work-plan-receipt` through
`record_work_plan_receipt`. Step 5 reads the file’s `receipt=` and
`render_hash=` lines, including when both steps run in the same shell.
The file itself is owned by `loom-daemon guide work-plan-receipt` (#15219): the wrapper functions call
the verb's `record` / `read` / `reset` subcommands with the literal
`--docs-worktree` path, because the inline `rm` and `>` shapes on the
variable-built `$DOCS_WT` path are denied by the default guard before they
execute. `WORK_PLAN_RECEIPT` is the
outcome classification: `written`, `current`, `debounced (elapsed <X>s <
window <Y>s)`, `provenance-refused`, `inventory-unreadable` (#14785: the
open-PR inventory read failed, so the render's Ready filter is
unsubstantiated and the last good plan is preserved), or `write-failed` (a
splice that failed —
leaving a stale value there would read as a write that never happened).
`WORK_PLAN_RENDER_HASH` is the first 12 hex of the rendered body's sha256, so
the PR body can identify *which* render an outcome refers to. The function
resets the file on entry, before any early return (the `skipDocs` one
included), so a previous tick's file can never be read as this tick's outcome;
the file is never staged (staging is by exact path, and the docs worktree reset
removes it). Initialize `WORK_PLAN_RECEIPT="NOT RUN"` before calling the
function. If Step 5 cannot read an outcome from the file, it renders
`NOT RUN` with render hash `none`. A recorded outcome with a missing hash
also uses `none`. The PR body reports WORK_PLAN’s status only on its
`WORK_PLAN check:` line (see Step 5).

### Step 4: Check README.md Staleness

Update README.md when merged PRs touch architectural files, **or when this
pass first created `WORK_LOG.md` / `WORK_PLAN.md`** (#14009): a README layout
listing that enumerates top-level files must not be left stale by two new
top-level documents (pdks #93 left it stale; a downstream follow-up fixed
it). Refresh conservatively — add or adjust only the file/layout listing
lines that mention top-level files.

```bash
check_readme_staleness() {
  # #14009 FIRST-CREATION TRIGGER, checked before the arch-pattern gate: the
  # pass that first creates WORK_LOG.md / WORK_PLAN.md also refreshes a README
  # layout listing that enumerates top-level files. $1 = 1 when this pass
  # performed a first creation (Steps 2/3 pass it); 0 or empty otherwise.
  if [ "${1:-0}" -eq 1 ]; then
    echo "First creation of WORK_LOG.md/WORK_PLAN.md this tick."
    echo "Review README.md's top-level file/layout listing for staleness."
    return 0
  fi

  # Check recently merged PRs for architectural file changes
  local arch_patterns="Cargo.toml|package.json|loom-daemon/|install.sh|scripts/install"

  # Get last 10 merged PRs and check their changed files
  local recent_prs=$("$GH_READ" pr list --state merged --limit 10 --json number,files \
    --jq "[.[] | select(.files != null) | select([.files[].path] | any(test(\"$arch_patterns\")))] | .[].number")

  if [ -z "$recent_prs" ]; then
    echo "No recent architectural changes. README.md is current."
    return 1
  fi

  echo "Architectural changes detected in PRs: $recent_prs"
  echo "Review README.md for staleness."
  # The Guide should read the affected sections of "$DOCS_WT/README.md" and
  # update them there if needed — never the main checkout's copy.
  return 0
}
```

README updates should be **conservative**: only update sections that are clearly stale. Do not rewrite the entire README.

### Step 4b: Check Token-Pool Pressure (#6135)

**Problem this guards against:** the sweep queue tends to run dry at exactly
the moments the fleet's Claude account pool is most exhausted — other roles
are retrying against a shrinking set of available accounts, and Guide keeps
ticking every 15-30 minutes regardless, finding a WORK_LOG/WORK_PLAN delta and
filing its own PR into the same scarce pool (observed: 12 of 17 pool accounts
quota-exhausted while Guide kept filing doc-maintenance PRs). Every
Guide-filed PR still has to clear Judge (and possibly Doctor), so filing one
at exactly the worst time competes with substantive work for the resource
under the most pressure.

**Cheap by construction (AC4):** the pool-pressure read parses the
**already-written** ranking file — the running daemon self-refreshes it on
its own ~10-minute loop (`autonomous.tokenRankingRefresh`, see
`.loom/docs/token-pool.md`) — rather than
invoking `loom-daemon tokens check --ranking`, which would trigger a fresh
per-account probe (a real, if minimal, request against the very pool this
check exists to protect) on every dry-queue tick. The read is filesystem-only
and costs nothing. Two different answers must not be confused (#14162): when
the ranking data is absent or unparseable the fraction is `0`
— a valid no-pressure reading, and starving doc maintenance over a missing
telemetry file would be worse than occasionally filing without one. But a
read that never produces a number at all — empty output, or non-numeric
output — is not a reading: `loom-daemon guide create-docs-pr` classifies it
as pressure-UNKNOWN and fail-**closes**, treating
pressure-unknown like pressure (defer, bounded by the max-defer ceiling
below), so a broken read can never silently become "proceed".

**Where the check lives.** `loom-daemon guide create-docs-pr` (Step 5) runs
it in-process, through the same code as `loom-daemon tokens pressure` — the
same pool resolution, the same fraction — so the role reads no pool file
itself and needs no `credential-store` capability. `guide.json` stays
unchanged (#13839).

**The knobs** (environment > `guide.docsMaintenance` in `.loom/config.json` >
default):

- `LOOM_GUIDE_POOL_PRESSURE_THRESHOLD` /
  `guide.docsMaintenance.poolPressureThreshold` (default `0.7`): the fraction
  of pool accounts NOT `available` at/above which a pending doc-maintenance
  PR is deferred instead of filed this tick (AC2).
- `LOOM_GUIDE_POOL_PRESSURE_MAX_DEFER_SECS` /
  `guide.docsMaintenance.poolPressureMaxDeferSecs` (default `14400` = 4h):
  an ABSOLUTE ceiling on how long doc maintenance can be deferred for
  pressure alone — once this much time has elapsed since the last
  docs-maintenance PR merged, it files anyway regardless of pressure (AC3,
  the "never starves permanently" guarantee).

`LOOM_GUIDE_POOL_PRESSURE_NOW` is a test seam only (mirrors
`LOOM_WORK_LOG_DEBOUNCE_NOW`) — never set it in normal operation.

The check runs inside the verb immediately after it confirms there is a real
delta to file — "before opening a WORK_LOG/WORK_PLAN PR" (AC1) — so the
pressure check never runs, and never influences behavior, on a tick that
would not have filed a PR anyway. A deferred tick has its docs diff
discarded and the docs-guide lock released, and the verb's output names the
pressure reading, the elapsed time and the ceiling.

### Step 5: Create Bundled Docs PR

If any documents were updated, bundle all changes into a single PR.

**Step 5 is one command. Run it exactly as written.**

```bash
# Stage, commit, recheck, push and open the docs PR; releases the docs-guide
# lock on every exit. Never hand-write the commit or the `gh pr create` call.
loom-daemon guide create-docs-pr --docs-worktree "$DOCS_WT"
```

**Never-list (#16436)**

Only `loom-daemon guide create-docs-pr` composes
the docs-PR body. Never stage or push the documents by hand or open the PR
with a hand-run `gh pr create`. The `WORK_PLAN check:` line is never
hand-typed. When Step 3 has left no machine receipt, the only permitted
text is the verb's own `NOT RUN` fallback. A hand-written body can lose
the receipt or footer and send a docs-only change to full review (#15851).

The verb exits `0` when the tick is over — the PR is open, there was nothing
to commit, the tick deferred for pool pressure (Step 4b), or another host's
docs PR appeared first — and prints which. It exits non-zero when a step
failed. Either way it has already released the docs-guide lock: after this
command there is nothing left for the tick to do.

**What the verb does, in order** (each step is what this section used to
spell out inline; none was dropped):

1. Checks that `--docs-worktree` resolves to this workspace’s registered
   `<worktree-root>/docs-guide` slot and carries the `.loom-managed` sentinel.
2. Stages `WORK_LOG.md`, `WORK_PLAN.md` and `README.md`, minus the paths the
   repo declared evidence-pinned (#13897:
   `guide.docsMaintenance.pinnedPaths` in `.loom/config.json`, a JSON array;
   `LOOM_GUIDE_DOCS_PINNED_PATHS` is a test seam only) — a pinned path with
   edits is named in a WARNING and never staged — then the
   `work_log/WORK_LOG_YYYY-MM.md` archives by exact pattern (#12634), pinned
   ones skipped. Never `git add -A`, never the `work_log/` directory.
3. Runs the repo's `.loom/docs-post-stage.sh` hook (#13892) and stages the
   worktree-relative paths it prints; any failure is fail-closed (diff
   discarded, lock released, no PR).
4. Nothing staged: prints `No document changes to commit.` and stops.
5. Step 3 bypass check (#16079): if the staged diff changes `WORK_PLAN.md`'s
   `guide:plan-body` region with no `.loom-work-plan-receipt` (or makes a
   stamp-only edit to the region, matching the #15220 gate), the verb fails
   closed — exits non-zero, discards the staged diff, releases the lock, and
   opens no PR — telling you to run Step 3's `update_work_plan()` instead of
   hand-editing the region.
6. Pool pressure (#6135, Step 4b): at or above the threshold inside the
   max-defer ceiling, discards the diff, releases the lock and defers.
7. Verifies write access to the docs worktree's repository, commits
   `docs: update WORK_LOG, WORK_PLAN, and README`, re-runs Step 1's
   exact open-docs-PR check (#5615, #7354) — paged through the whole open
   listing and fail-closed, as Step 1's `find_open_docs_pr()` is (#15841,
   #15863) — and pushes the branch. A docs PR that appeared meanwhile
   (another fleet host's tick) ends the tick without pushing, and so does a
   listing page that could not be read: an unread page is "unknown", never
   "absent".
8. Opens the PR titled `docs: Guide document maintenance update` with the
   `loom:review-requested` label, the template body, the `WORK_PLAN check`
   receipt line and the footer.
9. Records the doc-maintenance telemetry (#6136), runs the closing-keyword
   backstop (#14176), and releases the docs-guide lock.

Every git operation runs against `$DOCS_WT`, inside the verb. The branch
already exists — `docs-worktree.sh` created it — so **never** `git checkout
-b` in the main checkout: that mutates the shared primary clone that
concurrent sweeps, `check-main-clean.sh`, and the operator all assume is
sitting on the default branch.

**The `WORK_PLAN check:` line (#14204) is the PR body's only plan-status
claim.** `update_work_plan()` (Step 3) machine-records its outcome into
`WORK_PLAN_RECEIPT` and fingerprints the rendered body into
`WORK_PLAN_RENDER_HASH` (mirrored into `$DOCS_WT/.loom-work-plan-receipt`,
#14259, which is where the verb reads it); the verb renders them verbatim as
`- **WORK_PLAN check**: <receipt> (render-hash <hash>, <UTC time>)`. A tick
that never ran Step 3's check renders `NOT RUN` — visible, not silent — and
a debounced or provenance-refused tick says so by classification, with the
elapsed/window figures and the refused render's hash, instead of a confident
sentence an LLM wrote. Never assert WORK_PLAN is "regenerated", "current",
"unchanged" (or any other status) anywhere else in the body, and never add a
plan-status claim of your own to the PR: that free text is exactly the
unverifiable claim this line exists to replace, and it replaced a fixed
bullet that claimed "Regenerated backlog snapshot from current GitHub label
state" on every PR regardless of what actually happened.

#### Post-stage hook (optional, repo-provided) — #13892

`loom-daemon guide create-docs-pr` supports one arbitration surface for a
conflict the tick cannot resolve on its own: a repo that places a tick-staged
file (`WORK_LOG.md`, `WORK_PLAN.md`, `README.md`, a `work_log/` archive)
under a CI integrity check that is only satisfiable by staging an additional,
tool-produced file in the same PR — for example a freshness envelope pinning
content hashes. The tick's staging set is fixed and cannot be widened or
narrowed by the tick, so without this hook such a PR could never be made
green by the tick that opened it. The repo that installs the integrity check
**owns the recovery**; this hook is how it expresses it.

- **Path**: `.loom/docs-post-stage.sh`, relative to the repo root (committed,
  so it is present in the docs worktree). Deliberately NOT under
  `.loom/scripts/` or `.loom/hooks/` — both are resync-refreshed Loom-shipped
  surfaces; a repo-provided hook there could be overwritten or orphaned by a
  resync.
- **When it runs**: whenever Step 5 stages, after the fixed staging set and the
  `work_log/` archive loop and BEFORE the nothing-to-commit check — so
  anything it adds is included in the telemetry's file list and counted by
  that check.
- **Contract**: run with cwd = the docs worktree and `$DOCS_WT` exported
  (absolute worktree path). Exit `0` = success. On stdout it prints the paths
  to stage, one per line, worktree-relative (blank lines ignored). Each
  printed path is staged by exact path — never `git add -A`, and nothing the
  hook modified without printing is staged, so the hook cannot silently widen
  the PR's file set. (A hook that stages with `git add` itself also works —
  the nothing-to-commit check sees it — but the printed-path contract above is
  the supported interface.)
- **Fail-closed**: any failure aborts the tick before commit/push — no PR is
  opened, the staged diff is discarded, the docs-guide lock is released, and
  the verb's output says so. Failure means: the file exists but is not an
  executable regular file; a non-zero exit; a printed path that is absolute
  or contains `..` (paths must resolve inside the worktree); or a printed
  path that cannot be staged. Aborting beats shipping, because the PR would
  fail the repo's integrity check anyway; the next tick retries.
- **No script** ⇒ behaviour byte-identical to a repo without the hook.
- **Review impact**: a PR carrying hook-produced files falls off the docs-only
  fast path (2AMLogic/loom#6134) to a full review — by design; Judge and
  Champion re-derive eligibility from the PR's own file list.

## Document maintenance constraints
- **Every write goes to `$DOCS_WT`, never the main checkout** — the role runner
  starts this role in the workspace root, where both worktree-isolation guards
  deny writes. This was a silent root cause of the #5413 outage; do not "fix" a
  denial by disabling a guard or switching write tool
- The main checkout is never `git checkout`-ed onto another branch — concurrent
  sweeps and `check-main-clean.sh` assume it stays on the default branch
- **The docs-guide lock (`docs-guide-lock.sh`) serializes concurrent ticks —
  SAME HOST ONLY** (#5573) — held from Step 1's acquire through Step 5's
  release, so two ticks starting within the same short window on **the same
  host** can never both pass the open-PR check and race each other into
  `docs-worktree.sh` / `gh pr create`. Non-blocking (a busy tick just skips)
  and self-healing (a lock older than `LOOM_DOCS_GUIDE_LOCK_STALE_SECS`,
  default 30 min, is reaped by the next `acquire` — see the script's header
  comment for why staleness is age-based, not PID-based, in this context). It
  is a local `mkdir` under this checkout's `.loom/locks/` — it provides **no**
  protection across different fleet hosts, each of which has its own
  checkout and its own lock (#5615)
- **Cross-host guard: an uncached recheck immediately before `gh pr create`**
  (#5615) — `loom-daemon guide create-docs-pr` re-runs Step 1's exact
  open-docs-PR check a
  second time, right after committing but before pushing/creating, using
  plain `gh` (never `$GH_READ`/`gh-cached`, whose per-host read TTL could mask
  a PR another host just opened). If that recheck finds a PR, this tick
  discards its local commit and releases the lock instead of pushing —
  shrinking the cross-host TOCTOU window from the whole Step 1-5 phase down to
  the gap between the recheck and the create call, the same narrowing tactic
  Judge/Champion's Verdict-Time CAS Recheck uses for the analogous PR-label
  race. **Both this recheck and Step 1's check read the plain Pulls List API
  (`repos/{owner}/{repo}/pulls?state=open`, paged 100 rows at a time, + a
  client-side head-branch filter), never `--search`** (#7354, #15841) — GitHub's search/issues index is a separate,
  eventually-consistent store that can lag the primary Pulls List API by
  minutes, so an uncached `--search` call is not actually a fresh read of PR
  existence; #7352/#7353 (two byte-identical docs PRs, 2m28s apart) recurred
  for exactly this reason
- Only one docs PR open at a time (prevents accumulation) — the open-PR check
  matches the `docs/guide-update` branch **prefix**, filtered client-side out
  of the paged open-pulls listing, so it catches the
  timestamped branches `docs-worktree.sh` creates. This is distinct from the
  lock above: the lock stops concurrent ticks from racing each other, this
  check stops a later tick from piling a second PR onto a still-open one from
  an earlier, non-racing tick
- **Doc-maintenance throughput is separately observable** (issue #6136) — each
  successful Step 5 records a local telemetry line (PR number,
  repo, files changed, and the phase's elapsed lock-hold time as an
  agent/token-spend proxy) via `guide-docs-telemetry.sh record`, appended to
  `.loom/logs/guide-docs-telemetry.jsonl`. Query it with
  `./.loom/scripts/guide-docs-telemetry.sh report --since 7d` (or `--json` for
  scripting) to see doc-maintenance PR count and spend over a window without
  manually correlating PR history — this is purely additive visibility and
  never changes what this phase does or when it runs. See
  `.loom/docs/observability.md` for how this fits (and does not fit) the
  fleet-wide `sweep.*` telemetry pipeline
- High-water marks are derived from the committed WORK_LOG.md itself (not a
  gitignored side-car that resets every fresh cron checkout), so they survive
  across ticks and prevent duplicate WORK_LOG entries
- **This phase's own merged docs PRs are excluded from `new_prs`** (#5454) — by
  the `docs/guide-update` head-branch prefix *or* the exact
  `docs: Guide document maintenance update` title. Without that exclusion the
  phase is self-perpetuating: its own merged PR is "new content" for the next
  tick, so merging PR N always justifies PR N+1 and the loop never terminates
- WORK_PLAN is only regenerated when label state actually changes — which
  requires `render_plan_body`'s output and the committed marker region to be
  comparable byte-for-byte (see the #5413 bug note in Step 3)
- **A WORK_PLAN diff must also survive `LOOM_WORK_PLAN_DEBOUNCE_SECS` (default
  1h) since WORK_PLAN.md was last actually WRITTEN by a merged docs-maintenance
  PR before it is written again** (#5890, refined by #5929 to anchor on a PR
  that touched WORK_PLAN.md specifically, not any docs-maintenance PR
  regardless of content) — otherwise a rapidly bouncing
  `loom:building`/`loom:issue` transition on any issue (Builder-claim ->
  Judge-approve -> Champion merge-risk-hold -> re-claim, observed on
  #5607/#5629) manufactures a fresh docs PR on every tick, or (the #5929
  failure mode) an unrelated stream of WORK_LOG-only docs PRs keeps resetting
  the clock and suppresses an overdue WORK_PLAN rewrite indefinitely. A change
  that persists past the window still produces exactly one PR; a change that
  reverts before the window elapses produces none (see Step 3)
- **A docs-maintenance PR body states WORK_PLAN's status only through the
  machine-recorded `WORK_PLAN check:` receipt line** (#14204) —
  `update_work_plan()` (Step 3) classifies its own outcome into
  `WORK_PLAN_RECEIPT` (written / current / debounced / provenance-refused /
  write-failed) and hashes the rendered body into `WORK_PLAN_RENDER_HASH`;
  mirrors both into `$DOCS_WT/.loom-work-plan-receipt` (#14259) so a Step 3 /
  Step 5 split across shell invocations still renders them; Step 5 renders
  those verbatim. Never free-text a claim like "WORK_PLAN.md is
  unchanged/current" anywhere else in the body, and never reintroduce a fixed
  bullet asserting a regeneration that may not have happened (a debounced or
  provenance-refused tick used to file PRs whose body still claimed
  "Regenerated backlog snapshot from current GitHub label state"). A tick that
  never reached Step 3's check renders `NOT RUN`, so a missing run is visible
  instead of silent
- **Never-list (#16436) — `guide work-plan-splice` is internal to
  `update_work_plan()` and fed only by `render_plan_body()`, never a
  hand-written region; the docs-PR body is composed only by
  `loom-daemon guide create-docs-pr`, never a hand-run `gh pr create`; and the
  `WORK_PLAN check:` line is never hand-typed** — with no machine receipt, only
  the verb's own `NOT RUN` fallback is permitted (see Step 3 and Step 5)
- **A pending WORK_LOG.md delta is batched, not written on every tick that
  finds one** (#6133) — WORK_LOG is append-only/event-driven (unlike
  WORK_PLAN's periodic full-regenerate), so the gate combines two knobs
  instead of pure elapsed time: a delta writes IMMEDIATELY once it reaches
  `LOOM_WORK_LOG_MIN_ENTRIES` (default 5 combined new-PR-plus-closed-issue
  entries — the "no starvation" guarantee for a large accumulated delta),
  and otherwise waits for `LOOM_WORK_LOG_DEBOUNCE_SECS` (default 1800 = 30
  min — shorter than WORK_PLAN's 3600s default because an unrecorded
  merge/close event is a worse staleness trade than WORK_PLAN's
  stale-tolerant backlog snapshot) since WORK_LOG.md was last actually
  WRITTEN by a merged docs-maintenance PR, anchored via
  `last_work_log_write_epoch()` the same way `last_work_plan_write_epoch()`
  anchors WORK_PLAN's clock (filtered to merges whose changed files include
  WORK_LOG.md, so an unrelated WORK_PLAN-only or README-only write can never
  reset it). Observed before this fix: 4 near-identical WORK_LOG-only docs
  PRs merged in ~3h for ~20 total net lines (#6088-#6091)
- **Hand-written regions of `WORK_PLAN.md` are subject to the same churn
  prevention as the generated region, not exempt from it** (#5930) — the
  "Operator Attention: Merge-Risk-Hold Pileup" call-out that used to live
  above the markers as a hand-appended narrative log is now rendered by
  `render_plan_body()` (Step 3) as its FIRST generated section, so it rides
  the same byte-for-byte comparison and the same `LOOM_WORK_PLAN_DEBOUNCE_SECS`
  gate as Ready/Very Important/etc. Do not
  reintroduce a hand-appended `**Update (... UTC)**:` paragraph for it, or
  for any other section that needs per-tick freshness — that bypasses the
  debounce the same way it did before, because an appended paragraph is
  never byte-identical to the previous commit even when the underlying facts
  (which PRs are held, why) have not changed
- README updates are conservative (stale sections only)
- **A ready-to-file WORK_LOG/WORK_PLAN delta is deferred, not filed
  immediately, when the fleet's Claude account pool is under pressure**
  (#6135, Step 4b) — filing a docs-maintenance PR still costs a Judge pass
  (and possibly Doctor), competing with substantive work for the pool's
  scarcest capacity at exactly the moment other roles are retrying against
  a shrinking set of available accounts. Gated on the pool-pressure fraction
  (the same filesystem-only read of the already-refreshed ranking as
  `loom-daemon tokens pressure`, never a fresh probe — and in-process, so the
  role needs no `credential-store` capability, #13839) against
  `guide.docsMaintenance.poolPressureThreshold`
  (default 0.70), and bounded by an absolute
  `guide.docsMaintenance.poolPressureMaxDeferSecs` ceiling (default 14400 =
  4h) so doc maintenance never starves permanently even if pressure never
  clears — or a pressure read fails, which is treated as pressure-unknown
  and deferred the same way (#14162)
- All changes go through the standard PR review pipeline
