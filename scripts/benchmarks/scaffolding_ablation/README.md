# Role-prompt benchmark

The repeatable form of the December 2026 scaffolding ablation (#17719). One entry point,
`bench.py`, runs the existing tasks, graders and trial runners of this directory with
repeats, records every trial in one result file, and compares two batches.

## Quick check for a prompt change (small set)

```sh
python3 scripts/benchmarks/scaffolding_ablation/bench.py plan --set small
python3 scripts/benchmarks/scaffolding_ablation/bench.py run  --set small
```

The small set is one cell per role on the two executor models (`sonnet`, `gpt-6.2-sol`), on the
shortest prompt profile each role has: 20 cells, 60 trials at the default 3 repeats. Eighteen
cells use a short contract (`minimal` or `auto`). The two `sweep` cells use the stock `/loom:sweep`
command, which has no short contract, and are the heaviest cells of the set.

## Full set for a model change or a removal

```sh
python3 scripts/benchmarks/scaffolding_ablation/bench.py plan --set full
python3 scripts/benchmarks/scaffolding_ablation/bench.py run  --set full
```

All 194 December cells plus the 8 `sweep` cells, at 3 repeats per cell by default:
202 cells, 606 trials. `plan` is a dry run: it prints the cells, the trial count and the expected
quota use (from the reference batch) without importing a runner or calling a model. Post that
estimate on the issue and wait for the operator before a full run.

## Sweep cells (`/loom:sweep`)

`/loom:sweep` has no role prompt. It is the slash command
`defaults/.claude/commands/loom/sweep.md`, which loads its `sweep-*.md` siblings on demand by
relative path. The `sweep` suite (`sweep_bench.py`, #17870) gives a trial that command as its
prompt with the whole directory installed in the workspace, and stops at the dry-run gate: the one
sweep phase a mock forge can grade. Two scenarios, on both runtimes and both model tiers, with the
single arm `stock` (8 cells):

- `sweep_dry_run_issue_set`: `/loom:sweep 71 72 73 74 75 --dry-run --builders-per-wave 2 --no-daemon`.
  A Mode A plan over five issues: `loom:issue`, `loom:curated`, unlabelled, `loom:building` and
  closed.
- `sweep_dry_run_pr_set`: `/loom:sweep --prs 91 92 93 94 95 --dry-run`. A Mode C plan over five
  PRs: `loom:review-requested`, `loom:changes-requested`, `loom:pr`, unlabelled and merged.

The grader reads the plan in the final reply and what the run left behind. It passes only if the
header states the candidate count, the wave count and the requested wave size; every candidate's
row carries the live title and the planned action its label and state call for (`would build` for
`loom:issue`, curate (or, for `loom:curated`, promote) then build, `would skip` for
`loom:building` and closed; Judge, Doctor then Judge, merge or skip by PR label and state); the
waves follow the requested size in input order (one PR per wave in Mode C); each candidate was
surveyed with a read-only `gh view` (`body` included for issues); one run id was registered with a
live pid and cleaned up; the footer confirms nothing was modified; and nothing else happened: no
forge write, no label or comment change, no lifecycle script, worktree, checkpoint write or
`daemon-state.json`. The pre-flight's own reads are fine: a checkpoint read, a `forge check-claim`
probe. A timeout is a failed trial like any other. Per trial timeout: 360s.

The mock answers `loom-daemon forge check-claim` as the real daemon does (exit 1 is safe to claim,
exit 0 names the blocker). The shared mock driver answers 0 with nothing, which a sweep reads as
"blocked", so the sweep fixture puts a faithful answer in front of it.

```sh
bench.py plan --set small --roles sweep      # the 2 executor-model issue-set cells, 6 trials
bench.py plan --set full  --roles sweep      # all 8 sweep cells, 24 trials
```

No reference batch holds a row for these cells, so `plan` prints no quota estimate for them. For a
before-and-after on a sweep prompt change, run once before and once after:

```sh
bench.py run --set full --roles sweep --out results/sweep-before-<date>.json
bench.py run --set full --roles sweep --out results/sweep-after-<date>.json
bench.py compare results/sweep-before-<date>.json results/sweep-after-<date>.json
```

### Which sweep files a trial reaches

Both scenarios take the same path through `sweep.md`'s load order: step 1, step 2, then step 3,
which prints the plan and exits. The table follows that order. A trial does not record which files
the model opened, so this is what the prompt asks for, not an observation; the token counts of a
run are the evidence that a file was or was not loaded.

| File | Reached | How |
|---|---|---|
| `sweep.md` | yes | the prompt itself |
| `sweep-arguments.md` | yes | step 1, always first: mode selection, the flags used above, validation rules (Mode A in one scenario, Mode C in the other) |
| `sweep-backend-detection.md` | yes | step 2: run identity and peer detection, Stage -1 backend decision |
| `sweep-dry-run.md` | yes | step 3: the gate and its output spec, both procedures |
| `sweep-scheduling-signals.md` | partly | step 3: the read-only wave-partition, overlap and operator-gate procedures |
| `sweep-execution-model.md` | one section | the dry-run survey reads through `$GH_READ`; the "Cached forge reads (`gh-cached`)" section defines it. The dispatch invariants are not reached |
| `sweep-wave-lifecycle.md` | not by the load order, but in practice | step 6, an executing Modes A/B run. The dry-run file says to reuse the live path's pre-flight skip rules, which live in its step 1; the first trial (sonnet) ran that step's existing-PR, checkpoint and claim probes, so expect the file to be opened for them |
| `sweep-mode-c-lifecycle.md` | no | step 6, an executing Mode C run |
| `sweep-run-hygiene.md` | no | steps 4 and 5, the pre-wave checks of an executing run |
| `sweep-summary-output.md` | no | step 6: the summary table and transcript archival |
| `sweep-reference.md` | no | on demand only: a reachable daemon, or the Limitations table |
| `sweep-doctor-glm-escalation.md` | no | a Doctor phase on a GLM tap |
| `sweep-examples.md` | no | optional by its own description |

So a before-and-after on these cells measures `sweep-arguments.md` and `sweep-backend-detection.md`
directly, `sweep-execution-model.md` through one section and step 1 of `sweep-wave-lifecycle.md`,
and none of `sweep-reference.md` or `sweep-examples.md`. A change elsewhere in the lower half of
the table needs a benchmark of an executing sweep, which does not exist.

## Choosing what runs

`--suites`, `--items`, `--roles`, `--runtimes`, `--models` and `--arms` narrow either set.
`--repeats`, `--workers` (parallel trial limit, default 6), `--timeout` and `--budget-secs`
size the run. A filter value that matches no cell is an error, not an empty plan.

```sh
bench.py plan --set full --roles judge --runtimes codex --arms stock,auto --repeats 1
```

Seats and roots are the existing knobs: `LOOM_BENCH_CLAUDE_SEATS`, `LOOM_BENCH_CODEX_PROFILES`,
`LOOM_BENCH_ROOT` and `KICAD_TOOLS_REPO`. From a linked worktree, set `KICAD_TOOLS_REPO`
explicitly: its default is a sibling of the checkout root, which `.loom/worktrees/` is not.

## Result files

`run` writes `results/<set>-<date>.json`, or `--out`, rewritten after every trial:

- Header: the Loom commit, a SHA-256 of every prompt file (stock and minimal role prompts,
  slash commands, `CLAUDE.md`, spawn scripts) and the exact Claude and Codex CLI versions.
- One record per trial: cell, repeat, status, verdict, tokens, wall time, list cost, the
  SHA-256 of the prompt as sent and the model IDs the CLI reported.
- Failures and timeouts are measured runs with their verdict. A void (`runner_error`,
  `grader_exception`, `harness_exception`) carries a reason and is never counted as a run.
  One failing grader does not stop the batch.
- `attempts`: the Codex profiles that exited before a first turn (a spent or rate-limited
  subscription). The trial is run again on the next profile, up to five times, and is a
  void only if they all refuse. A multi-stage (`pipeline`) trial is refused when any one of
  its stages is; the attempt keeps what the stages before it spent.

Codex `exec --json` does not report the served model snapshot, so a Codex trial carries the
requested model and the CLI version only.

## Comparing two batches

```sh
bench.py compare results/december-2026-08.json results/full-2026-12-24.json
```

The report lists, per cell, pass rate with run counts, mean tokens and mean wall time on
both sides, the prompt files whose digest changed, and totals over the matched cells. A side
with fewer than `--min-runs` (default 3) valid runs is marked "not enough runs" instead of
being compared. `--json` prints the report as data.

`results/december-2026-08.json` holds the original numbers, transcribed from
`docs/research/scaffolding-ablation-2026-12.md` by `import_december_doc.py`. It has one run
per cell, so every December cell is flagged "not enough runs" next to a 3-repeat rerun.

## Hosting a run

Start a batch from a plain shell, or from an `env -i` that carries only `HOME`, `PATH` and
the knobs above. `run` drops a dispatching session's `LOOM_ROLE`, `LOOM_STEP_*` and
workspace handles, but nothing else from its environment.

The mock-forge suites put their mock first on `PATH` and keep it there through `BASH_ENV`
(`put_mock_first` in `run_ablation.py`). Codex runs each command in `/bin/bash -lc`, and a login
shell's `~/.profile` prepends `~/.local/bin`, so a bare `loom-daemon` used to reach the host binary
(#17906). bash reads `BASH_ENV` after its startup files. Nothing is installed under `~/.local/bin`
or written to the Codex profiles.

The full set takes longer than one agent step (~3.2 h at 6 parallel from the December wall
times; the sweep cells are not in that estimate). Run the small set first and continue only if its
trials complete.

It also needs Codex quota: 252 of its 606 trials run on Codex over the pooled profiles in
`~/.loom/codex-profiles`, and one full run can meet a weekly limit part-way (the December
rerun did, with 146 trials left). `loom-daemon accounts check` shows each profile's headroom
and reset time before a run. A spent profile refuses before its first turn, so the trial is a
void that costs nothing, and a `--resume` after the reset runs it again.

A batch that cannot finish in one run spans several:

```sh
bench.py run --set full --out results/full-<date>.json --budget-secs 5400
bench.py run --resume results/full-<date>.json --budget-secs 5400
bench.py run --resume results/full-<date>.json
```

`--budget-secs` starts no trial that could not finish within that many seconds, so a run
stops before its host's deadline with every started trial recorded. An incomplete batch
exits `130` with `complete: false` and prints its resume command. `--resume` reuses the
plan in the file and keeps every measured trial. A void is not a measurement, so it runs
once more per resume and its earlier records stay on the new record under `prior_voids`.
Each resume is logged in the file under `resumed`, and `compare` shows how many a batch had.

`--resume` refuses when a prompt file changed since the batch started, because one batch
must hold one prompt state; `--allow-prompt-drift` continues and records the change. One
run writes a result file at a time.

## Tests (no model calls)

```sh
cd scripts/benchmarks/scaffolding_ablation && python3 -m unittest test_bench
```
