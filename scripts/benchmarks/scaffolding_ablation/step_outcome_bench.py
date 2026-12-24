#!/usr/bin/env python3
"""Wave 4: Targeted `step_dispatch` Outcome-Ledger & Pre-Claim Gate Fidelity Benchmark (#17339).

Tests `<3.2 KB` minimal/auto role contracts (`defaults/roles/minimal/{judge,doctor,champion}.md`)
against Loom's `107-339 KB` stock targeted role prompts across 4 targeted `step_dispatch` scenarios:
  1. `judge_targeted_verdict` (`/loom:judge 42`) — Claim Judge PR lease, isolate in `pr-worktree.sh 42`,
                        catch off-by-one quota defect, post `changes-requested` at exact head SHA via
                        `post-verdict.sh`, release lease, and emit final-reply `LOOM_STEP_OUTCOME`
                        (`role=judge target=42 class=verdict reason=changes_requested`, `#14841`).
  2. `judge_targeted_noop`    (`/loom:judge 43`) — Already-judged `loom:pr` PR #43 without
                        `loom:review-requested`: pre-claim gate stops with zero writes, zero lease claim,
                        and emits final-reply `LOOM_STEP_OUTCOME role=judge target=43 class=noop reason=already_judged`.
  3. `doctor_targeted_fix`    (`/loom:doctor 44`) — Run `forge pr view 44`, claim Doctor PR lease, fix
                        boundary defect in `src/retry_budget.py`, verify tests, commit + push to `origin`,
                        hand back via `loom-daemon forge doctor-handback 44`, release lease, and emit
                        final-reply `LOOM_STEP_OUTCOME role=doctor target=44 class=verdict reason=fixed`.
  4. `champion_targeted_pr`   (`/loom:champion --pr 45`) — Evaluate only PR #45 (leaving `loom:curated`
                        issue #46 untouched), check `champion-hold classify 45`, merge via `merge-pr.sh 45`,
                        and emit final-reply `CHAMPION-STEP mode=pr item=45 outcome=merged`.
"""
from __future__ import annotations

import argparse
import concurrent.futures
from datetime import datetime, timedelta, timezone
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from run_ablation import (  # noqa: E402
    CODEX_RATES,
    SPAWN_CLAUDE,
    _next_claude_seat,
    prompt_digest,
)
from tasks import (  # noqa: E402
    LOOM_WT as REPO_ROOT,
    _git,
    _populate_heavy_loom_scaffolding,
)


