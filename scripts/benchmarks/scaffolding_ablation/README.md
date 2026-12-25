# Role-prompt benchmark

The repeatable form of the December 2026 scaffolding ablation (#17719). One entry point,
`bench.py`, runs the existing tasks, graders and trial runners of this directory with
repeats, records every trial in one result file, and compares two batches.

## Quick check for a prompt change (small set)

```sh
python3 scripts/benchmarks/scaffolding_ablation/bench.py plan --set small
python3 scripts/benchmarks/scaffolding_ablation/bench.py run  --set small
```

The small set is one cell per role on the two executor models (`sonnet`, `gpt-6.2-sol`)
with the short prompt profile: 18 cells, 54 trials at the default 3 repeats.

## Full set for a model change or a removal

```sh
python3 scripts/benchmarks/scaffolding_ablation/bench.py plan --set full
python3 scripts/benchmarks/scaffolding_ablation/bench.py run  --set full
```

All 194 December cells, 3 repeats per cell by default (582 trials). `plan` is a dry run: it
prints the cells, the trial count and the expected quota use (from the reference batch)
without importing a runner or calling a model. Post that estimate on the issue and wait for
the operator before a full run.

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

The full set takes longer than one agent step (~3.2 h at 6 parallel from the December wall
times). Run the small set first and continue only if its trials complete.

It also needs Codex quota: 240 of its 582 trials run on Codex over the pooled profiles in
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
