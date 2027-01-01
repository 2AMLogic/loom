# merge-pr.sh → Rust orchestrator: inventory and migration plan (#8191)

Operator ruling (2026-10-16, #8191): proceed with a full Rust orchestrator and a
thin shell entry point. This document is the inventory that ruling asks for
before any further slice is cut. Figures were measured on `main` @ `1dbc3360e`
(2026-10-16); re-derive them before relying on them.

## What is already in Rust

- `loom-daemon merge-pr <verb>`: 29 distinct verbs called from the script,
  80 entries under `loom-daemon/src/merge_pr/` (~10.6k lines).
- Every decision-bearing predicate has a verb. #8164 (`revalidate-head`) and
  #8112 (`verdict-contradiction`) are fixed. The file-size ratchet entry is gone.

## What remains in `defaults/scripts/merge-pr.sh`

`wc -l` reports 2,842 lines, but they are dense (many one-line functions); lines
are not a usable size measure. The remaining shell is orchestration:

| Region (approx. lines) | Responsibility | Irreversible effect |
|---|---|---|
| 281-530 | `--help`, repo-root resolution, forge/`gh` selection, arg parsing, PR fetch, `pr-state` gate, `--expected-head` | none |
| 531-1000 | pre-merge guards: stacked children, version-bump collision, workflow scope, hold-state, `loom:pr`, verdict contradiction, tree/required checks | none (may exit 1/5/7/8) |
| 996-1450 | partial-increment close-conflict + label reset; closed-issue `loom:building` strip | label/issue writes |
| 1466-1700 | notify cleared blockers; stacked-child reconcile / retarget | PR retarget, comments |
| 1698-2060 | mergeable recheck, wait-for-checks, head sync | `git push` of a sync merge |
| 2057-2260 | guard revalidation, `--auto` settle, dry-run, merge retry loop | **forge merge** |
| 2260-2340 | post-merge verify and bookkeeping | label writes |
| 2332-2977 | remote branch delete, worktree removal, local branch delete, primary-checkout cleanup | **branch/worktree deletion** |

Shell libraries it sources and must be replaced or shelled to from Rust:
`lib/forge-helpers.sh` (≈25 `forge_*`/`loom_*` entry points in use, e.g.
`forge_get_pr_nocache` ×12, `forge_pr_close_targets`, `forge_get_check_runs`,
`forge_merge_pr`), `lib/branch-landed.sh`, `lib/default-branch.sh`,
`lib/worktree-removal-log.sh`.

## Exit-code contract (must not change)

`0` merged · `1` failed/refused · `3` head moved · `4` retired, never emitted ·
`5` `--auto` settle timeout, or required context missing/pending · `7`
sequenced hold · `8` `--expected-head` mismatch. 3-7 mean "nothing merged,
nothing failed: re-queue". Table: `defaults/docs/merge-pr-exit-code-exceptions.md`.

## Retained suites (the specification)

37 `defaults/scripts/tests/test-merge-pr-*.sh` suites, 15,251 lines (the issue
body says 22; the Curator said 23; both are stale). Largest:
`partial-increment` 1,273, `unstable-fallback` 1,019, `worktree-path` 1,005,
`merge-ordering-guard` 638, `head-mismatch` 631.

**Source-text assertions (AC 4).** Roughly 27 suites assert on the script's
*text* (`grep`/`awk`/`sed` over `$MERGE_PR_SRC`, `assert_grep`/`refute_grep`),
for example by extracting `_check_required_checks()` or the `--auto` block with
`awk` and sourcing it. A thin `exec` stub makes every one of these unsatisfiable
as written. Heaviest, by matching-line count:
`stale-mergeable` 20, `worktree-path` 16, `head-mismatch` 14,
`local-branch-cleanup` 10, `dirty-worktree-guard` 8, `required-checks` 7,
`merge-method` 7, `unstable-fallback` 7, `expected-head` 7, then 18 more with
1-5. The line counts are an upper bound on assertions that need handling, not a
count of assertions. These cannot be run "unchanged" against the port. Each
must either be re-pointed at behaviour (drive the stub with the existing mock
`gh`/`git` and assert on output, exit code and the recorded calls) or retired
under the three-part test in `.loom/docs/verification-recipes.md` §6, recorded
in the suite with the `retired()` helper (already present in
`test-merge-pr-unstable-fallback.sh`), with a named successor at least as
strong. The retire-or-repoint decision is made per suite in the slice that
moves the code it pins, never in bulk at the end.

**Behavioural suites** (mock `gh`/`git` on `PATH`, run the script, assert on
output and exit code): `partial-increment`, `auto-reconcile`,
`closed-issue-cleanup`, `wait-for-checks-empty-settle`,
`notify-cleared-blockers`, `hold-state-trust`, `label-freshness`,
`workflow-scope-preflight`. These are the real regression net and should pass
unchanged. A constraint follows from this: the mocks match on `argv`, so the
Rust orchestrator must issue the same `gh`/`git` invocations (same arguments,
same order) that the shell does today, or the mock must be updated under the
same three-part test.

## `LOOM_SCRIPT_HELPER_MISSING_RC` (AC 2)

The stub runs before any daemon verb exists, so it needs its own exit code for
"the binary could not be resolved or lacks the `merge-pr run` verb". It must
not be `0` (reads as merged) and must not be `1`, `3`, `4`, `5`, `7` or `8`
(each already means something to Champion). Proposal: a dedicated code in the
`EX_CONFIG` family (78), matching the token-pool convention, plus a
remediation line that reuses the existing `_mp_daemon_roll_hint` text. The
stub, not the daemon, owns that text, because it has to work when the daemon
is the thing that is missing. To be settled in the slice that adds the stub.

## Slice plan

Work from the outside in on the *irreversible tail*, so each slice leaves a
working script and the next slice's inputs already exist as Rust. Every slice
is `Part of #8191`; only the last closes it.

1. **Post-merge cleanup** — **DONE** (this slice; see "Slice 1 status" below).
   Original scope (lines ~2332-2977, plus `_remove_loom_worktree`,
   `_maybe_delete_local_branch`, `_worktree_cleanup_decide`,
   `_find_worktree_by_branch`): `merge-pr post-merge-cleanup`. Highest
   cost-of-being-wrong (branch and worktree deletion), and every predicate it
   needs (`cleanup-paths`, `worktree-preserve`, `discovered-worktree`,
   `worktree-teardown`, `remove-gate`) already exists. Retires/re-points
   `worktree-path`, `local-branch-cleanup`, `dirty-worktree-guard`,
   `primary-worktree-guard`, `primary-checkout-advice`,
   `worktree-remove-diagnosis`, `worktree-awk`.
2. **Post-merge bookkeeping** — **PARTLY DONE** (see "Slice 2 status" below):
   partial-increment reset, branch-derived issue close and closed-issue label
   strip landed as `merge-pr post-merge-bookkeeping`. Still shell: the
   cleared-blocker notify (already a one-line call to its own verb) and the
   stacked-child reconcile/retarget.
3. **Merge loop** — **DONE** (see "Slice 5 status" below): the `--auto` wait
   loop and branch self-sync were retired by #12287; the surviving merge-retry
   loop, in-process response classification/routing, head-moved (exit 3) and
   required-status-check (exit 5) handling, and two-attempt post-merge
   verification landed as `merge-pr merge-exec`.
4. **Pre-merge guard sequence** — **DONE** (slices 6 through 9). The merge-ordering
   pin, version-policy and workflow-scope guards landed as `merge-pr pre-merge-guards`; the `loom:pr`
   review-signal guard (with its hold-state warning and override comment),
   the `--release-hold` decision (which rewrites the label set the
   contradiction guard reads, so the two moved together) and the verdict-label
   contradiction landed as `merge-pr review-signal-guards`; the fresh head
   read, the merge-time head pin (exit 8), the required-context gate (exit 5),
   the deferred `--release-hold` write (`_apply_champion_hold_release`), the
   parent re-pin and the `--dry-run` exit landed as
   `merge-pr merge-precondition`. Before that block, `merge-pr tree-preflight`
   runs the merge-tree checks and records partial-increment conflicts.
5. **Front end** (arg parsing, forge/`gh` resolution, PR fetch,
   `--expected-head`) and the stub, with `LOOM_SCRIPT_HELPER_MISSING_RC`.
   This slice removes the last source-text dependency and closes #8191.

Per-slice acceptance: the suites that still apply pass unchanged; a differential
test (shell vs Rust on one frozen corpus, never regenerated per side) for any
rewritten predicate; no behaviour change, no new merge-flow semantics, no
deletion of unmerged branches or worktrees.


## Slice 1 status: post-merge cleanup (landed with `merge-pr post-merge-cleanup`)

What moved: the whole `CLEANUP_WORKTREE` block and the nine functions behind it
(`_remove_loom_worktree`, `_maybe_delete_local_branch`, `_worktree_cleanup_decide`,
`_issue_is_closed_for_cleanup`, `_find_worktree_by_branch`, `_worktree_branch_for`,
`_primary_worktree_path`, `_is_primary_worktree_path`, `_mp_worktree`; ~580 shell
lines) into `loom-daemon/src/merge_pr/post_merge_cleanup.rs`, with the existing
predicates (`cleanup_paths`, `worktree_preserve`, `discovered_worktree`,
`remove_gate`, `dirty_guard`, `worktree_teardown`, `issue_close_gate`,
`branch_delete`, `cargo_target`, `removal_log`) called in-process in the order the
shell called them. The shell keeps `_post_merge_cleanup`, a ~50-line wrapper.

Design decisions a later slice should know about:

- **Forge reads stay in the shell, asked for lazily.** `forge_pr_close_targets`,
  `forge_get_issue_state` and `branch_has_landed` are shared with Gitea and other
  callers, and the retired code only paid for them when it needed them. The verb
  prints `LOOM-NEED close-targets|issue-state <N>|landed` and exits 3 having done
  nothing; the wrapper fetches the fact and calls again. Every fact is demanded
  before the first mutation (`Run::mutated` makes a late demand resolve to the
  fail-safe answer instead of asking), so the retry is replay-safe. Slices 2-4
  can reuse this protocol for the facts their steps need until the forge reads
  themselves move.
- **Positive terminator.** A finished run ends with `LOOM-POST-MERGE-CLEANUP
  DONE`; exit 0 without it is treated as "did not run" (a stale or muted binary),
  as `dirty-guard`'s `CLEAN` sentinel does.
- **Fail direction is unchanged: toward removing nothing.** A verb that did not
  run removes no worktree and deletes no branch. This is slightly wider than
  before (an old daemon used to still attempt the local-branch delete), and
  deliberately so: there is no half-answered state left to fall out of.
- **Argv fidelity.** The `git` calls the shell made (`worktree list --porcelain`,
  `status --porcelain`, `worktree remove --force`, `worktree prune`) are issued
  with the same arguments in the same order; the ledger line is the Rust writer's
  (byte-identical format), with the daemon's pid rather than the shell's.

Suites: 8 retained suites that extracted the deleted functions were re-pointed
at the real wrapper + real verb against real git repos through
`defaults/scripts/tests/lib/post-merge-cleanup-harness.sh` (`worktree-path`,
`local-branch-cleanup`, `dirty-worktree-guard`, `primary-worktree-guard`,
`primary-checkout-advice`, `worktree-remove-diagnosis`, `worktree-awk`, plus the
reclaim assertions in `test-cargo-target-dir-reclaim.sh` and
`test-per-worktree-target-dir.sh`). Source-text assertions are retired in the
suites under the three-part test with named successors. `worktree-path`'s inline
bash *models* of the decision tree (Tests 4-6) now drive the real thing, which is
a strictly stronger check. Four suites (`merge-ordering-guard`,
`notify-cleared-blockers`, `verdict-label-guard`, `workflow-scope-preflight`)
fail identically on `main` in this environment and are untouched.

## Slice 2 status: issue bookkeeping (`merge-pr post-merge-bookkeeping`)

What moved: `_reset_partial_increment_labels` / `_reset_one_partial_issue` /
`_mp_post_partial_comment` / `_post_premature_close_comment`,
`_close_branch_derived_issue` and `_strip_closed_issue_building_labels` /
`_strip_one_closed_issue_building_label` (~300 shell lines) into
`loom-daemon/src/merge_pr/post_merge_bookkeeping.rs`, with `partial_reset::plan`,
`closed_building::plan`, `refs::partial_increment_refs` and the three
`partial_comment` renderers called in-process in the order the shell called
them. The shell keeps `_post_merge_bookkeeping`, a ~25-line wrapper, and three
one-line aliases so the call sites and their order are unchanged.

Design decisions a later slice should know about:

- **One pass per call (`--step partial-reset|branch-close|strip`).** The order
  is load-bearing (reset before strip so a reopened issue is not stripped;
  branch close before strip so the strip sees the issue it closed), and a pass
  never reads after its own writes, which keeps the `LOOM-NEED close-targets`
  protocol replay-safe.
- **The forge writes are still the shell's.** `SystemHost::helper` sources
  `lib/forge-helpers.sh` into a child `bash` and runs the one
  `forge_gh_{reopen_issue,swap_label,remove_label,comment}_rl_safe` function,
  so the write-scope vet (#9548), the permission-window ladder (#6074) and the
  GraphQL-exhaustion REST fallback (#4856) stay in exactly one place. Porting
  that ladder is its own slice with its own differential; until then this
  bridge is the seam. The reads (`gh api repos/<nwo>/issues/<n>`, the PR's
  commits) are plain uncached `gh`, as before.
- **A partial-increment reference the analysis cannot read is no longer a
  failure mode.** The shell's `_partial_increment_refs ... || return 0` fail-safe
  guarded a `$(...)` that could fail; the in-process call cannot.
- **Fail direction unchanged: toward touching nothing.** A verb that did not run
  (no `LOOM-POST-MERGE-BOOKKEEPING DONE` terminator) changes no issue. The
  warning now names the manual commands generically (`<N>`) instead of the one
  issue the retired per-issue loop was on, since the verb is what knows the
  issue list.

Suites: `partial-increment`, `closed-issue-cleanup`, `feature-branch-close` and
`auto-reconcile` re-anchor their extraction on the wrapper; the verb-level
fault-injection seams (a daemon lacking `partial-reset` / `partial-comment`, a
shell-function override of the reopen wrapper, a fake daemon answering `SWAP
loom:operator`) are replaced by faults injected through the `gh` stub, which
reaches the same behaviour through the real wrapper. Source-text assertions are
retired under the three-part test with named successors
(`test-forge-helpers-rate-limit-fallback.sh` carries three more). The two
`auto-reconcile` "no live lease" failures also fail on `origin/main` and are
untouched.

## Slice 3 status: stacked-child reconcile (`merge-pr stacked-reconcile`)

What moved: `_reconcile_one_stacked_child` and the body of
`_auto_reconcile_stacked_children` (~110 shell lines) into
`loom-daemon/src/merge_pr/stacked_reconcile.rs`. `reconcile::plan`, `child_route`,
`route_with_lease` and `defer_comment` are called in-process in the order the
shell called them (at most two plan passes: gate on the snapshot or `[]`, then a
live `gh pr list` only for a stacked parent without a snapshot). The shell keeps
`_auto_reconcile_stacked_children`, a ~20-line wrapper that replays
`LEVEL<TAB>message` records and requires the `LOOM-STACKED-RECONCILE DONE`
terminator; without it nothing was rebased or commented and the manual
`reconcile-stack.sh` command is named. `reconcile-stack.sh` stays a script and is
only invoked; its output goes to stderr so stdout stays the record protocol. The
child-label and children reads are plain uncached `gh`, as before; the deferral
comment goes through `forge_gh_comment_rl_safe` via the same bridge as slice 2.

Suite: `test-merge-pr-auto-reconcile.sh` runs unchanged against the wrapper for
every behavioural case. T12/T13 (a `reconcile-child` that is unanswerable or
prints a non-verdict) and the four source-text greps are retired under the
three-part test with named successors; the two "no live lease" failures also fail
on `main` and are untouched. `reconcile-plan` / `reconcile-child` remain as verbs
(their differential tests still pin them) but the script no longer calls them.
Still shell: the cleared-blocker notify (already one verb call) and the merge loop.

## Slice 4 status: stale-mergeable recheck loop (`merge-pr mergeable-recheck-run`)

What moved: the I/O loop of `_recheck_mergeable_before_refusal` (backoff, the
uncached PR re-reads, the #9106 ref vet, `git fetch`, `git merge-tree`) into
`loom-daemon/src/merge_pr/mergeable_recheck_run.rs`, calling the existing
`mergeable_recheck::decide` in-process. The shell keeps the function name and
signature as a ~6-line wrapper that locates the binary and echoes the verb's one
`<action>:<reason>` line; an unclassifiable answer is the same positive
`refuse-stale` as before.

Design decisions a later slice should know about:

- **The PR read still goes through `forge_get_pr_nocache`**, sourced from
  `lib/forge-helpers.sh` in a child `bash` (the slice 2-3 bridge), so the Gitea
  branch and the `gh` / `gh-cached` `--no-cache` split stay in one place.
- **The wrapper passes every value as `--flag=value`.** A forge-controlled ref
  such as `--upload-pack=/tmp/x` would otherwise be parsed by clap as a flag and
  never reach the ref vet. The retained suite's case (g) pins this.
- **Fail direction unchanged: toward refusing.** A daemon lacking the verb makes
  the stale-`false` path answer `refuse-stale` with the roll hint; the
  `merge-pr >=` floor is not raised (see the note beside the markers).

Suite: `test-merge-pr-stale-mergeable.sh` behavioural cases (a)-(f) run unchanged
against the real wrapper and verb; the canned `.mergeable` sequence is now served
by a fake `gh` on `PATH` instead of a shell-function stub. Two source-text greps
are retired under the three-part test with named successors.

## Slice 5 status: merge execution loop (`merge-pr merge-exec`)

What moved: the surviving synchronous merge-retry loop and two-attempt
post-merge verification (`MAX_MERGE_RETRIES=3` through `PR #$PR_NUMBER merged
successfully`; the `--auto` wait loop and branch self-sync were retired by
#12287) into `loom-daemon/src/merge_pr/merge_exec.rs`, calling
`response::classify` and `merge_route::decide` in-process over a pluggable
`Host` trait (`SystemHost` bridges `forge_merge_pr` and `forge_get_pr_nocache`
through `lib/forge-helpers.sh` so GitHub's #6752 permission ladder / #9548
write-scope vet, `gh-cached --no-cache` #3547, and Gitea stay in one place).

Design decisions a later slice should know about:

- **Callable in-process driver (`merge_exec::execute`).** Accepts `&Inputs` and
  `&dyn Host` and returns `ExecutionResult { records, outcome }`, ready for
  the full Rust orchestrator and `loom-tools` session-mode driver (#14463).
- **Unforgeable terminal sentinels.** Every pre-sentinel record is a controlled
  single-line template (`INFO`, `WARNING`, `SUCCESS`, `MERGED_AT`), followed by
  one terminal sentinel (`LOOM-MERGE-EXEC DONE` exit 0, `FAIL` exit 1,
  `HEAD-MOVED|<stale>|<current>` exit 3, `HOLD` exit 5, or
  `HELPER-ERROR|<code>` with the helper’s exit code) and any multi-line
  payload verbatim. A forge response containing `LOOM-MERGE-EXEC DONE` can only
  appear inside a terminal payload and can never be mistaken for success.
- **Rollout-safe fallback.** `merge-pr.sh`'s `_execute_merge_and_verify` runs at
  top level (active `set -euo pipefail`, never inside `$(...)` or `||`). A
  read-only `merge-pr --help` probe selects the shell loop if the daemon’s
  command list omits `merge-exec`. After dispatch, an incomplete result stops the attempt
  because the daemon may already have sent the merge request.
- **Unreadable merge state.** A malformed PR response ends the attempt at
  that read. The shell receives jq’s diagnostic and exit status, including
  when a recheck fails after waiting for a concurrent merge.
- **Required-check warnings.** The response prefix keeps its original bytes.
  Bash’s active locale determines the 300-character boundary.

The differential suite compares the Rust driver with the frozen shell loop
under C and UTF-8 locales, including exit codes, diagnostic bytes and forge
calls. Its wrapper tests drive the compiled binary and count merge requests
when the verb is unavailable or its result is lost or inconsistent. See
`loom-daemon/tests/merge_pr_merge_exec_differential.rs`.

## Slice 6 status: pre-merge policy guards (`merge-pr pre-merge-guards`)

What moved: the dispatch of the three guards between the `--expected-head` pin
and the `loom:pr` review-signal guard — `_check_no_open_stacked_children`,
`_check_defaults_version_bump_collision` and `_check_workflow_scope`, in that
order — into `loom-daemon/src/merge_pr/pre_merge_guards.rs`, calling
`stacked_children::decide`, `version_policy::evaluate` and the workflow-scope
reads behind `merge-pr workflow-scope` in-process over a pluggable `Host`
trait. The shell keeps the three functions, unchanged, as the fallback, and
`_run_pre_merge_guards`, the wrapper that dispatches.

Design decisions a later slice should know about:

- **Two warning shapes, because the shell had two.** The merge-ordering guard
  printed each of its messages from ONE `warning "$msg"` call (the command
  block sits inside a single color frame); the version policy guard printed
  one `warning` per line. The wire protocol keeps both: `WARNING\t<line>` is
  one call, `WARNING-LINES\t<n>` announces `n` verbatim lines that are one
  call. A count, not a delimiter: forge- and checker-controlled text can then
  spell a terminator inside an announced warning without being read as one.
- **A refusal's payload is verbatim.** The retired per-line `BLOCK\t` records
  went through `IFS=$'\t' read`, which strips a leading tab from a message
  line; the wrapper now reads the payload after `LOOM-PRE-MERGE-GUARDS BLOCK`
  as-is. No current message has a leading tab, so no output changes; a later
  one that does is now printed as written.
- **Fallback on anything unresolved, silently for an old daemon.** A binary
  whose `merge-pr --help` lacks the verb takes the shell guards with no
  message — that host behaves exactly as before the slice. A dispatched run
  that ends without a terminator (a crash, a muted exit 0, an unmet line
  count) is said out loud and then takes the same shell guards: all three are
  read-only or idempotent (the pin names the same SHA), so, unlike a merge
  request, re-running them is safe.
- **No version floor.** Every gate already failed open on a fault of its own;
  `test-merge-pr-daemon-version-floor.sh` classifies the verb `open`.

Suites: `test-merge-pr-merge-ordering-guard.sh` and
`test-merge-pr-defaults-version-bump-collision.sh` keep driving the retained
functions, and each retires its one line-number ordering assertion under the
three-part test with named successors (the recorded host-call order in
`pre_merge_guards::tests`, the live wrapper's exit 1 at the dispatch under
`set -euo pipefail`, and the differential). `test-merge-pr-workflow-scope-preflight.sh`
is untouched: its `awk` anchor is the function's own line, which did not move.
The differential (`loom-daemon/tests/merge_pr_pre_merge_guards_differential.rs`)
runs the frozen shell and the live wrapper against the same compiled binary,
stub `gh` and byte-identical repositories, and compares every `warning` and
`error` call, every forge call, the parent pin ref and the exit code; the
skew matrix drives the real wrapper with a missing, lacking, muted, crashed
and truncated binary.

## Slice 7 status: review-signal guards (`merge-pr review-signal-guards`)

What moved: the dispatch of the three guards between the policy guards and
`merge.treeChecks` — `_check_loom_pr_label` (the `loom:pr` decision, its
`champion:hold-state` staleness warning and its `--allow-unapproved` audit
comment), `_release_champion_hold` (the decision half of `--release-hold`)
and `_check_verdict_label_contradiction` (including the exit-7 sequencing
hold) — into `loom-daemon/src/merge_pr/review_signal_guards.rs`, calling
`loom_pr_guard::assess`, `hold_state::assess`, `hold_release::evaluate`,
`labels::contradiction` and the sequence-marker read in-process over a
pluggable `Host` trait. The three read the same PR comment listing and the
same label set; `--release-hold` strips `loom:blocked` from the set the
contradiction guard reads, so the decision, the strip and the read moved
together. The shell keeps the five functions, unchanged, as the fallback, and
`_run_review_signal_guards`, the wrapper that dispatches.

Design decisions a later slice should know about:

- **The deferred hold-release write is handed back, not done.** The audit
  comment and the `loom:blocked` removal still happen in
  `_apply_champion_hold_release`, after `_check_required_checks` passes
  (#14101). The verb emits `HOLD-RELEASE-LINES<TAB>n<TAB>operator` with the
  body, and the wrapper sets the same three globals the shell function set.
  That write moves with the required-context gate, in the next slice.
- **At most one override audit comment per run, from either side.** The verb
  writes and flushes `OVERRIDE-COMMENT` before calling the forge helper.
  The wrapper sets `_LOOM_PR_OVERRIDE_COMMENTED=true` on seeing it. A run that ends
  without a terminator falls back to the shell guards with that flag kept, so
  `_check_loom_pr_label` does not post a second. A crash between the claim and
  the post can lose the note, never duplicate it; that is the fail-open
  direction this comment always had (the warning is the log record).
- **Fallback recomputes, it does not resume.** On an unresolved run the
  wrapper restores `PR_LABELS` to the set it read before the dispatch and
  clears the pending release before the shell guards run again, so the strip
  is made once, by whichever side finished. Every read is repeatable.
- **Two new record shapes, because the shell printed to two streams.** The
  exit-7 path printed the `LOOM-SEQUENCED-HOLD` line on stdout with a bare
  `echo` and the refusal and the `Exiting 7` note on stderr, each one
  `warning` call: `PLAIN<TAB>text` is the bare echo and
  `STDERR-WARNING-LINES<TAB>n` is one `warning ... >&2`. All of the wording
  the shell used to own (the `[dry-run]` lines, the `Exiting 7` note, the
  stale-check override note) is emitted by the verb as records; the wrapper
  replays and decides nothing.
- **The trusted-comment read is the shell's argv, in-process.** The listing
  is `gh api repos/<nwo>/issues/<pr>/comments --paginate`, as
  `_trusted_pr_comments` fetched it, and the #9548 filter is
  `comment_trust::TrustPolicy` — the code `forge trusted-comments` ran — so
  the subprocess hop is gone and the differential compares the same forge
  calls on both sides. On Gitea the host says so on stderr and answers
  nothing, as the shell function did.
- **`gh api user` is the family's second asker-dependent read** (after
  `merge-pr workflow-scope`'s scope probe, #13744): it names the operator in
  the audit comment, so it must answer for the credential that will release
  the hold and merge. It is pinned to the writer through
  `GhInvocation::writer_identity`, listed in `tests/writer_read_guard.rs`.
- **No version floor.** A daemon lacking the verb is never dispatched (the
  `merge-pr --help` probe), and the shell guards it runs instead each carry
  their own verb and floor, so the verb refuses nothing an older host did not
  already refuse. `test-merge-pr-daemon-version-floor.sh` classifies it
  `open`.

Suites: `test-merge-pr-loom-pr-label-guard.sh` and
`test-merge-pr-verdict-label-guard.sh` keep driving the retained functions and
each retires its one source-order assertion under the three-part test
(`retired()`) with a named successor:
`merge_pr_review_signal_guards_differential::live_wrapper_guarded_entry_point_table`
checks that the script invokes the review guards before the merge. It drives
the wrapper under `set -euo pipefail` and checks that a refusal or sequencing
hold exits at the dispatch and an approval continues. The `hold-state-trust`,
`label-freshness`, `release-hold` and `required-checks` suites still exercise
the retained functions.

The differential (`loom-daemon/tests/merge_pr_review_signal_guards_differential.rs`)
runs the frozen shell and the live wrapper against the same compiled binary,
stub `gh` and recording forge helper. Its cases include multi-label overrides
and dry runs with several refusals. An interruption test stops the compiled
daemon after the helper records the override and checks that the shell
fallback posts no duplicate. The skew matrix drives the real wrapper with
a missing, lacking, muted, crashed, truncated and
unresolvable binary, a daemon that claims the override comment and then dies,
and a terminator spelled inside an announced payload.

## Slice 8 status: the merge-precondition gate (`merge-pr merge-precondition`)

What moved: the last steps before the merge call — the fresh uncached head
read (`MERGE_PRECONDITION_SHA`, #5579), the `--expected-head` pin (exit 8,
#11859), `_check_required_checks` (the required-context conclusion gate, exit
1 / exit 5, #10688, with its `--allow-red-required` /
`--allow-missing-required` audit comment), `_apply_champion_hold_release` (the
deferred `--release-hold` write, #14101), the `refs/loom/parent/<branch>`
re-pin (#8010) and the `--dry-run` summary and exit — into
`loom-daemon/src/merge_pr/merge_precondition.rs`, calling
`checks_failure::required`'s reads and verdict in-process over a pluggable
`Host` trait. The shell keeps the six lines and the two functions, unchanged,
as the fallback, and `_run_merge_precondition`, the wrapper that dispatches.
`merge.treeChecks` stays where it was: it runs ~260 lines earlier, before the
partial-increment preflight, so it moves with that preflight, not with this
block.

Design decisions a later slice should know about:

- **A write claim stops an unresolved run; nothing else does.** Slices 6-7
  fell back to the shell on any run that ended without a terminator, because
  every step there was a read or an idempotent write. This block has two
  writes that are neither: the required-context override audit comment (a
  second post is a duplicate note) and the hold release (comment, then label
  removal — a re-run past a half-applied release merges with the hold neither
  released nor held). So `BYPASS-COMMENT` and `HOLD-RELEASE` are claims,
  written and flushed BEFORE the write they name. A run that claimed one and
  then stopped makes the wrapper stop (exit 1) without a second write. Before
  any claim, an unresolved run still falls back, as before.
- **The gate's fail-open leg is gone, with its cause.** The shell's
  `*)` branch — "did not run; proceeding with branch protection as the only
  check" — existed for a binary predating `merge-pr required-checks`. The
  verb is that binary, so in-process the only unreadable outcome is the
  forge read, which refuses (`LOOM-REQUIRED-CHECKS-UNREADABLE` → exit 1), as
  it already did. A daemon lacking `merge-precondition` is never dispatched
  and takes the shell steps, whose gate keeps that leg.
- **Every text record is one logging call, announced by count when it has a
  newline.** `WARNING`, `STDERR-WARNING`, `INFO`, `SUCCESS`, `PLAIN` (the bare
  `LOOM-EXPECTED-HEAD-MISMATCH` line) and `STDERR-ERROR` (the exit-8 line,
  which the shell printed with `echo -e "${RED}Error: …${NC}"`) are replayed
  by the wrapper through the script's own functions; `LEVEL-LINES<TAB>n`
  announces n verbatim lines that are ONE call. The single-line shape keeps
  its bytes (`${line#*"$tab"}`, never `read` with an IFS tab, which would
  strip a leading tab). `PRECONDITION` hands the merge's precondition SHA
  back only on the run that goes on to merge.
- **The pending release's body travels on stdin, and only under
  `--release-hold-pending`.** Otherwise the verb never reads stdin, which is
  the caller's. Under `--dry-run` the verb writes no release even if asked:
  a state the script cannot reach (the review-signal guards never leave one
  pending in a dry run), pinned by the verb's own unit test and left out of
  the differential corpus for that reason.
- **The hold release's helpers keep the caller's stderr.** The shell called
  `forge_gh_comment_rl_safe` / `forge_gh_remove_label_rl_safe` directly, so
  their diagnostics reached the operator; the bridge drops only stdout, which
  the protocol owns. The head read reuses the merge-exec bridge
  (`forge_get_pr_nocache` with `--gh-cmd` and `--repo-root`).
- **No version floor.** A daemon lacking the verb is never dispatched; the
  shell steps it runs instead carry the gate through its own fail-open verb.
  `test-merge-pr-daemon-version-floor.sh` classifies it `open`.

Suites: all 28 `test-merge-pr-*.sh` suites pass unchanged on this slice (run
with `LOOM_*` stripped). `test-merge-pr-expected-head.sh` (Parts 3-4) and
`test-merge-pr-required-checks.sh` (wiring) keep extracting the retained
lines — they now pin the fallback. Their live-path successor is the
differential's corpus: every refusal, hold and moved head stops the block
with no forge write and no return to the merge call, and the hold release is
written only after the gate passed.

The differential (`loom-daemon/tests/merge_pr_merge_precondition_differential.rs`)
runs the frozen shell (`tests/fixtures/merge-pr-merge-precondition-retired.sh`),
the live wrapper, and the live wrapper on a daemon that lacks the verb, against
the same compiled binary, stub `gh`, recording forge helpers and
byte-identical repositories (two empty commits at fixed instants, so
`update-ref` can write the SHAs the corpus names). It compares every logging
call with its stream, the raw stdout and stderr bytes, every `gh` call in
order, every forge write in order, the parent pin, the handed-back
precondition and the exit code: `compared == 3 * corpus.len()`, no slack, and
every scenario also asserts its own exit and output. The skew matrix drives
the real wrapper with a missing, lacking, muted, crashed, truncated and
inconsistent binary, a terminator spelled inside an announced payload, and a
daemon that claims a write and dies.

## Slice 9 covers tree checks and partial increments

After the review guards pass, `merge-pr.sh` sends the fetched PR JSON on stdin
to `loom-daemon merge-pr tree-preflight`. The callable driver lives in
[`tree_preflight.rs`](../../loom-daemon/src/merge_pr/tree_preflight.rs).
It retains the shell's opt-in rule for `merge.treeChecks` (a missing, false or
zero-length value skips the check). Invalid JSON reaches the same evaluator
as `merge-pr tree-checks`. An unreadable existing file stops the preflight,
since the driver cannot tell which checks were configured.
A refusal stops before any partial-issue reads. A dry run reports the refusal
and continues without posting. An override applies only to an actual check
failure. The fresh head pin and required-context checks still follow.

On GitHub the two trailer advisories run even when there are no declarations.
Only declared partial increments trigger the paginated commit read, the
sidebar query through the selected `gh` or `gh-cached`, and the uncached issue
reads. The driver passes these facts directly to `partial_conflict::plan`.
The open and conflicted issue lists travel as decimal strings so jq preserves
large issue numbers.

The shell probes `merge-pr --help` and retains the previous steps for older
binaries. After dispatch it requires one complete JSON result with a matching
exit status. A failed or interrupted call may have posted a refusal or
override comment. Replaying the check could post twice, so the wrapper stops
the merge. JSON also keeps lines in check output from acting as verdicts.

`merge_pr_tree_preflight_differential` compares the frozen block with the live
wrapper and its older-daemon fallback. It checks the streams, exit status,
forge calls, comment bodies and both issue lists. The retained tree-check
and partial-increment suites still exercise the fallback functions.
The remaining step is the front end and thin entry point described above.
