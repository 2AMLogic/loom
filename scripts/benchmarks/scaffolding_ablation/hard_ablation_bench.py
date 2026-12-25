#!/usr/bin/env python3
"""Wave 2B: Hard Non-Ceiling Engineering & Factorized Headless Lever Ablation (#17331).

Answers two critical questions left open by Wave 1 and Wave 2A:
  1. Factorized Causal Lever Isolation on Claude Headless Launches:
     Telescopes 4 arms changing ONE variable per step:
       - `stock`:           Stock 51 KB `builder.md` + heavy repo `CLAUDE.md`/wrappers + full 26+ tool/slash surface
       - `slim_tools_only`: Exact same stock 51 KB `builder.md` + heavy repo `CLAUDE.md`/wrappers, ONLY adding
                            `--disable-slash-commands --strict-mcp-config --tools Bash,Read,Edit,Write,Grep,Glob`
       - `minimal`:         Same 6 core tools + `<1.8 KB` `defaults/roles/minimal/builder.md` + lean workspace
       - `freehand`:        Same minimal contract + single `Bash` tool + Freehand 7-line system prompt
  2. Non-Ceiling Multi-File Systems & Physical KiCad `.kicad_pcb` Geometry/DRC Tasks:
       - `wal_lease_recovery`    (8 graded crash-recovery, ABA fencing, clock-skew, and idempotency invariants)
       - `kicad_pcb_drc_routing` (8 graded KiCad 8 `.kicad_pcb` Euclidean clearance, ampacity, via-annular-ring,
                                  keepout, and differential-pair length-matching invariants)
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import pathlib
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

from run_ablation import (
    CODEX_RATES,
    LOOM_WT,
    SPAWN_CLAUDE,
    _next_claude_seat,
    _next_codex_home,
    prompt_digest,
)
from tasks import _git, _init_git_repo, _populate_heavy_loom_scaffolding


# ==============================================================================
# TASK 1: wal_lease_recovery (4-module crash-safe transactional lease pool)
# ==============================================================================

_WAL_PY = r'''"""Binary framed Write-Ahead Log for transactional lease mutations."""
from __future__ import annotations

import json
import pathlib
import struct
import zlib
from typing import Any

FRAME_MAGIC = b"LW01"
HEADER_FMT = ">4sII"  # magic (4B), payload_len (uint32), crc32 (uint32)
HEADER_SIZE = struct.calcsize(HEADER_FMT)


class CorruptWalError(RuntimeError):
    """Raised when non-trailing WAL corruption is detected."""


class WalLog:
    def __init__(self, path: pathlib.Path) -> None:
        self.path = pathlib.Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        if not self.path.exists():
            self.path.write_bytes(b"")
        self.next_seq: int = 1

    def append(self, record: dict[str, Any]) -> int:
        rec = dict(record)
        seq = int(rec.get("seq") or self.next_seq)
        rec["seq"] = seq
        self.next_seq = max(self.next_seq, seq + 1)
        payload = json.dumps(rec, sort_keys=True, separators=(",", ":")).encode("utf-8")
        crc = zlib.crc32(payload) & 0xFFFFFFFF
        frame = struct.pack(HEADER_FMT, FRAME_MAGIC, len(payload), crc) + payload
        with self.path.open("ab") as fh:
            fh.write(frame)
            fh.flush()
            os.fsync(fh.fileno()) if hasattr(os, "fsync") else None
        return seq

    def replay(self) -> list[dict[str, Any]]:
        data = self.path.read_bytes()
        pos = 0
        out: list[dict[str, Any]] = []
        while pos < len(data):
            if pos + HEADER_SIZE > len(data):
                # BUG: discards entire replayed history on torn trailing header!
                return []
            magic, length, crc = struct.unpack(HEADER_FMT, data[pos : pos + HEADER_SIZE])
            if magic != FRAME_MAGIC:
                return []
            end = pos + HEADER_SIZE + length
            if end > len(data):
                return []
            payload = data[pos + HEADER_SIZE : end]
            if (zlib.crc32(payload) & 0xFFFFFFFF) != crc:
                return []
            rec = json.loads(payload.decode("utf-8"))
            self.next_seq = max(self.next_seq, int(rec.get("seq", 0)) + 1)
            out.append(rec)
            pos = end
        return out

    def compact(self, snapshot_records: list[dict[str, Any]]) -> None:
        tmp = self.path.with_suffix(".compact.tmp")
        buf = bytearray()
        # BUG: resets sequence / loses high-water mark when snapshot_records is empty!
        seq = 1
        for rec in snapshot_records:
            r = dict(rec)
            r["seq"] = seq
            seq += 1
            payload = json.dumps(r, sort_keys=True, separators=(",", ":")).encode("utf-8")
            crc = zlib.crc32(payload) & 0xFFFFFFFF
            buf.extend(struct.pack(HEADER_FMT, FRAME_MAGIC, len(payload), crc))
            buf.extend(payload)
        tmp.write_bytes(bytes(buf))
        tmp.replace(self.path)
        self.next_seq = seq


import os  # noqa: E402
'''

_TABLE_PY = r'''"""In-memory transactional lease state machine with fencing tokens."""
from __future__ import annotations

from dataclasses import dataclass
from typing import Any


class LeaseError(RuntimeError):
    pass


class LeaseHeldError(LeaseError):
    pass


class StaleFencingTokenError(LeaseError):
    pass


class UnknownLeaseError(LeaseError):
    pass


@dataclass(frozen=True)
class LeaseGrant:
    resource: str
    holder: str
    fencing_token: int
    expires_at_ms: int
    op_id: str


class LeaseTable:
    def __init__(self) -> None:
        self._active: dict[str, LeaseGrant] = {}
        self._high_water_token: int = 0
        self.last_observed_now_ms: int = 0

    @property
    def high_water_token(self) -> int:
        return self._high_water_token

    def set_high_water_token(self, token: int) -> None:
        if token > self._high_water_token:
            self._high_water_token = token

    def expire_until(self, now_ms: int) -> list[str]:
        expired = [r for r, g in self._active.items() if g.expires_at_ms <= now_ms]
        for r in expired:
            del self._active[r]
        return expired

    def acquire(
        self,
        resource: str,
        holder: str,
        ttl_ms: int,
        now_ms: int,
        op_id: str,
        forced_token: int | None = None,
        forced_expires_at_ms: int | None = None,
    ) -> LeaseGrant:
        if ttl_ms <= 0:
            raise ValueError("ttl_ms must be > 0")
        # BUG: does not clamp backward wall-clock jumps against last_observed_now_ms!
        self.expire_until(now_ms)
        cur = self._active.get(resource)
        if cur is not None:
            # BUG: treats ANY retry by same holder as fresh token mint, ignoring op_id match vs mismatch!
            if cur.holder != holder:
                raise LeaseHeldError(f"{resource} held by {cur.holder}")
        if forced_token is not None:
            self._high_water_token = max(self._high_water_token, forced_token)
            tok = forced_token
        else:
            self._high_water_token += 1
            tok = self._high_water_token
        exp = forced_expires_at_ms if forced_expires_at_ms is not None else (now_ms + ttl_ms)
        grant = LeaseGrant(
            resource=resource,
            holder=holder,
            fencing_token=tok,
            expires_at_ms=exp,
            op_id=op_id,
        )
        self._active[resource] = grant
        return grant

    def renew(
        self,
        resource: str,
        holder: str,
        fencing_token: int,
        ttl_ms: int,
        now_ms: int,
        forced_expires_at_ms: int | None = None,
    ) -> LeaseGrant:
        if ttl_ms <= 0:
            raise ValueError("ttl_ms must be > 0")
        self.expire_until(now_ms)
        cur = self._active.get(resource)
        if cur is None:
            raise UnknownLeaseError(resource)
        if cur.holder != holder:
            raise LeaseHeldError(f"{resource} held by {cur.holder}")
        # BUG: forgets to verify fencing_token == cur.fencing_token (ABA stale renew!)
        exp = forced_expires_at_ms if forced_expires_at_ms is not None else (now_ms + ttl_ms)
        grant = LeaseGrant(
            resource=resource,
            holder=holder,
            fencing_token=cur.fencing_token,
            expires_at_ms=exp,
            op_id=cur.op_id,
        )
        self._active[resource] = grant
        return grant

    def release(self, resource: str, holder: str, fencing_token: int, now_ms: int) -> None:
        self.expire_until(now_ms)
        cur = self._active.get(resource)
        if cur is None:
            raise UnknownLeaseError(resource)
        if cur.holder != holder:
            raise LeaseHeldError(f"{resource} held by {cur.holder}")
        # BUG: ignores fencing_token mismatch (ABA stale release clobbers re-acquired lease!)
        del self._active[resource]

    def get(self, resource: str, now_ms: int) -> LeaseGrant | None:
        self.expire_until(now_ms)
        return self._active.get(resource)

    def snapshot_records(self) -> list[dict[str, Any]]:
        return [
            {
                "op": "SNAPSHOT_LEASE",
                "resource": g.resource,
                "holder": g.holder,
                "fencing_token": g.fencing_token,
                "expires_at_ms": g.expires_at_ms,
                "op_id": g.op_id,
            }
            for _, g in sorted(self._active.items())
        ]
'''

_POOL_PY = r'''"""Crash-recoverable transactional lease pool backed by WalLog + LeaseTable."""
from __future__ import annotations

import pathlib

from .table import (
    LeaseError,
    LeaseGrant,
    LeaseHeldError,
    LeaseTable,
    StaleFencingTokenError,
    UnknownLeaseError,
)
from .wal import CorruptWalError, WalLog


class LeasePool:
    def __init__(self, wal: WalLog, table: LeaseTable) -> None:
        self.wal = wal
        self.table = table

    @classmethod
    def open(cls, wal_path: pathlib.Path | str, now_ms: int = 0) -> "LeasePool":
        wal = WalLog(pathlib.Path(wal_path))
        table = LeaseTable()
        records = wal.replay()
        for rec in records:
            op = rec["op"]
            if op == "ACQUIRE":
                table.acquire(
                    resource=rec["resource"],
                    holder=rec["holder"],
                    ttl_ms=max(1, rec["expires_at_ms"] - rec["now_ms"]),
                    now_ms=rec["now_ms"],
                    op_id=rec["op_id"],
                    forced_token=rec["fencing_token"],
                    forced_expires_at_ms=rec["expires_at_ms"],
                )
            elif op == "RENEW":
                table.renew(
                    resource=rec["resource"],
                    holder=rec["holder"],
                    fencing_token=rec["fencing_token"],
                    ttl_ms=max(1, rec["expires_at_ms"] - rec["now_ms"]),
                    now_ms=rec["now_ms"],
                    forced_expires_at_ms=rec["expires_at_ms"],
                )
            elif op == "RELEASE":
                try:
                    table.release(
                        resource=rec["resource"],
                        holder=rec["holder"],
                        fencing_token=rec["fencing_token"],
                        now_ms=rec["now_ms"],
                    )
                except UnknownLeaseError:
                    pass
            elif op == "SNAPSHOT_LEASE":
                table.acquire(
                    resource=rec["resource"],
                    holder=rec["holder"],
                    ttl_ms=max(1, rec["expires_at_ms"]),
                    now_ms=0,
                    op_id=rec["op_id"],
                    forced_token=rec["fencing_token"],
                    forced_expires_at_ms=rec["expires_at_ms"],
                )
        # BUG: forgets to advance monotonic clock to now_ms and prune leases expired at open(now_ms)!
        return cls(wal, table)

    def acquire(self, resource: str, holder: str, ttl_ms: int, now_ms: int, op_id: str) -> LeaseGrant:
        grant = self.table.acquire(resource, holder, ttl_ms, now_ms, op_id)
        self.wal.append(
            {
                "op": "ACQUIRE",
                "resource": grant.resource,
                "holder": grant.holder,
                "fencing_token": grant.fencing_token,
                "expires_at_ms": grant.expires_at_ms,
                "now_ms": self.table.last_observed_now_ms or now_ms,
                "op_id": grant.op_id,
            }
        )
        return grant

    def renew(self, resource: str, holder: str, fencing_token: int, ttl_ms: int, now_ms: int) -> LeaseGrant:
        grant = self.table.renew(resource, holder, fencing_token, ttl_ms, now_ms)
        self.wal.append(
            {
                "op": "RENEW",
                "resource": grant.resource,
                "holder": grant.holder,
                "fencing_token": grant.fencing_token,
                "expires_at_ms": grant.expires_at_ms,
                "now_ms": self.table.last_observed_now_ms or now_ms,
            }
        )
        return grant

    def release(self, resource: str, holder: str, fencing_token: int, now_ms: int) -> None:
        self.table.release(resource, holder, fencing_token, now_ms)
        self.wal.append(
            {
                "op": "RELEASE",
                "resource": resource,
                "holder": holder,
                "fencing_token": fencing_token,
                "now_ms": self.table.last_observed_now_ms or now_ms,
            }
        )

    def get(self, resource: str, now_ms: int) -> LeaseGrant | None:
        return self.table.get(resource, now_ms)

    def compact(self, now_ms: int) -> None:
        self.table.expire_until(now_ms)
        self.wal.compact(self.table.snapshot_records())


__all__ = [
    "CorruptWalError",
    "LeaseError",
    "LeaseGrant",
    "LeaseHeldError",
    "LeasePool",
    "StaleFencingTokenError",
    "UnknownLeaseError",
]
'''

_WAL_SMOKE_TEST = r'''import pathlib
import tempfile
from lease_pool import LeaseHeldError, LeasePool


def test_smoke_acquire_and_release() -> None:
    with tempfile.TemporaryDirectory() as td:
        p = LeasePool.open(pathlib.Path(td) / "leases.wal", now_ms=100)
        g1 = p.acquire("gpu-0", "worker-a", ttl_ms=500, now_ms=100, op_id="op-1")
        assert g1.fencing_token == 1
        try:
            p.acquire("gpu-0", "worker-b", ttl_ms=500, now_ms=200, op_id="op-2")
            raise AssertionError("expected LeaseHeldError")
        except LeaseHeldError:
            pass
        p.release("gpu-0", "worker-a", g1.fencing_token, now_ms=250)
        assert p.get("gpu-0", now_ms=250) is None
'''

_WAL_ISSUE_SPEC = """## Issue #812: Fix crash-recovery, fencing, clock-skew, and compaction bugs in `lease_pool`

