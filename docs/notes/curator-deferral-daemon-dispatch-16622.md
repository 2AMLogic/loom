# Curator deferral hand-back vs. a live daemon dispatch (#16622)

**Type**: Verification record, partial. Offline coverage, a static trace, and
the runbook for the live run that is still due.
**Status**: Live run **not performed**. The four live scenarios on #16622 stay
unchecked and no `loom:ac-verified` marker is stamped.
**Subject**: the Curator routing merged by PR #16566 (`88417cb5c`, 2026-12-03)
in `defaults/.claude/commands/loom/sweep-wave-lifecycle.md`.
**Tree read**: `0009775d1` (origin/main, 2026-12-03). Between `88417cb5c` and
that tree only a doc comment moved in one of the files cited below
(`loom-daemon/src/sweep_registry/reaper.rs:21-24`), so every line reference
here describes the code PR #16566 shipped.

## 1. Why no live run happened in this pass

The Builder step ran as a native worker whose session rules forbid invoking
model workers. `loom-daemon dispatch <N>` works by spawning a
`/loom:sweep <N> --claim-owned <N>` child, which is a model worker, so the
dispatch under test could not be started. No disposable GitHub test repository
is provisioned for this verification either, and the issue forbids test issues
in the production repository. Per `defaults/.claude/commands/loom/builder-pr.md`
under "Live verification" the live criterion is left unchecked; section 4 is
the runbook for whoever can run it.

## 2. Offline coverage exercised (observed)

| # | What | Command, at `0009775d1` | Result |
|---|------|------------------------|--------|
| 1 | Prompt fixtures for the routing | `bash defaults/scripts/tests/test-curator-rightsizing.sh` | 112/112 pass, exit 0 |
| 2 | Claim guard against the real forge, read-only | `loom-daemon forge check-claim 16622` | exit 1, `BUILDING [loom:building]`, reported as owned by the dispatching sweep |
| 3 | Split-parent probe, read-only | `loom-daemon forge parent split-state --parent 16622` | exit 1, `NOT_SPLIT` |
| 4 | Binary on hand | `loom-daemon --version` | `0.20.78 (commit c3a2e87, built 2026-12-03T06:01:16Z)` |

Row 1: groups 1 to 6 of that suite check prompt text. Group 7 extracts
`curator_needed()`, `curator_route()` and the hand-back block from the prompt
and runs them with `gh` and `loom-daemon` replaced by shell functions, so the
real `jq` filters execute over saved event JSON. The cases that stand in for
the four live scenarios, by line in the test file:

| Live scenario | Fixture cases |
|---|---|
| 1. Deferred issue dispatched, deferred again, handed back | "a second deferral restores loom:issue, removes the claim and releases the lease" (321), "either write order of the dispatch flip is recognised" (322), "a hand-back also clears a stale curation checkpoint" (323) |
| 2. Re-curated once the reproduction is supplied | "second sweep re-curates after the filer replies" (297), "second sweep advances once the reproduction is supplied" (298), "owned claim proceeds to its Builder once Curator is ready" (319) |
| 3. Never-approved `loom:triage` issue | "a never-approved issue is handed back without approval" (325), "an approval removed before the claim is not restored" (326), "an unreadable history restores no approval" (327) |
| 4. Fresh owned claim on a curated issue | "a daemon-claimed issue skips Curator" (272), "fresh owned claim records a checkpoint and dispatches its Builder" (273-275) |

The fixtures stop at the child. Nothing here runs the daemon's dispatch, the
lease lifecycle or the post-exit reap, which is the live remainder.

Binary against tree: `c3a2e87` is an ancestor of `0009775d1`, and no commit
between the two touches `loom-daemon/src/sweep_registry/`, the routing prompt,
the fixture or the sandbox helper. A live run still builds from `main` and
records that binary's version, as the issue asks.

Not exercised: a sandboxed daemon, `loom-daemon dispatch`, a child sweep, and
the Rust unit tests behind the reap path (CI is the test gate, and this change
is documentation only).

## 3. Static trace at `0009775d1` (predicted, not observed)

Everything in this section is read from the source. It says what the live run
should expect, and nothing here counts as a verification.

### 3.1 The dispatch flip

`SweepRegistry::flip_building_once` (`loom-daemon/src/sweep_registry/guards.rs:1236-1246`)
runs one `gh issue edit <N> --remove-label loom:issue --add-label loom:building`
in the registry's workspace. On an issue that never carried `loom:issue` the
call only adds `loom:building`.

### 3.2 The child

In `sweep-wave-lifecycle.md`:

- `curator_needed()` (289-303) answers `curate` for an owned claim that still
  carries `loom:triage`, and `skip` for an owned claim that does not.
- `curator_route()` (309-331) answers `release` when the issue carries both
  `loom:triage` and this session's own `loom:building`, and `owned` when the
  claim is owned and `loom:triage` is gone.
- A `release` route deletes a stale `curator-done` checkpoint (336-337), then
  the hand-back block (339-357) reads `/issues/<N>/events`, restores
  `loom:issue` only when its last event is an `unlabeled` stamped within 60 s
  of the `labeled loom:building` event, removes `loom:building`, and runs
  `loom-daemon lease release <N>`.
- `lease release` (`loom-daemon/src/cli/lease_release.rs:69-150`) refuses when
  a live lease on the issue belongs to another host; otherwise it stops this
  host's renewers and posts one `loom:lease-yield` comment per released pair,
  with `earliest_host=none earliest_sweep=none` (82-87).

### 3.3 The post-exit reap

A child that exits cleanly with no checkpoint and no PR lands in the
orphaned-claim recovery branch (`loom-daemon/src/sweep_registry/reaper.rs:1625-1760`),
which calls `restore_label_after_reap`
(`loom-daemon/src/sweep_registry/restore_to_ready.rs:80-98`) and then
`restore_label_to_ready_checked` (111-199). That function re-adds `loom:issue`
unless `claim_took_ready_label` proves the issue did not carry it at the claim
(`restore_to_ready/prior_label.rs:112-155`). The proof reads
`/issues/<N>/timeline` and accepts the swap only inside a 10 s window
(`SWAP_WINDOW_SECS`, prior_label.rs:39, 90-106).

### 3.4 Predicted end state per scenario

| Scenario | Start labels | After the flip | After the child exits | After the reap |
|---|---|---|---|---|
| 1 | `loom:curated`, `loom:triage`, `loom:issue` | `loom:curated`, `loom:triage`, `loom:building` | `loom:curated`, `loom:triage`, `loom:issue`; yield comment posted; no checkpoint | unchanged: the reaper's edit removes and re-adds labels already in that state |
| 2 | as the end of 1, plus a filer comment carrying the reproduction | `loom:curated`, `loom:triage`, `loom:building` | Curator completes and drops `loom:triage`; route `owned`; `curator-done` checkpoint; Builder dispatched | not traced here: an exit that leaves a checkpoint on disk restores through `reaper.rs:1083-1091` |
| 3 | `loom:triage` | `loom:triage`, `loom:building` | `loom:triage`; yield comment posted | unchanged: no `loom:issue` event exists, so the reaper removes the claim only |
| 4 | `loom:curated`, `loom:issue` | `loom:curated`, `loom:building` | Curator skipped; route `owned`; `curator-done` checkpoint; Builder dispatched | as scenario 2 |

Scenario 1 and 3 exits are predicted to be exit 0 with the issue recorded
`deferred (curator: needs_reproduction)`.

### 3.5 Two things the live run must look at

**(a) The two windows disagree above 60 s.** The child restores `loom:issue`
on a 60 s window over `/issues/<N>/events`; the reaper proves the swap on a
10 s window over `/issues/<N>/timeline`. With the two halves of the flip
stamped in the same second or one second apart, the two shapes the fixtures
use (test lines 305-306), both agree. If a real dispatch stamps them 10 s to
60 s apart, the child restores and the reaper merely declines to re-add: the
end state is unchanged. More than 60 s apart, the child restores nothing, and
the outcome then depends on the order: with `unlabeled loom:issue` stamped
first the reaper also declines and the issue ends `loom:curated` + `loom:triage`
with no `loom:issue`, which is the deviation to file; with
`labeled loom:building` first the reaper's re-add repairs it. Record the
`created_at` of both flip events in every scenario.

**(b) The reaper is predicted to class a hand-back as no progress.**
`is_no_progress` (`loom-daemon/src/sweep_registry/reaper/no_progress.rs:90-99`)
is true for a clean exit that sampled no phase, produced no PR, has no open
linked PR, left the issue open and did not self-report a no-op release. A
`release` exit is exactly that: it writes no checkpoint, and the hand-back
block calls `loom-daemon lease release`, not `record-noop-release.sh`, which
only the Builder no-change path runs (`sweep-wave-lifecycle.md:512`). With the
shipped defaults the predicted side effects after scenarios 1 and 3 are:

- the exit is journaled `result=failure` (`reaper.rs:1935-1936`);
- a `FastFailure` dispatch backoff is armed, 60 s base doubling to 21 600 s
  (`reaper.rs:1993-2002`, `dispatch.rs:956`, `590-598`);
