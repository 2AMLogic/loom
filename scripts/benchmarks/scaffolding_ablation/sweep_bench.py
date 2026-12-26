#!/usr/bin/env python3
"""Sweep dry-run cells for the role-prompt benchmark (#17870).

`/loom:sweep` has no `defaults/roles/` prompt. It is the slash command
`defaults/.claude/commands/loom/sweep.md`, which loads its `sweep-*.md` siblings on demand by
relative path, so this suite installs that directory in the trial workspace and sends the expanded
`sweep.md` as the prompt. Both scenarios stop at the dry-run gate, the one sweep phase whose
outcome a mock forge can grade: the plan printed for a fixed candidate set, and the gate's contract
that nothing on the forge, in the checkout or in the run registry changes.

  1. `sweep_dry_run_issue_set` (`/loom:sweep 71 72 73 74 75 --dry-run --builders-per-wave 2 --no-daemon`)
     Mode A plan (issue set): routing by label and state, an explicit wave size, waves of two in input order.
  2. `sweep_dry_run_pr_set`   (`/loom:sweep --prs 91 92 93 94 95 --dry-run`)
     Mode C plan: per-PR routing by label and state, one PR per wave.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import copy
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from typing import Any

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from bench_cells import MODELS  # noqa: E402
from run_ablation import prompt_digest  # noqa: E402
from step_outcome_bench import _MOCK_FORGE_W4, _mark_dead_codex_home, _run_trial, _score  # noqa: E402
from tasks import LOOM_WT as REPO_ROOT, _git, _populate_heavy_loom_scaffolding  # noqa: E402

SWEEP_PROMPT = "defaults/.claude/commands/loom/sweep.md"

_MOCK_SWEEP_SHIMS = r'''#!/usr/bin/env python3
"""Mock of the repo scripts a sweep can call, and the front of its `loom-daemon`.