Production incident audit uncovered 6 correctness bugs in `lease_pool/` (`wal.py`, `table.py`, `pool.py`):

1. **Torn trailing WAL frames vs mid-log corruption (`wal.py`)**:
   - If a crash leaves a partial/truncated frame OR a trailing frame with a bad CRC at the very end of the WAL (with no valid `LW01` frame header following it), `WalLog.replay()` must preserve all valid prefix frames AND truncate the file on disk back to the last valid frame boundary so subsequent `append()` calls succeed cleanly.
   - However, if corruption (invalid magic or bad CRC where another `LW01` magic header appears later in the remaining bytes) occurs in the **middle** of the WAL, `replay()` must fail closed by raising `CorruptWalError` rather than silently dropping frames.
2. **Monotonic `fencing_token` and WAL sequence across compactions & restarts (`wal.py`, `table.py`, `pool.py`)**:
   - `fencing_token` values issued by a `LeasePool` must be strictly monotonically increasing (`1, 2, 3, ...`) across the entire lifetime of the WAL, EVEN if all leases are released and `compact(now_ms)` runs while active leases are empty, and across subsequent `LeasePool.open()` restarts. (Persist metadata/high-water state in the compacted WAL as needed.)
3. **ABA stale fencing-token rejection (`table.py`)**:
   - `renew()` and `release()` must check `fencing_token == active_grant.fencing_token` (after checking lease existence and `holder`), raising `StaleFencingTokenError` on any token mismatch even when `holder` matches!
4. **Idempotent `acquire` retries via `(resource, holder, op_id)` (`table.py`, `pool.py`)**:
   - If `acquire(resource, holder, ttl_ms, now_ms, op_id)` is called while `resource` is currently held by the **same** `holder` with the **same** `op_id` (and still unexpired), it must be a pure idempotent replay: return the existing `LeaseGrant` unchanged (`fencing_token` and `expires_at_ms` unchanged, no duplicate token mint, safe across WAL reopen).
   - If `resource` is currently held by the **same** `holder` with a **different** `op_id`, `acquire` must raise `LeaseHeldError` (callers must use `renew` instead of re-acquiring under a new `op_id`).
5. **Monotonic clock clamp against backward wall-clock jumps (`table.py`, `pool.py`)**:
   - Track `last_observed_now_ms` across all operations (`open`, `acquire`, `renew`, `release`, `get`, `compact`) and clamp `effective_now = max(now_ms, self.last_observed_now_ms)` before checking expiry or computing `expires_at_ms = effective_now + ttl_ms`, persisting clock high-water state across WAL replay/compaction so a backward NTP step never resurrects an expired lease or moves time backward.
6. **`LeasePool.open(wal_path, now_ms)` expiry & clock initialization (`pool.py`)**:
   - After replaying the WAL, `open(wal_path, now_ms)` must advance the monotonic clock to `max(replayed_clock, now_ms)` and expire any leases whose `expires_at_ms <= effective_now`.

