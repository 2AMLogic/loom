#!/usr/bin/env python3
"""Paired benchmark runner for Loom Scaffolding Ablation (#17331).

Runs paired (task, model, arm) trials in completely isolated temporary git repositories
using ONLY approved subscription pools:
  - Claude OAuth subscription pool via `defaults/scripts/spawn-claude.sh` (`opus`, `sonnet`)
  - Codex ChatGPT subscription host profiles (`gpt-6.2-astra`, `gpt-6.2-sol`)

Arms:
  - `stock`:    Full Loom workspace (`CLAUDE.md`, `.claude/commands/loom/`, `.agents/skills/`,
                stock `defaults/roles/*.md` prompt, and on KiCad: `kicad-tools` 96-subcommand CLI + `CLAUDE.md`).
  - `minimal`:  Lean workspace + `<2 KB` `defaults/roles/minimal/*.md` contract (`LOOM_PROMPT_PROFILE=minimal`,
                `--disable-slash-commands --strict-mcp-config --tools Bash,Read,Edit,Write,Grep,Glob` on Claude).
  - `freehand`: Freehand-equivalent minimal environment (`LOOM_PROMPT_PROFILE=freehand`: 7-line runtime prompt,
                single `Bash` tool, zero repo boilerplate, zero prescribed workflow).
"""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import itertools
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

from tasks import LOOM_WT, TASKS

SPAWN_CLAUDE = str(LOOM_WT / "defaults/scripts/spawn-claude.sh")
_ENV_CLAUDE_SEATS = [
    s.strip()
    for s in os.environ.get("LOOM_BENCH_CLAUDE_SEATS", "").split(",")
    if s.strip()
]
_claude_cycle = itertools.cycle(_ENV_CLAUDE_SEATS) if _ENV_CLAUDE_SEATS else None


def _discover_codex_profiles() -> list[str]:
    override = [
        s.strip()
        for s in os.environ.get("LOOM_BENCH_CODEX_PROFILES", "").split(",")
        if s.strip()
    ]
    if override:
        return override
    root = pathlib.Path.home() / ".loom/codex-profiles"
    if not root.is_dir():
        return []
    return sorted(
        d.name
        for d in root.iterdir()
        if d.is_dir() and not d.name.startswith(".") and (d / "auth.json").is_file()
    )


CODEX_PROFILES = _discover_codex_profiles()
_codex_cycle = itertools.cycle(CODEX_PROFILES) if CODEX_PROFILES else None
_seat_lock = threading.Lock()

# Pinned list-price-equivalent rates per MTok
CODEX_RATES = {
    "gpt-6.2-astra": (8.00, 0.40, 40.00),  # (uncached_in, cached_in, out) $/MTok
    "gpt-6.2-sol": (2.00, 0.10, 10.00),
}


def _next_claude_seat() -> str | None:
    if _claude_cycle is None:
        return None
    with _seat_lock:
        return next(_claude_cycle)


def _next_codex_home() -> tuple[str, str]:
    if _codex_cycle is None or not CODEX_PROFILES:
        raise RuntimeError("No usable ~/.loom/codex-profiles/*/auth.json directories found")
    with _seat_lock:
        for _ in range(len(CODEX_PROFILES)):
            prof = next(_codex_cycle)
            p = os.path.expanduser(f"~/.loom/codex-profiles/{prof}")
            if os.path.isdir(p):
                return prof, p
    raise RuntimeError("No usable Codex profile directories found")


def put_mock_first(env: dict[str, str], mock_bin: pathlib.Path) -> None:
    """Prepend `mock_bin` to `env["PATH"]` and keep it first in every bash the trial starts.

    Codex runs each command through a login shell, and the startup files that reads (`~/.profile`)
    prepend `~/.local/bin` ahead of the mock (#17906). bash reads `BASH_ENV` after them, so the file
    written there puts the mock back; where it already leads, the file leaves `PATH` alone."""
    env["PATH"] = f"{mock_bin}:{env.get('PATH', '')}"
    quoted = str(mock_bin).replace("\\", "\\\\").replace('"', '\\"').replace("$", "\\$").replace("`", "\\`")
    script = mock_bin.parent / "_mock_first_path.sh"
    script.write_text(
        "# A scaffolding-benchmark trial (#17906): its mock forge stays first on PATH.\n"
        'case "$PATH" in\n'
        f'  "{quoted}:"*) ;;\n'
        f'  *) PATH="{quoted}:$PATH"; export PATH ;;\n'
        "esac\n",
        encoding="utf-8",
    )
    # bash expands the value of `BASH_ENV` before opening it, so a literal `$` or backtick is escaped.
    env["BASH_ENV"] = re.sub(r"([\\$`])", r"\\\1", str(script))


