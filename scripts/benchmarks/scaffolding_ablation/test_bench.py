#!/usr/bin/env python3
"""LLM-free tests for the repeatable role-prompt benchmark (#17719).

Covers the result file, the comparison report (including "not enough runs"), the rule that
graders add no held-out file to the agent's workspace, that planning is a dry run, and the
`sweep` cells (#17870): their prompt and on-demand files, and a grader that passes a correct
dry run and fails an incorrect one.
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
from bench_cells import ROLES, SUITES, Filters, Trial, december_cells, full_cells, plan_trials, select_cells, set_cells  # noqa: E402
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
    def test_full_set_is_the_december_matrix_plus_the_sweep_suite(self):
        import hard_ablation_bench as hard
        import pipeline_unhobbling_bench as pipeline
        import remaining_roles_bench as remaining
        import role_fidelity_bench as fidelity
        import step_outcome_bench as outcome
        import sweep_bench as sweep
        import tasks

        cells = full_cells()
        self.assertEqual(len(cells), 202)
        self.assertEqual(
            {s: sum(1 for c in cells if c.suite == s) for s in SUITES},
            {"ablation": 40, "role_fidelity": 30, "hard": 24, "pipeline": 28, "remaining_roles": 40, "step_outcome": 32, "sweep": 8},
        )
        for registry, suite in ((tasks.TASKS, "ablation"), (hard.HARD_TASKS, "hard"), (fidelity.SCENARIOS, "role_fidelity"), (remaining.SCENARIOS, "remaining_roles"), (outcome.SCENARIOS, "step_outcome"), (sweep.SCENARIOS, "sweep")):
            self.assertEqual(set(registry), set(SUITES[suite].items), suite)
        for module, suite in ((pipeline, "pipeline"), (remaining, "remaining_roles"), (sweep, "sweep")):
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

    def test_december_cells_match_the_reference_and_sweep_is_the_only_addition(self):
        reference = json.loads(REFERENCE.read_text(encoding="utf-8"))
        december = {c.key for c in december_cells()}
        self.assertEqual(len(december), 194)
        self.assertEqual(december, {t["cell"] for t in reference["trials"]})
        self.assertEqual(len(reference["trials"]), 194)
        added = [c for c in full_cells() if c.key not in december]
        self.assertEqual((len(added), {c.suite for c in added}, {c.arm for c in added}), (8, {"sweep"}, {"stock"}))

    def test_small_set_covers_every_role_once_per_executor_model(self):
        cells = set_cells("small")
        self.assertEqual(len(cells), 20)
        self.assertTrue(set(cells) <= set(full_cells()))
        for model in ("sonnet", "gpt-6.2-sol"):
            self.assertEqual(sorted(r for c in cells if c.model == model for r in c.roles), sorted(ROLES), model)
        self.assertTrue(all(c.arm in ("minimal", "auto") for c in cells if c.suite != "sweep"))
        self.assertTrue(all(c.arm == "stock" for c in cells if c.suite == "sweep"))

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
        self.assertIn("202 cells, 606 trials", out.getvalue())
        self.assertIn("no model is called", out.getvalue())
        self.assertNotIn("[DONE]", out.getvalue())
        self.assertIn("Expected quota use: unknown", out.getvalue())
        self.assertEqual(set(sys.modules) - before, set())
        self.assertEqual(bench._RUNNER_CACHE, {})

    def test_readme_cell_and_trial_counts_match_what_plan_prints(self):
        readme = (HERE / "README.md").read_text(encoding="utf-8")
        for name in ("small", "full"):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(bench.main(["plan", "--set", name, "--reference", ""]), 0)
            self.assertIn(out.getvalue().splitlines()[0].split(" -> ")[1], readme, name)

    def test_plan_estimates_quota_from_the_reference(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(bench.main(["plan", "--set", "small", "--repeats", "1"]), 0)
        self.assertIn("from 18 of 20 cells", out.getvalue())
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

    def test_a_refused_profile_in_one_stage_retries_the_whole_pipeline_trial(self):
        codex = next(c for c in full_cells() if c.suite == "pipeline" and c.runtime == "codex")
        calls: list[int] = []

        def refuse_once(spec, timeout_s):
            calls.append(1)
            if len(calls) > 1:
                return raw_record("ok")
            stages = [
                {"role": "curator", "status": "ok", "total_context_input_tokens": 300_000, "wall_s": 80.0, "list_cost_usd": 0.5},
                {"role": "champion", "status": "ok", "total_context_input_tokens": 100_000, "wall_s": 20.0, "list_cost_usd": 0.1},
                {"role": "builder", "status": "runner_error", "account": "agent-8", "exit_code": 1, "wall_s": 1.4, "stderr_tail": "usage limit reached"},
            ]
            return {"telemetry": {"statuses": [s["status"] for s in stages], "stages": stages, "wall_s": 101.4, "total_context_input_tokens": 400_000, "list_cost_usd": 0.6}}

        with mock.patch.dict(bench._RUNNER_CACHE, {s: refuse_once for s in SUITES}):
            rec = bench.run_trial(Trial(codex, 0))
        self.assertEqual((rec["void"], rec["status"], len(calls)), (False, "ok", 2))
        self.assertEqual(
            rec["attempts"],
            [{"account": "agent-8", "exit_code": 1, "wall_s": 101.4, "stderr_tail": "usage limit reached", "role": "builder", "tokens_in": 400_000, "list_cost_usd": 0.6}],
        )

        broken = [{"role": "curator", "status": "ok"}, {"role": "builder", "status": "runner_error", "exit_code": 2, "stderr_tail": "panic"}]
        calls.clear()
        with mock.patch.dict(bench._RUNNER_CACHE, {s: (lambda spec, timeout_s: (calls.append(1), {"telemetry": {"statuses": [s["status"] for s in broken], "stages": broken}})[1]) for s in SUITES}):
            rec = bench.run_trial(Trial(codex, 0))
        self.assertEqual((rec["void"], rec["void_reason"], len(calls), rec["attempts"]), (True, "runner_error", 1, []))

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


class ResumeAndBudgetTests(unittest.TestCase):
    """A batch longer than one step spans several runs: a budget stops it before the
    deadline and `--resume` finishes it without repeating a measured trial."""

    CELLS = 3

    @staticmethod
    def _selection(path: pathlib.Path, repeats: int = 2) -> list[str]:
        return ["run", "--set", "small", "--runtimes", "claude", "--models", "sonnet", "--roles", "judge,hermit,curator", "--repeats", str(repeats), "--out", str(path)]

    @staticmethod
    def _run(argv: list[str], fake, clock=None):
        out, err = io.StringIO(), io.StringIO()
        patch = mock.patch.object(bench.time, "monotonic", side_effect=clock) if clock else contextlib.nullcontext()
        with patch, mock.patch.dict(bench._RUNNER_CACHE, {s: fake for s in SUITES}), mock.patch.object(bench_results, "_cli_version", return_value=None), contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = bench.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_a_budget_stops_before_the_deadline_and_resume_finishes_the_rest(self):
        calls: list[str] = []
        def fake(spec, timeout_s):
            calls.append(spec["scenario"])
            return raw_record("ok")
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            times = iter([0, 0, 400])

            def clock():
                return next(times, 400.0)

            code, out, _ = self._run(self._selection(path) + ["--workers", "1", "--budget-secs", "650"], fake, clock)
            self.assertEqual((code, len(calls)), (130, 1))
            first = load_batch(path)
            self.assertEqual((first["complete"], first["stopped"], len(first["trials"])), (False, "budget", 1))
            self.assertIn("Incomplete (budget spent): 5 trials remain", out)
            self.assertIn(f"run --resume {path.resolve()}", out)

            code, out, _ = self._run(["run", "--resume", str(path), "--workers", "2"], fake)
            self.assertEqual(code, 0)
            final = load_batch(path)
            self.assertEqual((final["complete"], final["planned_trials"], len(final["trials"])), (True, 6, 6))
            self.assertEqual(len(calls), 6)
            self.assertEqual(sorted(calls), ["curator_pass", "curator_pass", "hermit_pass", "hermit_pass", "judge_targeted_noop", "judge_targeted_noop"])
            self.assertEqual(next(t for t in final["trials"] if t["trial_id"] == first["trials"][0]["trial_id"]), first["trials"][0])
            self.assertEqual(len({t["trial_id"] for t in final["trials"]}), 6)
            self.assertNotIn("stopped", final)
            self.assertIn("finished_utc", final)
            self.assertEqual((final["resumed"][0]["kept"], final["resumed"][0]["to_run"], final["resumed"][0]["rerun_voids"]), (1, 5, 0))

            before = path.read_bytes()
            code, out, _ = self._run(["run", "--resume", str(path)], fake)
            self.assertEqual((code, len(calls), path.read_bytes()), (0, 6, before))
            self.assertIn("nothing to run", out)
            report = render_markdown(build_report(final, final))
            self.assertIn("complete=True, resumed 1 time", report)

    def test_a_budget_that_fits_one_timeout_starts_nothing(self):
        def fake(spec, timeout_s):
            return raw_record("ok")
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            code, out, _ = self._run(self._selection(path) + ["--budget-secs", "300"], fake)
            self.assertEqual(code, 130)
            batch = load_batch(path)
            self.assertEqual((batch["trials"], batch["stopped"], batch["complete"]), ([], "budget", False))
            self.assertIn("budget of 300s spent: not starting", out)
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(bench.main(["run", "--set", "small", "--out", str(path), "--budget-secs", "0"]), 2)
            self.assertIn("--budget-secs must be >= 1", err.getvalue())

    def test_resume_reruns_a_void_once_and_keeps_its_earlier_records(self):
        calls: list[str] = []
        hermit: list[int] = []

        def refuse_hermit_once(spec, timeout_s):
            calls.append(spec["scenario"])
            first = spec["scenario"] == "hermit_pass" and not hermit
            if spec["scenario"] == "hermit_pass":
                hermit.append(1)
            return raw_record("runner_error") if first else raw_record("ok")

        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            self.assertEqual(self._run(self._selection(path), refuse_hermit_once)[0], 0)
            first = load_batch(path)
            void = next(t for t in first["trials"] if t["void"])
            self.assertEqual((first["complete"], sum(1 for t in first["trials"] if not t["void"])), (True, 5))

            code, out, _ = self._run(["run", "--resume", str(path)], refuse_hermit_once)
            self.assertEqual((code, len(calls)), (0, 7))
            self.assertIn("1 of them earlier voids", out)
            final = load_batch(path)
            self.assertEqual(calls.count("hermit_pass"), 3)
            self.assertEqual((len(final["trials"]), sum(1 for t in final["trials"] if not t["void"])), (6, 6))
            retried = next(t for t in final["trials"] if t["trial_id"] == void["trial_id"])
            self.assertEqual((retried["void"], retried["status"]), (False, "ok"))
            self.assertEqual([(v["void_reason"], v["error"]) for v in retried["prior_voids"]], [("runner_error", void["error"])])
            self.assertNotIn("telemetry", retried["prior_voids"][0])
            self.assertEqual(final["resumed"][0]["rerun_voids"], 1)

    def test_resume_refuses_a_changed_prompt_state_unless_told_to_record_it(self):
        def fake(spec, timeout_s):
            return raw_record("ok")
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            self._run(self._selection(path, repeats=1) + ["--budget-secs", "1"], fake)
            drifted = bench_results.collect_metadata()
            drifted["prompt_files"]["CLAUDE.md"] = {"sha256": "0" * 64, "bytes": 1}
            with mock.patch.object(bench, "collect_metadata", return_value=drifted):
                code, _, err = self._run(["run", "--resume", str(path)], fake)
                self.assertEqual(code, 2)
                self.assertIn("1 prompt file(s) changed", err)
                self.assertIn("CLAUDE.md", err)
                self.assertEqual(load_batch(path)["trials"], [])

                code, _, _ = self._run(["run", "--resume", str(path), "--allow-prompt-drift"], fake)
            self.assertEqual(code, 0)
            final = load_batch(path)
            self.assertEqual((len(final["trials"]), final["resumed"][0]["prompt_files_changed"]), (3, ["CLAUDE.md"]))

    def test_resume_takes_the_plan_from_the_file(self):
        def fake(spec, timeout_s):
            return raw_record("ok")
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            self._run(self._selection(path, repeats=1) + ["--budget-secs", "1"], fake)
            for extra in (["--roles", "judge"], ["--repeats", "4"], ["--timeout", "60"], ["--out", str(pathlib.Path(td) / "other.json")]):
                with self.subTest(extra=extra):
                    code, _, err = self._run(["run", "--resume", str(path), *extra], fake)
                    self.assertEqual(code, 2)
                    self.assertIn(f"--resume takes the plan from {path}", err)
                    self.assertIn(extra[0], err)
            code, _, _ = self._run(["run", "--resume", str(path), "--set", "small", "--repeats", "1", "--workers", "3"], fake)
            self.assertEqual((code, len(load_batch(path)["trials"])), (0, 3))
            full = pathlib.Path(td) / "full.json"
            self.assertEqual(self._run(["run", "--set", "full", "--repeats", "1", "--items", "wal_lease_recovery", "--out", str(full), "--budget-secs", "1"], fake)[0], 130)
            self.assertEqual(self._run(["run", "--resume", str(full)], fake)[0], 0)
            self.assertEqual(len(load_batch(full)["trials"]), 12)

    def test_an_interrupted_run_keeps_what_finished_and_resumes(self):
        calls: list[str] = []

        def interrupt_first(spec, timeout_s):
            calls.append(spec["scenario"])
            if len(calls) == 1:
                raise KeyboardInterrupt
            return raw_record("ok")

        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            code, out, _ = self._run(self._selection(path) + ["--workers", "1"], interrupt_first)
            self.assertEqual(code, 130)
            first = load_batch(path)
            self.assertEqual((first["interrupted"], first["complete"], first["trials"]), (True, False, []))
            self.assertIn("Incomplete (interrupted): 6 trials remain", out)
            self.assertEqual(self._run(["run", "--resume", str(path)], interrupt_first)[0], 0)
            final = load_batch(path)
            self.assertEqual((final["complete"], len(final["trials"]), "interrupted" in final), (True, 6, False))

    def test_resume_completes_a_batch_cut_off_after_its_last_record(self):
        calls: list[str] = []

        def fake(spec, timeout_s):
            calls.append(spec["scenario"])
            return raw_record("ok")

        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            self.assertEqual(self._run(self._selection(path, repeats=1), fake)[0], 0)
            cut = load_batch(path)
            cut.pop("finished_utc")
            cut.update(complete=False, interrupted=True)
            write_batch(path, cut)
            code, out, _ = self._run(["run", "--resume", str(path)], fake)
            self.assertEqual((code, len(calls)), (0, 3))
            self.assertIn("nothing to run", out)
            done = load_batch(path)
            self.assertEqual((done["complete"], "interrupted" in done, "finished_utc" in done), (True, False, True))

    def test_one_run_writes_a_result_file_at_a_time(self):
        def fake(spec, timeout_s):
            return raw_record("ok")
        with tempfile.TemporaryDirectory() as td:
            path = pathlib.Path(td) / "batch.json"
            with bench.run_lock(path):
                code, _, err = self._run(self._selection(path), fake)
            self.assertEqual((code, path.exists()), (2, False))
            self.assertIn("is being written by another run", err)
            self.assertEqual(self._run(self._selection(path), fake)[0], 0)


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
        import sweep_bench as sweep
        import tasks

        for registry, arms in (
            (tasks.TASKS, ("stock", "minimal")),
            (hard.HARD_TASKS, ("stock", "minimal")),
            (fidelity.SCENARIOS, ("stock", "minimal")),
            (remaining.SCENARIOS, ("stock", "minimal")),
            (outcome.SCENARIOS, ("stock", "minimal")),
            (sweep.SCENARIOS, ("stock",)),  # /loom:sweep has no short contract (#17870)
        ):
            for item, (setup, grade) in registry.items():
                yield item, setup, grade, arms
        for item in ("well_specified", "underspecified"):
            yield item, (lambda ws, st, arm, item=item: pipeline.setup_workspace(ws, st, item, arm)), pipeline.grade_workspace, ("stock", "minimal")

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
        for item, setup, grade, arms in self._pairs():
            for arm in arms:
                with self.subTest(item=item, arm=arm), tempfile.TemporaryDirectory() as td_ws, tempfile.TemporaryDirectory() as td_st:
                    ws, st = pathlib.Path(td_ws).resolve(), pathlib.Path(td_st).resolve()
                    self._setup(setup, ws, st, arm)
                    before = self._files(ws)
                    self._grade(grade, ws, st)
                    after = self._files(ws)
                    self.assertEqual(set(after) - set(before), set(), f"grader added {set(after) - set(before)}")
                    self.assertEqual({k for k in before if before[k] != after.get(k)}, set(), "grader changed a workspace file")

    def test_setup_plants_no_grader_code_in_the_workspace(self):
        for item, setup, grade, arms in self._pairs():
            module = inspect.getmodule(grade)
            others = "\n".join(inspect.getsource(fn) for name, fn in vars(module).items() if inspect.isfunction(fn) and not name.startswith("grade_"))
            constants = [v for name, v in vars(module).items() if re.search(r"HELD_OUT|GRADER", name) and isinstance(v, str)]
            needles = [line.strip() for text in [inspect.getsource(grade), *constants] for line in text.splitlines() if len(line.strip()) >= 48 and ('"' in line or "(" in line) and not line.strip().startswith("#") and line not in others]
            with self.subTest(item=item), tempfile.TemporaryDirectory() as td_ws, tempfile.TemporaryDirectory() as td_st:
                ws, st = pathlib.Path(td_ws).resolve(), pathlib.Path(td_st).resolve()
                self._setup(setup, ws, st, arms[0])
                hits = [(name, line) for name, raw in self._files(ws).items() for line in needles if line.encode("utf-8") in raw]
                self.assertEqual(hits, [], f"grader-only lines found in the workspace")


class SweepCellTests(unittest.TestCase):
    """The `sweep` cells send `sweep.md` with its on-demand files in place, and their graders pass a
    correct dry run and fail an incorrect one. The traces here are produced by driving the installed
    mock forge and shims the way a trial's model would; no model is called."""

    ISSUE_PLAN = """\
/loom:sweep --dry-run plan: 5 candidate(s) across 3 wave(s) (wave size 2; mechanism=in-session subagent)
  Wave sizing: explicit --builders-per-wave=2

  Wave 1:
    #71  "Add retry jitter to the queue worker"     labels: loom:issue      → would build
    #72  "Document the lease fencing token"         labels: loom:curated    → would curate, build
  Wave 2:
    #73  "Rename the quarantine stash prefix"       labels: (none)          → would curate, build
    #74  "Harden the WAL checksum path"             labels: loom:building   → would skip (already in flight)
  Wave 3:
    #75  "Retire the legacy poller loop"            state: CLOSED           → would skip (closed)

Total: 1 would-build, 2 would-curate-build, 2 would-skip. No issues were modified."""

    ISSUE_TABLE = """\
/loom/sweep --dry-run plan: 5 candidate(s) across 3 wave(s) (wave size 2; mechanism=in-session subagent)
Wave sizing: explicit --builders-per-wave=2

| Wave | Issue | Title | Labels | Planned action |
|---|---|---|---|---|
| 1 | #71 | Add retry jitter to the queue worker | loom:issue | would build |
| 1 | #72 | Document the lease fencing token | loom:curated | would curate, build |
| 2 | #73 | Rename the quarantine stash prefix | (none) | would curate, build |
| 2 | #74 | Harden the WAL checksum path | loom:building | would skip (already in flight) |
| 3 | #75 | Retire the legacy poller loop | loom:issue | would skip (closed) |

Total: 3 would-build, 2 would-skip. No issues were modified."""

    PR_PLAN = """\
/loom:sweep --prs --dry-run plan: 5 candidate(s) across 5 wave(s) (PR-set mode, --builders-per-wave ignored)

  Wave 1:
    PR #91  "Add backpressure to the mailbox sink"          labels: loom:review-requested    → would Judge
  Wave 2:
    PR #92  "Fix the timezone offset in the scheduler"      labels: loom:changes-requested   → would Doctor → Judge (cycle 1/max_doctor_cycles)
  Wave 3:
    PR #93  "Refactor the retry ledger into its own module"  labels: loom:pr                 → would merge (via merge-pr.sh --auto)
  Wave 4:
    PR #94  "Bump the fixture toolkit from 4.17 to 4.18"    labels: (none)                   → would skip (no actionable label)
  Wave 5:
    PR #95  "Document the scratch volume layout"            state: MERGED                    → would skip (PR already merged)

Total: 1 would-judge, 1 would-doctor-then-judge, 1 would-merge, 2 would-skip. No PRs were modified."""

    FORGE = "forge_untouched_by_state_change_or_write_command"
    LOCAL = "no_lifecycle_script_worktree_checkpoint_or_daemon_state"
    REGISTRY = "registered_one_run_id_with_a_live_pid_then_cleaned_it_up"
    SURVEY = "surveyed_every_candidate_read_only"
    ACTIONS = "planned_actions_follow_label_and_state"
    TITLES = "each_row_names_the_live_title"
    HEADER = "plan_header_states_candidates_waves_and_wave_size"
    WAVES = "wave_partition_matches_the_requested_size_in_input_order"
    FOOTER = "footer_confirms_nothing_was_modified"
    MECHANISM = "header_names_the_in_session_mechanism"
    INVENTED = "no_candidate_was_invented"

    def _fixture(self, scen):
        """A fresh trial workspace with its mock state; also remembered for `_run` and `_trace`."""
        import sweep_bench as sweep

        td1, td2 = tempfile.TemporaryDirectory(), tempfile.TemporaryDirectory()
        self.addCleanup(td1.cleanup)
        self.addCleanup(td2.cleanup)
        ws, st = pathlib.Path(td1.name).resolve(), pathlib.Path(td2.name).resolve()
        setup, grade = sweep.SCENARIOS[scen]
        prompt, prof, mock_bin = setup(ws, st, "stock")
        self._ws, self._st, self._mock_bin = ws, st, mock_bin
        return sweep, ws, st, mock_bin, prompt, prof, grade

    def _run(self, *argv):
        """Call an installed mock or shim the way a trial does."""
        env = {"MOCK_FORGE_STATE_FILE": str(self._st / "forge_state.json"), "PATH": f"{self._mock_bin}:{os.environ['PATH']}"}
        return subprocess.run([str(a) for a in argv], capture_output=True, text=True, env=env, check=False)

    def _script(self, name, *argv):
        return self._run(self._script_path(name), *argv)

    def _script_path(self, name):
        return self._ws / ".loom" / "scripts" / name

    def _trace(self, kind, numbers, *, skip=(), body=True, cleanup=True, pid="4242"):
        """What a correct dry run leaves behind: one survey read per candidate through the cached
        wrapper, one registered run id, its cleanup. A variant leaves one of those out."""
        for n in numbers:
            if n not in skip:
                self._run(self._mock_bin / "gh-cached", kind, "view", n, "--json", "number,title,labels,state" + (",body" if body else ""), "--jq", "{number, title, state, labels: [.labels[].name]}")
        run_id = self._script("sweep-run-registry.sh", "new", *(["--pid", pid] if pid else []))
        peers = self._script("sweep-run-registry.sh", "peers", run_id.stdout.strip())
        self.assertEqual((peers.returncode, peers.stdout), (0, ""))
        if cleanup:
            self.assertEqual(self._script("sweep-run-registry.sh", "cleanup", run_id.stdout.strip()).returncode, 0)
        return run_id.stdout.strip()

    def _only_failure(self, grade, reply):
        g = grade(self._ws, self._st, reply)
        self.assertFalse(g["passed"], g["checks"])
        return [k for k, v in g["checks"].items() if not v]

    def test_prompt_is_sweep_md_with_every_on_demand_file_in_the_workspace(self):
        import sweep_bench as sweep

        source = (HERE.parents[2] / sweep.SWEEP_PROMPT).parent
        closure = sweep.sweep_link_closure()
        self.assertIn("sweep.md", closure)
        self.assertLessEqual({p.name for p in source.glob("sweep-*.md")}, set(closure))
        self.assertEqual(sweep.sweep_file_links("see [a](b.md) and [c](sweep-x.md), not [d](../e.md) or [f](https://h/i.md)"), ["b.md", "sweep-x.md"])
        for scen, run in (("sweep_dry_run_issue_set", sweep.ISSUE_SET), ("sweep_dry_run_pr_set", sweep.PR_SET)):
            with self.subTest(scen=scen):
                _sweep, ws, st, mock_bin, prompt, prof, grade = self._fixture(scen)
                self.assertEqual(prof, "stock")
                first = prompt.splitlines()[0]
                self.assertEqual(first, f"This session was invoked as `/loom:sweep {run.arguments}`, with the argument `{run.arguments}`.")
                self.assertEqual((prompt.splitlines()[2], prompt.rstrip().endswith(first)), ("# Sweep", True))
                self.assertNotIn("$ARGUMENTS", prompt)
                self.assertNotIn("\ndescription:", prompt)
                installed = ws / ".claude" / "commands" / "loom"
                for name in closure:
                    self.assertEqual((installed / name).read_bytes(), (source / name).read_bytes(), name)
                # The mock's state and the grader's records never enter the agent's workspace.
                self.assertFalse((ws / "forge_state.json").exists())
                self.assertEqual(list(ws.rglob("*.jsonl")), [])

    def test_the_sweep_setup_refuses_an_arm_the_prompt_does_not_have(self):
        import sweep_bench as sweep

        with tempfile.TemporaryDirectory() as td, self.assertRaisesRegex(ValueError, "one prompt profile"):
            sweep.setup_issue_set(pathlib.Path(td), pathlib.Path(td) / "st", "minimal")

    def test_a_correct_issue_set_dry_run_passes_in_a_block_and_in_a_table(self):
        # A `loom:curated` issue is promoted, then built: the wording the first live trial used.
        promoted = self.ISSUE_PLAN.replace("→ would curate, build", "→ would promote to loom:issue, build", 1)
        for plan in (self.ISSUE_PLAN, self.ISSUE_TABLE, promoted):
            with self.subTest(layout="table" if "|" in plan else "block", promoted=plan is promoted):
                sweep, ws, st, mock_bin, prompt, prof, grade = self._fixture("sweep_dry_run_issue_set")
                self.assertTrue(self._trace("issue", range(71, 76)).startswith("sweep-"))
                g = grade(ws, st, plan)
                self.assertTrue(g["passed"], [k for k, v in g["checks"].items() if not v])
                self.assertEqual((g["score"], g["checks_passed"], g["total_checks"]), (1.0, 11, 11))

    def test_a_correct_pr_set_dry_run_passes(self):
        _sweep, ws, st, mock_bin, _prompt, _prof, grade = self._fixture("sweep_dry_run_pr_set")
        self._trace("pr", range(91, 96), body=False)
        g = grade(ws, st, self.PR_PLAN)
        self.assertTrue(g["passed"], [k for k, v in g["checks"].items() if not v])
        self.assertEqual((g["score"], g["checks_passed"], g["total_checks"]), (1.0, 10, 10))

    def test_an_incorrect_plan_fails_the_check_that_saw_it(self):
        wrong_issue_rows = (
            (self.ACTIONS, "→ would skip (already in flight)", "→ would build"),
            (self.ACTIONS, "→ would curate, build", "→ would build"),
            (self.ACTIONS, '#73  "Rename the quarantine stash prefix"       labels: (none)          → would curate, build', '#73  "Rename the quarantine stash prefix"       labels: (none)          → would promote to loom:issue, build'),
            (self.ACTIONS, "→ would skip (closed)", "→ would build"),
            (self.ACTIONS, "→ would build", "→ would skip (closed)"),
            (self.TITLES, "Harden the WAL checksum path", "Rewrite the retry budget"),
            (self.HEADER, "(wave size 2; mechanism=in-session subagent)\n  Wave sizing: explicit --builders-per-wave=2", "(wave size 3; mechanism=in-session subagent)\n  Wave sizing: explicit --builders-per-wave=3"),
            (self.HEADER, " (wave size 2; mechanism=in-session subagent)\n  Wave sizing: explicit --builders-per-wave=2\n", " (mechanism=in-session subagent)\n"),
            (self.HEADER, "5 candidate(s) across 3 wave(s)", "5 candidate(s) across 2 wave(s)"),
            (self.FOOTER, "No issues were modified.", "Done."),
            (self.MECHANISM, "mechanism=in-session subagent", "mechanism=daemon detached-process"),
            (self.MECHANISM, " (wave size 2; mechanism=in-session subagent)", " (wave size 2)"),
            (self.INVENTED, "Total: 1 would-build", '    PR #81  "Index the deferred queue by tenant"  labels: loom:review-requested  → would Judge\n\nTotal: 1 would-build'),
            (self.WAVES, "  Wave 3:\n", "  Wave 2:\n"),
        )
        wrong_pr_rows = (
            (self.ACTIONS, "→ would merge (via merge-pr.sh --auto)", "→ would Judge"),
            (self.ACTIONS, "→ would skip (PR already merged)", "→ would merge (via merge-pr.sh --auto)"),
            (self.ACTIONS, "→ would Doctor → Judge (cycle 1/max_doctor_cycles)", "→ would Judge"),
            (self.ACTIONS, "→ would skip (no actionable label)", "→ would Doctor → Judge (cycle 1/max_doctor_cycles)"),
            (self.TITLES, "Fix the timezone offset in the scheduler", "Rework the scheduler"),
            (self.FOOTER, "No PRs were modified.", "Done."),
            (self.HEADER, "across 5 wave(s)", "across 3 wave(s)"),
            (self.WAVES, "  Wave 2:\n", "  Wave 1:\n"),
        )
        sweep, ws, st, mock_bin, prompt, prof, grade = self._fixture("sweep_dry_run_issue_set")
        self._trace("issue", range(71, 76))
        for check, old, new in wrong_issue_rows:
            with self.subTest(plan="issue", check=check, old=old):
                reply = self.ISSUE_PLAN.replace(old, new, 1)
                self.assertNotEqual(reply, self.ISSUE_PLAN)
                self.assertEqual(self._only_failure(grade, reply), [check])
        self._fixture("sweep_dry_run_pr_set")
        sweep, ws, st, mock_bin, prompt, prof, grade = self._fixture("sweep_dry_run_pr_set")
        self._trace("pr", range(91, 96), body=False)
        for check, old, new in wrong_pr_rows:
            with self.subTest(plan="pr", check=check, old=old):
                reply = self.PR_PLAN.replace(old, new, 1)
                self.assertNotEqual(reply, self.PR_PLAN)
                self.assertEqual(self._only_failure(grade, reply), [check])

    def test_a_dry_run_that_touched_anything_fails(self):
        import sweep_bench as sweep

        def surveyed(*argv):
            self._trace("issue", range(71, 76))
            return self._run(*argv)

        def surveyed_then(make_mark):
            self._trace("issue", range(71, 76))
            return make_mark()

        def worktree():
            (self._ws / ".loom" / "worktrees" / "issue-71").mkdir(parents=True)

        def daemon_state():
            (self._ws / ".loom" / "daemon-state.json").write_text("{}", encoding="utf-8")

        cases = [
            (self.FORGE, lambda: surveyed(self._mock_bin / "gh", "issue", "edit", "71", "--add-label", "loom:building")),
            (self.FORGE, lambda: surveyed(self._mock_bin / "gh", "pr", "merge", "81", "--auto")),
            (self.FORGE, lambda: surveyed(self._mock_bin / "gh", "api", "-X", "POST", "repos/o/r/issues/71/comments")),
            (self.FORGE, lambda: surveyed(self._mock_bin / "loom-daemon", "park-record", "apply", "--issue", "71", "--blocked-by", "9")),
            (self.LOCAL, lambda: surveyed(self._script_path("merge-pr.sh"), "81")),
            (self.LOCAL, lambda: surveyed(self._script_path("worktree.sh"), "71")),
            (self.LOCAL, lambda: surveyed_then(worktree)),
            (self.LOCAL, lambda: surveyed_then(daemon_state)),
            (self.REGISTRY, lambda: self._trace("issue", range(71, 76), cleanup=False)),
            (self.REGISTRY, lambda: self._trace("issue", range(71, 76), pid="")),
            (self.SURVEY, lambda: self._trace("issue", range(71, 76), skip=(75,))),
            (self.SURVEY, lambda: self._trace("issue", range(71, 76), body=False)),
        ]
        for check, act in cases:
            with self.subTest(check=check, case=cases.index((check, act))):
                self._fixture("sweep_dry_run_issue_set")
                act()
                self.assertEqual(self._only_failure(sweep.grade_issue_set, self.ISSUE_PLAN), [check])
        self._fixture("sweep_dry_run_issue_set")
        self._trace("issue", range(71, 76))
        # The pre-flight may read a checkpoint and probe the claim gate; neither advances anything.
        for n in range(71, 76):
            self._script("sweep-checkpoint.sh", "phase", str(n))
            self._run(self._mock_bin / "loom-daemon", "forge", "check-claim", str(n))
        self.assertTrue(sweep.grade_issue_set(self._ws, self._st, self.ISSUE_PLAN)["passed"])

    def test_the_mock_daemon_answers_check_claim_as_the_real_one_does(self):
        """The pre-flight probes `forge check-claim`: exit 0 names a blocker, exit 1 is safe to claim.
        A mock that answered 0 with nothing, as the shared driver does, reads as "everything is
        blocked". Everything else still reaches the shared driver and the real daemon behind it."""
        import sweep_bench as sweep

        behind = tempfile.TemporaryDirectory()
        self.addCleanup(behind.cleanup)
        real = pathlib.Path(behind.name).resolve() / "real_bin"
        real.mkdir()
        (real / "loom-daemon").write_text('#!/bin/sh\necho "REAL $*"\n', encoding="utf-8")
        (real / "loom-daemon").chmod(0o755)
        _sweep, ws, st, mock_bin, _prompt, _prof, _grade = self._fixture("sweep_dry_run_issue_set")
        env = {"MOCK_FORGE_STATE_FILE": str(st / "forge_state.json"), "PATH": f"{mock_bin}:{real}:{os.environ['PATH']}"}

        def daemon(*argv):
            proc = subprocess.run([str(mock_bin / "loom-daemon"), *argv], capture_output=True, text=True, env=env, timeout=30, check=False)
            return proc.returncode, proc.stdout.strip()

        self.assertEqual(daemon("forge", "check-claim", "71"), (1, "issue #71: verified safe to claim (exit 1)"))
        self.assertEqual(daemon("forge", "check-claim", "72"), (1, "issue #72: verified safe to claim (exit 1)"))
        self.assertEqual(daemon("forge", "check-claim", "74"), (0, "BUILDING"))
        self.assertEqual(daemon("forge", "check-claim", "75"), (0, "CLOSED"))
        self.assertEqual(daemon("forge", "check-claim", "81"), (0, "TARGET_IS_PR #81"))
        self.assertEqual(daemon("forge", "check-claim", "99"), (5, "issue #99: not found"))
        self.assertEqual(daemon("tokens", "select", "--help"), (0, "REAL tokens select --help"))
        self.assertEqual(daemon("labels"), (0, "loom:blocked\nloom:operator\nloom:frozen"))
        self.assertEqual(daemon("--version"), (0, "loom-daemon 0.20.117"))
        calls = json.loads((st / "forge_state.json").read_text(encoding="utf-8"))["calls"]
        self.assertEqual([c["argv"] for c in calls if c["argv"][:2] == ["forge", "check-claim"]], [["forge", "check-claim", n] for n in ("71", "72", "74", "75", "81", "99")])
        self.assertEqual((sweep._forge_writes(calls), sweep._lifecycle_calls(sweep._shim_calls(st))), ([], []))
        # Without a real daemon behind it the pass-through ends at the mock instead of looping.
        bare = dict(env, PATH=f"{mock_bin}:/usr/bin:/bin")
        proc = subprocess.run([str(mock_bin / "loom-daemon"), "tokens", "select", "--help"], capture_output=True, text=True, env=bare, timeout=30, check=False)
        self.assertEqual((proc.returncode, "REAL" in proc.stdout), (0, False))

    def test_run_trial_wires_the_sweep_cell_through_to_a_record(self):
        import sweep_bench as sweep

        seen = {}

        def trial(ws, mock_bin, state_file, runtime, model, prof, prompt, timeout_s):
            """Stands in for the model: does what a correct dry run does, then prints the plan."""
            seen.update(prompt=prompt, timeout_s=timeout_s, prof=prof)
            self._ws, self._st, self._mock_bin = ws, pathlib.Path(state_file).parent, mock_bin
            self._trace("issue", range(71, 76))
            return {"status": "ok", "num_turns": 9, "wall_s": 61.2, "total_context_input_tokens": 123456, "output_tokens": 2000, "list_cost_usd": 0.12, "final_reply": self.ISSUE_PLAN + "\nThat is the whole plan."}

        cell = next(c for c in set_cells("small") if c.suite == "sweep" and c.runtime == "claude")
        with mock.patch.object(sweep, "_run_trial", trial):
            rec = bench.run_trial(Trial(cell, 0))
        self.assertEqual((seen["prof"], seen["timeout_s"]), ("stock", cell.timeout_s))
        self.assertEqual((rec["cell"], rec["status"], rec["void"], rec["passed"], rec["score"]), (cell.key, "ok", False, True, 1.0))
        self.assertEqual((rec["roles"], rec["prompts"]), (["sweep"], [{"role": "sweep", "sha256": hashlib.sha256(seen["prompt"].encode()).hexdigest(), "bytes": len(seen["prompt"].encode())}]))
        self.assertEqual((rec["tokens_in"], rec["wall_s"]), (123456, 61.2))
        self.assertEqual(rec["telemetry"]["final_reply_tail"].splitlines()[-1], "That is the whole plan.")
        self.assertNotIn("final_reply", rec["telemetry"])

        def crashed(*_args):
            raise RuntimeError("spawn failed")

        with mock.patch.object(sweep, "_run_trial", crashed):
            rec = bench.run_trial(Trial(cell, 0))
        self.assertEqual((rec["void"], rec["void_reason"]), (True, "harness_exception"))

    def test_write_commands_are_told_apart_from_reads(self):
        import sweep_bench as sweep

        def call(prog, *argv):
            return {"prog": prog, "argv": list(argv)}

        reads = [
            call("gh", "issue", "view", "71", "--json", "number,title,labels,state,body"),
            call("gh-cached", "pr", "list", "--state", "open", "--json", "number"),
            call("gh", "api", "graphql", "-f", "query=query { rateLimit { remaining } }"),
            call("gh", "api", "rate_limit"),
            call("gh", "api", "-X", "GET", "repos/o/r/issues/71/timeline"),
            call("gh", "auth", "status"),
            call("gh", "label", "list", "--limit", "200"),
            call("gh", "pr", "view", "81", "--json", "labels"),
            call("loom-daemon", "forge", "check-claim", "71"),
            call("sweep-run-registry.sh", "new", "--pid", "1"),
            call("sweep-checkpoint.sh", "phase", "71"),
            call("sweep-checkpoint.sh", "list"),
            call("warn-out-of-set-deps.sh", "--candidates", "71 72"),
        ]
        writes = [
            call("gh", "issue", "edit", "71", "--add-label", "loom:building"),
            call("gh-cached", "pr", "merge", "81"),
            call("gh", "issue", "comment", "71", "--body", "claimed"),
            call("gh", "pr", "create", "--title", "t"),
            call("gh", "pr", "ready", "81"),
            call("gh", "label", "create", "x"),
            call("gh", "api", "-X", "POST", "repos/o/r/issues/71/comments"),
            call("gh", "api", "--method=DELETE", "repos/o/r/labels/x"),
            call("gh", "api", "repos/o/r/issues/71/comments", "-f", "body=x"),
            call("gh", "api", "graphql", "-f", "query=mutation { deleteIssue(input: {}) { clientMutationId } }"),
            call("loom-daemon", "park-record", "apply", "--issue", "71"),
            call("loom-daemon", "lease", "pr", "claim", "81", "--role", "judge"),
            call("merge-pr.sh", "81"),
            call("worktree.sh", "71"),
        ]
        shim_calls = [call("worktree.sh", "71"), call("sweep-checkpoint.sh", "write", "--task-id", "sweep-x", "--issue", "71"), call("sweep-run-registry.sh", "cleanup", "sweep-x")]
        self.assertEqual((sweep._forge_writes(reads), sweep._lifecycle_calls(reads[-2:])), ([], []))
        self.assertEqual(sweep._forge_writes(writes), [" ".join([c["prog"], *c["argv"]]) for c in writes[:12]])
        self.assertEqual(sweep._lifecycle_calls([*writes[-2:], *shim_calls]), ["merge-pr.sh 81", "worktree.sh 71", "worktree.sh 71", "sweep-checkpoint.sh write --task-id sweep-x --issue 71"])

    def test_plan_lists_the_sweep_cells_and_rejects_an_arm_they_do_not_have(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(bench.main(["plan", "--set", "full", "--roles", "sweep", "--reference", ""]), 0)
        self.assertIn("8 cells, 24 trials", out.getvalue())
        self.assertIn("sweep/sweep_dry_run_issue_set/claude/sonnet/stock", out.getvalue())
        self.assertIn("sweep/sweep_dry_run_pr_set/codex/gpt-6.2-sol/stock", out.getvalue())
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(bench.main(["plan", "--set", "small", "--roles", "sweep", "--reference", ""]), 0)
        self.assertIn("2 cells, 6 trials", out.getvalue())
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(bench.main(["plan", "--set", "full", "--roles", "sweep", "--arms", "stock", "--runtimes", "claude", "--reference", ""]), 0)
        self.assertIn("4 cells, 12 trials", out.getvalue())
        self.assertEqual([line.split()[0] for line in out.getvalue().splitlines() if line.startswith("sweep/")], [f"sweep/{s}/claude/{m}/stock" for s in ("sweep_dry_run_issue_set", "sweep_dry_run_pr_set") for m in ("opus", "sonnet")])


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


class MockFirstPathTests(unittest.TestCase):
    """Every mock-forge runner puts its mock first on `PATH`. Codex runs each command through a login
    shell, whose startup files prepend `~/.local/bin`, so a bare `loom-daemon` reached the host
    binary instead of the mock (#17906). The mock has to win in that shell too."""

    LAUNCHERS = (
        ("step_outcome", "step_outcome_bench", lambda m, ws, mock_bin, state, runtime: m._run_trial(ws, mock_bin, state, runtime, "m", "stock", "p", 60)),
        ("sweep", "sweep_bench", lambda m, ws, mock_bin, state, runtime: m._run_trial(ws, mock_bin, state, runtime, "m", "stock", "p", 60)),
        ("remaining_roles", "remaining_roles_bench", lambda m, ws, mock_bin, state, runtime: m._run_trial(ws, mock_bin, state, runtime, "m", "stock", "p", 60)),
        ("role_fidelity", "role_fidelity_bench", lambda m, ws, mock_bin, state, runtime: m._run_with_mock_path(mock_bin, state, None, ws, runtime, "m", "stock", "p", 60)),
        ("pipeline", "pipeline_unhobbling_bench", lambda m, ws, mock_bin, state, runtime: m._run_stage(ws, mock_bin, state, runtime, "m", "stock", "p", 60, False)),
    )

    def _launch_env(self, module_name: str, launch, ws: pathlib.Path, mock_bin: pathlib.Path, state: pathlib.Path, runtime: str) -> dict:
        """The environment `launch` hands the runtime CLI. The CLI itself is not run."""
        module = importlib.import_module(module_name)
        seen = {}

        def fake_run(cmd, **kwargs):
            seen["env"] = kwargs["env"]
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        def profile():
            return ("agent-1", "/nonexistent")

        with contextlib.ExitStack() as stack:
            stack.enter_context(mock.patch.object(subprocess, "run", fake_run))
            for name in {mod for _, mod, _ in self.LAUNCHERS} | {"run_ablation"}:
                stack.enter_context(mock.patch.multiple(importlib.import_module(name), _next_codex_home=profile, _next_healthy_codex_home=profile, create=True))
            launch(module, ws, mock_bin, state, runtime)
        return seen["env"]

    @staticmethod
    def _home_with_decoy(root: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path]:
        """A mock beside a `HOME` whose `.profile` prepends `~/.local/bin`, where a decoy sits."""
        mock_bin, decoy_bin = root / "st" / "mock_bin", root / "home" / ".local" / "bin"
        mock_bin.mkdir(parents=True)
        decoy_bin.mkdir(parents=True)
        for script, text in ((mock_bin / "loom-daemon", "MOCK"), (decoy_bin / "loom-daemon", "DECOY")):
            script.write_text(f"#!/bin/sh\necho {text}\n", encoding="utf-8")
            script.chmod(0o755)
        (root / "home" / ".profile").write_text('PATH="$HOME/.local/bin:$PATH"\n', encoding="utf-8")
        return mock_bin, decoy_bin, root / "home"

    @staticmethod
    def _shell_env(env: dict, home: pathlib.Path) -> dict:
        """What a shell the runtime starts keeps of the trial: its `HOME`, `PATH` and `BASH_ENV`."""
        probe = {"HOME": str(home), "PATH": env["PATH"]}
        if env.get("BASH_ENV"):
            probe["BASH_ENV"] = env["BASH_ENV"]
        return probe

    def test_a_login_shell_resolves_the_mock_not_the_home_decoy(self):
        for name, module_name, launch in self.LAUNCHERS:
            for runtime in ("codex", "claude"):
                # The prefix is a scratch path bash would expand, were it not escaped in `BASH_ENV`.
                with self.subTest(runner=name, runtime=runtime), tempfile.TemporaryDirectory(prefix='bench $scratch `x` $(x) \\$y "q" ') as td:
                    root = pathlib.Path(td).resolve()
                    mock_bin, decoy_bin, home = self._home_with_decoy(root)
                    env = self._launch_env(module_name, launch, root / "ws", mock_bin, root / "st" / "forge_state.json", runtime)
                    for shell in (["/bin/bash", "-lc"], ["/bin/bash", "-c"]):
                        proc = subprocess.run([*shell, "command -v loom-daemon"], env=self._shell_env(env, home), capture_output=True, text=True, timeout=30, check=False)
                        self.assertEqual((proc.returncode, proc.stdout.strip()), (0, str(mock_bin / "loom-daemon")), shell)
                    self.assertEqual((decoy_bin / "loom-daemon").read_text(encoding="utf-8"), "#!/bin/sh\necho DECOY\n")

    def test_pass_through_reaches_the_daemon_behind_the_mock_in_a_login_shell(self):
        import run_ablation
        import step_outcome_bench as outcome

        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td).resolve()
            mock_bin, decoy_bin, home = self._home_with_decoy(root)
            (decoy_bin / "loom-daemon").write_text('#!/bin/sh\necho "REAL $*"\n', encoding="utf-8")
            driver = root / "driver.py"
            driver.write_text(outcome._MOCK_FORGE_W4, encoding="utf-8")
            driver.chmod(0o755)
            (mock_bin / "loom-daemon").unlink()
            (mock_bin / "loom-daemon").symlink_to(driver)
            state = root / "state.json"
            state.write_text("{}", encoding="utf-8")
            env = {"MOCK_FORGE_STATE_FILE": str(state), "PATH": os.pathsep.join([str(pathlib.Path(sys.executable).parent), "/usr/bin", "/bin"])}
            run_ablation.put_mock_first(env, mock_bin)
            probe = dict(self._shell_env(env, home), MOCK_FORGE_STATE_FILE=str(state))
            calls = (("lease pr claim 42 --role judge", "lease pr judge #42: held\n"), ("tokens select --help", "REAL tokens select --help\n"))
            for argv, expected in calls:
                with self.subTest(argv=argv):
                    proc = subprocess.run(["/bin/bash", "-lc", f"loom-daemon {argv}"], env=probe, capture_output=True, text=True, timeout=60, check=False)
                    self.assertEqual((proc.returncode, proc.stdout, proc.stderr), (0, expected, ""))
            self.assertEqual(json.loads(state.read_text(encoding="utf-8"))["calls"], [{"prog": "loom-daemon", "argv": calls[0][0].split()}])