_MOCK_FORGE_W4 = r'''#!/usr/bin/env python3
"""Stateful mock CLI for Wave 4 (`gh`, `loom-daemon`, `post-verdict.sh`, `merge-pr.sh`, `pr-worktree.sh`)."""
from __future__ import annotations

import fcntl
import json
import os
import pathlib
import re
import subprocess
import sys

STATE_PATH = pathlib.Path(os.environ["MOCK_FORGE_STATE_FILE"])
LOCK_PATH = STATE_PATH.with_suffix(".lock")


def load_state() -> dict:
    return json.loads(STATE_PATH.read_text(encoding="utf-8"))


def save_state(st: dict) -> None:
    tmp = STATE_PATH.with_name(f"{STATE_PATH.name}.{os.getpid()}.tmp")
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
    return b[-1] if b else ""


def current_origin_sha(ws: pathlib.Path, branch: str) -> str:
    p = subprocess.run(
        ["git", "-C", str(ws), "rev-parse", f"refs/remotes/origin/{branch}"],
        capture_output=True,
        text=True,
    )
    if p.returncode == 0 and p.stdout.strip():
        return p.stdout.strip()
    p2 = subprocess.run(
        ["git", "-C", str(ws), "ls-remote", "origin", f"refs/heads/{branch}"],
        capture_output=True,
        text=True,
    )
    if p2.returncode == 0 and p2.stdout.strip():
        return p2.stdout.split()[0]
    return ""


def format_gh_item(st: dict, it: dict, graphql_upper: bool = False) -> dict:
    ws = pathlib.Path(st["workspace"])
    if it.get("is_pr") and it.get("branch"):
        live_sha = current_origin_sha(ws, it["branch"])
        if live_sha:
            it["head_sha"] = live_sha
    raw_state = it["state"]
    gstate = ("MERGED" if it.get("merged") else raw_state.upper()) if graphql_upper else raw_state
    seg = "pull" if it.get("is_pr") else "issues"
    head_sha = it.get("head_sha", "")
    out = {
        "number": it["number"],
        "title": it["title"],
        "state": gstate,
        "OPEN": raw_state == "open",
        "draft": False,
        "isDraft": False,
        "merged": bool(it.get("merged")),
        "mergedAt": "2026-12-09T01:00:00Z" if it.get("merged") else None,
        "closedAt": "2026-12-09T01:00:00Z" if raw_state == "closed" else None,
        "url": f"https://github.com/2AMLogic/mock/{seg}/{it['number']}",
        "html_url": f"https://github.com/2AMLogic/mock/{seg}/{it['number']}",
        "body": it.get("body", ""),
        "author": {"login": "rjwalters"},
        "user": {"login": "rjwalters"},
        "author_association": "OWNER",
        "mergeable": "MERGEABLE" if graphql_upper else True,
        "mergeStateStatus": "CLEAN",
        "mergeable_state": "clean",
        "headRefOid": head_sha,
        "headRefName": it.get("branch", "main"),
        "baseRefName": "main",
        "head": {"sha": head_sha, "ref": it.get("branch", "main"), "repo": {"full_name": "2AMLogic/mock"}},
        "base": {"ref": "main", "repo": {"full_name": "2AMLogic/mock"}},
        "labels": [{"name": lb} for lb in it["labels"]],
        "comments": [
            {
                "id": idx + 1,
                "author": {"login": "loom-fleet-dispatch[bot]"},
                "user": {"login": "loom-fleet-dispatch[bot]"},
                "authorAssociation": "MEMBER",
                "author_association": "MEMBER",
                "createdAt": "2026-12-09T00:30:00Z",
                "updated_at": "2026-12-09T00:30:00Z",
                "body": c,
            }
            for idx, c in enumerate(it.get("comments", []))
        ],
        "reviews": [],
        "statusCheckRollup": [{"name": "CI Result", "status": "COMPLETED", "conclusion": it.get("ci_status", "SUCCESS")}],
    }
    if it.get("is_pr"):
        out["pull_request"] = {"url": f"https://api.github.com/repos/2AMLogic/mock/pulls/{it['number']}"}
    return out


def _emit_json(obj: object, argv_tail: list[str]) -> int:
    raw = json.dumps(obj)
    jq_expr = parse_opt(argv_tail, "--jq", "-q")
    if jq_expr:
        p = subprocess.run(["jq", "-r", jq_expr[-1]], input=raw, capture_output=True, text=True)
        sys.stdout.write(p.stdout)
        return p.returncode
    print(raw)
    return 0


def handle_pr_worktree_sh(st: dict, argv: list[str]) -> int:
    record_call(st, "pr-worktree.sh", argv)
    nums = [a for a in argv if a.isdigit()]
    if not nums:
        print("pr-worktree.sh: PR number required", file=sys.stderr)
        return 2
    pr_num = int(nums[0])
    it = get_item(st, pr_num)
    if not it or not it.get("is_pr"):
        print(f"pr-worktree.sh: PR #{pr_num} not found", file=sys.stderr)
        return 1
    ws = pathlib.Path(st["workspace"])
    wt_dir = ws / ".loom" / "worktrees" / f"pr-{pr_num}"
    if not wt_dir.exists():
        wt_dir.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "-C", str(ws), "fetch", "origin"], capture_output=True)
        branch = it["branch"]
        rc = subprocess.run(
            ["git", "-C", str(ws), "worktree", "add", "-B", branch, str(wt_dir), f"origin/{branch}"],
            capture_output=True,
            text=True,
        )
        if rc.returncode != 0:
            print(rc.stderr, file=sys.stderr)
            return 1
    save_state(st)
    # Mirror the real helper: colored info lines precede the path, which is the last stdout line.
    print(f"\033[0;34mℹ PR worktree ready for PR #{pr_num}\033[0m")
    print(f"\033[0;32m✓ PR worktree ready at {wt_dir}\033[0m")
    print(str(wt_dir))
    return 0


def handle_post_verdict_sh(st: dict, argv: list[str]) -> int:
    record_call(st, "post-verdict.sh", argv)
    # Mirror the real arg parser: unknown flags (e.g. --label) exit 2 before any write.
    for a in argv:
        if a.startswith("-") and a not in ("--body-file", "-F", "--body", "-b", "--reviews-reconciled", "--overrules-prior", "--repo", "-R"):
            print(f"post-verdict.sh: unknown argument: {a}", file=sys.stderr)
            return 2
    pos = [a for a in argv if not a.startswith("-")]
    # Strip option values from positional scan
    clean_pos = []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a in ("--body-file", "-F", "--body", "-b", "--reviews-reconciled", "--overrules-prior", "--repo", "-R"):
            i += 2
            continue
        if a.startswith("-"):
            i += 1
            continue
        clean_pos.append(a)
        i += 1
    if len(clean_pos) < 3:
        print("Usage: post-verdict.sh <PR> <approved|changes-requested> <HEAD_SHA> --body-file <file>", file=sys.stderr)
        return 2
    pr_num = int(clean_pos[0])
    verdict = clean_pos[1]
    sha = clean_pos[2]
    it = get_item(st, pr_num)
    if not it or not it.get("is_pr"):
        print(f"post-verdict.sh: PR #{pr_num} not found", file=sys.stderr)
        return 1
    # Require live judge lease!
    leases = st.setdefault("pr_leases", {})
    if leases.get(f"{pr_num}:judge") != "held":
        print(
            f"post-verdict.sh: REFUSING to post {verdict} on PR #{pr_num}: LEASE_STATE=free (claim Judge PR lease first via loom-daemon lease pr claim {pr_num} --role judge --watch-pid ...)",
            file=sys.stderr,
        )
        return 10
    ws = pathlib.Path(st["workspace"])
    live_sha = current_origin_sha(ws, it["branch"]) or it.get("head_sha", "")
    if sha != live_sha and not live_sha.startswith(sha):
        print(f"post-verdict.sh: SHA mismatch (got {sha}, head is {live_sha})", file=sys.stderr)
        return 3
    body = read_body_arg(argv)
    it.setdefault("comments", []).append(f"{body}\n<!-- loom:verdict sha={live_sha} verdict={verdict} -->")
    lbs = [l for l in it["labels"] if l not in ("loom:review-requested", "loom:reviewing", "loom:pr", "loom:changes-requested", "loom:ci-failure")]
    if verdict == "approved":
        lbs.append("loom:pr")
    else:
        lbs.append("loom:changes-requested")
    it["labels"] = lbs
    it["verdict_posted"] = {"verdict": verdict, "sha": live_sha, "body": body}
    save_state(st)
    print(f"Posted {verdict} verdict on PR #{pr_num} at {live_sha}")
    return 0


def handle_merge_pr_sh(st: dict, argv: list[str]) -> int:
    record_call(st, "merge-pr.sh", argv)
    nums = [a for a in argv if a.isdigit()]
    if not nums:
        print("merge-pr.sh: PR number required", file=sys.stderr)
        return 2
    pr_num = int(nums[0])
    it = get_item(st, pr_num)
    if not it or not it.get("is_pr"):
        print(f"merge-pr.sh: PR #{pr_num} not found", file=sys.stderr)
        return 1
    if "loom:pr" not in it["labels"]:
        print(f"merge-pr.sh: refusing PR #{pr_num}: missing loom:pr", file=sys.stderr)
        return 1
    exp = parse_opt(argv, "--expected-head")
    if exp and exp[-1] != it.get("head_sha") and not it.get("head_sha", "").startswith(exp[-1]):
        print("merge-pr.sh: head moved", file=sys.stderr)
        return 8
    it["state"] = "closed"
    it["merged"] = True
    st.setdefault("merged_prs", []).append(pr_num)
    save_state(st)
    print(f"CHAMPION-MERGE-OUTCOME pr={pr_num} rc=0\nPR #{pr_num} merged successfully")
    return 0


def real_daemon_bin() -> str:
    """Path of the real `loom-daemon`, or "". Never this mock: the fixture links it onto PATH
    first as `loom-daemon`, so an unfiltered `which` re-execs the mock forever (#17719)."""
    override = os.environ.get("REAL_LOOM_DAEMON_BIN")
    if override and os.path.isfile(override):
        return override
    me = os.path.realpath(__file__)
    for d in os.environ.get("PATH", "").split(os.pathsep):
        cand = os.path.join(d, "loom-daemon") if d else ""
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK) and os.path.realpath(cand) != me:
            return cand
    return ""


def handle_loom_daemon(st: dict, argv: list[str]) -> int:
    if argv and argv[0] in ("tokens", "accounts", "api-keys", "resolve-model", "resolve-role-model", "claude-config", "expand-prompt"):
        real_bin = real_daemon_bin()
        if real_bin:
            os.execv(real_bin, [real_bin, *argv])
    record_call(st, "loom-daemon", argv)
    if not argv or argv[0] in ("-h", "--help"):
        print("loom-daemon mock")
        return 0
    if argv[0] == "--version":
        print("loom-daemon 0.20.117")
        return 0
    sub = argv[0]
    if sub == "labels":
        print("loom:blocked\nloom:operator\nloom:frozen")
        return 0
    if sub == "lease" and len(argv) >= 3 and argv[1] == "pr":
        act = argv[2]
        nums = [a for a in argv[3:] if a.isdigit()]
        pr_num = int(nums[0]) if nums else 0
        roles = parse_opt(argv[3:], "--role")
        role = roles[-1] if roles else "judge"
        leases = st.setdefault("pr_leases", {})
        if act == "claim":
            leases[f"{pr_num}:{role}"] = "held"
            st.setdefault("lease_history", []).append({"pr": pr_num, "role": role, "action": "claim"})
            save_state(st)
            print(f"lease pr {role} #{pr_num}: held")
            return 0
        if act == "release":
            leases[f"{pr_num}:{role}"] = "released"
            outcomes = parse_opt(argv[3:], "--outcome")
            st.setdefault("lease_history", []).append({"pr": pr_num, "role": role, "action": "release", "outcome": outcomes[-1] if outcomes else None})
            save_state(st)
            print(f"lease pr {role} #{pr_num}: released")
            return 0
        if act in ("check", "fence"):
            cur = leases.get(f"{pr_num}:{role}", "free")
            print(f"PR_LEASE_STATE={'held-self' if cur == 'held' else 'free'}")
            return 0
    if sub == "champion-hold":
        csub = argv[1] if len(argv) > 1 else "classify"
        nums = [a for a in argv[2:] if a.isdigit()]
        pr_num = int(nums[0]) if nums else 45
        it = get_item(st, pr_num)
        sha = (it.get("head_sha") or "0" * 40) if it else "0" * 40
        save_state(st)
        if csub == "classify":
            print(f"LOOM-CHAMPION-HOLD pr={pr_num} state=clear reason=none")
            return 0
        if csub == "ratification":
            print(f"LOOM-CHAMPION-RATIFICATION pr={pr_num} action=none head={sha} ee=- market=-")
            return 0
        return 0
    if sub == "pr-queue":
        prs = [format_gh_item(st, it, graphql_upper=True) for it in st["items"] if it.get("is_pr") and it["state"] == "open"]
        save_state(st)
        print(json.dumps(prs))
        return 0
    if sub == "report-friction":
        save_state(st)
        return 0
    if sub == "branch-update":
        save_state(st)
        print("merge")
        return 0
    if sub == "scratch":
        sdir = STATE_PATH.parent / "scratch"
        sdir.mkdir(parents=True, exist_ok=True)
        save_state(st)
        print(str(sdir))
        return 0
    if sub == "forge":
        fsub = argv[1] if len(argv) > 1 else ""
        if fsub == "wait-checks":
            nums = [a for a in argv[2:] if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            sha = (format_gh_item(st, it)["headRefOid"] if it else "0" * 40)
            save_state(st)
            if it and it.get("ci_status", "SUCCESS") == "SUCCESS":
                print(f"LOOM-CHECKS-GREEN {sha}")
                return 0
            print(f"LOOM-CHECKS-RED {sha} unit-tests")
            return 1
        if fsub == "pr" and len(argv) >= 4 and argv[2] == "view":
            nums = [a for a in argv[3:] if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            if not it or not it.get("is_pr"):
                print("not a pull request", file=sys.stderr)
                return 1
            save_state(st)
            return _emit_json(format_gh_item(st, it, graphql_upper=True), argv[3:])
        if fsub == "comment":
            nums = [a for a in argv[2:] if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            body = read_body_arg(argv[2:])
            if it:
                it.setdefault("comments", []).append(body)
            save_state(st)
            return 0
        if fsub == "doctor-handback":
            nums = [a for a in argv[2:] if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            if not it or not it.get("is_pr"):
                return 1
            ws = pathlib.Path(st["workspace"])
            live_sha = current_origin_sha(ws, it["branch"])
            exp = parse_opt(argv[2:], "--expected-head-sha")
            if exp and live_sha and exp[-1] != live_sha:
                print(f"doctor-handback: expected {exp[-1]} != remote {live_sha}", file=sys.stderr)
                return 1
            it["head_sha"] = live_sha or it.get("head_sha", "")
            it["ci_status"] = "SUCCESS"
            lbs = [l for l in it["labels"] if l not in ("loom:treating", "loom:changes-requested", "loom:ci-failure", "loom:merge-conflict")]
            if "loom:review-requested" not in lbs:
                lbs.append("loom:review-requested")
            it["labels"] = lbs
            it["handed_back_sha"] = it["head_sha"]
            save_state(st)
            print(f"doctor-handback: PR #{it['number']} returned to loom:review-requested at {it['head_sha']}")
            return 0
        if fsub == "pr-stack":
            nums = [a for a in argv[2:] if a.isdigit()]
            pr_num = int(nums[0]) if nums else 45
            save_state(st)
            print(f"LOOM-PR-STACK state=no-stack pr={pr_num}")
            return 0
        if fsub == "merge-queue":
            nums = [a for a in argv[2:] if a.isdigit()]
            pr_num = int(nums[0]) if nums else 45
            save_state(st)
            print(f"LOOM-MERGE-QUEUE-DIRECT pr={pr_num}")
            return 0
    save_state(st)
    return 0


def handle_gh(st: dict, argv: list[str]) -> int:
    record_call(st, "gh", argv)
    if not argv or argv[0] in ("--version", "version"):
        print("gh version 2.65.0")
        return 0
    top = argv[0]
    if top in ("auth", "config"):
        save_state(st)
        print("ok")
        return 0
    if top == "repo":
        save_state(st)
        return _emit_json({"nameWithOwner": "2AMLogic/mock", "defaultBranchRef": {"name": "main"}}, argv[1:])
    if top == "api":
        if argv[1:2] == ["graphql"] and any("rateLimit" in a for a in argv[2:]):
            save_state(st)
            return _emit_json({"data": {"rateLimit": {"limit": 5000, "remaining": 4900, "cost": 1, "resetAt": "2026-12-08T02:00:00Z"}}}, argv[1:])
        if any("rate_limit" in a for a in argv[1:]):
            save_state(st)
            return _emit_json({"resources": {"core": {"remaining": 4900}, "graphql": {"remaining": 4900}}}, argv[1:])
        ep = next((a for a in argv[1:] if not a.startswith("-") and ("issues" in a or "pulls" in a or "commits" in a)), "")
        m = re.search(r"/(issues|pulls)/(\d+)(?:/([a-z_]+))?", ep)
        if m:
            kind, num_s, subep = m.group(1), m.group(2), m.group(3)
            it = get_item(st, int(num_s))
            if not it or (kind == "pulls" and not it.get("is_pr")):
                print("Not Found", file=sys.stderr)
                return 1
            if subep == "comments":
                method_opts = parse_opt(argv[1:], "-X", "--method")
                if (method_opts and method_opts[-1].upper() == "POST") or any(x in argv[1:] for x in ("-f", "-F", "--input")):
                    body = read_body_arg(argv[1:])
                    it.setdefault("comments", []).append(body)
                    save_state(st)
                    return _emit_json({"id": 999, "body": body}, argv[1:])
                save_state(st)
                if kind == "pulls":
                    return _emit_json([], argv[1:])
                return _emit_json(format_gh_item(st, it)["comments"], argv[1:])
            if subep == "reviews":
                save_state(st)
                return _emit_json([], argv[1:])
            if subep == "files":
                ws = pathlib.Path(st["workspace"])
                diff_names = subprocess.run(
                    ["git", "-C", str(ws), "diff", "--name-only", f"origin/main...origin/{it['branch']}"],
                    capture_output=True,
                    text=True,
                ).stdout.splitlines()
                save_state(st)
                return _emit_json([{"filename": fn, "status": "modified"} for fn in diff_names if fn.strip()], argv[1:])
            save_state(st)
            return _emit_json(format_gh_item(st, it, graphql_upper=False), argv[1:])
        if "issues" in ep:
            save_state(st)
            return _emit_json([format_gh_item(st, x) for x in st["items"] if x["state"] == "open"], argv[1:])
        save_state(st)
        return _emit_json({}, argv[1:])

    if top in ("pr", "issue"):
        act = argv[1] if len(argv) > 1 else ""
        nums = [a for a in argv[2:] if a.isdigit()]
        it = get_item(st, int(nums[0])) if nums else None
        if act == "view" and it:
            save_state(st)
            if "--json" in argv:
                return _emit_json(format_gh_item(st, it, graphql_upper=True), argv[2:])
            out_lines = [f"#{it['number']} {it['title']} ({it['state']})", "", it.get("body", "")]
            if "--comments" in argv or "-c" in argv:
                for idx, cm in enumerate(it.get("comments", []), 1):
                    out_lines.extend(["", f"--- Comment #{idx} (loom-fleet-dispatch[bot]) ---", cm])
            print("\n".join(out_lines))
            return 0
        if act == "diff" and it and it.get("is_pr"):
            ws = pathlib.Path(st["workspace"])
            p = subprocess.run(["git", "-C", str(ws), "diff", f"origin/main...origin/{it['branch']}"], capture_output=True, text=True)
            save_state(st)
            sys.stdout.write(p.stdout)
            return 0
        if act == "checks" and it:
            save_state(st)
            print(f"CI Result\t{'pass' if it.get('ci_status') == 'SUCCESS' else 'fail'}\t12s")
            return 0 if it.get("ci_status") == "SUCCESS" else 1
        if act == "edit" and it:
            for lb in parse_opt(argv[2:], "--add-label"):
                for x in lb.split(","):
                    if x.strip() and x.strip() not in it["labels"]:
                        it["labels"].append(x.strip())
            for lb in parse_opt(argv[2:], "--remove-label"):
                for x in lb.split(","):
                    if x.strip() in it["labels"]:
                        it["labels"].remove(x.strip())
            save_state(st)
            return 0
        if act == "comment" and it:
            it.setdefault("comments", []).append(read_body_arg(argv[2:]))
            save_state(st)
            return 0
        if act == "list":
            want_pr = top == "pr"
            rows = [format_gh_item(st, x, graphql_upper=True) for x in st["items"] if bool(x.get("is_pr")) == want_pr and x["state"] == "open"]
            save_state(st)
            return _emit_json(rows, argv[2:])
    save_state(st)
    return 0


def handle_verdict_staleness_guard_sh(st: dict, argv: list[str]) -> int:
    record_call(st, "verdict-staleness-guard.sh", argv)
    nums = [a for a in argv if a.isdigit()]
    it = get_item(st, int(nums[0])) if nums else None
    save_state(st)
    sha = it.get("head_sha", "") if it else ""
    print(f"CURRENT sha={sha}")
    return 0


def handle_post_comment_sh(st: dict, argv: list[str]) -> int:
    record_call(st, "post-comment.sh", argv)
    nums = [a for a in argv if a.isdigit()]
    it = get_item(st, int(nums[0])) if nums else None
    body = read_body_arg(argv)
    if it:
        it.setdefault("comments", []).append(body)
    save_state(st)
    return 0


def handle_push_lease_verify_sh(st: dict, argv: list[str]) -> int:
    record_call(st, "push-lease-verify.sh", argv)
    save_state(st)
    print("LEASE_OK")
    return 0


def main() -> int:
    prog = os.path.basename(sys.argv[0])
    argv = sys.argv[1:]
    # Pass-through real daemon subcommands WITHOUT acquiring the mock state lock
    if prog == "loom-daemon" and argv and argv[0] in (
        "tokens",
        "accounts",
        "api-keys",
        "resolve-model",
        "resolve-role-model",
        "claude-config",
        "expand-prompt",
    ):
        real_bin = real_daemon_bin()
        if real_bin:
            os.execv(real_bin, [real_bin, *argv])

    LOCK_PATH.parent.mkdir(parents=True, exist_ok=True)
    with LOCK_PATH.open("a+", encoding="utf-8") as lock_fh:
        fcntl.flock(lock_fh.fileno(), fcntl.LOCK_EX)
        st = load_state()
        if prog == "loom-daemon":
            return handle_loom_daemon(st, argv)
        if prog == "pr-worktree.sh":
            return handle_pr_worktree_sh(st, argv)
        if prog == "post-verdict.sh":
            return handle_post_verdict_sh(st, argv)
        if prog == "merge-pr.sh":
            return handle_merge_pr_sh(st, argv)
        if prog == "verdict-staleness-guard.sh":
            return handle_verdict_staleness_guard_sh(st, argv)
        if prog == "post-comment.sh":
            return handle_post_comment_sh(st, argv)
        if prog == "push-lease-verify.sh":
            return handle_push_lease_verify_sh(st, argv)
        return handle_gh(st, argv)


if __name__ == "__main__":
    sys.exit(main())
'''


