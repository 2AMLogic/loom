# Linux daemon memory attribution during dispatch (#16591, parent #16587)

Dated 2026-12-03, two passes. This note extends
[`ci-telemetry-memory-attribution-11114.md`](ci-telemetry-memory-attribution-11114.md),
which measured idle and CI-telemetry polling and left the dispatch-time
baseline unresolved. Pass 1 (PR #16615) records a passive 32-minute window on a
v0.20.70 glibc daemon and ships the read-only `loom-daemon allocator-probe`
sampler. Pass 2 enables jemalloc statistics (`--enable-stats`) in the Linux
daemon binary, pairs fresh in-process `stats.*` counters with `allocator-probe`
and `daemon.log`, exercises the 20,000-child `proc_exec::run_bounded` replay
under the daemon's linked jemalloc, and records an 80-minute passive check on a
live v0.20.78 jemalloc daemon.
**In this note "MB" means MiB (2^20 bytes)**, as in the October report.

> **Allocator history (#16645, Pass 2).** Pass 1 measured v0.20.70 on glibc
> 2.39, where Rust's allocator was glibc malloc. #16645 switched the Linux
> `loom-daemon` binary's `#[global_allocator]` to `tikv-jemallocator = "0.6"`,
> but with default features only (`tikv-jemalloc-sys` builds jemalloc with
> `--disable-stats` unless the `stats` feature is enabled), and with no IPC or
> log reader. Pass 2 enables `stats` on `tikv-jemallocator` / `tikv-jemalloc-sys`
> and exposes refreshed `stats.allocated`, `stats.active`, `stats.resident` and
> `stats.retained` values on both `Request::AllocatorStats` (paired into
> `allocator-probe`) and the periodic `allocator:` log line. Once a release
> carrying Pass 2 is deployed, one uninterrupted six-hour `allocator-probe`
> window on a production Linux daemon completes both the 30-minute paired
> counter check and the six-hour post-fix verification on #16591.

## Verdict

- **All of the memory is in glibc thread arenas, and it is still growing five
  hours after start.** 98.5 % of RSS (99.4 % of anonymous memory) sat in 154
  non-main-arena heaps; the main arena's `[heap]` held 40 MB. Over the window
  RSS rose from 6,962 to 7,325 MB (+362 MB, +12.0 MB/min by least squares,
  5-minute medians rising in every block), and the heaps' resident bytes rose
  by the same amount.
- **No heap ever gave memory back.** Across 28 per-heap snapshots over 27
  minutes, not one of 154-160 heaps shrank; 33 heaps were committed to their
  full 64 MB. With glibc's default 128 KiB trim threshold a chunk freed at a
  heap's top hands the excess back; a threshold that has ratcheted upward is
  what keeps a 64 MB heap from ever qualifying.
- **The split between a growing live heap and pages the allocator merely
  retains is not observable from outside the process.** `/proc/<pid>/mem` is
  denied (`yama.ptrace_scope=1`), attaching a debugger to a shared production
  daemon is not an option, and v0.20.70 has no allocator counters. A
  later window needs in-process counters for the allocator the daemon then
  runs (jemalloc after #16645; see the note at the top).
- **On the real path, the retention is allocator retention, and a glibc threshold pin removes
  it.** 20,000 `proc_exec::run_bounded` child processes replayed under glibc's
  default policy ended with a 0.55 MB live heap inside 145 MB of arena memory
  (RSS 179 MB); the same run with pinned thresholds ended with a 0.56 MB live
  heap inside 5.7 MB (RSS 61 MB).
- **Fix is #16645, verification pending.** Moving the daemon to jemalloc (not
  a glibc threshold pin, which this PR does not ship) is the mitigation. The
  six-hour same-PID window the issue requires cannot be run from a builder
  session; #16591 stays open for it.

## Environment

| item | value |
|---|---|
| host | `loom-crew-6`, AWS Linux `7.0.0-1018-aws`, 16 vCPU, 63 GiB RAM, shared dispatch worker running up to 12 sweeps |
| daemon | PID 168499, started 2026-12-02T20:09:51Z, `loom-daemon 0.20.70 (commit fd95044, built 2026-12-02T03:13:42Z)`, flags `--work-finder --no-health-gate`, supervised by systemd, `LOOM_WORKSPACE=/home/ubuntu/loom-daemon` |
| allocator | glibc 2.39 (`2.39-0ubuntu8.12`); `ldd` lists libc/libm/libgcc_s only and the binary carries no jemalloc or mimalloc symbol, so Rust's `System` allocator is glibc malloc. `MALLOC_*` and `GLIBC_TUNABLES` unset |
| access | same user, read-only `/proc` only: `smaps_rollup`, `status`, `stat`, `maps`, `smaps`. No attach, no signals, no writes to the daemon or its state |
| sampling | every 5 s: `Rss`, `Pss`, `Anonymous` from `smaps_rollup`, `VmHWM`, `Threads` from `status`, CPU and fault counters from `stat`, child-process counts from a `/proc` walk. Every 60 s: every VMA from `smaps`, grouped by owner; daemon-log event counts by byte offset; state-file sizes. A second sampler recorded each heap's readable size and RSS every 60 s |
| heap recognition | glibc reserves each non-main arena heap as a `HEAP_MAX_SIZE` (64 MB) aligned region and grows it by `mprotect`-ing the region's `PROT_NONE` tail. A region is counted as a heap when its anonymous VMAs sum to exactly 64 MB and one of them starts on the 64 MB boundary |

## Time series (384 samples, 00:46:18Z to 01:18:13Z, 31.9 min)

The daemon was 4 h 36 min old at the first sample. `VmHWM` was 7,057 MB
when the window opened, so the process had already been 95 MB above its
start-of-window RSS at some earlier point.

| figure | first | last | min | max | median |
|---|---|---|---|---|---|
| RSS (MB) | 6,962.4 | 7,324.6 | 6,954.2 | 7,324.9 | 7,117.1 |
| PSS (MB) | 6,937.1 | 7,302.4 | 3,626.6 | 7,302.6 | 7,098.2 |
| Anonymous (MB) | 6,905.4 | 7,267.6 | 6,897.1 | 7,267.8 | 7,060.0 |
| Threads | 56 | 57 | 52 | 241 | 57 |
| Direct children | 12 | 15 | 11 | 74 | 14 |

Net change +362.2 MB RSS, +362.2 MB anonymous, in 1,915 s. Least-squares
slope +11.98 MB/min (RSS and anonymous alike). The series never fell more
than 9 MB below its first sample; its maximum is its last sample, and
Anonymous memory ended at 7,268 MB (the RSS maximum is 7,324.9 MB).

5-minute medians (RSS / anonymous MB, threads):

| minutes | 0-5 | 5-10 | 10-15 | 15-20 | 20-25 | 25-30 | 30-32 |
|---|---|---|---|---|---|---|---|
| RSS | 6,979.2 | 7,017.3 | 7,075.1 | 7,172.4 | 7,230.1 | 7,242.5 | 7,322.9 |
| Anonymous | 6,922.1 | 6,960.3 | 7,018.0 | 7,115.3 | 7,173.1 | 7,185.4 | 7,265.9 |
| Threads | 58 | 58 | 55 | 57 | 56 | 59 | 59 |

Other counters over the window: `utime` +242 s and `stime` +175 s (0.22
cores); 4,353,604 minor faults (2,273/s, 8.9 MB/s of first-touch pages), 0
major faults; descendants' RSS, reported separately and excluded from every
daemon column above, had a median of 5,732 MB across a median of 25 processes.

A reading 39 minutes after the window, taken with the shipped
`loom-daemon allocator-probe` from the build in this PR: 7,903,624 kB RSS in
165 heaps (39 full) at 01:57:02Z — about 10 MB/min since the window closed,
in the same place.

## Workload during the window

Events appended to `~/.loom/daemon.log` (+5.97 MB, 3.1 KiB/s):

| event | total | per minute |
|---|---|---|
| `git_spawn exit` (`checkout_ff`, `prompt_tree`) | 12,739 | 399.1 |
| `ratification_lane` | 651 | 20.4 |
| `sweep_registry` | 592 | 18.5 |
| `worktree_reaper` | 267 | 8.4 |
| `merge_observation` | 182 | 5.7 |
| `work_finder` (INFO / WARN) | 137 / 27 | 4.3 / 0.8 |
| `claim_reconciliation` | 139 | 4.4 |
| `role_runner` | 99 | 3.1 |
| `self_spawn` (lease renew, token ranking) | 91 | 2.9 |
| `checkout_ff` passes | 66 | 2.1 |

State at the first and last sample: `~/.loom/step-dispatch/stage-entry.json`
296,762 -> 302,311 B; `fleet-sync-status.json` 132,379 -> 132,811 B;
`activity.db` 7,987,200 B (unchanged); `ram-peaks.json` 43,660 B;
`lease-renew/` 2,028 -> 2,412 B. The CI telemetry ledger and journal the
October report measured do not exist on this host (no `.loom/state/`; CI
telemetry is not configured here), so none of its ledger figures apply.

## Where the bytes are

Owner breakdown from `/proc/168499/smaps` (566-1,161 VMAs across the per-minute snapshots):

| owner | first sample | last sample |
|---|---|---|
| glibc thread-arena heaps (resident) | 7,025,696 kB in 154 heaps (30 full) | 7,395,756 kB in 160 heaps (33 full) |
| `[heap]` (main arena) | 41,080 kB | 41,388 kB |
| thread stacks | 2,620 kB | 3,388 kB (6,088 kB at the 241-thread burst) |
| other anonymous | 272 kB | 272 kB |
| file-backed | 59,880 kB | 59,848 kB |

The heaps held 98.5 % of RSS and 99.4 % of anonymous memory at the first sample, and 99.8 % of the growth
(+370,060 kB of +370,892 kB anonymous). At the last sample the largest heap
was 64.0 MB, the median heap 45.1 MB, and the 160 heaps summed to 7,222 MB.

Per-heap series (28 snapshots, 27.0 min): a heap's readable size grew in 28
heap-snapshots and **shrank in none**; 9 heaps appeared and 2 disappeared;
across the heaps present throughout, committed bytes +275.5 MB and resident
bytes +273.3 MB.

Arena count: glibc's default arena cap on this host was measured separately
with a C program holding 1 KiB in each of N live threads: 200 threads produced
126 concurrent heaps, 100 produced 100, and `MALLOC_ARENA_MAX=4` produced 3.
The daemon's 154 heaps therefore belong to roughly one hundred arenas, each
free to open a second 64 MB heap once its first is committed in full.

## What this establishes, and what it does not

Measured: the growth is in glibc's non-main arenas; it continues at hour five;
heaps never shrink; a third of them are full.

Consistent with those facts: glibc's dynamic thresholds. By default an
allocation of 128 KiB or more is a private mapping returned on free, and a
heap whose free top exceeds 128 KiB is trimmed. When a private mapping is
freed, glibc raises the mmap threshold to that chunk's size and the trim
threshold to twice that, up to 32 MiB and 64 MiB. One multi-megabyte transcript
or diff read and dropped is enough: from then on buffers of that size are
served from arenas, and a heap's free top must approach the heap's full
64 MB before anything is returned. Zero shrinks in 27 minutes across 160
heaps, half of the partial ones with 20 MB or more still uncommitted, is
what a ratcheted trim threshold predicts and what a 128 KiB one does not.

Not excluded: a live heap that is itself growing inside those arenas (state
that scales with issues, sweeps or sessions). The counters that separate the
two — bytes in chunks the program still holds versus bytes in free chunks —
exist only inside the process (`malloc_info`, `mallinfo2`). This pass could not
read them, so **this note attributes the memory to the allocator's arenas and
names the retention mechanism as the likely cause; it does not measure the
live heap.**

## Pass 2 (2026-12-03): jemalloc counter wiring, 20,000-child replay, and v0.20.78 passive check

### Why v0.20.78 could not emit in-process jemalloc counters

On `loom-crew-1`, the supervised production daemon (`PID 3669355`, `loom-daemon 0.20.78`, commit `c3a2e87`, built `2026-12-03T06:01:16Z`, started `2026-12-03T06:21:32Z`) already links `tikv-jemallocator = "0.6"` from #16645 alongside `LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libjemalloc.so.2`. Two gaps prevented reading `stats.allocated`, `stats.active`, `stats.resident` and `stats.retained` from `PID 3669355`:

1. `tikv-jemallocator = "0.6"` without `features = ["stats"]` configures `tikv-jemalloc-sys` with `--disable-stats` (`tikv-jemalloc-sys-0.6.1/build.rs:285-291`), so `mallctl("stats.*")` is compiled out (`ENOENT`).
2. `loom-daemon` had neither an IPC query nor a periodic log line exposing `mallctl` values, and `kernel.yama.ptrace_scope = 1` blocks external inspection.

### Instrumentation shipped in Pass 2

- **Compile-time jemalloc statistics on Linux** (`loom-daemon/Cargo.toml`): enables `features = ["stats"]` on `tikv-jemallocator` and `tikv-jemalloc-sys` under `cfg(target_os = "linux")`.
- **Refreshed in-process reader** (`loom-daemon/src/allocator/jemalloc.rs`, installed by `loom-daemon/src/main.rs`): serializes an `epoch` `mallctl` advance followed by `stats.allocated`, `stats.active`, `stats.resident`, `stats.retained`, `stats.metadata` and `stats.mapped` reads. Binaries that keep the system allocator (`loom-tools`, `--lib` unit tests) leave the reader uninstalled and report `None` rather than reading an idle jemalloc arena.
- **IPC pairing in `allocator-probe`** (`Request::AllocatorStats` -> `Response::AllocatorStats { pid, stats }` in `loom-daemon/src/types.rs`, `ipc.rs`, `cli/allocator_probe.rs`): each sample queries the daemon socket (2 s timeout) and writes `jemalloc_allocated_bytes`, `jemalloc_active_bytes`, `jemalloc_resident_bytes` and `jemalloc_retained_bytes` only when `resp.pid == pid` and `/proc/<pid>/stat` `starttime` is unchanged (`NA` against pre-Pass-2 daemons, non-daemon PIDs, or off Linux).
- **Startup and periodic `allocator:` log line** (`loom-daemon/src/daemon_service.rs`, `allocator/mod.rs`): emits `allocator: site=startup|periodic pid=... rss_kb=... pss_kb=... anon_kb=... vmhwm_kb=... threads=... jemalloc_epoch=... allocated_bytes=... active_bytes=... resident_bytes=... retained_bytes=... metadata_bytes=... mapped_bytes=...` every 600 s by default (`LOOM_DAEMON_ALLOCATOR_MONITOR_SECS=0` disables).

### Repeatable 20,000-child `proc_exec::run_bounded` replay under linked jemalloc

Committed as `loom-daemon/tests/allocator_jemalloc.rs::replay_run_bounded_churn_jemalloc` (plus the fast CI check `run_bounded_churn_keeps_live_heap_flat_under_jemalloc`). Same host class (`loom-crew-1`, Ubuntu 24.04, glibc 2.39, `rustc 1.98.1`), debug test binary with `#[global_allocator] static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;`: 8 concurrent `spawn_blocking` workers x 2,500 iterations = **20,000 child processes** through `proc_exec::run_bounded` over a 2-worker tokio runtime (51.78 s elapsed), 1 KiB-192 KiB per child with every 40th up to 3 MiB:

| checkpoint | RSS (MB) | anon (MB) | `VmHWM` (MB) | `allocated` (MB) | `active` (MB) | `resident` (MB) | `retained` (MB) | `metadata` (MB) |
|---|---|---|---|---|---|---|---|---|
| `replay_start` (0) | 8.87 | 1.52 | 8.89 | 0.35 | 0.46 | 5.09 | 3.54 | 4.68 |
| `step_208` (~1,664) | 46.28 | 38.05 | 58.59 | 3.85 | 4.73 | 42.30 | 82.64 | 8.74 |
| `step_624` (~4,992) | 54.87 | 46.64 | 70.84 | 3.68 | 4.58 | 51.34 | 121.61 | 8.81 |
| `step_1040` (~8,320, peak) | 68.88 | 60.64 | 75.66 | 5.59 | 6.52 | 66.22 | 118.24 | 8.79 |
| `step_1664` (~13,312) | 50.96 | 42.73 | 78.41 | 3.79 | 4.73 | 47.34 | 151.12 | 8.79 |
| `step_2080` (~16,640) | 59.56 | 51.33 | 79.07 | 3.97 | 4.94 | 56.59 | 155.87 | 8.80 |
| `step_2496` (~19,968) | 65.20 | 56.96 | 80.33 | 3.35 | 4.29 | 62.39 | 155.07 | 8.82 |
| `replay_end` (20,000) | 64.52 | 56.29 | 80.33 | 2.35 | 3.30 | 61.64 | 155.82 | 8.80 |

Matched comparison across all three allocator configurations on the 20,000-child `proc_exec::run_bounded` workload:

| allocator | end RSS (MB) | end anon (MB) | live heap (MB) | allocator resident / system (MB) | virtual retained (MB) | glibc 64 MB heaps |
|---|---|---|---|---|---|---|
| glibc 2.39 default (Pass 1) | 179.2 | 131.5 | 0.55 (`in_use`) | 145.0 (`system`, 144.4 free) | n/a | 34 (221.6 MB committed) |
| glibc 2.39 pinned (Pass 1) | 61.1 | 15.6 | 0.56 (`in_use`) | 5.7 (`system`, 5.2 free) | n/a | 35 (9.6 MB committed) |
| linked jemalloc 5.3 (`#16645` + `stats`) | 64.5 | 56.3 | 2.35 (`allocated`) | 61.6 (`resident`; `active` 3.30, `metadata` 8.80) | 155.8 (`retained`) | 0 |

Findings from the jemalloc replay:

1. **Live Rust allocations stay flat.** Across 20,000 `run_bounded` children, `stats.allocated` stays between 3.18 MB and 5.59 MB while 8 workers hold in-flight stdout buffers and drops to 2.35 MB (`2,466,240 B`) once the workers join. `proc_exec::run_bounded` does not leak heap allocations.
2. **RSS shrinks mid-run as jemalloc decays dirty pages** (e.g., `68.88 MB` at `step_1040` -> `50.96 MB` at `step_1664`), capping `VmHWM` at `80.33 MB` (`-64 %` end RSS vs default glibc's `179.2 MB`).
3. **`stats.retained` is virtual address space, not resident RAM.** At `replay_end`, `stats.retained` is `155.82 MB` (`163,393,536 B`) of `MADV_DONTNEED`-decommitted virtual extents while kernel `Anonymous` is `56.29 MB` (`57,636 kB`), bounded by `stats.resident` (`61.64 MB`).

### Passive 80-minute observation of live v0.20.78 jemalloc dispatch (`loom-crew-1`)

While building and running Pass 2 on `loom-crew-1`, `/proc/3669355` (`loom-daemon 0.20.78`, commit `c3a2e87`, started `2026-12-03T06:21:32Z`, hours 3.0 to 4.3 of multi-repo dispatch; state sizes `activity.db` 35 MB, `daemon.log` 99 MB, `stage-entry.json` 374 KiB, `ram-peaks.json` 90.5 KiB) was sampled read-only:

| UTC timestamp | daemon age | RSS (MB) | PSS (MB) | Anonymous (MB) | `VmHWM` (MB) | threads | `heap_regions` |
|---|---|---|---|---|---|---|---|
| `09:22:29Z` | 3 h 01 m | 768.1 | 738.8 | 724.3 | 941.2 | 48 | 0 |
| `09:27:10Z` | 3 h 06 m | 699.3 | n/a (`status`) | 653.5 | 941.2 | 48 | 0 |
| `10:01:17Z` | 3 h 40 m | 701.8 | 678.6 | 654.6 | 941.2 | 48 | 0 |
| `10:33:50Z` | 4 h 12 m | 681.5 | 658.9 | 641.6 | 941.2 | 53 | 0 |
| `10:42:01Z` (`allocator-probe`) | 4 h 20 m | 692.7 | 668.9 | 646.9 | 941.2 | 47 | 0 |
| `10:42:06Z` (`allocator-probe`) | 4 h 21 m | 703.5 | 679.5 | 657.6 | 941.2 | 72 | 0 |

Over 80 minutes of active fleet dispatch (hours 3.0-4.3), RSS moved **-64.7 MB** (`768.1 -> 703.5 MB`) and Anonymous **-66.7 MB** (`724.3 -> 657.6 MB`), with `VmHWM` unchanged at **941.2 MB** (`963,820 kB`) since start — contrasting directly with v0.20.70 glibc (`7,324.6 MB` at hour 5.1, `+11.98 MB/min`, zero shrinks). Because `0.20.78` predates `Request::AllocatorStats` and `--enable-stats`, `allocator-probe` degraded cleanly to `NA` on the four jemalloc columns.

## Limits

- Pass 1's production series (32 min on `loom-crew-6`, v0.20.70 glibc) and Pass 2's passive check (80 min on `loom-crew-1`, v0.20.78 jemalloc) had no in-process `stats.*` counters in the deployed daemon binary.
- Heap recognition (`heap_*`) is a heuristic on 64 MB VMA reservations for glibc 2.39; jemalloc extents appear in `other_anon_rss_kb` and are broken down inside the process by `jemalloc_*_bytes`.
- PSS swings with child processes sharing the binary; Anonymous (`anon_kb`) paired with `jemalloc_allocated_bytes` and `jemalloc_resident_bytes` is the authoritative comparison.
- Both the 30-minute production paired-counter window and the six-hour same-PID post-fix window require a deployed release containing Pass 2 (`--enable-stats` + `Request::AllocatorStats`) with RSS-triggered restarts (#16593) disabled.

## Reproduction and post-roll live verification

```bash
# 1. Repeatable 20,000-child jemalloc regression workload (local / CI host)
cargo test --locked -p loom-daemon --test allocator_jemalloc -- --ignored --nocapture replay_run_bounded_churn_jemalloc

# 2. Post-roll 6-hour live verification + paired jemalloc counters (same PID, RSS restart disabled)
#    Warm-up definition: first 60 minutes after daemon start (hour 0..1); compare hourly medians
#    across hours 1..6 against the 300 MiB tolerance (last post-warm-up hourly median minus first).
loom-daemon allocator-probe --duration-secs 21600 --interval-secs 5 --out /tmp/alloc-probe-6h.tsv
```

## Acceptance criteria map

- **Passive Linux baseline (complete, PR #16615):** Environment, Time series, Workload (`v0.20.70` glibc, 384 samples, 31.9 min).
- **Early/late in-process jemalloc counters paired with `allocator-probe` over 30+ min of Linux dispatch (instrumentation shipped in Pass 2; live production run open):** `loom-daemon` now compiles jemalloc with `--enable-stats`, logs `allocator:` snapshots, and serves `Request::AllocatorStats` to `allocator-probe` (`jemalloc_allocated_bytes`, `jemalloc_active_bytes`, `jemalloc_resident_bytes`, `jemalloc_retained_bytes`). Requires a post-Pass-2 release on a Linux worker to record the live 30+ minute production series.
- **Fix implicated source + repeatable regression workload (candidate fix #16645 exercised in Pass 2):** `tests/allocator_jemalloc.rs` exercises 160 children in CI and 20,000 `proc_exec::run_bounded` children in `replay_run_bounded_churn_jemalloc`, confirming flat live `stats.allocated` (`2.35 MB` end) and `64.5 MB` end RSS (`-64 %` vs default glibc), corroborated passively on `loom-crew-1` `v0.20.78` (`-64.7 MB` RSS over 80 min at hours 3.0-4.3, `VmHWM` `941.2 MB`). Incident stays open until the post-roll paired production series confirms no residual non-`run_bounded` growth.
- **Six continuous hours post-fix on one PID with RSS restart disabled (open):** tracked on #16591; run the 6-hour `allocator-probe` command above once Pass 2 is deployed.
