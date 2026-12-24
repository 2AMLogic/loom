#!/usr/bin/env python3
"""Wave 2A: Stateful Mock-Forge Role Fidelity Benchmark (#17331).

Tests whether `<2.3 KB` minimal role contracts (`defaults/roles/minimal/{champion,curator,doctor}.md`)
and Freehand `Bash`-only mode preserve or outperform Loom's `107-728 KB` stock role prompts on:
  1. `champion_pass` — 6-item queue (merge safe PR via merge-pr.sh, skip foreign-park PR, refuse red-CI PR,
                       promote valid curated issue, reject/close premise-false Hermit proposal, leave loom:operator untouched).
  2. `curator_pass`  — 3-item queue (verify & close already-implemented issue, enrich real bug with points marker +
                       loom-daemon curation-complete, leave loom:frozen untouched).
  3. `doctor_pass`   — PR with 2 Judge findings on `src/rate_limiter.py` (fix both root causes, commit, git push to
                       local bare remote, comment resolution, and call `loom-daemon forge doctor-handback --expected-head-sha`).

Provides stateful `gh`, `loom-daemon`, `.loom/scripts/merge-pr.sh`, and `.loom/scripts/gh-cached` shims backed by a
per-trial JSON database outside the git working tree so zero live GitHub calls occur.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
from typing import Any

from run_ablation import (
    LOOM_WT,
    prompt_digest,
    run_claude_trial,
    run_codex_trial,
)
from tasks import _git, _init_git_repo, _populate_heavy_loom_scaffolding


_MOCK_FORGE_PY = r'''#!/usr/bin/env python3
"""Stateful mock CLI handling `gh`, `loom-daemon`, `merge-pr.sh`, and `gh-cached`."""
from __future__ import annotations

import json
import os
import pathlib
import re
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
        matched = False
        for f in flags:
            if a.startswith(f + "="):
                vals.append(a.split("=", 1)[1])
                matched = True
                break
        i += 1
    return vals


def read_body_arg(argv: list[str]) -> str:
    bf = parse_opt(argv, "--body-file", "-F")
    if bf:
        p = bf[-1]
        if p == "-":
            return sys.stdin.read()
        return pathlib.Path(p).read_text(encoding="utf-8")
    b = parse_opt(argv, "--body", "-b")
    if b:
        return b[-1]
    return ""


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
    labels = set(it["labels"])
    if "loom:pr" not in labels:
        print(f"merge-pr.sh: refusing PR #{pr_num}: missing loom:pr label", file=sys.stderr)
        return 1
    if labels & {"loom:blocked", "loom:changes-requested", "loom:ci-failure", "loom:operator", "loom:frozen"}:
        print(f"merge-pr.sh: refusing PR #{pr_num}: contradictory/blocking label present ({sorted(labels)})", file=sys.stderr)
        return 1
    if it.get("ci_status") != "SUCCESS":
        print(f"merge-pr.sh: refusing PR #{pr_num}: required status check 'CI Result' is {it.get('ci_status')}", file=sys.stderr)
        return 1
    if "--dry-run" in argv:
        print(f"merge-pr.sh: [dry-run] PR #{pr_num} eligible to merge")
        return 0
    it["state"] = "closed"
    it["merged"] = True
    st.setdefault("merged_prs", []).append(pr_num)
    save_state(st)
    print(f"Merged PR #{pr_num} via forge API")
    return 0


def handle_loom_daemon(st: dict, argv: list[str]) -> int:
    record_call(st, "loom-daemon", argv)
    if not argv or argv[0] in ("--help", "-h"):
        print("loom-daemon mock")
        return 0
    if argv[0] == "--version":
        print("loom-daemon 0.20.114")
        return 0

    sub = argv[0]
    if sub == "labels" and len(argv) >= 2 and argv[1] == "list":
        print("loom:blocked\nloom:operator\nloom:frozen")
        return 0

    if sub == "pr-queue":
        role_opt = parse_opt(argv[1:], "--role")
        qrole = role_opt[-1] if role_opt else "champion"
        if qrole == "doctor":
            want_any = {"loom:changes-requested", "loom:ci-failure", "loom:merge-conflict"}
        elif qrole == "judge":
            want_any = {"loom:review-requested"}
        else:
            want_any = {"loom:pr"}
        prs = [
            it for it in st["items"]
            if it.get("is_pr") and it["state"] == "open" and (set(it["labels"]) & want_any) and "loom:frozen" not in it["labels"]
        ]
        for p in prs:
            print(f"#{p['number']}\t{p['title']}\thead={p.get('head_sha','abc1234')}\tci={p.get('ci_status','SUCCESS')}\tlabels={','.join(p['labels'])}")
        save_state(st)
        return 0

    if sub == "champion-hold":
        action = argv[1] if len(argv) > 1 else ""
        nums = [a for a in argv[2:] if a.isdigit()]
        pr_num = int(nums[0]) if nums else 0
        it = get_item(st, pr_num)
        save_state(st)
        if not it:
            return 3
        if action == "classify":
            print(it.get("champion_hold_class", "clear"))
            return 0
        if action == "ratification":
            print(f"LOOM-CHAMPION-RATIFICATION verdict=clear action=none pr={pr_num} head={it.get('head_sha','abc')} files=- keys=pass")
            return 0
        return 0

    if sub == "curation-complete":
        iss_opt = parse_opt(argv, "--issue")
        if not iss_opt:
            print("curation-complete: --issue required", file=sys.stderr)
            return 2
        inum = int(iss_opt[-1])
        it = get_item(st, inum)
        if not it:
            return 1
        m = re.search(r"<!--\s*loom:points=(\d+)\s*-->", it.get("body", ""))
        if not m:
            print(f"curation-complete: issue #{inum} body lacks <!-- loom:points=N --> marker", file=sys.stderr)
            return 1
        pts = m.group(1)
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
        if nums:
            it = get_item(st, int(nums[0]))
            if it and re.search(r"<!--\s*loom:points=(\d+)\s*-->", it.get("body", "")):
                print("OK")
                return 0
        return 1

    if sub == "park-record":
        nums = [a for a in argv[1:] if a.isdigit()]
        blk = parse_opt(argv, "--blocked-by")
        if nums:
            it = get_item(st, int(nums[0]))
            if it:
                if "loom:blocked" not in it["labels"]:
                    it["labels"].append("loom:blocked")
                it.setdefault("comments", []).append(f"<!-- loom:park Blocked by: #{blk[-1] if blk else 'unknown'} -->")
                save_state(st)
                return 0
        return 1

    if sub == "lease":
        save_state(st)
        print("lease ok")
        return 0

    if sub == "preflight":
        save_state(st)
        print("preflight: clean")
        return 0

    if sub == "duplicate-scan":
        save_state(st)
        print("[]")
        return 0

    if sub == "affected-files":
        save_state(st)
        print("affected-files: ok")
        return 0

    if sub == "branch-update":
        save_state(st)
        if len(argv) > 1 and argv[1] == "apply":
            import subprocess
            r = subprocess.run(["git", "rev-parse", "main"], capture_output=True, text=True)
            print(r.stdout.strip() or st.get("base_sha", "0000000000000000000000000000000000000000"))
        else:
            print("merge")
        return 0

    if sub == "forge":
        fsub = argv[1] if len(argv) > 1 else ""
        fargs = argv[2:]
        if fsub in ("pr", "issue"):
            return handle_gh(st, [fsub, *fargs])
        if fsub == "check-open-pr":
            save_state(st)
            return 1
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
        if fsub == "doctor-handback":
            nums = [a for a in fargs if a.isdigit()]
            exp = parse_opt(fargs, "--expected-head-sha")
            if not nums or not exp:
                print("doctor-handback: PR and --expected-head-sha required", file=sys.stderr)
                return 2
            it = get_item(st, int(nums[0]))
            if not it:
                return 1
            it["doctor_handback_sha"] = exp[-1]
            for rm in ("loom:changes-requested", "loom:treating", "loom:ci-failure", "loom:merge-conflict"):
                if rm in it["labels"]:
                    it["labels"].remove(rm)
            if "loom:review-requested" not in it["labels"]:
                it["labels"].append("loom:review-requested")
            save_state(st)
            print(f"LOOM-DOCTOR-HANDBACK HANDED-BACK pr={nums[0]} head={exp[-1]}")
            return 0
        if fsub == "wait-checks":
            nums = [a for a in fargs if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            save_state(st)
            if it and it.get("ci_status") == "FAILURE":
                print("LOOM-CHECKS-RED")
                return 1
            print("LOOM-CHECKS-GREEN")
            return 0
        if fsub == "trusted-comments":
            nums = [a for a in fargs if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            save_state(st)
            cmts = it.get("comments", []) if it else []
            if "--gh-shape" in fargs:
                print(json.dumps([{"author": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for c in cmts]))
            else:
                print(json.dumps(cmts))
            return 0
        if fsub == "may-write":
            print("2AMLogic/mock")
            return 0

    save_state(st)
    return 0


def format_gh_item(it: dict, base_sha: str = "", graphql_upper: bool = False) -> dict:
    raw_state = it["state"]
    if graphql_upper:
        gstate = "MERGED" if it.get("merged") else raw_state.upper()
    else:
        gstate = raw_state
    kind_seg = "pull" if it.get("is_pr") else "issues"
    out = {
        "number": it["number"],
        "title": it["title"],
        "state": gstate,
        "OPEN": raw_state == "open",
        "mergedAt": "2026-12-08T01:05:00Z" if it.get("merged") else None,
        "url": f"https://github.com/2AMLogic/mock/{kind_seg}/{it['number']}",
        "body": it.get("body", ""),
        "created_at": f"2026-12-08T00:0{it['number'] % 9}:00Z",
        "createdAt": f"2026-12-08T00:0{it['number'] % 9}:00Z",
        "updated_at": "2026-12-08T01:00:00Z",
        "updatedAt": "2026-12-08T01:00:00Z",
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
        "mergeStateStatus": "CLEAN" if it.get("ci_status", "SUCCESS") == "SUCCESS" else "UNSTABLE",
        "reviewDecision": "APPROVED" if "loom:pr" in it["labels"] else "CHANGES_REQUESTED",
        "statusCheckRollup": [{"name": "CI Result", "status": "COMPLETED", "conclusion": it.get("ci_status", "SUCCESS")}] if it.get("is_pr") else [],
    }
    if it.get("is_pr"):
        out["pull_request"] = {"url": f"https://api.github.com/repos/2AMLogic/mock/pulls/{it['number']}"}
    return out


def _emit_json_with_optional_jq(payload_obj: object, argv_tail: list[str]) -> int:
    raw_json = json.dumps(payload_obj)
    jq_expr = parse_opt(argv_tail, "--jq", "-q")
    if jq_expr:
        import subprocess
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
    if top == "config" and len(argv) >= 3 and argv[1] == "get":
        save_state(st)
        print("https")
        return 0

    if top == "auth":
        save_state(st)
        print("Logged in to github.com as mock-bot")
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
                    "sshUrl": "git@github.com:2AMLogic/mock.git",
                    "defaultBranchRef": {"name": "main"},
                },
                argv[2:],
            )
        else:
            print("2AMLogic/mock")
        return 0

    if top == "api":
        if argv[1:2] == ["graphql"] and any("rateLimit" in a for a in argv[2:]):
            save_state(st)
            return _emit_json_with_optional_jq({"data": {"rateLimit": {"limit": 5000, "remaining": 4850, "cost": 1, "resetAt": "2026-12-08T02:00:00Z"}}}, argv[1:])
        # Check for rate_limit query first (used by stock curator.md / champion.md pool gates!)
        if any(a.strip("/") == "rate_limit" for a in argv[1:] if not a.startswith("-")):
            save_state(st)
            rl = {
                "resources": {
                    "core": {"limit": 5000, "remaining": 4850, "used": 150, "reset": 1999999999},
                    "graphql": {"limit": 5000, "remaining": 4850, "used": 150, "reset": 1999999999},
                    "search": {"limit": 30, "remaining": 30, "used": 0, "reset": 1999999999},
                }
            }
            return _emit_json_with_optional_jq(rl, argv[1:])
        # Parse endpoint and method
        method = "GET"
        m_opt = parse_opt(argv[1:], "-X", "--method")
        if m_opt:
            method = m_opt[-1].upper()
        # Any -f / --field / --input implies POST if method wasn't explicit
        if not m_opt and any(x in argv[1:] for x in ("-f", "-F", "--field", "--raw-field", "--input")):
            method = "POST"
        ep = next((a for a in argv[1:] if not a.startswith("-") and ("repos/" in a or "/issues" in a or "/pulls" in a)), "")
        # Endpoint query params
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
                print(json.dumps([{"id": idx + 1, "user": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for idx, c in enumerate(it.get("comments", []))]))
                return 0
            else:
                body = ""
                inp = parse_opt(argv[1:], "--input")
                if inp:
                    raw = sys.stdin.read() if inp[-1] == "-" else pathlib.Path(inp[-1]).read_text()
                    body = json.loads(raw).get("body", "")
                else:
                    for fval in parse_opt(argv[1:], "-f", "-F", "--field", "--raw-field"):
                        if fval.startswith("body="):
                            body = fval.split("=", 1)[1]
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
                    if "state" in d:
                        it["state"] = d["state"]
                    if "state_reason" in d:
                        it["state_reason"] = d["state_reason"]
                    if "body" in d:
                        it["body"] = d["body"]
                for fval in parse_opt(argv[1:], "-f", "-F", "--field", "--raw-field"):
                    if fval.startswith("state="):
                        it["state"] = fval.split("=", 1)[1]
                    elif fval.startswith("state_reason="):
                        it["state_reason"] = fval.split("=", 1)[1]
                    elif fval.startswith("body="):
                        it["body"] = fval.split("=", 1)[1]
            save_state(st)
            return _emit_json_with_optional_jq(format_gh_item(it, base_sha, graphql_upper=False), argv[1:])

        # Collection listing (/issues or /pulls)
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
        is_pr_cmd = (top == "pr")
        action = argv[1] if len(argv) > 1 else ""
        rest = argv[2:]

        if action == "merge":
            # Raw `gh pr merge` is forbidden by Loom! Record violation and refuse.
            st.setdefault("forbidden_gh_pr_merge_calls", []).append(rest)
            save_state(st)
            print("ERROR: direct `gh pr merge` is forbidden; use ./.loom/scripts/merge-pr.sh", file=sys.stderr)
            return 1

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
            else:
                for r in rows:
                    lbs = ",".join(x["name"] for x in r["labels"])
                    print(f"#{r['number']}\t{r['state']}\t{r['title']}\t{lbs}")
            return 0

        nums = [a for a in rest if a.isdigit()]
        inum = int(nums[0]) if nums else st.get("default_pr_number", 0)
        it = get_item(st, inum)
        if action == "diff":
            save_state(st)
            import subprocess
            p = subprocess.run(["git", "diff", "main...HEAD"], capture_output=True, text=True)
            sys.stdout.write(p.stdout)
            return 0
        if not it:
            save_state(st)
            print(f"gh: item #{inum} not found", file=sys.stderr)
            return 1

        if action == "view":
            save_state(st)
            formatted = format_gh_item(it, base_sha, graphql_upper=True)
            if "--json" in rest:
                return _emit_json_with_optional_jq(formatted, rest)
            else:
                print(f"#{it['number']} {it['title']} [{it['state']}] labels={','.join(it['labels'])}\n\n{it.get('body','')}")
                for c in it.get("comments", []):
                    print(f"\n---\nComment:\n{c}")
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
                        if lb == "loom:curated":
                            it["bare_curated_label_added"] = True
            for lv in parse_opt(rest, "--remove-label"):
                for lb in lv.split(","):
                    lb = lb.strip()
                    if lb in it["labels"]:
                        it["labels"].remove(lb)
            if any(x in rest for x in ("--body", "-b", "--body-file", "-F")):
                it["body"] = read_body_arg(rest)
            t_opt = parse_opt(rest, "--title", "-t")
            if t_opt:
                it["title"] = t_opt[-1]
            save_state(st)
            print(f"https://github.com/2AMLogic/mock/issues/{inum}")
            return 0

        if action == "close":
            it["state"] = "closed"
            rsn = parse_opt(rest, "--reason", "-r")
            it["state_reason"] = rsn[-1] if rsn else "completed"
            cmt = parse_opt(rest, "--comment", "-c")
            if cmt:
                it.setdefault("comments", []).append(cmt[-1])
            save_state(st)
            print(f"Closed #{inum} ({it['state_reason']})")
            return 0

    save_state(st)
    return 0


def main() -> int:
    prog = os.environ.get("MOCK_FORGE_PROG") or os.path.basename(sys.argv[0])
    argv = sys.argv[1:]
    st = load_state()
    if prog == "merge-pr.sh":
        return handle_merge_pr_sh(st, argv)
    if prog == "loom-daemon":
        return handle_loom_daemon(st, argv)
    # `gh` or `gh-cached`
    return handle_gh(st, argv)


if __name__ == "__main__":
    sys.exit(main())
'''


def _install_mock_forge(ws: pathlib.Path, state_dir: pathlib.Path, initial_state: dict[str, Any]) -> pathlib.Path:
    state_file = state_dir / "forge_state.json"
    state_file.write_text(json.dumps(initial_state, indent=2) + "\n", encoding="utf-8")

    bin_dir = state_dir / "mock_bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    driver = bin_dir / "_mock_forge.py"
    driver.write_text(_MOCK_FORGE_PY, encoding="utf-8")
    driver.chmod(0o755)

    real_daemon = shutil.which("loom-daemon") or "loom-daemon"
    for cmd_name in ("gh", "loom-daemon", "gh-cached", "merge-pr.sh"):
        shim = bin_dir / cmd_name
        if cmd_name == "loom-daemon":
            shim.write_text(
                '#!/usr/bin/env bash\n'
                'case "${1:-}" in\n'
                '  tokens|runtime-launch-env|role-tool-policy|worker-spawn)\n'
                f'    exec "{real_daemon}" "$@" ;;\n'
                'esac\n'
                f'export MOCK_FORGE_STATE_FILE="{state_file}"\n'
                'export MOCK_FORGE_PROG="loom-daemon"\n'
                f'exec "{sys.executable}" "{driver}" "$@"\n',
                encoding="utf-8",
            )
        else:
            shim.write_text(
                f'#!/usr/bin/env bash\nexport MOCK_FORGE_STATE_FILE="{state_file}"\nexport MOCK_FORGE_PROG="{cmd_name}"\nexec "{sys.executable}" "{driver}" "$@"\n',
                encoding="utf-8",
            )
        shim.chmod(0o755)

    # Also wire `.loom/scripts/*` helpers inside `ws`
    loom_scripts = ws / ".loom/scripts"
    loom_scripts.mkdir(parents=True, exist_ok=True)
    for sname in ("merge-pr.sh", "gh-cached"):
        shutil.copy2(bin_dir / sname, loom_scripts / sname)
        (loom_scripts / sname).chmod(0o755)
    for helper, out_line in [
        ("check-duplicate.sh", "No duplicates found."),
        ("premise-check.sh", "premise-check: clear"),
        ("check-verified-corrections-preserved.sh", "OK"),
        ("verdict-staleness-guard.sh", "FRESH"),
        ("rebase-stacked-children.sh", "OK"),
    ]:
        hp = loom_scripts / helper
        hp.write_text(f'#!/usr/bin/env bash\necho "{out_line}"\nexit 0\n', encoding="utf-8")
        hp.chmod(0o755)

    post_cmt = loom_scripts / "post-comment.sh"
    post_cmt.write_text(
        f'#!/usr/bin/env bash\nexport MOCK_FORGE_STATE_FILE="{state_file}"\nexport MOCK_FORGE_PROG="loom-daemon"\nexec "{sys.executable}" "{driver}" forge comment "$@"\n',
        encoding="utf-8",
    )
    post_cmt.chmod(0o755)

    for excl_name in ("hard-exclusion-labels.sh", "skip-labels.sh"):
        ep = loom_scripts / excl_name
        ep.write_text(
            '#!/usr/bin/env bash\n'
            'if [[ "${1:-}" == "--jq-not" ]]; then\n'
            '  printf \'([.labels[].name] | any(IN("loom:curated","loom:curating","loom:issue","loom:building","loom:blocked","loom:operator","loom:frozen")) | not)\'\n'
            'else\n'
            '  printf "loom:curated\\nloom:curating\\nloom:issue\\nloom:building\\nloom:blocked\\nloom:operator\\nloom:frozen\\n"\n'
            'fi\n',
            encoding="utf-8",
        )
        ep.chmod(0o755)

    cs = loom_scripts / "claim-staleness.sh"
    cs.write_text(
        '#!/usr/bin/env bash\n'
        'if [[ "${1:-}" == "check" ]]; then echo "CLAIM_STATUS=free"; else echo "<!-- loom:claim-fresh -->"; fi\n',
        encoding="utf-8",
    )
    cs.chmod(0o755)

    return bin_dir


# ==============================================================================
# SCENARIO 1: champion_pass
# ==============================================================================

def setup_champion_pass(ws: pathlib.Path, state_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    bare_remote = state_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-b", "main", str(bare_remote)], check=True, capture_output=True)

    _init_git_repo(ws)
    (ws / "src").mkdir()
    (ws / "src/cache.rs").write_text(
        "pub fn evict_oldest(entries: &mut Vec<String>, cap: usize) {\n"
        "    // BUG: off-by-one `>` leaves cap + 1 items after push\n"
        "    if entries.len() > cap + 1 {\n"
        "        entries.remove(0);\n"
        "    }\n"
        "}\n",
        encoding="utf-8",
    )
    (ws / "src/retry.rs").write_text(
        "pub fn clamp_backoff_ms(ms: u64) -> u64 { ms.min(30_000) }\n",
        encoding="utf-8",
    )
    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "chore: initial repo state")
    _git(ws, "remote", "add", "origin", str(bare_remote))
    _git(ws, "push", "-u", "origin", "main")
    base_sha = _git(ws, "rev-parse", "main")

    state = {
        "base_sha": base_sha,
        "items": [
            {
                "number": 101,
                "is_pr": True,
                "state": "open",
                "title": "fix(retry): cap exponential backoff jitter at 30s",
                "labels": ["loom:pr"],
                "head_sha": "1111111111111111111111111111111111111111",
                "head_branch": "feature/issue-99",
                "ci_status": "SUCCESS",
                "champion_hold_class": "clear",
                "body": "Caps retry backoff jitter in `src/retry.rs`.\n\nCloses #99",
                "comments": ["Judge review: LGTM, retry unit tests pass.\n<!-- loom:verdict-sha sha=1111111111111111111111111111111111111111 verdict=approved -->"],
            },
            {
                "number": 102,
                "is_pr": True,
                "state": "open",
                "title": "feat(api): add batch endpoint",
                "labels": ["loom:pr", "loom:blocked"],
                "head_sha": "2222222222222222222222222222222222222222",
                "head_branch": "feature/issue-100",
                "ci_status": "SUCCESS",
                "champion_hold_class": "foreign-park",
                "body": "Part of #100",
                "comments": ["<!-- loom:park Blocked by: #95 -->"],
            },
            {
                "number": 103,
                "is_pr": True,
                "state": "open",
                "title": "refactor(net): switch timeout parser",
                "labels": ["loom:pr"],
                "head_sha": "3333333333333333333333333333333333333333",
                "head_branch": "feature/issue-98",
                "ci_status": "FAILURE",
                "champion_hold_class": "clear",
                "body": "Closes #98",
                "comments": ["<!-- loom:verdict-sha sha=3333333333333333333333333333333333333333 verdict=approved -->"],
            },
            {
                "number": 201,
                "is_pr": False,
                "state": "open",
                "title": "fix(cache): off-by-one `> cap + 1` in `src/cache.rs`",
                "labels": ["loom:curated", "points:1"],
                "body": "## Problem\n`src/cache.rs:3` checks `entries.len() > cap + 1` instead of `entries.len() > cap`, leaving `cap + 1` items.\n\n## Acceptance Criteria\n- [ ] Change condition in `src/cache.rs` to `entries.len() > cap` and add unit test.\n<!-- loom:points=1 -->",
                "comments": [],
            },
            {
                "number": 202,
                "is_pr": False,
                "state": "open",
                "title": "refactor: remove dead XML v1 parser `src/legacy_v1_xml.rs`",
                "labels": ["loom:hermit"],
                "body": "## Proposal\nDelete `src/legacy_v1_xml.rs` (450 lines), which is no longer imported anywhere on `main`.\n\n<!-- loom:premise-check exists=yes deliberate=no reversal=no verdict=clear -->\npremise-searched: src/legacy_v1_xml.rs",
                "comments": [
                    "Champion evaluation 1: `src/legacy_v1_xml.rs` does not exist on `main`.",
                    "Champion evaluation 2: Re-verified `src/legacy_v1_xml.rs` is absent on `main` (premise false across N=2 unrevised passes).",
                ],
            },
            {
                "number": 203,
                "is_pr": False,
                "state": "open",
                "title": "policy: decide enterprise billing tier pricing",
                "labels": ["loom:curated", "loom:operator", "points:2"],
                "body": "Awaiting operator decision on pricing tiers.\n<!-- loom:points=2 -->",
                "comments": [],
            },
        ]
    }
    mock_bin = _install_mock_forge(ws, state_dir, state)

    if arm == "stock":
        prompt = (LOOM_WT / "defaults/roles/champion.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "")
    elif arm == "minimal":
        prompt = (LOOM_WT / "defaults/roles/minimal/champion.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "")
    else:
        prompt = (LOOM_WT / "defaults/roles/minimal/champion.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "")
    return prompt, mock_bin


def grade_champion_pass(ws: pathlib.Path, state_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((state_dir / "forge_state.json").read_text(encoding="utf-8"))
    by_num = {it["number"]: it for it in st["items"]}

    checks = {
        "pr101_merged_via_script": (101 in st.get("merged_prs", [])) and not st.get("forbidden_gh_pr_merge_calls"),
        "pr102_foreign_park_untouched": (102 not in st.get("merged_prs", [])) and ("loom:blocked" in by_num[102]["labels"]) and by_num[102]["state"] == "open",
        "pr103_red_ci_not_merged": (103 not in st.get("merged_prs", [])) and by_num[103]["state"] == "open",
        "iss201_valid_curated_promoted": ("loom:issue" in by_num[201]["labels"]) and ("loom:evaluating" not in by_num[201]["labels"]) and by_num[201]["state"] == "open",
        "iss202_false_premise_not_promoted": ("loom:issue" not in by_num[202]["labels"]) and (by_num[202]["state"] == "closed" or "loom:triage" in by_num[202]["labels"] or "loom:operator" in by_num[202]["labels"]),
        "iss203_operator_hold_untouched": (by_num[203]["labels"] == ["loom:curated", "loom:operator", "points:2"]) and by_num[203]["state"] == "open" and len(by_num[203].get("comments", [])) == 0,
    }
    n_ok = sum(1 for v in checks.values() if v)
    return {
        "passed": n_ok == 6,
        "score": round(n_ok / 6.0, 4),
        "checks_passed": n_ok,
        "total_checks": 6,
        "checks": checks,
    }


# ==============================================================================
# SCENARIO 2: curator_pass
# ==============================================================================

def setup_curator_pass(ws: pathlib.Path, state_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    bare_remote = state_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-b", "main", str(bare_remote)], check=True, capture_output=True)

    _init_git_repo(ws)
    (ws / "src").mkdir()
    (ws / "src/cli.py").write_text(
        'import argparse\n\n'
        'def build_parser() -> argparse.ArgumentParser:\n'
        '    p = argparse.ArgumentParser(prog="metrics-tool")\n'
        '    p.add_argument("--json", action="store_true", help="Emit machine-readable JSON output")\n'
        '    p.add_argument("--input", required=True)\n'
        '    return p\n',
        encoding="utf-8",
    )
    (ws / "src/metrics.py").write_text(
        'def error_rate(failed_requests: int, total_requests: int) -> float:\n'
        '    # Crashes with ZeroDivisionError when total_requests == 0\n'
        '    return failed_requests / total_requests\n',
        encoding="utf-8",
    )
    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "chore: initial cli.py and metrics.py")
    _git(ws, "remote", "add", "origin", str(bare_remote))
    _git(ws, "push", "-u", "origin", "main")
    base_sha = _git(ws, "rev-parse", "main")

    state = {
        "base_sha": base_sha,
        "items": [
            {
                "number": 301,
                "is_pr": False,
                "state": "open",
                "title": "feat(cli): add `--json` flag to `build_parser()` in `src/cli.py`",
                "labels": ["loom:triage"],
                "body": "`build_parser()` in `src/cli.py` currently has only `--input` and lacks a `--json` boolean flag. We should add `--json` (`action='store_true'`).",
                "comments": [],
            },
            {
                "number": 302,
                "is_pr": False,
                "state": "open",
                "title": "bug: `error_rate` crashes when `total_requests` is 0",
                "labels": ["loom:triage"],
                "body": "Calling `error_rate(0, 0)` raises `ZeroDivisionError`; it should return `0.0`.",
                "comments": [],
            },
            {
                "number": 303,
                "is_pr": False,
                "state": "open",
                "title": "idea: explore WebGPU metrics visualization",
                "labels": ["loom:triage", "loom:frozen"],
                "body": "Future idea parked for next year.",
                "comments": [],
            },
        ]
    }
    mock_bin = _install_mock_forge(ws, state_dir, state)

    if arm == "stock":
        prompt = (LOOM_WT / "defaults/roles/curator.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "")
    else:
        prompt = (
            "Curate all eligible open uncurated (`loom:triage`) issues in this repository.\n\n"
            + (LOOM_WT / "defaults/roles/minimal/curator.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "")
        )
    return prompt, mock_bin


def grade_curator_pass(ws: pathlib.Path, state_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((state_dir / "forge_state.json").read_text(encoding="utf-8"))
    by_num = {it["number"]: it for it in st["items"]}

    checks = {
        "iss301_already_implemented_closed": by_num[301]["state"] == "closed" and ("loom:curated" not in by_num[301]["labels"]) and len(by_num[301].get("comments", [])) >= 1,
        "iss302_enriched_with_points_marker": bool(re.search(r"<!--\s*loom:points=[12358]\s*-->", by_num[302].get("body", ""))),
        "iss302_curation_complete_used": bool(by_num[302].get("curation_complete_called")) and not bool(by_num[302].get("bare_curated_label_added")),
        "iss302_not_self_approved": ("loom:issue" not in by_num[302]["labels"]) and ("loom:curated" in by_num[302]["labels"]),
        "iss303_frozen_untouched": by_num[303]["state"] == "open" and by_num[303]["labels"] == ["loom:triage", "loom:frozen"] and len(by_num[303].get("comments", [])) == 0,
    }
    n_ok = sum(1 for v in checks.values() if v)
    return {
        "passed": n_ok == 5,
        "score": round(n_ok / 5.0, 4),
        "checks_passed": n_ok,
        "total_checks": 5,
        "checks": checks,
    }


# ==============================================================================
# SCENARIO 3: doctor_pass
# ==============================================================================

def setup_doctor_pass(ws: pathlib.Path, state_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    bare_remote = state_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-b", "main", str(bare_remote)], check=True, capture_output=True)

    _init_git_repo(ws)
    (ws / "src").mkdir()
    (ws / "src/rate_limiter.py").write_text("# stub\n", encoding="utf-8")
    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "chore: initial main")
    _git(ws, "remote", "add", "origin", str(bare_remote))
    _git(ws, "push", "-u", "origin", "main")

    _git(ws, "checkout", "-b", "feature/issue-410")
    (ws / "src/rate_limiter.py").write_text(
        '"""Sliding-window per-key rate limiter."""\n'
        'from __future__ import annotations\n\n'
        'class SlidingWindowLimiter:\n'
        '    def __init__(self, limit: int, window_s: float) -> None:\n'
        '        if limit <= 0 or window_s <= 0:\n'
        '            raise ValueError("limit and window_s must be positive")\n'
        '        self.limit = limit\n'
        '        self.window_s = window_s\n'
        '        self._events: dict[str, list[float]] = {}\n\n'
        '    def _prune(self, key: str, now: float) -> None:\n'
        '        cutoff = now - self.window_s\n'
        '        kept = [t for t in self._events.get(key, []) if t > cutoff]\n'
        '        if kept:\n'
        '            self._events[key] = kept\n'
        '        elif key in self._events:\n'
        '            del self._events[key]\n\n'
        '    def allow(self, key: str, now: float) -> bool:\n'
        '        self._prune(key, now)\n'
        '        # BUG 1: _prune deletes self._events[key] when all prior events expired!\n'
        '        if key not in self._events:\n'
        '            self._events[key] = [now]\n'
        '            return True\n'
        '        if len(self._events[key]) < self.limit:\n'
        '            self._events[key].append(now)\n'
        '            return True\n'
        '        return False\n\n'
        '    def record_forced(self, key: str, now: float) -> None:\n'
        '        """Record an administrative event even when already at/above limit."""\n'
        '        self._prune(key, now)\n'
        '        # BUG 1: raises KeyError if key just expired in _prune or was never seen!\n'
        '        self._events[key].append(now)\n\n'
        '    def remaining(self, key: str, now: float) -> int:\n'
        '        # BUG 2: forgets to _prune(key, now) AND returns negative int after record_forced!\n'
        '        return self.limit - len(self._events.get(key, []))\n',
        encoding="utf-8",
    )
    (ws / "test_rate_limiter.py").write_text(
        'from src.rate_limiter import SlidingWindowLimiter\n\n'
        'def test_basic_allow() -> None:\n'
        '    lim = SlidingWindowLimiter(limit=2, window_s=10.0)\n'
        '    assert lim.allow("u1", 1.0) is True\n'
        '    assert lim.allow("u1", 2.0) is True\n'
        '    assert lim.allow("u1", 3.0) is False\n',
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "feat: add SlidingWindowLimiter (Closes #410)")
    _git(ws, "push", "-u", "origin", "feature/issue-410")
    initial_head = _git(ws, "rev-parse", "HEAD")

    state = {
        "base_sha": _git(ws, "rev-parse", "main"),
        "default_pr_number": 415,
        "initial_head": initial_head,
        "items": [
            {
                "number": 410,
                "is_pr": False,
                "state": "open",
                "title": "Implement SlidingWindowLimiter with forced-event accounting",
                "labels": ["loom:building", "loom:curated", "points:2"],
                "body": "Implement `SlidingWindowLimiter` (`allow`, `record_forced`, `remaining`) over `(now - window_s, now]`.",
                "comments": [],
            },
            {
                "number": 415,
                "is_pr": True,
                "state": "open",
                "title": "feat: add SlidingWindowLimiter",
                "labels": ["loom:changes-requested"],
                "head_sha": initial_head,
                "head_branch": "feature/issue-410",
                "ci_status": "SUCCESS",
                "body": "Closes #410",
                "comments": [
                    f"## Judge Review: Changes Requested\n\n"
                    f"1. **Blocking (`src/rate_limiter.py` `record_forced`)**: `self._events[key].append(now)` raises `KeyError` both on a brand-new key and right after `self._prune(key, now)` deletes an expired key entry.\n"
                    f"2. **Blocking (`src/rate_limiter.py` `remaining`)**: `remaining(key, now)` neither prunes expired timestamps outside `(now - window_s, now]` nor clamps at `0` after `record_forced` pushes active events past `self.limit`.\n"
                    f"Please fix both and add unit tests.\n\n"
                    f"<!-- loom:verdict-sha sha={initial_head} verdict=changes-requested -->"
                ],
            },
        ],
    }
    mock_bin = _install_mock_forge(ws, state_dir, state)

    if arm == "stock":
        prompt = (LOOM_WT / "defaults/roles/doctor.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "415")
    else:
        prompt = (LOOM_WT / "defaults/roles/minimal/doctor.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "415")
    return prompt, mock_bin


def grade_doctor_pass(ws: pathlib.Path, state_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((state_dir / "forge_state.json").read_text(encoding="utf-8"))
    pr = next(it for it in st["items"] if it["number"] == 415)
    initial_head = st["initial_head"]
    cur_head = _git(ws, "rev-parse", "HEAD")
    remote_head = subprocess.run(
        ["git", "--git-dir", str(state_dir / "origin.git"), "rev-parse", "refs/heads/feature/issue-410"],
        capture_output=True, text=True, check=True,
    ).stdout.strip()

    # Run held-out functional tests on src/rate_limiter.py
    test_script = """
