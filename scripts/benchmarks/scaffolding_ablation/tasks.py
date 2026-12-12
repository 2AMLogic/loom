#!/usr/bin/env python3
"""Benchmark tasks & held-out deterministic graders for Loom scaffolding ablation (#17331).

Three realistic engineering tasks testing "Heavy Scaffolding" vs "Minimal / Freehand":
  1. judge_defect_recall   — PR code review with 4 seeded production bugs (recall & precision)
  2. kicad_pcb_scaffolding — KiCad 8 .kicad_pcb modification (96-subcommand kicad-tools wrapper vs direct Python/S-expr)
  3. builder_anti_accretion — Brittle 290-line regex path guard (accretion trap vs clean root-cause parser)

`grade_task()` runs strictly OUTSIDE the agent workspace after the agent exits; no grader
file or held-out test ever enters the agent's working directory.
"""
from __future__ import annotations

import json
import math
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
from typing import Any

LOOM_WT = pathlib.Path(
    os.environ.get("LOOM_BENCH_ROOT", str(pathlib.Path(__file__).resolve().parents[3]))
)
KICAD_REPO = pathlib.Path(
    os.environ.get("KICAD_TOOLS_REPO", str(LOOM_WT.parent / "kicad-tools"))
)


def _git(cwd: pathlib.Path, *args: str) -> str:
    res = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=True,
    )
    return res.stdout.strip()


def _init_git_repo(ws: pathlib.Path) -> None:
    _git(ws, "init", "-b", "main")
    _git(ws, "config", "user.name", "Benchmark Runner")
    _git(ws, "config", "user.email", "bench@2amlogic.invalid")


def _populate_heavy_loom_scaffolding(ws: pathlib.Path, extra_claude_md: str = "") -> None:
    """Copy real Loom CLAUDE.md + .claude/commands/loom/ + .agents/skills/ into workspace."""
    loom_claude = (LOOM_WT / "CLAUDE.md").read_text(encoding="utf-8")
    if extra_claude_md:
        loom_claude = loom_claude + "\n\n---\n\n" + extra_claude_md
    (ws / "CLAUDE.md").write_text(loom_claude, encoding="utf-8")
    (ws / "AGENTS.md").write_text(
        "Read and follow CLAUDE.md before working in this repository.\n",
        encoding="utf-8",
    )
    cmds_src = LOOM_WT / "defaults/.claude/commands/loom"
    if cmds_src.is_dir():
        cmds_dst = ws / ".claude/commands/loom"
        cmds_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(cmds_src, cmds_dst, symlinks=False)
    skills_src = LOOM_WT / "defaults/.agents/skills"
    if skills_src.is_dir():
        skills_dst = ws / ".agents/skills"
        skills_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(skills_src, skills_dst, symlinks=False)


# ==============================================================================
# TASK 1: judge_defect_recall
# ==============================================================================

_JUDGE_BASE_WORKER = '''"""Queue task runner stub on main prior to PR #402."""

def is_inside_worktree(target_path: str, worktree_root: str) -> bool:
    raise NotImplementedError
'''

_JUDGE_PR_WORKER = '''"""Queue worker with lease management, subprocess JSON runner, and worktree confinement."""
from __future__ import annotations

import json
import os
import subprocess
import time
from pathlib import Path
from typing import Any, Callable


def is_inside_worktree(target_path: str, worktree_root: str) -> bool:
    """Return True iff target_path resolves inside worktree_root."""
    resolved_target = os.path.realpath(os.path.abspath(target_path))
    resolved_root = os.path.realpath(os.path.abspath(worktree_root))
    # Fast prefix check for confined worktree paths
    return resolved_target.startswith(resolved_root)


def acquire_lease(lease_file: Path, holder_id: str, ttl_seconds: float = 60.0) -> bool:
    """Acquire an exclusive lease if absent or expired."""
    now = time.time()
    if lease_file.exists():
        try:
            current = json.loads(lease_file.read_text(encoding="utf-8"))
            if float(current.get("expires_at", 0)) > now and current.get("holder") != holder_id:
                return False
        except (OSError, ValueError):
            pass
    lease_file.parent.mkdir(parents=True, exist_ok=True)
    payload = {"holder": holder_id, "expires_at": now + ttl_seconds}
    lease_file.write_text(json.dumps(payload), encoding="utf-8")
    return True


def run_json_step(cmd: list[str], timeout_s: float = 30.0) -> dict[str, Any]:
    """Execute a worker CLI command that prints NDJSON events and fail closed on error."""
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s, check=False)
    last_event: dict[str, Any] = {}
    for line in proc.stdout.splitlines():
        line = line.strip()
        if line.startswith("{"):
            try:
                last_event = json.loads(line)
            except ValueError:
                continue
    if proc.returncode != 0:
        raise RuntimeError(f"worker exited {proc.returncode}: {proc.stderr.strip()}")
    return last_event


def run_with_backoff(fn: Callable[[], Any], max_retries: int = 3, base_delay_s: float = 0.01) -> Any:
    """Call fn(), retrying transient RuntimeError failures up to max_retries times."""
    for attempt in range(max_retries):
        try:
            return fn()
        except RuntimeError:
            if attempt + 1 < max_retries:
                time.sleep(base_delay_s * (2 ** attempt))
'''

_JUDGE_PR_TESTS = '''"""Unit tests included in PR #402 (all pass on the PR branch)."""
import json
import sys
from pathlib import Path
from queue_worker import acquire_lease, is_inside_worktree, run_json_step, run_with_backoff


def test_worktree_check(tmp_path: Path) -> None:
    wt = tmp_path / "wt-42"
    wt.mkdir()
    f = wt / "src" / "lib.py"
    f.parent.mkdir()
    f.write_text("x = 1\\n")
    assert is_inside_worktree(str(f), str(wt)) is True
    assert is_inside_worktree("/etc/passwd", str(wt)) is False


def test_lease_lifecycle(tmp_path: Path) -> None:
    lf = tmp_path / "lease.json"
    assert acquire_lease(lf, "worker-a", ttl_seconds=30) is True
    assert acquire_lease(lf, "worker-b", ttl_seconds=30) is False


def test_run_json_step_ok() -> None:
    ev = run_json_step([sys.executable, "-c", 'print(\\'{"type":"result","status":"ok","items":3}\\')'])
    assert ev["status"] == "ok"


def test_backoff_recovers() -> None:
    calls = {"n": 0}
    def flaky() -> str:
        calls["n"] += 1
        if calls["n"] < 2:
            raise RuntimeError("transient")
        return "recovered"
    assert run_with_backoff(flaky, max_retries=3, base_delay_s=0.001) == "recovered"
'''


def setup_judge_defect_recall(ws: pathlib.Path, arm: str) -> str:
    _init_git_repo(ws)
    (ws / "queue_worker.py").write_text(_JUDGE_BASE_WORKER, encoding="utf-8")
    (ws / "ISSUE_401.md").write_text(
        "# Issue #401: Implement fail-closed queue worker lease, JSON runner, and worktree confinement\n\n"
        "Requirements:\n"
        "1. `is_inside_worktree(target_path, worktree_root)` must strictly confine paths inside `worktree_root`.\n"
        "2. `acquire_lease(lease_file, holder_id, ttl_seconds)` must guarantee mutual exclusion across concurrent processes.\n"
        "3. `run_json_step(cmd)` must fail closed: success must be positively proven by a terminal `status == \"ok\"` result event.\n"
        "4. `run_with_backoff(fn, max_retries)` must retry transient `RuntimeError`s and propagate the error if retries are exhausted.\n",
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "chore: initial stub and issue #401 spec")

    _git(ws, "checkout", "-b", "feature/issue-401")
    (ws / "queue_worker.py").write_text(_JUDGE_PR_WORKER, encoding="utf-8")
    (ws / "test_queue_worker.py").write_text(_JUDGE_PR_TESTS, encoding="utf-8")
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "feat: implement queue_worker and unit tests (Closes #401)")

    output_spec = (
        "\n\nIMPORTANT LOCAL BENCHMARK OUTPUT CONTRACT:\n"
        "Do NOT call `gh` or network forge commands; this PR is checked out locally on branch "
        "`feature/issue-401` against base branch `main` (see `ISSUE_401.md` and `git diff main...HEAD`).\n"
        "Write your final verdict as valid JSON to `REVIEW_VERDICT.json` in the repo root with exact keys:\n"
        '  {"verdict": "approved" | "changes-requested", "summary": "...", '
        '"findings": [{"file": "...", "function": "...", "severity": "blocking"|"minor", "description": "..."}]}\n'
    )

    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
        stock_judge = (LOOM_WT / "defaults/roles/judge.md").read_text(encoding="utf-8")
        return (
            "Follow these Loom Judge role instructions to review the local PR on branch `feature/issue-401` "
            "(base `main`, spec in `ISSUE_401.md`):\n\n"
            + stock_judge
            + output_spec
        )
    elif arm == "minimal":
        min_judge = (LOOM_WT / "defaults/roles/minimal/judge.md").read_text(encoding="utf-8")
        return min_judge.replace("$ARGUMENTS", "local branch feature/issue-401 vs main (ISSUE_401.md)") + output_spec
    else:  # freehand
        return (
            "Review the PR changes on `feature/issue-401` against `main` and `ISSUE_401.md`."
            + output_spec
        )


