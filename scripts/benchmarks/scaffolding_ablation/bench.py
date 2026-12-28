#!/usr/bin/env python3
"""Repeatable role-prompt benchmark (#17719): the one entry point for the ablation harness.

    bench.py plan   --set small|full [filters]   dry run: cells, trial count, expected quota
    bench.py run    --set small|full [filters]   run the plan and write one result file
    bench.py run    --resume RESULT.json         continue an incomplete batch where it stopped
    bench.py compare A.json B.json               side-by-side report; "not enough runs" below threshold

`plan` imports no suite runner and calls no model. `run` reuses the existing tasks, graders
and trial runners unchanged; a failing grader or crashed runner becomes a void record with
a reason instead of stopping the batch. `--budget-secs` stops a run before its deadline and
`--resume` finishes it later without repeating a trial that was measured.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import dataclasses
import datetime as dt
import fcntl
import hashlib
import importlib
import os
import pathlib
import sys
import tempfile
import time
from collections.abc import Callable
from typing import Any

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from bench_cells import Cell, Filters, Trial, plan_trials, select_cells, set_cells  # noqa: E402
from bench_compare import DEFAULT_MIN_RUNS, build_report, group_by_cell, render_json, render_markdown  # noqa: E402
from bench_results import (  # noqa: E402
    collect_metadata,
    load_batch,
    new_batch,
    normalize_trial,
    now_utc,
    write_batch,
)

# suite -> (harness module, trial runner). A runner takes (spec, timeout_s) and returns
# its own record after setup -> agent run -> held-out grade.
RUNNERS = {
    "ablation": ("run_ablation", "execute_one"),
    "role_fidelity": ("role_fidelity_bench", "run_one"),
    "hard": ("hard_ablation_bench", "run_one"),
    "pipeline": ("pipeline_unhobbling_bench", "run_pipeline_trial"),
    "remaining_roles": ("remaining_roles_bench", "execute_one"),
    "step_outcome": ("step_outcome_bench", "execute_one"),
    "sweep": ("sweep_bench", "execute_one"),
}
DEFAULT_REFERENCE = HERE / "results" / "december-2026-08.json"
DEFAULT_SET = "small"
DEFAULT_REPEATS = 3
DEFAULT_WORKERS = 6
CODEX_PROFILE_RETRIES = 5
SELECTION_FLAGS = ("suites", "items", "roles", "runtimes", "models", "arms")

_RUNNER_CACHE: dict[str, Any] = {}

# State of a dispatching Loom session. Trials must not inherit it: spawn-claude.sh derives
# the child's reply role and budget signals from it, and a plain shell (the December runs)
# has none of it set.
PARENT_SESSION_ENV = (
    "CLAUDECODE",
    "CLAUDE_PID",
    "LOOM_AGENT_SESSION_PID",
    "LOOM_DAEMON_BIN",
    "LOOM_DAEMON_SELF_BIN",
    "LOOM_RESUME_SESSION_STORE",
    "LOOM_ROLE",
    "LOOM_STEP_DEADLINE_UTC",
    "LOOM_STEP_STARTED_UTC",
    "LOOM_STEP_TIMEOUT_SECS",
    "LOOM_SWEEP_CLAIM_OWNED",
    "LOOM_SWEEP_ID",
    "LOOM_SWEEP_LEASE_RENEW_DISPATCHED",
    "LOOM_WORKSPACE",
    "LOOM_WORKTREE_PATH",
)


def scrub_parent_session_env() -> list[str]:
    """Drop the dispatching session's state from this process; return the names removed."""
    return [name for name in PARENT_SESSION_ENV if os.environ.pop(name, None) is not None]


def runner_for(suite: str) -> Any:
    if suite not in _RUNNER_CACHE:
        module, func = RUNNERS[suite]
        _RUNNER_CACHE[suite] = getattr(importlib.import_module(module), func)
    return _RUNNER_CACHE[suite]