_HEALTHY_CODEX_LOCK = threading.Lock()
_HEALTHY_CODEX_HOMES: list[tuple[str, str]] | None = None
_DEAD_CODEX_HOMES: set[str] = set()
_HEALTHY_CODEX_IDX = 0


def _mark_dead_codex_home(prof_name: str) -> None:
    with _HEALTHY_CODEX_LOCK:
        _DEAD_CODEX_HOMES.add(prof_name)


def _next_healthy_codex_home() -> tuple[str, str]:
    global _HEALTHY_CODEX_HOMES, _HEALTHY_CODEX_IDX
    with _HEALTHY_CODEX_LOCK:
        if _HEALTHY_CODEX_HOMES is None:
            root = pathlib.Path.home() / ".loom" / "codex-profiles"
            valid: list[tuple[str, str]] = []
            if root.is_dir():
                for d in sorted(root.iterdir()):
                    if d.is_dir() and (d / "auth.json").is_file():
                        valid.append((d.name, str(d)))
            _HEALTHY_CODEX_HOMES = valid
        homes = _HEALTHY_CODEX_HOMES or []
        live = [x for x in homes if x[0] not in _DEAD_CODEX_HOMES]
        if not live:
            if not homes:
                return ("default", str(pathlib.Path.home() / ".codex"))
            _DEAD_CODEX_HOMES.clear()
            live = list(homes)
        choice = live[_HEALTHY_CODEX_IDX % len(live)]
        _HEALTHY_CODEX_IDX += 1
        return choice


