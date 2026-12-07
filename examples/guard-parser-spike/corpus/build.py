#!/usr/bin/env python3
"""Build corpus.json for the parser spike (#17177).

Sources:
  p*  probes.py (hand-checked expectations; repros from open guard issues/PRs)
  c*  tests/hooks/fixtures/guard-engine-compat-corpus.tsv
  h*  every distinct command the tests/hooks/test-guard-*.sh suites hand the
      guard, captured by running the suites with LOOM_GUARD_OVERRIDE pointed at
      a recorder (harvest.jsonl, one JSON string per line)

Commands are stored base64-encoded so no catastrophic phrase sits in a file as
plain text. Ground truth for "should this parse" is `bash -O extglob -n` (GNU
bash 5.x), which reads without executing.

usage: build.py <loom-checkout> <harvest.jsonl> <bash> > corpus.json
"""
import base64, getpass, json, os, re, subprocess, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from probes import PROBES  # noqa: E402

root, harvest, bash = sys.argv[1], sys.argv[2], sys.argv[3]

TMP_RE = re.compile(r"/(?:private/)?var/folders/[^ \"'/]+/[^ \"'/]+/T/(tmp\.[A-Za-z0-9]+)")
HOME_RE = re.compile(r"/Users/[A-Za-z0-9_-]+")


def anonymize(c):
    c = TMP_RE.sub(lambda m: "/tmp/fx/" + m.group(1)[4:], c)
    c = c.replace("~" + getpass.getuser(), "~u")
    return HOME_RE.sub("/home/u", c)


def bash_ok(cmd):
    with tempfile.NamedTemporaryFile("w", suffix=".sh", delete=False) as f:
        f.write(cmd + "\n")
        name = f.name
    try:
        with open(name) as fh:
            r = subprocess.run([bash, "-O", "extglob", "-n"], stdin=fh,
                               capture_output=True, timeout=10)
        return r.returncode == 0
    finally:
        os.unlink(name)


rows, seen = [], set()


def add(rid, src, construct, cmd, expect=None):
    if cmd in seen:
        return
    seen.add(cmd)
    rows.append({"id": rid, "src": src, "construct": construct,
                 "b64": base64.b64encode(cmd.encode()).decode(),
                 "bash_ok": bash_ok(cmd), "expect": expect})


for pid, construct, cmd, names, writes, heredocs, cds in PROBES:
    add(pid, "probe", construct, cmd,
        {"names": names, "writes": writes,
         "heredocs": None if heredocs is None else [[d, q] for d, q in heredocs],
         "cds": cds})

tsv = os.path.join(root, "tests/hooks/fixtures/guard-engine-compat-corpus.tsv")
for i, line in enumerate(open(tsv)):
    if not line.strip() or line.startswith("#"):
        continue
    parts = line.rstrip("\n").split("\t")
    add("c%03d" % i, "compat-tsv", parts[1], parts[2])

for i, line in enumerate(open(harvest)):
    add("h%04d" % i, "hook-suites", "suite", anonymize(json.loads(line)))

json.dump(rows, sys.stdout, indent=0)
sys.stderr.write("rows=%d probes=%d bash_ok=%d\n" % (
    len(rows), sum(r["src"] == "probe" for r in rows), sum(r["bash_ok"] for r in rows)))
