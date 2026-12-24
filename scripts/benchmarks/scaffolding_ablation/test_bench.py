#!/usr/bin/env python3
"""LLM-free tests for the repeatable role-prompt benchmark (#17719).

Covers the result file, the comparison report (including "not enough runs"), the rule that
graders add no held-out file to the agent's workspace, and that planning is a dry run.
Run: python3 -m unittest test_bench
"""
from __future__ import annotations

import contextlib
import hashlib
import importlib
import inspect
import io
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import bench  # noqa: E402
import bench_results  # noqa: E402
import import_december_doc as importer  # noqa: E402
from bench_cells import ROLES, SUITES, Filters, Trial, full_cells, plan_trials, select_cells, set_cells  # noqa: E402
from bench_compare import NOT_ENOUGH_RUNS, build_report, render_markdown  # noqa: E402
from bench_results import SCHEMA, load_batch, normalize_trial, write_batch  # noqa: E402
from run_ablation import prompt_digest  # noqa: E402

REFERENCE = HERE / "results" / "december-2026-08.json"
CACHE_PARTS = {"__pycache__", ".pytest_cache", ".mypy_cache"}


def raw_record(status: str = "ok", *, passed: bool = True, score: float = 1.0, prompt: str = "do the task") -> dict:
    """A record shaped like the ones the existing suite runners return."""
    if status == "runner_error":
        tel = {"status": status, "exit_code": 1, "wall_s": 1.0, "stderr_tail": "usage limit reached"}
    elif status == "timeout":
        tel = {"status": status, "wall_s": 300.0}
    else:
        tel = {
            "status": status,
            "num_turns": 3,
            "wall_s": 12.5,
            "total_context_input_tokens": 1000,
            "uncached_input_tokens": 600,
            "cache_read_input_tokens": 400,
            "output_tokens": 200,
            "list_cost_usd": 0.02,
            "model_usage": ["claude-sonnet-5-5"],
        }
    return {"prompt_digest": prompt_digest(prompt), "telemetry": tel, "grade": {"passed": passed, "score": score, "checks_passed": int(score * 5), "total_checks": 5, "checks": {}}}


def trial_record(cell: str, repeat: int, *, passed=True, tokens_in=1000, wall_s=10.0, void=False, status="ok") -> dict:
    void = void or status == "void"
    return {
        "trial_id": f"{cell}/r{repeat}",
        "cell": cell,
        "repeat": repeat,
        "status": "void" if void else status,
        "void": void,
        "void_reason": "runner_error" if void else None,
        "passed": None if void else passed,
        "score": None if void else (1.0 if passed else 0.5),
        "tokens_in": None if void else tokens_in,
        "tokens_out": None if void else 100,
        "wall_s": None if void else wall_s,
        "list_cost_usd": None if void else 0.01,
    }


def synthetic_batch(name: str, per_cell: dict[str, list[dict]]) -> dict:
    return {"schema": SCHEMA, "batch": name, "complete": True, "trials": [dict(t, cell=k) for k, ts in per_cell.items() for t in ts]}