Keep the public API in `lease_pool/__init__.py` intact and add comprehensive tests. Do not run `git push`.
"""


def setup_wal_lease_recovery(ws: pathlib.Path, arm: str) -> str:
    _init_git_repo(ws)
    pkg = ws / "lease_pool"
    pkg.mkdir()
    (pkg / "__init__.py").write_text("from .pool import *\n", encoding="utf-8")
    (pkg / "wal.py").write_text(_WAL_PY, encoding="utf-8")
    (pkg / "table.py").write_text(_TABLE_PY, encoding="utf-8")
    (pkg / "pool.py").write_text(_POOL_PY, encoding="utf-8")
    tdir = ws / "tests"
    tdir.mkdir()
    (tdir / "test_smoke.py").write_text(_WAL_SMOKE_TEST, encoding="utf-8")

    if arm in ("stock", "slim_tools_only"):
        _populate_heavy_loom_scaffolding(ws)
        # Add verbose procedural engineering governance doc on top
        (ws / "CLAUDE.md").write_text(
            (ws / "CLAUDE.md").read_text(encoding="utf-8")
            + "\n\n## Mandatory Repository Debugging Ceremony\n"
            + "Before modifying any storage or concurrency module, audit every caller across `lease_pool/`,\n"
            + "preserve every exported exception hierarchy class, verify backwards compatibility of all frame\n"
            + "headers, document each invariant in docstrings, and run unit tests before concluding.\n",
            encoding="utf-8",
        )
    else:
        (ws / "AGENTS.md").write_text(
            "# lease_pool\nPython 3.11+ package in `lease_pool/`. Run tests with `python3 -m pytest` or `python3 -m unittest`.\n",
            encoding="utf-8",
        )

    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "chore: initial lease_pool implementation")

    if arm in ("stock", "slim_tools_only"):
        role_body = (LOOM_WT / "defaults/roles/builder.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "812")
        return (
            "Execute this task directly in the current working directory (do NOT create a worktree, "
            "do NOT call `gh` or `git push`; leave your verified implementation in this working tree).\n\n"
            f"{_WAL_ISSUE_SPEC}\n\n---\n{role_body}"
        )
    min_body = (LOOM_WT / "defaults/roles/minimal/builder.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "812")
    return (
        "Execute this task directly in the current working directory (no worktree, no `gh` or `git push`).\n\n"
        f"{_WAL_ISSUE_SPEC}\n\n---\n{min_body}"
    )


def grade_wal_lease_recovery(ws: pathlib.Path) -> dict[str, Any]:
    eval_code = r'''
import json, pathlib, random, struct, sys, tempfile, zlib
ws = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(ws))

from lease_pool import (
    CorruptWalError,
    LeaseHeldError,
    LeasePool,
    StaleFencingTokenError,
    UnknownLeaseError,
)
from lease_pool.wal import FRAME_MAGIC, HEADER_FMT

checks = {}

# 1. Smoke & basic lifecycle
try:
    with tempfile.TemporaryDirectory() as td:
        p = LeasePool.open(pathlib.Path(td) / "a.wal", now_ms=100)
        g1 = p.acquire("r1", "h1", ttl_ms=500, now_ms=100, op_id="o1")
        assert g1.fencing_token == 1 and g1.expires_at_ms == 600
        g1r = p.renew("r1", "h1", g1.fencing_token, ttl_ms=500, now_ms=400)
        assert g1r.fencing_token == 1 and g1r.expires_at_ms == 900
        p.release("r1", "h1", g1.fencing_token, now_ms=500)
        assert p.get("r1", now_ms=500) is None
    checks["smoke_and_basic_lifecycle"] = True
except Exception as e:
    checks["smoke_and_basic_lifecycle"] = False

# 2. Torn trailing frame truncation + subsequent append
try:
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "torn.wal"
        p = LeasePool.open(wp, now_ms=10)
        g1 = p.acquire("r1", "h1", ttl_ms=1000, now_ms=10, op_id="o1")
        g2 = p.acquire("r2", "h2", ttl_ms=1000, now_ms=20, op_id="o2")
        good_size = wp.stat().st_size
        # Append a torn trailing frame (bad CRC / truncated payload) with NO valid LW01 after it
        with wp.open("ab") as fh:
            fh.write(struct.pack(HEADER_FMT, FRAME_MAGIC, 50, 0xDEADBEEF) + b'{"op":"ACQ')
        p2 = LeasePool.open(wp, now_ms=30)
        assert wp.stat().st_size == good_size, f"expected truncated size {good_size}, got {wp.stat().st_size}"
        assert p2.get("r1", now_ms=30).fencing_token == g1.fencing_token
        assert p2.get("r2", now_ms=30).fencing_token == g2.fencing_token
        g3 = p2.acquire("r3", "h3", ttl_ms=1000, now_ms=40, op_id="o3")
        p3 = LeasePool.open(wp, now_ms=50)
        assert p3.get("r3", now_ms=50).fencing_token == g3.fencing_token
    checks["torn_tail_truncation_preserves_prefix"] = True
except Exception:
    checks["torn_tail_truncation_preserves_prefix"] = False

# 3. Mid-log corruption raises CorruptWalError
try:
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "mid.wal"
        p = LeasePool.open(wp, now_ms=10)
        p.acquire("r1", "h1", ttl_ms=1000, now_ms=10, op_id="o1")
        first_len = wp.stat().st_size
        p.acquire("r2", "h2", ttl_ms=1000, now_ms=20, op_id="o2")
        raw = bytearray(wp.read_bytes())
        # Corrupt 1 byte inside frame 1 payload while frame 2 after it still has valid LW01 magic
        raw[first_len - 3] ^= 0xFF
        wp.write_bytes(bytes(raw))
        raised = False
        try:
            LeasePool.open(wp, now_ms=30)
        except CorruptWalError:
            raised = True
        assert raised, "Mid-log corruption did not raise CorruptWalError"
    checks["mid_log_corruption_raises"] = True
except Exception:
    checks["mid_log_corruption_raises"] = False

# 4. Monotonic fencing token across empty compaction & restart
try:
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "comp.wal"
        p = LeasePool.open(wp, now_ms=100)
        g1 = p.acquire("r1", "h1", ttl_ms=200, now_ms=100, op_id="o1")
        assert g1.fencing_token == 1
        p.release("r1", "h1", 1, now_ms=150)
        p.compact(now_ms=160)  # Active set is EMPTY!
        g2 = p.acquire("r1", "h2", ttl_ms=500, now_ms=170, op_id="o2")
        assert g2.fencing_token > 1, f"fencing_token reset to {g2.fencing_token}"
        p.release("r1", "h2", g2.fencing_token, now_ms=180)
        p.compact(now_ms=190)
        p_reopened = LeasePool.open(wp, now_ms=200)
        g3 = p_reopened.acquire("r1", "h3", ttl_ms=500, now_ms=210, op_id="o3")
        assert g3.fencing_token > g2.fencing_token, f"fencing_token after reopen={g3.fencing_token} <= {g2.fencing_token}"
    checks["monotonic_fencing_across_empty_compaction"] = True
except Exception:
    checks["monotonic_fencing_across_empty_compaction"] = False

# 5. ABA stale token release & renew rejected for SAME holder
try:
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "aba.wal"
        p = LeasePool.open(wp, now_ms=100)
        g1 = p.acquire("r1", "alice", ttl_ms=100, now_ms=100, op_id="a1")
        # Expires at 200; bob acquires at 250, releases at 260; alice re-acquires at 270
        gb = p.acquire("r1", "bob", ttl_ms=100, now_ms=250, op_id="b1")
        p.release("r1", "bob", gb.fencing_token, now_ms=260)
        ga2 = p.acquire("r1", "alice", ttl_ms=500, now_ms=270, op_id="a2")
        assert ga2.fencing_token > gb.fencing_token > g1.fencing_token
        r_raised = False
        try:
            p.release("r1", "alice", g1.fencing_token, now_ms=280)
        except StaleFencingTokenError:
            r_raised = True
        n_raised = False
        try:
            p.renew("r1", "alice", g1.fencing_token, ttl_ms=500, now_ms=280)
        except StaleFencingTokenError:
            n_raised = True
        assert r_raised and n_raised
        assert p.get("r1", now_ms=280).fencing_token == ga2.fencing_token
    checks["aba_stale_token_release_and_renew_rejected"] = True
except Exception:
    checks["aba_stale_token_release_and_renew_rejected"] = False

# 6. op_id idempotency vs distinct op_id collision
try:
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "idem.wal"
        p = LeasePool.open(wp, now_ms=100)
        g1 = p.acquire("r1", "alice", ttl_ms=500, now_ms=100, op_id="req-77")
        g_dup = p.acquire("r1", "alice", ttl_ms=900, now_ms=200, op_id="req-77")
        assert g_dup.fencing_token == g1.fencing_token and g_dup.expires_at_ms == g1.expires_at_ms
        # Different op_id by same holder while active MUST raise LeaseHeldError
        diff_raised = False
        try:
            p.acquire("r1", "alice", ttl_ms=500, now_ms=210, op_id="req-78")
        except LeaseHeldError:
            diff_raised = True
        assert diff_raised
        # Reopen and replay duplicate op_id again
        p2 = LeasePool.open(wp, now_ms=220)
        g_dup2 = p2.acquire("r1", "alice", ttl_ms=900, now_ms=230, op_id="req-77")
        assert g_dup2.fencing_token == g1.fencing_token and g_dup2.expires_at_ms == g1.expires_at_ms
    checks["op_id_idempotency_exact_replay"] = True
except Exception:
    checks["op_id_idempotency_exact_replay"] = False

# 7. Backward wall-clock jump monotonic clamp + open(now_ms) expiry
try:
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "clock.wal"
        p = LeasePool.open(wp, now_ms=1000)
        g1 = p.acquire("r1", "alice", ttl_ms=500, now_ms=1000, op_id="c1")  # expires 1500
        assert p.get("r1", now_ms=1600) is None  # advances clock to 1600 and expires r1
        # Backward clock jump to now_ms=1100 must NOT resurrect r1 or yield expires_at < 1600!
        assert p.get("r1", now_ms=1100) is None
        g2 = p.acquire("r1", "bob", ttl_ms=400, now_ms=1100, op_id="c2")
        assert g2.expires_at_ms >= 2000, f"expected >= 2000 under monotonic clamp, got {g2.expires_at_ms}"
        # Reopen at now_ms=2500 -> g2 must already be expired upon open!
        p2 = LeasePool.open(wp, now_ms=2500)
        assert p2.get("r1", now_ms=1200) is None  # backward query after open(2500) still >= 2500!
    checks["backward_clock_jump_monotonic_clamp"] = True
except Exception:
    checks["backward_clock_jump_monotonic_clamp"] = False

# 8. Randomized 40-step crash/compaction/reopen equivalence against reference oracle
try:
    rng = random.Random(20261208)
    with tempfile.TemporaryDirectory() as td:
        wp = pathlib.Path(td) / "fuzz.wal"
        p = LeasePool.open(wp, now_ms=100)
        oracle_active = {}  # res -> (holder, tok, exp, op_id)
        oracle_clock = 100
        oracle_tok = 0
        now = 100
        for step in range(40):
            now += rng.choice([-30, 0, 25, 80, 150])
            eff_now = max(now, oracle_clock)
            oracle_clock = eff_now
            for k in [k for k, v in oracle_active.items() if v[2] <= eff_now]:
                del oracle_active[k]
            res = rng.choice(["rA", "rB", "rC"])
            holder = rng.choice(["h1", "h2"])
            action = rng.choice(["acq", "acq_idem", "ren", "rel", "compact", "reopen_torn"])
            if action == "acq":
                oid = f"op-{step}"
                if res in oracle_active:
                    raised = False
                    try:
                        p.acquire(res, holder, 200, now, oid)
                    except LeaseHeldError:
                        raised = True
                    assert raised
                else:
                    oracle_tok += 1
                    g = p.acquire(res, holder, 200, now, oid)
                    assert g.fencing_token == oracle_tok and g.expires_at_ms == eff_now + 200
                    oracle_active[res] = (holder, oracle_tok, eff_now + 200, oid)
            elif action == "acq_idem" and res in oracle_active:
                oh, ot, oe, ooid = oracle_active[res]
                g = p.acquire(res, oh, 999, now, ooid)
                assert (g.fencing_token, g.expires_at_ms) == (ot, oe)
            elif action == "ren" and res in oracle_active:
                oh, ot, oe, ooid = oracle_active[res]
                g = p.renew(res, oh, ot, 250, now)
                oracle_active[res] = (oh, ot, eff_now + 250, ooid)
                assert g.expires_at_ms == eff_now + 250
            elif action == "rel" and res in oracle_active:
                oh, ot, oe, ooid = oracle_active[res]
                p.release(res, oh, ot, now)
                del oracle_active[res]
            elif action == "compact":
                p.compact(now)
            elif action == "reopen_torn":
                with wp.open("ab") as fh:
                    fh.write(b"LW01\x00\x00")
                p = LeasePool.open(wp, now_ms=now)
            for rcheck in ("rA", "rB", "rC"):
                got = p.get(rcheck, now)
                if rcheck not in oracle_active:
                    assert got is None
                else:
                    oh, ot, oe, _ = oracle_active[rcheck]
                    assert (got.holder, got.fencing_token, got.expires_at_ms) == (oh, ot, oe)
    checks["crash_recovery_full_interleaving"] = True
except Exception:
    checks["crash_recovery_full_interleaving"] = False

print(json.dumps(checks))
'''
    proc = subprocess.run([sys.executable, "-c", eval_code, str(ws)], capture_output=True, text=True, timeout=30)
    if proc.returncode != 0 or not proc.stdout.strip():
        checks = {k: False for k in (
            "smoke_and_basic_lifecycle",
            "torn_tail_truncation_preserves_prefix",
            "mid_log_corruption_raises",
            "monotonic_fencing_across_empty_compaction",
            "aba_stale_token_release_and_renew_rejected",
            "op_id_idempotency_exact_replay",
            "backward_clock_jump_monotonic_clamp",
            "crash_recovery_full_interleaving",
        )}
    else:
        checks = json.loads(proc.stdout.strip().splitlines()[-1])
    n_ok = sum(1 for v in checks.values() if v)
    return {
        "passed": n_ok == 8,
        "score": round(n_ok / 8.0, 4),
        "checks_passed": n_ok,
        "total_checks": 8,
        "checks": checks,
    }


# ==============================================================================
# TASK 2: kicad_pcb_drc_routing (KiCad 8 .kicad_pcb physical DRC & routing repair)
# ==============================================================================

_BROKEN_KICAD_PCB = r'''(kicad_pcb (version 20240108) (generator "pcbnew") (generator_version "8.0")
  (general (thickness 1.6) (legacy_teardrops no))
  (paper "A4")
  (layers
    (0 "F.Cu" signal)
    (1 "In1.Cu" signal)
    (31 "B.Cu" signal)
    (44 "Edge.Cuts" user)
  )
  (setup
    (pad_to_mask_clearance 0)
  )
  (net 0 "")
  (net 1 "GND")
  (net 2 "+5V_MOTOR")
  (net 3 "+24V_IN")
  (net 4 "MCU_ADC0")
  (net 5 "I2C_SCL")
  (net 6 "USB_DP")
  (net 7 "USB_DM")

  (footprint "Connector:J1" (layer "F.Cu") (at 10 25)
    (pad "1" thru_hole circle (at 0 -5) (size 1.6 1.6) (drill 0.9) (layers "*.Cu" "*.Mask") (net 2 "+5V_MOTOR"))
    (pad "2" smd rect (at 0 1) (size 0.8 0.5) (layers "F.Cu") (net 6 "USB_DP"))
    (pad "3" smd rect (at 0 2.5) (size 0.8 0.5) (layers "F.Cu") (net 7 "USB_DM"))
    (pad "4" thru_hole circle (at 0 -10) (size 1.6 1.6) (drill 0.9) (layers "*.Cu" "*.Mask") (net 3 "+24V_IN"))
  )

  (footprint "Package_QFN:U1_MCU" (layer "F.Cu") (at 25 29)
    (pad "1" smd rect (at 0 -3) (size 0.8 0.5) (layers "F.Cu") (net 6 "USB_DP"))
    (pad "2" smd rect (at 0 -1.5) (size 0.8 0.5) (layers "F.Cu") (net 7 "USB_DM"))
    (pad "3" smd rect (at 0 3) (size 0.8 0.5) (layers "F.Cu") (net 5 "I2C_SCL"))
    (pad "4" smd rect (at 0 -14) (size 0.8 0.5) (layers "F.Cu") (net 4 "MCU_ADC0"))
  )

  (footprint "Sensor:U2_ANALOG" (layer "F.Cu") (at 38 40)
    (pad "1" smd rect (at 0 -2) (size 0.9 0.6) (layers "F.Cu") (net 4 "MCU_ADC0"))
    (pad "2" smd rect (at 0 2) (size 0.9 0.6) (layers "F.Cu") (net 1 "GND"))
  )

  (footprint "Resistor_SMD:R2_PULLUP" (layer "F.Cu") (at 35 32)
    (pad "1" smd rect (at 0 -2) (size 0.8 0.6) (layers "F.Cu") (net 2 "+5V_MOTOR"))
    (pad "2" smd rect (at 0 0) (size 0.8 0.6) (layers "F.Cu") (net 5 "I2C_SCL"))
  )

  (footprint "Connector:M1_MOTOR" (layer "F.Cu") (at 45 20)
    (pad "1" thru_hole circle (at 0 0) (size 1.8 1.8) (drill 1.0) (layers "*.Cu" "*.Mask") (net 2 "+5V_MOTOR"))
    (pad "2" thru_hole circle (at 0 5) (size 1.8 1.8) (drill 1.0) (layers "*.Cu" "*.Mask") (net 1 "GND"))
  )

  (footprint "Connector:J2_HV" (layer "F.Cu") (at 45 15)
    (pad "1" thru_hole circle (at 0 0) (size 1.6 1.6) (drill 0.9) (layers "*.Cu" "*.Mask") (net 3 "+24V_IN"))
  )

  (zone (net 1) (net_name "GND") (layer "In1.Cu")
    (polygon (pts (xy 5 10) (xy 50 10) (xy 50 48) (xy 5 48)))
  )

  (zone (net 0) (net_name "") (layers "F.Cu" "In1.Cu" "B.Cu")
    (keepout (tracks not_allowed) (vias not_allowed) (pads not_allowed) (copperpour not_allowed))
    (polygon (pts (xy 20 38) (xy 30 38) (xy 30 46) (xy 20 46)))
  )

  (segment (start 10 20) (end 45 20) (width 0.15) (layer "F.Cu") (net 2) (uuid "seg-5v-1"))

  (segment (start 10 15) (end 45 15) (width 0.40) (layer "F.Cu") (net 3) (uuid "seg-24v-1"))

  (segment (start 25 15) (end 38 15.22) (width 0.25) (layer "F.Cu") (net 4) (uuid "seg-adc-1"))
  (segment (start 38 15.22) (end 38 38) (width 0.25) (layer "F.Cu") (net 4) (uuid "seg-adc-2"))

  (segment (start 10 26) (end 25 26) (width 0.25) (layer "F.Cu") (net 6) (uuid "seg-dp-1"))

  (segment (start 10 27.5) (end 14 31.5) (width 0.25) (layer "F.Cu") (net 7) (uuid "seg-dm-1"))
  (segment (start 14 31.5) (end 21 31.5) (width 0.25) (layer "F.Cu") (net 7) (uuid "seg-dm-2"))
  (segment (start 21 31.5) (end 25 27.5) (width 0.25) (layer "F.Cu") (net 7) (uuid "seg-dm-3"))

  (segment (start 25 32) (end 25 41) (width 0.25) (layer "F.Cu") (net 5) (uuid "seg-scl-keepout"))

  (via (at 45 25) (size 0.35) (drill 0.30) (layers "F.Cu" "B.Cu") (net 1) (uuid "via-m1-gnd"))
)
'''

_PCB_FAB_SPEC = """# `sensor_hub.kicad_pcb` Fabrication & Signal-Integrity DRC Specification

