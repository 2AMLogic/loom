# Loom roadmap

Loom orchestrates AI coding agents through forge labels: agents claim issues,
build, review and merge, either under `loom-daemon` or in operator-directed
sessions. It is tuned for unattended correctness over long horizons
([`README.md`](../README.md)). The work in hand drives toward two checkable
ends: the three [operating modes](operating-modes.md) all work on one
agent-facing `loom-tools` CLI, targeted at v0.21.0 (epic #12708), and the
shell that agents and merges depend on (the destructive-command guard, #17177;
`merge-pr`, #8191) is replaced by Rust that shares code with the daemon.

Status as of 2026-12-21, `main` @ `e6bc77304` (version 0.20.160).

This file gives direction and ordering. The live queue is the generated
[`WORK_PLAN.md`](../WORK_PLAN.md); completed work is in
[`WORK_LOG.md`](../WORK_LOG.md). The tracker snapshot predates the opening of
#17551 on 2026-12-21 (166 open issues, 22 open PRs).

## Where it stands

- **`loom-tools` caller migration awaits the remaining forge writes.** Phases
  1 and 2 of #12708 delivered the [CLI design](design/loom-tools-cli-boundary.md)
  and binary for the [three modes](operating-modes.md). Phase 3a (#14395)
  shipped forge reads and configuration. Phase 3b (#14396) shipped the write
  dispatcher (#14461) and its live checks (#14530, #14553). Issue lifecycle
  commands (#14462) and the sanctioned merge path (#14463) remain open.
  Phase 3c delivered `loom-tools worktree`, `claim` and `lease` through
  #14474, #14475 and #14476. The parent closed after those children shipped.
  [Phase 3c closure and tools-only tests (#14397)](https://github.com/2AMLogic/loom/issues/14397#issuecomment-7249494324).
  Phase 3d (#14398) owns the remaining role, skill and wrapper migration.
- **The Rust guard runs in shadow; the bash guard is still authoritative.**
  Epic #17177 replaces `defaults/hooks/guard-destructive-generic.sh` (20,611
  lines at this commit) with the Rust guard in
  [`loom-guard`](https://github.com/2AMLogic/loom-guard). The maintainer
  replaced requirement 2 on December 7. The Rust guard allows and logs
  unresolved constructs. Promoting a rule to ask or deny requires evidence.
  [Maintainer decision](https://github.com/2AMLogic/loom/issues/17177#issuecomment-7475786868).
  [ADR-0028](adr/0028-rust-destructive-guard.md) records that policy and is
  still Proposed. Shadow mode merged in #17220. Of 61 open bash-guard
  edge-case issues, 53 are blocked.
- **Kernel write confinement is built and waiting on a canary.** #17182:
  `loom-daemon sandbox exec` (#17185) and the `runtimes.sandbox.enabled` wiring
  (#17187) are merged; a one-host, 48-hour comparison comes next.
- **`merge-pr` is part shell, part Rust.** Tracker #12063: slices 1 to 3
  (#12122, #12287, #14900) are closed. `defaults/scripts/merge-pr.sh` is 1,944
  lines at this commit. The operator ruled for a full Rust orchestrator with a
  thin shell entry point (#8191, 2026-10-16); #8191 is back in the build
  queue, and PR #17533 ports the review-signal guards.
- **Linux daemon memory growth is attributed; live proof is owed.** #16591:
  four of five criteria are met
  ([`notes/linux-daemon-memory-attribution-16591.md`](notes/linux-daemon-memory-attribution-16591.md)).
  The six-hour live capture on one process remains. #16587 and #10420 wait on
  it.
- **Closed or nearly so.** Discovery from one snapshot per tick (epic #12304)
  is closed as completed. The fleet version floor (epic #10698) has 18 of 19
  children closed; its acceptance check #12418 is blocked on live receipts.
- **Sweep retirement is under way.** The step cutover #11909 is closed; #11911
  finishes retiring daemon-spawned `/loom:sweep` and is being built.

## Now

At the snapshot, these items could start or were in review. Claimed items
(`loom:building`: #11911, #15911, #16600, #17303, #17441, #17445, #17469,
#17470, #17544) are not repeated.

| Item | Done when | Issue |
| --- | --- | --- |
| Port `merge-pr` orchestration to Rust | the shell file is a thin entry point; flags, stdout and exit-code contracts and the merge safety checks are preserved | #8191 (`loom:very-important`) |
| Record why a Builder step failed | failure spans carry exit code, model, failure category, artifact state and cost | #16734 (`loom:important`); PR #16771 |
| Bash-guard fail-opens already promoted | each lands as a minimal bash fix under the #17177 interim policy | #16928, #16941, #16989, #17011, #17038, #17058, #17064 |
| Name the Architect's source of direction | `defaults/roles/architect.md` names the roadmap lookup order and the no-direction case | #17550 (`loom:triage`) |

## Next

Unblocked once a named item lands.

- **Guard switch-over.** Enforcement awaits operator sign-off on at least 48
  hours of shadow traffic against the four gates in #17242 (no false denies,
  no missed catastrophic commands, p99 latency within ADR-0028's budget,
  parse failures under 1% with each failure triaged). After sign-off the
  dispatcher uses the Rust guard. A follow-up release removes the bash guard.
  Until then, the blocked bash-guard issues supply parity fixtures for #17177.
- **`loom-tools` Phase 3b, then 3d.** #14462 and #14463 close #14396; #14463
  depends on the #8191 port. #14398 then switches roles, skills and wrappers,
  decomposed by family, and files the Phase 4 children.
- **Finish the sweep retirement.** After #11911: remove the dead finder tick,
  `demandWidth` and the per-repo lanes (#17549, to be split into three), and
  build the shared host budget (#17548) once its decision is made.
- **Stop auto-merges routing through the operator.** #16708, after #16710
  and its sibling children.
- **Rate-limited steps.** #16601, then #16562 (retry in the existing
  worktree; classify and back off), after #16600.
- **Retired hold-label readers.** #12248, #12249, #12250 (the three parts of
  #11843), in that order. The telemetry replay retirement #12094 has one part
  left.

## Later

- **`loom-tools` Phase 4: retire migrated wrappers.** First: have all
  consumers moved, and what is the compatibility window?
- **Retire the guard's write-confinement and primary-checkout tiers.** The
  one-host canary informs the rollout decision. Requirement 5 of #17182
  permits removal only after the sandbox is enabled fleet-wide. Hosts without
  sandbox support keep the existing guard tier. [Rollout requirements](https://github.com/2AMLogic/loom/issues/17182).
- **Cut forge API usage (epic #10332).** First: the matched 24-hour call-count
  comparison and seven days of quota evidence the epic still asks for.
- **Legacy role-tick duplication (#17084).** First: why Champion role runs
  launch where the role runner is disabled.
- **Additional harnesses and seats (#4489, #11287).** First: live receipts
  (#11308, #12978, #16152) and per-seat session containers (#14370, #14371).
- **Gitea qualification (#17546).** The next attended run; #15070 waits on it.
- **Stacking conflicting PRs (#12757).** Frozen; needs a decision to thaw.

## Blocked and waiting

100 open issues carry `loom:blocked` and 35 carry `loom:operator`.

- **Approved PRs held for a merge decision:** #17051 (Champion merge lease
  outcomes, #17033), #17079, #17533 (review-signal guards for #8191).
- **Held PRs with changes requested.** For non-Claude step containment
  (#16272), the timeout wrapper needs another operator-granted repair cycle.
  [PR #16311](https://github.com/2AMLogic/loom/pull/16311#issuecomment-7917326103).
  The protected-merge CI watch (#16710) awaits decisions on private-seat
  registration and revert PRs whose base changes during merge.
  [PR #16776](https://github.com/2AMLogic/loom/pull/16776#issuecomment-7917555313).
  The pinned-hook waiver (#17157) reached its review-cycle cap with the
  shell/Rust parity tests failing. [PR #17200](https://github.com/2AMLogic/loom/pull/17200#issuecomment-7900748645).
- **Operator decisions:** the shared host budget fallback and reservation
  (#17548); the guard soak and kept-set release (#17242); the sandbox canary
  result (#17182); park records and hold diagnostics in `loom-tools` (#14464,
  #14465).
- **Live verification that needs a running fleet or a manual run:** #16591
  (six-hour memory capture), #16859 (ratification-lane repeat mints,
  `loom:very-important`), #12418, #14765, #14947, #15065, #15254, #15486,
  #15893, #16216, #16295, #16339, #16410, #16415, #16622, #16779.
- **Live Linux verification for the observability queue.** PR #16756 shipped
  incremental acknowledgments on December 20. #16738 remains on operator
  hold. Over the same busy interval on an affected daemon, compare the change
  in process read counters with file-level reads and report the queue's
  share and the unattributed remainder. [Acceptance record](https://github.com/2AMLogic/loom/issues/16738#issuecomment-7880065300).
- **Operator-held findings:** #13521, #13538, #14560, #14841, #16472, #17083,
  #17224, #17466, #17488, #17492, #17497.
- **Held bash-guard PRs:** the kept-set `fix(guard)` PRs are the operator's to
  release or close (#17177).
- **Outside this repo:** fleet configuration changes (the version floor for
  #17242, the sandbox canary for #17182) and the two cross-repository children
  of #10332.

## Not planned

- A hand-maintained queue here: `WORK_PLAN.md` stays the queue of record.
- New hand-curated `CHANGELOG.md` entries (policy note at the top of that
  file); release notes are generated.
- New executable logic in `.sh` scripts; it goes in Rust subcommands
  ([`CLAUDE.md`](../CLAUDE.md)).
- Separate bash fixes for new guard-parser edge cases. The exception is a
  fail-open on a realistic command that writes outside confinement or deletes
  (#17177).
- New refresh, retry, re-date or re-wait paths in `merge-pr` (#12063).
- A file-size CI gate; it was removed in #12099.
- A version pin or maximum for the fleet floor; the floor is fix-forward only
  (#10698).
- A token-vending service for local modes, a plugin framework, a remote tools
  service or a wholesale crate rewrite for `loom-tools` (#12708).
- Pi as a runtime for the Z.ai seats (#11287).

## Open direction questions

1. Should the maintainer mark ADR-0028 Accepted?
2. Once the Rust guard is authoritative, are the 61 open bash-guard issues and
   the held `fix(guard)` PRs closed in bulk, or each checked against the
   parity corpus first?
3. Four tracks compete for the same builders: the guard cutover (#17177),
   `loom-tools` for v0.21.0 (#12708), the `merge-pr` port (#8191) and Linux
   memory and containment (#16591, #16270). What is their order when they
   conflict?
4. Once the sandbox is enabled fleet-wide (#17182), should the guard's
   write-confinement tiers be retired before or after the Rust guard
   switch-over (#17242)?