- one strike on the quarantine tally, threshold 3 (`reaper.rs:2027-2038`,
  `quarantine.rs:48`, `818`).

One dispatch cycle stays below the park threshold and none of this changes the
label end state of scenario 1. On a third consecutive hand-back, though, the
issue would be parked and quarantined for the 3600 s default TTL as an
`unclassified:no-class` fast failure (`fast_fail_park.rs:207-226`), and the
tally line says "insta-crashed" (`quarantine.rs:849-854`) for an exit that was
clean. If the live run confirms this, it is a deviation to file under the
issue's fifth criterion.

## 4. Live run still due

Performed by a session that may spawn model workers, on a host other than a
fleet dispatcher. PR numbers and SHAs below are what this record was written
against; re-derive anything volatile before acting on it.

1. **Build.** Build `loom-daemon` from the `main` SHA under test and record
   the absolute path to the binary and `loom-daemon --version`.
2. **Disposable repository.** Use an unmonitored GitHub test repository with
   the labels the sweep writes (`loom:triage`, `loom:curated`, `loom:issue`,
   `loom:building`) and a `gh` login that may edit it. Clone it and install
   Loom from the same SHA with `scripts/install-loom.sh --yes --repo-only
   <checkout>`, then confirm the installed `sweep-wave-lifecycle.md` contains
   `curator_route()`.
3. **Sandbox.** From a checkout of the SHA under test:
   `source defaults/scripts/tests/lib/live-state-sandbox.sh`, run
   `live_state_sandbox_snapshot`, then `live_state_sandbox_init <absolute
   sandbox dir>`. Only after that, `export LOOM_DAEMON_BIN=<binary>` and
   prepend its directory to `PATH`, then check `command -v loom-daemon` and
   `loom-daemon --version` in that shell. Re-verified at `0009775d1`: the
   init unsets `LOOM_WORKSPACE` and `LOOM_DAEMON_BIN` and changes into the
   sandbox (`live-state-sandbox.sh:594`, `596`, `603`).
4. **Daemon.** Register the disposable checkout (`loom-daemon workspace add`)
   and start the sandboxed daemon with its work finder off, which is the
   shipped default. Record the socket path.
5. **Per scenario.** Create the issue in the disposable repository with the
   start labels of section 3.4 and wait until the labels read back. Dispatch
   with `loom-daemon dispatch --workspace "$test_workspace" <N>`. Record the
   sweep id from `loom-daemon status`, wait for the child to exit, then wait
   for the daemon's reap tick before reading the end state. To stop after the
   Builder-start observation in scenarios 2 and 4, use `loom-daemon cancel
   --issue <N>`; never kill the child by pid.
6. **Record, at each of the three points** (after the flip, after the child
   exits, after the reap):
   - labels: `gh issue view <N> --json labels --jq '[.labels[].name]|sort'`;
   - flip timing: `gh api repos/<owner>/<repo>/issues/<N>/events --paginate`
     filtered to the `loom:issue` and `loom:building` label events;
   - lease comments: `gh api repos/<owner>/<repo>/issues/<N>/comments --jq`
     over bodies starting with `<!-- loom:lease`;
   - claim guard: `loom-daemon forge check-claim <N>`, exit code and token
     (`TRIAGE` is the expected token for scenarios 1 and 3);
   - checkpoint: `./.loom/scripts/sweep-checkpoint.sh read <N>` (absent after
     a hand-back);
   - Builder start for scenarios 2 and 4: the checkpoint phase reaching
     `builder-done`, or `.loom/worktrees/issue-<N>` appearing in the
     disposable checkout;
   - daemon: the sandbox `daemon.log` lines matching `sweep_registry:` for
     the issue, `loom-daemon quarantine list`, and the child's log path.
7. **Afterwards.** Run `live_state_sandbox_assert_untouched` (exit 0 means no
   live state path was written), stop the sandboxed daemon through its own
   stop path, and add the observations to section 6 of this file.

Pass is the end state of section 3.4 for each scenario, with the yield
comment present and the lease released. For a deviation, file an issue with
`./.loom/scripts/create-issue.sh` labelled `loom:triage` carrying the labels,
lease state and daemon log lines observed, and name it on #16622.

## 5. Deviations filed

None. No live observation was made in this pass, and the two items in section
3.5 are predictions from the source, not observations.

## 6. Live observations

Empty. To be filled from the run in section 4, one subsection per scenario:
commands, labels at each point, yield comments, checkpoint, daemon log lines.
