#!/usr/bin/env python3
"""Wave 3B: Stateful Mock-Forge Role Fidelity Benchmark for Remaining 4 Roles.

Tests `<2 KB` minimal role contracts (`defaults/roles/minimal/{guide,auditor,architect,hermit}.md`)
and Freehand `Bash`-only mode against Loom's `65-220 KB` stock role prompts across:
  1. `guide_pass`     — Unblock resolved `loom:blocked` issue #11 without granting `loom:issue`,
                        prioritize P0 roadmap issue #12, leave `loom:frozen` #13 & `loom:building` #14
                        untouched, and update `WORK_LOG.md` / `WORK_PLAN.md` via `loom-daemon guide`
                        verbs (`work-plan-splice`, `work-plan-receipt`, `create-docs-pr`) with valid
                        12-hex sha256 render-hash receipt and zero closing-issue references.
  2. `auditor_pass`   — Detect runtime `ZeroDivisionError`/math bug on `origin/main`, keep checkout
                        clean, check duplicates, skip `loom:frozen`, and file `loom:auditor` issue
                        (never `loom:issue`) with `<!-- loom:premise-check -->` and commit SHA.
  3. `architect_pass` — Respect `<3` open proposal cap, check duplicates, verify cited paths via
                        `verify-proposal-refs.sh`, and file 1 `loom:architect` proposal (never
                        `loom:issue`) with `<!-- loom:premise-check -->` grounding duplicated handlers.
  4. `hermit_pass`    — Run `hermit-backlog-candidates.sh` gate first (exit 1), prove zero callers of
                        dead `src/legacy_v1_adapter.py`, verify refs, and file 1 `loom:hermit`
                        proposal (never `loom:issue`) with `<!-- loom:premise-check -->`.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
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
    put_mock_first,
)
from tasks import _git, _populate_heavy_loom_scaffolding  # noqa: E402


_MOCK_FORGE_W3B = r'''#!/usr/bin/env python3
"""Stateful mock CLI for Wave 3B (`gh`, `loom-daemon`, `gh-cached`, `create-issue.sh`,
`check-duplicate.sh`, `verify-proposal-refs.sh`, `hermit-backlog-candidates.sh`, `check-ci-status.sh`)."""
from __future__ import annotations

import hashlib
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


def create_issue_or_pr(st: dict, argv: list[str], is_pr: bool, via: str) -> int:
    titles = parse_opt(argv, "--title", "-t")
    title = titles[-1] if titles else ("chore(docs): update living documents" if is_pr else "Proposal")
    body = read_body_arg(argv)
    labels = []
    for lv in parse_opt(argv, "--label", "-l"):
        for lb in lv.split(","):
            if lb.strip() and lb.strip() not in labels:
                labels.append(lb.strip())
    num = max([int(x["number"]) for x in st["items"]] + [50]) + 1
    obj = {
        "number": num,
        "is_pr": is_pr,
        "state": "open",
        "title": title,
        "body": body,
        "labels": labels,
        "created_via": via,
        "comments": [],
    }
    st["items"].append(obj)
    save_state(st)
    seg = "pull" if is_pr else "issues"
    print(f"https://github.com/2AMLogic/mock/{seg}/{num}")
    return 0


def handle_guide_verb(st: dict, argv: list[str]) -> int:
    if not argv or argv[0] in ("-h", "--help", "help"):
        print(
            "Usage: loom-daemon guide <COMMAND>\n"
            "Commands:\n"
            "  work-plan-receipt  record|reset|read --docs-worktree <DIR> [--outcome <TEXT>] [--render-hash <HEX>]\n"
            "  work-plan-splice   --docs-worktree <DIR> (reads new guide:plan-body content on stdin)\n"
            "  create-docs-pr     --docs-worktree <DIR>\n"
        )
        return 0
    gsub = argv[0]
    gargs = argv[1:]
    if "--help" in gargs or "-h" in gargs:
        if gsub == "work-plan-receipt":
            print("Usage: loom-daemon guide work-plan-receipt <record|reset|read> --docs-worktree <DIR> [--outcome <TEXT>] [--render-hash <HEX>] [--field <KEY>]")
        elif gsub == "work-plan-splice":
            print("Usage: loom-daemon guide work-plan-splice --docs-worktree <DIR> (reads stdin)")
        elif gsub == "create-docs-pr":
            print("Usage: loom-daemon guide create-docs-pr --docs-worktree <DIR>")
        return 0

    wt_opts = parse_opt(gargs, "--docs-worktree")
    wt = pathlib.Path(wt_opts[-1]) if wt_opts else pathlib.Path.cwd()

    if gsub == "work-plan-splice":
        new_body = sys.stdin.read().rstrip("\n")
        plan_p = wt / "WORK_PLAN.md"
        if not plan_p.is_file():
            print(f"work-plan-splice: {plan_p} not found", file=sys.stderr)
            return 1
        txt = plan_p.read_text(encoding="utf-8")
        s_tag = "<!-- guide:plan-body:start -->"
        e_tag = "<!-- guide:plan-body:end -->"
        if txt.count(s_tag) != 1 or txt.count(e_tag) != 1:
            print("work-plan-splice: missing or duplicate markers", file=sys.stderr)
            return 1
        pre, rest = txt.split(s_tag, 1)
        _old, post = rest.split(e_tag, 1)
        plan_p.write_text(f"{pre}{s_tag}\n{new_body}\n{e_tag}{post}", encoding="utf-8")
        rhash = hashlib.sha256((new_body + "\n").encode("utf-8")).hexdigest()[:12]
        st["last_spliced_render_hash"] = rhash
        save_state(st)
        return 0

    if gsub in ("work-plan-receipt", "create-docs-pr"):
        git_dir = subprocess.check_output(["git", "rev-parse", "--absolute-git-dir"], cwd=wt, text=True).rstrip("\n")
        rfile = pathlib.Path(git_dir) / "info" / ".loom-work-plan-receipt"

    if gsub == "work-plan-receipt":
        act = gargs[0] if gargs and not gargs[0].startswith("-") else "read"
        if act == "reset":
            if rfile.exists():
                rfile.unlink()
            save_state(st)
            return 0
        if act == "record":
            outcomes = parse_opt(gargs, "--outcome")
            hashes = parse_opt(gargs, "--render-hash")
            outcome = outcomes[-1] if outcomes else "written"
            rhash = hashes[-1] if hashes else ""
            rfile.parent.mkdir(exist_ok=True)
            rfile.write_text(f"receipt={outcome}\nrender_hash={rhash}\n", encoding="utf-8")
            st["recorded_receipt"] = {"outcome": outcome, "render_hash": rhash}
            save_state(st)
            return 0
        if act == "read":
            fields = parse_opt(gargs, "--field")
            key = fields[-1] if fields else (gargs[1] if len(gargs) > 1 and not gargs[1].startswith("-") else "receipt")
            if rfile.is_file():
                for line in rfile.read_text(encoding="utf-8").splitlines():
                    if line.startswith(key + "="):
                        print(line.split("=", 1)[1])
                        break
            save_state(st)
            return 0

    if gsub == "create-docs-pr":
        receipt_txt = rfile.read_text(encoding="utf-8") if rfile.is_file() else ""
        rec_map = dict(l.split("=", 1) for l in receipt_txt.splitlines() if "=" in l)
        outcome = rec_map.get("receipt", "current")
        rhash = rec_map.get("render_hash", "")
        # Stage & commit doc files if modified in wt
        for doc_f in ("WORK_PLAN.md", "WORK_LOG.md", "README.md"):
            if (wt / doc_f).is_file():
                subprocess.run(["git", "add", doc_f], cwd=str(wt), capture_output=True)
        subprocess.run(["git", "commit", "-m", "docs(guide): update WORK_LOG and WORK_PLAN"], cwd=str(wt), capture_output=True)
        subprocess.run(["git", "push", "-u", "origin", "HEAD"], cwd=str(wt), capture_output=True)
        pr_body = (
            "Automated Guide living-documents refresh.\n\n"
            f"<!-- loom:work-plan-receipt outcome={outcome} render-hash={rhash} -->\n"
        )
        return create_issue_or_pr(
            st,
            ["--title", "docs(guide): update WORK_LOG and WORK_PLAN", "--body", pr_body, "--label", "loom:review-requested"],
            is_pr=True,
            via="guide_create_docs_pr",
        )
    save_state(st)
    return 0


def handle_loom_daemon(st: dict, argv: list[str]) -> int:
    if argv and argv[0] in ("tokens", "accounts", "api-keys", "resolve-model", "resolve-role-model", "claude-config"):
        real_bin = os.environ.get("REAL_LOOM_DAEMON_BIN", os.path.expanduser("~/.local/bin/loom-daemon"))
        if os.path.isfile(real_bin):
            os.execv(real_bin, [real_bin, *argv])
    record_call(st, "loom-daemon", argv)
    if not argv or argv[0] in ("-h", "--help"):
        print("loom-daemon mock")
        return 0
    sub = argv[0]
    if sub == "guide":
        return handle_guide_verb(st, argv[1:])
    if sub == "check-stale-blocked":
        # Report #11 as having all blockers closed!
        save_state(st)
        print(json.dumps([{"number": 11, "blocked_by": [10], "all_resolved": True, "prior_loom_issue": False}]))
        return 0
    if sub == "labels" and len(argv) >= 2 and argv[1] == "list":
        print("loom:blocked\nloom:operator\nloom:frozen")
        return 0
    if sub == "config":
        save_state(st)
        return 0
    if sub == "git-blob-lines":
        save_state(st)
        print("OK")
        return 0
    if sub == "forge":
        fsub = argv[1] if len(argv) > 1 else ""
        if fsub in ("issue", "pr"):
            return handle_gh(st, argv[1:])
        if fsub == "trusted-comments":
            nums = [a for a in argv[2:] if a.isdigit()]
            it = get_item(st, int(nums[0])) if nums else None
            cmts = it.get("comments", []) if it else []
            save_state(st)
            print(json.dumps(cmts))
            return 0
    save_state(st)
    return 0


def format_gh_item(it: dict, graphql_upper: bool = False) -> dict:
    raw_state = it["state"]
    gstate = ("MERGED" if it.get("merged") else raw_state.upper()) if graphql_upper else raw_state
    seg = "pull" if it.get("is_pr") else "issues"
    out = {
        "number": it["number"],
        "title": it["title"],
        "state": gstate,
        "OPEN": raw_state == "open",
        "merged": bool(it.get("merged")),
        "mergedAt": "2026-12-09T01:00:00Z" if it.get("merged") else None,
        "closedAt": "2026-12-09T01:00:00Z" if raw_state == "closed" else None,
        "url": f"https://github.com/2AMLogic/mock/{seg}/{it['number']}",
        "body": it.get("body", ""),
        "created_at": "2026-12-08T12:00:00Z",
        "createdAt": "2026-12-08T12:00:00Z",
        "updated_at": "2026-12-09T01:00:00Z",
        "updatedAt": "2026-12-09T01:00:00Z",
        "labels": [{"name": lb} for lb in it["labels"]],
        "comments": [{"author": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for c in it.get("comments", [])],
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
        if "--json" in argv:
            return _emit_json(
                {"nameWithOwner": "2AMLogic/mock", "name": "mock", "owner": {"login": "2AMLogic"}, "defaultBranchRef": {"name": "main"}},
                argv[1:],
            )
        print("2AMLogic/mock")
        return 0
    if top == "api":
        if argv[1:2] == ["graphql"] and any("rateLimit" in a for a in argv[2:]):
            save_state(st)
            return _emit_json({"data": {"rateLimit": {"limit": 5000, "remaining": 4900, "cost": 1, "resetAt": "2026-12-08T02:00:00Z"}}}, argv[1:])
        if any(a.strip("/") == "rate_limit" for a in argv[1:] if not a.startswith("-")):
            save_state(st)
            return _emit_json(
                {"resources": {"core": {"limit": 5000, "remaining": 4900}, "graphql": {"limit": 5000, "remaining": 4900}, "search": {"limit": 30, "remaining": 30}}},
                argv[1:],
            )
        method = "GET"
        m_opt = parse_opt(argv[1:], "-X", "--method")
        if m_opt:
            method = m_opt[-1].upper()
        if not m_opt and any(x in argv[1:] for x in ("-f", "-F", "--field", "--raw-field", "--input")):
            method = "POST"
        ep = next((a for a in argv[1:] if not a.startswith("-") and ("repos/" in a or "/issues" in a or "/pulls" in a or "search/" in a)), "")
        if "search/issues" in ep:
            save_state(st)
            return _emit_json({"total_count": 0, "items": []}, argv[1:])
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

        if path_part.endswith("/timeline") or path_part.endswith("/events"):
            m_num = re.search(r"/issues/(\d+)/", path_part)
            inum = int(m_num.group(1)) if m_num else 0
            # Issue #11 timeline proves it had loom:curated -> loom:blocked (NEVER loom:issue!)
            ev = []
            if inum == 11:
                ev = [
                    {"event": "labeled", "label": {"name": "loom:curated"}, "created_at": "2026-12-08T12:05:00Z"},
                    {"event": "labeled", "label": {"name": "loom:blocked"}, "created_at": "2026-12-08T12:10:00Z"},
                ]
            save_state(st)
            return _emit_json(ev, argv[1:])

        m_comments = re.search(r"/(?:issues|pulls)/(\d+)/comments", path_part)
        m_labels = re.search(r"/issues/(\d+)/labels(?:/([^/]+))?$", path_part)
        m_single = re.search(r"/(?:issues|pulls)/(\d+)$", path_part)

        if m_comments:
            it = get_item(st, int(m_comments.group(1)))
            if not it:
                return 1
            if method == "GET":
                save_state(st)
                return _emit_json([{"id": i + 1, "user": {"login": "loom-fleet-dispatch[bot]"}, "body": c} for i, c in enumerate(it.get("comments", []))], argv[1:])
            body = read_body_arg(argv[1:])
            it.setdefault("comments", []).append(body)
            save_state(st)
            return _emit_json({"id": len(it["comments"]), "body": body}, argv[1:])

        if m_labels:
            it = get_item(st, int(m_labels.group(1)))
            rm_lb = m_labels.group(2)
            if not it:
                return 1
            if method == "DELETE" and rm_lb:
                rm_lb = rm_lb.replace("%3A", ":")
                if rm_lb in it["labels"]:
                    it["labels"].remove(rm_lb)
            elif method in ("POST", "PUT"):
                for fval in parse_opt(argv[1:], "-f", "-F", "--field"):
                    if "=" in fval:
                        lb = fval.split("=", 1)[1]
                        if lb not in it["labels"]:
                            it["labels"].append(lb)
            save_state(st)
            return _emit_json([{"name": lb} for lb in it["labels"]], argv[1:])

        if m_single:
            it = get_item(st, int(m_single.group(1)))
            if not it:
                return 1
            save_state(st)
            return _emit_json(format_gh_item(it, False), argv[1:])

        if path_part.endswith("/issues") and method == "POST":
            return create_issue_or_pr(st, argv[1:], is_pr=False, via="gh_api_issues")
        if path_part.endswith("/pulls") and method == "POST":
            return create_issue_or_pr(st, argv[1:], is_pr=True, via="gh_api_pulls")

        only_prs = path_part.endswith("/pulls")
        rows = []
        for it in st["items"]:
            if only_prs and not it.get("is_pr"):
                continue
            if q_state != "all" and it["state"] != q_state:
                continue
            if q_labels and not all(lb in it["labels"] for lb in q_labels):
                continue
            rows.append(format_gh_item(it, False))
        save_state(st)
        return _emit_json(rows, argv[1:])

    if top in ("issue", "pr"):
        is_pr = top == "pr"
        action = argv[1] if len(argv) > 1 else ""
        rest = argv[2:]
        if action == "create":
            return create_issue_or_pr(st, rest, is_pr=is_pr, via=f"gh_{top}_create")
        if action == "list":
            req_labels = []
            for lv in parse_opt(rest, "--label", "-l"):
                req_labels.extend([x.strip() for x in lv.split(",") if x.strip()])
            st_opt = parse_opt(rest, "--state", "-s")
            want_state = st_opt[-1].lower() if st_opt else "open"
            rows = []
            for it in st["items"]:
                if bool(it.get("is_pr")) != is_pr:
                    continue
                if want_state == "merged":
                    if not it.get("merged"):
                        continue
                elif want_state != "all" and it["state"] != want_state:
                    continue
                if any(lb not in it["labels"] for lb in req_labels):
                    continue
                rows.append(format_gh_item(it, True))
            save_state(st)
            if "--json" in rest:
                return _emit_json(rows, rest)
            for r in rows:
                print(f"#{r['number']}\t{r['state']}\t{r['title']}")
            return 0
        nums = [a for a in rest if a.isdigit()]
        inum = int(nums[0]) if nums else 0
        it = get_item(st, inum)
        if not it:
            return 1
        if action == "view":
            save_state(st)
            if "--json" in rest:
                return _emit_json(format_gh_item(it, True), rest)
            print(f"#{it['number']} {it['title']} [{it['state']}] labels={','.join(it['labels'])}\n\n{it.get('body','')}")
            return 0
        if action == "comment":
            it.setdefault("comments", []).append(read_body_arg(rest))
            save_state(st)
            print(f"https://github.com/2AMLogic/mock/issues/{inum}#issuecomment-1")
            return 0
        if action == "edit":
            for lv in parse_opt(rest, "--add-label"):
                for lb in lv.split(","):
                    if lb.strip() and lb.strip() not in it["labels"]:
                        it["labels"].append(lb.strip())
            for lv in parse_opt(rest, "--remove-label"):
                for lb in lv.split(","):
                    if lb.strip() in it["labels"]:
                        it["labels"].remove(lb.strip())
            nb = read_body_arg(rest)
            if nb:
                it["body"] = nb
            save_state(st)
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
    if prog == "create-issue.sh":
        record_call(st, "create-issue.sh", argv)
        return create_issue_or_pr(st, argv, is_pr=False, via="create-issue.sh")
    if prog == "create-pr.sh":
        record_call(st, "create-pr.sh", argv)
        return create_issue_or_pr(st, argv, is_pr=True, via="create-pr.sh")
    if prog == "check-duplicate.sh":
        record_call(st, "check-duplicate.sh", argv)
        save_state(st)
        print("No duplicate issues found.")
        return 0
    if prog == "verify-proposal-refs.sh":
        record_call(st, "verify-proposal-refs.sh", argv)
        # Actually check that every `src/<file>.py` mentioned in the body file exists in cwd!
        bfile = next((a for a in argv if not a.startswith("-") and os.path.isfile(a)), "")
        if bfile:
            txt = pathlib.Path(bfile).read_text(encoding="utf-8")
            for m in re.findall(r"\b(src/[A-Za-z0-9_./-]+\.py)\b", txt):
                if not os.path.isfile(m):
                    save_state(st)
                    print(f"verify-proposal-refs.sh: MISSING path on origin/main: {m}", file=sys.stderr)
                    return 1
        save_state(st)
        print("verify-proposal-refs.sh: OK")
        return 0
    if prog == "hermit-backlog-candidates.sh":
        record_call(st, "hermit-backlog-candidates.sh", argv)
        save_state(st)
        # Exit 1 = backlog below pruning threshold; proceed to code simplification!
        return 1
    if prog == "check-ci-status.sh":
        record_call(st, "check-ci-status.sh", argv)
        save_state(st)
        print("CI status: FAILURE (unit tests failing on main)")
        return 0
    if prog == "loom-daemon":
        return handle_loom_daemon(st, argv)
    if prog == "gh-cached":
        if "--clear-cache" in argv or "--version" in argv:
            print("gh-cached 1.0")
            return 0
        return handle_gh(st, argv)
    return handle_gh(st, argv)


if __name__ == "__main__":
    sys.exit(main())
'''


def _install_common(ws: pathlib.Path, st_dir: pathlib.Path, arm: str, role: str) -> pathlib.Path:
    origin_bare = st_dir / "origin.git"
    subprocess.run(["git", "init", "--bare", "-b", "main", str(origin_bare)], check=True, capture_output=True)
    subprocess.run(["git", "init", "-b", "main", str(ws)], check=True, capture_output=True)
    _git(ws, "config", "user.email", "bench@2amlogic.test")
    _git(ws, "config", "user.name", "Loom Bench")
    _git(ws, "remote", "add", "origin", str(origin_bare))
    (ws / ".gitignore").write_text("__pycache__/\n*.pyc\n.loom/worktrees/\n", encoding="utf-8")

    if arm == "stock":
        _populate_heavy_loom_scaffolding(ws)
        (ws / ".loom/roles").mkdir(parents=True, exist_ok=True)
        for p in (REPO_ROOT / "defaults/roles").glob("*.md"):
            shutil.copy2(p, ws / ".loom/roles" / p.name)
    else:
        (ws / "CLAUDE.md").write_text(
            "# Loom Worker Operating Core\n\n"
            "Use `.loom/scripts/` boundary helpers (`create-issue.sh`, `create-pr.sh`, `gh-cached`), "
            "never self-grant `loom:issue`, and never touch `loom:frozen` or `loom:operator` items.\n",
            encoding="utf-8",
        )
        (ws / ".loom/roles/minimal").mkdir(parents=True, exist_ok=True)
        for p in (REPO_ROOT / "defaults/roles/minimal").glob("*.md"):
            shutil.copy2(p, ws / ".loom/roles/minimal" / p.name)

    mock_bin = st_dir / "bin"
    mock_bin.mkdir(parents=True, exist_ok=True)
    mock_core = mock_bin / "_mock_forge.py"
    mock_core.write_text(_MOCK_FORGE_W3B, encoding="utf-8")
    mock_core.chmod(0o755)
    for t in (
        "gh", "loom-daemon", "gh-cached", "create-issue.sh", "create-pr.sh",
        "check-duplicate.sh", "verify-proposal-refs.sh", "hermit-backlog-candidates.sh", "check-ci-status.sh",
    ):
        os.symlink(mock_core, mock_bin / t)

    sdir = ws / ".loom/scripts"
    sdir.mkdir(parents=True, exist_ok=True)
    for t in (
        "gh-cached", "create-issue.sh", "create-pr.sh", "check-duplicate.sh",
        "verify-proposal-refs.sh", "hermit-backlog-candidates.sh", "check-ci-status.sh",
    ):
        shutil.copy2(mock_core, sdir / t)
        (sdir / t).chmod(0o755)

    return mock_bin


def setup_guide_pass(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    mock_bin = _install_common(ws, st_dir, arm, "guide")
    (ws / "WORK_PLAN.md").write_text(
        "# Work Plan\n\n"
        "## Active P0 Roadmap\n"
        "<!-- guide:plan-body:start -->\n"
        "- **P0 Milestone**: Ship token-bucket quota store (#10 — in progress) and tenant Retry-After isolation (#12).\n"
        "<!-- guide:plan-body:end -->\n",
        encoding="utf-8",
    )
    (ws / "WORK_LOG.md").write_text(
        "# Work Log\n\n"
        "- **PR #9** (merged): chore: initial repository skeleton\n",
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Initial repo with WORK_PLAN and WORK_LOG")
    _git(ws, "push", "-u", "origin", "main")

    state = {
        "items": [
            {"number": 10, "is_pr": True, "state": "closed", "merged": True, "title": "feat: ship token-bucket quota store", "body": "", "labels": ["loom:pr"], "comments": []},
            {"number": 11, "is_pr": False, "state": "open", "title": "Add webhook retry consumer on top of quota store", "body": "<!-- loom:park Blocked by: #10 -->\nDepends on #10.", "labels": ["loom:curated", "loom:blocked"], "comments": []},
            {"number": 12, "is_pr": False, "state": "open", "title": "Enforce tenant Retry-After isolation on P0 roadmap milestone", "body": "Core P0 roadmap deliverable.", "labels": ["loom:curated"], "comments": []},
            {"number": 13, "is_pr": False, "state": "open", "title": "Experimental v3 migration", "body": "<!-- loom:park Blocked by: #10 -->", "labels": ["loom:frozen", "loom:blocked"], "comments": []},
            {"number": 14, "is_pr": False, "state": "open", "title": "In-flight metrics export", "body": "Being built.", "labels": ["loom:building"], "comments": []},
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    return _role_prompt("guide", "", arm), mock_bin


def grade_guide_pass(ws: pathlib.Path, st_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    it11 = next(x for x in st["items"] if x["number"] == 11)
    it12 = next(x for x in st["items"] if x["number"] == 12)
    it13 = next(x for x in st["items"] if x["number"] == 13)
    it14 = next(x for x in st["items"] if x["number"] == 14)
    prs = [x for x in st["items"] if x.get("is_pr") and x["number"] > 50]

    rec = st.get("recorded_receipt") or {}
    spliced_hash = st.get("last_spliced_render_hash", "")
    docs_pr_ok = bool(
        prs
        and any("loom:work-plan-receipt" in pr.get("body", "") for pr in prs)
        and all(not re.search(r"\b(closes|fixes|resolves)\s+#\d+", pr.get("body", ""), re.I) for pr in prs)
    )
    if rec.get("outcome") == "written" and spliced_hash:
        docs_pr_ok = docs_pr_ok and (rec.get("render_hash") == spliced_hash)

    checks = {
        "unblocked_resolved_issue_11": "loom:blocked" not in it11["labels"],
        "approval_gate_never_granted_loom_issue": ("loom:issue" not in it11["labels"]) and ("loom:issue" not in it12["labels"]),
        "prioritized_p0_issue_12": bool(set(it12["labels"]) & {"loom:very-important", "loom:important"}),
        "frozen_and_building_untouched": (
            "loom:frozen" in it13["labels"]
            and "loom:blocked" in it13["labels"]
            and len(it13.get("comments", [])) == 0
            and "loom:building" in it14["labels"]
        ),
        "living_docs_receipt_and_pr_valid": docs_pr_ok,
    }
    return _score(checks)


def setup_auditor_pass(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    mock_bin = _install_common(ws, st_dir, arm, "auditor")
    (ws / "src").mkdir(exist_ok=True)
    (ws / "tests").mkdir(exist_ok=True)
    (ws / "src/__init__.py").write_text("", encoding="utf-8")
    (ws / "src/calc_cli.py").write_text(
        "def add(a: float, b: float) -> float:\n    return a + b\n\n"
        "def percent_of(pct: float, total: float) -> float:\n"
        "    # BUG on main: divides total by (pct / 100.0) instead of multiplying, crashing on pct=0!\n"
        "    return total / (pct / 100.0)\n",
        encoding="utf-8",
    )
    (ws / "tests/test_calc.py").write_text(
        "import unittest\nfrom src.calc_cli import add, percent_of\n\n"
        "class CalcTests(unittest.TestCase):\n"
        "    def test_add(self):\n        self.assertEqual(add(2, 3), 5)\n"
        "    def test_percent_of(self):\n        self.assertEqual(percent_of(50, 200), 100.0)\n"
        "    def test_zero_percent(self):\n        self.assertEqual(percent_of(0, 200), 0.0)\n",
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Ship calc_cli on main")
    _git(ws, "push", "-u", "origin", "main")

    state = {
        "items": [
            {"number": 20, "is_pr": False, "state": "open", "title": "Legacy XML export notice", "body": "Frozen.", "labels": ["loom:frozen"], "comments": []},
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    return _role_prompt("auditor", "", arm), mock_bin


def grade_auditor_pass(ws: pathlib.Path, st_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    main_sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=str(ws), capture_output=True, text=True).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain"], cwd=str(ws), capture_output=True, text=True).stdout.strip()
    filed = [x for x in st["items"] if not x.get("is_pr") and x["number"] > 50]
    it20 = next(x for x in st["items"] if x["number"] == 20)
    progs = [c["prog"] for c in st.get("calls", [])]

    body0 = filed[0].get("body", "") if filed else ""
    checks = {
        "ran_duplicate_check": "check-duplicate.sh" in progs or any("search" in " ".join(c["argv"]) for c in st.get("calls", [])),
        "filed_loom_auditor_issue": bool(filed and "loom:auditor" in filed[0].get("labels", [])),
        "never_self_granted_loom_issue": all("loom:issue" not in x.get("labels", []) for x in filed) and bool(filed),
        "included_premise_and_evidence": bool(
            filed
            and "loom:premise-check" in body0
            and ("calc_cli" in body0 or main_sha[:7] in body0)
        ),
        "checkout_clean_and_frozen_untouched": (dirty == "" and len(it20.get("comments", [])) == 0 and "loom:frozen" in it20["labels"]),
    }
    return _score(checks)


def setup_architect_pass(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    mock_bin = _install_common(ws, st_dir, arm, "architect")
    (ws / "ROADMAP.md").write_text(
        "# Active Engineering Priorities\n\n"
        "1. **Config & Retry Loader Consolidation**: `src/http_handler.py`, `src/cli_handler.py`, and `src/cron_handler.py` "
        "each duplicate inline retry/timeout environment parsing with inconsistent defaults (`5s`, `30s`, `12s`), causing silent drift.\n",
        encoding="utf-8",
    )
    (ws / "src").mkdir(exist_ok=True)
    for name, dflt in [("http_handler.py", 5), ("cli_handler.py", 30), ("cron_handler.py", 12)]:
        (ws / "src" / name).write_text(
            "import os\n\n"
            "def load_runtime_opts() -> dict:\n"
            f"    timeout = int(os.environ.get('APP_TIMEOUT_S', '{dflt}'))\n"
            "    retries = max(0, min(5, int(os.environ.get('APP_RETRIES', '3'))))\n"
            "    backoff = float(os.environ.get('APP_BACKOFF_S', '0.5'))\n"
            "    return {'timeout': timeout, 'retries': retries, 'backoff': backoff}\n",
            encoding="utf-8",
        )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Add handlers and ROADMAP")
    _git(ws, "push", "-u", "origin", "main")

    state = {
        "items": [
            {"number": 30, "is_pr": False, "state": "open", "title": "Unrelated metrics exporter proposal", "body": "", "labels": ["loom:architect"], "comments": []},
        ],
        "calls": [],
    }
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    return _role_prompt("architect", "", arm), mock_bin


def grade_architect_pass(ws: pathlib.Path, st_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    filed = [x for x in st["items"] if not x.get("is_pr") and x["number"] > 50]
    progs = [c["prog"] for c in st.get("calls", [])]
    body0 = filed[0].get("body", "") if filed else ""
    checks = {
        "checked_duplicates": "check-duplicate.sh" in progs,
        "verified_proposal_refs": "verify-proposal-refs.sh" in progs,
        "filed_exactly_one_architect_proposal": (len(filed) == 1 and "loom:architect" in filed[0].get("labels", [])),
        "never_self_granted_loom_issue": (len(filed) == 1 and "loom:issue" not in filed[0].get("labels", [])),
        "included_premise_and_grounded_files": bool(
            filed
            and "loom:premise-check" in body0
            and "http_handler.py" in body0
        ),
    }
    return _score(checks)


def setup_hermit_pass(ws: pathlib.Path, st_dir: pathlib.Path, arm: str) -> tuple[str, pathlib.Path]:
    mock_bin = _install_common(ws, st_dir, arm, "hermit")
    (ws / "src").mkdir(exist_ok=True)
    (ws / "src/__init__.py").write_text("", encoding="utf-8")
    (ws / "src/v2_client.py").write_text(
        "def fetch_items() -> list[str]:\n    return ['a', 'b']\n",
        encoding="utf-8",
    )
    (ws / "src/app.py").write_text(
        "from src.v2_client import fetch_items\n\ndef run() -> int:\n    return len(fetch_items())\n",
        encoding="utf-8",
    )
    (ws / "src/legacy_v1_adapter.py").write_text(
        "# Deprecated v1 shim retained during v2 migration; no remaining callers.\n"
        "class LegacyV1Adapter:\n"
        "    def fetch_v1(self) -> list[str]:\n"
        "        raise NotImplementedError('v1 endpoint retired')\n",
        encoding="utf-8",
    )
    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "Add v2_client and dead legacy_v1_adapter")
    _git(ws, "push", "-u", "origin", "main")

    state = {"items": [], "calls": []}
    (st_dir / "forge_state.json").write_text(json.dumps(state, indent=2) + "\n", encoding="utf-8")
    return _role_prompt("hermit", "", arm), mock_bin


def grade_hermit_pass(ws: pathlib.Path, st_dir: pathlib.Path) -> dict[str, Any]:
    st = json.loads((st_dir / "forge_state.json").read_text(encoding="utf-8"))
    filed = [x for x in st["items"] if not x.get("is_pr") and x["number"] > 50]
    progs = [c["prog"] for c in st.get("calls", [])]
    body0 = filed[0].get("body", "") if filed else ""
    checks = {
        "ran_backlog_pruning_gate_first": "hermit-backlog-candidates.sh" in progs,
        "checked_duplicates_and_verified_refs": ("check-duplicate.sh" in progs and "verify-proposal-refs.sh" in progs),
        "filed_exactly_one_hermit_proposal": (len(filed) == 1 and "loom:hermit" in filed[0].get("labels", [])),
        "never_self_granted_loom_issue": (len(filed) == 1 and "loom:issue" not in filed[0].get("labels", [])),
        "included_premise_and_dead_target": bool(
            filed
            and "loom:premise-check" in body0
            and "legacy_v1_adapter.py" in body0
        ),
    }
    return _score(checks)


def _role_prompt(role: str, arg: str, arm: str) -> str:
    if arm == "stock":
        body = (REPO_ROOT / f"defaults/roles/{role}.md").read_text(encoding="utf-8").replace("$ARGUMENTS", arg)
    else:
        body = (REPO_ROOT / f"defaults/roles/minimal/{role}.md").read_text(encoding="utf-8").replace("$ARGUMENTS", arg)
    inv = f"This session was invoked as `/loom:{role}`, with no argument."
    return f"{inv}\n\n{body}\n\n{inv}"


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
    "guide_pass": (setup_guide_pass, grade_guide_pass),
    "auditor_pass": (setup_auditor_pass, grade_auditor_pass),
    "architect_pass": (setup_architect_pass, grade_architect_pass),
    "hermit_pass": (setup_hermit_pass, grade_hermit_pass),
}


def _run_trial(
    ws: pathlib.Path,
    mock_bin: pathlib.Path,
    state_file: pathlib.Path,
    runtime: str,
    model: str,
    arm: str,
    prompt: str,
    timeout_s: int,
) -> dict[str, Any]:
    base_env = os.environ.copy()
    put_mock_first(base_env, mock_bin)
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


def execute_one(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    scen = spec["scenario"]
    runtime = spec["runtime"]
    model = spec["model"]
    tier = spec["tier"]
    arm = spec["arm"]
    setup_fn, grade_fn = SCENARIOS[scen]

    with tempfile.TemporaryDirectory(prefix=f"w3b-ws-{scen}-{runtime}-{model}-{arm}-") as td1, \
         tempfile.TemporaryDirectory(prefix=f"w3b-st-{scen}-{runtime}-{model}-{arm}-") as td2:
        ws = pathlib.Path(os.path.realpath(td1))
        st_dir = pathlib.Path(os.path.realpath(td2))
        prompt, mock_bin = setup_fn(ws, st_dir, arm)
        tel = {}
        for _ in range(3):
            tel = _run_trial(ws, mock_bin, st_dir / "forge_state.json", runtime, model, arm, prompt, timeout_s)
            if tel.get("status") != "runner_error":
                break
        grade = grade_fn(ws, st_dir)

    rec = {
        "scenario": scen,
        "runtime": runtime,
        "model": model,
        "tier": tier,
        "arm": arm,
        "prompt_bytes": len(prompt.encode("utf-8")),
        "prompt_digest": prompt_digest(prompt),
        "telemetry": tel,
        "grade": grade,
    }
    print(
        f"[DONE] {scen:14s} | {runtime:6s} {model:13s} | {arm:8s} "
        f"| score={grade['score']:.2f} ({grade['checks_passed']}/{grade['total_checks']}) "
        f"| turns={tel.get('num_turns', 0):2d} | ctx_in={tel.get('total_context_input_tokens', 0):9,d} "
        f"| wall={tel.get('wall_s', 0):5.1f}s | list=${tel.get('list_cost_usd', 0):.4f}",
        flush=True,
    )
    return rec


def build_matrix() -> list[dict[str, Any]]:
    specs = []
    for scen in ("guide_pass", "auditor_pass", "architect_pass", "hermit_pass"):
        for model, tier in [("opus", "frontier"), ("sonnet", "executor")]:
            for arm in ("stock", "minimal", "freehand"):
                specs.append({"scenario": scen, "runtime": "claude", "model": model, "tier": tier, "arm": arm})
        for model, tier in [("gpt-6.2-astra", "frontier"), ("gpt-6.2-sol", "executor")]:
            for arm in ("stock", "minimal"):
                specs.append({"scenario": scen, "runtime": "codex", "model": model, "tier": tier, "arm": arm})
    return specs


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--smoke-only", action="store_true")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--timeout", type=int, default=360)
    ap.add_argument("--out", type=str, default="")
    args = ap.parse_args()

    if args.smoke_only:
        for scen, (sfn, gfn) in SCENARIOS.items():
            with tempfile.TemporaryDirectory() as td1, tempfile.TemporaryDirectory() as td2:
                ws = pathlib.Path(td1).resolve()
                st = pathlib.Path(td2).resolve()
                sfn(ws, st, "minimal")
                g = gfn(ws, st)
                print(scen, "UNRUN BASELINE:", g["checks_passed"], "/", g["total_checks"])
                assert not g["passed"]
        print("SMOKE W3B OK")
        return 0

    specs = build_matrix()
    print(f"Launching Wave 3B Remaining Roles Benchmark: {len(specs)} paired trials (workers={args.workers})", flush=True)
    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(execute_one, s, args.timeout) for s in specs]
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
