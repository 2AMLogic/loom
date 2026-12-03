//! Process-memory attribution from `/proc` (#16591).
//!
//! The Linux daemon grew to 11.86 GB of anonymous memory in one PID. The
//! October report (`docs/notes/ci-telemetry-memory-attribution-11114.md`)
//! could only sample RSS from outside; [`procfs`] reads the kernel's own
//! per-process figures and classifies anonymous regions (glibc thread heaps,
//! the main heap, stacks, other) for `loom-daemon allocator-probe`.
//!
//! This module carries no allocator counters. The `loom-daemon` binary runs on
//! jemalloc on Linux (#16587, #16645), so glibc `malloc_info(3)` and
//! `mallopt` / `malloc_trim` say nothing about its Rust heap; live-heap
//! counters for jemalloc are the open part of #16591.

pub mod procfs;

#[cfg(test)]
mod tests;