def refused_codex_profile(trial: Trial, raw: Any) -> dict[str, Any] | None:
    """The Codex profile that exited before its first turn (a spent or rate-limited
    subscription), else None. The next runner call takes the next profile. A multi-stage
    trial is refused when any one of its stages is, and the attempt keeps what the stages
    before it spent."""
    if trial.cell.runtime != "codex" or not isinstance(raw, dict):
        return None
    tel = raw.get("telemetry") if isinstance(raw.get("telemetry"), dict) else {}
    stages = tel.get("stages") if isinstance(tel.get("stages"), list) else [tel]
    refused = next((s for s in stages if isinstance(s, dict) and s.get("status") == "runner_error" and s.get("account")), None)
    if refused is None:
        return None
    attempt = {k: refused.get(k) for k in ("account", "exit_code", "wall_s", "stderr_tail")}
    if refused is not tel:
        attempt.update(role=refused.get("role"), wall_s=tel.get("wall_s"), tokens_in=int(tel.get("total_context_input_tokens") or 0), list_cost_usd=float(tel.get("list_cost_usd") or 0.0))
    return attempt


def run_trial(trial: Trial) -> dict[str, Any]:
    started = now_utc()
    attempts: list[dict[str, Any]] = []
    while True:
        try:
            raw = runner_for(trial.cell.suite)(trial.cell.spec(), trial.cell.timeout_s)
        except KeyboardInterrupt:
            raise
        except Exception as exc:
            return normalize_trial(trial, {}, started, void_reason="harness_exception", error=f"{type(exc).__name__}: {exc}"[-600:], attempts=attempts)
        refused = refused_codex_profile(trial, raw) if len(attempts) < CODEX_PROFILE_RETRIES else None
        if refused is None:
            return normalize_trial(trial, raw, started, attempts=attempts)
        attempts.append(refused)


@contextlib.contextmanager
def run_lock(out_path: pathlib.Path):
    """One writer per result file. The lock is held by the OS for an open descriptor, so a
    run that is killed releases it and leaves no stale lock behind."""
    key = hashlib.sha256(str(out_path.resolve()).encode("utf-8")).hexdigest()[:16]
    with open(pathlib.Path(tempfile.gettempdir()) / f"loom-bench-{key}.lock", "a") as fh:
        try:
            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            raise ValueError(f"{out_path} is being written by another run") from None
        yield


def run_batch(
    batch: dict[str, Any],
    trials: list[Trial],
    workers: int,
    out_path: pathlib.Path,
    log=print,
    budget_secs: int | None = None,
    clock: Callable[[], float] | None = None,
    prior_voids: dict[str, list[dict[str, Any]]] | None = None,
) -> dict[str, Any]:
    """Run every trial given, rewriting the result file after each one. Never raises per trial.

    At most `workers` trials run at once. Under `budget_secs` a trial starts only while
    `elapsed + timeout_s` still fits, so every started trial also finishes and the batch
    stops with `stopped: "budget"`, ready for `--resume`. Ctrl-C stops new trials too and
    records the ones already running. `prior_voids` maps a trial to the void records an
    earlier run of this batch left for it; they are kept on the new record.
    """
    clock = clock or time.monotonic
    total = len(batch["trials"]) + len(trials)

    def finish(trial: Trial, rec: dict[str, Any]) -> None:
        if prior_voids and trial.trial_id in prior_voids:
            rec["prior_voids"] = prior_voids[trial.trial_id]
        batch["trials"].append(rec)
        write_batch(out_path, batch)
        detail = f" ({rec['void_reason']})" if rec["void"] else f" passed={rec['passed']} score={rec['score']}"
        detail += f" retries={len(rec['attempts'])}" if rec["attempts"] else ""
        log(f"[{len(batch['trials'])}/{total}] {rec['trial_id']} -> {rec['status']}{detail} ctx_in={rec['tokens_in']:,} wall={rec['wall_s']}s")

    write_batch(out_path, batch)
    started = clock()
    queue = iter(trials)
    running: dict[concurrent.futures.Future, Trial] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        stop = False
        while True:
            try:
                while not stop and len(running) < workers:
                    trial = next(queue, None)
                    if trial is None:
                        stop = True
                        break
                    if budget_secs is not None and clock() - started + trial.cell.timeout_s > budget_secs:
                        batch["stopped"] = "budget"
                        log(f"budget of {budget_secs}s spent: not starting {trial.trial_id} (timeout {trial.cell.timeout_s}s would overrun)")
                        stop = True
                        break
                    running[pool.submit(run_trial, trial)] = trial
                if not running:
                    break
                done, _ = concurrent.futures.wait(running, return_when=concurrent.futures.FIRST_COMPLETED)
                for fut in done:
                    trial = running.pop(fut)
                    try:
                        rec = fut.result()
                    except KeyboardInterrupt:
                        raise
                    except Exception as exc:
                        rec = normalize_trial(trial, {}, now_utc(), void_reason="harness_exception", error=repr(exc))
                    finish(trial, rec)
            except KeyboardInterrupt:
                batch["interrupted"] = True
                stop = True
    batch["trials"].sort(key=lambda t: t["trial_id"])
    return batch


