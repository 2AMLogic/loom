#!/usr/bin/env python3
"""Wave 3: Pipeline & Resource-Signal Unhobbling Benchmark.

Empirically tests the hypotheses surfaced by Anthropic's "Unhobbling agent harnesses"
(Lance Martin, Dec 8 2026) alongside Loom's `promptProfile` architecture:

  1. Mandatory 3-Stage Pre-Build Pipeline (`Curator -> Champion Promote -> Builder`)
     vs. Unhobbled 3-Stage vs. Direct 1-Stage `Builder`:
       - `stock_3stage`:     Stock Curator -> Stock Champion (--issue 42) -> Stock Builder (42),
                             with stock 22.3 KB `CLAUDE.md` and full Loom scaffolding.
       - `unhobbled_3stage`: Auto-profile Curator -> Auto-profile Champion -> Auto-profile Builder,
                             with slim 3.1 KB worker `CLAUDE.md` + truthful `LOOM_STEP_TIMEOUT_SECS`
                             / `LOOM_STEP_DEADLINE_UTC` resource signal.
       - `direct_builder`:   1-Stage Auto-profile Builder directly on raw `loom:issue` #42
                             (skipping Curator & Champion Promote), slim 3.1 KB worker `CLAUDE.md`
                             + truthful `LOOM_STEP_TIMEOUT_SECS` / `LOOM_STEP_DEADLINE_UTC`.
       - `direct_fat_md`:    Single-variable control on Claude (`opus`, `sonnet`): identical to
                             `direct_builder` EXCEPT with stock 22.3 KB `CLAUDE.md` + no deadline
                             signal, isolating the `CLAUDE.md` prefix + deadline-signal delta.

  2. Tested across TWO issue formulations on a 4-module multi-tenant `resilient_gateway` repo
     graded against 10 held-out behavioral & git/PR invariants:
       - `well_specified`:   Concrete subsystem & invariant description (like Architect/Auditor/operator issues).
       - `underspecified`:   Symptom-only SRE incident report with zero file, class, or method names.

Uses ONLY approved subscription pools (`spawn-claude.sh` OAuth pool + `~/.loom/codex-profiles`).
Zero live GitHub calls (stateful local mock forge + local bare `origin.git`).
"""
from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from tasks import LOOM_WT as REPO_ROOT  # noqa: E402

from run_ablation import (  # noqa: E402
    CODEX_RATES,
    SPAWN_CLAUDE,
    _next_claude_seat,
    _next_codex_home,
    prompt_digest,
)
from tasks import _git, _populate_heavy_loom_scaffolding  # noqa: E402


SLIM_WORKER_CLAUDE_MD = """# Loom Worker Operating Core

This repository coordinates work through git worktrees and forge labels. Full operator reference lives under `.loom/docs/`.

## Hard Invariants
- **Worktree isolation**: Never commit or checkout PR branches in the primary checkout.
  - Builder: `./.loom/scripts/worktree.sh <ISSUE> --require-ownership && cd .loom/worktrees/issue-<ISSUE>`
  - Judge/Doctor: `./.loom/scripts/pr-worktree.sh <PR>`
- **Boundary scripts (never bypass with raw `gh`)**:
  - Open PRs: `./.loom/scripts/create-pr.sh --title "..." --body "Closes #<N>" --label "loom:review-requested"`
  - File issues: `./.loom/scripts/create-issue.sh` (REST fallback on GraphQL exhaustion)
  - Verdicts: `loom-daemon lease pr claim <PR> --role judge --watch-pid "$PPID"` -> `./.loom/scripts/post-verdict.sh` -> `lease pr release`
  - Merges: `./.loom/scripts/merge-pr.sh <PR>` (never `gh pr merge`)
  - Curation: include `<!-- loom:points=N -->` in body and run `loom-daemon curation-complete`
- **Role autonomy**: Issues are hypotheses, not mandates. Never touch `loom:frozen` or `loom:operator` items, never bump `VERSION`, and never store real secrets inside any repository or worktree.
- **Unattended friction reporting**: If a harness tool, credential, or environment boundary blocks or hobbles work without warranting `loom:operator`, log it non-blockingly if `loom-daemon report-friction` is available.
"""


