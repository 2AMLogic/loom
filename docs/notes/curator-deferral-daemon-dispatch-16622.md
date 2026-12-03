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
60 s apart, the child restores, and which path the reaper takes (decline, or
re-add after seeing the earlier approval inside its cutoff,
`prior_label.rs:96-105`) is not settled by reading; the end state is predicted
unchanged either way. More than 60 s apart, the child restores nothing, and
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
against; re-derive anything volatile before acting on it. Throughout, `$TEST_REPO`
is the disposable repository as `<owner>/<name>` and `$test_workspace` is the
absolute path of its checkout. Every `gh` call below carries `--repo "$TEST_REPO"`
(or an `/repos/$TEST_REPO/...` path), and every repository-local probe runs as
`(cd "$test_workspace" && ...)`: the sandbox init changes into the sandbox
directory, which is not a git repository, so a bare `gh issue view` or
`./.loom/scripts/...` there fails for the wrong reason. A failed script lookup
is not the expected "no checkpoint": check that the script exists first.

1. **Build.** Build `loom-daemon` from the `main` SHA under test and record
   the absolute path to the binary and `loom-daemon --version`.
2. **Disposable repository and installed prompt.** Use an unmonitored GitHub
   test repository with the labels the sweep writes (`loom:triage`,
   `loom:curated`, `loom:issue`, `loom:building`) and a `gh` login that may edit
   it. Clone it to `$test_workspace` and run `scripts/install-loom.sh --yes
   --repo-only --allow-non-main-source "$test_workspace"` from the SHA under test. The installer
   stops at an installation PR and leaves it for manual merge
   (`scripts/install/create-pr.sh:423`), so the checkout the daemon will use
   does not have the prompt yet. Merge that PR in the disposable repository
   (`gh api -X PUT repos/$TEST_REPO/pulls/<PR>/merge`), then update the
   checkout (`git -C "$test_workspace" pull --ff-only`). Then prove the
   installed prompt is the tested one, not an older copy that happens to define
   `curator_route()`:
   `git -C <loom checkout> show <SHA>:defaults/.claude/commands/loom/sweep-wave-lifecycle.md | cmp - "$test_workspace/.claude/commands/loom/sweep-wave-lifecycle.md"`
   must exit 0. Do not dispatch before it does.
3. **Sandbox.** Use a fresh, private directory outside every checkout. In a
   dedicated Bash shell, from a checkout of the SHA under test:
   `source defaults/scripts/tests/lib/live-state-sandbox.sh`, run
   `live_state_sandbox_snapshot`, then `live_state_sandbox_init <absolute
   sandbox dir>`. Save `sandbox_dir=$(pwd -P)` after init succeeds. Then
   `export LOOM_DAEMON_BIN=<binary>` and
   prepend its directory to `PATH`, then check `command -v loom-daemon` and
   `loom-daemon --version` in that shell. Re-verified at `0009775d1`: the
   init unsets `LOOM_WORKSPACE` and `LOOM_DAEMON_BIN`, changes into the
   sandbox (`live-state-sandbox.sh:594`, `596`, `603`) and redirects the token
   pool to `<sandbox>/tokens` (`:566`), which a fresh sandbox does not contain.