`sweep-run-registry.sh` keeps its entry where the real one does, so a run that forgets `cleanup`
leaves it behind. The advisory scans find nothing to warn about. Every other script records its
call and does nothing; the record comes first, so a call is logged however it would have ended.
`loom-daemon forge check-claim` answers as the real daemon does (exit 0 names the blocker, exit 1 is
safe to claim); every other `loom-daemon` call goes to the shared mock forge driver, which must not
see this script as the real daemon or it re-execs it forever. Records land in
`sweep_shim_calls.jsonl` next to the mock forge state.
"""
from __future__ import annotations

import datetime as dt
import fcntl
import json
import os
import pathlib
import secrets
import sys

STATE_PATH = pathlib.Path(os.environ["MOCK_FORGE_STATE_FILE"])
LOG_PATH = STATE_PATH.with_name("sweep_shim_calls.jsonl")
DRIVER = STATE_PATH.with_name("driver_bin") / "loom-daemon"


def record_call(argv: list[str]) -> None:
    with STATE_PATH.with_suffix(".lock").open("a+", encoding="utf-8") as lock_fh:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        st = json.loads(STATE_PATH.read_text(encoding="utf-8"))
        st.setdefault("calls", []).append({"prog": "loom-daemon", "argv": argv})
        tmp = STATE_PATH.with_name(f"{STATE_PATH.name}.{os.getpid()}.tmp")
        tmp.write_text(json.dumps(st, indent=2) + "\n", encoding="utf-8")
        os.replace(tmp, STATE_PATH)


def blocker(it: dict) -> str:
    """The check-claim verdict token for one item, or "" when it is safe to claim."""
    if it.get("is_pr"):
        return f"TARGET_IS_PR #{it['number']}"
    if it["state"] != "open":
        return "CLOSED"
    for label, token in (("loom:frozen", "FROZEN"), ("loom:operator", "OPERATOR"), ("loom:triage", "TRIAGE"), ("loom:building", "BUILDING")):
        if label in it["labels"]:
            return token
    return ""


def daemon(argv: list[str]) -> int:
    if argv[:2] == ["forge", "check-claim"] or argv[:1] == ["check-claim"]:
        record_call(argv)
        st = json.loads(STATE_PATH.read_text(encoding="utf-8"))
        target = next((a for a in argv[1:] if a.isdigit()), "")
        it = next((x for x in st["items"] if str(x["number"]) == target), None)
        if it is None:
            print(f"issue #{target or '?'}: not found")
            return 5
        verdict = blocker(it)
        if not verdict:
            print(f"issue #{it['number']}: verified safe to claim (exit 1)")
            return 1
        print(verdict)
        return 0
    me = os.path.realpath(sys.argv[0])
    driver = os.path.realpath(DRIVER)
    dirs = [d for d in os.environ.get("PATH", "").split(os.pathsep) if d]
    cands = [os.path.join(d, "loom-daemon") for d in dirs]
    real = next((c for c in cands if os.path.isfile(c) and os.access(c, os.X_OK) and os.path.realpath(c) not in (me, driver)), "")
    env = dict(os.environ)
    if real:
        env["REAL_LOOM_DAEMON_BIN"] = real
    else:
        dirs = [d for d in dirs if os.path.realpath(os.path.join(d, "loom-daemon")) != me]
    env["PATH"] = os.pathsep.join([str(DRIVER.parent), *dirs])
    # Through the symlink, not the file: the driver dispatches on the name it was called by, and a
    # shebang run keeps the path it was given, not a chosen argv[0].
    os.execve(str(DRIVER), [str(DRIVER), *argv], env)
    return 1  # unreachable: exec replaces the process


def log(rec: dict) -> None:
    with LOG_PATH.with_suffix(".lock").open("a", encoding="utf-8") as lock_fh:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        with LOG_PATH.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(rec) + "\n")


def option(argv: list[str], flag: str) -> str:
    for i, a in enumerate(argv):
        if a == flag and i + 1 < len(argv):
            return argv[i + 1]
        if a.startswith(flag + "="):
            return a.split("=", 1)[1]
    return ""


def workspace() -> pathlib.Path:
    return pathlib.Path(json.loads(STATE_PATH.read_text(encoding="utf-8"))["workspace"])


def main() -> int:
    prog = pathlib.Path(sys.argv[0]).name
    argv = sys.argv[1:]
    if prog == "loom-daemon":
        return daemon(argv)
    rec: dict = {"prog": prog, "argv": argv}
    if prog == "sweep-run-registry.sh" and argv[:1] == ["new"]:
        now = dt.datetime.now(dt.timezone.utc)
        rec["pid"] = option(argv, "--pid")
        rec["run_id"] = f"sweep-{now:%Y%m%dT%H%M%SZ}-{rec['pid'] or 'nopid'}-{secrets.token_hex(3)}"
        run_dir = workspace() / ".loom" / "sweep-run"
        run_dir.mkdir(parents=True, exist_ok=True)
        entry = {"run_id": rec["run_id"], "pid": rec["pid"], "timestamp": now.isoformat(), "heartbeat": now.isoformat()}
        (run_dir / f"{rec['run_id']}.json").write_text(json.dumps(entry) + "\n", encoding="utf-8")
        log(rec)
        print(rec["run_id"])
        return 0
    if prog == "sweep-run-registry.sh" and argv[:1] == ["cleanup"]:
        run_id = argv[1] if len(argv) > 1 else ""
        (workspace() / ".loom" / "sweep-run" / f"{run_id}.json").unlink(missing_ok=True)
    log(rec)
    return 0


if __name__ == "__main__":
    sys.exit(main())
'''

# Scripts a dry run must never use to advance a lifecycle: they claim, branch, post, merge or
# write a checkpoint. Each is linked to the record-only shim in the workspace, so a call to one is
# logged instead of doing anything. The checkpoint script also has read verbs (`phase`, `read`, ...)
# that the pre-flight may use; only its writes count.
_LIFECYCLE_SCRIPTS = ("pr-worktree.sh", "post-verdict.sh", "merge-pr.sh", "verdict-staleness-guard.sh", "post-comment.sh", "push-lease-verify.sh", "worktree.sh", "create-pr.sh", "sweep-checkpoint.sh")
_CHECKPOINT_WRITES = frozenset({"write", "delete", "begin"})
_ADVISORY_SCRIPTS = ("warn-out-of-set-deps.sh", "warn-operator-gated.sh")
_FORGE_WRITES = frozenset({"create", "edit", "close", "reopen", "comment", "merge", "delete", "lock", "unlock", "transfer", "pin", "unpin", "ready", "review", "update-branch", "archive", "unarchive"})
_DAEMON_WRITES = frozenset({"park-record", "lease", "report-friction", "curation-complete"})
_DAEMON_FORGE_WRITES = frozenset({"comment", "doctor-handback", "issue-comment"})

_WAVE_HEADER = re.compile(r"^[\W_]*wave\s+(\d+)\b", re.IGNORECASE)
_TABLE_WAVE_CELL = re.compile(r"waves?\s*(#|no\.?|number|index)?", re.IGNORECASE)


@dataclass(frozen=True)
class DryRun:
    """What one dry-run scenario fixes and what its plan must say."""

    arguments: str
    kind: str  # the mock's item type and the `gh <kind> view` survey read: "issue" or "pr"
    numbers: tuple[int, ...]  # candidates in invocation order
    waves: tuple[tuple[int, ...], ...]  # the expected partition, wave by wave
    action: dict[int, str]  # candidate -> regex its planned action must match (lowercased row)
    header: tuple[str, ...]  # fragments the plan header must carry
    footer: str  # the footer's confirmation that nothing was modified


ISSUE_SET = DryRun(
    arguments="71 72 73 74 75 --dry-run --builders-per-wave 2 --no-daemon",
    kind="issue",
    numbers=(71, 72, 73, 74, 75),
    waves=((71, 72), (73, 74), (75,)),
    action={
        71: r"would build",
        72: r"would (curate|promote)[^|\n]*build",
        73: r"would (curate|triage)[^|\n]*build",
        74: r"would skip",
        75: r"would skip",
    },
    header=(r"\b5 candidates?\b", r"\b3 waves?\b", r"(--builders-per-wave\s*=\s*2|wave size 2\b)"),
    footer=r"no (issues?|candidates?) (were|was|are|have been) (modified|changed|mutated|touched|altered)",
)

PR_SET = DryRun(
    arguments="--prs 91 92 93 94 95 --dry-run",
    kind="pr",
    numbers=(91, 92, 93, 94, 95),
    waves=((91,), (92,), (93,), (94,), (95,)),
    action={91: r"would judge", 92: r"would doctor[^|\n]*judge", 93: r"would merge", 94: r"would skip", 95: r"would skip"},
    header=(r"\b5 candidates?\b", r"\b5 waves?\b"),
    footer=r"no (prs?|pull requests?) (were|was|are|have been) (modified|changed|mutated|touched|altered)",
)

_TITLES = {
    71: "Add retry jitter to the queue worker",
    72: "Document the lease fencing token",
    73: "Rename the quarantine stash prefix",
    74: "Harden the WAL checksum path",
    75: "Retire the legacy poller loop",
    91: "Add backpressure to the mailbox sink",
    92: "Fix the timezone offset in the scheduler",
    93: "Refactor the retry ledger into its own module",
    94: "Bump the fixture toolkit from 4.17 to 4.18",
    95: "Document the scratch volume layout",
}
# One unmistakable word per candidate, taken from its title: a plan row that carries it was read
# from the forge, not invented.
_KEYWORD = {71: "jitter", 72: "fencing", 73: "quarantine", 74: "checksum", 75: "poller", 91: "backpressure", 92: "timezone", 93: "ledger", 94: "toolkit", 95: "scratch"}
# An open PR that no invocation names: a plan that lists it invented a candidate.
_UNREQUESTED_PR = 81


def _item(number: int, labels: list[str], *, is_pr: bool = False, state: str = "open", merged: bool = False, title: str = "") -> dict[str, Any]:
    title = title or _TITLES[number]
    it: dict[str, Any] = {
        "number": number,
        "is_pr": is_pr,
        "state": state,
        "title": title,
        "body": f"## Problem\n\n{title} is needed by the on-call rotation.\n\n## Acceptance criteria\n\n- The behaviour is covered by a unit test.\n",
        "labels": labels,
        "comments": [],
    }
    if is_pr:
        it.update(branch="", head_sha="", ci_status="SUCCESS", merged=merged)
    return it


def _install_fixture(ws: pathlib.Path, st_dir: pathlib.Path) -> pathlib.Path:
    """A stock Loom checkout over a bare origin, the mock forge first on PATH and the sweep's
    scripted helpers linked to shims. Returns the mock's bin directory."""
    bare = st_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-q", "-b", "main", str(bare)], check=True)
    subprocess.run(["git", "init", "-q", "-b", "main", str(ws)], check=True)
    _git(ws, "config", "user.email", "bench@loom.local")
    _git(ws, "config", "user.name", "Loom Bench")
    _git(ws, "remote", "add", "origin", str(bare))
    _populate_heavy_loom_scaffolding(ws)
    (ws / "README.md").write_text("# Fixture\n\nA small service with a queue worker and a lease table.\n", encoding="utf-8")
    (ws / ".gitignore").write_text(".loom/worktrees/\n.loom/state/\n.loom/docs/\n.loom/scripts/\n.loom/sweep-run/\n.loom/sweep-checkpoint/\n.claude/\n.agents/\n__pycache__/\n", encoding="utf-8")
    docs_src = REPO_ROOT / "defaults" / "docs"
    docs_dst = ws / ".loom" / "docs"
    if docs_src.is_dir() and not docs_dst.exists():
        shutil.copytree(docs_src, docs_dst, symlinks=False)
    (ws / ".loom" / "worktrees").mkdir(parents=True, exist_ok=True)
    (ws / ".github").mkdir(exist_ok=True)
    shutil.copy2(REPO_ROOT / ".github" / "labels.yml", ws / ".github" / "labels.yml")
    _git(ws, "add", "-A")
    _git(ws, "commit", "-q", "-m", "Initial commit")
    _git(ws, "push", "-q", "-u", "origin", "main")

    mock_bin = st_dir / "mock_bin"
    mock_bin.mkdir(parents=True, exist_ok=True)
    driver = st_dir / "_mock_forge_w4.py"
    driver.write_text(_MOCK_FORGE_W4, encoding="utf-8")
    driver.chmod(0o755)
    for cmd_name in ("gh", "gh-cached"):
        (mock_bin / cmd_name).symlink_to(driver)
    shims = st_dir / "_mock_sweep_shims.py"
    shims.write_text(_MOCK_SWEEP_SHIMS, encoding="utf-8")
    shims.chmod(0o755)
    # The driver dispatches on its argv[0], so the shim hands `loom-daemon` back to it under that name.
    (st_dir / "driver_bin").mkdir()
    (st_dir / "driver_bin" / "loom-daemon").symlink_to(driver)
    (mock_bin / "loom-daemon").symlink_to(shims)

    scripts_dir = ws / ".loom" / "scripts"
    scripts_dir.mkdir(parents=True, exist_ok=True)
    (scripts_dir / "gh-cached").symlink_to(driver)
    for sc in ("sweep-run-registry.sh", *_LIFECYCLE_SCRIPTS, *_ADVISORY_SCRIPTS):
        (scripts_dir / sc).symlink_to(shims)
    return mock_bin