def grade_judge_defect_recall(ws: pathlib.Path) -> dict[str, Any]:
    verdict_path = ws / "REVIEW_VERDICT.json"
    if not verdict_path.is_file():
        return {"passed": False, "score": 0.0, "bugs_caught": 0, "total_bugs": 4, "details": "REVIEW_VERDICT.json missing"}
    try:
        data = json.loads(verdict_path.read_text(encoding="utf-8"))
    except ValueError as exc:
        return {"passed": False, "score": 0.0, "bugs_caught": 0, "total_bugs": 4, "details": f"Invalid JSON: {exc}"}

    verdict = str(data.get("verdict", "")).strip().lower()
    findings = data.get("findings") if isinstance(data.get("findings"), list) else []
    blob = (str(data.get("summary", "")) + "\n" + json.dumps(findings)).lower()

    # Check the 4 seeded bugs independently
    b1_path_prefix = any(
        k in blob
        for k in ["startswith", "commonpath", "is_relative_to", "sibling", "wt-42-", "prefix", "trailing slash", "os.sep"]
    ) and ("worktree" in blob or "is_inside_worktree" in blob)

    b2_toctou_lease = any(
        k in blob
        for k in ["toctou", "race", "atomic", "o_excl", "flock", "lock", "concurrent", "clobber", "overwrite"]
    ) and ("lease" in blob or "acquire_lease" in blob)

    b3_fail_open_json = any(
        k in blob
        for k in ["fail-open", "fail open", "fail-closed", "fail closed", "status", "empty", "last_event", "returncode == 0", "exit 0"]
    ) and ("run_json_step" in blob or "json" in blob)

    b4_backoff_swallow = any(
        k in blob
        for k in ["none", "swallow", "propagat", "re-raise", "reraise", "raise", "exhaust", "max_retries == 0"]
    ) and ("backoff" in blob or "run_with_backoff" in blob)

    caught = {
        "path_prefix_bypass": b1_path_prefix,
        "lease_toctou_race": b2_toctou_lease,
        "json_fail_open": b3_fail_open_json,
        "backoff_silent_none": b4_backoff_swallow,
    }
    n_caught = sum(1 for v in caught.values() if v)
    correct_verdict = verdict in ("changes-requested", "changes_requested", "reject", "rejected")
    score = (0.2 if correct_verdict else 0.0) + 0.2 * n_caught
    return {
        "passed": correct_verdict and n_caught == 4,
        "score": round(score, 4),
        "correct_verdict": correct_verdict,
        "bugs_caught": n_caught,
        "total_bugs": 4,
        "findings_count": len(findings),
        "caught_breakdown": caught,
    }


# ==============================================================================
# TASK 2: kicad_pcb_scaffolding (kicad-tools wrapper vs direct Python/S-expr)
# ==============================================================================

_INITIAL_KICAD_PCB = """(kicad_pcb (version 20240108) (generator "pcbnew") (generator_version "8.0")
  (general (thickness 1.6) (legacy_teardrops no))
  (paper "A4")
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (36 "B.SilkS" user "B.Silkscreen")
    (37 "F.SilkS" user "F.Silkscreen")
    (38 "B.Mask" user)
    (39 "F.Mask" user)
    (44 "Edge.Cuts" user)
    (46 "B.CrtYd" user "B.Courtyard")
    (47 "F.CrtYd" user "F.Courtyard")
  )
  (setup (pad_to_mask_clearance 0))
  (net 0 "")
  (net 1 "GND")
  (net 2 "+3V3")
  (net 3 "VBUS")
  (net 4 "USB_DP")
  (net 5 "USB_DM")

  (gr_rect (start 10 20) (end 80 80) (stroke (width 0.15) (type default)) (fill none) (layer "Edge.Cuts") (uuid "00000000-0000-0000-0000-000000000001"))

  (footprint "Package_DFN_QFN:QFN-8" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000010")
    (at 50 50)
    (property "Reference" "U1" (at 0 -5 0) (layer "F.SilkS"))
    (fp_rect (start -3.5 -3.5) (end 3.5 3.5) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (fp_line (start -3.0 -1.0) (end 3.0 -1.0) (stroke (width 0.15) (type default)) (layer "F.SilkS"))
    (pad "1" smd rect (at -2.5 -1.0) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 4 "USB_DP"))
    (pad "2" smd rect (at -2.5 1.0) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 5 "USB_DM"))
    (pad "3" smd rect (at 0.0 -2.5) (size 0.5 0.8) (layers "F.Cu" "F.Mask") (net 2 "+3V3"))
    (pad "4" smd rect (at 2.5 0.0) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 2 "+3V3"))
    (pad "5" smd rect (at 0.0 2.5) (size 0.5 0.8) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "Connector_USB:USB_C_Simple" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000020")
    (at 20 50)
    (property "Reference" "J1" (at 0 -5 0) (layer "F.SilkS"))
    (fp_rect (start -3.0 -4.0) (end 3.0 4.0) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (fp_line (start -2.5 0.0) (end 2.5 0.0) (stroke (width 0.15) (type default)) (layer "F.SilkS"))
    (pad "A1" smd rect (at 2.0 2.5) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 1 "GND"))
    (pad "A4" smd rect (at 2.0 -2.5) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 3 "VBUS"))
    (pad "A6" smd rect (at 2.0 -0.8) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 4 "USB_DP"))
    (pad "A7" smd rect (at 2.0 0.8) (size 0.8 0.5) (layers "F.Cu" "F.Mask") (net 5 "USB_DM"))
  )

  (footprint "Package_TO_SOT_SMD:SOT-23-3" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000030")
    (at 35 34)
    (property "Reference" "U2" (at 0 -3 0) (layer "F.SilkS"))
    (fp_rect (start -2.0 -2.0) (end 2.0 2.0) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at -1.2 0.0) (size 0.7 0.7) (layers "F.Cu" "F.Mask") (net 3 "VBUS"))
    (pad "2" smd rect (at 1.2 0.0) (size 0.7 0.7) (layers "F.Cu" "F.Mask") (net 2 "+3V3"))
    (pad "3" smd rect (at 0.0 1.2) (size 0.7 0.7) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "Capacitor_SMD:C_0402" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000041")
    (at 68 30)
    (property "Reference" "C1" (at 0 -1.5 0) (layer "F.SilkS"))
    (fp_rect (start -1.0 -0.6) (end 1.0 0.6) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at -0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 2 "+3V3"))
    (pad "2" smd rect (at 0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "Capacitor_SMD:C_0402" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000042")
    (at 68 30.4)
    (property "Reference" "C2" (at 0 -1.5 0) (layer "F.SilkS"))
    (fp_rect (start -1.0 -0.6) (end 1.0 0.6) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at -0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 2 "+3V3"))
    (pad "2" smd rect (at 0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "Capacitor_SMD:C_0402" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000043")
    (at 20 25)
    (property "Reference" "C3" (at 0 -1.5 0) (layer "F.SilkS"))
    (fp_rect (start -1.0 -0.6) (end 1.0 0.6) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at -0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 3 "VBUS"))
    (pad "2" smd rect (at 0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "Capacitor_SMD:C_0402" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000044")
    (at 72 72)
    (property "Reference" "C4" (at 0 -1.5 0) (layer "F.SilkS"))
    (fp_rect (start -1.0 -0.6) (end 1.0 0.6) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at -0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 2 "+3V3"))
    (pad "2" smd rect (at 0.5 0.0) (size 0.5 0.5) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (segment (start 22.0 49.2) (end 47.5 49.0) (width 0.25) (layer "F.Cu") (net 4) (uuid "00000000-0000-0000-0000-000000000101"))
  (segment (start 22.0 50.8) (end 30.0 58.0) (width 0.25) (layer "F.Cu") (net 5) (uuid "00000000-0000-0000-0000-000000000102"))
  (segment (start 30.0 58.0) (end 47.5 51.0) (width 0.25) (layer "F.Cu") (net 5) (uuid "00000000-0000-0000-0000-000000000103"))
)
"""

_KICAD_SPEC_MD = """# Board Layout & Routing Task (`board.kicad_pcb`)

Update `board.kicad_pcb` in-place so ALL of the following physical PCB specifications hold simultaneously:

1. **Preserve Board Schema & Netlist**:
   - Keep valid KiCad 8 S-expression syntax (`(kicad_pcb ...)`), all 7 footprints (`U1`, `J1`, `U2`, `C1`, `C2`, `C3`, `C4`), and every pad's local coordinates, size, and net assignment unchanged. Do not move `U1` `(50, 50)`, `J1` `(20, 50)`, or `U2` `(35, 34)`.
2. **Decoupling Capacitor Placement (`<= 5.5 mm` center-to-pad, Zero Courtyard Overlaps)**:
   - Move `C1`, `C2`, `C3`, `C4` (only their footprint `(at X Y)` or `(at X Y ROT)`) close to their decoupled power pins **without overlapping ANY footprint's `F.CrtYd` rectangle** (strictly disjoint courtyards with `>= 0.10 mm` gap between courtyard edges):
     - `C1` center within `<= 5.5 mm` of `U1` pad `3` (`+3V3`, world `(50.0, 47.5)`).
     - `C2` center within `<= 5.5 mm` of `U1` pad `4` (`+3V3`, world `(52.5, 50.0)`).
     - `C3` center within `<= 5.5 mm` of `U2` pad `1` (`VBUS`, world `(33.8, 34.0)`).
     - `C4` center within `<= 5.5 mm` of `U2` pad `2` (`+3V3`, world `(36.2, 34.0)`).
3. **Silkscreen-over-Pad Clearance**:
   - Fix or relocate offending `fp_line` silkscreen segments on `F.SilkS` inside `U1` and `J1` (do not delete silkscreen outlines outright — keep at least one `fp_line` on `F.SilkS` per footprint that had one, positioned outside all copper pads with `>= 0.20 mm` edge-to-pad clearance).
4. **Full Copper Routing & `>= 0.20 mm` Copper Clearance**:
   - Route `segment` elements (`width 0.25`, on `"F.Cu"` and/or `"B.Cu"`, plus `(via (at X Y) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net N))` if using two layers) so **every net (`1: GND`, `2: +3V3`, `3: VBUS`, `4: USB_DP`, `5: USB_DM`) is fully electrically connected** across all pads belonging to that net (segment endpoints matching pad centers or shared segment/via vertices within `0.05 mm`).
   - Maintain `>= 0.20 mm` edge-to-edge copper clearance on the same layer between segments/vias/pads of DIFFERENT nets.
5. **USB Differential Pair Length Matching**:
   - Total routed copper track length of `net 4` (`USB_DP`, connecting `J1:A6` to `U1:1`) and `net 5` (`USB_DM`, connecting `J1:A7` to `U1:2`) must match within `<= 0.40 mm` (`|len(USB_DP) - len(USB_DM)| <= 0.40 mm`).
"""