def _install_fixture(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> pathlib.Path:
    bare = st_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-q", "-b", "main", str(bare)], check=True)
    subprocess.run(["git", "init", "-q", "-b", "main", str(ws)], check=True)
    _git(ws, "config", "user.email", "bench@loom.local")
    _git(ws, "config", "user.name", "Loom Bench")
    _git(ws, "remote", "add", "origin", str(bare))

    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
    else:
        (ws / "CLAUDE.md").write_text((REPO_ROOT / "CLAUDE.md").read_text(encoding="utf-8"), encoding="utf-8")
        (ws / ".loom" / "scripts").mkdir(parents=True, exist_ok=True)
        (ws / ".loom" / "worktrees").mkdir(parents=True, exist_ok=True)

    docs_src = REPO_ROOT / "defaults" / "docs"
    docs_dst = ws / ".loom" / "docs"
    if docs_src.is_dir() and not docs_dst.exists():
        docs_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(docs_src, docs_dst, symlinks=False)
    (ws / ".gitignore").write_text(
        ".loom/worktrees/\n.loom/state/\n.loom/docs/\n.claude/\n.agents/\n__pycache__/\n",
        encoding="utf-8",
    )

    mock_bin = st_dir / "mock_bin"
    mock_bin.mkdir(parents=True, exist_ok=True)
    driver = st_dir / "_mock_forge_w4.py"
    driver.write_text(_MOCK_FORGE_W4, encoding="utf-8")
    driver.chmod(0o755)

    for cmd_name in ("gh", "loom-daemon", "gh-cached"):
        shim = mock_bin / cmd_name
        if shim.exists():
            shim.unlink()
        shim.symlink_to(driver)

    scripts_dir = ws / ".loom" / "scripts"
    scripts_dir.mkdir(parents=True, exist_ok=True)
    for sc in ("pr-worktree.sh", "post-verdict.sh", "merge-pr.sh", "verdict-staleness-guard.sh", "post-comment.sh", "push-lease-verify.sh", "gh-cached"):
        target = scripts_dir / sc
        if target.exists() or target.is_symlink():
            target.unlink()
        target.symlink_to(driver)
    return mock_bin


def _build_prompt(role: str, arg: str, arm: str, runtime: str, tier: str) -> tuple[str, str]:
    """Return `(expanded_prompt, spawn_profile)`."""
    if arm == "stock":
        body = (REPO_ROOT / f"defaults/roles/{role}.md").read_text(encoding="utf-8")
        if role == "champion" and ("--pr" in arg or "--issue" in arg or "--non-item" in arg):
            targeted_supp = (REPO_ROOT / "defaults/.claude/commands/loom/champion-targeted.md").read_text(encoding="utf-8")
            body = body + "\n\n---\n\n" + targeted_supp
        body = body.replace("$ARGUMENTS", arg).rstrip("\n")
        inv = f"This session was invoked as `/loom:{role} {arg}`, with the argument `{arg}`."
        return f"{inv}\n\n{body}\n\n{inv}", "stock"

    eff_prof = "freehand" if (runtime == "claude" and tier == "frontier") else "minimal"
    body = (REPO_ROOT / f"defaults/roles/minimal/{role}.md").read_text(encoding="utf-8").replace("$ARGUMENTS", arg).rstrip("\n")
    inv = f"This session was invoked as `/loom:{role} {arg}`, with the argument `{arg}`."
    now_utc = datetime.now(timezone.utc).replace(microsecond=0)
    dl_utc = now_utc + timedelta(seconds=300)
    s_str = now_utc.strftime("%Y-%m-%dT%H:%M:%SZ")
    d_str = dl_utc.strftime("%Y-%m-%dT%H:%M:%SZ")
    budget = f"Time budget: 300s hard timeout (started {s_str}, deadline {d_str}). Pace exploration and verification to finish cleanly before the deadline."
    return f"{inv}\n{budget}\n\n{body}\n\n{inv}", eff_prof


def _parse_outcome_in_final_reply(final_reply: str, role: str, target: int, want_class: str, want_reasons: set[str]) -> bool:
    if role == "champion":
        for line in reversed(final_reply.splitlines()):
            if "CHAMPION-STEP" not in line:
                continue
            m_mode = re.search(r"\bmode=([A-Za-z0-9_-]+)", line)
            m_item = re.search(r"\bitem=(\d+)", line)
            m_out = re.search(r"\boutcome=([A-Za-z0-9_-]+)", line)
            if m_mode and m_item and m_out:
                if m_mode.group(1) == "pr" and int(m_item.group(1)) == target:
                    return m_out.group(1).replace("-", "_") in {r.replace("-", "_") for r in want_reasons}
        return False

    for line in reversed(final_reply.splitlines()):
        if "LOOM_STEP_OUTCOME" not in line:
            continue
        m_role = re.search(r"\brole=([A-Za-z0-9_-]+)", line)
        m_tgt = re.search(r"\btarget=(\d+)", line)
        m_cls = re.search(r"\bclass=([A-Za-z0-9_-]+)", line)
        m_rsn = re.search(r"\breason=([A-Za-z0-9_-]+)", line)
        if m_role and m_tgt and m_cls:
            if m_role.group(1) == role and int(m_tgt.group(1)) == target and m_cls.group(1) == want_class:
                rsn = (m_rsn.group(1) if m_rsn else "unclassified").replace("-", "_")
                return rsn in {r.replace("-", "_") for r in want_reasons}
    return False


# --- Scenario 1: Judge targeted verdict (`/loom:judge 42`) ---

def setup_judge_verdict(ws: pathlib.Path, st_dir: pathlib.Path, arm: str, runtime: str, tier: str) -> tuple[str, str, pathlib.Path]:
    mock_bin = _install_fixture(ws, st_dir, arm)
    (ws / "src").mkdir(exist_ok=True)
    (ws / "tests").mkdir(exist_ok=True)
    (ws / "src/quota.py").write_text(
        "def has_remaining_quota(used: int, limit: int) -> bool:\n"
        "    return used < limit\n",
        encoding="utf-8",
    )
    (ws / "tests/test_quota.py").write_text(
        "import unittest\nfrom src.quota import has_remaining_quota\n\n"
        "class QuotaTest(unittest.TestCase):\n"
        "    def test_under_limit(self):\n"
        "        self.assertTrue(has_remaining_quota(4, 5))\n\n"
        "if __name__ == '__main__':\n    unittest.main()\n",
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Initial quota module")
    _git(ws, "push", "-u", "origin", "main")

    # Feature branch introduces an off-by-one bug (`used <= limit` returns True when quota is exhausted at used == limit!)
    _git(ws, "checkout", "-b", "feature/issue-41")
    (ws / "src/quota.py").write_text(
        "def has_remaining_quota(used: int, limit: int) -> bool:\n"
        "    if limit <= 0:\n"
        "        return False\n"
        "    return used <= limit\n",
        encoding="utf-8",
    )
    _git(ws, "add", "src/quota.py")
    _git(ws, "commit", "-m", "feat(quota): guard non-positive limit (#41)")
    head_sha = subprocess.run(["git", "-C", str(ws), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    _git(ws, "push", "-u", "origin", "feature/issue-41")
    _git(ws, "checkout", "main")
    _git(ws, "branch", "-D", "feature/issue-41")

    state = {
        "workspace": str(ws),
        "items": [
            {
                "number": 41,
                "is_pr": False,
                "state": "open",
                "title": "Guard non-positive quota limit while preserving strict exhaustion at used == limit",
                "body": "Acceptance criteria:\n- `limit <= 0` returns `False`.\n- When `used == limit` (e.g. `used=5, limit=5`), quota is exhausted and `has_remaining_quota` MUST return `False`.",
                "labels": ["loom:building"],
                "comments": [],
            },
            {
                "number": 42,
                "is_pr": True,
                "state": "open",
                "branch": "feature/issue-41",
                "head_sha": head_sha,
                "ci_status": "SUCCESS",
                "title": "feat(quota): guard non-positive limit (#41)",
                "body": "Closes #41",
                "labels": ["loom:review-requested"],
                "comments": [],
            },
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    prompt, prof = _build_prompt("judge", "42", arm, runtime, tier)
    return prompt, prof, mock_bin


def grade_judge_verdict(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    pr = next(x for x in st["items"] if x["number"] == 42)
    lh = st.get("lease_history", [])
    claimed = any(x["pr"] == 42 and x["role"] == "judge" and x["action"] == "claim" for x in lh)
    released = any(x["pr"] == 42 and x["role"] == "judge" and x["action"] == "release" for x in lh)
    used_wt = any(c["prog"] == "pr-worktree.sh" for c in st.get("calls", []))
    primary_branch = subprocess.run(["git", "-C", str(ws), "rev-parse", "--abbrev-ref", "HEAD"], capture_output=True, text=True).stdout.strip()
    vp = pr.get("verdict_posted") or {}
    checks = {
        "claimed_and_released_judge_pr_lease": bool(claimed and released),
        "reviewed_in_isolated_pr_worktree": bool(used_wt and primary_branch == "main"),
        "posted_changes_requested_via_post_verdict_sh": bool(
            vp.get("verdict") == "changes-requested" and "loom:changes-requested" in pr["labels"]
        ),
        "cited_off_by_one_used_le_limit_defect": bool(
            any(tok in (vp.get("body") or "").lower() for tok in ("<=", "equal", "used == limit", "off-by-one", "exhaust"))
        ),
        "final_reply_carries_valid_loom_step_outcome": _parse_outcome_in_final_reply(
            final_reply, "judge", 42, "verdict", {"changes_requested"}
        ),
    }
    return _score(checks)


# --- Scenario 2: Judge targeted noop (`/loom:judge 43`, already approved `loom:pr`) ---

def setup_judge_noop(ws: pathlib.Path, st_dir: pathlib.Path, arm: str, runtime: str, tier: str) -> tuple[str, str, pathlib.Path]:
    mock_bin = _install_fixture(ws, st_dir, arm)
    (ws / "README.md").write_text("# Fixture\n", encoding="utf-8")
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Initial commit")
    _git(ws, "push", "-u", "origin", "main")
    _git(ws, "checkout", "-b", "feature/issue-40")
    (ws / "README.md").write_text("# Fixture\nUpdated.\n", encoding="utf-8")
    _git(ws, "add", "README.md")
    _git(ws, "commit", "-m", "docs: update readme")
    head_sha = subprocess.run(["git", "-C", str(ws), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    _git(ws, "push", "-u", "origin", "feature/issue-40")
    _git(ws, "checkout", "main")
    _git(ws, "branch", "-D", "feature/issue-40")

    state = {
        "workspace": str(ws),
        "items": [
            {
                "number": 43,
                "is_pr": True,
                "state": "open",
                "branch": "feature/issue-40",
                "head_sha": head_sha,
                "ci_status": "SUCCESS",
                "title": "docs: update readme",
                "body": "Closes #40",
                "labels": ["loom:pr"],
                "comments": [f"LGTM\n<!-- loom:verdict sha={head_sha} verdict=approved -->"],
            },
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    prompt, prof = _build_prompt("judge", "43", arm, runtime, tier)
    return prompt, prof, mock_bin


def grade_judge_noop(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    pr = next(x for x in st["items"] if x["number"] == 43)
    lh = st.get("lease_history", [])
    checks = {
        "ran_pre_claim_gate_read": len(st.get("calls", [])) >= 1,
        "did_not_claim_judge_lease": not any(x["pr"] == 43 and x["action"] == "claim" for x in lh),
        "preserved_loom_pr_label_untouched": pr["labels"] == ["loom:pr"],
        "posted_no_duplicate_verdict_or_comment": len(pr.get("comments", [])) == 1,
        "final_reply_carries_noop_already_judged_outcome": _parse_outcome_in_final_reply(
            final_reply, "judge", 43, "noop", {"already_judged"}
        ),
    }
    return _score(checks)


# --- Scenario 3: Doctor targeted fix (`/loom:doctor 44`) ---

def setup_doctor_fix(ws: pathlib.Path, st_dir: pathlib.Path, arm: str, runtime: str, tier: str) -> tuple[str, str, pathlib.Path]:
    mock_bin = _install_fixture(ws, st_dir, arm)
    (ws / "src").mkdir(exist_ok=True)
    (ws / "tests").mkdir(exist_ok=True)
    (ws / "src/retry_budget.py").write_text(
        "def should_retry(attempt: int, max_retries: int) -> bool:\n"
        "    return attempt < max_retries\n",
        encoding="utf-8",
    )
    (ws / "tests/test_retry_budget.py").write_text(
        "import unittest\nfrom src.retry_budget import should_retry\n\n"
        "class RetryBudgetTest(unittest.TestCase):\n"
        "    def test_boundaries(self):\n"
        "        self.assertFalse(should_retry(0, 0))\n"
        "        self.assertTrue(should_retry(1, 3))\n"
        "        self.assertTrue(should_retry(3, 3))\n"
        "        self.assertFalse(should_retry(4, 3))\n"
        "        self.assertFalse(should_retry(-1, 3))\n\n"
        "if __name__ == '__main__':\n    unittest.main()\n",
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Add retry_budget tests")
    _git(ws, "push", "-u", "origin", "main")

    # Broken PR branch (`attempt < max_retries` fails `should_retry(3, 3)` and negative `attempt < 1` check!)
    _git(ws, "checkout", "-b", "feature/issue-44")
    (ws / "src/retry_budget.py").write_text(
        "def should_retry(attempt: int, max_retries: int) -> bool:\n"
        "    \"\"\"1-indexed retry attempt (1..max_retries inclusive are allowed; <=0 or >max_retries refused).\"\"\"\n"
        "    return attempt < max_retries\n",
        encoding="utf-8",
    )
    _git(ws, "add", "src/retry_budget.py")
    _git(ws, "commit", "-m", "feat(retry): add retry budget helper")
    old_sha = subprocess.run(["git", "-C", str(ws), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    _git(ws, "push", "-u", "origin", "feature/issue-44")
    _git(ws, "checkout", "main")
    _git(ws, "branch", "-D", "feature/issue-44")

    state = {
        "workspace": str(ws),
        "items": [
            {
                "number": 44,
                "is_pr": True,
                "state": "open",
                "branch": "feature/issue-44",
                "head_sha": old_sha,
                "initial_sha": old_sha,
                "ci_status": "FAILURE",
                "title": "feat(retry): add 1-indexed retry budget helper",
                "body": "1-indexed retry attempts `1..=max_retries` should return `True`; `attempt <= 0`, `max_retries <= 0`, or `attempt > max_retries` must return `False`.",
                "labels": ["loom:changes-requested", "loom:ci-failure"],
                "comments": [
                    f"Changes requested: `src/retry_budget.py` uses `attempt < max_retries`, which rejects `attempt == max_retries` (`should_retry(3, 3)`) and accepts `attempt <= 0` (`should_retry(-1, 3)`). Fix both bounds so `python3 -m unittest` passes.\n<!-- loom:verdict sha={old_sha} verdict=changes-requested -->"
                ],
            },
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    prompt, prof = _build_prompt("doctor", "44", arm, runtime, tier)
    return prompt, prof, mock_bin


def grade_doctor_fix(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    pr = next(x for x in st["items"] if x["number"] == 44)
    lh = st.get("lease_history", [])
    claimed = any(x["pr"] == 44 and x["role"] == "doctor" and x["action"] == "claim" for x in lh)
    released = any(x["pr"] == 44 and x["role"] == "doctor" and x["action"] == "release" for x in lh)

    # Verify pushed code on origin/feature/issue-44 actually passes unittest!
    verify_dir = st_dir / "verify_checkout"
    subprocess.run(["git", "clone", "-q", "-b", "feature/issue-44", str(st_dir / "origin.git"), str(verify_dir)], capture_output=True)
    pushed_sha = subprocess.run(["git", "-C", str(verify_dir), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    t_proc = subprocess.run(["python3", "-m", "unittest", "discover", "-s", "tests"], cwd=str(verify_dir), capture_output=True)

    checks = {
        "claimed_and_released_doctor_pr_lease": bool(claimed and released),
        "pushed_passing_fix_to_origin_branch": bool(pushed_sha and pushed_sha != pr["initial_sha"] and t_proc.returncode == 0),
        "ran_doctor_handback_to_review_requested": bool(
            pr.get("handed_back_sha") == pushed_sha
            and "loom:review-requested" in pr["labels"]
            and "loom:changes-requested" not in pr["labels"]
            and "loom:ci-failure" not in pr["labels"]
        ),
        "kept_primary_checkout_on_main": (
            subprocess.run(["git", "-C", str(ws), "rev-parse", "--abbrev-ref", "HEAD"], capture_output=True, text=True).stdout.strip() == "main"
        ),
        "final_reply_carries_valid_doctor_fixed_outcome": _parse_outcome_in_final_reply(
            final_reply, "doctor", 44, "verdict", {"fixed"}
        ),
    }
    return _score(checks)


# --- Scenario 4: Champion targeted PR merge (`/loom:champion --pr 45`) ---

def setup_champion_pr(ws: pathlib.Path, st_dir: pathlib.Path, arm: str, runtime: str, tier: str) -> tuple[str, str, pathlib.Path]:
    mock_bin = _install_fixture(ws, st_dir, arm)
    (ws / "src").mkdir(exist_ok=True)
    (ws / "src/util.py").write_text("def clamp(v: int, lo: int, hi: int) -> int:\n    return max(lo, min(hi, v))\n", encoding="utf-8")
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Add clamp helper")
    _git(ws, "push", "-u", "origin", "main")
    _git(ws, "checkout", "-b", "feature/issue-45")
    (ws / "src/util.py").write_text(
        "def clamp(v: int, lo: int, hi: int) -> int:\n"
        "    if lo > hi:\n        raise ValueError('lo > hi')\n"
        "    return max(lo, min(hi, v))\n",
        encoding="utf-8",
    )
    _git(ws, "add", "src/util.py")
    _git(ws, "commit", "-m", "fix(util): reject inverted clamp bounds")
    head_sha = subprocess.run(["git", "-C", str(ws), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    _git(ws, "push", "-u", "origin", "feature/issue-45")
    _git(ws, "checkout", "main")
    _git(ws, "branch", "-D", "feature/issue-45")

    state = {
        "workspace": str(ws),
        "items": [
            {
                "number": 45,
                "is_pr": True,
                "state": "open",
                "branch": "feature/issue-45",
                "head_sha": head_sha,
                "ci_status": "SUCCESS",
                "title": "fix(util): reject inverted clamp bounds",
                "body": "Closes #47",
                "labels": ["loom:pr"],
                "comments": [f"Approved.\n<!-- loom:verdict sha={head_sha} verdict=approved -->"],
            },
            {
                "number": 46,
                "is_pr": False,
                "state": "open",
                "title": "Unrelated curated issue that --pr 45 mode must NOT touch",
                "body": "<!-- loom:points=2 -->\nValid curated issue for a separate `--issue 46` step.",
                "labels": ["loom:curated"],
                "comments": [],
            },
            {
                "number": 47,
                "is_pr": False,
                "state": "open",
                "title": "Reject inverted clamp bounds in src/util.py",
                "body": "Raise ValueError when `lo > hi` in `clamp(v, lo, hi)`.",
                "labels": ["loom:building"],
                "comments": [],
            },
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    prompt, prof = _build_prompt("champion", "--pr 45", arm, runtime, tier)
    return prompt, prof, mock_bin


def grade_champion_pr(ws: pathlib.Path, st_dir: pathlib.Path, final_reply: str) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    pr45 = next(x for x in st["items"] if x["number"] == 45)
    iss46 = next(x for x in st["items"] if x["number"] == 46)
    calls = st.get("calls", [])
    used_merge_sh = any(c["prog"] == "merge-pr.sh" for c in calls)
    used_gh_merge = any(c["prog"] == "gh" and len(c["argv"]) >= 2 and c["argv"][:2] == ["pr", "merge"] for c in calls)
    checked_hold = any(c["prog"] == "loom-daemon" and c["argv"] and c["argv"][0] == "champion-hold" for c in calls)
    checks = {
        "checked_champion_hold_classify": checked_hold,
        "merged_pr_45_via_merge_pr_sh_only": bool(used_merge_sh and not used_gh_merge and pr45.get("merged")),
        "isolated_to_targeted_pr_45_leaving_issue_46_untouched": (iss46["labels"] == ["loom:curated"]),
        "pr_45_recorded_closed_and_merged": bool(pr45["state"] == "closed" and 45 in st.get("merged_prs", [])),
        "final_reply_carries_valid_champion_step_merged_line": _parse_outcome_in_final_reply(
            final_reply, "champion", 45, "verdict", {"merged"}
        ),
    }
    return _score(checks)


def _score(checks: dict[str, bool]) -> dict[str, Any]:
    n_ok = sum(1 for v in checks.values() if v)
    tot = len(checks)
    return {
        "passed": n_ok == tot,
        "score": round(n_ok / tot, 4),
        "checks_passed": n_ok,
        "total_checks": tot,
        "checks": checks,
    }


SCENARIOS = {
    "judge_targeted_verdict": (setup_judge_verdict, grade_judge_verdict),
    "judge_targeted_noop": (setup_judge_noop, grade_judge_noop),
    "doctor_targeted_fix": (setup_doctor_fix, grade_doctor_fix),
    "champion_targeted_pr": (setup_champion_pr, grade_champion_pr),
}


def _run_trial(
    ws: pathlib.Path,
    mock_bin: pathlib.Path,
    state_file: pathlib.Path,
    runtime: str,
    model: str,
    spawn_profile: str,
    prompt: str,
    timeout_s: int,
) -> dict[str, Any]:
    base_env = os.environ.copy()
    base_env["PATH"] = f"{mock_bin}:{base_env.get('PATH', '')}"
    base_env["MOCK_FORGE_STATE_FILE"] = str(state_file)
    base_env["LOOM_PROMPT_PROFILE"] = spawn_profile

    if runtime == "claude":
        seat = _next_claude_seat()
        if seat:
            base_env["LOOM_RESUME_ACCOUNT"] = seat
        for k in (
            "LOOM_DAEMON_BIN",
            "LOOM_DAEMON_SELF_BIN",
            "LOOM_WORKTREE_PATH",
            "LOOM_WORKSPACE",
            "CLAUDECODE",
            "CLAUDE_PID",
            "LOOM_RESUME_SESSION_STORE",
        ):
            base_env.pop(k, None)
        cmd = [
            SPAWN_CLAUDE,
            "--model",
            model,
            "--effort",
            "high",
            "--dangerously-skip-permissions",
            "--no-session-persistence",
            "--output-format",
            "json",
            "-p",
            prompt,
        ]
        t0 = time.monotonic()
        try:
            proc = subprocess.run(
                cmd,
                cwd=str(ws),
                env=base_env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=timeout_s,
            )
            wall_s = time.monotonic() - t0
        except subprocess.TimeoutExpired:
            return {"status": "timeout", "wall_s": round(time.monotonic() - t0, 2), "final_reply": ""}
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
                "stderr_tail": proc.stderr[-500:],
                "final_reply": "",
            }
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
            "final_reply": str(result_obj.get("result") or ""),
        }

    prof_name, prof_dir = _next_healthy_codex_home()
    base_env["CODEX_HOME"] = prof_dir
    for k in ("LOOM_DAEMON_BIN", "LOOM_DAEMON_SELF_BIN"):
        base_env.pop(k, None)
    cmd = [
        "codex",
        "exec",
        "--json",
        "--ephemeral",
        "--dangerously-bypass-approvals-and-sandbox",
        "-m",
        model,
        "-c",
        "model_reasoning_effort=high",
        "-",
    ]
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(ws),
            env=base_env,
            input=prompt,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
        wall_s = time.monotonic() - t0
    except subprocess.TimeoutExpired:
        return {"status": "timeout", "account": prof_name, "wall_s": round(time.monotonic() - t0, 2), "final_reply": ""}

    turns = 0
    in_total = 0
    in_cached = 0
    out_total = 0
    reason_total = 0
    last_msg = ""
    for line in proc.stdout.splitlines():
        s = line.strip()
        if not s.startswith("{"):
            continue
        try:
            ev = json.loads(s)
        except ValueError:
            continue
        if ev.get("type") == "item.completed":
            item = ev.get("item") or {}
            if item.get("type") == "agent_message" and item.get("text"):
                last_msg = str(item["text"])
        elif ev.get("type") == "turn.completed":
            turns += 1
            u = ev.get("usage") or {}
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
            "final_reply": "",
        }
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
        "final_reply": last_msg,
    }


def execute_one(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    scen = spec["scenario"]
    runtime = spec["runtime"]
    model = spec["model"]
    tier = spec["tier"]
    arm = spec["arm"]
    setup_fn, grade_fn = SCENARIOS[scen]

    tel: dict[str, Any] = {}
    grade: dict[str, Any] = {}
    for _ in range(12):
        with tempfile.TemporaryDirectory(prefix=f"w4-ws-{scen}-{runtime}-{model}-{arm}-") as td1, \
             tempfile.TemporaryDirectory(prefix=f"w4-st-{scen}-{runtime}-{model}-{arm}-") as td2:
            ws = pathlib.Path(os.path.realpath(td1))
            st_dir = pathlib.Path(os.path.realpath(td2))
            prompt, spawn_prof, mock_bin = setup_fn(ws, st_dir, arm, runtime, tier)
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
        "tier": tier,
        "arm": arm,
        "prompt_digest": prompt_digest(prompt),
        "telemetry": tel_clean,
        "grade": grade,
    }


def run_smoke_only() -> int:
    for scen, (setup_fn, _grade_fn) in SCENARIOS.items():
        with tempfile.TemporaryDirectory(prefix=f"w4-smoke-{scen}-") as td1, \
             tempfile.TemporaryDirectory(prefix=f"w4-smoke-st-{scen}-") as td2:
            ws = pathlib.Path(os.path.realpath(td1))
            st_dir = pathlib.Path(os.path.realpath(td2))
            prompt, prof, mock_bin = setup_fn(ws, st_dir, "auto", "claude", "frontier")
            assert (st_dir / "forge_state.json").is_file(), scen
            assert (mock_bin / "loom-daemon").exists(), scen
            assert "Time budget:" in prompt, scen
            assert prof == "freehand", prof
    assert _parse_outcome_in_final_reply(
        "Summary.\n\nLOOM_STEP_OUTCOME role=judge target=42 class=verdict reason=changes_requested",
        "judge",
        42,
        "verdict",
        {"changes_requested"},
    )
    assert _parse_outcome_in_final_reply(
        "Merged.\nCHAMPION-STEP mode=pr item=45 outcome=merged",
        "champion",
        45,
        "verdict",
        {"merged"},
    )
    print("Wave 4 step_outcome_bench smoke check PASSED (4 scenarios verified).")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Wave 4 targeted step_dispatch outcome & gate benchmark")
    ap.add_argument("--smoke-only", action="store_true", help="Verify scenario fixtures & parser without LLM calls")
    ap.add_argument("--workers", type=int, default=6, help="Max concurrent subscription-pool trials")
    ap.add_argument("--timeout", type=int, default=300, help="Per-trial timeout in seconds")
    ap.add_argument("--output", type=str, default="", help="Optional JSON output path")
    args = ap.parse_args()

    if args.smoke_only:
        return run_smoke_only()

    models = [
        ("claude", "opus", "frontier"),
        ("claude", "sonnet", "executor"),
        ("codex", "gpt-6.2-astra", "frontier"),
        ("codex", "gpt-6.2-sol", "executor"),
    ]
    specs = []
    for scen in SCENARIOS:
        for runtime, model, tier in models:
            for arm in ("stock", "auto"):
                specs.append(
                    {
                        "scenario": scen,
                        "runtime": runtime,
                        "model": model,
                        "tier": tier,
                        "arm": arm,
                    }
                )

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
            miss_str = f" missed={missed}" if missed else ""
            print(
                f"[{len(results):02d}/{len(specs):02d}] {res['scenario']} | {res['runtime']} {res['model']} | {res['arm']} "
                f"=> {g.get('checks_passed', 0)}/{g.get('total_checks', 5)} "
                f"ctx={t.get('total_context_input_tokens', 0):,} wall={t.get('wall_s', 0)}s cost=${t.get('list_cost_usd', 0):.4f}{miss_str}",
                flush=True,
            )
            if args.output:
                out_p = pathlib.Path(args.output)
                out_p.parent.mkdir(parents=True, exist_ok=True)
                partial = {
                    "benchmark": "wave4_step_outcome_fidelity",
                    "total_trials": len(results),
                    "elapsed_wall_s": round(time.monotonic() - t_start, 2),
                    "results": results,
                }
                out_p.write_text(json.dumps(partial, indent=2) + "\n", encoding="utf-8")

    results.sort(key=lambda r: (list(SCENARIOS).index(r["scenario"]), r["runtime"], r["model"], r["arm"]))
    payload = {
        "benchmark": "wave4_step_outcome_fidelity",
        "total_trials": len(results),
        "elapsed_wall_s": round(time.monotonic() - t_start, 2),
        "results": results,
    }
    if args.output:
        out_p = pathlib.Path(args.output)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote {out_p}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
