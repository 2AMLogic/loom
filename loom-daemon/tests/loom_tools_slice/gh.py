#!/usr/bin/python3
"""Stateful gh fixture for the workflow commands. Reject every unexpected mutation."""

import fcntl
import json
import os
import sys
from pathlib import Path

args = sys.argv[1:]
root = Path(__file__).parent
repo = "acme/role-probe"
prefix = f"repos/{repo}"
with (root / "calls").open("a") as log:
    print(json.dumps(args), file=log)


def reply(value, next_page=None):
    if "--include" in args or "-i" in args:
        sys.stdout.write("HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n")
        if next_page:
            sys.stdout.write(f'Link: <{next_page}>; rel="next"\r\n')
        sys.stdout.write("\r\n")
    print(json.dumps(value))
    sys.exit(0)


def labels():
    return json.loads((root / "labels").read_text())


def save(names):
    (root / "labels").write_text(json.dumps(sorted(set(names))))


def objects(names):
    return [{"name": name} for name in names]


def apply_changes(directory):
    if directory.is_dir():
        for change in directory.iterdir():
            change.replace(root / change.name)
        directory.rmdir()


# Publish the queued fixture change on the first forge call made under the
# writer's real repository lock. This avoids sleeps or process scheduling races.
after_lock = root / "after-lock"
if after_lock.is_dir():
    for path in root.rglob("unpark-notices/*/lock"):
        with path.open() as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                apply_changes(after_lock)
        break

if args[:2] == ["issue", "list"] and (root / "split-child-state").exists():
    assert '"loom:parent #12" in:body' in args
    # The split read fails while the issue is held, or once it is released.
    phase = "" if "loom:blocked" in labels() else "-after-release"
    if (root / f"fail-split-read{phase}").exists():
        sys.exit(1)
    print("RAW 0")
    sys.exit(0)
if args[:2] == ["pr", "list"]:
    if "merged" in args and (root / "merged-prs").exists():
        reply(json.loads((root / "merged-prs").read_text()))
    reply([])
if args[:2] in (["issue", "edit"], ["issue", "comment"], ["pr", "comment"]):
    assert args[2] == "12" and args[args.index("--repo") + 1] == repo
    if args[1] == "edit":
        if (root / "fail-edit").exists():
            sys.exit(1)
        names = labels()
        edits = args[3:args.index("--repo")]
        if edits == ["--add-label", "loom:curated"]:
            assert "loom:blocked" in names, args
            save(names + ["loom:curated"])
        elif edits == ["--remove-label", "loom:curated"]:
            assert {"loom:blocked", "loom:triage", "loom:curated"} <= set(names), args
            names.remove("loom:curated")
            if (root / "triage-removed-during-stage-edit").exists():
                names.remove("loom:triage")
            save(names)
        elif edits == ["--add-label", "loom:issue"]:
            # A child reopened after the release: the queue label goes back.
            assert "loom:blocked" not in names and "loom:issue" not in names, args
            save(names + ["loom:issue"])
        else:
            assert edits[:2] == ["--remove-label", "loom:blocked"], args
            assert len(edits) % 2 == 0, args
            for flag, name in zip(edits[::2], edits[1::2]):
                assert flag == "--remove-label", args
                assert name in ("loom:blocked", "loom:issue"), args
                # Asked only where the label is present (#11795).
                assert name in names, args
                names.remove(name)
            assert ("loom:curated" in names) != ("loom:triage" in names), args
            save(names)
            if (root / "labels-after-edit").exists():
                save(json.loads((root / "labels-after-edit").read_text()))
            if (root / "lose-release-reply").exists():
                sys.exit(1)
            apply_changes(root / "after-release")
        if edits[-1] == "loom:curated":
            apply_changes(root / "after-stage-edit")
    else:
        if (root / "reject-comment").exists():
            sys.exit(1)
        with (root / "comments").open("a") as f:
            print(json.dumps(args[args.index("--body") + 1]), file=f)
        if (root / "lose-comment-reply").exists():
            sys.exit(1)
    sys.exit(0)

assert args[0] == "api"
if "rate_limit" in args or any(a.startswith("installation/repositories") for a in args):
    sys.exit(1)
if "graphql" in args:
    reply(
        {
            "data": {
                "rateLimit": {"limit": 5000, "remaining": 4999, "cost": 1},
                "repository": {
                    "i12": {
                        "closedByPullRequestsReferences": {"totalCount": 0, "nodes": []}
                    }
                },
            }
        }
    )
endpoint = next(
    (a.removeprefix("https://api.github.com/") for a in args
     if a.startswith(("repos/", "https://api.github.com/repos/"))),
    "",
)
path, _, query = endpoint.partition("?")
# Optional REST responses for read-only scenarios. Match only this repository.
responses = root / "api-responses"
if responses.exists() and path.startswith(prefix + "/"):
    records = json.loads(responses.read_text())
    resource = path.removeprefix(prefix + "/")
    if resource in records:
        assert not any(flag in args for flag in ("-X", "--method", "-f", "-F"))
        if "Accept: application/vnd.github.raw" in args:
            print(records[resource])
            sys.exit(0)
        reply(records[resource])