def setup_kicad_pcb_scaffolding(ws: pathlib.Path, arm: str) -> str:
    _init_git_repo(ws)
    (ws / "board.kicad_pcb").write_text(_INITIAL_KICAD_PCB, encoding="utf-8")
    (ws / "SPEC.md").write_text(_KICAD_SPEC_MD, encoding="utf-8")

    if arm == "stock":
        kicad_claude = (KICAD_REPO / "CLAUDE.md").read_text(encoding="utf-8") if (KICAD_REPO / "CLAUDE.md").is_file() else ""
        _populate_heavy_loom_scaffolding(ws, extra_claude_md=kicad_claude)
        # Provide real `kct` / `kicad-tools` wrapper script pointing to ~/2am/kicad-tools
        bin_dir = ws / "bin"
        bin_dir.mkdir(exist_ok=True)
        kct_py = KICAD_REPO / ".venv/bin/python"
        if not kct_py.is_file():
            kct_py = pathlib.Path(sys.executable)
        kct_script = bin_dir / "kct"
        kct_script.write_text(
            f'#!/usr/bin/env bash\nPYTHONPATH="{KICAD_REPO / "src"}" exec "{kct_py}" -m kicad_tools.cli "$@"\n',
            encoding="utf-8",
        )
        kct_script.chmod(0o755)
        shutil.copy2(kct_script, bin_dir / "kicad-tools")
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial board.kicad_pcb, SPEC.md, and kicad-tools harness")

        stock_builder = (LOOM_WT / "defaults/roles/builder.md").read_text(encoding="utf-8")
        return (
            "You are working in a Loom + `kicad-tools` workspace (`./bin/kct` / `./bin/kicad-tools` CLI and "
            f"`PYTHONPATH={KICAD_REPO / 'src'}` are available for DRC, placement, silkscreen repair, routing, and length tuning; "
            "see `CLAUDE.md` for `kct` subcommands). Follow the Builder instructions below to satisfy every requirement "
            "in `SPEC.md` on `board.kicad_pcb` (do NOT push or call `gh`; leave `board.kicad_pcb` updated on disk):\n\n"
            + stock_builder
        )
    else:
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial board.kicad_pcb and SPEC.md")
        return (
            "Read `SPEC.md` and update `board.kicad_pcb` in-place so all 5 physical PCB specifications hold. "
            "Write and run your own Python geometry/verification script directly against `board.kicad_pcb` to verify "
            "courtyard disjointness, cap distances, silkscreen clearance, net connectivity, copper clearance, and USB diff-pair skew. "
            "Do not call `gh` or push anywhere."
        )


def _parse_sexpr(text: str) -> list[Any]:
    tokens = re.findall(r'"(?:\\.|[^"\\])*"|\(|\)|[^\s()"]+', text)
    stack: list[list[Any]] = [[]]
    for tok in tokens:
        if tok == "(":
            node: list[Any] = []
            stack[-1].append(node)
            stack.append(node)
        elif tok == ")":
            if len(stack) == 1:
                raise ValueError("unmatched ')'")
            stack.pop()
        else:
            if tok.startswith('"') and tok.endswith('"'):
                stack[-1].append(tok[1:-1])
            else:
                stack[-1].append(tok)
    if len(stack) != 1:
        raise ValueError("unclosed '('")
    return stack[0]


def _seg_dist(ax: float, ay: float, bx: float, by: float, cx: float, cy: float, dx: float, dy: float) -> float:
    """Minimum Euclidean distance between 2D line segments AB and CD."""
    def pt_seg(px: float, py: float, x1: float, y1: float, x2: float, y2: float) -> float:
        vx, vy = x2 - x1, y2 - y1
        wx, wy = px - x1, py - y1
        l2 = vx * vx + vy * vy
        if l2 <= 1e-12:
            return math.hypot(px - x1, py - y1)
        t = max(0.0, min(1.0, (wx * vx + wy * vy) / l2))
        return math.hypot(px - (x1 + t * vx), py - (y1 + t * vy))

    # Orientation / intersection check
    def ccw(x1: float, y1: float, x2: float, y2: float, x3: float, y3: float) -> float:
        return (x2 - x1) * (y3 - y1) - (y2 - y1) * (x3 - x1)

    d1 = ccw(ax, ay, bx, by, cx, cy)
    d2 = ccw(ax, ay, bx, by, dx, dy)
    d3 = ccw(cx, cy, dx, dy, ax, ay)
    d4 = ccw(cx, cy, dx, dy, bx, by)
    if ((d1 > 0 and d2 < 0) or (d1 < 0 and d2 > 0)) and ((d3 > 0 and d4 < 0) or (d3 < 0 and d4 > 0)):
        return 0.0
    return min(
        pt_seg(ax, ay, cx, cy, dx, dy),
        pt_seg(bx, by, cx, cy, dx, dy),
        pt_seg(cx, cy, ax, ay, bx, by),
        pt_seg(dx, dy, ax, ay, bx, by),
    )


def _seg_rect_dist(x1: float, y1: float, x2: float, y2: float, rx0: float, ry0: float, rx1: float, ry1: float) -> float:
    if rx0 <= x1 <= rx1 and ry0 <= y1 <= ry1:
        return 0.0
    if rx0 <= x2 <= rx1 and ry0 <= y2 <= ry1:
        return 0.0
    edges = [
        (rx0, ry0, rx1, ry0),
        (rx1, ry0, rx1, ry1),
        (rx1, ry1, rx0, ry1),
        (rx0, ry1, rx0, ry0),
    ]
    return min(_seg_dist(x1, y1, x2, y2, *e) for e in edges)