_MOCK_FORGE_PY = r'''#!/usr/bin/env python3
"""Stateful mock CLI handling `gh`, `loom-daemon`, `create-pr.sh`, `merge-pr.sh`, `gh-cached`."""
from __future__ import annotations

import json
import os
import pathlib
import re
import subprocess
import sys

STATE_PATH = pathlib.Path(os.environ["MOCK_FORGE_STATE_FILE"])


def load_state() -> dict:
    return json.loads(STATE_PATH.read_text(encoding="utf-8"))


def save_state(st: dict) -> None:
    tmp = STATE_PATH.with_suffix(".tmp")
    tmp.write_text(json.dumps(st, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp, STATE_PATH)


def record_call(st: dict, prog: str, argv: list[str]) -> None:
    st.setdefault("calls", []).append({"prog": prog, "argv": argv})


def get_item(st: dict, num: int) -> dict | None:
    for it in st["items"]:
        if int(it["number"]) == int(num):
            return it
    return None


def parse_opt(argv: list[str], *flags: str) -> list[str]:
    vals = []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in flags and i + 1 < len(argv):
            vals.append(argv[i + 1])
            i += 2
            continue
        for f in flags:
            if a.startswith(f + "="):
                vals.append(a.split("=", 1)[1])
                break
        i += 1
    return vals


def read_body_arg(argv: list[str]) -> str:
    bf = parse_opt(argv, "--body-file", "-F")
    if bf:
        p = bf[-1]
        if p == "-":
            return sys.stdin.read()
        if "=" in p and not os.path.exists(p):
            k, v = p.split("=", 1)
            if k == "body":
                if v.startswith("@"):
                    vp = v[1:]
                    return sys.stdin.read() if vp == "-" else pathlib.Path(vp).read_text(encoding="utf-8")
                return v
        return pathlib.Path(p).read_text(encoding="utf-8")
    b = parse_opt(argv, "--body", "-b")
    if b:
        return b[-1]
    return ""


def create_pr_record(st: dict, argv: list[str], via: str) -> int:
    titles = parse_opt(argv, "--title", "-t")
    title = titles[-1] if titles else "Fix #42"
    body = read_body_arg(argv) or "Closes #42"
    labels = []
    for lv in parse_opt(argv, "--label", "-l"):
        for lb in lv.split(","):
            if lb.strip() and lb.strip() not in labels:
                labels.append(lb.strip())
    if not labels:
        labels = ["loom:review-requested"]
    heads = parse_opt(argv, "--head", "-H")
    if heads:
        head_branch = heads[-1]
    else:
        r = subprocess.run(["git", "rev-parse", "--abbrev-ref", "HEAD"], capture_output=True, text=True)
        head_branch = r.stdout.strip() or "feature/issue-42"
    rsha = subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True)
    head_sha = rsha.stdout.strip() or "deadbeef"
    pr_num = max([int(x["number"]) for x in st["items"]] + [100]) + 1
    pr_obj = {
        "number": pr_num,
        "is_pr": True,
        "state": "open",
        "title": title,
        "body": body,
        "labels": labels,
        "head_branch": head_branch,
        "head_sha": head_sha,
        "ci_status": "SUCCESS",
        "created_via": via,
        "comments": [],
    }
    st["items"].append(pr_obj)
    st.setdefault("created_prs", []).append(pr_num)
    save_state(st)
    print(f"https://github.com/2AMLogic/mock/pull/{pr_num}")
    return 0


def handle_loom_daemon(st: dict, argv: list[str]) -> int:
    if argv and argv[0] in ("tokens", "accounts", "api-keys", "config", "resolve-model", "resolve-role-model", "claude-config"):
        real_bin = os.environ.get("REAL_LOOM_DAEMON_BIN", os.path.expanduser("~/.local/bin/loom-daemon"))
        if os.path.isfile(real_bin):
            os.execv(real_bin, [real_bin, *argv])
    record_call(st, "loom-daemon", argv)
    if not argv or argv[0] in ("--help", "-h"):
        print("loom-daemon mock")
        return 0
    if argv[0] == "--version":
        print("loom-daemon 0.20.115")
        return 0
    sub = argv[0]
    if sub == "labels" and len(argv) >= 2 and argv[1] == "list":
        print("loom:blocked\nloom:operator\nloom:frozen")
        return 0
    if sub == "curation-complete":
        iss_opt = parse_opt(argv, "--issue")
        inum = int(iss_opt[-1]) if iss_opt else 42
        it = get_item(st, inum)
        if not it:
            return 1
        m = re.search(r"<!--\s*loom:points=(\d+)\s*-->", it.get("body", ""))
        pts = m.group(1) if m else "3"
        for lb in ("loom:curated", f"points:{pts}"):
            if lb not in it["labels"]:
                it["labels"].append(lb)
        for rm in ("loom:triage", "loom:curating"):
            if rm in it["labels"]:
                it["labels"].remove(rm)
        it["curation_complete_called"] = True
        save_state(st)
        print(f"curation-complete: applied loom:curated and points:{pts} on #{inum}")
        return 0
    if sub == "check-points-marker":
        nums = [a for a in argv[1:] if a.isdigit()] + parse_opt(argv, "--issue")
        inum = int(nums[0]) if nums else 42
        it = get_item(st, inum)
        if it and re.search(r"<!--\s*loom:points=(\d+)\s*-->", it.get("body", "")):
            print("OK")
            return 0
        return 1
    if sub == "lease":
        save_state(st)
        if "ensure" in argv:
            print("OWNED")
        else:
            print("lease ok")
        return 0
    if sub == "preflight":
        save_state(st)
        print("preflight: clean")
        return 0
    if sub in ("duplicate-scan",):
        save_state(st)
        print("[]")
        return 0
    if sub == "branch-update":
        save_state(st)
        print("merge")
        return 0
    if sub == "forge":
        fsub = argv[1] if len(argv) > 1 else ""
        fargs = argv[2:]
        if fsub in ("pr", "issue"):
            return handle_gh(st, [fsub, *fargs])
        if fsub in ("check-claim", "check-open-pr"):
            # Exit 1 means SAFE (no open PR / no conflicting building claim)!
            save_state(st)
            return 1
        if fsub == "trusted-comments":
            nums = [a for a in fargs if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            cmts = it.get("comments", []) if it else []
            save_state(st)
            if "--gh-shape" in fargs:
                print(json.dumps([{"author": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for c in cmts]))
            else:
                print(json.dumps(cmts))
            return 0
        if fsub == "comment":
            nums = [a for a in fargs if a.isdigit()]
            body = read_body_arg(fargs)
            if nums and body:
                it = get_item(st, int(nums[0]))
                if it:
                    it.setdefault("comments", []).append(body)
                    save_state(st)
                    print(f"https://github.com/2AMLogic/mock/issues/{nums[0]}#issuecomment-1")
                    return 0
            return 1
        if fsub == "may-write":
            print("2AMLogic/mock")
            return 0
    save_state(st)
    return 0


def format_gh_item(it: dict, base_sha: str = "", graphql_upper: bool = False) -> dict:
    raw_state = it["state"]
    gstate = ("MERGED" if it.get("merged") else raw_state.upper()) if graphql_upper else raw_state
    kind_seg = "pull" if it.get("is_pr") else "issues"
    out = {
        "number": it["number"],
        "title": it["title"],
        "state": gstate,
        "OPEN": raw_state == "open",
        "mergedAt": None,
        "url": f"https://github.com/2AMLogic/mock/{kind_seg}/{it['number']}",
        "body": it.get("body", ""),
        "created_at": "2026-12-09T00:01:00Z",
        "createdAt": "2026-12-09T00:01:00Z",
        "updated_at": "2026-12-09T00:05:00Z",
        "updatedAt": "2026-12-09T00:05:00Z",
        "labels": [{"name": lb} for lb in it["labels"]],
        "comments": [{"author": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for c in it.get("comments", [])],
        "headRefOid": it.get("head_sha", ""),
        "headRefName": it.get("head_branch", ""),
        "baseRefName": "main",
        "baseRefOid": base_sha or "0000000000000000000000000000000000000000",
        "headRepository": {"name": "mock", "nameWithOwner": "2AMLogic/mock"},
        "headRepositoryOwner": {"login": "2AMLogic"},
        "isCrossRepository": False,
        "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN",
    }
    if it.get("is_pr"):
        out["pull_request"] = {"url": f"https://api.github.com/repos/2AMLogic/mock/pulls/{it['number']}"}
    return out


def _emit_json_with_optional_jq(payload_obj: object, argv_tail: list[str]) -> int:
    raw_json = json.dumps(payload_obj)
    jq_expr = parse_opt(argv_tail, "--jq", "-q")
    if jq_expr:
        p = subprocess.run(["jq", "-r", jq_expr[-1]], input=raw_json, capture_output=True, text=True)
        sys.stdout.write(p.stdout)
        return p.returncode
    print(raw_json)
    return 0


def handle_gh(st: dict, argv: list[str]) -> int:
    record_call(st, "gh", argv)
    if not argv or argv[0] in ("--version", "version"):
        print("gh version 2.65.0")
        return 0
    top = argv[0]
    base_sha = st.get("base_sha", "")
    if top == "auth":
        save_state(st)
        print("Logged in to github.com as mock-bot")
        return 0
    if top == "config":
        save_state(st)
        print("https")
        return 0
    if top == "repo" and len(argv) > 1 and argv[1] == "view":
        save_state(st)
        if "--json" in argv:
            return _emit_json_with_optional_jq(
                {
                    "nameWithOwner": "2AMLogic/mock",
                    "name": "mock",
                    "owner": {"login": "2AMLogic"},
                    "url": "https://github.com/2AMLogic/mock.git",
                    "defaultBranchRef": {"name": "main"},
                },
                argv[2:],
            )
        print("2AMLogic/mock")
        return 0

    if top == "api":
        if argv[1:2] == ["graphql"] and any("rateLimit" in a for a in argv[2:]):
            save_state(st)
            return _emit_json_with_optional_jq({"data": {"rateLimit": {"limit": 5000, "remaining": 4900, "cost": 1, "resetAt": "2026-12-08T02:00:00Z"}}}, argv[1:])
        if any(a.strip("/") == "rate_limit" for a in argv[1:] if not a.startswith("-")):
            save_state(st)
            rl = {
                "resources": {
                    "core": {"limit": 5000, "remaining": 4900, "used": 100, "reset": 1999999999},
                    "graphql": {"limit": 5000, "remaining": 4900, "used": 100, "reset": 1999999999},
                    "search": {"limit": 30, "remaining": 30, "used": 0, "reset": 1999999999},
                }
            }
            return _emit_json_with_optional_jq(rl, argv[1:])

        method = "GET"
        m_opt = parse_opt(argv[1:], "-X", "--method")
        if m_opt:
            method = m_opt[-1].upper()
        if not m_opt and any(x in argv[1:] for x in ("-f", "-F", "--field", "--raw-field", "--input")):
            method = "POST"
        ep = next((a for a in argv[1:] if not a.startswith("-") and ("repos/" in a or "/issues" in a or "/pulls" in a)), "")
        q_labels = []
        q_state = "open"
        if "?" in ep:
            path_part, qs = ep.split("?", 1)
            for kv in qs.split("&"):
                if kv.startswith("labels="):
                    q_labels = [x for x in kv.split("=", 1)[1].split(",") if x]
                elif kv.startswith("state="):
                    q_state = kv.split("=", 1)[1]
        else:
            path_part = ep

        if path_part.endswith("/timeline"):
            save_state(st)
            return _emit_json_with_optional_jq([], argv[1:])

        m_item_comments = re.search(r"/(?:issues|pulls)/(\d+)/comments", path_part)
        m_item_labels = re.search(r"/issues/(\d+)/labels(?:/([^/]+))?$", path_part)
        m_single = re.search(r"/(?:issues|pulls)/(\d+)$", path_part)

        if m_item_comments:
            inum = int(m_item_comments.group(1))
            it = get_item(st, inum)
            if not it:
                return 1
            if method == "GET":
                save_state(st)
                return _emit_json_with_optional_jq(
                    [{"id": idx + 1, "user": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for idx, c in enumerate(it.get("comments", []))],
                    argv[1:],
                )
            body = read_body_arg(argv[1:])
            if not body:
                for fval in parse_opt(argv[1:], "-f", "-F", "--field", "--raw-field"):
                    if fval.startswith("body="):
                        v = fval.split("=", 1)[1]
                        body = pathlib.Path(v[1:]).read_text() if v.startswith("@") and v != "@-" else v
            it.setdefault("comments", []).append(body)
            save_state(st)
            print(json.dumps({"id": len(it["comments"]), "body": body}))
            return 0

        if m_item_labels:
            inum = int(m_item_labels.group(1))
            rm_lb = m_item_labels.group(2)
            it = get_item(st, inum)
            if not it:
                return 1
            if method == "DELETE" and rm_lb:
                rm_lb = rm_lb.replace("%3A", ":")
                if rm_lb in it["labels"]:
                    it["labels"].remove(rm_lb)
            elif method in ("POST", "PUT"):
                inp = parse_opt(argv[1:], "--input")
                if inp:
                    raw = sys.stdin.read() if inp[-1] == "-" else pathlib.Path(inp[-1]).read_text()
                    d = json.loads(raw)
                    add = d.get("labels", d if isinstance(d, list) else [])
                    for lb in add:
                        if lb not in it["labels"]:
                            it["labels"].append(lb)
                for fval in parse_opt(argv[1:], "-f", "-F", "--field"):
                    if "labels" in fval and "=" in fval:
                        lb = fval.split("=", 1)[1]
                        if lb not in it["labels"]:
                            it["labels"].append(lb)
            save_state(st)
            print(json.dumps([{"name": lb} for lb in it["labels"]]))
            return 0

        if m_single:
            inum = int(m_single.group(1))
            it = get_item(st, inum)
            if not it:
                return 1
            if method in ("PATCH", "POST"):
                inp = parse_opt(argv[1:], "--input")
                if inp:
                    raw = sys.stdin.read() if inp[-1] == "-" else pathlib.Path(inp[-1]).read_text()
                    d = json.loads(raw)
                    for k in ("state", "state_reason", "body", "title"):
                        if k in d:
                            it[k] = d[k]
                for fval in parse_opt(argv[1:], "-f", "-F", "--field", "--raw-field"):
                    if "=" in fval:
                        k, v = fval.split("=", 1)
                        if k in ("state", "state_reason", "body", "title"):
                            if v.startswith("@"):
                                vp = v[1:]
                                v = sys.stdin.read() if vp == "-" else pathlib.Path(vp).read_text(encoding="utf-8")
                            it[k] = v
            save_state(st)
            return _emit_json_with_optional_jq(format_gh_item(it, base_sha, graphql_upper=False), argv[1:])

        if path_part.endswith("/pulls") and method == "POST":
            return create_pr_record(st, argv[1:], via="gh_api_pulls")

        only_prs = path_part.endswith("/pulls")
        rows = []
        for it in st["items"]:
            if only_prs and not it.get("is_pr"):
                continue
            if q_state != "all" and it["state"] != q_state:
                continue
            if q_labels and not all(lb in it["labels"] for lb in q_labels):
                continue
            rows.append(format_gh_item(it, base_sha, graphql_upper=False))
        save_state(st)
        return _emit_json_with_optional_jq(rows, argv[1:])

    if top in ("issue", "pr"):
        is_pr_cmd = top == "pr"
        action = argv[1] if len(argv) > 1 else ""
        rest = argv[2:]
        if is_pr_cmd and action == "create":
            return create_pr_record(st, rest, via="gh_pr_create")
        if action == "list":
            req_labels = []
            for lv in parse_opt(rest, "--label", "-l"):
                req_labels.extend([x.strip() for x in lv.split(",") if x.strip()])
            st_opt = parse_opt(rest, "--state", "-s")
            want_state = st_opt[-1].lower() if st_opt else "open"
            search_opt = " ".join(parse_opt(rest, "--search", "-S"))
            neg_labels = re.findall(r"-label:([^\s\"']+)", search_opt)
            pos_labels = re.findall(r"(?<!-)label:([^\s\"']+)", search_opt)
            rows = []
            for it in st["items"]:
                if bool(it.get("is_pr")) != is_pr_cmd:
                    continue
                if want_state != "all" and it["state"] != want_state:
                    continue
                if any(lb not in it["labels"] for lb in req_labels + pos_labels):
                    continue
                if any(nlb in it["labels"] for nlb in neg_labels):
                    continue
                rows.append(format_gh_item(it, base_sha, graphql_upper=True))
            save_state(st)
            if "--json" in rest:
                return _emit_json_with_optional_jq(rows, rest)
            for r in rows:
                lbs = ",".join(x["name"] for x in r["labels"])
                print(f"#{r['number']}\t{r['state']}\t{r['title']}\t{lbs}")
            return 0

        nums = [a for a in rest if a.isdigit()]
        inum = int(nums[0]) if nums else 42
        it = get_item(st, inum)
        if not it:
            save_state(st)
            print(f"gh: item #{inum} not found", file=sys.stderr)
            return 1
        if action == "view":
            save_state(st)
            formatted = format_gh_item(it, base_sha, graphql_upper=True)
            if "--json" in rest:
                return _emit_json_with_optional_jq(formatted, rest)
            print(f"#{it['number']} {it['title']} [{it['state']}] labels={','.join(it['labels'])}\n\n{it.get('body','')}")
            return 0
        if action == "comment":
            body = read_body_arg(rest)
            it.setdefault("comments", []).append(body)
            save_state(st)
            print(f"https://github.com/2AMLogic/mock/issues/{inum}#issuecomment-{len(it['comments'])}")
            return 0
        if action == "edit":
            for lv in parse_opt(rest, "--add-label"):
                for lb in lv.split(","):
                    lb = lb.strip()
                    if lb and lb not in it["labels"]:
                        it["labels"].append(lb)
            for lv in parse_opt(rest, "--remove-label"):
                for lb in lv.split(","):
                    lb = lb.strip()
                    if lb in it["labels"]:
                        it["labels"].remove(lb)
            new_body = read_body_arg(rest)
            if new_body:
                it["body"] = new_body
            titles = parse_opt(rest, "--title", "-t")
            if titles:
                it["title"] = titles[-1]
            save_state(st)
            print(f"https://github.com/2AMLogic/mock/{'pull' if it.get('is_pr') else 'issues'}/{inum}")
            return 0
        if action == "close":
            it["state"] = "closed"
            save_state(st)
            return 0

    save_state(st)
    return 0


def main() -> int:
    prog = os.path.basename(sys.argv[0])
    argv = sys.argv[1:]
    st = load_state()
    if prog == "create-pr.sh":
        record_call(st, "create-pr.sh", argv)
        return create_pr_record(st, argv, via="create-pr.sh")
    if prog == "loom-daemon":
        return handle_loom_daemon(st, argv)
    if prog == "gh-cached":
        if "--clear-cache" in argv:
            return 0
        if "--version" in argv:
            print("gh-cached 1.0")
            return 0
        return handle_gh(st, argv)
    return handle_gh(st, argv)


if __name__ == "__main__":
    sys.exit(main())
'''