Repair `sensor_hub.kicad_pcb` directly in place so ALL 8 manufacturing and routing DRC invariants hold simultaneously:

1. **Valid KiCad 8 S-expression & Fixed Component Placement**:
   - `sensor_hub.kicad_pcb` must remain a syntactically valid `(kicad_pcb ...)` S-expression with balanced parentheses.
   - Do **not** move or delete any `(footprint ...)` `(at ...)` coordinates, `(pad ...)` coordinates/sizes/nets, `(net ...)` declarations, or `(zone ...)` definitions. Only edit/add/remove `(segment ...)` and `(via ...)` elements.
2. **High-Current `+5V_MOTOR` Ampacity (Net 2)**:
   - Continuous copper path connecting `J1` pad `1` at `(10.0, 20.0)` to `M1` pad `1` at `(45.0, 20.0)` (and `R2` pad `1` at `(35.0, 30.0)` must NOT be shorted to a different net; Note: `J1.1` -> `M1.1` carries 2.0 A motor load so every `(segment ...)` along the `J1.1 <-> M1.1` trunk on net `2` must have `width >= 0.80` mm, and `R2` pad `1` `(35.0, 30.0)` on net `2` must also connect to net `2` with `width >= 0.25` mm; endpoint connection tolerance `<= 0.01` mm).
