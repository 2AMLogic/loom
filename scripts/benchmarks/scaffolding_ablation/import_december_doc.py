#!/usr/bin/env python3
"""Regenerate results/december-2026-08.json from the December research report (#17719).

The original numbers exist only as tables in docs/research/scaffolding-ablation-2026-12.md,
one run per cell. This converts them into a batch file so `bench.py compare` can report a
rerun next to them and `bench.py plan` can estimate quota from them. The script fails if
the tables and `bench_cells.full_cells()` disagree on any cell.

    python3 import_december_doc.py docs/research/scaffolding-ablation-2026-12.md \
        --prompt-commit c94c39a93 > results/december-2026-08.json
"""
from __future__ import annotations

import argparse
import fnmatch
import hashlib
import json
import pathlib
import re
import subprocess
import sys
from typing import Any

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from bench_cells import full_cells  # noqa: E402
from bench_results import PROMPT_FILE_GLOBS, SCHEMA  # noqa: E402
from tasks import LOOM_WT  # noqa: E402

CELLS = {c.key: c for c in full_cells()}
NUM = re.compile(r"-?\d[\d,]*(?:\.\d+)?")
SEP = re.compile(r"^\|\s*-{3,}")
KIB = re.compile(r"([\d,]+)K\b")


def cells_of(line: str) -> list[str]:
    return [c.strip().strip("*").replace("`", "").strip() for c in line.strip().strip("|").split("|")]


def num(text: str) -> float:
    m = NUM.search(text.replace("\\*", ""))
    if not m:
        raise ValueError(f"no number in {text!r}")
    return float(m.group(0).replace(",", ""))


RATIO = re.compile(r"(\d+(?:\.\d+)?)/(\d+(?:\.\d+)?)")


def ratio(text: str) -> tuple[float, float]:
    m = RATIO.search(text.replace("\\*", ""))
    if not m:
        raise ValueError(f"no score ratio in {text!r}")
    return float(m.group(1)), float(m.group(2))


def model_of(text: str) -> tuple[str, str]:
    runtime, _, model = text.partition(" ")
    return runtime, model


def arm_of(text: str) -> str:
    m = re.match(r"[A-Za-z0-9_]+", text)
    if not m:
        raise ValueError(f"no arm in {text!r}")
    return m.group(0)


def record(
    suite: str,
    item: str,
    runtime: str,
    model: str,
    arm: str,
    score: tuple[float, float],
    tokens_in: float | None,
    wall_s: float | None,
    cost: float | None,
    *,
    checks: bool,
    tokens_out: float | None = None,
    turns: float | None = None,
) -> dict[str, Any]:
    key = f"{suite}/{item}/{runtime}/{model}/{arm}"
    cell = CELLS.get(key)
    if cell is None:
        raise ValueError(f"report row {key!r} is not a cell of the full set")
    n, d = score
    return {
        "trial_id": f"{key}/r0",
        "cell": key,
        "repeat": 0,
        "suite": cell.suite,
        "item": cell.item,
        "runtime": cell.runtime,
        "model": cell.model,
        "tier": cell.tier,
        "arm": cell.arm,
        "roles": list(cell.roles),
        "status": "ok",
        "void": False,
        "void_reason": None,
        "error": None,
        "passed": n == d,
        "score": round(n / d, 4),
        "checks_passed": int(n) if checks else None,
        "total_checks": int(d) if checks else None,
        "tokens_in": int(tokens_in) if tokens_in is not None else None,
        "tokens_out": int(tokens_out) if tokens_out is not None else None,
        "num_turns": int(turns) if turns is not None else None,
        "wall_s": wall_s,
        "list_cost_usd": cost,
        "model_reported": [],
        "prompts": [],
        "started_utc": None,
        "ended_utc": None,
        "telemetry": {},
        "grade": {},
    }


def _judge(rows: list[list[str]]) -> list[dict[str, Any]]:
    out = []
    for r in rows:
        runtime, model = model_of(r[0])
        out.append(record("ablation", "judge_defect_recall", runtime, model, arm_of(r[1]), ratio(r[2]), num(r[4]), num(r[7]), num(r[8]), checks=False, tokens_out=num(r[5]), turns=num(r[6])))
    return out


def _kicad(rows: list[list[str]]) -> list[dict[str, Any]]:
    return [record("ablation", r[0], *model_of(r[1]), arm_of(r[2]), ratio(r[3]), num(r[4]), num(r[6]), num(r[7]), checks=False, turns=num(r[5])) for r in rows]


def _anti(rows: list[list[str]]) -> list[dict[str, Any]]:
    return [record("ablation", "builder_anti_accretion", *model_of(r[0]), arm_of(r[1]), ratio(r[2]), num(r[4]), num(r[6]), num(r[7]), checks=False) for r in rows]


def _fidelity(rows: list[list[str]]) -> list[dict[str, Any]]:
    return [record("role_fidelity", r[0], *model_of(r[1]), arm_of(r[2]), ratio(r[3]), num(r[4]), num(r[6]), num(r[7]), checks=True, turns=num(r[5])) for r in rows]


def _hard(rows: list[list[str]]) -> list[dict[str, Any]]:
    return [record("hard", r[0], *model_of(r[1]), arm_of(r[2]), ratio(r[3]), num(r[4]), num(r[6]), num(r[7]), checks=True, turns=num(r[5])) for r in rows]


def _pipeline(rows: list[list[str]]) -> list[dict[str, Any]]:
    return [record("pipeline", r[0], *model_of(r[1]), r[2], ratio(r[3]), num(r[5]), num(r[6]), num(r[7]), checks=True, turns=num(r[4].split("(")[1])) for r in rows]


