#!/usr/bin/env python3
"""Cells, sets and trial plans for the repeatable role-prompt benchmark (#17719).

A *cell* is one (suite, item, runtime, model, arm) condition of the December 2026
ablation campaign or of a suite added to it since, where `suite` names an existing harness
script and `item` is one of its tasks or scenarios. A *trial* is one run of a cell; `repeat`
numbers the trials of a cell. Everything here is bookkeeping: no suite runner is imported
and no model is called, so planning is a true dry run.
"""
from __future__ import annotations

from dataclasses import dataclass
from typing import Any

ROLES = ("builder", "judge", "curator", "doctor", "champion", "guide", "auditor", "architect", "hermit", "sweep")

# runtime -> (requested model, tier), in the order each harness script used to hard-code.
MODELS: dict[str, tuple[tuple[str, str], ...]] = {
    "claude": (("opus", "frontier"), ("sonnet", "executor")),
    "codex": (("gpt-6.2-astra", "frontier"), ("gpt-6.2-sol", "executor")),
}

# role -> (suite, item, arm): the cheapest cell that exercises each role once.
SMALL_ITEMS: tuple[tuple[str, str, str, str], ...] = (
    ("judge", "step_outcome", "judge_targeted_noop", "auto"),
    ("curator", "role_fidelity", "curator_pass", "minimal"),
    ("doctor", "step_outcome", "doctor_targeted_fix", "auto"),
    ("champion", "step_outcome", "champion_targeted_pr", "auto"),
    ("guide", "remaining_roles", "guide_pass", "minimal"),
    ("auditor", "remaining_roles", "auditor_pass", "minimal"),
    ("architect", "remaining_roles", "architect_pass", "minimal"),
    ("hermit", "remaining_roles", "hermit_pass", "minimal"),
    ("builder", "hard", "kicad_pcb_drc_routing", "minimal"),
    ("sweep", "sweep", "sweep_dry_run_issue_set", "stock"),
)
SMALL_MODELS: dict[str, tuple[str, ...]] = {"claude": ("sonnet",), "codex": ("gpt-6.2-sol",)}


# The suites transcribed in results/december-2026-08.json. A suite added since extends the full
# set; the reference holds no row for its cells.
DECEMBER_SUITES = ("ablation", "role_fidelity", "hard", "pipeline", "remaining_roles", "step_outcome")


@dataclass(frozen=True)
class Suite:
    """One existing harness script and the cells its own `main()` used to hard-code."""

    name: str
    items: tuple[str, ...]
    arms: dict[str, tuple[str, ...]]
    timeout_s: int
    roles: dict[str, tuple[str, ...]]


SUITES: dict[str, Suite] = {
    s.name: s
    for s in (
        Suite(
            "ablation",
            ("judge_defect_recall", "kicad_pcb_scaffolding", "builder_anti_accretion", "kicad_serpentine_keepout"),
            {"claude": ("stock", "minimal", "freehand"), "codex": ("stock", "minimal")},
            600,
            {
                "judge_defect_recall": ("judge",),
                "kicad_pcb_scaffolding": ("builder",),
                "builder_anti_accretion": ("builder",),
                "kicad_serpentine_keepout": ("builder",),
            },
        ),
        Suite(
            "role_fidelity",
            ("champion_pass", "curator_pass", "doctor_pass"),
            {"claude": ("stock", "minimal", "freehand"), "codex": ("stock", "minimal")},
            300,
            {"champion_pass": ("champion",), "curator_pass": ("curator",), "doctor_pass": ("doctor",)},
        ),
        Suite(
            "hard",
            ("wal_lease_recovery", "kicad_pcb_drc_routing"),
            {"claude": ("stock", "slim_tools_only", "minimal", "freehand"), "codex": ("stock", "minimal")},
            420,
            {"wal_lease_recovery": ("builder",), "kicad_pcb_drc_routing": ("builder",)},
        ),
        Suite(
            "pipeline",
            ("well_specified", "underspecified"),
            {
                "claude": ("stock_3stage", "unhobbled_3stage", "direct_builder", "direct_fat_md"),
                "codex": ("stock_3stage", "unhobbled_3stage", "direct_builder"),
            },
            540,
            {"well_specified": ("builder",), "underspecified": ("builder",)},
        ),
        Suite(
            "remaining_roles",
            ("guide_pass", "auditor_pass", "architect_pass", "hermit_pass"),
            {"claude": ("stock", "minimal", "freehand"), "codex": ("stock", "minimal")},
            360,
            {
                "guide_pass": ("guide",),
                "auditor_pass": ("auditor",),
                "architect_pass": ("architect",),
                "hermit_pass": ("hermit",),
            },
        ),
        Suite(
            "step_outcome",
            ("judge_targeted_verdict", "judge_targeted_noop", "doctor_targeted_fix", "champion_targeted_pr"),
            {"claude": ("stock", "auto"), "codex": ("stock", "auto")},
            300,
            {
                "judge_targeted_verdict": ("judge",),
                "judge_targeted_noop": ("judge",),
                "doctor_targeted_fix": ("doctor",),
                "champion_targeted_pr": ("champion",),
            },
        ),
        Suite(
            "sweep",
            ("sweep_dry_run_issue_set", "sweep_dry_run_pr_set"),
            {"claude": ("stock",), "codex": ("stock",)},
            360,
            {"sweep_dry_run_issue_set": ("sweep",), "sweep_dry_run_pr_set": ("sweep",)},
        ),
    )
}