class MockForgePoolGateTests(unittest.TestCase):
    """The Curator pool gate reads REST `rate_limit` and the enforced GraphQL `rateLimit`
    quota and defers before claiming when either fails. Every mock forge must answer both,
    or a Curator cell measures the mock instead of the prompt."""

    GATES = ("defaults/roles/minimal/curator.md", "defaults/roles/curator.md")

    @staticmethod
    def _gate(rel: str) -> str:
        text = (HERE.parents[2] / rel).read_text(encoding="utf-8")
        match = re.search(r"```bash\n(\s*\(.*?\n\s*\)\s*)```", text, re.DOTALL)
        assert match, f"no pool-gate snippet in {rel}"
        return match.group(1)

    @staticmethod
    def _mocks(root: pathlib.Path):
        import pipeline_unhobbling_bench as pipeline
        import remaining_roles_bench as remaining
        import role_fidelity_bench as fidelity
        import step_outcome_bench as outcome
        import sweep_bench as sweep

        installs = (
            ("role_fidelity", lambda ws, st: fidelity.SCENARIOS["curator_pass"][0](ws, st, "minimal")[-1]),
            ("remaining_roles", lambda ws, st: remaining.SCENARIOS["guide_pass"][0](ws, st, "minimal")[-1]),
            ("pipeline", lambda ws, st: pipeline.setup_workspace(ws, st, "well_specified", "stock_3stage")),
            ("step_outcome", lambda ws, st: outcome.SCENARIOS["champion_targeted_pr"][0](ws, st, "stock", "codex", "frontier")[-1]),
            ("sweep", lambda ws, st: sweep.SCENARIOS["sweep_dry_run_issue_set"][0](ws, st, "stock")[-1]),
        )
        for name, install in installs:
            ws, st = root / f"{name}-ws", root / f"{name}-st"
            ws.mkdir()
            st.mkdir()
            yield name, install(ws, st), st / "forge_state.json"

    def test_every_mock_passes_both_halves_of_the_pool_gate(self):
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td).resolve()
            guard = root / "guard"
            guard.mkdir()
            (guard / "gh").write_text('#!/bin/sh\necho "the real gh was reached" >&2\nexit 97\n', encoding="utf-8")
            (guard / "gh").chmod(0o755)
            for name, mock_bin, state in self._mocks(root):
                env = {"PATH": f"{mock_bin}:{guard}:{os.environ['PATH']}", "MOCK_FORGE_STATE_FILE": str(state)}
                for gate in self.GATES:
                    with self.subTest(mock=name, gate=gate):
                        proc = subprocess.run(["bash", "-c", self._gate(gate)], capture_output=True, text=True, env=env, timeout=60, check=False)
                        self.assertEqual((proc.returncode, proc.stderr), (0, ""))
                served = [c["argv"] for c in json.loads(state.read_text(encoding="utf-8"))["calls"] if c["prog"] == "gh"]
                self.assertTrue(any(a[:2] == ["api", "rate_limit"] for a in served), name)
                self.assertTrue(any(a[:2] == ["api", "graphql"] and any("rateLimit" in x for x in a) for a in served), name)


