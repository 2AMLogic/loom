# Loom roadmap

Loom orchestrates AI coding agents through forge labels: agents claim issues,
build, review and merge, either under `loom-daemon` or in operator-directed
sessions. It is tuned for unattended correctness over long horizons
([`README.md`](../README.md)). The work in hand drives toward two checkable
ends: the three [operating modes](operating-modes.md) all work on one
agent-facing `loom-tools` CLI, targeted at v0.21.0 (epic #12708), and the
shell that agents and merges depend on (the destructive-command guard, #17177;
`merge-pr`, #8191) is replaced by Rust that shares code with the daemon.

Status as of 2027-01-01, `origin/main` at [`1e994345f`](https://github.com/2AMLogic/loom/commit/1e994345ff311e9a0eb4faea5a1f7554ac9310e0) (version 0.20.214).

This file gives direction and ordering. The Guide keeps a dated queue snapshot
in [`WORK_PLAN.md`](../WORK_PLAN.md) and completed work in [`WORK_LOG.md`](../WORK_LOG.md).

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
- **Rust decides Bash calls by default.** The operator waived the pre-switch
  shadow soak on December 27. PR #17941 merged and the switch shipped in v0.20.192.
  The dispatcher uses Bash when Rust cannot return a decision or when a repo
  selects the Bash engine. The Rust guard allows and logs unresolved
  constructs. Promoting a rule to ask or deny requires evidence.
  [Operator ruling](https://github.com/2AMLogic/loom/issues/17242#issuecomment-8109164889) ·
  [Switch PR](https://github.com/2AMLogic/loom/pull/17941) ·
  [Dispatcher on main](https://github.com/2AMLogic/loom/blob/1e994345ff311e9a0eb4faea5a1f7554ac9310e0/defaults/hooks/guard-destructive.sh#L128-L160) ·
  [Guard policy](https://github.com/2AMLogic/loom/issues/17177#issuecomment-7475786868).
- **The `merge-pr` port is in progress.** PRs #17533 and #17797 moved the
  review checks and final merge preconditions to Rust. PR #17865 is open
  for the tree checks and partial-increment preflight. The remaining work
  on #8191 is to connect these stages in a shared driver behind a thin shell
  entry point. [Port plan](migration/merge-pr-orchestrator-port.md).
- **Linux daemon memory.** The operator closed #16591 on December 25 after
  about 30 hours of fleet RSS readings from eight hosts. The formal six-hour
  capture on a single process is still due on #16779. It blocks #16587 and
  is also required for #10420. [Attribution report](notes/linux-daemon-memory-attribution-16591.md) ·
  [Operator ruling](https://github.com/2AMLogic/loom/issues/16591#issuecomment-8069587253) ·
  [Dependency for #16587](https://github.com/2AMLogic/loom/issues/16587#issuecomment-8069772909).
- **Completed since December 21.** #16734 (Builder failure spans, PR #16771)
  and #17550 (Architect roadmap lookup) both closed as completed. The
  daemon-spawned sweep retirement (#11911), finder cleanup (#17549) and
  shared host budget (#17548) are also closed. [Completed work](../WORK_LOG.md).
- **Rate-limited steps** now back off and retry in their existing worktree.
  #16600 and #16601 closed as completed. Parent #16562 closed as not planned
  after its children shipped. [Rate-limit closure record](https://github.com/2AMLogic/loom/issues/16562#issuecomment-7957217082).

## Now

| Item | Done when | Issue |
| --- | --- | --- |
| Port `merge-pr` orchestration to Rust | The shared driver preserves the merge safety checks, CLI flags, output and exit codes. | [#8191](https://github.com/2AMLogic/loom/issues/8191) |
| Finish Linux role-run containment | Native launches apply swap and out-of-memory settings consistently with the shell launchers. A test shows a run at its memory ceiling leaves its sibling and launcher alive. | [#16270](https://github.com/2AMLogic/loom/issues/16270) |

## Next

- **Kernel confinement canary.** The Landlock launcher (#17185) and runtime
  wiring (#17187) have merged. #17182 awaits the approved one-host rollout
  in `2AMLogic/.loom#885`, then a 48-hour comparison of guard refusals and
  step failures against the other hosts. That comparison informs the
  fleet-wide rollout decision. [Canary ruling](https://github.com/2AMLogic/loom/issues/17182#issuecomment-7902489466) ·
  [Rollout dependency](https://github.com/2AMLogic/loom/issues/17182).
- **`loom-tools` Phase 3b, then 3d.** #14462 and #14463 complete #14396.
  The tools-only merge path in #14463 depends on the shared driver from
  #8191. #14398 then switches roles, skills and wrappers by family and files
  the Phase 4 children.
- **Protected merges.** The main-CI watch and automatic revert shipped in
  PR #16776. #16708 is parked on #17672, which tracks enforcement of the
  two-runtime approval requirement. The fleet count of remaining holds is
  still due. [Dependency record](https://github.com/2AMLogic/loom/issues/16708#issuecomment-8015913445).
- **Retired hold-label readers.** #12248, #12249 and #12250 are the three
  parts of #11843, in that order.

## Later

- **Retire the Bash fallback (#17242).** The December 29 readings cleared
  the telemetry hold. Deletion is now parked on #17182. Retiring the
  write-confinement and primary-checkout checks requires fleet-wide kernel
  confinement and continued protection on unsupported hosts, unless the
  operator revises that dependency. Before removal, trace the remaining Bash
  verdicts, test the replay-protected bridge and private session bundle, and
  obtain the operator's release for changes to protected hooks.
  [Post-switch readings](https://github.com/2AMLogic/loom/issues/17242#issuecomment-8183094322) ·
  [Retirement criteria](https://github.com/2AMLogic/loom/issues/17242) ·
  [December 30 dependency check](https://github.com/2AMLogic/loom/issues/17177#issuecomment-8212324889).
- **`loom-tools` Phase 4.** Retire migrated wrappers once consumers have
  moved and the compatibility window is set.
- **Cut forge API usage (epic #10332).** The epic calls for a matched
  24-hour call-count comparison and seven days of quota evidence.
- **Legacy role-tick duplication (#17084).** Determine why Champion role
  runs launch where the role runner is disabled.
- **Additional harnesses and seats (#4489, #11287).** The remaining work
  includes live usage measurements (#12978, #16152) and per-seat session
  containers (#14370, #14371).
- **Gitea qualification.** #17546 tracks the next attended run.
- **Stacking conflicting PRs (#12757).** An operator decision is needed to
  thaw the proposal.

## Blocked and waiting

- **Linux telemetry.** In addition to the RSS capture on #16779, #10420
  calls for a telemetry-off/on comparison and a mixed-producer run showing
  zero export drops. [Outstanding measurements](https://github.com/2AMLogic/loom/issues/10420#issuecomment-8246543808).
- **Fleet version floor.** The acceptance check for #10698 needs live fleet
  receipts. [Verification issue #12418](https://github.com/2AMLogic/loom/issues/12418).
- **Operator decisions for `loom-tools`.** #14464 and #14465 cover park
  records, operator decisions and hold diagnostics.
- **Bash guard issues and held PRs.** After the fallback is removed, check
  each open Bash issue against the Rust guard using its reproduction case.
  The operator decides whether to release or close held `fix(guard)` PRs.
  Their cases belong in the parity corpus either way.
  [Retirement scope](https://github.com/2AMLogic/loom/issues/17242) ·
  [Interim policy](https://github.com/2AMLogic/loom/issues/17177).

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

1. Should the maintainer mark ADR-0028 Accepted? The guard switch shipped
   while the decision record still says Proposed. [ADR-0028 status](adr/0028-rust-destructive-guard.md#status).
2. When the tracks compete for builders, how should the operator rank guard
   retirement (#17177), `loom-tools` for v0.21.0 (#12708), the `merge-pr`
   port (#8191) and Linux memory and containment (#16779, #16270)?
