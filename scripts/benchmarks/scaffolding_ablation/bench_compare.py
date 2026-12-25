#!/usr/bin/env python3
"""Comparison report between two benchmark batches (#17719).

Cells are matched by key across the two result files. Each side shows pass rate with its
run count plus mean tokens and mean wall time; a side with fewer than `min_runs` valid
runs is flagged "not enough runs" rather than compared.
"""
from __future__ import annotations

import json
from typing import Any

DEFAULT_MIN_RUNS = 3
NOT_ENOUGH_RUNS = "not enough runs"


def group_by_cell(trials: list[dict[str, Any]]) -> dict[str, list[dict[str, Any]]]:
    grouped: dict[str, list[dict[str, Any]]] = {}
    for trial in trials:
        grouped.setdefault(trial["cell"], []).append(trial)
    return grouped


def _stats(trials: list[dict[str, Any]]) -> dict[str, Any]:
    """Statistics over valid runs; voids are counted but never averaged in."""
    valid = [t for t in trials if not t.get("void")]
    n = len(valid)

    def mean(key: str) -> float | None:
        vals = [float(t[key]) for t in valid if t.get(key) is not None]
        return sum(vals) / len(vals) if vals else None

    passes = sum(1 for t in valid if t.get("passed"))
    return {
        "runs": n,
        "voids": len(trials) - n,
        "timeouts": sum(1 for t in valid if t.get("status") == "timeout"),
        "passes": passes,
        "pass_rate": passes / n if n else None,
        "score": mean("score"),
        "tokens_in": mean("tokens_in"),
        "tokens_out": mean("tokens_out"),
        "wall_s": mean("wall_s"),
        "list_cost_usd": sum(float(t.get("list_cost_usd") or 0.0) for t in valid),
        "tokens_out_runs": sum(1 for t in valid if t.get("tokens_out") is not None),
    }


def cell_stats(trials: list[dict[str, Any]]) -> dict[str, Any]:
    stats = _stats(trials)
    stats["list_cost_usd"] = stats["list_cost_usd"] / stats["runs"] if stats["runs"] else None
    return stats


def _describe(batch: dict[str, Any]) -> dict[str, Any]:
    trials = batch.get("trials") or []
    return {
        "batch": batch.get("batch"),
        "trials": len(trials),
        "cells": len(group_by_cell(trials)),
        "complete": batch.get("complete"),
        "resumes": len(batch.get("resumed") or []),
        "repeats": (batch.get("config") or {}).get("repeats"),
        "loom_commit": (batch.get("loom_commit") or "")[:12] or None,
        "minimal_prompt_bytes": batch.get("minimal_prompt_bytes"),
        "tooling": batch.get("tooling") or {},
        "prompt_files": batch.get("prompt_files") or {},
    }


def _prompt_file_changes(a: dict[str, Any], b: dict[str, Any]) -> list[dict[str, Any]]:
    changes = []
    for name in sorted(set(a["prompt_files"]) | set(b["prompt_files"])):
        fa, fb = a["prompt_files"].get(name), b["prompt_files"].get(name)
        if fa is None:
            changes.append({"file": name, "change": "added", "b": fb})
        elif fb is None:
            changes.append({"file": name, "change": "removed", "a": fa})
        elif fa["sha256"] != fb["sha256"]:
            changes.append({"file": name, "change": "changed", "a": fa, "b": fb})
    return changes


def build_report(a: dict[str, Any], b: dict[str, Any], min_runs: int = DEFAULT_MIN_RUNS) -> dict[str, Any]:
    if min_runs < 1:
        raise ValueError(f"min-runs must be >= 1, got {min_runs}")
    da, db = _describe(a), _describe(b)
    ga, gb = group_by_cell(a["trials"]), group_by_cell(b["trials"])
    rows: list[dict[str, Any]] = []
    for key in sorted(set(ga) | set(gb)):
        sa = cell_stats(ga[key]) if key in ga else None
        sb = cell_stats(gb[key]) if key in gb else None
        notes = []
        for label, stats in (("A", sa), ("B", sb)):
            if stats is None:
                notes.append(f"missing in {label}")
            elif stats["runs"] < min_runs:
                plural = lambda n, word: f"{n} {word}{'' if n == 1 else 's'}"  # noqa: E731
                notes.append(
                    f"{NOT_ENOUGH_RUNS} ({label}: {plural(stats['runs'], 'valid run')}, {plural(stats['voids'], 'void')})"
                )
        rows.append({"cell": key, "a": sa, "b": sb, "note": "; ".join(notes)})
    matched = [r["cell"] for r in rows if r["a"] and r["b"]]
    return {
        "a": da,
        "b": db,
        "min_runs": min_runs,
        "prompt_files_changed": _prompt_file_changes(da, db),
        "cells": rows,
        "matched_cells": len(matched),
        "flagged_cells": [r["cell"] for r in rows if NOT_ENOUGH_RUNS in r["note"]],
        "totals": {
            side: _stats([t for key in matched for t in grouped.get(key, [])])
            for side, grouped in (("a", ga), ("b", gb))
        },
    }