def _paired(suite: str, arms: tuple[str, str]) -> Any:
    def handle(rows: list[list[str]]) -> list[dict[str, Any]]:
        out = []
        for r in rows:
            for arm, text in zip(arms, r[2:2 + len(arms)]):
                if text == "n/a":
                    continue
                m_kib = KIB.search(text)
                ctx = float(m_kib.group(1).replace(",", "")) * 1000 if m_kib else None
                wall = re.search(r"([\d.]+)s", text)
                cost = re.search(r"\$([\d.,]+)", text)
                out.append(record(suite, r[0].split(" ")[0], *model_of(r[1]), arm, ratio(text), ctx, float(wall.group(1)) if wall else None, float(cost.group(1).replace(",", "")) if cost else None, checks=True))
        return out

    return handle


# (header[0], header[1], header[2], first word of header[3]) -> row handler
HANDLERS: dict[tuple[str, str, str, str], Any] = {
    ("Runtime / Model", "Arm", "Bugs Caught", "Findings"): _judge,
    ("Runtime / Model", "Arm", "Adversarial Cases", "Resulting"): _anti,
    ("Task", "Runtime / Model", "Arm", "Geometric"): _kicad,
    ("Task", "Runtime / Model", "Arm", "Score"): _hard,
    ("Scenario", "Runtime / Model", "Arm", "State-Machine"): _fidelity,
    ("Scenario", "Runtime / Model", "Arm", "Held-Out"): _pipeline,
    ("Scenario", "Runtime / Model", "stock", "minimal"): _paired("remaining_roles", ("stock", "minimal", "freehand")),
    ("Scenario", "Runtime / Model", "stock", "auto"): _paired("step_outcome", ("stock", "auto")),
}


def parse_doc(text: str) -> list[dict[str, Any]]:
    lines = text.splitlines()
    trials: list[dict[str, Any]] = []
    i = 0
    while i < len(lines) - 1:
        if lines[i].startswith("|") and SEP.match(lines[i + 1]):
            header = cells_of(lines[i])
            rows = []
            j = i + 2
            while j < len(lines) and lines[j].startswith("|"):
                rows.append(cells_of(lines[j]))
                j += 1
            handler = HANDLERS.get((*header[:3], header[3].split(" ")[0] if len(header) > 3 else ""))
            if handler:
                trials.extend(handler(rows))
            i = j
        else:
            i += 1
    return trials


def prompt_files_at(commit: str) -> tuple[str, dict[str, dict[str, Any]]]:
    """Digest the prompt files of a past commit the same way `bench_results.collect_metadata` does now."""
    def git(*args: str) -> bytes:
        return subprocess.run(["git", *args], cwd=str(LOOM_WT), capture_output=True, check=True).stdout

    names = git("ls-tree", "-r", "--name-only", commit).decode().split("\n")
    files: dict[str, dict[str, Any]] = {}
    for name in names:
        if any(fnmatch.fnmatchcase(name, pattern) for pattern in PROMPT_FILE_GLOBS):
            raw = git("cat-file", "-p", f"{commit}:{name}")
            files[name] = {"sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}
    return git("rev-parse", commit).decode().strip(), files


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("doc", help="docs/research/scaffolding-ablation-2026-12.md")
    ap.add_argument("--prompt-commit", default="", help="commit whose prompt files are digested in the header")
    ap.add_argument("--out", default="-")
    args = ap.parse_args(argv)

    trials = parse_doc(pathlib.Path(args.doc).read_text(encoding="utf-8"))
    seen = [t["cell"] for t in trials]
    missing = sorted(set(CELLS) - set(seen))
    dupes = sorted({c for c in seen if seen.count(c) > 1})
    if missing or dupes:
        raise SystemExit(f"report tables and full set disagree: missing={missing} duplicated={dupes}")

    commit, files = prompt_files_at(args.prompt_commit) if args.prompt_commit else (None, {})
    minimal = [f["bytes"] for n, f in files.items() if n.startswith("defaults/roles/minimal/") and not n.endswith("README.md")]
    batch = {
        "schema": SCHEMA,
        "batch": "december-2026-08",
        "set": "full",
        "created_utc": None,
        "complete": True,
        "source": {
            "document": pathlib.Path(args.doc).name,
            "date": "2026-12-08",
            "note": (
                "One run per cell, transcribed from the report tables. The runs recorded no Loom "
                "commit, CLI version, output tokens (except judge_defect_recall) or prompt digest; "
                "Wave 3B and Wave 4 context tokens are the report's K-rounded figures; prompt_files "
                "are digested at the last commit of the campaign date."
            ),
        },
        "loom_commit": commit,
        "loom_commit_dirty": None,
        "minimal_prompt_bytes": sum(minimal) if minimal else None,
        "tooling": {},
        "prompt_files": files,
        "config": {"repeats": 1, "workers": None, "filters": {}, "cell_timeouts": sorted({c.timeout_s for c in CELLS.values()})},
        "cells": [CELLS[k].to_json() for k in sorted(CELLS)],
        "planned_trials": len(trials),
        "trials": sorted(trials, key=lambda t: t["trial_id"]),
    }
    text = json.dumps(batch, indent=2, sort_keys=True) + "\n"
    if args.out == "-":
        sys.stdout.write(text)
    else:
        out = pathlib.Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(text, encoding="utf-8")
    print(f"wrote {len(trials)} trials over {len(seen)} cells -> {args.out}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