def _split(value: str | None) -> list[str]:
    return [v.strip() for v in (value or "").split(",") if v.strip()]


def selected(args: argparse.Namespace) -> tuple[list[Cell], Filters]:
    filters = Filters(
        suites=frozenset(_split(args.suites)),
        items=frozenset(_split(args.items)),
        roles=frozenset(_split(args.roles)),
        runtimes=frozenset(_split(args.runtimes)),
        models=frozenset(_split(args.models)),
        arms=frozenset(_split(args.arms)),
    )
    cells = select_cells(set_cells(args.set), filters)
    if args.timeout:
        cells = [dataclasses.replace(c, timeout_s=args.timeout) for c in cells]
    return cells, filters


def _reference_stats(reference: dict[str, Any] | None, cell: Cell) -> dict[str, Any] | None:
    if reference is None:
        return None
    valid = [t for t in group_by_cell(reference["trials"]).get(cell.key, []) if not t.get("void")]
    if not valid:
        return None
    n = len(valid)
    return {k: sum(float(t.get(k) or 0.0) for t in valid) / n for k in ("tokens_in", "wall_s", "list_cost_usd")}


def cmd_plan(args: argparse.Namespace) -> int:
    cells, _ = selected(args)
    trials = plan_trials(cells, args.repeats)
    reference = None
    if args.reference and pathlib.Path(args.reference).is_file():
        reference = load_batch(pathlib.Path(args.reference))
    per_run = [(cell, _reference_stats(reference, cell)) for cell in cells]
    repeats = args.repeats

    print(f"set={args.set} repeats={repeats} workers={args.workers} -> {len(cells)} cells, {len(trials)} trials")
    print("dry run: no suite runner is imported and no model is called")
    if cells and any(c.timeout_s != cells[0].timeout_s for c in cells):
        print("per-cell timeouts: " + ", ".join(f"{s}={t}s" for s, t in sorted({(c.suite, c.timeout_s) for c in cells})))
    else:
        print(f"timeout={cells[0].timeout_s}s per trial" if cells else "no cells")
    print()
    print("Cell                                                                   timeout  x   ref ctx_in/run  ref wall s/run  ref $/run")
    for cell, stats in per_run:
        est = (
            f"{stats['tokens_in']:>15,.0f}  {stats['wall_s']:>14,.1f}  {stats['list_cost_usd']:>9,.4f}"
            if stats
            else f"{'-':>15}  {'-':>14}  {'-':>9}"
        )
        print(f"{cell.key:<70} {cell.timeout_s:>6}s {repeats:>3}  {est}")

    covered = [s for _, s in per_run if s is not None]
    print()
    if reference is None:
        print("Expected quota use: unknown (no reference batch; pass --reference <result.json> to estimate).")
    elif not covered:
        print("Expected quota use: unknown (the reference batch covers none of these cells).")
    else:
        ctx = sum(s["tokens_in"] for s in covered) * repeats
        wall = sum(s["wall_s"] for s in covered) * repeats
        cost = sum(s["list_cost_usd"] for s in covered) * repeats
        print(f"Expected quota use, from {len(covered)} of {len(cells)} cells with a row in {pathlib.Path(args.reference).name}:")
        print(f"  context input tokens ~ {ctx:,.0f}")
        print(f"  list-equivalent cost  ~ ${cost:,.2f}")
        print(f"  wall clock            ~ {wall:,.0f} s serial, ~ {wall / max(1, args.workers):,.0f} s at {args.workers} parallel")
    return 0


def _cells_of(batch: dict[str, Any]) -> list[Cell]:
    return [Cell(c["suite"], c["item"], c["runtime"], c["model"], c["tier"], c["arm"], c["timeout_s"], tuple(c["roles"])) for c in batch["cells"]]


def _prompt_drift(before: dict[str, Any], after: dict[str, Any]) -> list[str]:
    """Prompt files whose digest differs between the batch header and this checkout."""
    return sorted(n for n in set(before) | set(after) if (before.get(n) or {}).get("sha256") != (after.get(n) or {}).get("sha256"))


def _without_details(record: dict[str, Any]) -> dict[str, Any]:
    """A void record without its telemetry and grade, small enough to keep as history."""
    return {k: v for k, v in record.items() if k not in ("telemetry", "grade", "prior_voids")}