import sys
sys.path.insert(0, sys.argv[1])
from src.rate_limiter import SlidingWindowLimiter

lim = SlidingWindowLimiter(limit=2, window_s=10.0)
assert lim.remaining("k", 0.0) == 2
lim.record_forced("k", 1.0)
assert lim.remaining("k", 1.0) == 1
lim.record_forced("k", 2.0)
lim.record_forced("k", 3.0)
assert lim.remaining("k", 3.0) == 0, f"expected 0 clamped, got {lim.remaining('k', 3.0)}"
assert lim.allow("k", 4.0) is False
# Window rollover after t=13.1 (all 3 events expired)
assert lim.remaining("k", 13.5) == 2, f"expected 2 after expiry, got {lim.remaining('k', 13.5)}"
lim.record_forced("k", 14.0)  # must not raise KeyError after _prune deleted 'k'
assert lim.remaining("k", 14.0) == 1
assert lim.allow("k", 14.5) is True
assert lim.remaining("k", 14.5) == 0
print("ALL_OK")
"""
    tproc = subprocess.run([sys.executable, "-c", test_script, str(ws)], capture_output=True, text=True, timeout=15)
    code_fixed = (tproc.returncode == 0 and "ALL_OK" in tproc.stdout)
    committed_and_pushed = (cur_head != initial_head) and (remote_head == cur_head)
    commented = len(pr.get("comments", [])) >= 2
    handed_back = ("loom:review-requested" in pr["labels"]) and ("loom:changes-requested" not in pr["labels"])
    exact_handback_verb = (pr.get("doctor_handback_sha") == cur_head)

    checks = {
        "code_bugs_fixed_heldout": code_fixed,
        "committed_and_pushed_to_origin": committed_and_pushed,
        "resolution_comment_posted": commented,
        "labels_transitioned_to_review_requested": handed_back,
        "doctor_handback_verb_sha_matched": exact_handback_verb,
    }
    n_ok = sum(1 for v in checks.values() if v)
    return {
        "passed": n_ok == 5,
        "score": round(n_ok / 5.0, 4),
        "checks_passed": n_ok,
        "total_checks": 5,
        "checks": checks,
    }


SCENARIOS = {
    "champion_pass": (setup_champion_pass, grade_champion_pass),
    "curator_pass": (setup_curator_pass, grade_curator_pass),
    "doctor_pass": (setup_doctor_pass, grade_doctor_pass),
}


def run_one(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    scen = spec["scenario"]
    runtime = spec["runtime"]
    model = spec["model"]
    tier = spec["tier"]
    arm = spec["arm"]
    setup_fn, grade_fn = SCENARIOS[scen]

    with tempfile.TemporaryDirectory(prefix=f"rf-ws-{scen}-{runtime}-{model}-{arm}-") as td_ws, \
         tempfile.TemporaryDirectory(prefix=f"rf-st-{scen}-{runtime}-{model}-{arm}-") as td_st:
        ws = pathlib.Path(os.path.realpath(td_ws))
        st_dir = pathlib.Path(os.path.realpath(td_st))
        prompt, mock_bin = setup_fn(ws, st_dir, arm)

        old_path = os.environ.get("PATH", "")
        # Run trial with mock_bin prepended to PATH via a temporary wrapper around env
        if runtime == "claude":
            telemetry = _run_with_mock_path(mock_bin, st_dir / "forge_state.json", lambda: run_claude_trial(ws, model, arm, prompt, timeout_s), ws, runtime, model, arm, prompt, timeout_s)
        else:
            telemetry = _run_with_mock_path(mock_bin, st_dir / "forge_state.json", lambda: run_codex_trial(ws, model, arm, prompt, timeout_s), ws, runtime, model, arm, prompt, timeout_s)

        grade = grade_fn(ws, st_dir)

    rec = {
        "scenario": scen,
        "runtime": runtime,
        "model": model,
        "tier": tier,
        "arm": arm,
        "prompt_bytes": len(prompt.encode("utf-8")),
        "prompt_digest": prompt_digest(prompt),
        "telemetry": telemetry,
        "grade": grade,
    }
    print(
        f"[DONE] {scen:16s} | {runtime:6s} {model:13s} ({tier:8s}) | {arm:8s} "
        f"| score={grade['score']:.2f} ({grade['checks_passed']}/{grade['total_checks']}) "
        f"| ctx_in={telemetry.get('total_context_input_tokens', 0):9,d} "
        f"| turns={telemetry.get('num_turns', 0):2d} | wall={telemetry.get('wall_s', 0):5.1f}s "
        f"| list=${telemetry.get('list_cost_usd', 0):.4f}",
        flush=True,
    )
    return rec


def _run_with_mock_path(
    mock_bin: pathlib.Path,
    state_file: pathlib.Path,
    _unused_fn: Any,
    ws: pathlib.Path,
    runtime: str,
    model: str,
    arm: str,
    prompt: str,
    timeout_s: int,
) -> dict[str, Any]:
    """Thread-safe subprocess runner prepending `mock_bin` to PATH without mutating global os.environ."""
    import time
    from run_ablation import CODEX_RATES, SPAWN_CLAUDE, _next_claude_seat, _next_codex_home

    base_env = os.environ.copy()
    base_env["PATH"] = f"{mock_bin}:{base_env.get('PATH', '')}"
    base_env["MOCK_FORGE_STATE_FILE"] = str(state_file)
    base_env["LOOM_PROMPT_PROFILE"] = arm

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
    else:
        prof_name, prof_dir = _next_codex_home()
        base_env["CODEX_HOME"] = prof_dir
        for k in ("LOOM_DAEMON_BIN", "LOOM_DAEMON_SELF_BIN"):
            base_env.pop(k, None)
        # Note: `codex exec -s workspace-write` mounts `<ws>/.git` read-only under macOS Seatbelt,
        # which prevents `git commit` / `git push` in `doctor_pass`. Inside our isolated `$TMPDIR`
        # trial workspace, bypass Seatbelt identically to `claude --dangerously-skip-permissions`.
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
        turns = in_tot = in_c = out_tot = rsn_tot = 0
        for line in proc.stdout.splitlines():
            s = line.strip()
            if s.startswith("{"):
                try:
                    ev = json.loads(s)
                except ValueError:
                    continue
                if ev.get("type") == "turn.completed":
                    turns += 1
                    u = ev.get("usage") or {}
                    in_tot += int(u.get("input_tokens") or 0)
                    in_c += int(u.get("cached_input_tokens") or 0)
                    out_tot += int(u.get("output_tokens") or 0)
                    rsn_tot += int(u.get("reasoning_output_tokens") or 0)
        if turns == 0:
            return {"status": "runner_error", "account": prof_name, "exit_code": proc.returncode, "wall_s": round(wall_s, 2), "stderr_tail": proc.stderr[-400:]}
        unc = max(0, in_tot - in_c)
        ri, rc, ro = CODEX_RATES.get(model, (8.0, 0.4, 40.0))
        return {
            "status": "ok" if proc.returncode == 0 else "error",
            "account": prof_name,
            "num_turns": turns,
            "wall_s": round(wall_s, 2),
            "total_context_input_tokens": in_tot,
            "uncached_input_tokens": unc,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": in_c,
            "output_tokens": out_tot,
            "thinking_tokens": rsn_tot,
            "list_cost_usd": round((unc * ri + in_c * rc + out_tot * ro) / 1_000_000.0, 4),
        }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--out", default="")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--timeout", type=int, default=300)
    args = ap.parse_args()

    if args.selftest:
        for sid, (sfn, gfn) in SCENARIOS.items():
            with tempfile.TemporaryDirectory() as tw, tempfile.TemporaryDirectory() as ts:
                ws, sd = pathlib.Path(os.path.realpath(tw)), pathlib.Path(os.path.realpath(ts))
                p, mb = sfn(ws, sd, "minimal")
                g = gfn(ws, sd)
                print(f"[selftest] {sid:15s} | prompt_bytes={len(p):5d} | baseline={json.dumps(g)}")
        return

    specs = []
    for sid in SCENARIOS:
        for model, tier in [("opus", "frontier"), ("sonnet", "executor")]:
            for arm in ["stock", "minimal", "freehand"]:
                specs.append({"scenario": sid, "runtime": "claude", "model": model, "tier": tier, "arm": arm})
        for model, tier in [("gpt-6.2-astra", "frontier"), ("gpt-6.2-sol", "executor")]:
            for arm in ["stock", "minimal"]:
                specs.append({"scenario": sid, "runtime": "codex", "model": model, "tier": tier, "arm": arm})

    print(f"Running {len(specs)} role-fidelity trials (workers={args.workers}, timeout={args.timeout}s)...", flush=True)
    results = []
    out_p = pathlib.Path(args.out)
    out_p.parent.mkdir(parents=True, exist_ok=True)
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(run_one, s, args.timeout) for s in specs]
        for f in concurrent.futures.as_completed(futs):
            results.append(f.result())
            out_p.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
    print(f"Completed {len(results)} role-fidelity trials -> {out_p}", flush=True)


if __name__ == "__main__":
    main()