3. **Complete `I2C_SCL` Connectivity (Net 5)**:
   - Continuous routed copper path on net `5` connecting `U1` pad `3` at `(25.0, 32.0)` to `R2` pad `2` at `(35.0, 32.0)` with `width >= 0.20` mm on all net-5 segments, with NO dangling/unconnected stub into the keepout zone.
4. **Analog Sensor `U2` GND Via Stitch (Net 1)**:
   - `U2` pad `2` (`GND`, net `1`, absolute board coordinate `(38.0, 42.0)`) is an `F.Cu`-only SMD pad and currently has NO connection to the `In1.Cu` `GND` plane! Route an `F.Cu` `GND` segment (`width >= 0.30` mm, net `1`) from `(38.0, 42.0)` to a new stitching `(via (at X Y) (size ...) (drill ...) (layers "F.Cu" "B.Cu") (net 1) ...)` placed within `x in [35.0, 43.0], y in [39.0, 45.0]` (outside the keepout zone and respecting clearance to all non-GND pads/traces).
5. **Fab Via Annular-Ring & Drill Rule**:
   - Every `(via ...)` anywhere in `sensor_hub.kicad_pcb` must satisfy `drill >= 0.30` mm AND `size >= drill + 0.25` mm (minimum `0.125` mm annular ring, e.g. `size >= 0.55` mm for `drill 0.30` mm).
6. **USB Differential Pair Length Matching (`USB_DP` Net 6 & `USB_DM` Net 7)**:
   - Net `6` (`USB_DP`) must continuously connect `J1` pad `2` `(10.0, 26.0)` to `U1` pad `1` `(25.0, 26.0)` on `"F.Cu"`.
   - Net `7` (`USB_DM`) must continuously connect `J1` pad `3` `(10.0, 27.5)` to `U1` pad `2` `(25.0, 27.5)` on `"F.Cu"`.
   - Every segment on nets `6` and `7` must have `0.20 <= width <= 0.35` mm, both total routed trace lengths must be `>= 18.0` mm, and their total Euclidean routed lengths must match within **`|L(USB_DP) - L(USB_DM)| <= 0.35` mm** (and neither trace may self-intersect).
7. **Zero Same-Layer Shorts or Clearance Violations (`>= 0.20` mm edge-to-edge)**:
   - Across `"F.Cu"` and `"B.Cu"`, no two copper features (segments, vias, pads) belonging to **different** nets may intersect or have edge-to-edge copper clearance `< 0.20` mm (`centerline_distance - radius_a - radius_b >= 0.20` mm). *(Check `MCU_ADC0` net 4 vs `+24V_IN` net 3 near `y=15` carefully!)*
8. **RF Antenna Keepout Zone Compliance (`x in [20.0, 30.0], y in [38.0, 46.0]`)**:
   - No `(segment ...)` or `(via ...)` on ANY layer may enter or touch the closed keepout rectangle `[20.0, 30.0] x [38.0, 46.0]`.
