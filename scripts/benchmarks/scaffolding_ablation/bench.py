#!/usr/bin/env python3
"""Repeatable role-prompt benchmark (#17719): the one entry point for the ablation harness.

    bench.py plan   --set small|full [filters]   dry run: cells, trial count, expected quota
    bench.py run    --set small|full [filters]   run the plan and write one result file
    bench.py compare A.json B.json               side-by-side report; "not enough runs" below threshold

`plan` imports no suite runner and calls no model. `run` reuses the existing tasks, graders
and trial runners unchanged; a failing grader or crashed runner becomes a void record with
a reason instead of stopping the batch.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import dataclasses
import datetime as dt
import importlib
import os
import pathlib
import sys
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
}
DEFAULT_REFERENCE = HERE / "results" / "december-2026-08.json"
DEFAULT_REPEATS = 3
DEFAULT_WORKERS = 6
CODEX_PROFILE_RETRIES = 5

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
    subscription), else None. The next runner call takes the next profile."""
    if trial.cell.runtime != "codex" or not isinstance(raw, dict):
        return None
    tel = raw.get("telemetry") if isinstance(raw.get("telemetry"), dict) else {}
    if tel.get("status") == "runner_error" and tel.get("account"):
        return {k: tel.get(k) for k in ("account", "exit_code", "wall_s", "stderr_tail")}
    return None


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


def run_batch(batch: dict[str, Any], trials: list[Trial], workers: int, out_path: pathlib.Path, log=print) -> dict[str, Any]:
    """Run every trial, rewriting the result file after each one. Never raises per trial."""
    write_batch(out_path, batch)
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        futures = {pool.submit(run_trial, trial): trial for trial in trials}
        for done, fut in enumerate(concurrent.futures.as_completed(futures), start=1):
            trial = futures[fut]
            try:
                rec = fut.result()
            except KeyboardInterrupt:
                batch["interrupted"] = True
                for pending in futures:
                    pending.cancel()
                break
            except Exception as exc:
                rec = normalize_trial(trial, {}, now_utc(), void_reason="harness_exception", error=repr(exc))
            batch["trials"].append(rec)
            write_batch(out_path, batch)
            detail = f" ({rec['void_reason']})" if rec["void"] else f" passed={rec['passed']} score={rec['score']}"
            detail += f" retries={len(rec['attempts'])}" if rec["attempts"] else ""
            log(f"[{done}/{len(trials)}] {rec['trial_id']} -> {rec['status']}{detail} ctx_in={rec['tokens_in']:,} wall={rec['wall_s']}s")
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


def cmd_run(args: argparse.Namespace) -> int:
    cells, filters = selected(args)
    trials = plan_trials(cells, args.repeats)
    out_path = pathlib.Path(args.out) if args.out else HERE / "results" / f"{args.set}-{dt.datetime.now(dt.timezone.utc):%Y-%m-%d}.json"
    if out_path.exists() and not args.overwrite:
        print(f"error: {out_path} exists; pass --overwrite or --out <path>", file=sys.stderr)
        return 2
    metadata = collect_metadata()
    batch = new_batch(out_path.stem, args.set, args.repeats, args.workers, filters, cells, metadata)
    batch["scrubbed_env"] = scrub_parent_session_env()
    print(f"Running {len(trials)} trials over {len(cells)} cells with workers={args.workers} -> {out_path}", flush=True)
    run_batch(batch, trials, args.workers, out_path)
    batch["complete"] = "interrupted" not in batch
    batch["finished_utc"] = now_utc()
    write_batch(out_path, batch)
    measured = [t for t in batch["trials"] if not t["void"]]
    print(
        f"Recorded {len(batch['trials'])} of {len(trials)} trials "
        f"({len(measured)} measured, {sum(1 for t in measured if t['passed'])} passed, "
        f"{len(batch['trials']) - len(measured)} void) -> {out_path}"
    )
    return 0 if batch["complete"] else 130


def cmd_compare(args: argparse.Namespace) -> int:
    report = build_report(load_batch(pathlib.Path(args.a)), load_batch(pathlib.Path(args.b)), args.min_runs)
    print(render_json(report) if args.json else render_markdown(report), end="")
    return 0


def _add_selection(ap: argparse.ArgumentParser) -> None:
    ap.add_argument("--set", choices=("small", "full"), default="small", help="cell set (default: small)")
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
