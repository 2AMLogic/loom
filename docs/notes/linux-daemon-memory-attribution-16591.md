# Linux daemon memory attribution during dispatch (#16591, parent #16587)

Dated 2026-12-03, one pass on one Linux host. This note extends
[`ci-telemetry-memory-attribution-11114.md`](ci-telemetry-memory-attribution-11114.md),
which measured idle and CI-telemetry polling and left the dispatch-time
baseline unresolved. It records what a passive 32-minute window on a production
daemon shows, what that does and does not establish, and the two changes this
PR makes so the next window can decide: an `allocator:` log line with glibc's
own counters, and a pinned mmap/trim threshold. **In this note "MB" means MiB
(2^20 bytes)**, as in the October report.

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
  daemon is not an option, and v0.20.70 has no allocator counters. The
  daemon now logs glibc's `malloc_info` totals (`in_use_kb`, `free_kb`,
  `system_kb`) beside the `/proc` figures every ten minutes, so the next
  window reports live bytes directly.
- **On the real path, the retention is allocator retention, and the pin removes
  it.** 20,000 `proc_exec::run_bounded` child processes replayed under glibc's
  default policy ended with a 0.55 MB live heap inside 145 MB of arena memory
  (RSS 179 MB); the same run with pinned thresholds ended with a 0.56 MB live
  heap inside 5.7 MB (RSS 61 MB).
- **Fix shipped, verification pending.** The daemon pins glibc's mmap and trim
  thresholds at their defaults at startup (which also switches off the dynamic
  adjustment) and trims every ten minutes. The six-hour same-PID window the
  issue requires cannot be run from a builder session on a daemon that
  predates the change; #16591 stays open for it.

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
`VmHWM` ended at 7,268 MB.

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

## Changes in this PR

1. **`allocator:` log line** (`loom-daemon/src/allocator/mod.rs`). At startup
   and every ten minutes the daemon logs `rss_kb`, `anon_kb`, `arenas`,
   `in_use_kb` (glibc `system` minus `fast` minus `rest`), `free_kb`,
   `system_kb`, `mmap_kb`, `retained_kb` (resident heap bytes minus
   `in_use_kb`), the heap-region counts and the owner breakdown. `in_use_kb`
   rising with `rss_kb` is a live leak; `in_use_kb` flat with `retained_kb`
   rising is allocator retention. Linux glibc only; other targets log nothing.
2. **Pinned thresholds.** `mallopt(M_MMAP_THRESHOLD, 128 KiB)` and
   `mallopt(M_TRIM_THRESHOLD, 128 KiB)` as soon as logging is up, before the
   daemon starts its loops; either call also disables the dynamic adjustment.
   `LOOM_DAEMON_MALLOC_PIN=0` restores glibc's defaults on a host.
3. **Periodic trim.** Each monitor tick calls `malloc_trim(0)` after its first
   sample and logs the second with `released_kb`, so what the trim returns is
   observed rather than assumed. `LOOM_DAEMON_ALLOCATOR_MONITOR_SECS=0`
   disables the monitor; glibc's own `MALLOC_ARENA_MAX` still applies through
   the supervisor's environment for hosts that want fewer arenas.
4. **`loom-daemon allocator-probe`** (`--pid`, `--duration-secs`,
   `--interval-secs`, `--out`): the sampler used here, as a subcommand. It
   writes the same columns against any PID, read-only, and exits `4` if the
   PID changes mid-window. Against a daemon that predates this PR its
   `heap_*` columns are the only available breakdown; against a new one the
   log line carries the counters as well.

## Isolated runs

**Replay on the real path** (`allocator::tests::replay_run_bounded_churn`, ignored test, debug
test build, same host): 20,000 child processes through `proc_exec::run_bounded`
on 8 `spawn_blocking` workers over a 4-thread runtime, each output copied with
`String::from_utf8_lossy` the way callers do; 1 KiB-192 KiB per output, every
fortieth up to 3 MiB. The same run twice, differing only in the threshold policy:

| policy | end RSS | anonymous | `in_use` | free chunks | `system` | mmap | heap regions | heap committed |
|---|---|---|---|---|---|---|---|---|
| dynamic (glibc default) | 179.2 MB | 131.5 MB | 0.55 MB | 144.4 MB | 145.0 MB | 0 | 34 | 221.6 MB |
| pinned | 61.1 MB | 15.6 MB | 0.56 MB | 5.2 MB | 5.7 MB | 0-1.5 MB | 35 | 9.6 MB |

The live heap is the same under both policies (0.55 and 0.56 MB, between 0.3
and 1.5 MB at every progress point). Under the default policy 99.6 % of the
bytes glibc holds are free chunks and nothing is mmapped: after the first large
output was freed the threshold had risen, so every later large output came from
an arena and stayed there. Free chunks climbed 42 -> 135 -> 144 MB over the
first three progress points and never fell below 128 MB; with the pin they
stayed between 3.6 and 5.2 MB for the whole run. RSS -66 %, anonymous -88 %,
for identical work and an identical live heap.

That is the decision the issue asks for, made on this workload: allocator
retention, not live growth, and the pin removes it. It does not transfer the
production magnitude: this run retains 144 MB where the daemon holds 7 GB, so
the daemon's mix has a component the replay does not model, and its live heap
remains unmeasured until an `allocator:` line exists for it.

Micro-workloads in C (`/tmp/loom-16591`, not committed) replayed the same shape
without the crate and reached a flat 100-135 MB RSS within five seconds. They
are recorded so the next attempt does not repeat them; the crate's replay test
replaces them.

```bash
# pinned thresholds (the daemon's default)
LOOM_ALLOCATOR_REPLAY_ITERS=20000 cargo test -p loom-daemon --lib -- \
  --ignored --nocapture allocator::tests::replay_run_bounded_churn
# glibc's dynamic thresholds
LOOM_ALLOCATOR_REPLAY_PIN=0 LOOM_ALLOCATOR_REPLAY_ITERS=20000 cargo test -p loom-daemon --lib -- \
  --ignored --nocapture allocator::tests::replay_run_bounded_churn
```

## Limits

- One host, one PID, one 32-minute window in hour five of its life. Nothing
  here describes the first hours, other workloads, or macOS.
- Passive only. No in-process counters were read from the production daemon.
- Heap recognition is a heuristic on VMA sizes. It matched glibc 2.39's
  `new_heap` layout in a controlled process and accounted for 99.8 % of the
  growth; a glibc that reserves heaps differently would be under-counted, not
  over-counted.
- PSS depends on which children map the same binary and swings with them;
  Anonymous is the comparable column.
- The fix is unverified on a live daemon. Its acceptance is the six-hour
  same-PID window the issue defines: restart mitigation disabled, hourly
  medians and peaks reported, first and last post-warm-up medians within
  300 MB.

## Reproduction

```bash
# the series and the breakdown, against the running daemon (read-only)
loom-daemon allocator-probe --duration-secs 1920 --interval-secs 5 --out /tmp/alloc-probe.tsv

# after this PR: the daemon's own counters, every ten minutes
grep '\] allocator: ' ~/.loom/daemon.log | tail -3
```

The scratch sampler, the per-heap map snapshotter and the analysis script
used for this note are superseded by `allocator-probe` and are not committed;
raw outputs stay on the host under `/tmp/loom-16591/run1`.

## Acceptance criteria map

- Time series for one PID, 30+ minutes, build/allocator/workload/state sizes,
  RSS/PSS/anonymous: Environment, Time series, Workload. The "comparable early
  and late live-heap profiles or allocator counters" half is what the
  `allocator:` line supplies from the next deployment onward.
- Growing live allocations versus allocator-retained pages: decided for the
  replay workload (live flat, free chunks 99.6 % of arena bytes under the
  default policy) and **open for the production daemon**, whose counters no
  passive reader can obtain; "What this establishes" keeps the two apart.
- Fix the implicated source with a repeatable workload: the pin and the trim,
  with the replay workload in "Isolated runs"; whether they are *the* fix at
  production scale is what the daemon's own `allocator:` line will say.
- Six continuous hours post-fix: **open**, tracked on #16591.