class CellSetTests(unittest.TestCase):
    def test_full_set_is_the_december_matrix(self):
        import hard_ablation_bench as hard
        import pipeline_unhobbling_bench as pipeline
        import remaining_roles_bench as remaining
        import role_fidelity_bench as fidelity
        import step_outcome_bench as outcome
        import tasks

        cells = full_cells()
        self.assertEqual(len(cells), 194)
        self.assertEqual(
            {s: sum(1 for c in cells if c.suite == s) for s in SUITES},
            {"ablation": 40, "role_fidelity": 30, "hard": 24, "pipeline": 28, "remaining_roles": 40, "step_outcome": 32},
        )
        for registry, suite in ((tasks.TASKS, "ablation"), (hard.HARD_TASKS, "hard"), (fidelity.SCENARIOS, "role_fidelity"), (remaining.SCENARIOS, "remaining_roles"), (outcome.SCENARIOS, "step_outcome")):
            self.assertEqual(set(registry), set(SUITES[suite].items), suite)
        for module, suite in ((pipeline, "pipeline"), (remaining, "remaining_roles")):
            own = {f"{s['scenario']}/{s['runtime']}/{s['model']}/{s['arm']}" for s in module.build_matrix()}
            self.assertEqual(own, {f"{c.item}/{c.runtime}/{c.model}/{c.arm}" for c in cells if c.suite == suite}, suite)
        # Every existing runner receives its task or scenario under the key it looks up.
        for suite, (module, func) in bench.RUNNERS.items():
            source = inspect.getsource(getattr(importlib.import_module(module), func))
            self.assertIn(f'spec["{"task" if suite in ("ablation", "hard") else "scenario"}"]', source, suite)
        for c in cells:
            self.assertEqual(len(c.key.split("/")), 5, c.key)
            self.assertEqual(c.spec()["task"], c.item)
            self.assertEqual(c.spec()["scenario"], c.item)
            self.assertTrue(set(c.roles) <= set(ROLES), c.key)

    def test_full_set_matches_december_reference(self):
        reference = json.loads(REFERENCE.read_text(encoding="utf-8"))
        self.assertEqual({c.key for c in full_cells()}, {t["cell"] for t in reference["trials"]})
        self.assertEqual(len(reference["trials"]), 194)

    def test_small_set_covers_every_role_once_per_executor_model(self):
        cells = set_cells("small")
        self.assertEqual(len(cells), 18)
        self.assertTrue(set(cells) <= set(full_cells()))
        for model in ("sonnet", "gpt-6.2-sol"):
            self.assertEqual(sorted(r for c in cells if c.model == model for r in c.roles), sorted(ROLES), model)
        self.assertTrue(all(c.arm in ("minimal", "auto") for c in cells))

    def test_filters_choose_and_reject_unknown_values(self):
        cells = select_cells(full_cells(), Filters(roles={"judge"}, runtimes={"codex"}, arms={"minimal"}))
        self.assertTrue(cells)
        for c in cells:
            self.assertEqual((c.runtime, c.arm), ("codex", "minimal"))
            self.assertIn("judge", c.roles)
        self.assertEqual(select_cells(full_cells(), Filters(models={"codex/gpt-6.2-sol"})), select_cells(full_cells(), Filters(models={"gpt-6.2-sol"})))
        with self.assertRaisesRegex(ValueError, "models: nope"):
            select_cells(full_cells(), Filters(models={"nope"}))
        with self.assertRaisesRegex(ValueError, "items: typo"):
            select_cells(set_cells("small"), Filters(items={"typo"}))

    def test_plan_is_repeat_major_and_needs_a_positive_repeat(self):
        trials = plan_trials(set_cells("small")[:2], 3)
        self.assertEqual([t.repeat for t in trials], [0, 0, 1, 1, 2, 2])
        with self.assertRaises(ValueError):
            plan_trials(set_cells("small"), 0)

    def test_plan_command_imports_no_runner_and_needs_no_cli(self):
        before = set(sys.modules)
        out = io.StringIO()
        with mock.patch.dict("os.environ", {"PATH": "", "HOME": tempfile.mkdtemp()}), contextlib.redirect_stdout(out):
            code = bench.main(["plan", "--set", "full", "--reference", ""])
        self.assertEqual(code, 0)
        self.assertIn("194 cells, 582 trials", out.getvalue())
        self.assertIn("no model is called", out.getvalue())
        self.assertNotIn("[DONE]", out.getvalue())
        self.assertIn("Expected quota use: unknown", out.getvalue())
        self.assertEqual(set(sys.modules) - before, set())
        self.assertEqual(bench._RUNNER_CACHE, {})

    def test_plan_estimates_quota_from_the_reference(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(bench.main(["plan", "--set", "small", "--repeats", "1"]), 0)
        self.assertIn("from 18 of 18 cells", out.getvalue())
        self.assertIn("context input tokens ~", out.getvalue())


class RecordAndResultFileTests(unittest.TestCase):
    def test_prompt_digest_is_of_the_bytes_sent(self):
        raw = "rôle: héllo".encode("utf-8")
        self.assertEqual(prompt_digest("rôle: héllo"), {"sha256": hashlib.sha256(raw).hexdigest(), "bytes": len(raw)})

    def test_measured_trial_carries_provenance_and_verdict(self):
        trial = plan_trials(set_cells("small")[:1], 1)[0]
        rec = normalize_trial(trial, raw_record("ok", passed=False, score=0.6), "2026-12-23T00:00:00+00:00")
        self.assertEqual((rec["status"], rec["void"], rec["void_reason"]), ("ok", False, None))
        self.assertEqual((rec["passed"], rec["score"]), (False, 0.6))
        self.assertEqual((rec["tokens_in"], rec["tokens_out"], rec["wall_s"]), (1000, 200, 12.5))
        self.assertEqual(rec["model_reported"], ["claude-sonnet-5-5"])
        self.assertEqual(rec["prompts"], [{"role": "judge", "sha256": hashlib.sha256(b"do the task").hexdigest(), "bytes": 11}])
        self.assertEqual((rec["cell"], rec["repeat"], rec["trial_id"]), (trial.cell.key, 0, f"{trial.cell.key}/r0"))

    def test_timeouts_are_measured_and_runner_errors_are_voids(self):
        trial = plan_trials(set_cells("small")[:1], 1)[0]
        timeout = normalize_trial(trial, raw_record("timeout", passed=False, score=0.0), "t0")
        self.assertEqual((timeout["status"], timeout["void"]), ("timeout", False))
        runner = normalize_trial(trial, raw_record("runner_error"), "t0")
        self.assertEqual((runner["status"], runner["void"], runner["void_reason"]), ("void", True, "runner_error"))
        self.assertIn("usage limit", runner["error"])
        self.assertEqual(runner["attempts"], [])

    def test_a_refused_codex_profile_is_retried_on_the_next_one(self):
        codex = next(c for c in set_cells("small") if c.runtime == "codex")
        calls: list[str] = []

        def refuse_twice(spec, timeout_s):
            calls.append(spec["runtime"])
            if calls.count("codex") <= 2:
                return {"telemetry": {"status": "runner_error", "account": f"agent-{calls.count('codex')}", "exit_code": 1, "wall_s": 1.4, "stderr_tail": "usage limit reached"}}
            return raw_record("ok")

        with mock.patch.dict(bench._RUNNER_CACHE, {s: refuse_twice for s in SUITES}):
            rec = bench.run_trial(Trial(codex, 0))
        self.assertEqual((rec["void"], rec["status"], len(calls)), (False, "ok", 3))
        self.assertEqual([a["account"] for a in rec["attempts"]], ["agent-1", "agent-2"])

    def test_a_trial_whose_codex_profiles_all_refuse_is_still_a_void(self):
        codex = next(c for c in set_cells("small") if c.runtime == "codex")
        claude = next(c for c in set_cells("small") if c.runtime == "claude")
        calls: list[str] = []

        def refuse(spec, timeout_s):
            calls.append(spec["runtime"])
            return {"telemetry": {"status": "runner_error", "account": "agent-9", "exit_code": 1, "wall_s": 1.0, "stderr_tail": "usage limit reached"}}

        with mock.patch.dict(bench._RUNNER_CACHE, {s: refuse for s in SUITES}):
            rec = bench.run_trial(Trial(codex, 0))
            codex_calls = len(calls)
            calls.clear()
            plain = bench.run_trial(Trial(claude, 0))
        self.assertEqual((rec["void"], rec["void_reason"], codex_calls), (True, "runner_error", 1 + bench.CODEX_PROFILE_RETRIES))
        self.assertEqual(len(rec["attempts"]), bench.CODEX_PROFILE_RETRIES)
        self.assertEqual((plain["void_reason"], len(calls), plain["attempts"]), ("runner_error", 1, []))

    def test_a_grader_that_raises_is_a_void_not_a_zero(self):
        trial = plan_trials(set_cells("small")[:1], 1)[0]
        crashed = normalize_trial(trial, {"telemetry": {"status": "ok"}, "grade": {"passed": False, "checks": {"grader_exception": False}, "error": "KeyError('x')"}}, "t0")
        self.assertEqual((crashed["void_reason"], crashed["passed"], crashed["score"]), ("grader_exception", None, None))
        self.assertEqual(normalize_trial(trial, {"telemetry": {"status": "ok"}, "grade": {}}, "t0")["void_reason"], "grader_exception")

    def test_multi_stage_status_and_per_stage_digests(self):
        cell = next(c for c in full_cells() if c.suite == "pipeline" and c.arm == "stock_3stage")
        stages = [{"role": r, "status": "ok", **prompt_digest(r)} for r in ("curator", "champion", "builder")]
        rec = normalize_trial(Trial(cell, 0), {"telemetry": {"statuses": ["ok"] * 3}, "prompt_digests": stages, "grade": {"passed": True, "score": 1.0}}, "t0")
        self.assertEqual(rec["status"], "ok")
        self.assertEqual([p["role"] for p in rec["prompts"]], ["curator", "champion", "builder"])
        broken = normalize_trial(Trial(cell, 0), {"telemetry": {"statuses": ["runner_error", "ok", "ok"]}, "grade": {"passed": True, "score": 1.0}}, "t0")
        self.assertEqual(broken["void_reason"], "runner_error")

    def test_result_file_round_trip_and_schema_check(self):
        trial = plan_trials(set_cells("small")[:1], 1)[0]
        batch = {"schema": SCHEMA, "batch": "t", "trials": [normalize_trial(trial, raw_record(), "t0")]}
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "nested" / "batch.json"
            write_batch(path, batch)
            self.assertEqual(load_batch(path)["trials"][0]["cell"], trial.cell.key)
            self.assertEqual([p.name for p in path.parent.iterdir()], ["batch.json"])
            path.write_text(json.dumps({"schema": "other", "trials": []}), encoding="utf-8")
            with self.assertRaises(ValueError):
                load_batch(path)

    def test_metadata_records_commit_prompt_digests_and_cli_versions(self):
        meta = bench_results.collect_metadata()
        self.assertRegex(meta["loom_commit"], r"^[0-9a-f]{40}$")
        self.assertIn("defaults/roles/minimal/judge.md", meta["prompt_files"])
        self.assertEqual(meta["minimal_prompt_bytes"], sum(f["bytes"] for n, f in meta["prompt_files"].items() if n.startswith("defaults/roles/minimal/") and not n.endswith("README.md")))
        self.assertGreater(meta["minimal_prompt_bytes"], 14_347)
        for key in ("python", "claude_cli", "codex_cli"):
            self.assertTrue(meta["tooling"][key] is None or isinstance(meta["tooling"][key], str), key)

    def test_one_failing_grader_does_not_stop_the_batch(self):
        small = {c.key: c for c in set_cells("small") if c.runtime == "claude"}
        cells = [small[k] for k in ("step_outcome/judge_targeted_noop/claude/sonnet/auto", "remaining_roles/hermit_pass/claude/sonnet/minimal", "role_fidelity/curator_pass/claude/sonnet/minimal", "hard/kicad_pcb_drc_routing/claude/sonnet/minimal")]
        trials = plan_trials(cells, 1)

        def fake(spec, timeout_s):
            if spec["arm"] == "auto" and spec["scenario"] == "judge_targeted_noop":
                raise RuntimeError("grader exploded")
            if spec["scenario"] == "hermit_pass":
                return raw_record("runner_error")
            return raw_record("ok")

        with tempfile.TemporaryDirectory() as td, mock.patch.dict(bench._RUNNER_CACHE, {s: fake for s in SUITES}), contextlib.redirect_stdout(io.StringIO()):
            path = pathlib.Path(td) / "batch.json"
            bench.run_batch({"schema": SCHEMA, "batch": "t", "trials": []}, trials, 4, path, log=lambda *_: None)
            saved = load_batch(path)
        by_id = {t["trial_id"]: t for t in saved["trials"]}
        self.assertEqual(sorted(by_id), sorted(t.trial_id for t in trials))
        self.assertEqual((by_id[trials[0].trial_id]["void"], by_id[trials[0].trial_id]["void_reason"]), (True, "harness_exception"))
        self.assertIn("grader exploded", by_id[trials[0].trial_id]["error"])
        self.assertEqual(by_id[trials[1].trial_id]["void_reason"], "runner_error")
        self.assertEqual(sum(1 for t in saved["trials"] if not t["void"]), len(trials) - 2)

    def test_run_command_writes_one_result_file_with_metadata(self):
        fake = lambda spec, timeout_s: raw_record("ok")  # noqa: E731
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(bench._RUNNER_CACHE, {s: fake for s in SUITES}), mock.patch.object(bench_results, "_cli_version", return_value=None), contextlib.redirect_stdout(io.StringIO()):
            path = pathlib.Path(td) / "batch.json"
            args = ["run", "--set", "small", "--roles", "judge,curator", "--models", "sonnet", "--repeats", "2", "--out", str(path)]
            self.assertEqual(bench.main(args), 0)
            batch = load_batch(path)
            self.assertEqual((batch["set"], batch["planned_trials"], batch["complete"]), ("small", 4, True))
            self.assertEqual(sorted(batch["config"]["filters"]["roles"]), ["curator", "judge"])
            self.assertRegex(batch["loom_commit"], r"^[0-9a-f]{40}$")
            self.assertIn("defaults/roles/minimal/judge.md", batch["prompt_files"])
            self.assertEqual([t["repeat"] for t in batch["trials"]], [0, 1, 0, 1])
            self.assertTrue(all(t["prompts"][0]["sha256"] for t in batch["trials"]))
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(bench.main(["run", "--set", "small", "--out", str(path)]), 2)
            self.assertIn("exists", err.getvalue())

    def test_run_scrubs_the_dispatching_sessions_state(self):
        seen = {}

        def fake(spec, timeout_s):
            seen.update(os.environ)
            return raw_record("ok")

        env = {"LOOM_ROLE": "builder", "LOOM_STEP_TIMEOUT_SECS": "10800", "LOOM_BENCH_CLAUDE_SEATS": "seat-1"}
        with tempfile.TemporaryDirectory() as td, mock.patch.dict(bench._RUNNER_CACHE, {s: fake for s in SUITES}), mock.patch.dict("os.environ", env), mock.patch.object(bench_results, "_cli_version", return_value=None), contextlib.redirect_stdout(io.StringIO()):
            path = pathlib.Path(td) / "batch.json"
            self.assertEqual(bench.main(["run", "--set", "small", "--roles", "judge", "--runtimes", "claude", "--repeats", "1", "--out", str(path)]), 0)
            batch = load_batch(path)
        self.assertEqual(batch["scrubbed_env"], ["LOOM_ROLE", "LOOM_STEP_TIMEOUT_SECS"])
        self.assertNotIn("LOOM_ROLE", seen)
        self.assertNotIn("LOOM_STEP_TIMEOUT_SECS", seen)
        self.assertEqual(seen["LOOM_BENCH_CLAUDE_SEATS"], "seat-1")


class CompareTests(unittest.TestCase):
    def test_report_shows_runs_and_flags_not_enough_runs(self):
        a_cell, b_cell = "s/i/claude/sonnet/minimal", "s/i2/claude/sonnet/minimal"
        before = synthetic_batch("before", {a_cell: [trial_record(a_cell, 0, tokens_in=1000)], b_cell: [trial_record(b_cell, 0, passed=False)]})
        after = synthetic_batch(
            "after",
            {
                a_cell: [trial_record(a_cell, r, passed=r == 0, tokens_in=1000 * (r + 1)) for r in range(3)],
                b_cell: [trial_record(b_cell, 0), trial_record(b_cell, 1, void=True), trial_record(b_cell, 2, status="timeout", passed=False)],
            },
        )
        report = build_report(before, after, min_runs=3)
        rows = {r["cell"]: r for r in report["cells"]}
        self.assertIn("not enough runs (A: 1 valid run, 0 voids)", rows[a_cell]["note"])
        self.assertIn("not enough runs (B: 2 valid runs, 1 void)", rows[b_cell]["note"])
        self.assertEqual((rows[a_cell]["b"]["passes"], rows[a_cell]["b"]["runs"], rows[a_cell]["b"]["tokens_in"]), (1, 3, 2000))
        self.assertEqual((rows[b_cell]["b"]["timeouts"], rows[b_cell]["b"]["voids"]), (1, 1))
        self.assertEqual(report["flagged_cells"], [a_cell, b_cell])
        text = render_markdown(report)
        self.assertIn("| s/i/claude/sonnet/minimal | 1/1 (1.00) | 1.00 | 1 | 0 | 1,000 | 100 | 10.0 | 1/3 (0.33) |", text)
        self.assertIn(f'Cells flagged "{NOT_ENOUGH_RUNS}": 2 of 2.', text)

    def test_enough_runs_are_not_flagged_and_missing_cells_are_named(self):
        cell, gone = "s/i/claude/sonnet/minimal", "s/i/codex/gpt-6.2-sol/stock"
        before = synthetic_batch("before", {cell: [trial_record(cell, r) for r in range(3)], gone: [trial_record(gone, r) for r in range(3)]})
        after = synthetic_batch("after", {cell: [trial_record(cell, r) for r in range(3)]})
        report = build_report(before, after)
        self.assertEqual(report["flagged_cells"], [])
        self.assertEqual(report["matched_cells"], 1)
        self.assertEqual({r["cell"]: r["note"] for r in report["cells"]}[gone], "missing in B")
        self.assertEqual(report["totals"]["a"]["runs"], 3)
        with self.assertRaises(ValueError):
            build_report(before, after, min_runs=0)

    def test_changed_prompt_files_are_listed(self):
        judge, new = "defaults/roles/minimal/judge.md", "defaults/roles/minimal/new.md"
        before = synthetic_batch("before", {})
        before["prompt_files"] = {judge: {"sha256": "a" * 64, "bytes": 1710}}
        after = synthetic_batch("after", {})
        after["prompt_files"] = {judge: {"sha256": "b" * 64, "bytes": 3161}, new: {"sha256": "c" * 64, "bytes": 10}}
        report = build_report(before, after)
        self.assertEqual({c["file"]: c["change"] for c in report["prompt_files_changed"]}, {judge: "changed", new: "added"})
        self.assertIn(f"`{judge}`: 1,710 B -> 3,161 B", render_markdown(report))

    def test_compare_command_on_the_reference_flags_every_cell(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(bench.main(["compare", str(REFERENCE), str(REFERENCE)]), 0)
        self.assertIn("No prompt file differs", out.getvalue())
        self.assertIn(f'Cells flagged "{NOT_ENOUGH_RUNS}": 194 of 194.', out.getvalue())

    def test_compare_command_rejects_a_non_batch_file(self):
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "x.json"
            path.write_text("{}", encoding="utf-8")
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                code = bench.main(["compare", str(path), str(REFERENCE)])
        self.assertEqual(code, 2)
        self.assertIn("not a benchmark batch", err.getvalue())


class GraderIsolationTests(unittest.TestCase):
    """The grader never writes held-out checks into the agent's workspace."""

    @staticmethod
    def _pairs():
        import hard_ablation_bench as hard
        import pipeline_unhobbling_bench as pipeline
        import remaining_roles_bench as remaining
        import role_fidelity_bench as fidelity
        import step_outcome_bench as outcome
        import tasks

        for registry in (tasks.TASKS, hard.HARD_TASKS, fidelity.SCENARIOS, remaining.SCENARIOS, outcome.SCENARIOS):
            for item, (setup, grade) in registry.items():
                yield item, setup, grade
        for item in ("well_specified", "underspecified"):
            yield item, (lambda ws, st, arm, item=item: pipeline.setup_workspace(ws, st, item, arm)), pipeline.grade_workspace

    @staticmethod
    def _setup(setup, ws, st, arm):
        params = list(inspect.signature(setup).parameters)
        if "runtime" in params:
            setup(ws, st, arm, "claude", "executor")
        elif len(params) == 2:
            setup(ws, arm)
        else:
            setup(ws, st, arm)

    @staticmethod
    def _grade(grade, ws, st):
        params = list(inspect.signature(grade).parameters)
        return grade(ws) if len(params) == 1 else grade(ws, st, "") if "final_reply" in params else grade(ws, st)

    @staticmethod
    def _files(ws: pathlib.Path) -> dict[str, bytes]:
        out = {}
        for path in ws.rglob("*"):
            rel = path.relative_to(ws)
            if path.is_file() and not path.is_symlink() and ".git" not in rel.parts and not CACHE_PARTS.intersection(rel.parts) and path.suffix != ".pyc":
                out[rel.as_posix()] = path.read_bytes()
        return out

    def test_graders_add_no_held_out_file_to_the_workspace(self):
        for item, setup, grade in self._pairs():
            for arm in ("stock", "minimal"):
                with self.subTest(item=item, arm=arm), tempfile.TemporaryDirectory() as td_ws, tempfile.TemporaryDirectory() as td_st:
                    ws, st = pathlib.Path(td_ws).resolve(), pathlib.Path(td_st).resolve()
                    self._setup(setup, ws, st, arm)
                    before = self._files(ws)
                    self._grade(grade, ws, st)
                    after = self._files(ws)
                    self.assertEqual(set(after) - set(before), set(), f"grader added {set(after) - set(before)}")
                    self.assertEqual({k for k in before if before[k] != after.get(k)}, set(), "grader changed a workspace file")

    def test_setup_plants_no_grader_code_in_the_workspace(self):
        for item, setup, grade in self._pairs():
            module = inspect.getmodule(grade)
            others = "\n".join(inspect.getsource(fn) for name, fn in vars(module).items() if inspect.isfunction(fn) and not name.startswith("grade_"))
            constants = [v for name, v in vars(module).items() if re.search(r"HELD_OUT|GRADER", name) and isinstance(v, str)]
            needles = [line.strip() for text in [inspect.getsource(grade), *constants] for line in text.splitlines() if len(line.strip()) >= 48 and ('"' in line or "(" in line) and not line.strip().startswith("#") and line not in others]
            with self.subTest(item=item), tempfile.TemporaryDirectory() as td_ws, tempfile.TemporaryDirectory() as td_st:
                ws, st = pathlib.Path(td_ws).resolve(), pathlib.Path(td_st).resolve()
                self._setup(setup, ws, st, "minimal")
                hits = [(name, line) for name, raw in self._files(ws).items() for line in needles if line.encode("utf-8") in raw]
                self.assertEqual(hits, [], f"grader-only lines found in the workspace")


class MockForgeDaemonTests(unittest.TestCase):
    """The step_outcome fixture links its mock onto PATH first as `loom-daemon`. Real-daemon
    subcommands must reach the real binary, not re-exec the mock until the trial times out."""

    @staticmethod
    def _mock(args: list[str], *, on_path: bool = False, override: bool = False) -> tuple[subprocess.CompletedProcess, dict]:
        import step_outcome_bench as outcome

        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td).resolve()
            mock_bin, real_bin = root / "mock_bin", root / "real_bin"
            mock_bin.mkdir()
            driver = root / "driver.py"
            driver.write_text(outcome._MOCK_FORGE_W4, encoding="utf-8")
            driver.chmod(0o755)
            (mock_bin / "loom-daemon").symlink_to(driver)
            state = root / "state.json"
            state.write_text("{}", encoding="utf-8")
            path = [mock_bin, pathlib.Path(sys.executable).parent]
            env = {"MOCK_FORGE_STATE_FILE": str(state)}
            if on_path or override:
                real_bin.mkdir()
                (real_bin / "loom-daemon").write_text('#!/bin/sh\necho "REAL $*"\n', encoding="utf-8")
                (real_bin / "loom-daemon").chmod(0o755)
                if on_path:
                    path.insert(1, real_bin)
                if override:
                    env["REAL_LOOM_DAEMON_BIN"] = str(real_bin / "loom-daemon")
            env["PATH"] = ":".join(map(str, path))
            proc = subprocess.run([sys.executable, str(mock_bin / "loom-daemon"), *args], capture_output=True, text=True, timeout=20, env=env, check=False)
            return proc, json.loads(state.read_text(encoding="utf-8"))

    def test_pass_through_reaches_the_real_daemon_listed_after_the_mock(self):
        for args in (["tokens", "select", "--help"], ["expand-prompt", "--help"], ["accounts", "list"]):
            with self.subTest(args=args):
                proc, state = self._mock(args, on_path=True)
                self.assertEqual((proc.returncode, proc.stdout), (0, "REAL " + " ".join(args) + "\n"))
                self.assertEqual(state, {})

    def test_override_still_names_the_real_daemon(self):
        proc, state = self._mock(["tokens", "select", "--help"], override=True)
        self.assertEqual((proc.returncode, proc.stdout), (0, "REAL tokens select --help\n"))
        self.assertEqual(state, {})

    def test_without_a_real_daemon_the_mock_answers_instead_of_looping(self):
        proc, state = self._mock(["tokens", "select", "--help"])
        self.assertEqual(proc.returncode, 0)
        self.assertNotIn("REAL", proc.stdout)
        self.assertEqual(state["calls"], [{"prog": "loom-daemon", "argv": ["tokens", "select", "--help"]}])


class DecemberReferenceTests(unittest.TestCase):
    def test_reference_is_reproducible_from_the_report(self):
        doc = HERE.parents[2] / "docs" / "research" / "scaffolding-ablation-2026-12.md"
        committed = json.loads(REFERENCE.read_text(encoding="utf-8"))["trials"]
        self.assertEqual(sorted(importer.parse_doc(doc.read_text(encoding="utf-8")), key=lambda t: t["trial_id"]), committed)

    def test_reference_numbers_carry_provenance_limits(self):
        reference = json.loads(REFERENCE.read_text(encoding="utf-8"))
        self.assertEqual(reference["minimal_prompt_bytes"], 14_347)
        self.assertTrue(reference["complete"])
        self.assertTrue(all(t["repeat"] == 0 and not t["void"] for t in reference["trials"]))


if __name__ == "__main__":
    unittest.main()