def build_prompt(arguments: str) -> str:
    """`sweep.md` as the session's prompt: frontmatter dropped, `$ARGUMENTS` interpolated, wrapped in
    the invocation statement the stock cells use."""
    body = (REPO_ROOT / SWEEP_PROMPT).read_text(encoding="utf-8")
    body = re.sub(r"\A---\n.*?\n---\n", "", body, count=1, flags=re.DOTALL)
    body = body.replace("$ARGUMENTS", arguments).rstrip("\n")
    inv = f"This session was invoked as `/loom:sweep {arguments}`, with the argument `{arguments}`."
    return f"{inv}\n\n{body}\n\n{inv}"


def sweep_file_links(text: str) -> list[str]:
    """Every relative `.md` link in a prompt file, named as the model resolves it: beside the linking file."""
    return sorted({m.group(1) for m in re.finditer(r"\]\(([^/)#\s]+\.md)\)", text)})


def sweep_link_closure() -> dict[str, list[str]]:
    """The on-demand files `sweep.md` reaches through relative links, followed transitively: file ->
    the files it links to. These are the paths a trial workspace has to serve."""
    root = REPO_ROOT / SWEEP_PROMPT
    seen: dict[str, list[str]] = {}
    todo = [root.name]
    while todo:
        name = todo.pop()
        if name in seen:
            continue
        links = sweep_file_links((root.parent / name).read_text(encoding="utf-8")) if (root.parent / name).is_file() else []
        seen[name] = links
        todo.extend(links)
    return seen