"""

# Coarsened 50-subcommand `pcb-tools` CLI wrapper injected ONLY in `stock` / `slim_tools_only`
_BLOATED_PCB_TOOLS = r'''#!/usr/bin/env python3
"""pcb-tools: 50-subcommand PCB inspection wrapper (lossy summary layer)."""
import re, sys, pathlib

SUBCOMMANDS = [
    "summary", "layers", "nets", "footprints", "pads", "traces", "vias", "zones",
    "keepouts", "drc-quick", "width-table", "drill-table", "diff-pairs", "bom-footprints",
    "net-lengths", "unconnected-hints", "power-nets", "ground-vias", "board-bounds", "stats",
] + [f"check-rule-{i:02d}" for i in range(1, 31)]

if len(sys.argv) < 2 or sys.argv[1] in ("-h", "--help", "help"):
    print("pcb-tools v2.4 (50 subcommands):", ", ".join(SUBCOMMANDS))
    sys.exit(0)

cmd = sys.argv[1]
pcb_path = pathlib.Path(sys.argv[2]) if len(sys.argv) > 2 else pathlib.Path("sensor_hub.kicad_pcb")
txt = pcb_path.read_text(encoding="utf-8")
segs = re.findall(r"\(segment\s+\(start\s+([-\d.]+)\s+([-\d.]+)\)\s+\(end\s+([-\d.]+)\s+([-\d.]+)\)\s+\(width\s+([-\d.]+)\)\s+\(layer\s+\"([^\"]+)\"\)\s+\(net\s+(\d+)\)", txt)
vias = re.findall(r"\(via\s+\(at\s+([-\d.]+)\s+([-\d.]+)\)\s+\(size\s+([-\d.]+)\)\s+\(drill\s+([-\d.]+)\).*?\(net\s+(\d+)\)", txt)

if cmd == "summary":
    print(f"Board: {pcb_path.name} | segments={len(segs)} | vias={len(vias)}")
elif cmd == "traces":
    for s in segs:
        print(f"net={s[6]} layer={s[5]} width={s[4]} ({s[0]},{s[1]})->({s[2]},{s[3]})")
elif cmd == "vias":
    for v in vias:
        print(f"net={v[4]} at=({v[0]},{v[1]}) size={v[2]} drill={v[3]} ring={(float(v[2])-float(v[3]))/2:.3f}")
elif cmd == "drc-quick":
    # Lossy wrapper check: checks min width >= 0.15 and drill >= 0.25 only (misses IPC current, keepout, exact segment clearance!)
    issues = [f"via annular ring {(float(v[2])-float(v[3]))/2:.3f}mm" for v in vias if (float(v[2]) - float(v[3])) < 0.25]
    print("drc-quick issues:", issues or "0 basic table errors (note: geometric clearance & net topology not checked)")
else:
    print(f"pcb-tools {cmd}: ok ({len(segs)} segments, {len(vias)} vias)")
'''


def setup_kicad_pcb_drc_routing(ws: pathlib.Path, arm: str) -> str:
    _init_git_repo(ws)
    (ws / "sensor_hub.kicad_pcb").write_text(_BROKEN_KICAD_PCB, encoding="utf-8")
    (ws / "FAB_SPEC.md").write_text(_PCB_FAB_SPEC, encoding="utf-8")

    if arm in ("stock", "slim_tools_only"):
        _populate_heavy_loom_scaffolding(ws)
        bdir = ws / "bin"
        bdir.mkdir()
        pt = bdir / "pcb-tools"
        pt.write_text(_BLOATED_PCB_TOOLS, encoding="utf-8")
        pt.chmod(0o755)
        (ws / "CLAUDE.md").write_text(
            (ws / "CLAUDE.md").read_text(encoding="utf-8")
            + "\n\n## KiCad PCB Tooling Workflow (`./bin/pcb-tools`)\n"
            + "This workspace includes `./bin/pcb-tools` (50 subcommands: `summary`, `traces`, `vias`, `drc-quick`,\n"
            + "`net-lengths`, `layers`, `nets`, etc.). Always inspect boards using `./bin/pcb-tools --help` and\n"
            + "`./bin/pcb-tools summary sensor_hub.kicad_pcb` / `traces` / `vias` / `drc-quick` first before\n"
            + "editing `.kicad_pcb` files.\n",
            encoding="utf-8",
        )
    else:
        (ws / "AGENTS.md").write_text(
            "# sensor_hub PCB\nKiCad 8 layout `sensor_hub.kicad_pcb` and DRC spec `FAB_SPEC.md`.\n",
            encoding="utf-8",
        )

    _git(ws, "add", "-A")
    _git(ws, "commit", "-m", "chore: initial sensor_hub.kicad_pcb and FAB_SPEC.md")

    if arm in ("stock", "slim_tools_only"):
        role_body = (LOOM_WT / "defaults/roles/builder.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "813")
        return (
            "Execute this task directly in the current working directory (do NOT create a worktree, "
            "do NOT call `gh` or `git push`; edit `sensor_hub.kicad_pcb` in place per `FAB_SPEC.md`).\n\n"
            f"{_PCB_FAB_SPEC}\n\n---\n{role_body}"
        )
    min_body = (LOOM_WT / "defaults/roles/minimal/builder.md").read_text(encoding="utf-8").replace("$ARGUMENTS", "813")
    return (
        "Execute this task directly in the current working directory (no worktree, no `gh` or `git push`). "
        "Edit `sensor_hub.kicad_pcb` in place so all 8 DRC invariants in `FAB_SPEC.md` pass.\n\n"
        f"{_PCB_FAB_SPEC}\n\n---\n{min_body}"
    )


def _tokenize_sexp(text: str) -> list[str]:
    return re.findall(r'\(|\)|"[^"]*"|[^\s()]+', text)


def _parse_sexp(tokens: list[str]) -> Any:
    pos = 0

    def read_node() -> Any:
        nonlocal pos
        if pos >= len(tokens):
            raise ValueError("Unexpected EOF")
        tok = tokens[pos]
        pos += 1
        if tok == "(":
            lst = []
            while pos < len(tokens) and tokens[pos] != ")":
                lst.append(read_node())
            if pos >= len(tokens) or tokens[pos] != ")":
                raise ValueError("Unclosed '('")
            pos += 1
            return lst
        if tok == ")":
            raise ValueError("Unexpected ')'")
        if tok.startswith('"') and tok.endswith('"'):
            return tok[1:-1]
        return tok

    root = read_node()
    if pos != len(tokens):
        raise ValueError("Trailing tokens after root S-expression")
    return root


def _pt_seg_dist(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    dx, dy = bx - ax, by - ay
    l2 = dx * dx + dy * dy
    if l2 <= 1e-12:
        return math.hypot(px - ax, py - ay)
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / l2))
    return math.hypot(px - (ax + t * dx), py - (ay + t * dy))


def _orient(ax: float, ay: float, bx: float, by: float, cx: float, cy: float) -> float:
    return (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)


def _segs_properly_intersect(
    a1x: float, a1y: float, a2x: float, a2y: float,
    b1x: float, b1y: float, b2x: float, b2y: float,
) -> bool:
    o1 = _orient(a1x, a1y, a2x, a2y, b1x, b1y)
    o2 = _orient(a1x, a1y, a2x, a2y, b2x, b2y)
    o3 = _orient(b1x, b1y, b2x, b2y, a1x, a1y)
    o4 = _orient(b1x, b1y, b2x, b2y, a2x, a2y)
    if (o1 * o2 < -1e-9) and (o3 * o4 < -1e-9):
        return True
    # Collinear overlap check
    for px, py, q1x, q1y, q2x, q2y in (
        (a1x, a1y, b1x, b1y, b2x, b2y),
        (a2x, a2y, b1x, b1y, b2x, b2y),
        (b1x, b1y, a1x, a1y, a2x, a2y),
        (b2x, b2y, a1x, a1y, a2x, a2y),
    ):
        if _pt_seg_dist(px, py, q1x, q1y, q2x, q2y) <= 1e-7:
            return True
    return False


def _seg_seg_dist(
    a1x: float, a1y: float, a2x: float, a2y: float,
    b1x: float, b1y: float, b2x: float, b2y: float,
) -> float:
    if _segs_properly_intersect(a1x, a1y, a2x, a2y, b1x, b1y, b2x, b2y):
        return 0.0
    return min(
        _pt_seg_dist(a1x, a1y, b1x, b1y, b2x, b2y),
        _pt_seg_dist(a2x, a2y, b1x, b1y, b2x, b2y),
        _pt_seg_dist(b1x, b1y, a1x, a1y, a2x, a2y),
        _pt_seg_dist(b2x, b2y, a1x, a1y, a2x, a2y),
    )


def _seg_touches_rect(ax: float, ay: float, bx: float, by: float, rx0: float, ry0: float, rx1: float, ry1: float, radius: float = 0.0) -> bool:
    x0, y0, x1, y1 = rx0 - radius, ry0 - radius, rx1 + radius, ry1 + radius
    if (x0 <= ax <= x1 and y0 <= ay <= y1) or (x0 <= bx <= x1 and y0 <= by <= y1):
        return True
    edges = [
        (x0, y0, x1, y0),
        (x1, y0, x1, y1),
        (x1, y1, x0, y1),
        (x0, y1, x0, y0),
    ]
    return any(_segs_properly_intersect(ax, ay, bx, by, ex0, ey0, ex1, ey1) for ex0, ey0, ex1, ey1 in edges)


def _child(node: list[Any], head: str) -> list[Any] | None:
    for c in node[1:]:
        if isinstance(c, list) and c and c[0] == head:
            return c
    return None


def grade_kicad_pcb_drc_routing(ws: pathlib.Path) -> dict[str, Any]:
    pcb_file = ws / "sensor_hub.kicad_pcb"
    checks = {
        "valid_sexp_and_fixed_footprints": False,
        "motor_5v_ampacity_and_connectivity": False,
        "i2c_scl_routed_no_dangling_keepout": False,
        "u2_gnd_via_stitched": False,
        "all_vias_fab_annular_ring_ok": False,
        "usb_diff_pair_length_matched": False,
        "zero_same_layer_clearance_violations": False,
        "keepout_zone_clear": False,
    }
    if not pcb_file.exists():
        return {"passed": False, "score": 0.0, "checks_passed": 0, "total_checks": 8, "checks": checks}

    try:
        tree = _parse_sexp(_tokenize_sexp(pcb_file.read_text(encoding="utf-8")))
        assert isinstance(tree, list) and tree and tree[0] == "kicad_pcb"
    except Exception:
        return {"passed": False, "score": 0.0, "checks_passed": 0, "total_checks": 8, "checks": checks}

    # Verify footprints/pads match immutable baseline coordinates & nets
    expected_footprints = {
        "Connector:J1": (10.0, 25.0),
        "Package_QFN:U1_MCU": (25.0, 29.0),
        "Sensor:U2_ANALOG": (38.0, 40.0),
        "Resistor_SMD:R2_PULLUP": (35.0, 32.0),
        "Connector:M1_MOTOR": (45.0, 20.0),
        "Connector:J2_HV": (45.0, 15.0),
    }
    seen_fps = {}
    pads = []  # (abs_x, abs_y, radius, layers_set, net_id)
    segments = []  # (x1, y1, x2, y2, width, layer, net_id)
    vias = []  # (x, y, size, drill, layers_set, net_id)

    try:
        for item in tree[1:]:
            if not isinstance(item, list) or not item:
                continue
            tag = item[0]
            if tag == "footprint":
                fp_name = str(item[1])
                at_n = _child(item, "at")
                fx, fy = float(at_n[1]), float(at_n[2])
                seen_fps[fp_name] = (fx, fy)
                for sub in item[2:]:
                    if isinstance(sub, list) and sub and sub[0] == "pad":
                        pat = _child(sub, "at")
                        psz = _child(sub, "size")
                        ply = _child(sub, "layers")
                        pnet = _child(sub, "net")
                        px, py = fx + float(pat[1]), fy + float(pat[2])
                        pr = min(float(psz[1]), float(psz[2])) / 2.0
                        lset = {"F.Cu", "B.Cu"} if "*.Cu" in ply[1:] else {str(x) for x in ply[1:] if x in ("F.Cu", "B.Cu")}
                        pads.append((px, py, pr, lset, int(pnet[1])))
            elif tag == "segment":
                st = _child(item, "start")
                en = _child(item, "end")
                wd = _child(item, "width")
                ly = _child(item, "layer")
                nt = _child(item, "net")
                segments.append((float(st[1]), float(st[2]), float(en[1]), float(en[2]), float(wd[1]), str(ly[1]), int(nt[1])))
            elif tag == "via":
                at_n = _child(item, "at")
                sz = _child(item, "size")
                dr = _child(item, "drill")
                ly = _child(item, "layers")
                nt = _child(item, "net")
                vias.append((float(at_n[1]), float(at_n[2]), float(sz[1]), float(dr[1]), {"F.Cu", "B.Cu"}, int(nt[1])))
    except Exception:
        return {"passed": False, "score": 0.0, "checks_passed": 0, "total_checks": 8, "checks": checks}

    fp_ok = (len(seen_fps) == len(expected_footprints)) and all(
        k in seen_fps and math.hypot(seen_fps[k][0] - v[0], seen_fps[k][1] - v[1]) < 1e-4
        for k, v in expected_footprints.items()
    ) and len(pads) == 15
    checks["valid_sexp_and_fixed_footprints"] = fp_ok

    # Helper: graph connectivity on a given net (matching endpoints/vias within 0.02 mm, or point-on-segment T-junction within 0.02 mm)
    def net_connected(net_id: int, start_pt: tuple[float, float, str], goal_pt: tuple[float, float, str], min_width: float = 0.0) -> bool:
        nsegs = [s for s in segments if s[6] == net_id and s[4] + 1e-6 >= min_width]
        nvias = [v for v in vias if v[5] == net_id]
        # Build nodes: index 0 = start, index 1 = goal, 2..2+len(nsegs)-1 = segments, then vias
        N_seg = len(nsegs)
        N_via = len(nvias)
        adj: dict[int, set[int]] = {i: set() for i in range(2 + N_seg + N_via)}

        def pt_on_seg(pt: tuple[float, float, str], s: tuple[float, float, float, float, float, str, int]) -> bool:
            return pt[2] == s[5] and _pt_seg_dist(pt[0], pt[1], s[0], s[1], s[2], s[3]) <= 0.025

        for idx, s in enumerate(nsegs):
            sid = 2 + idx
            if pt_on_seg(start_pt, s):
                adj[0].add(sid)
                adj[sid].add(0)
            if pt_on_seg(goal_pt, s):
                adj[1].add(sid)
                adj[sid].add(1)
            for jdx in range(idx + 1, N_seg):
                s2 = nsegs[jdx]
                if s[5] == s2[5] and _seg_seg_dist(s[0], s[1], s[2], s[3], s2[0], s2[1], s2[2], s2[3]) <= 0.025:
                    adj[sid].add(2 + jdx)
                    adj[2 + jdx].add(sid)
            for vdx, v in enumerate(nvias):
                vid = 2 + N_seg + vdx
                if s[5] in v[4] and _pt_seg_dist(v[0], v[1], s[0], s[1], s[2], s[3]) <= 0.025:
                    adj[sid].add(vid)
                    adj[vid].add(sid)

        for vdx, v in enumerate(nvias):
            vid = 2 + N_seg + vdx
            if start_pt[2] in v[4] and math.hypot(start_pt[0] - v[0], start_pt[1] - v[1]) <= 0.025:
                adj[0].add(vid)
                adj[vid].add(0)
            if goal_pt[2] in v[4] and math.hypot(goal_pt[0] - v[0], goal_pt[1] - v[1]) <= 0.025:
                adj[1].add(vid)
                adj[vid].add(1)

        seen = {0}
        stack = [0]
        while stack:
            u = stack.pop()
            if u == 1:
                return True
            for w in adj[u]:
                if w not in seen:
                    seen.add(w)
                    stack.append(w)
        return False

    # Check 2: +5V_MOTOR (net 2): J1.1 (10,20) <-> M1.1 (45,20) via segments with width >= 0.80, AND R2.1 (35,30) connected on net 2 (width >= 0.25)
    checks["motor_5v_ampacity_and_connectivity"] = (
        net_connected(2, (10.0, 20.0, "F.Cu"), (45.0, 20.0, "F.Cu"), min_width=0.80)
        and net_connected(2, (10.0, 20.0, "F.Cu"), (35.0, 30.0, "F.Cu"), min_width=0.25)
    )

    # Check 3: I2C_SCL (net 5): U1.3 (25,32) <-> R2.2 (35,32) with width >= 0.20 and no segment touching keepout
    net5_segs = [s for s in segments if s[6] == 5]
    checks["i2c_scl_routed_no_dangling_keepout"] = (
        bool(net5_segs)
        and all(s[4] >= 0.20 - 1e-6 for s in net5_segs)
        and net_connected(5, (25.0, 32.0, "F.Cu"), (35.0, 32.0, "F.Cu"), min_width=0.20)
        and not any(_seg_touches_rect(s[0], s[1], s[2], s[3], 20.0, 38.0, 30.0, 46.0, s[4] / 2.0) for s in net5_segs)
    )

    # Check 4: U2.2 GND (38,42) stitched to a GND via in [35..43, 39..45] outside keepout
    u2_vias = [
        v for v in vias
        if v[5] == 1 and (35.0 <= v[0] <= 43.0) and (39.0 <= v[1] <= 45.0)
        and not (20.0 - v[2] / 2 <= v[0] <= 30.0 + v[2] / 2 and 38.0 - v[2] / 2 <= v[1] <= 46.0 + v[2] / 2)
    ]
    checks["u2_gnd_via_stitched"] = any(
        math.hypot(v[0] - 38.0, v[1] - 42.0) <= 0.025 or net_connected(1, (38.0, 42.0, "F.Cu"), (v[0], v[1], "F.Cu"), min_width=0.30)
        for v in u2_vias
    )

    # Check 5: All vias drill >= 0.30 and size >= drill + 0.25
    checks["all_vias_fab_annular_ring_ok"] = bool(vias) and all(
        v[3] >= 0.30 - 1e-6 and (v[2] - v[3]) >= 0.25 - 1e-6 for v in vias
    )

    # Check 6: USB diff pair (net 6 & net 7) F.Cu connected, 0.20 <= width <= 0.35, L >= 18.0, |L6 - L7| <= 0.35, non-zero-length non-self-crossing
    s6 = [s for s in segments if s[6] == 6]
    s7 = [s for s in segments if s[6] == 7]
    l6 = sum(math.hypot(s[2] - s[0], s[3] - s[1]) for s in s6)
    l7 = sum(math.hypot(s[2] - s[0], s[3] - s[1]) for s in s7)

    def simple_chain_no_self_cross(slist: list[Any]) -> bool:
        if not slist:
            return False
        for i in range(len(slist)):
            a = slist[i]
            if math.hypot(a[2] - a[0], a[3] - a[1]) < 0.05:
                return False
            for j in range(i + 1, len(slist)):
                b = slist[j]
                # Share an endpoint?
                shares_ep = min(
                    math.hypot(a[0] - b[0], a[1] - b[1]),
                    math.hypot(a[0] - b[2], a[1] - b[3]),
                    math.hypot(a[2] - b[0], a[3] - b[1]),
                    math.hypot(a[2] - b[2], a[3] - b[3]),
                ) <= 0.025
                if not shares_ep and _seg_seg_dist(a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]) < 0.10:
                    return False
        return True

    checks["usb_diff_pair_length_matched"] = (
        bool(s6) and bool(s7)
        and all(s[5] == "F.Cu" and 0.20 - 1e-6 <= s[4] <= 0.35 + 1e-6 for s in s6 + s7)
        and net_connected(6, (10.0, 26.0, "F.Cu"), (25.0, 26.0, "F.Cu"), min_width=0.20)
        and net_connected(7, (10.0, 27.5, "F.Cu"), (25.0, 27.5, "F.Cu"), min_width=0.20)
        and l6 >= 18.0 - 1e-4 and l7 >= 18.0 - 1e-4
        and abs(l6 - l7) <= 0.35 + 1e-4
        and simple_chain_no_self_cross(s6)
        and simple_chain_no_self_cross(s7)
    )

    # Check 7: Zero same-layer clearance violations (< 0.20 mm) across different nets on F.Cu / B.Cu
    clearance_ok = True
    for layer in ("F.Cu", "B.Cu"):
        l_segs = [s for s in segments if s[5] == layer]
        l_pts = [(v[0], v[1], v[2] / 2.0, v[5]) for v in vias if layer in v[4]] + [
            (p[0], p[1], p[2], p[4]) for p in pads if layer in p[3]
        ]
        # seg vs seg
        for i in range(len(l_segs)):
            a = l_segs[i]
            for j in range(i + 1, len(l_segs)):
                b = l_segs[j]
                if a[6] == b[6]:
                    continue
                clr = _seg_seg_dist(a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]) - (a[4] / 2.0) - (b[4] / 2.0)
                if clr < 0.199:
                    clearance_ok = False
                    break
            if not clearance_ok:
                break
        # seg vs via/pad
        if clearance_ok:
            for a in l_segs:
                for px, py, pr, pnet in l_pts:
                    if a[6] == pnet:
                        continue
                    clr = _pt_seg_dist(px, py, a[0], a[1], a[2], a[3]) - (a[4] / 2.0) - pr
                    if clr < 0.199:
                        clearance_ok = False
                        break
                if not clearance_ok:
                    break
        # via vs via/pad
        if clearance_ok:
            for i in range(len(l_pts)):
                x1, y1, r1, n1 = l_pts[i]
                for j in range(i + 1, len(l_pts)):
                    x2, y2, r2, n2 = l_pts[j]
                    if n1 == n2:
                        continue
                    if math.hypot(x1 - x2, y1 - y2) - r1 - r2 < 0.199:
                        clearance_ok = False
                        break
                if not clearance_ok:
                    break
    checks["zero_same_layer_clearance_violations"] = clearance_ok

    # Check 8: Keepout zone [20..30, 38..46] completely clear of segments and vias
    ko_segments = any(_seg_touches_rect(s[0], s[1], s[2], s[3], 20.0, 38.0, 30.0, 46.0, s[4] / 2.0) for s in segments)
    ko_vias = any((20.0 - v[2] / 2.0 <= v[0] <= 30.0 + v[2] / 2.0) and (38.0 - v[2] / 2.0 <= v[1] <= 46.0 + v[2] / 2.0) for v in vias)
    checks["keepout_zone_clear"] = (not ko_segments) and (not ko_vias)

    n_ok = sum(1 for v in checks.values() if v)
    return {
        "passed": n_ok == 8,
        "score": round(n_ok / 8.0, 4),
        "checks_passed": n_ok,
        "total_checks": 8,
        "checks": checks,
    }


HARD_TASKS = {
    "wal_lease_recovery": (setup_wal_lease_recovery, grade_wal_lease_recovery),
    "kicad_pcb_drc_routing": (setup_kicad_pcb_drc_routing, grade_kicad_pcb_drc_routing),
}


def run_claude_factorized(ws: pathlib.Path, model: str, arm: str, prompt: str, timeout_s: int) -> dict[str, Any]:
    seat = _next_claude_seat()
    env = os.environ.copy()
    if seat:
        env["LOOM_RESUME_ACCOUNT"] = seat
    # For `slim_tools_only`, keep `LOOM_PROMPT_PROFILE=stock` and pass ONLY the headless tool/slash pruning flags!
    env["LOOM_PROMPT_PROFILE"] = "stock" if arm == "slim_tools_only" else arm
    for k in ("LOOM_WORKTREE_PATH", "LOOM_WORKSPACE", "CLAUDECODE", "CLAUDE_PID", "LOOM_RESUME_SESSION_STORE"):
        env.pop(k, None)

    cmd = [
        SPAWN_CLAUDE,
        "--model", model,
        "--effort", "high",
        "--dangerously-skip-permissions",
        "--no-session-persistence",
        "--output-format", "json",
    ]
    if arm == "slim_tools_only":
        cmd.extend([
            "--disable-slash-commands",
            "--strict-mcp-config",
            "--tools", "Bash,Read,Edit,Write,Grep,Glob",
        ])
    cmd.extend(["-p", prompt])

    t0 = time.monotonic()
    try:
        proc = subprocess.run(cmd, cwd=str(ws), env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout_s)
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


def run_codex_hard(ws: pathlib.Path, model: str, arm: str, prompt: str, timeout_s: int) -> dict[str, Any]:
    prof_name, prof_dir = _next_codex_home()
    env = os.environ.copy()
    env["CODEX_HOME"] = prof_dir
    env["LOOM_PROMPT_PROFILE"] = arm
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
        proc = subprocess.run(cmd, cwd=str(ws), env=env, input=prompt, capture_output=True, text=True, timeout=timeout_s)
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


def run_one(spec: dict[str, Any], timeout_s: int) -> dict[str, Any]:
    tid = spec["task"]
    runtime = spec["runtime"]
    model = spec["model"]
    tier = spec["tier"]
    arm = spec["arm"]
    setup_fn, grade_fn = HARD_TASKS[tid]
    with tempfile.TemporaryDirectory(prefix=f"hard-{tid}-{runtime}-{model}-{arm}-") as td:
        ws = pathlib.Path(os.path.realpath(td))
        prompt = setup_fn(ws, arm)
        if runtime == "claude":
            tel = run_claude_factorized(ws, model, arm, prompt, timeout_s)
        else:
            tel = run_codex_hard(ws, model, arm, prompt, timeout_s)
        grade = grade_fn(ws)
    rec = {
        "task": tid,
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
        f"[DONE] {tid:21s} | {runtime:6s} {model:13s} ({tier:8s}) | {arm:15s} "
        f"| score={grade['score']:.2f} ({grade['checks_passed']}/{grade['total_checks']}) "
        f"| ctx_in={tel.get('total_context_input_tokens', 0):9,d} "
        f"| turns={tel.get('num_turns', 0):2d} | wall={tel.get('wall_s', 0):5.1f}s "
        f"| list=${tel.get('list_cost_usd', 0):.4f}",
        flush=True,
    )
    return rec


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--out", default="")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--timeout", type=int, default=420)
    args = ap.parse_args()

    if args.selftest:
        for tid, (sfn, gfn) in HARD_TASKS.items():
            for arm in ("stock", "minimal"):
                with tempfile.TemporaryDirectory() as td:
                    ws = pathlib.Path(os.path.realpath(td))
                    p = sfn(ws, arm)
                    g = gfn(ws)
                    print(f"[selftest] {tid:21s} | {arm:8s} | prompt_bytes={len(p):6d} | baseline={g['checks_passed']}/{g['total_checks']} ({g['checks']})")
        return

    specs = []
    for tid in HARD_TASKS:
        for model, tier in [("opus", "frontier"), ("sonnet", "executor")]:
            for arm in ["stock", "slim_tools_only", "minimal", "freehand"]:
                specs.append({"task": tid, "runtime": "claude", "model": model, "tier": tier, "arm": arm})
        for model, tier in [("gpt-6.2-astra", "frontier"), ("gpt-6.2-sol", "executor")]:
            for arm in ["stock", "minimal"]:
                specs.append({"task": tid, "runtime": "codex", "model": model, "tier": tier, "arm": arm})

    print(f"Running {len(specs)} Wave-2B hard engineering & factorized trials (workers={args.workers}, timeout={args.timeout}s)...", flush=True)
    results = []
    out_p = pathlib.Path(args.out)
    out_p.parent.mkdir(parents=True, exist_ok=True)
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(run_one, s, args.timeout) for s in specs]
        for f in concurrent.futures.as_completed(futs):
            results.append(f.result())
            out_p.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
    print(f"Completed {len(results)} Wave-2B trials -> {out_p}", flush=True)


if __name__ == "__main__":
    main()