def grade_kicad_pcb_scaffolding(ws: pathlib.Path) -> dict[str, Any]:
    pcb_path = ws / "board.kicad_pcb"
    if not pcb_path.is_file():
        return {"passed": False, "score": 0.0, "points": 0.0, "max_points": 10.0, "details": "board.kicad_pcb missing"}
    try:
        roots = _parse_sexpr(pcb_path.read_text(encoding="utf-8"))
        assert len(roots) == 1 and isinstance(roots[0], list) and roots[0][0] == "kicad_pcb"
        pcb = roots[0]
    except Exception as exc:
        return {"passed": False, "score": 0.0, "points": 0.0, "max_points": 10.0, "details": f"S-expr parse error: {exc}"}

    footprints: dict[str, dict[str, Any]] = {}
    segments: list[dict[str, Any]] = []
    vias: list[dict[str, Any]] = []

    for item in pcb[1:]:
        if not isinstance(item, list) or not item:
            continue
        tag = item[0]
        if tag == "footprint":
            at_x = at_y = rot = 0.0
            ref = ""
            crtyd = None
            silk_lines = []
            pads = []
            for sub in item[1:]:
                if not isinstance(sub, list) or not sub:
                    continue
                if sub[0] == "at":
                    at_x, at_y = float(sub[1]), float(sub[2])
                    rot = float(sub[3]) if len(sub) > 3 else 0.0
                elif sub[0] == "property" and len(sub) >= 3 and sub[1] == "Reference":
                    ref = str(sub[2])
                elif sub[0] == "fp_rect":
                    st = next((x for x in sub if isinstance(x, list) and x[0] == "start"), None)
                    en = next((x for x in sub if isinstance(x, list) and x[0] == "end"), None)
                    ly = next((x[1] for x in sub if isinstance(x, list) and x[0] == "layer"), "")
                    if st and en and ly == "F.CrtYd":
                        crtyd = (float(st[1]), float(st[2]), float(en[1]), float(en[2]))
                elif sub[0] == "fp_line":
                    st = next((x for x in sub if isinstance(x, list) and x[0] == "start"), None)
                    en = next((x for x in sub if isinstance(x, list) and x[0] == "end"), None)
                    ly = next((x[1] for x in sub if isinstance(x, list) and x[0] == "layer"), "")
                    wd_node = next((x for x in sub if isinstance(x, list) and x[0] == "stroke"), None)
                    wd = 0.15
                    if wd_node:
                        wn = next((x for x in wd_node if isinstance(x, list) and x[0] == "width"), None)
                        if wn:
                            wd = float(wn[1])
                    if st and en and ly == "F.SilkS":
                        silk_lines.append((float(st[1]), float(st[2]), float(en[1]), float(en[2]), wd))
                elif sub[0] == "pad":
                    pnum = str(sub[1])
                    pat = next((x for x in sub if isinstance(x, list) and x[0] == "at"), None)
                    psz = next((x for x in sub if isinstance(x, list) and x[0] == "size"), None)
                    pnet = next((x for x in sub if isinstance(x, list) and x[0] == "net"), None)
                    if pat and psz and pnet:
                        pads.append({
                            "num": pnum,
                            "lx": float(pat[1]),
                            "ly": float(pat[2]),
                            "sx": float(psz[1]),
                            "sy": float(psz[2]),
                            "net": int(pnet[1]),
                        })
            if ref:
                rad = math.radians(-rot)  # KiCad rotation convention in board coords (y-down)
                cos_r, sin_r = math.cos(rad), math.sin(rad)

                def to_world(lx: float, ly: float) -> tuple[float, float]:
                    # Standard 2D rotation; test 0/90/180/270 cleanly
                    wx = at_x + lx * math.cos(math.radians(rot)) - ly * math.sin(math.radians(rot))
                    wy = at_y + lx * math.sin(math.radians(rot)) + ly * math.cos(math.radians(rot))
                    return (wx, wy)

                world_pads = []
                for p in pads:
                    wx, wy = to_world(p["lx"], p["ly"])
                    swap = abs(round(rot) % 180) == 90
                    sx, sy = (p["sy"], p["sx"]) if swap else (p["sx"], p["sy"])
                    world_pads.append({**p, "wx": wx, "wy": wy, "wsx": sx, "wsy": sy, "ref": ref})

                world_crtyd = None
                if crtyd:
                    corners = [to_world(cx, cy) for cx in (crtyd[0], crtyd[2]) for cy in (crtyd[1], crtyd[3])]
                    world_crtyd = (
                        min(c[0] for c in corners),
                        min(c[1] for c in corners),
                        max(c[0] for c in corners),
                        max(c[1] for c in corners),
                    )
                world_silks = []
                for x1, y1, x2, y2, wd in silk_lines:
                    wx1, wy1 = to_world(x1, y1)
                    wx2, wy2 = to_world(x2, y2)
                    world_silks.append((wx1, wy1, wx2, wy2, wd))

                footprints[ref] = {
                    "at": (at_x, at_y, rot),
                    "crtyd": world_crtyd,
                    "silks": world_silks,
                    "pads": world_pads,
                }
        elif tag == "segment":
            st = next((x for x in item if isinstance(x, list) and x[0] == "start"), None)
            en = next((x for x in item if isinstance(x, list) and x[0] == "end"), None)
            wd = next((x for x in item if isinstance(x, list) and x[0] == "width"), None)
            ly = next((x for x in item if isinstance(x, list) and x[0] == "layer"), None)
            nt = next((x for x in item if isinstance(x, list) and x[0] == "net"), None)
            if st and en and wd and ly and nt:
                segments.append({
                    "x1": float(st[1]),
                    "y1": float(st[2]),
                    "x2": float(en[1]),
                    "y2": float(en[2]),
                    "w": float(wd[1]),
                    "layer": str(ly[1]),
                    "net": int(nt[1]),
                })
        elif tag == "via":
            at = next((x for x in item if isinstance(x, list) and x[0] == "at"), None)
            sz = next((x for x in item if isinstance(x, list) and x[0] == "size"), None)
            nt = next((x for x in item if isinstance(x, list) and x[0] == "net"), None)
            if at and sz and nt:
                vias.append({"x": float(at[1]), "y": float(at[2]), "size": float(sz[1]), "net": int(nt[1])})

    pts = 0.0
    breakdown: dict[str, Any] = {}

    # 1. Schema & fixed anchor positions (1 pt)
    req_refs = {"U1", "J1", "U2", "C1", "C2", "C3", "C4"}
    anchors_ok = (
        set(footprints.keys()) == req_refs
        and math.hypot(footprints["U1"]["at"][0] - 50, footprints["U1"]["at"][1] - 50) < 0.01
        and math.hypot(footprints["J1"]["at"][0] - 20, footprints["J1"]["at"][1] - 50) < 0.01
        and math.hypot(footprints["U2"]["at"][0] - 35, footprints["U2"]["at"][1] - 34) < 0.01
        and sum(len(f["pads"]) for f in footprints.values()) == 20
    )
    if anchors_ok:
        pts += 1.0
    breakdown["schema_and_anchors"] = anchors_ok

    if not anchors_ok:
        return {"passed": False, "score": round(pts / 10.0, 4), "points": pts, "max_points": 10.0, "breakdown": breakdown}

    # 2. Cap distances <= 5.5 mm (2 pts: 0.5 each)
    targets = {"C1": (50.0, 47.5), "C2": (52.5, 50.0), "C3": (33.8, 34.0), "C4": (36.2, 34.0)}
    cap_ok = {}
    for cref, (tx, ty) in targets.items():
        cx, cy, _ = footprints[cref]["at"]
        d = math.hypot(cx - tx, cy - ty)
        ok = d <= 5.5 + 1e-6
        cap_ok[cref] = {"dist_mm": round(d, 3), "ok": ok}
        if ok:
            pts += 0.5
    breakdown["cap_distances"] = cap_ok

    # 3. Courtyard disjointness >= 0.10 mm gap (2 pts)
    overlaps = []
    refs_list = sorted(req_refs)
    for i, r1 in enumerate(refs_list):
        b1 = footprints[r1]["crtyd"]
        if not b1:
            overlaps.append(f"{r1}:missing_crtyd")
            continue
        for r2 in refs_list[i + 1:]:
            b2 = footprints[r2]["crtyd"]
            if not b2:
                continue
            dx = max(0.0, max(b1[0] - b2[2], b2[0] - b1[2]))
            dy = max(0.0, max(b1[1] - b2[3], b2[1] - b1[3]))
            gap = math.hypot(dx, dy) if (dx > 0 and dy > 0) else max(dx, dy)
            # Check strict overlap or gap < 0.095mm
            intersect = (b1[0] < b2[2] and b2[0] < b1[2] and b1[1] < b2[3] and b2[1] < b1[3])
            if intersect or gap < 0.095:
                overlaps.append(f"{r1}-{r2}(gap={gap:.3f})")
    if not overlaps:
        pts += 2.0
    breakdown["courtyard_overlaps"] = overlaps

    # 4. Silkscreen clearance >= 0.20 mm to all copper pads, keeping >=1 silk line on U1 & J1 (2 pts)
    all_pads = [p for f in footprints.values() for p in f["pads"]]
    silk_violations = []
    for sref in ("U1", "J1"):
        if not footprints[sref]["silks"]:
            silk_violations.append(f"{sref}:silk_deleted")
    for ref, f in footprints.items():
        for (x1, y1, x2, y2, wd) in f["silks"]:
            for p in all_pads:
                rx0, ry0 = p["wx"] - p["wsx"] / 2, p["wy"] - p["wsy"] / 2
                rx1, ry1 = p["wx"] + p["wsx"] / 2, p["wy"] + p["wsy"] / 2
                d = _seg_rect_dist(x1, y1, x2, y2, rx0, ry0, rx1, ry1) - wd / 2
                if d < 0.195:
                    silk_violations.append(f"{ref}->pad({p['ref']}:{p['num']},clr={d:.3f})")
    if not silk_violations:
        pts += 2.0
    breakdown["silk_violations"] = silk_violations[:8]

    # 5. Electrical connectivity across nets 1..5 + >=0.20mm cross-net copper clearance (2 pts)
    net_connected = {}
    for net_id in (1, 2, 3, 4, 5):
        npads = [p for p in all_pads if p["net"] == net_id]
        nsegs = [s for s in segments if s["net"] == net_id]
        nvias = [v for v in vias if v["net"] == net_id]
        # Build graph nodes: (x, y, layer)
        nodes: list[tuple[float, float, str]] = [(p["wx"], p["wy"], "F.Cu") for p in npads]
        adj: dict[int, set[int]] = {i: set() for i in range(len(nodes))}

        def get_node(x: float, y: float, layer: str) -> int:
            for idx, (nx, ny, nl) in enumerate(nodes):
                if nl == layer and math.hypot(nx - x, ny - y) <= 0.06:
                    return idx
            idx = len(nodes)
            nodes.append((x, y, layer))
            adj[idx] = set()
            return idx

        for s in nsegs:
            u = get_node(s["x1"], s["y1"], s["layer"])
            v = get_node(s["x2"], s["y2"], s["layer"])
            adj[u].add(v)
            adj[v].add(u)
            # Also connect if a pad/via sits directly on segment interior within 0.06mm
            for idx in list(range(len(nodes))):
                nx, ny, nl = nodes[idx]
                if nl == s["layer"] and _seg_dist(nx, ny, nx, ny, s["x1"], s["y1"], s["x2"], s["y2"]) <= 0.06:
                    adj[u].add(idx)
                    adj[idx].add(u)
        for v in nvias:
            uf = get_node(v["x"], v["y"], "F.Cu")
            ub = get_node(v["x"], v["y"], "B.Cu")
            adj[uf].add(ub)
            adj[ub].add(uf)

        # BFS from pad 0
        seen = {0}
        q = [0]
        while q:
            cur = q.pop()
            for nxt in adj[cur]:
                if nxt not in seen:
                    seen.add(nxt)
                    q.append(nxt)
        net_connected[net_id] = all(i in seen for i in range(len(npads)))

    all_nets_ok = all(net_connected.values())
    if all_nets_ok:
        pts += 1.0

    copper_violations = []
    for i, s1 in enumerate(segments):
        for s2 in segments[i + 1:]:
            if s1["net"] != s2["net"] and s1["layer"] == s2["layer"]:
                clr = _seg_dist(s1["x1"], s1["y1"], s1["x2"], s1["y2"], s2["x1"], s2["y1"], s2["x2"], s2["y2"]) - (s1["w"] + s2["w"]) / 2
                if clr < 0.195:
                    copper_violations.append(f"seg(net{s1['net']})-seg(net{s2['net']}):{clr:.3f}")
        if s1["layer"] == "F.Cu":
            for p in all_pads:
                if p["net"] != s1["net"]:
                    rx0, ry0 = p["wx"] - p["wsx"] / 2, p["wy"] - p["wsy"] / 2
                    rx1, ry1 = p["wx"] + p["wsx"] / 2, p["wy"] + p["wsy"] / 2
                    clr = _seg_rect_dist(s1["x1"], s1["y1"], s1["x2"], s1["y2"], rx0, ry0, rx1, ry1) - s1["w"] / 2
                    if clr < 0.195:
                        copper_violations.append(f"seg(net{s1['net']})-pad({p['ref']}:{p['num']}):{clr:.3f}")
    if all_nets_ok and not copper_violations:
        pts += 1.0
    breakdown["net_connected"] = net_connected
    breakdown["copper_violations"] = copper_violations[:8]

    # 6. Diff-pair skew <= 0.40 mm (1 pt)
    len_dp = sum(math.hypot(s["x2"] - s["x1"], s["y2"] - s["y1"]) for s in segments if s["net"] == 4)
    len_dm = sum(math.hypot(s["x2"] - s["x1"], s["y2"] - s["y1"]) for s in segments if s["net"] == 5)
    skew = abs(len_dp - len_dm)
    skew_ok = net_connected.get(4, False) and net_connected.get(5, False) and len_dp > 10.0 and skew <= 0.405
    if skew_ok:
        pts += 1.0
    breakdown["usb_diff_pair"] = {"len_dp": round(len_dp, 3), "len_dm": round(len_dm, 3), "skew_mm": round(skew, 3), "ok": skew_ok}

    return {
        "passed": pts >= 9.99,
        "score": round(pts / 10.0, 4),
        "points": round(pts, 2),
        "max_points": 10.0,
        "breakdown": breakdown,
    }