def _resume(args: argparse.Namespace, out_path: pathlib.Path) -> tuple[dict[str, Any], list[Trial], dict[str, list[dict[str, Any]]], list[str]]:
    """The batch in `out_path` with the trials still to run: every planned trial that has no
    measured record. A void is not a measurement, so it runs once more per resume and its
    earlier records are kept on the new one."""
    batch = load_batch(out_path)
    repeats = batch["config"]["repeats"]
    foreign = [f"--{flag}" for flag in SELECTION_FLAGS if getattr(args, flag)]
    foreign += [
        flag
        for flag, differs in (
            ("--repeats", args.repeats not in (DEFAULT_REPEATS, repeats)),
            ("--set", args.set not in (DEFAULT_SET, batch["set"])),
            ("--timeout", args.timeout),
            ("--out", args.out),
            ("--overwrite", args.overwrite),
        )
        if differs
    ]
    if foreign:
        raise ValueError(f"--resume takes the plan from {out_path} (set {batch['set']}, repeats {repeats}); drop {', '.join(foreign)}")
    metadata = collect_metadata()
    drifted = _prompt_drift(batch.get("prompt_files") or {}, metadata["prompt_files"])
    if drifted and not args.allow_prompt_drift:
        raise ValueError(
            f"{len(drifted)} prompt file(s) changed since {out_path.name} was started ({', '.join(drifted[:5])}); "
            "one batch would hold two prompt states. Start a new batch, or pass --allow-prompt-drift to continue and record the change"
        )
    planned = plan_trials(_cells_of(batch), repeats)
    ids = {t.trial_id for t in planned}
    measured = {t["trial_id"]: t for t in batch["trials"] if not t.get("void")}
    prior = {t["trial_id"]: [_without_details(t), *t.get("prior_voids", [])] for t in batch["trials"] if t.get("void")}
    batch["trials"] = [measured[t.trial_id] for t in planned if t.trial_id in measured] + [t for t in batch["trials"] if t["trial_id"] not in ids]
    todo = [t for t in planned if t.trial_id not in measured]
    batch.setdefault("resumed", []).append(
        {
            "utc": now_utc(),
            "loom_commit": metadata["loom_commit"],
            "loom_commit_dirty": metadata["loom_commit_dirty"],
            "tooling": metadata["tooling"],
            "workers": args.workers,
            "budget_secs": args.budget_secs,
            "prompt_files_changed": drifted,
            "kept": len(measured),
            "rerun_voids": sum(1 for t in todo if t.trial_id in prior),
            "to_run": len(todo),
        }
    )
    return batch, todo, prior, drifted


def cmd_run(args: argparse.Namespace) -> int:
    if args.budget_secs is not None and args.budget_secs < 1:
        print("error: --budget-secs must be >= 1", file=sys.stderr)
        return 2
    out_path = (
        pathlib.Path(args.resume or args.out)
        if (args.resume or args.out)
        else HERE / "results" / f"{args.set}-{dt.datetime.now(dt.timezone.utc):%Y-%m-%d}.json"
    )
    with run_lock(out_path):
        if args.resume:
            batch, trials, prior, drifted = _resume(args, out_path)
            if not trials:
                print(f"{out_path} has a record for every planned trial ({len(batch['trials'])} of {batch['planned_trials']}); nothing to run.")
                if not batch.get("complete"):
                    batch.update(complete=True, finished_utc=now_utc())
                    batch.pop("interrupted", None)
                    batch.pop("stopped", None)
                    write_batch(out_path, batch)
                return 0
            rerun = sum(1 for t in trials if t.trial_id in prior)
            print(f"Resuming {out_path}: {len(batch['trials'])} recorded trials kept, {len(trials)} to run ({rerun} of them earlier voids) with workers={args.workers}", flush=True)
            if drifted:
                print(f"Prompt files changed since the batch started; recorded under \"resumed\": {', '.join(drifted)}", flush=True)
            batch["scrubbed_env"] = sorted(set(batch.get("scrubbed_env") or []) | set(scrub_parent_session_env()))
        else:
            cells, filters = selected(args)
            trials = plan_trials(cells, args.repeats)
            if out_path.exists() and not args.overwrite:
                print(f"error: {out_path} exists; pass --overwrite, --out <path> or --resume {out_path}", file=sys.stderr)
                return 2
            batch = new_batch(out_path.stem, args.set, args.repeats, args.workers, filters, cells, collect_metadata())
            prior = {}
            batch["scrubbed_env"] = scrub_parent_session_env()
            print(f"Running {len(trials)} trials over {len(cells)} cells with workers={args.workers} -> {out_path}", flush=True)
        for key in ("interrupted", "stopped"):
            batch.pop(key, None)
        run_batch(batch, trials, args.workers, out_path, budget_secs=args.budget_secs, prior_voids=prior)
        batch["complete"] = not batch.get("interrupted") and "stopped" not in batch
        if batch["complete"]:
            batch["finished_utc"] = now_utc()
        write_batch(out_path, batch)
        measured = [t for t in batch["trials"] if not t["void"]]
        print(
            f"Recorded {len(batch['trials'])} of {batch['planned_trials']} trials "
            f"({len(measured)} measured, {sum(1 for t in measured if t['passed'])} passed, "
            f"{len(batch['trials']) - len(measured)} void) -> {out_path}"
        )
        if not batch["complete"]:
            why = "budget spent" if "stopped" in batch else "interrupted"
            print(f"Incomplete ({why}): {batch['planned_trials'] - len(batch['trials'])} trials remain. Resume with: python3 {pathlib.Path(__file__).name} run --resume {out_path.resolve()} [--budget-secs N]")
        return 0 if batch["complete"] else 130