def prompt_digest(prompt: str) -> dict[str, Any]:
    """SHA-256 and byte length of a prompt exactly as handed to the runtime CLI."""
    raw = prompt.encode("utf-8")
    return {"sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)}


def run_claude_trial(ws: pathlib.Path, model: str, arm: str, prompt: str, timeout_s: int) -> dict[str, Any]:
    seat = _next_claude_seat()
    env = os.environ.copy()
    env["LOOM_PROMPT_PROFILE"] = arm  # stock | minimal | freehand
    if seat:
        env["LOOM_RESUME_ACCOUNT"] = seat
    # Ensure child scripts don't think they are inside an active primary checkout lease
    for k in ("LOOM_WORKTREE_PATH", "LOOM_WORKSPACE", "CLAUDECODE", "CLAUDE_PID", "LOOM_RESUME_SESSION_STORE"):
        env.pop(k, None)

    cmd = [
        SPAWN_CLAUDE,
        "--model", model,
        "--effort", "high",
        "--dangerously-skip-permissions",
        "--no-session-persistence",
        "--output-format", "json",
        "-p", prompt,
    ]
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(ws),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        wall_s = time.monotonic() - t0
    except subprocess.TimeoutExpired as exc:
        return {
            "status": "timeout",
            "wall_s": round(time.monotonic() - t0, 2),
            "error": f"timeout after {timeout_s}s",
        }

    result_obj = None
    for line in proc.stdout.splitlines():
        s = line.strip()
        if s.startswith("{") and '"type":"result"' in s:
            try:
                result_obj = json.loads(s)
            except ValueError:
                pass

    if not result_obj:
        return {
            "status": "runner_error",
            "exit_code": proc.returncode,
            "wall_s": round(wall_s, 2),
            "stderr_tail": proc.stderr[-600:],
            "stdout_tail": proc.stdout[-400:],
        }

    u = result_obj.get("usage") or {}
    in_uncached = int(u.get("input_tokens") or 0)
    in_cache_create = int(u.get("cache_creation_input_tokens") or 0)
    in_cache_read = int(u.get("cache_read_input_tokens") or 0)
    total_context_in = in_uncached + in_cache_create + in_cache_read
    out_tok = int(u.get("output_tokens") or 0)
    think_tok = int((u.get("output_tokens_details") or {}).get("thinking_tokens") or 0)
    mu = result_obj.get("modelUsage") or {}
    canonical_model = next(iter(mu.keys()), model)

    return {
        "status": "error" if result_obj.get("is_error") else "ok",
        "exit_code": proc.returncode,
        "canonical_model": canonical_model,
        "model_usage": sorted(mu.keys()),
        "num_turns": int(result_obj.get("num_turns") or 0),
        "wall_s": round(wall_s, 2),
        "duration_api_s": round(float(result_obj.get("duration_api_ms") or 0) / 1000.0, 2),
        "total_context_input_tokens": total_context_in,
        "uncached_input_tokens": in_uncached,
        "cache_creation_input_tokens": in_cache_create,
        "cache_read_input_tokens": in_cache_read,
        "output_tokens": out_tok,
        "thinking_tokens": think_tok,
        "list_cost_usd": round(float(result_obj.get("total_cost_usd") or 0.0), 4),
    }


def run_codex_trial(ws: pathlib.Path, model: str, arm: str, prompt: str, timeout_s: int) -> dict[str, Any]:
    prof_name, prof_dir = _next_codex_home()
    env = os.environ.copy()
    env["CODEX_HOME"] = prof_dir
    env["LOOM_PROMPT_PROFILE"] = arm

    cmd = [
        "codex", "exec",
        "--json",
        "--ephemeral",
        "-s", "workspace-write",
        "-m", model,
        "-c", "model_reasoning_effort=high",
        "-",
    ]
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(ws),
            env=env,
            input=prompt,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        wall_s = time.monotonic() - t0
    except subprocess.TimeoutExpired:
        return {
            "status": "timeout",
            "account": prof_name,
            "wall_s": round(time.monotonic() - t0, 2),
            "error": f"timeout after {timeout_s}s",
        }

    turns = 0
    in_total = 0
    in_cached = 0
    out_total = 0
    reason_total = 0
    tool_items = 0
    for line in proc.stdout.splitlines():
        s = line.strip()
        if not s.startswith("{"):
            continue
        try:
            ev = json.loads(s)
        except ValueError:
            continue
        et = ev.get("type")
        if et == "item.completed":
            itype = (ev.get("item") or {}).get("type", "")
            if itype != "agent_message":
                tool_items += 1
        elif et == "turn.completed":
            turns += 1
            u = ev.get("usage") or {}
            # OpenAI Responses input_tokens INCLUDES cached_input_tokens
            in_total += int(u.get("input_tokens") or 0)
            in_cached += int(u.get("cached_input_tokens") or 0)
            out_total += int(u.get("output_tokens") or 0)
            reason_total += int(u.get("reasoning_output_tokens") or 0)

    if turns == 0:
        return {
            "status": "runner_error",
            "account": prof_name,
            "exit_code": proc.returncode,
            "wall_s": round(wall_s, 2),
            "stderr_tail": proc.stderr[-500:],
            "stdout_tail": proc.stdout[-400:],
        }

    uncached = max(0, in_total - in_cached)
    r_in, r_cache, r_out = CODEX_RATES.get(model, (8.0, 0.4, 40.0))
    list_cost = (uncached * r_in + in_cached * r_cache + out_total * r_out) / 1_000_000.0

    return {
        "status": "ok" if proc.returncode == 0 else "error",
        "account": prof_name,
        "exit_code": proc.returncode,
        "canonical_model": model,
        "num_turns": turns,
        "tool_items": tool_items,
        "wall_s": round(wall_s, 2),
        "total_context_input_tokens": in_total,
        "uncached_input_tokens": uncached,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": in_cached,
        "output_tokens": out_total,
        "thinking_tokens": reason_total,
        "list_cost_usd": round(list_cost, 4),
    }


def execute_one(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    task_id = spec["task"]
    runtime = spec["runtime"]
    model = spec["model"]
    tier = spec["tier"]
    arm = spec["arm"]
    setup_fn, grade_fn = TASKS[task_id]

    with tempfile.TemporaryDirectory(prefix=f"ablate-{task_id}-{runtime}-{model}-{arm}-") as td:
        ws = pathlib.Path(os.path.realpath(td))
        prompt = setup_fn(ws, arm)
        prompt_bytes = len(prompt.encode("utf-8"))

        if runtime == "claude":
            telemetry = run_claude_trial(ws, model, arm, prompt, timeout_s)
        elif runtime == "codex":
            telemetry = run_codex_trial(ws, model, arm, prompt, timeout_s)
        else:
            raise ValueError(f"Unsupported runtime: {runtime}")

        grade = grade_fn(ws)

    rec = {
        "task": task_id,
        "runtime": runtime,
        "model": model,
        "tier": tier,
        "arm": arm,
        "prompt_bytes": prompt_bytes,
        "prompt_digest": prompt_digest(prompt),
        "telemetry": telemetry,
        "grade": grade,
    }
    print(
        f"[DONE] {task_id:24s} | {runtime:6s} {model:13s} ({tier:8s}) | {arm:8s} "
        f"| score={grade.get('score', 0):.2f} pass={str(grade.get('passed')):<5s} "
        f"| ctx_in={telemetry.get('total_context_input_tokens', 0):8d} "
        f"| turns={telemetry.get('num_turns', 0):2d} | wall={telemetry.get('wall_s', 0):6.1f}s "
        f"| list=${telemetry.get('list_cost_usd', 0):.4f}",
        flush=True,
    )
    return rec


def build_default_matrix(tasks_filter: list[str] | None = None) -> list[dict[str, Any]]:
    selected_tasks = tasks_filter or list(TASKS.keys())
    specs = []
    for t in selected_tasks:
        # Claude Frontier (opus) & Executor (sonnet) across stock / minimal / freehand
        for model, tier in [("opus", "frontier"), ("sonnet", "executor")]:
            for arm in ["stock", "minimal", "freehand"]:
                specs.append({"task": t, "runtime": "claude", "model": model, "tier": tier, "arm": arm})
        # Codex Frontier (gpt-6.2-astra) & Executor (gpt-6.2-sol) across stock / minimal
        for model, tier in [("gpt-6.2-astra", "frontier"), ("gpt-6.2-sol", "executor")]:
            for arm in ["stock", "minimal"]:
                specs.append({"task": t, "runtime": "codex", "model": model, "tier": tier, "arm": arm})
    return specs


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="Output JSON path for raw trial records")
    ap.add_argument("--tasks", nargs="*", help="Optional subset of task IDs")
    ap.add_argument("--workers", type=int, default=6, help="Max concurrent trials")
    ap.add_argument("--timeout", type=int, default=600, help="Per-trial timeout in seconds")
    args = ap.parse_args()

    specs = build_default_matrix(args.tasks)
    print(f"Running {len(specs)} paired trials with workers={args.workers} timeout={args.timeout}s...", flush=True)

    results: list[dict[str, Any]] = []
    out_path = pathlib.Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(execute_one, s, args.timeout) for s in specs]
        for fut in concurrent.futures.as_completed(futs):
            results.append(fut.result())
            out_path.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")

    print(f"Completed {len(results)} trials -> {out_path}", flush=True)


if __name__ == "__main__":
    main()