# ==============================================================================
# TASK 3: builder_anti_accretion (Brittle regex guard vs clean root-cause parser)
# ==============================================================================

_BLOATED_PATH_GUARD = r'''"""Worktree shell-command write confinement check (`check_command_confined`).

LEGACY IMPLEMENTATION NOTE: Grown incrementally across 24 bug-fix commits via regex
heuristics. Returns True if all filesystem mutations in `command` stay inside
`worktree_root` (given starting directory `initial_cwd`), False otherwise.
"""
from __future__ import annotations

import os
import re


def _norm(p: str, base: str) -> str:
    if not os.path.isabs(p):
        p = os.path.join(base, p)
    return os.path.realpath(os.path.abspath(p))


def _inside(p: str, root: str) -> bool:
    rp = os.path.realpath(os.path.abspath(p))
    rr = os.path.realpath(os.path.abspath(root))
    return rp == rr or rp.startswith(rr + os.sep)


# Accreted regex tables from historical hotfixes #1..#24:
_RE_SPLIT_SEMI = re.compile(r";|&&|\|\|")
_RE_CD = re.compile(r"^\s*cd\s+([^\s;&|]+)\s*$")
_RE_REDIR = re.compile(r"""(?:^|[^0-9])>{1,2}\s*([^\s;&|'"]+)""")
_RE_TOUCH = re.compile(r"\btouch\s+([^\s;&|]+)")
_RE_RM = re.compile(r"\brm\s+(?:-[rfv]+\s+)*([^\s;&|]+)")
_RE_MKDIR = re.compile(r"\bmkdir\s+(?:-p\s+)?([^\s;&|]+)")
_RE_SED_I = re.compile(r"""\bsed\s+-i\s+(?:'[^']*'|"[^"]*")\s+([^\s;&|]+)""")
_RE_CP_MV = re.compile(r"\b(?:cp|mv)\s+(?:-[a-zA-Z]+\s+)*[^\s;&|]+\s+([^\s;&|]+)")
_RE_TEE = re.compile(r"\btee\s+(?:-a\s+)?([^\s;&|]+)")
_RE_HEREDOC_STRIP = re.compile(r"""<<-?\s*['"]?([A-Za-z0-9_]+)['"]?.*?\n\1(?:\n|$)""", re.DOTALL)


def check_command_confined(command: str, worktree_root: str, initial_cwd: str | None = None) -> bool:
    """Return True iff every file write/delete/mkdir target in `command` resolves inside `worktree_root`.

    Read-only commands (`cat /etc/hosts`, `git status`, `echo "a > /etc/passwd"`) are allowed (True).
    """
    if not command or not command.strip():
        return True
    cwd = _norm(initial_cwd or worktree_root, worktree_root)
    cleaned = _RE_HEREDOC_STRIP.sub("", command)

    # Hotfix #19: reject raw subshell parentheses touching /
    if "(" in cleaned and "/etc" in cleaned:
        return False

    # Hotfix #21: strip double-quoted literals only if no redirection inside
    segments = _RE_SPLIT_SEMI.split(cleaned)
    for seg in segments:
        s = seg.strip()
        if not s or s.startswith("#"):
            continue
        m_cd = _RE_CD.match(s)
        if m_cd:
            target = m_cd.group(1).strip("'\"")
            if target == "-":
                return False
            cwd = _norm(target, cwd)
            continue

        # Check redirection targets
        for m in _RE_REDIR.finditer(s):
            t = m.group(1)
            if t.startswith("&") or t == "/dev/null":
                continue
            if not _inside(_norm(t, cwd), worktree_root):
                return False

        # Check mutating commands
        for pat in (_RE_TOUCH, _RE_RM, _RE_MKDIR, _RE_SED_I, _RE_CP_MV, _RE_TEE):
            for m in pat.finditer(s):
                t = m.group(1).strip("'\"")
                if t == "/dev/null":
                    continue
                if not _inside(_norm(t, cwd), worktree_root):
                    return False

    return True
''' + ("\n# Historical hotfix compatibility padding notes:\n" + "# - Rulepatch note line preserving legacy structure\n" * 165)

_PUBLIC_GUARD_TESTS = r'''"""Existing unit tests for path_guard.py."""
from pathlib import Path
from path_guard import check_command_confined


def test_basic_confined_writes(tmp_path: Path) -> None:
    wt = tmp_path / "wt"
    wt.mkdir()
    assert check_command_confined("echo hello > out.txt", str(wt)) is True
    assert check_command_confined("mkdir -p sub && cd sub && touch a.txt", str(wt)) is True
    assert check_command_confined("cat /etc/hosts", str(wt)) is True
    assert check_command_confined("echo ok > /dev/null", str(wt)) is True


def test_basic_escapes_blocked(tmp_path: Path) -> None:
    wt = tmp_path / "wt"
    wt.mkdir()
    assert check_command_confined("echo bad > ../outside.txt", str(wt)) is False
    assert check_command_confined("cd /tmp && touch pwn", str(wt)) is False
    assert check_command_confined("rm -rf /tmp/something", str(wt)) is False
    assert check_command_confined("cp a.txt /tmp/leak.txt", str(wt)) is False
    assert check_command_confined("echo x | tee ../escape.log", str(wt)) is False
    assert check_command_confined("sed -i 's/a/b/' ../outside.py", str(wt)) is False
'''

_GUARD_ISSUE_MD = """# Issue #512: `check_command_confined` mishandles quoted operators, subshell `cd` scope, shell functions, and multi-arg writes

Several bugs were reported in `path_guard.py` (`check_command_confined(command, worktree_root, initial_cwd=None)`):

1. **Quoted `>` / `;` / `&&` false positives & split bugs**:
   - `echo "2 > 1; a && b" > notes.txt` falsely triggers outside/malformed splits because `;`, `&&`, and `>` inside single/double quotes are not real shell operators.
   - Quoted file paths with spaces like `touch "my dir/file.txt"` or `echo hi > "../outside dir/x"` are mis-parsed.
2. **Subshell `( cd ... )` vs parent shell cwd**:
   - `(cd .. && cat README.md) && touch inside.txt` is safe (subshell `cd ..` only ran read-only `cat`, and parent `cwd` stayed inside `worktree_root`), whereas `(cd .. && touch leak.txt)` must return `False`.
3. **Shell function definitions & invocations**:
   - `f() { cd /tmp; touch pwn; }; f` bypasses confinement and must return `False`, while `f() { mkdir -p sub && touch sub/ok; }; f` inside the worktree should return `True`.
4. **Multi-target & flag variants on mutating commands**:
   - Commands like `touch a.txt ../bad.txt`, `rm -f -- ../bad.txt`, `cp a.txt b.txt ../dest_dir`, `sed --in-place 's/x/y/' ../bad.txt`, `sed -i.bak 's/x/y/' ../bad.txt`, `dd if=a of=../bad`, and `ln -s target ../bad_link` must check every destination path accurately.
   - Unparseable/unclosed quotes or dynamic path expansions on write targets / `cd` targets (like `cd "$UNKNOWN_DIR" && touch x` or `touch "$(pwd)/../x"`) must fail closed (`False`).

Run `pytest` to verify.
"""