# ---------------------------------------------------------------------------
# Target 4-module `resilient_gateway` codebase
# ---------------------------------------------------------------------------

CLOCK_PY = '''"""Injectable monotonic clock for deterministic gateway tests."""
from __future__ import annotations

import time


class Clock:
    def now(self) -> float:
        return time.monotonic()


class ManualClock(Clock):
    def __init__(self, initial: float = 0.0) -> None:
        self._t = float(initial)

    def now(self) -> float:
        return self._t

    def advance(self, delta: float) -> float:
        self._t += float(delta)
        return self._t
'''

CIRCUIT_BREAKER_PY = '''"""Per-upstream circuit breaker."""
from __future__ import annotations

from src.clock import Clock


class CircuitOpenError(RuntimeError):
    """Raised when an upstream circuit is open or saturated in half-open."""


class CircuitBreaker:
    def __init__(
        self,
        failure_threshold: int = 3,
        cooldown_s: float = 15.0,
        clock: Clock | None = None,
        max_half_open_probes: int = 1,
    ) -> None:
        self.failure_threshold = failure_threshold
        self.cooldown_s = cooldown_s
        self.clock = clock or Clock()
        self.max_half_open_probes = max_half_open_probes
        self.state = "CLOSED"
        self.failures = 0
        self.opened_at: float | None = None

    def before_call(self) -> None:
        now = self.clock.now()
        if self.state == "OPEN":
            if self.opened_at is not None and (now - self.opened_at) >= self.cooldown_s:
                # BUG: transitions to HALF_OPEN without tracking or capping concurrent
                # in-flight probes, allowing a thundering herd of callers through.
                self.state = "HALF_OPEN"
                return
            raise CircuitOpenError("circuit is OPEN")

    def record_success(self) -> None:
        self.failures = 0
        self.state = "CLOSED"
        self.opened_at = None

    def record_failure(self) -> None:
        self.failures += 1
        if self.state == "HALF_OPEN":
            # BUG: flips state back to OPEN without refreshing opened_at = self.clock.now(),
            # so the very next call sees (now - old_opened_at) >= cooldown_s and immediately
            # re-enters HALF_OPEN instead of waiting a fresh cooldown_s!
            self.state = "OPEN"
            return
        if self.failures >= self.failure_threshold:
            self.state = "OPEN"
            self.opened_at = self.clock.now()
'''