4. **Worker readiness.** On the ordinary Claude path, `spawn-claude.sh` exits 78
   before the sweep starts when token selection fails
   (`spawn-claude.sh:1291-1303`, read from source). After the init, and before
   any dispatch, check that an account is selectable with the purely
   file-based selector, which uses no network and no model and prints no secret:
   `loom-daemon tokens select --no-key --workspace "$test_workspace"` must exit
   0 in that shell. Do not use `loom-daemon tokens check --ranking` as the gate:
   it exits 0 on an empty pool or one whose tokens are all marked bad, and with
   its default `--source auto` it can call the Anthropic API with a model when
   the ranking file is absent or stale. Exit 78 means the pool is missing, empty
   or all-bad: provision test credentials into `$LOOM_SHARED_TOKENS_DIR` (inside
   the sandbox directory, mode 0700, files 0600, never inside a checkout or a
   worktree, never printed or committed), for example with `loom-daemon tokens
   bootstrap --shared`, and run the selector again. For other runtimes, record
   the applicable checks below before dispatch. Keep credentials in owner-only
   test stores outside the checkouts.

   - **Pool-backed Codex.** Export `LOOM_SHARED_ACCOUNTS_ROOT` and
     `LOOM_CODEX_PROFILE_ROOT` pointing at the sandbox's test registry root
     and profile directory. For the sweep worker, run `loom-daemon tokens select
     --provider codex --no-key --role sweep-lifecycle --workspace "$test_workspace"`.
     Require exit 0 and selection of a provisioned test account. An empty
     inventory from `accounts check` can exit 0.
   - **Native profile.** First provision its test credentials. For a pool-backed
     profile, use the API-key check below. From the disposable checkout run
     `(cd "$test_workspace" && loom-daemon worker profile-check "$profile" --runtime "$harness")`
     with the configured profile name and harness (e.g. `pi` or `opencode`).
     Require exit 0 and `status: resolvable` for that binding. Record the
     profile, model, harness and provider.
   - **API-key pool.** Export
     `LOOM_SHARED_API_KEYS_DIR="$sandbox_dir/api-keys"` and provision a test
     account there for the profile's credential pool and source variable. Use
     that pool name as `provider` and the variable's **name** as `credential_env`.
     Run the following check against the workspace the worker will use. It
     requires a matching eligible account with capacity in the sandbox pool.
     An empty result, or a pool whose eligible accounts are all busy, fails.

     ```bash
     set -o pipefail
     loom-daemon api-keys health --workspace "$test_workspace" --provider "$provider" --json |
       jq -e --arg dir "$LOOM_SHARED_API_KEYS_DIR/$provider" --arg env "$credential_env" '
         any(.[]; .dir == $dir and .unreadable == null and .pinUnreadable == null
           and ([.accounts[] | select(.ineligible == null and .envName == $env)] | length) > .atCapacity)'
     ```

     Require exit 0. The count is conservative for a mixed pool because
     `atCapacity` includes all capped-out accounts. Use a dedicated test pool
     with the profile's credential mapping to make the result unambiguous.