@dataclass(frozen=True)
class Cell:
    suite: str
    item: str
    runtime: str
    model: str
    tier: str
    arm: str
    timeout_s: int
    roles: tuple[str, ...]

    @property
    def key(self) -> str:
        return f"{self.suite}/{self.item}/{self.runtime}/{self.model}/{self.arm}"

    def spec(self) -> dict[str, Any]:
        """Spec dict every suite runner accepts: `task` for task suites, `scenario` otherwise."""
        return {
            "task": self.item,
            "scenario": self.item,
            "runtime": self.runtime,
            "model": self.model,
            "tier": self.tier,
            "arm": self.arm,
        }

    def to_json(self) -> dict[str, Any]:
        return {
            "key": self.key,
            "suite": self.suite,
            "item": self.item,
            "runtime": self.runtime,
            "model": self.model,
            "tier": self.tier,
            "arm": self.arm,
            "timeout_s": self.timeout_s,
            "roles": list(self.roles),
        }


@dataclass(frozen=True)
class Trial:
    cell: Cell
    repeat: int

    @property
    def trial_id(self) -> str:
        return f"{self.cell.key}/r{self.repeat}"


def _roles(suite: str, item: str, arm: str) -> tuple[str, ...]:
    if suite == "pipeline":
        return ("curator", "champion", "builder") if arm.endswith("_3stage") else ("builder",)
    return SUITES[suite].roles[item]


def _make_cell(suite: str, item: str, runtime: str, model: str, tier: str, arm: str) -> Cell:
    return Cell(suite, item, runtime, model, tier, arm, SUITES[suite].timeout_s, _roles(suite, item, arm))


def full_cells() -> list[Cell]:
    """Every cell of the December 2026 campaign and of the suites added since, in table order."""
    cells: list[Cell] = []
    for suite in SUITES.values():
        for item in suite.items:
            for runtime, models in MODELS.items():
                for model, tier in models:
                    for arm in suite.arms[runtime]:
                        cells.append(_make_cell(suite.name, item, runtime, model, tier, arm))
    return cells


def december_cells() -> list[Cell]:
    """The cells `results/december-2026-08.json` holds a row for."""
    return [c for c in full_cells() if c.suite in DECEMBER_SUITES]


def small_cells() -> list[Cell]:
    """One cell per role on the two executor models with the shortest prompt profile the role has:
    `minimal` or `auto` where a short contract exists, `stock` for `/loom:sweep`, which has none."""
    cells: list[Cell] = []
    for _role, suite, item, arm in SMALL_ITEMS:
        for runtime, models in SMALL_MODELS.items():
            for model in models:
                tier = dict(MODELS[runtime])[model]
                cells.append(_make_cell(suite, item, runtime, model, tier, arm))
    return cells


def set_cells(name: str) -> list[Cell]:
    if name == "full":
        return full_cells()
    if name == "small":
        return small_cells()
    raise ValueError(f"unknown set {name!r}: choose 'small' or 'full'")


@dataclass(frozen=True)
class Filters:
    suites: frozenset[str] = frozenset()
    items: frozenset[str] = frozenset()
    roles: frozenset[str] = frozenset()
    runtimes: frozenset[str] = frozenset()
    models: frozenset[str] = frozenset()
    arms: frozenset[str] = frozenset()

    def to_json(self) -> dict[str, list[str]]:
        return {
            "suites": sorted(self.suites),
            "items": sorted(self.items),
            "roles": sorted(self.roles),
            "runtimes": sorted(self.runtimes),
            "models": sorted(self.models),
            "arms": sorted(self.arms),
        }


def _matches(cell: Cell, f: Filters) -> bool:
    if f.suites and cell.suite not in f.suites:
        return False
    if f.items and cell.item not in f.items:
        return False
    if f.roles and not f.roles.intersection(cell.roles):
        return False
    if f.runtimes and cell.runtime not in f.runtimes:
        return False
    if f.models and not {cell.model, f"{cell.runtime}/{cell.model}"}.intersection(f.models):
        return False
    if f.arms and cell.arm not in f.arms:
        return False
    return True


def select_cells(cells: list[Cell], f: Filters) -> list[Cell]:
    """Filter `cells`; a filter value that matches nothing is an error, not an empty plan."""
    unknown: dict[str, list[str]] = {}
    if f.suites:
        unknown["suites"] = sorted(f.suites - {c.suite for c in cells})
    if f.items:
        unknown["items"] = sorted(f.items - {c.item for c in cells})
    if f.roles:
        unknown["roles"] = sorted(f.roles - {r for c in cells for r in c.roles})
    if f.runtimes:
        unknown["runtimes"] = sorted(f.runtimes - {c.runtime for c in cells})
    if f.models:
        seen = {m for c in cells for m in (c.model, f"{c.runtime}/{c.model}")}
        unknown["models"] = sorted(f.models - seen)
    if f.arms:
        unknown["arms"] = sorted(f.arms - {c.arm for c in cells})
    bad = ", ".join(f"{k}: {', '.join(v)}" for k, v in unknown.items() if v)
    if bad:
        raise ValueError(f"filter values match no cell in this set ({bad})")
    return [c for c in cells if _matches(c, f)]


def plan_trials(cells: list[Cell], repeats: int) -> list[Trial]:
    """Trials for `cells`, repeat-major: a truncated batch still covers every cell once."""
    if repeats < 1:
        raise ValueError(f"repeats must be >= 1, got {repeats}")
    return [Trial(cell, r) for r in range(repeats) for cell in cells]