paginated_ratification = (root / "paginated-ratification").exists()


def ratification_pages(second_page):
    assert "--jq" not in args
    if "--paginate" in args:
        reply(second_page)
    assert "--include" in args and "per_page=100" in query
    if "page=2" in query.split("&"):
        if (root / f"fail-{path.rsplit('/', 1)[1]}").exists():
            sys.exit(1)
        reply(second_page)
    reply([], f"https://api.github.com/{path}?per_page=100&page=2")

if path == prefix:
    if "--jq" in args:
        if os.getenv("PERMISSION") == "unknown":
            sys.exit(1)
        reply({"push": True} if os.getenv("PERMISSION") != "denied" else {"pull": True})
    reply({"archived": False})
comments = [json.loads(line) for line in (root / "comments").read_text().splitlines()]
if path == f"{prefix}/issues":
    reply(
        [
            {
                "number": 12,
                "title": "Dependent",
                "state": "open",
                "body": (root / "body").read_text(),
                "labels": objects(labels()),
                "user": {"login": "bot"},
                "comments": len(comments),
            }
        ]
        if "loom:blocked" in labels()
        else []
    )
if path == f"{prefix}/issues/10":
    if (root / "labels-during-blocker-read").exists():
        save(json.loads((root / "labels-during-blocker-read").read_text()))
    if (root / "reopen-blocker-after-first-read").exists():
        seen = root / "blocker-read-once"
        if seen.exists():
            reply({"number": 10, "state": "open", "labels": []})
        seen.write_text("")
    reply({"number": 10, "state": "closed", "labels": []})
if path == f"{prefix}/issues/11":
    reply({"number": 11, "state": "open", "labels": []})
if path == f"{prefix}/issues/12/sub_issues" and (root / "split-child-state").exists():
    assert "--jq" in args
    state = (root / "split-child-state").read_text()
    # A child that reopened between the split check and the release.
    if (root / "reopen-child-after-release").exists() and "loom:blocked" not in labels():
        state = "OPEN"
    print("13", state)
    sys.exit(0)
if path == f"{prefix}/issues/12":
    if "--jq" in args and '.body // ""' in args:
        print((root / "body").read_text())
        sys.exit(0)
    if (root / "fail-read-after-release").exists() and "loom:blocked" not in labels():
        sys.exit(1)
    reply(
        {
            "number": 12,
            "state": "open",
            "body": (root / "body").read_text(),
            "user": {"login": "maintainer"},
            "author_association": "OWNER",
            "labels": objects(labels()),
            "comments": len(comments),
        }
    )
if path.endswith("/comments") and (root / "calibration-comments").exists():
    reply(json.loads((root / "calibration-comments").read_text())[path.split("/")[-2]])
if path == f"{prefix}/issues/12/comments":
    if (root / "fail-notice-comments").exists():
        sys.exit(1)
    if paginated_ratification:
        ratification_pages([
            {
                "id": 1,
                "created_at": "2026-01-01T00:00:00Z",
                "html_url": f"https://github.com/{repo}/pull/12#issuecomment-1",
                "body": (root / "paginated-ratification").read_text(),
                "user": {"login": "maintainer"},
                "author_association": "OWNER",
            }
        ])
    reply(
        [
            {"body": b, "user": {"login": "maintainer"}, "author_association": "OWNER"}
            for b in comments
        ]
    )
if path == f"{prefix}/issues/12/labels":
    if "-X" in args:
        assert args[args.index("-X") + 1] == "POST"
        save(
            labels()
            + [a.removeprefix("labels[]=") for a in args if a.startswith("labels[]=")]
        )
    elif (root / "unreadable").exists():
        sys.exit(1)
    reply(objects(labels()))
if path == f"{prefix}/issues/12/labels/points%3A2":
    assert "DELETE" in args
    if (root / "fail-edit").exists():
        sys.exit(1)
    save([n for n in labels() if n != "points:2"])
    sys.exit(0)
if path == f"{prefix}/pulls/12":
    reply({"head": {"sha": "abc"}, "base": {"ref": "main", "repo": {"full_name": repo}},
           "changed_files": 1 if paginated_ratification else 0})
if path == f"{prefix}/pulls/12/files":
    if paginated_ratification:
        ratification_pages([{"filename": "spec/workflow.md", "status": "modified"}])
    reply([])
if path == f"{prefix}/contents/spec/workflow.md":
    assert query == "ref=abc"
    print("Ratified only by the operator.")
    sys.exit(0)
sys.exit(2)