def _n(value: float | None, digits: int = 0) -> str:
    return "-" if value is None else f"{value:,.{digits}f}"


def _pass(stats: dict[str, Any] | None) -> str:
    if stats is None:
        return "-"
    rate = f" ({stats['pass_rate']:.2f})" if stats["runs"] else ""
    return f"{stats['passes']}/{stats['runs']}{rate}"


def render_markdown(report: dict[str, Any]) -> str:
    a, b = report["a"], report["b"]
    out = ["# Role-prompt benchmark comparison", ""]
    for label, d in (("A", a), ("B", b)):
        out.append(
            f"- **{label}**: `{d['batch']}`: {d['cells']} cells, {d['trials']} trials, "
            f"repeats={d['repeats']}, Loom commit `{d['loom_commit']}`, complete={d['complete']}"
            + (f", resumed {d['resumes']} time{'' if d['resumes'] == 1 else 's'}" if d["resumes"] else "")
        )
    out += [
        "",
        f"Threshold: {report['min_runs']} valid runs per cell. A side below it is marked "
        f"\"{NOT_ENOUGH_RUNS}\" and its numbers should not be read as a result. Voids are counted, never averaged.",
        "",
        "## Provenance",
        "",
        "| Side | Loom commit | Short prompts | Claude CLI | Codex CLI |",
        "|---|---|---:|---|---|",
    ]
    def cli(d: dict[str, Any], key: str) -> str:
        if key not in d["tooling"]:
            return "not recorded"
        return d["tooling"][key] or "not installed"

    for label, d in (("A", a), ("B", b)):
        out.append(f"| {label} | `{d['loom_commit']}` | {_n(d['minimal_prompt_bytes'])} B | {cli(d, 'claude_cli')} | {cli(d, 'codex_cli')} |")

    changed = report["prompt_files_changed"]
    out += ["", f"## Prompt files changed between batches ({len(changed)} of {len(set(a['prompt_files']) | set(b['prompt_files']))})", ""]
    if not changed:
        out.append("No prompt file differs between the two batches.")
    for ch in changed:
        if ch["change"] == "changed":
            out.append(
                f"- `{ch['file']}`: {_n(ch['a']['bytes'])} B -> {_n(ch['b']['bytes'])} B "
                f"(sha256 `{ch['a']['sha256'][:12]}` -> `{ch['b']['sha256'][:12]}`)"
            )
        else:
            other = ch.get("a") or ch.get("b")
            out.append(f"- `{ch['file']}`: {ch['change']} ({_n(other['bytes'])} B)")

    out += [
        "",
        "## Cells",
        "",
        "| Cell | A pass | A score | A runs | A voids | A ctx_in | A out | A wall s | "
        "B pass | B score | B runs | B voids | B ctx_in | B out | B wall s | Note |",
        "|---|---|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---|",
    ]
    for row in report["cells"]:
        cols = [row["cell"]]
        for stats in (row["a"], row["b"]):
            cols += (
                [
                    _pass(stats),
                    _n(stats["score"], 2),
                    str(stats["runs"]),
                    str(stats["voids"]),
                    _n(stats["tokens_in"]),
                    _n(stats["tokens_out"]),
                    _n(stats["wall_s"], 1),
                ]
                if stats
                else ["-"] * 7
            )
        cols.append(row["note"])
        out.append("| " + " | ".join(cols) + " |")

    ta, tb = report["totals"]["a"], report["totals"]["b"]
    out += [
        "",
        f"## Totals over the {report['matched_cells']} cells present in both batches",
        "",
        "| Side | Pass | Valid runs | Voids | Mean ctx_in | Mean out | Mean wall s | List cost |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    for label, t in (("A", ta), ("B", tb)):
        out.append(
            f"| {label} | {_pass(t)} | {t['runs']} | {t['voids']} | {_n(t['tokens_in'])} | "
            f"{_n(t['tokens_out'])} | {_n(t['wall_s'], 1)} | ${t['list_cost_usd']:,.2f} |"
        )
    flagged = report["flagged_cells"]
    out += ["", f"Cells flagged \"{NOT_ENOUGH_RUNS}\": {len(flagged)} of {report['matched_cells']}."]
    partial = [(label, t["runs"] - t["tokens_out_runs"]) for label, t in (("A", ta), ("B", tb)) if t["tokens_out_runs"] < t["runs"]]
    if partial:
        out.append("Output tokens were not reported for " + ", ".join(f"{n} {label} runs" for label, n in partial) + "; those means cover the rest.")
    return "\n".join(out) + "\n"


def render_json(report: dict[str, Any]) -> str:
    return json.dumps(report, indent=2, sort_keys=True) + "\n"