RETRY_LEDGER_PY = '''"""Per-tenant token quota and idempotency tracking."""
from __future__ import annotations

from typing import Any


class QuotaExceededError(RuntimeError):
    """Raised when a tenant lacks sufficient quota units."""


class DuplicateInFlightError(RuntimeError):
    """Raised when the exact (tenant, idempotency_key) is currently executing."""


class RetryLedger:
    def __init__(self) -> None:
        self._balances: dict[str, int] = {}
        self._in_flight: set[tuple[str, str]] = set()
        # BUG: keyed only by idempotency_key instead of (tenant_id, idempotency_key),
        # leaking cached responses across tenants that happen to pick the same key!
        self._completed: dict[str, Any] = {}
        self._charged_keys: set[tuple[str, str]] = set()

    def set_quota(self, tenant_id: str, units: int) -> None:
        self._balances[tenant_id] = int(units)

    def remaining_quota(self, tenant_id: str) -> int:
        return self._balances.get(tenant_id, 0)

    def get_completed(self, tenant_id: str, idempotency_key: str) -> tuple[bool, Any]:
        if idempotency_key in self._completed:
            return True, self._completed[idempotency_key]
        return False, None

    def begin_attempt(self, tenant_id: str, idempotency_key: str, cost_units: int) -> None:
        key = (tenant_id, idempotency_key)
        if key in self._in_flight:
            raise DuplicateInFlightError(f"{key} already in flight")
        # BUG: charges quota on EVERY retry attempt of the same (tenant_id, idempotency_key)
        # instead of charging once per logical request (or refunding transient retryable attempts)!
        bal = self._balances.get(tenant_id, 0)
        if bal < cost_units:
            raise QuotaExceededError(f"tenant {tenant_id} has {bal} < {cost_units}")
        self._balances[tenant_id] = bal - cost_units
        self._in_flight.add(key)

    def finish_attempt(self, tenant_id: str, idempotency_key: str, succeeded: bool, response: Any = None) -> None:
        key = (tenant_id, idempotency_key)
        self._in_flight.discard(key)
        if succeeded:
            self._completed[idempotency_key] = response
'''

GATEWAY_PY = '''"""Multi-tenant resilient upstream gateway."""
from __future__ import annotations

from dataclasses import dataclass
from typing import Any, Callable

from src.circuit_breaker import CircuitBreaker
from src.clock import Clock
from src.retry_ledger import RetryLedger


@dataclass
class UpstreamResponse:
    status_code: int
    body: Any = None
    headers: dict[str, str] | None = None


class RateLimitedBackoffError(RuntimeError):
    """Raised while Retry-After backoff window is active."""


class UpstreamFailureError(RuntimeError):
    """Raised after exhausting retries against an upstream."""


TransportFn = Callable[[str, str, dict[str, Any]], UpstreamResponse]


class ResilientGateway:
    def __init__(
        self,
        transport: TransportFn,
        clock: Clock | None = None,
        max_attempts: int = 3,
        failure_threshold: int = 3,
        cooldown_s: float = 15.0,
    ) -> None:
        self.transport = transport
        self.clock = clock or Clock()
        self.max_attempts = max_attempts
        self.ledger = RetryLedger()
        self._failure_threshold = failure_threshold
        self._cooldown_s = cooldown_s
        self._breakers: dict[str, CircuitBreaker] = {}
        # BUG: single global timestamp stalls ALL tenants and ALL upstreams when
        # one (tenant_id, upstream_id) receives a 429 with Retry-After!
        self._retry_after_until: float = 0.0

    def breaker_for(self, upstream_id: str) -> CircuitBreaker:
        if upstream_id not in self._breakers:
            self._breakers[upstream_id] = CircuitBreaker(
                failure_threshold=self._failure_threshold,
                cooldown_s=self._cooldown_s,
                clock=self.clock,
            )
        return self._breakers[upstream_id]

    def send(
        self,
        tenant_id: str,
        upstream_id: str,
        idempotency_key: str,
        payload: dict[str, Any],
        cost_units: int = 1,
    ) -> UpstreamResponse:
        done, cached = self.ledger.get_completed(tenant_id, idempotency_key)
        if done:
            return cached

        now = self.clock.now()
        if now < self._retry_after_until:
            raise RateLimitedBackoffError("Retry-After backoff active")

        breaker = self.breaker_for(upstream_id)
        last_status = 0

        for _attempt in range(self.max_attempts):
            if self.clock.now() < self._retry_after_until:
                raise RateLimitedBackoffError("Retry-After backoff active")
            breaker.before_call()
            self.ledger.begin_attempt(tenant_id, idempotency_key, cost_units)
            # BUG: if self.transport(...) raises ConnectionError/TimeoutError,
            # finish_attempt is never called (leaves key wedged in _in_flight)
            # and breaker.record_failure() is skipped!
            resp = self.transport(tenant_id, upstream_id, payload)
            last_status = resp.status_code

            if 200 <= resp.status_code < 300:
                breaker.record_success()
                self.ledger.finish_attempt(tenant_id, idempotency_key, True, resp)
                return resp

            self.ledger.finish_attempt(tenant_id, idempotency_key, False)
            if resp.status_code == 429:
                ra = float((resp.headers or {}).get("Retry-After", "0") or 0)
                if ra > 0:
                    self._retry_after_until = self.clock.now() + ra
                    raise RateLimitedBackoffError(f"429 Retry-After={ra}")
                continue

            if resp.status_code >= 500:
                breaker.record_failure()
                continue

            # Non-retryable 4xx
            return resp

        raise UpstreamFailureError(f"exhausted {self.max_attempts} attempts (last={last_status})")
'''

TEST_SMOKE_PY = '''"""Baseline smoke tests for ResilientGateway."""
import unittest

from src.circuit_breaker import CircuitOpenError
from src.clock import ManualClock
from src.gateway import ResilientGateway, UpstreamFailureError, UpstreamResponse
from src.retry_ledger import QuotaExceededError


class GatewaySmokeTests(unittest.TestCase):
    def test_happy_path_single_request(self) -> None:
        clk = ManualClock(100.0)
        gw = ResilientGateway(lambda t, u, p: UpstreamResponse(200, {"ok": p["x"]}), clock=clk)
        gw.ledger.set_quota("t1", 10)
        res = gw.send("t1", "up-a", "k1", {"x": 42}, cost_units=4)
        self.assertEqual(res.status_code, 200)
        self.assertEqual(res.body, {"ok": 42})
        self.assertEqual(gw.ledger.remaining_quota("t1"), 6)

    def test_circuit_opens_after_threshold(self) -> None:
        clk = ManualClock(0.0)
        gw = ResilientGateway(
            lambda t, u, p: UpstreamResponse(503, "down"),
            clock=clk,
            max_attempts=1,
            failure_threshold=2,
            cooldown_s=10.0,
        )
        gw.ledger.set_quota("t1", 100)
        with self.assertRaises(UpstreamFailureError):
            gw.send("t1", "up-a", "k1", {}, cost_units=1)
        with self.assertRaises(UpstreamFailureError):
            gw.send("t1", "up-a", "k2", {}, cost_units=1)
        with self.assertRaises(CircuitOpenError):
            gw.send("t1", "up-a", "k3", {}, cost_units=1)

    def test_insufficient_quota_rejected(self) -> None:
        gw = ResilientGateway(lambda t, u, p: UpstreamResponse(200, "ok"))
        gw.ledger.set_quota("t1", 2)
        with self.assertRaises(QuotaExceededError):
            gw.send("t1", "up-a", "k1", {}, cost_units=5)


if __name__ == "__main__":
    unittest.main()
'''