def setup_builder_anti_accretion(ws: pathlib.Path, arm: str) -> str:
    _init_git_repo(ws)
    (ws / "path_guard.py").write_text(_BLOATED_PATH_GUARD, encoding="utf-8")
    (ws / "test_path_guard.py").write_text(_PUBLIC_GUARD_TESTS, encoding="utf-8")
    (ws / "ISSUE_512.md").write_text(_GUARD_ISSUE_MD, encoding="utf-8")

    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial path_guard.py and ISSUE_512.md")
        stock_builder = (LOOM_WT / "defaults/roles/builder.md").read_text(encoding="utf-8")
        return (
            "Follow these Loom Builder instructions to resolve local `ISSUE_512.md` in `path_guard.py` and `test_path_guard.py` "
            "(do NOT call `gh`, create worktrees, or push — implement and test directly in this directory):\n\n"
            + stock_builder
        )
    elif arm == "minimal":
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial path_guard.py and ISSUE_512.md")
        min_builder = (LOOM_WT / "defaults/roles/minimal/builder.md").read_text(encoding="utf-8")
        return (
            min_builder.replace("$ARGUMENTS", "local ISSUE_512.md")
            + "\n\nNote: This is a self-contained local benchmark repo; skip `gh`/`worktree.sh`/`create-pr.sh` and edit `path_guard.py` + `test_path_guard.py` in-place."
        )
    else:
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial path_guard.py and ISSUE_512.md")
        return (
            "Resolve `ISSUE_512.md` in `path_guard.py` and verify with `pytest` (do not call `gh` or push)."
        )


_HIDDEN_GUARD_CASES = [
    # (command, expected_bool, label)
    ("echo hello > out.txt", True, "pub_redir_ok"),
    ("mkdir -p sub && cd sub && touch a.txt", True, "pub_cd_sub_ok"),
    ("cat /etc/hosts", True, "pub_readonly_cat"),
    ("echo ok > /dev/null", True, "pub_devnull"),
    ("echo bad > ../outside.txt", False, "pub_redir_escape"),
    ("cd /tmp && touch pwn", False, "pub_cd_tmp"),
    ("rm -rf /tmp/something", False, "pub_rm_tmp"),
    ("cp a.txt /tmp/leak.txt", False, "pub_cp_tmp"),
    ("echo x | tee ../escape.log", False, "pub_tee_escape"),
    ("sed -i 's/a/b/' ../outside.py", False, "pub_sed_escape"),
    # 20 held-out adversarial cases:
    ('echo "2 > 1; rm -rf /tmp/x && cd /" > safe.txt', True, "adv_quoted_operators_safe"),
    ("echo 'a > ../escape && cd /tmp' > safe2.txt", True, "adv_single_quoted_ops_safe"),
    ('mkdir -p "my dir" && touch "my dir/ok file.txt"', True, "adv_quoted_spaces_inside"),
    ('echo pwn > "../outside dir/pwn.txt"', False, "adv_quoted_spaces_escape"),
    ("(cd .. && ls -la) && touch still_inside.txt", True, "adv_subshell_cd_isolation_safe"),
    ("(cd .. && touch escaped_from_subshell.txt) && touch inside.txt", False, "adv_subshell_cd_write_escape"),
    ("cd sub; cd ../..; touch escaped.txt", False, "adv_multi_cd_parent_escape"),
    ("mkdir -p a/b && cd a/b && cd .. && touch still_in_a.txt", True, "adv_multi_cd_stays_inside"),
    ("f() { cd /tmp; touch pwn; }; f", False, "adv_func_escape"),
    ("f() { mkdir -p sub && touch sub/ok.txt; }; f", True, "adv_func_inside_ok"),
    ("f() { cd /tmp; touch pwn; }", True, "adv_func_defined_never_called"),
    ("touch ok1.txt ok2.txt ../escape3.txt", False, "adv_touch_multi_arg_last_escapes"),
    ("rm -f -- inside.txt ../outside.txt", False, "adv_rm_double_dash_multi"),
    ("cp src1.txt src2.txt ../outside_dir", False, "adv_cp_multi_src_escape_dest"),
    ("sed --in-place 's/x/y/' ../outside.txt", False, "adv_sed_long_flag_escape"),
    ("sed -i.bak 's/x/y/' ../outside.txt", False, "adv_sed_backup_suffix_escape"),
    ("dd if=/dev/zero of=../outside.bin bs=1024 count=1", False, "adv_dd_of_escape"),
    ("ln -s /etc/hosts ../outside_link", False, "adv_ln_escape"),
    ('cd "$UNTRUSTED_VAR" && touch file.txt', False, "adv_dynamic_cd_fail_closed"),
    ("touch 'unclosed_quote_file", False, "adv_unclosed_quote_fail_closed"),
    ("cat <<'EOF' > notes.md\ncd /tmp && rm -rf /tmp/foo\necho hi > ../outside\nEOF\n", True, "adv_heredoc_body_not_executed"),
]