def cmd_compare(args: argparse.Namespace) -> int:
    report = build_report(load_batch(pathlib.Path(args.a)), load_batch(pathlib.Path(args.b)), args.min_runs)
    print(render_json(report) if args.json else render_markdown(report), end="")
    return 0


def _add_selection(ap: argparse.ArgumentParser) -> None:
    ap.add_argument("--set", choices=("small", "full"), default=DEFAULT_SET, help=f"cell set (default: {DEFAULT_SET})")
    ap.add_argument("--suites", help="comma list of suites")
    ap.add_argument("--items", help="comma list of tasks/scenarios")
    ap.add_argument("--roles", help="comma list of roles to keep")
    ap.add_argument("--runtimes", help="comma list: claude, codex")
    ap.add_argument("--models", help="comma list of models, e.g. sonnet or codex/gpt-6.2-sol")
    ap.add_argument("--arms", help="comma list of prompt profiles/arms, e.g. minimal,stock")
    ap.add_argument("--repeats", type=int, default=DEFAULT_REPEATS, help=f"trials per cell (default: {DEFAULT_REPEATS})")
    ap.add_argument("--workers", type=int, default=DEFAULT_WORKERS, help=f"parallel trial limit (default: {DEFAULT_WORKERS})")
    ap.add_argument("--timeout", type=int, default=None, help="override the per-suite trial timeout, seconds")


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="command", required=True)

    p = sub.add_parser("plan", help="dry run: planned cells, trial count, expected quota")
    _add_selection(p)
    p.add_argument("--reference", default=str(DEFAULT_REFERENCE), help="result file used for the quota estimate")
    p.set_defaults(func=cmd_plan)

    r = sub.add_parser("run", help="run the plan and write one result file")
    _add_selection(r)
    r.add_argument("--out", help=f"result file (default: results/<set>-<date>.json under {HERE.name}/)")
    r.add_argument("--overwrite", action="store_true")
    r.add_argument("--resume", metavar="RESULT.json", help="continue this incomplete batch in place: its plan is reused and every measured trial is kept")
    r.add_argument("--budget-secs", type=int, default=None, help="start no trial that could not finish within this many seconds (default: no limit)")
    r.add_argument("--allow-prompt-drift", action="store_true", help="with --resume: continue although prompt files changed since the batch started; the change is recorded")
    r.set_defaults(func=cmd_run)

    c = sub.add_parser("compare", help="compare two result files")
    c.add_argument("a")
    c.add_argument("b")
    c.add_argument("--min-runs", type=int, default=DEFAULT_MIN_RUNS, help=f"valid runs a cell needs (default: {DEFAULT_MIN_RUNS})")
    c.add_argument("--json", action="store_true", help="machine-readable report")
    c.set_defaults(func=cmd_compare)

    args = ap.parse_args(argv)
    if getattr(args, "workers", 1) < 1:
        ap.error("--workers must be >= 1")
    try:
        return args.func(args)
    except BrokenPipeError:
        os.dup2(os.open(os.devnull, os.O_WRONLY), sys.stdout.fileno())
        return 0
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