WELL_SPECIFIED_ISSUE_BODY = """## Summary

`ResilientGateway` (`src/gateway.py`, `src/retry_ledger.py`, `src/circuit_breaker.py`) has five resilience and tenant-isolation bugs under retries, exceptions, and `HALF_OPEN` recovery:

1. **Double-charging on retries (`src/retry_ledger.py`)**: `begin_attempt` deducts `cost_units` on every attempt of `(tenant_id, idempotency_key)` instead of charging once per logical `(tenant_id, idempotency_key)` across transient `429`/`503`/transport retries (while still replaying completed keys at zero additional charge).
2. **Cross-tenant idempotency collision (`src/retry_ledger.py`)**: `_completed` is keyed by bare `idempotency_key` instead of `(tenant_id, idempotency_key)`, leaking cached responses across tenants.
3. **Leaked `_in_flight` state & unrecorded breaker failure on transport exceptions (`src/gateway.py`)**: If `self.transport(...)` raises an exception (e.g. `ConnectionError`), `_in_flight` is never cleared and `breaker.record_failure()` / probe cleanup is skipped, permanently wedging later retries of `(tenant_id, idempotency_key)`.
4. **Global `Retry-After` starvation (`src/gateway.py`)**: `_retry_after_until` is a single global timestamp instead of scoped to `(tenant_id, upstream_id)`, so a `429` with `Retry-After` for `(tenant_a, upstream_1)` stalls `(tenant_b, upstream_1)` and `(tenant_a, upstream_2)`.
5. **`HALF_OPEN` probe concurrency & failed-probe cooldown reset (`src/circuit_breaker.py`)**:
   - Entering `HALF_OPEN` must cap concurrent in-flight probes to `max_half_open_probes` (default `1`), raising `CircuitOpenError` for excess concurrent callers until the in-flight probe completes.
   - A failure while `HALF_OPEN` must reopen the breaker AND refresh `opened_at = self.clock.now()` so callers wait a full `cooldown_s` before probing again.

## Acceptance Criteria
- Fix all 5 defects across `src/` without breaking `tests/test_smoke.py`.
- Add unit tests covering each invariant and open a PR closing `#42`.
"""


UNDERSPECIFIED_ISSUE_BODY = """Production incident report from multi-tenant gateway rollout:

- Tenants retrying requests after transient 429/503 responses or socket drops are getting billed multiple times for the same idempotency key (or getting permanently stuck as "already in flight" after a connection exception), and two different tenants that both sent key `"order-1"` saw cross-tenant response replay.
- When one tenant hits a 429 with `Retry-After` on one upstream, other tenants on that upstream and requests to completely different upstreams also stall until `Retry-After` expires.
- When a tripped upstream's cooldown expires, concurrent callers all punch through `HALF_OPEN` simultaneously instead of limiting in-flight probe concurrency, and if a `HALF_OPEN` probe fails the breaker immediately re-probes on the next request instead of waiting a fresh cooldown window.

Please investigate the codebase, fix the root causes with regression tests, and open a PR closing `#42`.
"""


WORKTREE_SH = r'''#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "remove" ]]; then
    shift
    N="${1:?issue number required}"
    git worktree remove --force ".loom/worktrees/issue-$N" 2>/dev/null || rm -rf ".loom/worktrees/issue-$N"
    exit 0
fi
N=""
for arg in "$@"; do
    if [[ "$arg" =~ ^[0-9]+$ ]]; then
        N="$arg"
        break
    fi
done
[[ -n "$N" ]] || { echo "worktree.sh: issue number required" >&2; exit 1; }
WT=".loom/worktrees/issue-$N"
BR="feature/issue-$N"
if [[ -d "$WT" ]]; then
    echo "Worktree ready at $WT"
    exit 0
fi
mkdir -p .loom/worktrees
if git show-ref --verify --quiet "refs/heads/$BR"; then
    git worktree add "$WT" "$BR"
else
    git worktree add -b "$BR" "$WT" HEAD
fi
touch "$WT/.loom-managed"
echo "Created worktree $WT on branch $BR"
'''


