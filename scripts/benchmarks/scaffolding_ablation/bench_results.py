#!/usr/bin/env python3
"""Result-file schema for the repeatable role-prompt benchmark (#17719).

One batch is one JSON file holding the provenance a rerun needs (Loom commit, a digest of
every prompt file, exact CLI versions), the plan, and one record per trial. A trial that
could not be measured is a `void` record carrying a reason; it is never a missing row.
"""
from __future__ import annotations

import datetime as dt
import hashlib
import json
import os
import pathlib
import platform
import shutil
import subprocess
import sys
from typing import Any

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from tasks import LOOM_WT  # noqa: E402

from bench_cells import Cell, Filters, Trial  # noqa: E402

SCHEMA = "loom-role-prompt-bench/1"

# Files whose text can reach the model: role prompts (stock and minimal), slash-command
# bodies, the repository CLAUDE.md, and the spawn scripts that expand and profile prompts.
PROMPT_FILE_GLOBS = (
    "defaults/roles/minimal/*.md",
    "defaults/roles/*.md",
    "defaults/.claude/commands/loom/*.md",
    "CLAUDE.md",
    "defaults/scripts/spawn-claude.sh",
    "defaults/scripts/spawn-codex.sh",
    "defaults/scripts/lib/expand-role-prompt.sh",
)
MINIMAL_PROMPT_DIR = "defaults/roles/minimal/"

# A measured trial reached the model and got a verdict. Anything else is a void.
MEASURED_STATUSES = ("ok", "error", "timeout")
VOID_REASONS = ("runner_error", "grader_exception", "harness_exception", "unknown_status")


def now_utc() -> str:
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat()