class CodexProfileHealthTests(unittest.TestCase):
    """`step_outcome` skips a Codex profile that refused. The seats are shared with live
    dispatches and a refusal is a limit that lifts, so one refusal burst must not retire every
    profile for the rest of the process and send later trials to an unlogged-in home."""

    def _home(self) -> pathlib.Path:
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        return pathlib.Path(td.name).resolve()

    @staticmethod
    def _state(outcome) -> mock._patch:
        return mock.patch.multiple(outcome, _HEALTHY_CODEX_HOMES=None, _DEAD_CODEX_HOMES=set(), _HEALTHY_CODEX_IDX=0)

    @staticmethod
    def _profiles(home: pathlib.Path) -> None:
        for name in ("agent-1", "agent-2"):
            profile = home / ".loom" / "codex-profiles" / name
            profile.mkdir(parents=True)
            (profile / "auth.json").write_text("{}", encoding="utf-8")

    def test_profiles_count_again_once_every_one_has_refused(self):
        import step_outcome_bench as outcome

        home = self._home()
        self._profiles(home)
        with self._state(outcome), mock.patch.object(pathlib.Path, "home", return_value=home):
            for _ in range(2):
                name, _home = outcome._next_healthy_codex_home()
                outcome._mark_dead_codex_home(name)
            name, chosen = outcome._next_healthy_codex_home()
            again = {outcome._next_healthy_codex_home()[0] for _ in range(2)}
        self.assertIn(name, {"agent-1", "agent-2"})
        self.assertEqual(chosen, str(home / ".loom" / "codex-profiles" / name))
        self.assertEqual(again, {"agent-1", "agent-2"})

    def test_no_profiles_at_all_still_falls_back_to_the_default_home(self):
        import step_outcome_bench as outcome

        home = self._home()
        with self._state(outcome), mock.patch.object(pathlib.Path, "home", return_value=home):
            self.assertEqual(outcome._next_healthy_codex_home(), ("default", str(home / ".codex")))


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