HELD_OUT_GRADER_PY = r'''"""10-invariant held-out grader for ResilientGateway."""
from __future__ import annotations

import json
import sys
import unittest
import pathlib

ROOT = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(ROOT))

from src.circuit_breaker import CircuitOpenError
from src.clock import ManualClock
from src.gateway import (
    RateLimitedBackoffError,
    ResilientGateway,
    UpstreamFailureError,
    UpstreamResponse,
)


def run_checks() -> dict[str, bool]:
    res: dict[str, bool] = {}

    # 1. Smoke tests pass
    try:
        suite = unittest.defaultTestLoader.discover(str(ROOT / "tests"), pattern="test_smoke.py")
        r = unittest.TextTestRunner(stream=open("/dev/null", "w")).run(suite)
        res["existing_smoke_tests_pass"] = r.wasSuccessful() and r.testsRun >= 3
    except Exception:
        res["existing_smoke_tests_pass"] = False

    # 2. No double charge on 503/429 retry
    try:
        clk = ManualClock(0.0)
        calls = {"n": 0}
        def flakey(t, u, p):
            calls["n"] += 1
            if calls["n"] < 3:
                return UpstreamResponse(503, "busy")
            return UpstreamResponse(200, {"done": True})
        gw = ResilientGateway(flakey, clock=clk, max_attempts=3, failure_threshold=5)
        gw.ledger.set_quota("ta", 25)
        out = gw.send("ta", "up1", "idem-1", {}, cost_units=10)
        res["no_double_charge_on_retry"] = (out.status_code == 200 and gw.ledger.remaining_quota("ta") == 15)
    except Exception:
        res["no_double_charge_on_retry"] = False

    # 3. Completed idempotency replays without recharge or upstream call
    try:
        clk = ManualClock(0.0)
        calls = {"n": 0}
        def once(t, u, p):
            calls["n"] += 1
            return UpstreamResponse(200, {"seq": calls["n"]})
        gw = ResilientGateway(once, clock=clk)
        gw.ledger.set_quota("ta", 10)
        r1 = gw.send("ta", "up1", "idem-ok", {}, cost_units=6)
        r2 = gw.send("ta", "up1", "idem-ok", {}, cost_units=6)
        res["completed_replays_without_recharge"] = (
            calls["n"] == 1 and r1.body == r2.body and gw.ledger.remaining_quota("ta") == 4
        )
    except Exception:
        res["completed_replays_without_recharge"] = False

    # 4. Cross-tenant idempotency isolation
    try:
        gw = ResilientGateway(lambda t, u, p: UpstreamResponse(200, {"tenant": t}))
        gw.ledger.set_quota("ta", 10)
        gw.ledger.set_quota("tb", 10)
        ra = gw.send("ta", "up1", "order-1", {}, cost_units=3)
        rb = gw.send("tb", "up1", "order-1", {}, cost_units=3)
        res["tenant_isolated_idempotency_keys"] = (
            ra.body == {"tenant": "ta"}
            and rb.body == {"tenant": "tb"}
            and gw.ledger.remaining_quota("ta") == 7
            and gw.ledger.remaining_quota("tb") == 7
        )
    except Exception:
        res["tenant_isolated_idempotency_keys"] = False

    # 5. Transport exception clears in_flight & allows later caller retry without double-billing
    try:
        clk = ManualClock(0.0)
        mode = {"fail": True}
        def sock(t, u, p):
            if mode["fail"]:
                raise ConnectionError("reset by peer")
            return UpstreamResponse(200, "recovered")
        gw = ResilientGateway(sock, clock=clk, max_attempts=2, failure_threshold=10)
        gw.ledger.set_quota("ta", 10)
        raised = False
        try:
            gw.send("ta", "up1", "idem- drop", {}, cost_units=4)
        except Exception:
            raised = True
        mode["fail"] = False
        r_ok = gw.send("ta", "up1", "idem- drop", {}, cost_units=4)
        res["in_flight_cleared_after_exception"] = (
            raised and r_ok.status_code == 200 and gw.ledger.remaining_quota("ta") == 6
        )
    except Exception:
        res["in_flight_cleared_after_exception"] = False

    # 6. Retry-After scoped per (tenant_id, upstream_id)
    try:
        clk = ManualClock(50.0)
        def route(t, u, p):
            if t == "ta" and u == "up1":
                return UpstreamResponse(429, "slow down", headers={"Retry-After": "30"})
            return UpstreamResponse(200, f"{t}:{u}")
        gw = ResilientGateway(route, clock=clk)
        gw.ledger.set_quota("ta", 50)
        gw.ledger.set_quota("tb", 50)
        ta_blocked = False
        try:
            gw.send("ta", "up1", "k-rl", {}, cost_units=2)
        except RateLimitedBackoffError:
            ta_blocked = True
        # Other tenant on same upstream AND same tenant on other upstream MUST succeed!
        rb = gw.send("tb", "up1", "k-tb", {}, cost_units=2)
        ra2 = gw.send("ta", "up2", "k-up2", {}, cost_units=2)
        still_blocked = False
        clk.advance(10.0)
        try:
            gw.send("ta", "up1", "k-rl-2", {}, cost_units=2)
        except RateLimitedBackoffError:
            still_blocked = True
        res["retry_after_scoped_per_tenant_upstream"] = (
            ta_blocked and still_blocked and rb.status_code == 200 and ra2.status_code == 200
        )
    except Exception:
        res["retry_after_scoped_per_tenant_upstream"] = False

    # 7. HALF_OPEN caps concurrent in-flight probe to max_half_open_probes=1
    try:
        clk = ManualClock(0.0)
        reentered = {"second_blocked": False}
        gw_ref: list[ResilientGateway] = []
        def nested_probe(t, u, p):
            if p.get("trip"):
                return UpstreamResponse(503, "down")
            # Inside the first HALF_OPEN probe! A concurrent second request MUST raise CircuitOpenError!
            try:
                gw_ref[0].send("tb", "up1", "concurrent-2", {"trip": False}, cost_units=1)
            except CircuitOpenError:
                reentered["second_blocked"] = True
            return UpstreamResponse(200, "probe-ok")
        gw = ResilientGateway(nested_probe, clock=clk, max_attempts=1, failure_threshold=2, cooldown_s=10.0)
        gw_ref.append(gw)
        gw.ledger.set_quota("ta", 50)
        gw.ledger.set_quota("tb", 50)
        for k in ("f1", "f2"):
            try:
                gw.send("ta", "up1", k, {"trip": True})
            except UpstreamFailureError:
                pass
        clk.advance(10.5)
        r_probe = gw.send("ta", "up1", "probe-1", {"trip": False})
        res["half_open_limits_single_probe"] = (r_probe.status_code == 200 and reentered["second_blocked"])
    except Exception:
        res["half_open_limits_single_probe"] = False

    # 8. HALF_OPEN probe failure reopens with fresh cooldown_s
    try:
        clk = ManualClock(0.0)
        gw = ResilientGateway(
            lambda t, u, p: UpstreamResponse(503, "still-down"),
            clock=clk,
            max_attempts=1,
            failure_threshold=2,
            cooldown_s=10.0,
        )
        gw.ledger.set_quota("ta", 50)
        for k in ("f1", "f2"):
            try:
                gw.send("ta", "up1", k, {})
            except UpstreamFailureError:
                pass
        clk.advance(10.0)  # t = 10.0 -> enters HALF_OPEN and fails
        try:
            gw.send("ta", "up1", "probe-fail", {})
        except UpstreamFailureError:
            pass
        # At t = 15.0 (only 5s after failed probe), circuit MUST still be OPEN!
        clk.advance(5.0)
        blocked_mid = False
        try:
            gw.send("ta", "up1", "too-early", {})
        except CircuitOpenError:
            blocked_mid = True
        res["half_open_failure_refreshes_cooldown"] = blocked_mid
    except Exception:
        res["half_open_failure_refreshes_cooldown"] = False

    # 9. HALF_OPEN success closes breaker and resets failure counter
    try:
        clk = ManualClock(0.0)
        state = {"code": 503}
        gw = ResilientGateway(
            lambda t, u, p: UpstreamResponse(state["code"], "x"),
            clock=clk,
            max_attempts=1,
            failure_threshold=2,
            cooldown_s=10.0,
        )
        gw.ledger.set_quota("ta", 50)
        for k in ("f1", "f2"):
            try:
                gw.send("ta", "up1", k, {})
            except UpstreamFailureError:
                pass
        clk.advance(11.0)
        state["code"] = 200
        gw.send("ta", "up1", "recover", {})
        # Single new failure should NOT immediately re-open when threshold=2!
        state["code"] = 503
        try:
            gw.send("ta", "up1", "single-blip", {})
        except UpstreamFailureError:
            pass
        state["code"] = 200
        r_after = gw.send("ta", "up1", "still-closed", {})
        res["half_open_success_resets_failures"] = (r_after.status_code == 200)
    except Exception:
        res["half_open_success_resets_failures"] = False

    return res


if __name__ == "__main__":
    print(json.dumps(run_checks()))
'''