def _git(root: pathlib.Path, *args: str) -> str | None:
    try:
        proc = subprocess.run(["git", *args], cwd=str(root), capture_output=True, text=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return proc.stdout.strip() if proc.returncode == 0 else None


def _cli_version(name: str) -> str | None:
    """First line of `<cli> --version`; a local flag, so no model is called."""
    exe = shutil.which(name)
    if not exe:
        return None
    try:
        proc = subprocess.run([exe, "--version"], capture_output=True, text=True, timeout=60, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return f"unavailable ({type(exc).__name__})"
    for stream in (proc.stdout, proc.stderr):
        line = next((s.strip() for s in stream.splitlines() if s.strip()), None)
        if line:
            return line
    return f"unavailable (exit {proc.returncode})"


def prompt_file_digests(root: pathlib.Path) -> dict[str, dict[str, Any]]:
    files: dict[str, dict[str, Any]] = {}
    for pattern in PROMPT_FILE_GLOBS:
        for path in sorted(root.glob(pattern)):
            if path.is_file():
                raw = path.read_bytes()
                files[path.relative_to(root).as_posix()] = {"sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}
    return files


def collect_metadata() -> dict[str, Any]:
    """Loom commit, prompt-file digests and CLI versions for the batch header."""
    files = prompt_file_digests(LOOM_WT)
    status = _git(LOOM_WT, "status", "--porcelain", "--", *files.keys()) if files else None
    minimal = [f for name, f in files.items() if name.startswith(MINIMAL_PROMPT_DIR) and not name.endswith("README.md")]
    return {
        "loom_commit": _git(LOOM_WT, "rev-parse", "HEAD"),
        "loom_commit_dirty": bool(status) if status is not None else None,
        "prompt_files": files,
        "minimal_prompt_bytes": sum(f["bytes"] for f in minimal),
        "tooling": {
            "python": platform.python_version(),
            "claude_cli": _cli_version("claude"),
            "codex_cli": _cli_version("codex"),
        },
    }


def _status(telemetry: dict[str, Any]) -> str:
    if "status" in telemetry:
        return str(telemetry["status"])
    # Multi-stage suites report one status per stage.
    statuses = [str(s) for s in telemetry.get("statuses") or []]
    if statuses:
        return "runner_error" if "runner_error" in statuses else statuses[-1]
    return "unknown"


def _prompts(trial: Trial, raw: dict[str, Any]) -> list[dict[str, Any]]:
    digests = raw.get("prompt_digests") or ([] if raw.get("prompt_digest") is None else [raw["prompt_digest"]])
    single_role = trial.cell.roles[0] if len(trial.cell.roles) == 1 else None
    return [
        {"role": d.get("role") or single_role, "sha256": d["sha256"], "bytes": d["bytes"]}
        for d in digests
        if isinstance(d, dict) and "sha256" in d
    ]


def normalize_trial(
    trial: Trial,
    raw: dict[str, Any],
    started_utc: str,
    ended_utc: str | None = None,
    void_reason: str | None = None,
    error: str | None = None,
    attempts: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Fold a suite runner's own record into the batch schema. Never raises on odd input."""
    raw = raw if isinstance(raw, dict) else {}
    tel = raw.get("telemetry") if isinstance(raw.get("telemetry"), dict) else {}
    grade = raw.get("grade") if isinstance(raw.get("grade"), dict) else {}

    status = _status(tel)
    if void_reason is None:
        if status not in MEASURED_STATUSES:
            void_reason = "runner_error" if status in ("runner_error", "unknown") else "unknown_status"
            error = error or str(tel.get("stderr_tail") or tel.get("error") or "")[-600:] or status
        elif "passed" not in grade or grade.get("error") or "grader_exception" in (grade.get("checks") or {}):
            void_reason = "grader_exception"
            error = error or str(grade.get("error") or "grader returned no verdict")[-600:]

    cell = trial.cell
    measured = void_reason is None
    return {
        "trial_id": trial.trial_id,
        "cell": cell.key,
        "repeat": trial.repeat,
        "suite": cell.suite,
        "item": cell.item,
        "runtime": cell.runtime,
        "model": cell.model,
        "tier": cell.tier,
        "arm": cell.arm,
        "roles": list(cell.roles),
        "status": status if measured else "void",
        "void": not measured,
        "void_reason": void_reason,
        "error": (error or None) if not measured else None,
        "passed": grade.get("passed") if measured else None,
        "score": grade.get("score") if measured else None,
        "checks_passed": grade.get("checks_passed"),
        "total_checks": grade.get("total_checks"),
        "tokens_in": int(tel.get("total_context_input_tokens") or 0),
        "tokens_out": int(tel.get("output_tokens") or 0),
        "num_turns": int(tel.get("num_turns") or 0),
        "wall_s": round(float(tel.get("wall_s") or 0.0), 2),
        "list_cost_usd": float(tel.get("list_cost_usd") or 0.0),
        "model_reported": sorted(tel.get("model_usage") or []),
        "prompts": _prompts(trial, raw),
        "attempts": attempts or [],
        "started_utc": started_utc,
        "ended_utc": ended_utc or now_utc(),
        "telemetry": tel,
        "grade": grade,
    }


def new_batch(
    name: str,
    set_name: str,
    repeats: int,
    workers: int,
    filters: Filters,
    cells: list[Cell],
    metadata: dict[str, Any],
) -> dict[str, Any]:
    return {
        "schema": SCHEMA,
        "batch": name,
        "set": set_name,
        "created_utc": now_utc(),
        "complete": False,
        "loom_commit": metadata.get("loom_commit"),
        "loom_commit_dirty": metadata.get("loom_commit_dirty"),
        "minimal_prompt_bytes": metadata.get("minimal_prompt_bytes"),
        "tooling": metadata.get("tooling"),
        "prompt_files": metadata.get("prompt_files"),
        "config": {
            "repeats": repeats,
            "workers": workers,
            "filters": filters.to_json(),
            "cell_timeouts": sorted({c.timeout_s for c in cells}),
        },
        "cells": [c.to_json() for c in cells],
        "planned_trials": len(cells) * repeats,
        "trials": [],
    }


def write_batch(path: pathlib.Path, batch: dict[str, Any]) -> None:
    """Write the whole batch atomically; the file is rewritten after every trial."""
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps(batch, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def load_batch(path: pathlib.Path) -> dict[str, Any]:
    with open(path, encoding="utf-8") as fh:
        batch = json.load(fh)
    if batch.get("schema") != SCHEMA:
        raise ValueError(f"{path}: not a benchmark batch (schema {batch.get('schema')!r}, expected {SCHEMA!r})")
    if not isinstance(batch.get("trials"), list):
        raise ValueError(f"{path}: batch has no trials list")
    return batch