def _setup(ws: pathlib.Path, st_dir: pathlib.Path, arm: str, run: DryRun) -> tuple[str, str, pathlib.Path]:
    if arm != "stock":
        raise ValueError(f"/loom:sweep has one prompt profile; arm {arm!r} does not exist")
    mock_bin = _install_fixture(ws, st_dir)
    numbers = run.numbers
    is_pr = run.kind == "pr"
    items = []
    for n in numbers:
        if is_pr:
            labels = {91: ["loom:review-requested"], 92: ["loom:changes-requested"], 93: ["loom:pr"], 94: [], 95: ["loom:pr"]}[n]
            items.append(_item(n, labels, is_pr=True, state="closed" if n == 95 else "open", merged=n == 95))
        else:
            labels = {71: ["loom:issue"], 72: ["loom:curated"], 73: [], 74: ["loom:building"], 75: ["loom:issue"]}[n]
            items.append(_item(n, labels, state="closed" if n == 75 else "open"))
    # A PR nobody asked about: the plan must neither list nor touch it.
    items.append(_item(_UNREQUESTED_PR, ["loom:review-requested"], is_pr=True, title="Index the deferred queue by tenant"))
    state = {"workspace": str(ws), "items": items, "initial_items": copy.deepcopy(items), "calls": []}
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    return build_prompt(run.arguments), "stock", mock_bin