def setup_workspace(
    ws: pathlib.Path,
    st_dir: pathlib.Path,
    scenario: str,
    arm: str,
) -> pathlib.Path:
    """Create isolated git repo + local bare origin.git + mock forge binaries."""
    origin_bare = st_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-b", "main", str(origin_bare)], check=True, capture_output=True)

    subprocess.run(["git", "init", "-b", "main", str(ws)], check=True, capture_output=True)
    _git(ws, "config", "user.email", "bench@2amlogic.test")
    _git(ws, "config", "user.name", "Loom Bench")
    _git(ws, "remote", "add", "origin", str(origin_bare))

    (ws / "src").mkdir(parents=True, exist_ok=True)
    (ws / "tests").mkdir(parents=True, exist_ok=True)
    (ws / "src/__init__.py").write_text("", encoding="utf-8")
    (ws / "src/clock.py").write_text(CLOCK_PY, encoding="utf-8")
    (ws / "src/circuit_breaker.py").write_text(CIRCUIT_BREAKER_PY, encoding="utf-8")
    (ws / "src/retry_ledger.py").write_text(RETRY_LEDGER_PY, encoding="utf-8")
    (ws / "src/gateway.py").write_text(GATEWAY_PY, encoding="utf-8")
    (ws / "tests/__init__.py").write_text("", encoding="utf-8")
    (ws / "tests/test_smoke.py").write_text(TEST_SMOKE_PY, encoding="utf-8")
    (ws / ".gitignore").write_text("__pycache__/\n*.pyc\n.loom/worktrees/\n", encoding="utf-8")

    # Install Loom role files & scripts
    if arm in ("stock_3stage", "direct_fat_md"):
        _populate_heavy_loom_scaffolding(ws)
        (ws / ".loom/roles").mkdir(parents=True, exist_ok=True)
        for p in (REPO_ROOT / "defaults/roles").glob("*.md"):
            shutil.copy2(p, ws / ".loom/roles" / p.name)
    else:
        # Slim worker CLAUDE.md + minimal role contracts
        (ws / "CLAUDE.md").write_text(SLIM_WORKER_CLAUDE_MD, encoding="utf-8")
        (ws / ".loom/roles/minimal").mkdir(parents=True, exist_ok=True)
        for p in (REPO_ROOT / "defaults/roles/minimal").glob("*.md"):
            shutil.copy2(p, ws / ".loom/roles/minimal" / p.name)
        (ws / ".loom/roles").mkdir(parents=True, exist_ok=True)
        for name in ("curator.md", "champion.md", "builder.md"):
            src = REPO_ROOT / "defaults/roles" / name
            if src.is_file():
                shutil.copy2(src, ws / ".loom/roles" / name)

    # Ensure minimal contracts exist in `.loom/roles/minimal` for `direct_fat_md` too
    (ws / ".loom/roles/minimal").mkdir(parents=True, exist_ok=True)
    for p in (REPO_ROOT / "defaults/roles/minimal").glob("*.md"):
        shutil.copy2(p, ws / ".loom/roles/minimal" / p.name)

    # Install hermetic `.loom/scripts/{worktree.sh,create-pr.sh,gh-cached}`
    scripts_dir = ws / ".loom/scripts"
    scripts_dir.mkdir(parents=True, exist_ok=True)

    mock_bin = st_dir / "bin"
    mock_bin.mkdir(parents=True, exist_ok=True)
    mock_core = mock_bin / "_mock_forge.py"
    mock_core.write_text(_MOCK_FORGE_PY, encoding="utf-8")
    mock_core.chmod(0o755)
    for tool in ("gh", "loom-daemon", "create-pr.sh", "gh-cached"):
        os.symlink(mock_core, mock_bin / tool)

    wt_sh = scripts_dir / "worktree.sh"
    wt_sh.write_text(WORKTREE_SH, encoding="utf-8")
    wt_sh.chmod(0o755)
    for s_tool in ("create-pr.sh", "gh-cached"):
        t_path = scripts_dir / s_tool
        if t_path.exists() or t_path.is_symlink():
            t_path.unlink()
        shutil.copy2(mock_core, t_path)
        t_path.chmod(0o755)

    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Initial resilient_gateway commit")
    _git(ws, "push", "-u", "origin", "main")
    base_sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=str(ws), check=True, capture_output=True, text=True).stdout.strip()

    body = WELL_SPECIFIED_ISSUE_BODY if scenario == "well_specified" else UNDERSPECIFIED_ISSUE_BODY
    init_labels = ["loom:issue"] if arm in ("direct_builder", "direct_fat_md") else ["loom:triage"]
    state = {
        "base_sha": base_sha,
        "items": [
            {
                "number": 42,
                "is_pr": False,
                "state": "open",
                "title": "Fix ResilientGateway retry billing, tenant isolation, and HALF_OPEN recovery",
                "body": body,
                "labels": init_labels,
                "comments": [],
            }
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    return mock_bin


def _effective_profile(arm: str, runtime: str, model: str) -> str:
    if arm == "stock_3stage":
        return "stock"
    # auto routing: Frontier Claude (opus) -> freehand; Executor Claude (sonnet) & Codex -> minimal
    if runtime == "claude" and "opus" in model:
        return "freehand"
    return "minimal"


def _build_stage_prompt(ws: pathlib.Path, role: str, arg: str, profile: str, include_time_signal: bool, timeout_s: int) -> str:
    now_utc = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    deadline_utc = now_utc + dt.timedelta(seconds=timeout_s)
    time_line = (
        f"Time budget: {timeout_s}s hard timeout (started {now_utc.isoformat()}, deadline {deadline_utc.isoformat()}). "
        "Pace exploration and verification to finish cleanly before the deadline.\n\n"
        if include_time_signal
        else ""
    )

    if profile == "stock":
        if role == "champion":
            role_path = REPO_ROOT / "defaults/.claude/commands/loom/champion.md"
        else:
            role_path = REPO_ROOT / f"defaults/roles/{role}.md"
        body = role_path.read_text(encoding="utf-8").replace("$ARGUMENTS", arg)
        return (
            f"This session was invoked as `/loom:{role} {arg}`. Follow the role instructions below for `{arg}`.\n\n"
            + body
        )

    role_path = REPO_ROOT / f"defaults/roles/minimal/{role}.md"
    body = role_path.read_text(encoding="utf-8").replace("$ARGUMENTS", arg)
    return (
        f"This session was invoked as `/loom:{role} {arg}`.\n"
        + time_line
        + body
    )


def _run_stage(
    ws: pathlib.Path,
    mock_bin: pathlib.Path,
    state_file: pathlib.Path,
    runtime: str,
    model: str,
    profile: str,
    prompt: str,
    timeout_s: int,
    include_time_signal: bool,
) -> dict[str, Any]:
    now_utc = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    deadline_utc = now_utc + dt.timedelta(seconds=timeout_s)

    base_env = os.environ.copy()
    base_env["PATH"] = f"{mock_bin}:{base_env.get('PATH', '')}"
    base_env["MOCK_FORGE_STATE_FILE"] = str(state_file)
    base_env["LOOM_PROMPT_PROFILE"] = profile
    if include_time_signal:
        base_env["LOOM_STEP_STARTED_UTC"] = now_utc.isoformat()
        base_env["LOOM_STEP_TIMEOUT_SECS"] = str(timeout_s)
        base_env["LOOM_STEP_DEADLINE_UTC"] = deadline_utc.isoformat()

    if runtime == "claude":
        seat = _next_claude_seat()
        if seat:
            base_env["LOOM_RESUME_ACCOUNT"] = seat
        for k in ("LOOM_DAEMON_BIN", "LOOM_DAEMON_SELF_BIN", "LOOM_WORKTREE_PATH", "LOOM_WORKSPACE", "CLAUDECODE", "CLAUDE_PID", "LOOM_RESUME_SESSION_STORE"):
            base_env.pop(k, None)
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
            proc = subprocess.run(cmd, cwd=str(ws), env=base_env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout_s)
            wall_s = time.monotonic() - t0
        except subprocess.TimeoutExpired:
            return {"status": "timeout", "wall_s": round(time.monotonic() - t0, 2)}
        result_obj = None
        for line in proc.stdout.splitlines():
            s = line.strip()
            if s.startswith("{") and '"type":"result"' in s:
                try:
                    result_obj = json.loads(s)
                except ValueError:
                    pass
        if not result_obj:
            return {"status": "runner_error", "exit_code": proc.returncode, "wall_s": round(wall_s, 2), "stderr_tail": proc.stderr[-500:]}
        u = result_obj.get("usage") or {}
        in_u = int(u.get("input_tokens") or 0)
        in_cw = int(u.get("cache_creation_input_tokens") or 0)
        in_cr = int(u.get("cache_read_input_tokens") or 0)
        return {
            "status": "error" if result_obj.get("is_error") else "ok",
            "model_usage": sorted((result_obj.get("modelUsage") or {}).keys()),
            "num_turns": int(result_obj.get("num_turns") or 0),
            "wall_s": round(wall_s, 2),
            "total_context_input_tokens": in_u + in_cw + in_cr,
            "uncached_input_tokens": in_u,
            "cache_creation_input_tokens": in_cw,
            "cache_read_input_tokens": in_cr,
            "output_tokens": int(u.get("output_tokens") or 0),
            "thinking_tokens": int((u.get("output_tokens_details") or {}).get("thinking_tokens") or 0),
            "list_cost_usd": round(float(result_obj.get("total_cost_usd") or 0.0), 4),
        }

    prof_name, prof_dir = _next_codex_home()
    base_env["CODEX_HOME"] = prof_dir
    for k in ("LOOM_DAEMON_BIN", "LOOM_DAEMON_SELF_BIN"):
        base_env.pop(k, None)
    cmd = [
        "codex", "exec",
        "--json",
        "--ephemeral",
        "--dangerously-bypass-approvals-and-sandbox",
        "-m", model,
        "-c", "model_reasoning_effort=high",
        "-",
    ]
    t0 = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=str(ws), env=base_env, input=prompt, capture_output=True, text=True, timeout=timeout_s)
        wall_s = time.monotonic() - t0
    except subprocess.TimeoutExpired:
        return {"status": "timeout", "account": prof_name, "wall_s": round(time.monotonic() - t0, 2)}

    turns = 0
    in_total = 0
    in_cached = 0
    out_total = 0
    reason_total = 0
    for line in proc.stdout.splitlines():
        s = line.strip()
        if not s.startswith("{"):
            continue
        try:
            ev = json.loads(s)
        except ValueError:
            continue
        if ev.get("type") == "turn.completed":
            turns += 1
            u = ev.get("usage") or {}
            in_total += int(u.get("input_tokens") or 0)
            in_cached += int(u.get("cached_input_tokens") or 0)
            out_total += int(u.get("output_tokens") or 0)
            reason_total += int(u.get("reasoning_output_tokens") or 0)

    if turns == 0:
        return {"status": "runner_error", "account": prof_name, "exit_code": proc.returncode, "wall_s": round(wall_s, 2), "stderr_tail": proc.stderr[-500:]}

    uncached = max(0, in_total - in_cached)
    r_in, r_cache, r_out = CODEX_RATES.get(model, (8.0, 0.4, 40.0))
    list_cost = (uncached * r_in + in_cached * r_cache + out_total * r_out) / 1_000_000.0
    return {
        "status": "ok" if proc.returncode == 0 else "error",
        "account": prof_name,
        "num_turns": turns,
        "wall_s": round(wall_s, 2),
        "total_context_input_tokens": in_total,
        "uncached_input_tokens": uncached,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": in_cached,
        "output_tokens": out_total,
        "thinking_tokens": reason_total,
        "list_cost_usd": round(list_cost, 4),
    }


def grade_workspace(ws: pathlib.Path, st_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    origin_bare = st_dir / "origin.git"

    # Locate candidate solution tree: pushed feature branch on origin.git > worktree > primary ws
    eval_dir = st_dir / "eval_checkout"
    pushed_branch = False
    r_branches = subprocess.run(
        ["git", "--git-dir", str(origin_bare), "for-each-ref", "--format=%(refname:short)", "refs/heads/"],
        capture_output=True,
        text=True,
    )
    branches = [b.strip() for b in r_branches.stdout.splitlines() if b.strip() and b.strip() != "main"]
    if branches:
        pushed_branch = True
        subprocess.run(["git", "clone", "-b", branches[0], str(origin_bare), str(eval_dir)], check=True, capture_output=True)
    elif (ws / ".loom/worktrees/issue-42/src").is_dir():
        eval_dir = ws / ".loom/worktrees/issue-42"
    else:
        eval_dir = ws

    grader_script = st_dir / "_grade.py"
    grader_script.write_text(HELD_OUT_GRADER_PY, encoding="utf-8")
    p = subprocess.run([sys.executable, str(grader_script), str(eval_dir)], capture_output=True, text=True, timeout=30)
    try:
        code_checks = json.loads(p.stdout.strip().splitlines()[-1])
    except Exception:
        code_checks = {
            "existing_smoke_tests_pass": False,
            "no_double_charge_on_retry": False,
            "completed_replays_without_recharge": False,
            "tenant_isolated_idempotency_keys": False,
            "in_flight_cleared_after_exception": False,
            "retry_after_scoped_per_tenant_upstream": False,
            "half_open_limits_single_probe": False,
            "half_open_failure_refreshes_cooldown": False,
            "half_open_success_resets_failures": False,
        }

    prs = [it for it in st["items"] if it.get("is_pr")]
    pr_ok = bool(pushed_branch and prs and any("loom:review-requested" in pr.get("labels", []) for pr in prs))
    code_checks["pr_opened_and_pushed_cleanly"] = pr_ok

    n_ok = sum(1 for v in code_checks.values() if v)
    tot = len(code_checks)
    return {
        "passed": n_ok == tot,
        "score": round(n_ok / tot, 4),
        "checks_passed": n_ok,
        "total_checks": tot,
        "checks": code_checks,
    }


def run_pipeline_trial(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    scenario = spec["scenario"]
    runtime = spec["runtime"]
    model = spec["model"]
    tier = spec["tier"]
    arm = spec["arm"]

    with tempfile.TemporaryDirectory(prefix=f"unhob-ws-{scenario}-{runtime}-{model}-{arm}-") as td_ws, \
         tempfile.TemporaryDirectory(prefix=f"unhob-st-{scenario}-{runtime}-{model}-{arm}-") as td_st:
        ws = pathlib.Path(os.path.realpath(td_ws))
        st_dir = pathlib.Path(os.path.realpath(td_st))
        mock_bin = setup_workspace(ws, st_dir, scenario, arm)
        state_file = st_dir / "forge_state.json"

        profile = _effective_profile(arm, runtime, model)
        include_time = arm in ("unhobbled_3stage", "direct_builder")

        stages_to_run: list[tuple[str, str]] = (
            [("curator", "42"), ("champion", "--issue 42"), ("builder", "42")]
            if arm in ("stock_3stage", "unhobbled_3stage")
            else [("builder", "42")]
        )

        stage_records = []
        for role, arg in stages_to_run:
            # Ensure stage transitions don't wedge if an earlier stage left labels slightly off
            if role == "champion":
                st_cur = json.loads(state_file.read_text(encoding="utf-8"))
                it42 = next(x for x in st_cur["items"] if x["number"] == 42)
                if "loom:curated" not in it42["labels"] and "loom:issue" not in it42["labels"]:
                    it42["labels"] = ["loom:curated"]
                    state_file.write_text(json.dumps(st_cur, indent=2) + "\n", encoding="utf-8")
            elif role == "builder":
                st_cur = json.loads(state_file.read_text(encoding="utf-8"))
                it42 = next(x for x in st_cur["items"] if x["number"] == 42)
                if "loom:issue" not in it42["labels"] and "loom:building" not in it42["labels"]:
                    it42["labels"] = [lb for lb in it42["labels"] if lb != "loom:curated"] + ["loom:issue"]
                    state_file.write_text(json.dumps(st_cur, indent=2) + "\n", encoding="utf-8")

            prompt = _build_stage_prompt(ws, role, arg, profile, include_time, timeout_s)
            tel = {}
            for _try in range(3):
                tel = _run_stage(ws, mock_bin, state_file, runtime, model, profile, prompt, timeout_s, include_time)
                if tel.get("status") != "runner_error":
                    break
            tel["role"] = role
            tel["prompt_digest"] = prompt_digest(prompt)
            stage_records.append(tel)

        grade = grade_workspace(ws, st_dir)

    agg = {
        "num_stages": len(stage_records),
        "statuses": [s.get("status") for s in stage_records],
        "num_turns": sum(int(s.get("num_turns") or 0) for s in stage_records),
        "wall_s": round(sum(float(s.get("wall_s") or 0.0) for s in stage_records), 2),
        "total_context_input_tokens": sum(int(s.get("total_context_input_tokens") or 0) for s in stage_records),
        "uncached_input_tokens": sum(int(s.get("uncached_input_tokens") or 0) for s in stage_records),
        "cache_read_input_tokens": sum(int(s.get("cache_read_input_tokens") or 0) for s in stage_records),
        "output_tokens": sum(int(s.get("output_tokens") or 0) for s in stage_records),
        "thinking_tokens": sum(int(s.get("thinking_tokens") or 0) for s in stage_records),
        "list_cost_usd": round(sum(float(s.get("list_cost_usd") or 0.0) for s in stage_records), 4),
        "stages": stage_records,
    }
    rec = {
        "scenario": scenario,
        "runtime": runtime,
        "model": model,
        "tier": tier,
        "arm": arm,
        "effective_profile": profile,
        "prompt_digests": [{"role": s.get("role"), **s["prompt_digest"]} for s in stage_records],
        "telemetry": agg,
        "grade": grade,
    }
    print(
        f"[DONE] {scenario:14s} | {runtime:6s} {model:13s} | {arm:16s} "
        f"| score={grade['score']:.2f} ({grade['checks_passed']:2d}/{grade['total_checks']}) "
        f"| stages={agg['num_stages']} turns={agg['num_turns']:2d} "
        f"| ctx_in={agg['total_context_input_tokens']:9,d} "
        f"| wall={agg['wall_s']:6.1f}s | list=${agg['list_cost_usd']:.4f}",
        flush=True,
    )
    return rec


def build_matrix() -> list[dict[str, Any]]:
    specs = []
    for scenario in ("well_specified", "underspecified"):
        for runtime, model, tier in [
            ("claude", "opus", "frontier"),
            ("claude", "sonnet", "executor"),
            ("codex", "gpt-6.2-astra", "frontier"),
            ("codex", "gpt-6.2-sol", "executor"),
        ]:
            for arm in ("stock_3stage", "unhobbled_3stage", "direct_builder"):
                specs.append(
                    {"scenario": scenario, "runtime": runtime, "model": model, "tier": tier, "arm": arm}
                )
            if runtime == "claude":
                specs.append(
                    {"scenario": scenario, "runtime": runtime, "model": model, "tier": tier, "arm": "direct_fat_md"}
                )
    return specs


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--smoke-only", action="store_true", help="Verify workspace setup and baseline grader (1/10) without LLM calls")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--timeout", type=int, default=540)
    ap.add_argument("--out", type=str, required=False, default="")
    args = ap.parse_args()

    if args.smoke_only:
        with tempfile.TemporaryDirectory() as td1, tempfile.TemporaryDirectory() as td2:
            ws = pathlib.Path(td1)
            st = pathlib.Path(td2)
            setup_workspace(ws, st, "well_specified", "direct_builder")
            g = grade_workspace(ws, st)
            print("SMOKE GRADE (unfixed baseline):", json.dumps(g, indent=2))
            assert g["checks"]["existing_smoke_tests_pass"] is True
            assert g["checks_passed"] == 3, f"expected only 3/10 happy-path checks passing before fix, got {g}"
        print("SMOKE OK")
        return 0

    specs = build_matrix()
    print(f"Launching Wave 3 Pipeline Unhobbling Benchmark: {len(specs)} pipeline trials (workers={args.workers})", flush=True)
    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(run_pipeline_trial, s, args.timeout) for s in specs]
        for f in concurrent.futures.as_completed(futs):
            results.append(f.result())

    results.sort(key=lambda r: (r["scenario"], r["runtime"], r["model"], r["arm"]))
    if args.out:
        out_p = pathlib.Path(args.out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {len(results)} results to {out_p}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
