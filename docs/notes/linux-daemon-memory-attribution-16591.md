# Linux daemon memory attribution during dispatch (#16591, parent #16587)

Dated 2026-12-03, three passes. This note extends
[`ci-telemetry-memory-attribution-11114.md`](ci-telemetry-memory-attribution-11114.md),
which measured idle and CI-telemetry polling and left the dispatch-time
baseline unresolved. Pass 1 (PR #16615) records a passive 32-minute window on a
v0.20.70 glibc daemon and ships the read-only `loom-daemon allocator-probe`
sampler. Pass 2 (PR #16702) enables jemalloc statistics (`--enable-stats`) in the Linux
daemon binary, pairs fresh in-process `stats.*` counters with `allocator-probe`
and `daemon.log`, exercises the 20,000-child `proc_exec::run_bounded` replay
under the daemon's linked jemalloc, and records an 80-minute passive check on a
live v0.20.78 jemalloc daemon. Pass 3 pairs those counters with `allocator-probe`
over a full hour of dispatch on v0.20.84, locates the growth that #16645 left
in glibc's arenas for the bundled C libraries, pins them at startup, and ships
`loom-daemon allocator-report` for the six-hour verdict.
**In this note "MB" means MiB (2^20 bytes)**, as in the October report.

> **Allocator history (#16645, Pass 2).** Pass 1 measured v0.20.70 on glibc
> 2.39, where Rust's allocator was glibc malloc. #16645 switched the Linux
> `loom-daemon` binary's `#[global_allocator]` to `tikv-jemallocator = "0.6"`,
> but with default features only (`tikv-jemalloc-sys` builds jemalloc with
> `--disable-stats` unless the `stats` feature is enabled), and with no IPC or
> log reader. Pass 2 enables `stats` on `tikv-jemallocator` / `tikv-jemalloc-sys`
> and exposes refreshed `stats.allocated`, `stats.active`, `stats.resident` and
> `stats.retained` values on both `Request::AllocatorStats` (paired into
> `allocator-probe`) and the periodic `allocator:` log line. Pass 3 found that
> this moves only Rust allocations: the bundled C libraries stay on glibc, whose
> arenas still grow, so it pins glibc as well (`allocator/glibc.rs`).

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
- **Pass 3 traced most of the observed anonymous growth to glibc.**
  On v0.20.84 RSS rose 433 MiB between daemon ages 9 and 69 minutes. During that hour,
  86.7 % of the anonymous growth sat in glibc's arenas, which now serve only the bundled C
  libraries, against a flat live Rust heap. The daemon pins glibc at startup
  (`M_ARENA_MAX` 4, thresholds 128 KiB) and the same churn leaves 3 reservations
  instead of 25-49. The six-hour post-fix window is still open.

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

## Pass 3 (2026-12-03): post-roll paired capture on v0.20.84, the residual growth located, and `allocator-report`

### What shipped

- **`loom-daemon allocator-report <tsv>`** reads an `allocator-probe` capture back and applies
  the window rule this issue sets for the six-hour check. The daemon's first hour is warm-up
  (`--warmup-secs`, default 3600) and enters no median; buckets of daemon age (`--bucket-secs`,
  default 3600) list median and peak RSS, PSS and anonymous memory beside the paired jemalloc
  counters. A bucket counts once it holds at least half its expected samples. From the first
  counting bucket through the last, every bucket must count and the samples must cover
  `--min-duration-secs` (default 21600) at the probe cadence. Consecutive readings can
  establish a bucket boundary by bracketing it. At an unobserved boundary, the window starts
  or ends at the nearest reading inside the bucket. The verdict compares the last RSS
  median minus the first with `--tolerance-mib` (default 300). Exit `0` means within tolerance,
  `6` means over it, and `3` means the probe could not establish a continuous comparison window
  on one PID.
- **`# daemon_started=`** in the probe's metadata: the sampled process's wall-clock start time
  (`/proc/stat` `btime` plus `starttime`), so a capture can be placed against the daemon's age on
  any host. `allocator-report` takes it from the TSV, then `--daemon-started`, then this host's
  boot time.
- **`heap_regions`, `heap_rss_kb` and `glibc_*` fields on the ten-minute `allocator:` line**, so
  the daemon's own series carries the 64 MiB reservations and the glibc policy below without an
  external sampler.
- **glibc pinned for the C libraries** (`loom-daemon/src/allocator/glibc.rs`, the first call in
  `main`): `mallopt(M_ARENA_MAX, 4)`, `mallopt(M_TRIM_THRESHOLD, 128 KiB)` and
  `mallopt(M_MMAP_THRESHOLD, 128 KiB)`. Setting the thresholds explicitly switches off glibc's
  dynamic mmap-threshold adjustment, and the cap replaces eight arenas per core. Rust allocations
  never reach glibc, so the policy shapes only the bundled C libraries' footprint; the cost is
  that their allocating threads share four arenas.

### Why glibc still matters after #16645

`#[global_allocator] = tikv_jemallocator::Jemalloc` moves Rust allocations to jemalloc. The C
libraries the binary bundles — `libsqlite3-sys`, `zstd-sys`, `aws-lc-sys` and `ring` — keep
allocating through glibc malloc, and glibc gives every concurrently allocating thread its own
arena: the 64 MiB reservation that Pass 1 found never shrinking. The v0.20.84 daemon carries
both allocators: `libjemalloc` is absent from `/proc/2596936/maps` (only `tikv-jemalloc-sys` is
linked, statically), and `LD_PRELOAD`, `MALLOC_*` and `GLIBC_TUNABLES` are unset in its
environment. Pass 2's v0.20.78 daemon on this host ran with
`LD_PRELOAD=libjemalloc.so.2`, which is why its `heap_regions` were `0` and its RSS fell.

### Environment (capture)

| item | value |
|---|---|
| host | `loom-crew-1`, AWS Linux, 8 vCPU shared dispatch worker (load average 16-18 during the window) |
| daemon | PID 2596936, started 2026-12-03T22:51:02Z, `loom-daemon 0.20.84 (commit 1665012, built 2026-12-03T22:29:49Z)`, no flags, supervised by systemd (`loom-daemon.service`, `Restart=always`), `LOOM_WORKSPACE=/home/ubuntu/loom-daemon` |
| build | `1665012` is tag `v0.20.84` and contains the #16702 merge `6e125d709`: the first deployed daemon able to serve `Request::AllocatorStats` |
| allocator | Rust: linked jemalloc 5.3 with `--enable-stats`. C libraries: glibc 2.39 malloc, default policy |
| RSS restart mitigation | Unverified for this capture. v0.20.84 includes RSS-triggered restarts (`226218ff2`). The capture records one PID throughout, but lacks the effective `autonomous.autoUpdate.restartAboveRssBytes` value. |
| access | same user, read-only `/proc` plus the daemon socket through `allocator-probe`; no attach, no signals |
| sampling | `loom-daemon allocator-probe --pid 2596936 --duration-secs 3600 --interval-secs 5` from the installed v0.20.84 |

### Paired series (720 samples, 23:00:15Z to 00:00:12Z, 60.0 min)

The daemon was 9 min 13 s old at the first sample and 69 min 10 s old at the last. The window
closed with `# done rows=720` on the same PID (`starttime` 20465732 throughout); 718 samples
carry all four jemalloc columns (two socket queries timed out and read `NA`).

| figure | first | last | min | max | median | change | slope |
|---|---|---|---|---|---|---|---|
| RSS (MiB) | 636.2 | 1,069.6 | 620.9 | 1,250.2 | 917.0 | +433.4 | +7.78 MiB/min |
| PSS (MiB) | 607.4 | 1,066.1 | 516.4 | 1,226.8 | 891.1 | +458.7 | +7.95 MiB/min |
| Anonymous (MiB) | 584.0 | 1,063.2 | 568.4 | 1,206.1 | 874.7 | +479.2 | +8.06 MiB/min |
| jemalloc `allocated` (MiB) | 357.2 | 377.6 | 343.2 | 541.2 | 401.2 | +20.4 | +0.66 MiB/min |
| jemalloc `active` (MiB) | 447.2 | 501.1 | 444.8 | 641.9 | 516.5 | +53.8 | +1.12 MiB/min |
| jemalloc `resident` (MiB) | 539.4 | 600.3 | 522.3 | 804.4 | 642.9 | +60.9 | +1.25 MiB/min |
| jemalloc `retained`, virtual (MiB) | 1,191.6 | 3,676.4 | 1,191.6 | 3,676.4 | 2,938.4 | +2,484.8 | +32.90 MiB/min |
| glibc 64 MiB reservations, resident (MiB) | 63.7 | 479.3 | 63.7 | 479.3 | 255.5 | +415.6 | +6.77 MiB/min |
| other anonymous (MiB) | 511.8 | 570.8 | 496.1 | 752.9 | 610.0 | +59.0 | +1.25 MiB/min |
| thread stacks (MiB) | 7.1 | 11.7 | 7.0 | 19.3 | 11.5 | +4.6 | |
| anonymous minus jemalloc `resident` (MiB) | 44.5 | 462.9 | 8.6 | 497.3 | 237.1 | +418.4 | |

Threads ran 44 to 436 (median 72); `heap_regions` stayed at 127 for the whole hour (128 at
00:05Z). `VmHWM` rose from 748.0 to 1,307.8 MiB.

5-minute medians (MiB, threads):

| minutes | 0-5 | 5-10 | 10-15 | 15-20 | 20-25 | 25-30 | 30-35 | 35-40 | 40-45 | 45-50 | 50-55 | 55-60 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| RSS | 704.0 | 775.7 | 811.3 | 823.0 | 874.9 | 874.1 | 949.7 | 974.7 | 1,020.6 | 1,074.7 | 1,106.5 | 1,149.4 |
| Anonymous | 651.3 | 722.6 | 761.2 | 779.6 | 826.2 | 837.3 | 908.6 | 941.3 | 986.9 | 1,030.9 | 1,064.4 | 1,105.1 |
| glibc reservations | 93.4 | 124.9 | 162.2 | 191.5 | 221.3 | 251.2 | 283.9 | 316.7 | 351.5 | 395.9 | 434.3 | 474.0 |
| jemalloc `allocated` | 389.0 | 384.9 | 391.6 | 391.1 | 395.2 | 388.4 | 396.6 | 406.3 | 420.8 | 418.6 | 418.6 | 410.4 |
| jemalloc `resident` | 595.1 | 621.2 | 633.8 | 616.9 | 635.9 | 616.5 | 644.1 | 648.1 | 663.8 | 675.0 | 665.6 | 672.5 |
| Threads | 68 | 74 | 76 | 76 | 86 | 70 | 70 | 74 | 70 | 58 | 68 | 65 |

### Where the growth is

- **86.7 % of the hour's anonymous growth (+415.6 of +479.2 MiB) is resident bytes inside the
  64 MiB reservations, and that series only rises**: its first sample is its minimum and its last
  its maximum, and every 5-minute median is higher than the one before. Their shapes are glibc's,
  not jemalloc's: at 23:28:37Z 98 of the 127 reservations held a single 132 KiB readable VMA at
  the 64 MiB boundary (a fresh non-main arena), seven held 24 MiB, none was fully committed.
- **The live Rust heap is flat.** jemalloc `allocated` stayed between 343 and 541 MiB with a
  5-minute median near 390-420 MiB while the thread count swung 44 to 436; it ended +20.4 MiB
  from where it began.
- **jemalloc's resident pages lag the live heap and give memory back.** `resident` fell in
  three of the twelve blocks (633.8 -> 616.9, 635.9 -> 616.5 and 675.0 -> 665.6) and ended
  +60.9 MiB; its growth tracks `metadata` (6.2 -> 64.7 MiB between the daemon's startup line and
  its 23:51:49Z line), which scales with the 2.5 GiB of virtual extents jemalloc retained, not
  with live data.
- **The rest of anonymous memory is accounted for.** At 00:05:53Z the daemon's 495 anonymous
  VMAs split into 128 reservations (719.6 MiB virtual, 393.8 MiB resident) and 367 other VMAs
  (4,299.1 MiB virtual, 602.2 MiB resident). The other VMAs are jemalloc's extents: their
  virtual size matches `mapped` + `retained` from the daemon's own line 14 minutes earlier
  (751.8 + 3,427.2 = 4,179.0 MiB) and their resident bytes match `resident` minus `metadata`
  (657.3 - 64.7 = 592.6 MiB). Nothing is left unexplained once the reservations are attributed
  to glibc.

The daemon's own ten-minute lines for PID 2596936 during the window agree with the probe (MiB):

| UTC | daemon age | RSS | PSS | Anonymous | `allocated` | `active` | `resident` | `retained` | `metadata` | threads |
|---|---|---|---|---|---|---|---|---|---|---|
| `23:01:49Z` | 10 m 47 s | 657.6 | 628.4 | 604.9 | 369.7 | 467.9 | 570.3 | 1,375.9 | 35.1 | 57 |
| `23:11:49Z` | 20 m 47 s | 807.3 | 777.3 | 754.9 | 411.7 | 511.4 | 642.4 | 2,212.4 | 45.4 | 90 |
| `23:21:49Z` | 30 m 47 s | 849.9 | 822.1 | 802.9 | 406.6 | 524.5 | 630.1 | 2,691.8 | 52.0 | 104 |
| `23:31:49Z` | 40 m 47 s | 887.4 | 864.5 | 842.8 | 357.5 | 473.4 | 620.9 | 2,993.3 | 56.7 | 107 |
| `23:41:49Z` | 50 m 47 s | 1,008.0 | 983.5 | 964.9 | 420.0 | 542.6 | 662.9 | 3,187.9 | 60.3 | 88 |
| `23:51:49Z` | 60 m 47 s | 1,067.8 | 1,052.0 | 1,035.7 | 404.3 | 532.3 | 657.3 | 3,427.2 | 64.7 | 58 |

Pass 1 measured RSS growth of 11.98 MiB/min on v0.20.70, with Rust and C allocations both
on glibc. Pass 3 measured 7.78 MiB/min on v0.20.84, with Rust on jemalloc. During Pass 3,
glibc arenas accounted for 415.6 MiB of the 479.2 MiB increase in anonymous memory (86.7 %).
The two captures used different hosts and daemon ages, so the fraction of the original growth
removed by #16645 remains unknown.

### `allocator-report` on this capture

The installed v0.20.84 probe predates `# daemon_started=`, so the report took the daemon's start
from this host's boot time (`2026-12-03T22:51:02Z`, matching systemd). The original report
exited `3` and gave a total capture span of 3602 s. Only the final nine minutes fell after the
default warm-up, too few samples for even one hourly median to count. With the warm-up lifted
and five-minute buckets, the recorded run below exited `6`.

```text
$ loom-daemon allocator-report /tmp/alloc-probe-16591-pass3.tsv --warmup-secs 0 --bucket-secs 300 --min-duration-secs 1800
allocator-report (issue #16591): pid=2596936 daemon_started=2026-12-03T22:51:02.320+00:00 (start source: host boot time)
samples=720 skipped=0 span_secs=3602 interval_secs=5 gaps=0 longest_gap_secs=0
first_sample=2026-12-03T23:00:15Z daemon_age_secs=553 last_sample=2026-12-04T00:00:12Z daemon_age_secs=4150
warmup_secs=0 warmup_samples=0 post_warmup_samples=720
jemalloc_paired_samples=718 (of 720 post-warm-up)
buckets by daemon age (bucket_secs=300; counting needs >=50% coverage):
    #  age_from    age_to samples coverage    rss_med  rss_peak   pss_med  anon_med      alloc    active  resident  retained  anon-resid  counting
    1       300       600      10      17%      683.0     711.9     653.7     630.4      382.8     477.6     604.0    1208.3       41.6  no
    2       600       900      60     100%      707.5     843.1     678.6     654.7      389.0     487.4     585.0    1731.9       71.6  yes
    3       900      1200      60     100%      780.2     881.6     750.5     727.4      385.3     497.8     630.1    2036.0      105.9  yes
    4      1200      1500      60     100%      809.7     910.1     780.9     761.6      389.9     498.4     631.3    2282.7      139.6  yes
    5      1500      1800      60     100%      828.8     938.1     801.6     784.1      391.3     505.0     623.3    2522.0      171.8  yes
    6      1800      2100      60     100%      871.4     993.3     846.4     827.5      396.0     507.2     635.9    2716.4      202.4  yes
    7      2100      2400      60     100%      888.1     960.9     864.2     846.6      387.4     501.5     615.2    2862.2      232.7  yes
    8      2400      2700      60     100%      957.7    1025.9     935.7     916.4      400.4     518.0     654.2    3020.2      262.5  yes
    9      2700      3000      60     100%      982.4    1060.8     965.0     948.3      408.7     528.8     651.8    3130.4      296.0  yes
   10      3000      3300      60     100%     1024.9    1127.4    1012.9     990.8      420.3     543.0     665.7    3213.1      333.9  yes
   11      3300      3600      60     100%     1076.6    1173.2    1055.6    1036.3      416.0     543.7     663.2    3346.5      376.2  yes
   12      3600      3900      60     100%     1125.4    1250.2    1100.8    1083.5      426.9     549.7     671.3    3417.1      413.7  yes
   13      3900      4200      50      83%     1149.5    1230.7    1125.2    1105.1      407.3     534.1     667.5    3591.9      456.1  yes
net_rss_median_change=+442.0 MiB (last counting bucket minus first) tolerance=300 MiB
rss_slope=+467.0 MiB/hour (least squares over post-warm-up samples)
verdict=tolerance_exceeded
```

The `anon-resid` column is anonymous memory minus jemalloc's resident bytes: it climbs 71.6 ->
456.1 MiB while `alloc` stays near 390-427 MiB, which is the finding below in one line. The
partial first bucket (17 % coverage) is listed but not compared.

### Matched replay of the C-library churn

`loom-daemon/tests/allocator_glibc.rs::c_library_churn_leaves_bounded_glibc_arenas_once_pinned`
runs four waves of 24 fresh threads, each thread compressing and decompressing a 256 KiB buffer
four times with the bundled zstd and filling and querying an in-memory SQLite database — the
bundled C libraries' `malloc`/`free` churn, on a new thread each time. glibc's defaults and the
pin run in separate child test processes (`mallopt` is process-wide and an arena is never
destroyed). Debug test binary, same host, two runs each; MiB:

| glibc policy | 64 MiB reservations after | resident in them | anonymous | RSS |
|---|---|---|---|---|
| defaults (8 arenas per core, dynamic thresholds) | 49 / 25 | 26.5 / 13.2 | 30.3 / 17.0 | 37.3 / 24.0 |
| pinned (`M_ARENA_MAX` 4, thresholds 128 KiB) | 3 / 3 | 0.4 / 0.5 | 4.3 / 4.3 | 11.4 / 11.4 |

The test asserts the pinned child's reservations stay at or below the cap and the unpinned
child's exceed it.

### Workload during the window

`daemon.log` grew by 10.09 MiB (48,743 lines: 45,010 `INFO`, 3,347 `WARN`) between 23:00:15Z and
23:59:59Z, 59.7 minutes; the daemon rotated the file at 00:00Z into `daemon.log.2026-12-03`.

| event | total | per minute |
|---|---|---|
| `git_spawn exit` (`checkout_ff` 11,337, `prompt_tree` 5,434, `workspace_resync` 2,582, `daemon_root_freshness` 8) | 19,361 | 324.1 |
| `role_runner` | 1,419 | 23.7 |
| `ratification_lane` | 1,326 | 22.2 |
| `sweep_registry` | 1,010 | 16.9 |
| `self_spawn` (step leases, token ranking, lease reaping) | 729 | 12.2 |
| `worktree_reaper` | 524 | 8.8 |
| `claim_reconciliation` | 305 | 5.1 |
| `merge_observation` | 270 | 4.5 |
| `work_finder` | 246 | 4.1 |

State sizes: `~/.loom/step-dispatch/stage-entry.json` 335,027 B at 23:08:58Z and 332,617 B at
00:05Z; `activity.db` 37,527,552 -> 37,634,048 B; `ram-peaks.json` 93,840 -> 94,308 B;
`fleet-sync-status.json` 115,390 B at 00:05Z; `lease-renew/` 53 entries (2,646 B) at 00:00Z.
The state grew by about 100 KiB while anonymous memory grew by 479 MiB.

## Limits

- Pass 1's production series (32 min on `loom-crew-6`, v0.20.70 glibc) and Pass 2's passive check (80 min on `loom-crew-1`, v0.20.78 jemalloc) had no in-process `stats.*` counters in the deployed daemon binary.
- Heap recognition (`heap_*`) is a heuristic on 64 MiB VMA reservations for glibc 2.39. In the jemalloc daemon those reservations are glibc's arenas serving the bundled C libraries (Pass 3), plus any jemalloc extent that happens to start on a 64 MiB boundary; jemalloc's other extents appear in `other_anon_rss_kb` and are broken down inside the process by `jemalloc_*_bytes`.
- PSS swings with child processes sharing the binary; Anonymous (`anon_kb`) paired with `jemalloc_allocated_bytes` and `jemalloc_resident_bytes` is the authoritative comparison.
- Pass 3 sampled daemon ages 9 to 69 minutes before deployment of the glibc pin. The capture and replay locate the residual growth.
- The six-hour same-PID post-fix window requires a deployed release containing Pass 3's pin and evidence that RSS-triggered restarts were disabled for that run.

## Reproduction and post-roll live verification

```bash
# 1. Repeatable 20,000-child jemalloc regression workload (local / CI host)
cargo test --locked -p loom-daemon --test allocator_jemalloc -- --ignored --nocapture replay_run_bounded_churn_jemalloc

# 2. Matched replay of the C-library churn under glibc's defaults and the pin (local / CI host)
cargo test --locked -p loom-daemon --test allocator_glibc -- --nocapture

# 3. Paired 30+ minute capture on a deployed daemon, summarised in 5-minute buckets
loom-daemon allocator-probe --pid <pid> --duration-secs 3600 --interval-secs 5 --out /tmp/alloc-probe.tsv
loom-daemon allocator-report /tmp/alloc-probe.tsv --warmup-secs 0 --bucket-secs 300 --min-duration-secs 1800

# 4. Post-fix 6-hour live verification (same PID, RSS restart disabled)
#    Immediately before launching the daemon to be measured, run this as the service user
#    in its primary workspace with its configuration environment. Record the time and JSON.
loom-daemon config get autonomous.autoUpdate.restartAboveRssBytes
#    If the result is unset ("found": false, exit 1) or zero, launch with that configuration.
#    The daemon reads the threshold once at startup. Record its new PID and start time
#    alongside the pre-launch result. Set measured_pid to that PID and start the probe
#    within minutes. Match its # pid and # daemon_started headers to the launch record.
#    Allow one extra interval so even a probe started at launch can observe age seven hours.
loom-daemon allocator-probe --pid "${measured_pid:?set to the PID recorded at launch}" \
  --duration-secs 25205 --interval-secs 5 --out /tmp/alloc-probe-6h.tsv
loom-daemon allocator-report /tmp/alloc-probe-6h.tsv   # exit 0: within 300 MiB; 6: over; 3: cannot decide
```

The probe is read-only but a seven-hour run outlives a Builder session, so step 4 is a fleet
step, not a PR. Where no external sampler can run, the daemon's own ten-minute `allocator:`
lines are a coarse same-PID series (`anon_kb`, `heap_rss_kb` and `jemalloc_resident_bytes`).

## Acceptance criteria map

- **Passive Linux baseline (complete, PR #16615):** Environment, Time series, Workload (`v0.20.70` glibc, 384 samples, 31.9 min).
- **Early/late in-process jemalloc counters paired with `allocator-probe` over 30+ min of Linux dispatch (complete, Pass 3):** 720 samples over 60.0 min on `loom-crew-1` v0.20.84 PID 2596936, 718 with all four `stats.*` columns, build and state sizes under "Environment (capture)" and "Workload during the window".
- **Fix implicated source + repeatable regression workload (candidate fix #16645 exercised in Pass 2):** `tests/allocator_jemalloc.rs` exercises 160 children in CI and 20,000 `proc_exec::run_bounded` children in `replay_run_bounded_churn_jemalloc`, confirming flat live `stats.allocated` (`2.35 MB` end) and `64.5 MB` end RSS (`-64 %` vs default glibc), corroborated passively on `loom-crew-1` `v0.20.78` (`-64.7 MB` RSS over 80 min at hours 3.0-4.3, `VmHWM` `941.2 MB`).
- **Use the paired samples to account for the original growth (complete, Pass 3):** 86.7 % of the hour's anonymous growth sits in glibc's arenas serving the bundled C libraries, 12.7 % in jemalloc's resident pages against a flat live heap, and nothing is left once the reservations are attributed. The fix is the startup pin in `allocator/glibc.rs`, replayed by `tests/allocator_glibc.rs` (49 / 25 reservations and 26.5 / 13.2 MiB under glibc's defaults, 3 and 0.4 / 0.5 MiB pinned).
- **Six continuous hours post-fix on one PID with RSS restart disabled (open):** tracked on #16591; run step 4 above once a release containing the pin is deployed. `allocator-report` exit `0` closes it, `6` reopens the attribution with `heap_rss_kb` against `jemalloc_resident_bytes`, `3` means the window cannot decide.