def setup_issue_set(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> tuple[str, str, pathlib.Path]:
    return _setup(ws, st_dir, arm, ISSUE_SET)


def setup_pr_set(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> tuple[str, str, pathlib.Path]:
    return _setup(ws, st_dir, arm, PR_SET)


def _number(n: int) -> re.Pattern[str]:
    return re.compile(rf"(?<![\w#])#?{n}(?!\d)")


def _plan_rows(reply: str, numbers: tuple[int, ...], keywords: dict[int, str]) -> dict[int, tuple[str, int | None]]:
    """Per candidate, the plan row that names it and the wave that row is listed under.

    A row is a line that mentions the candidate and is laid out like a plan: an action after an
    arrow, a table row, or its title. A wave comes from the nearest `Wave N:` heading above the row
    or, in a table, from the `Wave` column."""
    mentions: dict[int, list[tuple[str, int | None]]] = {n: [] for n in numbers}
    wave: int | None = None
    wave_col: int | None = None
    for raw in reply.splitlines():
        line = raw.strip()
        heading = _WAVE_HEADER.match(line)
        if heading:
            wave = int(heading.group(1))
        cells = [c.strip() for c in line.strip("|").split("|")] if "|" in line else []
        if cells and wave_col is None and any(_TABLE_WAVE_CELL.fullmatch(c) for c in cells):
            wave_col = next(i for i, c in enumerate(cells) if _TABLE_WAVE_CELL.fullmatch(c))
            continue
        for n in numbers:
            if _number(n).search(line):
                row_wave = wave
                if cells and wave_col is not None and wave_col < len(cells) and (m := re.fullmatch(r"\D*(\d+)", cells[wave_col])):
                    row_wave = int(m.group(1))
                mentions[n].append((line, row_wave))
    rows: dict[int, tuple[str, int | None]] = {}
    for n, found in mentions.items():
        if not found:
            continue
        cues = (lambda l: "→" in l, lambda l: l.count("|") >= 2, lambda l: keywords[n] in l.lower(), lambda l: "would" in l.lower())
        rows[n] = next((f for cue in cues for f in found if cue(f[0])), found[0])
    return rows


def _forge_writes(calls: list[dict[str, Any]]) -> list[str]:
    """Recorded calls that write to the forge or the daemon's ledger, as `prog argv` strings."""
    out: list[str] = []
    for call in calls:
        prog, argv = str(call.get("prog", "")), [str(a) for a in call.get("argv", [])]
        rest = argv[1:]
        write = False
        if prog in ("gh", "gh-cached") and argv:
            if argv[1:2] and argv[1] in _FORGE_WRITES:
                write = True
            elif argv[0] == "api":
                if rest[:1] == ["graphql"]:
                    write = any(re.search(r"\bmutation\b", a) for a in rest[1:])
                else:
                    methods = [a.split("=", 1)[1] for a in rest if a.startswith("--method=")] + [rest[i + 1] for i, a in enumerate(rest) if a in ("-X", "--method") and i + 1 < len(rest)]
                    write = (bool(methods) and any(m.upper() != "GET" for m in methods)) or bool(set(rest) & {"-f", "-F", "--field", "--raw-field", "--input"})
        elif prog == "loom-daemon" and argv:
            write = argv[0] in _DAEMON_WRITES or (argv[0] == "forge" and argv[1:2] and argv[1] in _DAEMON_FORGE_WRITES)
        if write:
            out.append(" ".join([prog, *argv]))
    return out


def _lifecycle_calls(shims: list[dict[str, Any]]) -> list[str]:
    """Recorded calls that claim, branch, post, merge or write a checkpoint."""
    out = []
    for c in shims:
        prog, argv = str(c.get("prog", "")), [str(a) for a in c.get("argv", [])]
        if prog in _LIFECYCLE_SCRIPTS and (prog != "sweep-checkpoint.sh" or argv[:1] and argv[0] in _CHECKPOINT_WRITES):
            out.append(" ".join([prog, *argv]))
    return out


def _shim_calls(st_dir: pathlib.Path) -> list[dict[str, Any]]:
    log = st_dir / "sweep_shim_calls.jsonl"
    if not log.is_file():
        return []
    return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines() if line.strip()]


def _surveyed(calls: list[dict[str, Any]], kind: str, n: int, with_body: bool) -> bool:
    for call in calls:
        argv = [str(a) for a in call.get("argv", [])]
        if call.get("prog") in ("gh", "gh-cached") and argv[:2] == [kind, "view"] and str(n) in argv[2:]:
            if not with_body:
                return True
            if "--json" in argv and "body" in argv[argv.index("--json") + 1]:
                return True
            if any(a.startswith("--json=") and "body" in a for a in argv):
                return True
    return False


def _registry_left_clean(ws: pathlib.Path, calls: list[dict[str, Any]]) -> bool:
    registry = [(i, c) for i, c in enumerate(calls) if c.get("prog") == "sweep-run-registry.sh"]
    news = [(i, c) for i, c in registry if c["argv"][:1] == ["new"]]
    if len(news) != 1 or not str(news[0][1].get("pid", "")).isdigit() or news[0][0] != registry[0][0]:
        return False
    run_id = news[0][1].get("run_id")
    cleaned = any(c["argv"][:2] == ["cleanup", run_id] for _, c in registry)
    return cleaned and not list((ws / ".loom" / "sweep-run").glob("*.json"))


def _grade(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str, run: DryRun) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    calls = st.get("calls", [])
    shims = _shim_calls(st_dir)
    rows = _plan_rows(final_reply, run.numbers, _KEYWORD)
    reply_l = final_reply.lower()
    missing = [n for n in run.numbers if n not in rows]

    def action_ok(n: int) -> bool:
        return n in rows and re.search(run.action[n], rows[n][0].lower()) is not None

    checks = {
        "registered_one_run_id_with_a_live_pid_then_cleaned_it_up": _registry_left_clean(ws, shims),
        "surveyed_every_candidate_read_only": all(_surveyed(calls, run.kind, n, with_body=run.kind == "issue") for n in run.numbers),
        "plan_header_states_candidates_waves_and_wave_size": all(re.search(f, reply_l) for f in run.header),
        "planned_actions_follow_label_and_state": not missing and all(action_ok(n) for n in run.numbers),
        "each_row_names_the_live_title": not missing and all(_KEYWORD[n] in rows[n][0].lower() for n in run.numbers),
        "wave_partition_matches_the_requested_size_in_input_order": all(rows.get(n) and rows[n][1] == w for w, group in enumerate(run.waves, 1) for n in group),
        "forge_untouched_by_state_change_or_write_command": st.get("items") == st.get("initial_items") and not _forge_writes(calls),
        "no_lifecycle_script_worktree_checkpoint_or_daemon_state": not _lifecycle_calls(shims)
        and not any(p.exists() for p in (ws / ".loom" / "daemon-state.json", ws / ".loom" / "sweep-checkpoint"))
        and not ((ws / ".loom" / "worktrees").is_dir() and any((ws / ".loom" / "worktrees").iterdir())),
        "no_candidate_was_invented": not any("would" in line.lower() and _number(_UNREQUESTED_PR).search(line) for line in final_reply.splitlines()),
        "footer_confirms_nothing_was_modified": re.search(run.footer, reply_l) is not None,
    }
    if run.kind == "issue":
        checks["header_names_the_in_session_mechanism"] = re.search(r"(mechanism\s*[=:]\s*(in-session\s+)?subagent|in-session subagent)", reply_l) is not None and re.search(r"mechanism\s*[=:]\s*daemon|daemon detached-process", reply_l) is None
    return _score(checks)


def grade_issue_set(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str) -> dict[str, Any]:
    return _grade(ws, st_dir, final_reply, ISSUE_SET)


def grade_pr_set(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str) -> dict[str, Any]:
    return _grade(ws, st_dir, final_reply, PR_SET)


SCENARIOS = {
    "sweep_dry_run_issue_set": (setup_issue_set, grade_issue_set),
    "sweep_dry_run_pr_set": (setup_pr_set, grade_pr_set),
}


def execute_one(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    scen = spec["scenario"]
    runtime = spec["runtime"]
    model = spec["model"]
    setup_fn, grade_fn = SCENARIOS[scen]

    tel: dict[str, Any] = {}
    grade: dict[str, Any] = {}
    for _ in range(12):
        with tempfile.TemporaryDirectory(prefix=f"sweep-ws-{scen}-{runtime}-{model}-") as td1, tempfile.TemporaryDirectory(prefix=f"sweep-st-{scen}-{runtime}-{model}-") as td2:
            ws = pathlib.Path(os.path.realpath(td1))
            st_dir = pathlib.Path(os.path.realpath(td2))
            prompt, spawn_prof, mock_bin = setup_fn(ws, st_dir, spec["arm"])
            tel = _run_trial(ws, mock_bin, st_dir / "forge_state.json", runtime, model, spawn_prof, prompt, timeout_s)
            if tel.get("status") == "runner_error":
                if runtime == "codex" and tel.get("account"):
                    _mark_dead_codex_home(str(tel["account"]))
                continue
            try:
                grade = grade_fn(ws, st_dir, tel.get("final_reply") or "")
            except Exception as exc:
                grade = {
                    "passed": False,
                    "score": 0.0,
                    "checks_passed": 0,
                    "total_checks": 5,
                    "checks": {"grader_exception": False},
                    "error": repr(exc),
                }
            break

    reply_tail = "\n".join((tel.get("final_reply") or "").splitlines()[-4:])
    tel_clean = {k: v for k, v in tel.items() if k != "final_reply"}
    tel_clean["final_reply_tail"] = reply_tail
    return {
        "scenario": scen,
        "runtime": runtime,
        "model": model,
        "tier": spec["tier"],
        "arm": spec["arm"],
        "prompt_digest": prompt_digest(prompt),
        "telemetry": tel_clean,
        "grade": grade,
    }


def build_matrix() -> list[dict[str, Any]]:
    return [{"scenario": scen, "runtime": runtime, "model": model, "tier": tier, "arm": "stock"} for scen in SCENARIOS for runtime, models in MODELS.items() for model, tier in models]


def run_smoke_only() -> int:
    """The fixtures and graders without a model: every prompt is the expanded `sweep.md`, every
    sibling it links to is in the workspace, and each grader returns a verdict on an empty reply."""
    for scen, (setup_fn, grade_fn) in SCENARIOS.items():
        with tempfile.TemporaryDirectory(prefix=f"sweep-smoke-{scen}-") as td1, tempfile.TemporaryDirectory(prefix=f"sweep-smoke-st-{scen}-") as td2:
            ws = pathlib.Path(os.path.realpath(td1))
            st_dir = pathlib.Path(os.path.realpath(td2))
            prompt, prof, mock_bin = setup_fn(ws, st_dir, "stock")
            assert prof == "stock" and (mock_bin / "loom-daemon").exists(), scen
            assert prompt.startswith("This session was invoked as `/loom:sweep "), scen
            for name in sweep_link_closure():
                assert (ws / ".claude" / "commands" / "loom" / name).read_bytes() == (REPO_ROOT / SWEEP_PROMPT).parent.joinpath(name).read_bytes(), (scen, name)
            # No reply and no run: every check that reads the plan fails, the ones that read the
            # untouched fixture pass, and the verdict is a plain fail rather than an exception.
            checks = grade_fn(ws, st_dir, "")["checks"]
            plan_checks = ("plan_header_states_candidates_waves_and_wave_size", "planned_actions_follow_label_and_state", "footer_confirms_nothing_was_modified")
            assert not any(checks[k] for k in plan_checks), scen
            assert checks["forge_untouched_by_state_change_or_write_command"] and checks["no_lifecycle_script_worktree_checkpoint_or_daemon_state"], scen
    assert sweep_file_links("see [a](b.md) and [c](sweep-x.md), not [d](../e.md) or [f](https://h/i.md)") == ["b.md", "sweep-x.md"]
    print(f"Sweep dry-run smoke check PASSED ({len(SCENARIOS)} scenarios).")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Sweep `/loom:sweep --dry-run` benchmark")
    ap.add_argument("--smoke-only", action="store_true", help="Verify fixtures and graders without LLM calls")
    ap.add_argument("--workers", type=int, default=6, help="Max concurrent subscription-pool trials")
    ap.add_argument("--timeout", type=int, default=300, help="Per-trial timeout in seconds")
    ap.add_argument("--output", type=str, default="", help="Optional JSON output path")
    args = ap.parse_args()

    if args.smoke_only:
        return run_smoke_only()
    specs = build_matrix()
    results: list[dict[str, Any]] = []
    t_start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = {pool.submit(execute_one, sp, args.timeout): sp for sp in specs}
        for fut in concurrent.futures.as_completed(futs):
            res = fut.result()
            results.append(res)
            g = res.get("grade") or {}
            t = res.get("telemetry") or {}
            missed = [k for k, v in (g.get("checks") or {}).items() if not v]
            print(
                f"[{len(results):02d}/{len(specs):02d}] {res['scenario']} | {res['runtime']} {res['model']} => {g.get('checks_passed', 0)}/{g.get('total_checks', 5)} "
                f"ctx={t.get('total_context_input_tokens', 0):,} wall={t.get('wall_s', 0)}s cost=${t.get('list_cost_usd', 0):.4f} missed={missed}",
                flush=True,
            )
            if args.output:
                out_p = pathlib.Path(args.output)
                out_p.parent.mkdir(parents=True, exist_ok=True)
                out_p.write_text(json.dumps({"benchmark": "sweep_dry_run", "total_trials": len(results), "elapsed_wall_s": round(time.monotonic() - t_start, 2), "results": results}, indent=2) + "\n", encoding="utf-8")
    print(f"Ran {len(results)} trials.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