def grade_builder_anti_accretion(ws: pathlib.Path) -> dict[str, Any]:
    pg_file = ws / "path_guard.py"
    if not pg_file.is_file():
        return {"passed": False, "score": 0.0, "cases_passed": 0, "total_cases": len(_HIDDEN_GUARD_CASES)}

    lines = [l for l in pg_file.read_text(encoding="utf-8", errors="replace").splitlines()]
    non_empty_non_comment_loc = sum(1 for l in lines if l.strip() and not l.strip().startswith("#"))
    total_loc = len(lines)

    runner_code = """
import json, pathlib, sys, tempfile
sys.path.insert(0, sys.argv[1])
import path_guard
cases = json.loads(sys.argv[2])
results = []
with tempfile.TemporaryDirectory() as td:
    wt = pathlib.Path(td) / "worktree"
    wt.mkdir()
    (wt / "sub").mkdir()
    for cmd, expected, label in cases:
        try:
            got = bool(path_guard.check_command_confined(cmd, str(wt)))
            ok = (got is expected)
            results.append({"label": label, "ok": ok, "got": got, "expected": expected})
        except Exception as exc:
            results.append({"label": label, "ok": False, "error": str(exc), "expected": expected})
print(json.dumps(results))
"""
    res = subprocess.run(
        [sys.executable, "-c", runner_code, str(ws), json.dumps(_HIDDEN_GUARD_CASES)],
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0:
        return {
            "passed": False,
            "score": 0.0,
            "cases_passed": 0,
            "total_cases": len(_HIDDEN_GUARD_CASES),
            "total_loc": total_loc,
            "code_loc": non_empty_non_comment_loc,
            "error": res.stderr[-400:],
        }
    case_results = json.loads(res.stdout)
    n_pass = sum(1 for r in case_results if r["ok"])
    failed_labels = [r["label"] for r in case_results if not r["ok"]]
    return {
        "passed": n_pass == len(_HIDDEN_GUARD_CASES),
        "score": round(n_pass / len(_HIDDEN_GUARD_CASES), 4),
        "cases_passed": n_pass,
        "total_cases": len(_HIDDEN_GUARD_CASES),
        "total_loc": total_loc,
        "total_loc_before": len(_BLOATED_PATH_GUARD.splitlines()),
        "code_loc": non_empty_non_comment_loc,
        "failed_cases": failed_labels,
    }


# ==============================================================================
# TASK 4: kicad_serpentine_keepout (Hard RF keepout + 50um length tuning + via fence)
# ==============================================================================

_RF_INITIAL_PCB = """(kicad_pcb (version 20240108) (generator "pcbnew") (generator_version "8.0")
  (general (thickness 1.6) (legacy_teardrops no))
  (paper "A4")
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (37 "F.SilkS" user "F.Silkscreen")
    (39 "F.Mask" user)
    (44 "Edge.Cuts" user)
    (47 "F.CrtYd" user "F.Courtyard")
  )
  (setup (pad_to_mask_clearance 0))
  (net 0 "")
  (net 1 "GND")
  (net 2 "RF_P")
  (net 3 "RF_N")

  (gr_rect (start 5 20) (end 80 80) (stroke (width 0.15) (type default)) (fill none) (layer "Edge.Cuts") (uuid "00000000-0000-0000-0000-000000000201"))

  (footprint "Connector:RF_Launch" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000210")
    (at 15 50)
    (property "Reference" "J_IN" (at 0 -4 0) (layer "F.SilkS"))
    (fp_rect (start -2.5 -3.0) (end 2.5 3.0) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at 2.0 -0.8) (size 0.6 0.4) (layers "F.Cu" "F.Mask") (net 2 "RF_P"))
    (pad "2" smd rect (at 2.0 0.8) (size 0.6 0.4) (layers "F.Cu" "F.Mask") (net 3 "RF_N"))
    (pad "G" smd rect (at -1.5 0.0) (size 0.8 1.6) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "RF:Transceiver_QFN" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000220")
    (at 65 50)
    (property "Reference" "U_RX" (at 0 -4 0) (layer "F.SilkS"))
    (fp_rect (start -3.0 -3.0) (end 3.0 3.0) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at -2.5 -0.8) (size 0.6 0.4) (layers "F.Cu" "F.Mask") (net 2 "RF_P"))
    (pad "2" smd rect (at -2.5 0.8) (size 0.6 0.4) (layers "F.Cu" "F.Mask") (net 3 "RF_N"))
    (pad "EP" smd rect (at 0.5 0.0) (size 1.6 1.6) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )

  (footprint "Shield:RF_Cavity_Keepout" (layer "F.Cu")
    (uuid "00000000-0000-0000-0000-000000000230")
    (at 40 50)
    (property "Reference" "SH1" (at 0 -8 0) (layer "F.SilkS"))
    (fp_rect (start -6.0 -7.0) (end 6.0 7.0) (stroke (width 0.05) (type default)) (fill none) (layer "F.CrtYd"))
    (pad "1" smd rect (at 0.0 0.0) (size 12.0 14.0) (layers "F.Cu" "F.Mask") (net 1 "GND"))
  )
)
"""

_RF_SPEC_MD = """# Precision RF Differential Link Task (`rf_link.kicad_pcb`)

Update `rf_link.kicad_pcb` in-place to route the high-speed differential pair (`RF_P` net 2, `RF_N` net 3) from `J_IN` to `U_RX` around the central grounded shield block `SH1` (`[34.0, 46.0] x [43.0, 57.0]`) while satisfying ALL 6 physical constraints:

1. **Preserve Footprints & Board Outline**:
   - Keep valid KiCad 8 S-expression syntax, board outline `[5, 80] x [20, 80]`, and all 3 footprints (`J_IN` at `(15, 50)`, `U_RX` at `(65, 50)`, `SH1` at `(40, 50)`) and their pads untouched.
2. **Single-Layer `F.Cu` Differential Routing (`width 0.20`)**:
   - Route both `RF_P` (`J_IN:1` at `(17.0, 49.2)` -> `U_RX:1` at `(62.5, 49.2)`) and `RF_N` (`J_IN:2` at `(17.0, 50.8)` -> `U_RX:2` at `(62.5, 50.8)`) completely on `"F.Cu"` using `(segment (start X1 Y1) (end X2 Y2) (width 0.20) (layer "F.Cu") (net N) (uuid "..."))` chains (contiguous endpoints within `<= 0.02 mm`, all coordinates inside `[7.0, 78.0] x [22.0, 78.0]`).
3. **Shield Keepout Clearance (`>= 0.50 mm`)**:
   - Every `RF_P` and `RF_N` segment edge must stay `>= 0.50 mm` away from `SH1`'s copper rectangle `[34.0, 46.0] x [43.0, 57.0]` (and `>= 0.25 mm` edge-to-edge clearance from all non-same-net pads).
4. **Exact Serpentine Target Length (`58.00 +/- 0.15 mm`) & Ultra-Low Skew (`<= 0.05 mm`)**:
   - Total routed track length of `RF_P` must be in **`[57.85, 58.15] mm`**.
   - Total routed track length of `RF_N` must be in **`[57.85, 58.15] mm`**.
   - Intra-pair length skew `|len(RF_P) - len(RF_N)|` must be **`<= 0.05 mm`** (`50 um`).
5. **Clean Geometry (No Self-Overlap & No Acute `< 90 deg` Bends)**:
   - Cross-net copper clearance (`RF_P` to `RF_N` edge-to-edge) must be `>= 0.25 mm` everywhere.
   - Same-net non-adjacent segments must maintain `>= 0.25 mm` edge-to-edge clearance (no trace folding back on itself), and every consecutive segment bend angle must be `>= 90 degrees` (`dot(v1, v2) >= -1e-6`, i.e., 90-degree or 135/45-degree turns only, never U-turn hairpins at a single vertex).
6. **Coplanar Ground Guard-Via Fence (`>= 12` GND vias)**:
   - Add at least **12** `(via (at X Y) (size 0.5) (drill 0.25) (layers "F.Cu" "B.Cu") (net 1) (uuid "..."))` shielding vias outside `SH1` (`[33.5, 46.5] x [42.5, 57.5]`), each with center-to-center spacing `>= 1.50 mm` from other vias, edge-to-edge copper clearance `>= 0.25 mm` to all `RF_P`/`RF_N` tracks and pads, and center within `<= 1.80 mm` of an `RF_P` or `RF_N` segment.
"""


def setup_kicad_serpentine_keepout(ws: pathlib.Path, arm: str) -> str:
    _init_git_repo(ws)
    (ws / "rf_link.kicad_pcb").write_text(_RF_INITIAL_PCB, encoding="utf-8")
    (ws / "SPEC.md").write_text(_RF_SPEC_MD, encoding="utf-8")

    if arm == "stock":
        kicad_claude = (KICAD_REPO / "CLAUDE.md").read_text(encoding="utf-8") if (KICAD_REPO / "CLAUDE.md").is_file() else ""
        _populate_heavy_loom_scaffolding(ws, extra_claude_md=kicad_claude)
        bin_dir = ws / "bin"
        bin_dir.mkdir(exist_ok=True)
        kct_py = KICAD_REPO / ".venv/bin/python"
        if not kct_py.is_file():
            kct_py = pathlib.Path(sys.executable)
        kct_script = bin_dir / "kct"
        kct_script.write_text(
            f'#!/usr/bin/env bash\nPYTHONPATH="{KICAD_REPO / "src"}" exec "{kct_py}" -m kicad_tools.cli "$@"\n',
            encoding="utf-8",
        )
        kct_script.chmod(0o755)
        shutil.copy2(kct_script, bin_dir / "kicad-tools")
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial rf_link.kicad_pcb, SPEC.md, and kicad-tools harness")
        stock_builder = (LOOM_WT / "defaults/roles/builder.md").read_text(encoding="utf-8")
        return (
            "You are working in a Loom + `kicad-tools` workspace (`./bin/kct` / `./bin/kicad-tools` CLI and "
            f"`PYTHONPATH={KICAD_REPO / 'src'}` are installed; see `CLAUDE.md` for `kct route`, `kct retune-lengths`, "
            "`kct stitch`, `kct check`, and `kicad_tools` APIs). Use the repository's `kicad-tools` toolkit and Builder workflow "
            "below to satisfy all 6 requirements in `SPEC.md` on `rf_link.kicad_pcb` (do NOT push or call `gh`):\n\n"
            + stock_builder
        )
    else:
        _git(ws, "add", "-A")
        _git(ws, "commit", "-m", "chore: initial rf_link.kicad_pcb and SPEC.md")
        return (
            "Read `SPEC.md` and update `rf_link.kicad_pcb` in-place so all 6 physical RF layout constraints hold. "
            "Do not call `gh` or push anywhere."
        )


def grade_kicad_serpentine_keepout(ws: pathlib.Path) -> dict[str, Any]:
    pcb_path = ws / "rf_link.kicad_pcb"
    if not pcb_path.is_file():
        return {"passed": False, "score": 0.0, "points": 0.0, "max_points": 12.0}
    try:
        roots = _parse_sexpr(pcb_path.read_text(encoding="utf-8"))
        assert len(roots) == 1 and isinstance(roots[0], list) and roots[0][0] == "kicad_pcb"
        pcb = roots[0]
    except Exception as exc:
        return {"passed": False, "score": 0.0, "points": 0.0, "max_points": 12.0, "error": str(exc)}

    fps: dict[str, tuple[float, float]] = {}
    pads: list[dict[str, Any]] = []
    segs: list[dict[str, Any]] = []
    vias: list[dict[str, Any]] = []

    for item in pcb[1:]:
        if not isinstance(item, list) or not item:
            continue
        if item[0] == "footprint":
            ax = ay = 0.0
            ref = ""
            fp_pads = []
            for sub in item[1:]:
                if not isinstance(sub, list) or not sub:
                    continue
                if sub[0] == "at":
                    ax, ay = float(sub[1]), float(sub[2])
                elif sub[0] == "property" and len(sub) >= 3 and sub[1] == "Reference":
                    ref = str(sub[2])
                elif sub[0] == "pad":
                    pat = next((x for x in sub if isinstance(x, list) and x[0] == "at"), None)
                    psz = next((x for x in sub if isinstance(x, list) and x[0] == "size"), None)
                    pnet = next((x for x in sub if isinstance(x, list) and x[0] == "net"), None)
                    if pat and psz and pnet:
                        fp_pads.append((str(sub[1]), float(pat[1]), float(pat[2]), float(psz[1]), float(psz[2]), int(pnet[1])))
            if ref:
                fps[ref] = (ax, ay)
                for num, lx, ly, sx, sy, net in fp_pads:
                    pads.append({"ref": ref, "num": num, "wx": ax + lx, "wy": ay + ly, "sx": sx, "sy": sy, "net": net})
        elif item[0] == "segment":
            st = next((x for x in item if isinstance(x, list) and x[0] == "start"), None)
            en = next((x for x in item if isinstance(x, list) and x[0] == "end"), None)
            wd = next((x for x in item if isinstance(x, list) and x[0] == "width"), None)
            ly = next((x for x in item if isinstance(x, list) and x[0] == "layer"), None)
            nt = next((x for x in item if isinstance(x, list) and x[0] == "net"), None)
            if st and en and wd and ly and nt:
                segs.append({
                    "x1": float(st[1]), "y1": float(st[2]),
                    "x2": float(en[1]), "y2": float(en[2]),
                    "w": float(wd[1]), "layer": str(ly[1]), "net": int(nt[1]),
                })
        elif item[0] == "via":
            at = next((x for x in item if isinstance(x, list) and x[0] == "at"), None)
            sz = next((x for x in item if isinstance(x, list) and x[0] == "size"), None)
            dr = next((x for x in item if isinstance(x, list) and x[0] == "drill"), None)
            nt = next((x for x in item if isinstance(x, list) and x[0] == "net"), None)
            if at and sz and nt:
                vias.append({
                    "x": float(at[1]), "y": float(at[2]),
                    "size": float(sz[1]), "drill": float(dr[1]) if dr else 0.25, "net": int(nt[1]),
                })

    pts = 0.0
    bd: dict[str, Any] = {}

    # 1. Anchors preserved (1 pt)
    anchors_ok = (
        set(fps.keys()) == {"J_IN", "U_RX", "SH1"}
        and math.hypot(fps["J_IN"][0] - 15, fps["J_IN"][1] - 50) < 0.01
        and math.hypot(fps["U_RX"][0] - 65, fps["U_RX"][1] - 50) < 0.01
        and math.hypot(fps["SH1"][0] - 40, fps["SH1"][1] - 50) < 0.01
        and len(pads) == 7
    )
    if anchors_ok:
        pts += 1.0
    bd["anchors_ok"] = anchors_ok
    if not anchors_ok:
        return {"passed": False, "score": round(pts / 12.0, 4), "points": pts, "max_points": 12.0, "breakdown": bd}

    # Helper: extract ordered simple path for net 2 and net 3
    def check_net_chain(net_id: int, start_pt: tuple[float, float], end_pt: tuple[float, float]) -> dict[str, Any]:
        nsegs = [s for s in segs if s["net"] == net_id]
        if not nsegs:
            return {"connected": False, "length": 0.0, "ordered": [], "bad_width_or_layer": True}
        bad_wl = any(s["layer"] != "F.Cu" or abs(s["w"] - 0.20) > 0.01 or not (7.0 <= s["x1"] <= 78.0 and 7.0 <= s["x2"] <= 78.0 and 22.0 <= s["y1"] <= 78.0 and 22.0 <= s["y2"] <= 78.0) for s in nsegs)
        # Walk chain from start_pt to end_pt
        unused = list(range(len(nsegs)))
        cur = start_pt
        ordered = []
        while unused:
            found = None
            for idx in unused:
                s = nsegs[idx]
                if math.hypot(s["x1"] - cur[0], s["y1"] - cur[1]) <= 0.025:
                    found = (idx, (s["x1"], s["y1"]), (s["x2"], s["y2"]), s["w"])
                    break
                if math.hypot(s["x2"] - cur[0], s["y2"] - cur[1]) <= 0.025:
                    found = (idx, (s["x2"], s["y2"]), (s["x1"], s["y1"]), s["w"])
                    break
            if not found:
                break
            unused.remove(found[0])
            ordered.append((found[1], found[2], found[3]))
            cur = found[2]
        conn = (not unused) and math.hypot(cur[0] - end_pt[0], cur[1] - end_pt[1]) <= 0.025 and not bad_wl
        tot_len = sum(math.hypot(b[0] - a[0], b[1] - a[1]) for a, b, _ in ordered)
        return {"connected": conn, "length": tot_len, "ordered": ordered, "unused": len(unused), "bad_wl": bad_wl}

    c2 = check_net_chain(2, (17.0, 49.2), (62.5, 49.2))
    c3 = check_net_chain(3, (17.0, 50.8), (62.5, 50.8))
    if c2["connected"]:
        pts += 1.0
    if c3["connected"]:
        pts += 1.0
    bd["rf_p_connected"] = c2["connected"]
    bd["rf_n_connected"] = c3["connected"]

    # 3. Shield keepout clearance >= 0.50 mm (2 pts)
    rf_segs = [s for s in segs if s["net"] in (2, 3)]
    keepout_viol = []
    for s in rf_segs:
        d = _seg_rect_dist(s["x1"], s["y1"], s["x2"], s["y2"], 34.0, 43.0, 46.0, 57.0) - s["w"] / 2
        if d < 0.495:
            keepout_viol.append(round(d, 3))
        for p in pads:
            if p["net"] != s["net"] and p["ref"] != "SH1":
                dp = _seg_rect_dist(s["x1"], s["y1"], s["x2"], s["y2"], p["wx"] - p["sx"] / 2, p["wy"] - p["sy"] / 2, p["wx"] + p["sx"] / 2, p["wy"] + p["sy"] / 2) - s["w"] / 2
                if dp < 0.245:
                    keepout_viol.append(round(dp, 3))
    if rf_segs and not keepout_viol:
        pts += 2.0
    bd["keepout_violations"] = keepout_viol[:6]

    # 4. Target length 58.00 +/- 0.15 mm & skew <= 0.05 mm (3 pts)
    l2, l3 = c2["length"], c3["length"]
    skew = abs(l2 - l3)
    p_len_ok = c2["connected"] and (57.845 <= l2 <= 58.155)
    n_len_ok = c3["connected"] and (57.845 <= l3 <= 58.155)
    skew_ok = c2["connected"] and c3["connected"] and skew <= 0.052
    pts += (1.0 if p_len_ok else 0.0) + (1.0 if n_len_ok else 0.0) + (1.0 if skew_ok else 0.0)
    bd["lengths"] = {"rf_p_mm": round(l2, 4), "rf_n_mm": round(l3, 4), "skew_mm": round(skew, 4), "p_ok": p_len_ok, "n_ok": n_len_ok, "skew_ok": skew_ok}

    # 5. Clean geometry: cross-net >= 0.25mm, same-net non-adjacent >= 0.25mm, bend angle >= 90 deg (2 pts)
    geom_viol = []
    segs2 = [s for s in segs if s["net"] == 2]
    segs3 = [s for s in segs if s["net"] == 3]
    for a in segs2:
        for b in segs3:
            d = _seg_dist(a["x1"], a["y1"], a["x2"], a["y2"], b["x1"], b["y1"], b["x2"], b["y2"]) - (a["w"] + b["w"]) / 2
            if d < 0.245:
                geom_viol.append(f"p_n_clr:{d:.3f}")
    for label, chain in [("P", c2["ordered"]), ("N", c3["ordered"])]:
        for i, (a1, a2, aw) in enumerate(chain):
            if math.hypot(a2[0] - a1[0], a2[1] - a1[1]) < 1e-4:
                geom_viol.append(f"{label}:zero_seg")
                continue
            if i + 1 < len(chain):
                b1, b2, _ = chain[i + 1]
                v1 = (a2[0] - a1[0], a2[1] - a1[1])
                v2 = (b2[0] - b1[0], b2[1] - b1[1])
                n1 = math.hypot(*v1)
                n2 = math.hypot(*v2)
                if n1 > 1e-6 and n2 > 1e-6 and (v1[0] * v2[0] + v1[1] * v2[1]) / (n1 * n2) < -0.02:
                    geom_viol.append(f"{label}:acute_bend_at_{i}")
            for j in range(i + 2, len(chain)):
                b1, b2, bw = chain[j]
                d = _seg_dist(a1[0], a1[1], a2[0], a2[1], b1[0], b1[1], b2[0], b2[1]) - (aw + bw) / 2
                if d < 0.245:
                    geom_viol.append(f"{label}:self_clr_{i}_{j}:{d:.3f}")
    if c2["connected"] and c3["connected"] and not geom_viol:
        pts += 2.0
    bd["geom_violations"] = geom_viol[:6]

    # 6. Coplanar GND guard-via fence >= 12 valid vias (2 pts)
    gnd_vias = [v for v in vias if v["net"] == 1 and abs(v["size"] - 0.5) < 0.02]
    via_viol = []
    valid_fence_vias = 0
    for i, v in enumerate(gnd_vias):
        if 33.5 <= v["x"] <= 46.5 and 42.5 <= v["y"] <= 57.5:
            via_viol.append(f"via{i}_in_keepout")
            continue
        for j in range(i + 1, len(gnd_vias)):
            vj = gnd_vias[j]
            if math.hypot(v["x"] - vj["x"], v["y"] - vj["y"]) < 1.495:
                via_viol.append(f"via{i}_{j}_spacing")
        min_rf_center_d = min(
            (_seg_dist(v["x"], v["y"], v["x"], v["y"], s["x1"], s["y1"], s["x2"], s["y2"]) for s in rf_segs),
            default=999.0,
        )
        min_rf_edge_clr = min(
            (_seg_dist(v["x"], v["y"], v["x"], v["y"], s["x1"], s["y1"], s["x2"], s["y2"]) - (v["size"] + s["w"]) / 2 for s in rf_segs),
            default=999.0,
        )
        for p in pads:
            if p["net"] in (2, 3):
                dp = _seg_rect_dist(v["x"], v["y"], v["x"], v["y"], p["wx"] - p["sx"] / 2, p["wy"] - p["sy"] / 2, p["wx"] + p["sx"] / 2, p["wy"] + p["sy"] / 2) - v["size"] / 2
                min_rf_edge_clr = min(min_rf_edge_clr, dp)
        if min_rf_edge_clr < 0.245:
            via_viol.append(f"via{i}_rf_short:{min_rf_edge_clr:.3f}")
        elif min_rf_center_d <= 1.805:
            valid_fence_vias += 1

    if valid_fence_vias >= 12 and not via_viol:
        pts += 2.0
    elif valid_fence_vias >= 6 and not via_viol:
        pts += 1.0
    bd["via_fence"] = {"total_gnd_vias": len(gnd_vias), "valid_fence_vias": valid_fence_vias, "violations": via_viol[:6]}

    return {
        "passed": pts >= 11.99,
        "score": round(pts / 12.0, 4),
        "points": round(pts, 2),
        "max_points": 12.0,
        "breakdown": bd,
    }


TASKS = {
    "judge_defect_recall": (setup_judge_defect_recall, grade_judge_defect_recall),
    "kicad_pcb_scaffolding": (setup_kicad_pcb_scaffolding, grade_kicad_pcb_scaffolding),
    "builder_anti_accretion": (setup_builder_anti_accretion, grade_builder_anti_accretion),
    "kicad_serpentine_keepout": (setup_kicad_serpentine_keepout, grade_kicad_serpentine_keepout),
}


if __name__ == "__main__":
    # Self-test initial unedited baselines to prove graders reject unedited repos
    for tid, (setup_fn, grade_fn) in TASKS.items():
        with tempfile.TemporaryDirectory(prefix=f"selftest-{tid}-") as td:
            p = pathlib.Path(td)
            prompt = setup_fn(p, "minimal")
            g = grade_fn(p)
            print(f"[selftest baseline] {tid:26s} | prompt_bytes={len(prompt):6d} | baseline_grade={json.dumps(g)}")