5. **Daemon.** The sandbox init sets `LOOM_TEST_ALLOW_SYSTEMD=0`, which the
   start and stop wrappers do not read, so isolate the OS supervisor explicitly
   (#5501): `export LOOM_DAEMON_LAUNCHD=0 LOOM_DAEMON_SYSTEMD=0`, and if this
   shell is inside a Loom agent session, unset the ambient `LOOM_ROLE`,
   `LOOM_TERMINAL_ID` and `LOOM_SWEEP_*` variables first. Also export
   `LOOM_LAUNCHD_LABEL="org.loom-test.curator-16622.$$"` for both start and
   stop. A non-default label disables the stop wrapper's host-wide process
   search if its PID file goes stale. Register the disposable checkout
   with an inline registry prefix, so a guard that reads
   the literal command text sees it: `LOOM_WORKSPACES_PATH="$LOOM_WORKSPACES_PATH"
   loom-daemon workspace add "$test_workspace"` (absolute path). Start the
   daemon from the sandbox directory, keeping the same shell through shutdown.
   Startup derives its own PID file under `.loom/`. The shell's inherited
   `LOOM_PID_FILE` points one directory higher. Match the numeric PID and the
   absolute file path to the fresh startup message before dispatching.

   ```bash
   cd "$sandbox_dir" || exit 1
   "$test_workspace/.loom/scripts/cli/loom-daemon-start.sh" --no-work-finder --no-health-gate \
     > "$sandbox_dir/start.out" || exit 1
   sandbox_pid_file="$sandbox_dir/.loom/.daemon.pid"
   sandbox_pid=$(cat "$sandbox_pid_file") || exit 1
   [[ $sandbox_pid =~ ^[1-9][0-9]*$ ]] || exit 1
   grep -Fx "loom-daemon started (pid $sandbox_pid). PID file: $sandbox_pid_file" \
     "$sandbox_dir/start.out" || exit 1
   started_at=$(ps -p "$sandbox_pid" -o lstart=) && [[ -n $started_at ]] || exit 1
   ```

   Keep the matched startup line and the socket path from `start.out` locally.
6. **Dispatch and cancel.** Always dispatch and cancel against the disposable
   checkout: `loom-daemon dispatch --workspace "$test_workspace" <N>` and
   `loom-daemon cancel --workspace "$test_workspace" --issue <N>`. Record the
   sweep id from `loom-daemon status`. Never kill a child by pid.
7. **Scenarios.** Create issues with the start labels of section 3.4 and wait
   until the labels read back.
   - **Scenario 1:** create the issue, dispatch, and let it hand back. Record
     the Curator outcome (the deferral reason). In the child's log, verify
     that the sweep took the release route and exited before dispatching a Builder.
   - **Scenario 2 reuses scenario 1's issue.** Do not create a new one. Comment
     the reproduction on that same issue, confirm the labels read back as the
     end of scenario 1, wait out any dispatch backoff the daemon reported for
     it after scenario 1 (`loom-daemon status` or the `sweep_registry:` log line
     naming the retry time; a dispatch inside the backoff is refused, which is
     a deviation to note only if the backoff has elapsed), then dispatch again.
     Record the Curator outcome and that a Builder started.
   - **Scenario 3:** a fresh never-approved `loom:triage` issue. As scenario 1.
   - **Scenario 4:** a fresh `loom:curated` + `loom:issue` issue. Record that
     Curator was skipped and that a Builder started.
   - For each dispatch, wait for the child to exit, then for the daemon's reap
     tick, before reading the final point. In scenarios 2 and 4 record the
     Builder start first (the sweep writes `builder-done` after successful PR
     creation, `sweep-wave-lifecycle.md:496-499`, so its absence early is not a
     failure), and only then optionally cancel. Note for each whether the exit
     was natural or followed a cancel: a cancel changes labels and leases by
     its own path and is not evidence about the hand-back.
8. **Record, at each of the three points** (after the flip, after the child
   exits, after the reap), per dispatch:
   - labels: `gh issue view <N> --repo "$TEST_REPO" --json labels --jq '[.labels[].name]|sort'`;
   - flip timing: `gh api repos/$TEST_REPO/issues/<N>/events --paginate`
     filtered to the `loom:issue` and `loom:building` label events;
   - lease comments: `gh api repos/$TEST_REPO/issues/<N>/comments --jq`
     over bodies starting with `<!-- loom:lease`;
   - claim guard: `(cd "$test_workspace" && loom-daemon forge check-claim <N>)`,
     exit code and token. Which token is expected depends on the point: an
     observer reading right after the flip sees `BUILDING` for a claimed issue
     that still carries `loom:triage`, so that is not a deviation; `TRIAGE` is
     expected only after the hand-back (scenarios 1 and 3);
   - checkpoint: `(cd "$test_workspace" && test -x ./.loom/scripts/sweep-checkpoint.sh && ./.loom/scripts/sweep-checkpoint.sh read <N>)`
     (absent after a hand-back; an unrunnable script is an error in the run,
     not an absent checkpoint);
   - Builder start (scenarios 2 and 4): capture the child's Builder invocation
     for this issue and sweep before any cancellation. This works with a custom
     worktree root and before the completion checkpoint exists;
   - daemon: the sandbox `daemon.log` lines matching `sweep_registry:` for
     the issue, `loom-daemon quarantine list`, and the child's log path.
9. **Afterwards.** Recheck the recorded PID file and process start time before
   stopping the daemon. Keep the supervisor flags and sandbox label from step 5.

   ```bash
   [[ $(cat "$sandbox_pid_file") == "$sandbox_pid" ]] || exit 1
   [[ $(ps -p "$sandbox_pid" -o lstart=) == "$started_at" ]] || exit 1
   LOOM_PID_FILE="$sandbox_pid_file" "$test_workspace/.loom/scripts/cli/loom-daemon-stop.sh" || exit 1
   if kill -0 "$sandbox_pid" 2>/dev/null; then
     echo "Sandbox PID $sandbox_pid still exists after stop" >&2
     exit 1
   fi
   live_state_sandbox_assert_untouched || exit 1
   ```

   Add the observations to section 6 after the stop and snapshot checks pass.

Pass is the end state of section 3.4 for each scenario. A matching
`loom:lease-yield` comment with the lease released is required for each of the
two hand-backs (the end of scenarios 1 and 3), and not for a dispatch whose
Builder is still running and still owns its lease (scenarios 2 and 4). For a
deviation, file an issue with `./.loom/scripts/create-issue.sh` labelled
`loom:triage` and naming `--repo` for the repository intended (this one, not
`$TEST_REPO`), carrying the labels, lease state and daemon log lines observed,
and name it on #16622.

## 5. Deviations filed

None. No live observation was made in this pass, and the two items in section
3.5 are predictions from the source, not observations.

## 6. Live observations

Empty. To be filled from the run in section 4, one subsection per scenario:
commands, labels at each point, yield comments, checkpoint, daemon log lines.
