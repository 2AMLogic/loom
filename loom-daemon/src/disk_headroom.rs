//! Free-space probes for the worktree-root volume (#3811; the work finder's
//! disk cap term built on them was removed in #12406).
//!
//! [`worktree_root_free_gb`] mirrors bash `loom_worktree_root_free_gb` from
//! `defaults/scripts/lib/disk-headroom.sh`: resolve the worktree-root filesystem
//! (via [`crate::worktree_root::worktree_root`]), walk up to the nearest existing
//! ancestor, and shell out to `df -Pk` to read the integer free GB on **that**
//! volume (the dedicated scratch volume when `LOOM_WORKTREE_ROOT` /
//! `worktree.root` is set — NOT the repo's own drive). `None` means the probe
//! was unmeasurable (df missing/errored, unparseable output), not that 0 GB is
//! free (#4164 — unknown != zero). The disk hygiene passes
//! ([`crate::eager_reclaim`], [`crate::worktree_reaper`]) and the exported
//! `loom.host.*` disk metrics read it; admission does not.
//!
//! # Why shell out to `df` instead of a `statvfs` crate
//!
//! `loom-daemon/Cargo.toml` has no `libc`/`nix`/`sysinfo` dependency, and the
//! precedent set by [`crate::worktree_root`] (an explicit 1:1 port of a bash lib)
//! is to keep the Rust and bash implementations trivially comparable. Shelling to
//! `df -Pk <path>` — the same tool the bash version uses — avoids a new crate
//! dependency and keeps the two ports byte-for-byte auditable. The pure parsing
//! ([`parse_df_available_gb`]) is split out
//! from the I/O so they stay unit-testable without a real filesystem.
//!
//! # Why the reclaim predicates read this directly, not `host_status` (#12114)
//!
//! `host_status` publishes an EWMA-filtered `vol_free_bytes` for the
//! worktree-root volume only. Each reclaim predicate below was weighed for a
//! move onto it; none moved, because a smoothed free-space value lags in both
//! directions that matter (a build filling the disk, and the free space a
//! reclaim pass just returned), and free disk space does not spike the way
//! CPU does, so there is no one-sample noise to filter out.
//!
//! | Call site | Outcome | Reason |
//! |---|---|---|
//! | `eager_reclaim.rs` (`free_gb` closure) | kept raw | measures the volume after each reclaim step to decide whether to continue; a lagging filter would not see the space just freed |
//! | `eager_reclaim/idle_schedule.rs` | kept raw | the pressure trigger acts on a falling edge; the filter delays reclaim while a build fills the disk |
//! | `eager_reclaim/level_trigger.rs` | kept raw | same level trigger, and it feeds the edge decision the reclaim pass is run from |
//! | `worktree_reaper.rs` (`report.free_gb`) | kept raw | reports the free space after the pass; must reflect what the pass freed |
//! | `worktree_reaper/artifact_reclaim.rs` (`floor_reached`) | kept raw | stop condition checked between deletions on the artifact's own volume, which need not be the published one |
//! | `deep_clean.rs` | kept raw | measures the primary checkout's volume (`path_free_gb`), which is not the published worktree-root volume |
//! | `docker_image_clean.rs` | kept raw | measures Docker's data root, a volume `host_status` does not publish |
//! | `fetch_headroom.rs` | kept raw | measures the checkout's own volume, not the published one |
//!
//! None of these gates dispatch (the work finder's disk term was removed in
//! #12406), so nothing here changes admission behaviour.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::worktree_root::worktree_root;

/// Locate the available and total block counts in one POSIX `df -Pk` row.
/// Both names can contain whitespace. The capacity percentage (or `-` when
/// undefined) directly precedes the mount path and follows the three counts.
fn df_block_fields(df_output: &str) -> Option<(&str, &str)> {
    let (_, row) = df_output.split_once('\n')?;
    let fields: Vec<_> = row.split_ascii_whitespace().collect();
    let mut layouts = fields
        .array_windows::<6>()
        .filter(|[_, _, _, _, capacity, mount]| {
            let percent = capacity
                .strip_suffix('%')
                .and_then(|n| n.parse::<i128>().ok());
            (percent.is_some() || *capacity == "-") && (mount.starts_with('/') || *mount == "-")
        });
    let [_, total, _, available, _, _] = *layouts.next()?;
    // A name containing another plausible column boundary makes this row ambiguous.
    layouts.next().is_none().then_some((available, total))
}

/// Parse the integer free GB from `df -Pk` output.
///
/// The Available field counts 1024-byte blocks. Divide down to GB with the
/// same integer floor as the bash `avail_k / 1024 / 1024`.
///
/// Returns `None` when the output is malformed (missing data row, non-numeric
/// Available column) so the caller ([`worktree_root_free_gb`]) can propagate
/// "unmeasurable" rather than either panicking or manufacturing a fake `0`
/// (#4164 — unknown != zero).
#[must_use]
pub fn parse_df_available_gb(df_output: &str) -> Option<u64> {
    let (available, _) = df_block_fields(df_output)?;
    let avail_k: u64 = available.parse().ok()?;
    Some(avail_k / 1024 / 1024)
}

/// Parse the integer total (capacity) GB from `df -Pk` output — the same data
/// row [`parse_df_available_gb`] reads. The 1024-blocks field gives the
/// denominator for the worktree free-space percentage (#5356).
///
/// Returns `None` on the same malformed-output conditions
/// [`parse_df_available_gb`] does, so an unmeasurable total is *absent*, never
/// a fabricated `0` (the same "unknown != zero" contract, #4164).
#[must_use]
pub fn parse_df_total_gb(df_output: &str) -> Option<u64> {
    let (_, total) = df_block_fields(df_output)?;
    let total_k: u64 = total.parse().ok()?;
    Some(total_k / 1024 / 1024)
}

/// Walk `path` up to the nearest existing ancestor (read-only; never creates a
/// directory). The worktree-root leaf usually does not exist yet, and `df` errors
/// on a non-existent path — mirrors the bash `while [[ ... ! -e $probe ]]` loop.
fn nearest_existing_ancestor(path: &Path) -> &Path {
    let mut probe = path;
    while !probe.exists() {
        match probe.parent() {
            Some(parent) => probe = parent,
            None => break,
        }
    }
    probe
}

/// Run `df -Pk` against `probe` and return its raw stdout on success, `None`
/// on any probe failure (missing `df` binary, non-zero exit). Shared by
/// [`worktree_root_free_gb`], [`path_free_gb`], and
/// [`worktree_root_disk_bytes`] so a caller that wants both free and total
/// reads them from the SAME `df` sample instead of two separate invocations
/// racing a filesystem that can change size between them (#5356).
fn df_probe_output(probe: &Path) -> Option<String> {
    let output = match Command::new("df")
        .env("LC_ALL", "C")
        .arg("-Pk")
        .arg(probe)
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => o,
        Ok(_) | Err(_) => return None,
    };
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Echo the integer free space (GB) on the filesystem hosting the resolved
/// worktree root for `repo_root`. Rust port of bash `loom_worktree_root_free_gb`.
///
/// Resolves the worktree root via [`worktree_root`] (override-aware:
/// `LOOM_WORKTREE_ROOT` / `worktree.root` / default `<repo>/.loom/worktrees`),
/// walks up to the nearest existing ancestor, and runs `df -Pk` on it.
///
/// Unknown != zero (#4164): returns `None` on any failure to actually measure
/// free space (`df` missing/errored, unparseable output) instead of a fake
/// `0` — a `0` used to flow straight into [`disk_headroom`] and look
/// identical to a genuinely full disk. Callers (`disk_headroom_limit`) must
/// treat `None` as "skip the disk clamp", not as "0 free".
#[must_use]
pub fn worktree_root_free_gb(repo_root: &Path) -> Option<u64> {
    path_free_gb(&worktree_root(repo_root))
}

/// Integer free space (GB) on the filesystem hosting `path` — the same
/// `nearest_existing_ancestor` + `df -Pk` probe [`worktree_root_free_gb`] runs,
/// but against an arbitrary path instead of the resolved worktree root (#5919).
///
/// The scheduled deep-clean pass ([`crate::deep_clean`]) reclaims artifacts from
/// a repo's **primary checkout**, which is not necessarily on the worktree-root
/// volume at all (`LOOM_WORKTREE_ROOT` / `worktree.root` routinely points at a
/// dedicated scratch disk). Triggering that pass off `worktree_root_free_gb`
/// would measure a volume the pass cannot free, so it measures the repo's own
/// volume through here.
///
/// Same "unknown != zero" contract as every other probe in this module (#4164):
/// `None` means unmeasurable (`df` missing/errored, unparseable output), never a
/// fabricated `0`.
/// Test-only pin for [`path_free_gb`] so tests do not depend on live host disk (#11679).
#[cfg(test)]
static FREE_GB_OVERRIDE: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_free_gb_override(v: Option<u64>) {
    *FREE_GB_OVERRIDE.lock().unwrap() = v;
}

#[must_use]
pub fn path_free_gb(path: &Path) -> Option<u64> {
    // audited (#16431): the arm only returns the pinned value
    #[cfg(test)]
    #[allow(clippy::significant_drop_in_scrutinee)]
    if let Some(v) = *FREE_GB_OVERRIDE.lock().unwrap() {
        return Some(v);
    }
    let probe = nearest_existing_ancestor(path);
    parse_df_available_gb(&df_probe_output(probe)?)
}

/// Parse `(available_bytes, total_bytes)` from `df -Pk` output.
/// Negative availability means zero usable bytes. Unparseable fields are omitted independently.
#[must_use]
pub fn parse_df_disk_bytes(df_output: &str) -> (Option<u64>, Option<u64>) {
    let Some((available, total)) = df_block_fields(df_output) else {
        return (None, None);
    };
    let total_blocks = total.parse().ok();
    // POSIX allows negative availability. Use a signed type that also covers all u64 block counts.
    let available_blocks = available
        .parse::<i128>()
        .ok()
        .and_then(|blocks| u64::try_from(blocks.max(0)).ok());
    let to_bytes = |blocks: u64| blocks.saturating_mul(1024);
    (available_blocks.map(to_bytes), total_blocks.map(to_bytes))
}

/// The probe path for `/` as seen by the daemon.
const ROOT_PROBE_PATH: &str = "/";

/// Filesystem identity of `path` (`st_dev`), `None` when it cannot be read.
#[cfg(unix)]
fn filesystem_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|meta| meta.dev())
}

#[cfg(not(unix))]
fn filesystem_id(_path: &Path) -> Option<u64> {
    None
}

/// `Some(true)` when two known filesystem ids are equal, `None` when either
/// is unknown.
#[must_use]
fn same_filesystem(a: Option<u64>, b: Option<u64>) -> Option<bool> {
    Some(a? == b?)
}

/// Capacity readings for the worktree-root volume and `/`, plus whether the
/// two resolved probe paths are the same filesystem. Every field is
/// independent: `None` means unmeasurable, never zero (#4164).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostDiskSample {
    pub worktree_free: Option<u64>,
    pub worktree_total: Option<u64>,
    pub root_free: Option<u64>,
    pub root_total: Option<u64>,
    pub root_shared_with_worktree: Option<bool>,
}

/// Free and total **bytes** on the worktree-root filesystem for `repo_root`,
/// from one `df -Pk` sample (Issue #8860), without an integer-GB floor, for the OTLP host-resource gauges. Same "unknown !=
/// zero" contract: each half is `None` when unmeasurable.
#[must_use]
pub fn worktree_root_disk_bytes(repo_root: &Path) -> (Option<u64>, Option<u64>) {
    let wt_root = worktree_root(repo_root);
    let Some(output) = df_probe_output(nearest_existing_ancestor(&wt_root)) else {
        return (None, None);
    };
    parse_df_disk_bytes(&output)
}

/// Probe each path independently. Even if their filesystem IDs match, a path
/// can disappear before `df -Pk` runs. Only the relationship gauge uses the IDs.
fn resolve_host_disks(
    worktree_probe: &Path,
    root_probe: &Path,
    probe: impl Fn(&Path) -> Option<String>,
    identity: impl Fn(&Path) -> Option<u64>,
) -> HostDiskSample {
    let shared = same_filesystem(identity(root_probe), identity(worktree_probe));
    let bytes = |path: &Path| {
        probe(path)
            .as_deref()
            .map_or((None, None), parse_df_disk_bytes)
    };
    let (worktree_free, worktree_total) = bytes(worktree_probe);
    let (root_free, root_total) = bytes(root_probe);
    HostDiskSample {
        worktree_free,
        worktree_total,
        root_free,
        root_total,
        root_shared_with_worktree: shared,
    }
}

/// Sample the worktree-root volume and `/` for the host-resource gauges
/// (#17404): `/` can fill up while the worktree volume still looks healthy.
#[must_use]
pub fn sample_host_disks(repo_root: &Path) -> HostDiskSample {
    let wt_root = worktree_root(repo_root);
    resolve_host_disks(
        nearest_existing_ancestor(&wt_root),
        Path::new(ROOT_PROBE_PATH),
        df_probe_output,
        filesystem_id,
    )
}

/// Whole GB (integer floor) from a byte count, applying the same rounding as
/// [`parse_df_available_gb`] and [`parse_df_total_gb`] for nonnegative block counts (#8857).
#[must_use]
pub fn bytes_to_whole_gb(bytes: u64) -> u64 {
    bytes / (1024 * 1024 * 1024)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serial_test::serial;

    // ===================================================================
    // parse_df_available_gb — df output parsing
    // ===================================================================

    #[test]
    fn test_parse_df_macos_shape() {
        // macOS `df -Pk /` shape: header + one data row. Available (col 4) is
        // 200 GB worth of 1K blocks (200 * 1024 * 1024).
        let out = "Filesystem 1024-blocks      Used Available Capacity  Mounted on\n\
                   /dev/disk3s1 976490576 300000000 209715200      60%    /\n";
        assert_eq!(parse_df_available_gb(out), Some(200));
    }

    #[test]
    fn test_parse_df_linux_shape() {
        // GNU `df -Pk` shape. Available = 50 GB (50 * 1024 * 1024 = 52428800).
        let out = "Filesystem     1024-blocks    Used Available Use% Mounted on\n\
                   /dev/sda1        103081248 47000000  52428800  48% /\n";
        assert_eq!(parse_df_available_gb(out), Some(50));
    }

    #[test]
    fn test_parse_df_floors_partial_gb() {
        // 1.5 GB of 1K blocks floors to 1.
        let avail_k = 1024 * 1024 + 512 * 1024;
        let out = format!("H E A D E R\n/dev/x 999 1 {avail_k} 1% /\n");
        assert_eq!(parse_df_available_gb(&out), Some(1));
    }

    #[test]
    fn test_parse_df_missing_data_row_is_none() {
        assert_eq!(parse_df_available_gb("only a header line\n"), None);
        assert_eq!(parse_df_available_gb(""), None);
    }

    #[test]
    fn test_parse_df_non_numeric_available_is_none() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted\n\
                   /dev/x 999 1 not-a-number 1% /\n";
        assert_eq!(parse_df_available_gb(out), None);
    }

    // ===================================================================
    // parse_df_total_gb — df output parsing (#5356)
    // ===================================================================

    #[test]
    fn test_parse_df_total_macos_shape() {
        // Same fixture as test_parse_df_macos_shape: total (col 2) is
        // 976490576 1K blocks ≈ 931 GB (integer floor).
        let out = "Filesystem 1024-blocks      Used Available Capacity  Mounted on\n\
                   /dev/disk3s1 976490576 300000000 209715200      60%    /\n";
        assert_eq!(parse_df_total_gb(out), Some(976490576 / 1024 / 1024));
    }

    #[test]
    fn test_parse_df_total_linux_shape() {
        let out = "Filesystem     1024-blocks    Used Available Use% Mounted on\n\
                   /dev/sda1        103081248 47000000  52428800  48% /\n";
        assert_eq!(parse_df_total_gb(out), Some(103081248 / 1024 / 1024));
    }

    #[test]
    fn test_parse_df_total_missing_data_row_is_none() {
        assert_eq!(parse_df_total_gb("only a header line\n"), None);
        assert_eq!(parse_df_total_gb(""), None);
    }

    #[test]
    fn test_parse_df_total_non_numeric_total_is_none() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted\n\
                   /dev/x not-a-number 1 200 1% /\n";
        assert_eq!(parse_df_total_gb(out), None);
    }

    #[test]
    fn test_parse_df_free_and_total_read_from_the_same_row() {
        // Free and total are two independent columns of the SAME data row —
        // this pins that they parse consistently against one shared fixture,
        // the exact shape the single-df-call probes
        // ([`worktree_root_disk_bytes`]) rely on.
        let out = "Filesystem 1024-blocks      Used Available Capacity  Mounted on\n\
                   /dev/disk3s1 1048576000 838860800 209715200      80%    /\n";
        assert_eq!(parse_df_total_gb(out), Some(1000));
        assert_eq!(parse_df_available_gb(out), Some(200));
    }

    // ===================================================================
    // disk_headroom — pure floor division
    // ===================================================================

    // ===================================================================
    // per_worktree_gb — env resolution
    // ===================================================================

    // ===================================================================
    // nearest_existing_ancestor — read-only ancestor walk
    // ===================================================================

    #[test]
    fn test_nearest_existing_ancestor_walks_up() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp.path().join("does/not/exist/yet");
        // Walks up to the tempdir, which exists.
        assert_eq!(nearest_existing_ancestor(&deep), tmp.path());
    }

    #[test]
    fn test_nearest_existing_ancestor_returns_self_when_exists() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(nearest_existing_ancestor(tmp.path()), tmp.path());
    }

    // ===================================================================
    // worktree_root_free_gb — smoke test against the real df
    // ===================================================================

    #[test]
    #[serial]
    fn test_worktree_root_free_gb_returns_a_value() {
        // Integration smoke: the repo root's volume has some free space, so a
        // real `df -Pk` should parse to a value. We only assert it doesn't panic
        // and returns a plausible (non-astronomical) integer — the exact GB is
        // environment-dependent.
        //
        // `#[serial]` is load-bearing (#4525): the sibling tests below prepend a
        // stub-`df` dir to the process-global `PATH`, and cargo's default
        // multi-threaded runner would otherwise schedule this real-`df` probe
        // inside that window — the stub always exits 1, so the probe returns
        // `None` and the `.expect(...)` panics. Sharing the serial lock with
        // those PATH mutators closes the race.
        let tmp = tempfile::tempdir().unwrap();
        let free = worktree_root_free_gb(tmp.path())
            .expect("a real df -Pk against a real tempdir should succeed in the test env");
        // A modern dev/CI volume has < 1 EB free; this just guards the parse.
        assert!(free < 1_000_000_000);
    }

    // ===================================================================
    // worktree_root_free_gb / disk_headroom_limit — unmeasurable (None) path
    // (#4164: unknown != zero)
    // ===================================================================

    #[test]
    #[serial]
    fn test_worktree_root_free_gb_returns_none_on_df_failure() {
        // A `df` on PATH that always fails must surface as `None` (unmeasurable),
        // never as a fake `Some(0)` — a 0 free-GB reading must mean "measured a
        // genuinely full disk", not "the probe itself failed".
        let stub_dir = tempfile::tempdir().unwrap();
        let stub_df = stub_dir.path().join("df");
        std::fs::write(&stub_df, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&stub_df).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&stub_df, perms).unwrap();
        }

        let tmp = tempfile::tempdir().unwrap();
        let old_path = std::env::var("PATH").unwrap_or_default();
        // Prepend the stub dir so its `df` shadows the real one.
        std::env::set_var("PATH", format!("{}:{old_path}", stub_dir.path().display()));
        let result = worktree_root_free_gb(tmp.path());
        std::env::set_var("PATH", old_path);

        assert_eq!(result, None, "a failing df must yield None (unmeasurable), not a fake Some(0)");
    }

    // ===================================================================
    // sample_host_disks — `/` beside the worktree volume (#17404)
    // ===================================================================

    const ROOT_FULL_DF: &str =
        "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/root 1000 1000 0 100% /\n";
    const WORKTREE_HEALTHY_DF: &str = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/scratch 5000 1000 4000 20% /scratch\n";
    const WORKTREE_FULL_DF: &str = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/scratch 5000 5000 0 100% /scratch\n";
    const ROOT_HEALTHY_DF: &str =
        "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/root 1000 200 800 20% /\n";

    fn df(total_k: u64, avail_k: u64) -> String {
        format!("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/x {total_k} {} {avail_k} 1% /\n", total_k - avail_k)
    }

    fn kb(k: u64) -> u64 {
        k * 1024
    }

    #[test]
    fn test_parse_df_disk_bytes_omits_only_the_invalid_field() {
        let malformed_available = "header\n/dev/root 1000 951 -unknown 101% /\n";
        assert_eq!(parse_df_disk_bytes(malformed_available), (None, Some(kb(1000))));

        let invalid_total = "header\n/dev/root -1000 951 -1 101% /\n";
        assert_eq!(parse_df_disk_bytes(invalid_total), (Some(0), None));
    }

    #[test]
    fn df_names_with_spaces_do_not_shift_byte_or_gb_readings() {
        let df =
            "header\nnas:/Worker 75% Root 3145728 1048576 2097152 34% /Volumes/Build 42% Data\n";
        assert_eq!(parse_df_disk_bytes(df), (Some(kb(2_097_152)), Some(kb(3_145_728))));
        assert_eq!(parse_df_available_gb(df), Some(2));
        assert_eq!(parse_df_total_gb(df), Some(3));
    }

    #[test]
    fn df_undefined_percentage_preserves_measured_zero() {
        let df = "header\nnas:/Worker Root 0 0 0 - /\n";
        assert_eq!(parse_df_disk_bytes(df), (Some(0), Some(0)));
    }

    #[test]
    fn ambiguous_df_row_omits_readings() {
        // Either set of counters could be part of a space-containing name.
        let df = "header\nnas:/Worker 100 90 10 90% /Root 200 40 160 20% /\n";
        assert_eq!(parse_df_disk_bytes(df), (None, None));
    }

    fn resolve(
        worktree: Option<String>,
        root: Option<String>,
        worktree_id: Option<u64>,
        root_id: Option<u64>,
    ) -> HostDiskSample {
        resolve_host_disks(
            Path::new("/scratch/wt"),
            Path::new(ROOT_PROBE_PATH),
            |path| {
                if path == Path::new("/scratch/wt") {
                    worktree.clone()
                } else {
                    root.clone()
                }
            },
            |path| {
                if path == Path::new("/scratch/wt") {
                    worktree_id
                } else {
                    root_id
                }
            },
        )
    }

    #[test]
    fn test_root_full_while_worktree_volume_is_healthy() {
        let sample = resolve(
            Some(WORKTREE_HEALTHY_DF.into()),
            Some(ROOT_FULL_DF.into()),
            Some(20),
            Some(10),
        );
        assert_eq!(sample.worktree_free, Some(kb(4000)));
        assert_eq!(sample.worktree_total, Some(kb(5000)));
        assert_eq!(sample.root_free, Some(0));
        assert_eq!(sample.root_total, Some(kb(1000)));
        assert_eq!(sample.root_shared_with_worktree, Some(false));
    }

    #[test]
    fn test_worktree_volume_full_while_root_is_healthy() {
        let sample = resolve(
            Some(WORKTREE_FULL_DF.into()),
            Some(ROOT_HEALTHY_DF.into()),
            Some(20),
            Some(10),
        );
        assert_eq!(sample.worktree_free, Some(0));
        assert_eq!(sample.root_free, Some(kb(800)));
        assert_eq!(sample.root_total, Some(kb(1000)));
        assert_eq!(sample.root_shared_with_worktree, Some(false));
    }

    #[test]
    fn test_shared_filesystem_keeps_each_paths_reading() {
        // Space on one filesystem can change between the two df calls.
        let sample = resolve(Some(df(1000, 800)), Some(df(1000, 799)), Some(7), Some(7));
        assert_eq!((sample.worktree_free, sample.worktree_total), (Some(kb(800)), Some(kb(1000))));
        assert_eq!((sample.root_free, sample.root_total), (Some(kb(799)), Some(kb(1000))));
        assert_eq!(sample.root_shared_with_worktree, Some(true));
    }

    #[test]
    fn test_distinct_filesystems_with_equal_capacity_are_not_shared() {
        let equal = df(4096, 2048);
        let sample = resolve(Some(equal.clone()), Some(equal), Some(42), Some(43));
        assert_eq!(sample.root_free, Some(kb(2048)));
        assert_eq!(sample.root_total, Some(kb(4096)));
        assert_eq!(sample.root_shared_with_worktree, Some(false));
    }

    #[test]
    fn test_a_failed_root_probe_leaves_the_worktree_readings_intact() {
        for (root_id, shared) in [(10, false), (20, true)] {
            let sample = resolve(Some(WORKTREE_HEALTHY_DF.into()), None, Some(20), Some(root_id));
            assert_eq!((sample.root_free, sample.root_total), (None, None));
            assert_eq!(sample.worktree_free, Some(kb(4000)));
            assert_eq!(sample.worktree_total, Some(kb(5000)));
            assert_eq!(sample.root_shared_with_worktree, Some(shared));
        }
    }

    #[test]
    fn test_a_failed_worktree_probe_leaves_the_root_readings_intact() {
        for (root_id, shared) in [(10, false), (20, true)] {
            let sample = resolve(None, Some(ROOT_HEALTHY_DF.into()), Some(20), Some(root_id));
            assert_eq!((sample.worktree_free, sample.worktree_total), (None, None));
            assert_eq!(sample.root_free, Some(kb(800)));
            assert_eq!(sample.root_total, Some(kb(1000)));
            assert_eq!(sample.root_shared_with_worktree, Some(shared));
        }
    }

    #[test]
    fn test_an_unreadable_filesystem_identity_leaves_the_relationship_unknown() {
        for (worktree_id, root_id) in [(None, Some(10)), (Some(20), None), (None, None)] {
            let sample = resolve(
                Some(WORKTREE_HEALTHY_DF.into()),
                Some(ROOT_HEALTHY_DF.into()),
                worktree_id,
                root_id,
            );
            assert_eq!(sample.root_shared_with_worktree, None);
            assert_eq!(sample.worktree_free, Some(kb(4000)));
            assert_eq!(sample.root_free, Some(kb(800)));
        }
    }

    #[test]
    fn test_malformed_df_output_blanks_only_its_own_volume() {
        let sample = resolve(
            Some("only a header line\n".into()),
            Some(ROOT_HEALTHY_DF.into()),
            Some(20),
            Some(10),
        );
        assert_eq!((sample.worktree_free, sample.worktree_total), (None, None));
        assert_eq!(sample.root_free, Some(kb(800)));
    }

    #[test]
    fn test_each_probe_recovers_on_the_next_successful_tick() {
        let failing_root = resolve(Some(WORKTREE_HEALTHY_DF.into()), None, Some(20), Some(10));
        let recovered_root = resolve(
            Some(WORKTREE_HEALTHY_DF.into()),
            Some(ROOT_FULL_DF.into()),
            Some(20),
            Some(10),
        );
        assert_eq!(failing_root.root_free, None);
        assert_eq!(recovered_root.root_free, Some(0));

        let failing_worktree = resolve(None, Some(ROOT_HEALTHY_DF.into()), Some(20), Some(10));
        let recovered_worktree = resolve(
            Some(WORKTREE_FULL_DF.into()),
            Some(ROOT_HEALTHY_DF.into()),
            Some(20),
            Some(10),
        );
        assert_eq!(failing_worktree.worktree_free, None);
        assert_eq!(recovered_worktree.worktree_free, Some(0));

        let unknown_then_shared =
            resolve(Some(WORKTREE_HEALTHY_DF.into()), Some(ROOT_HEALTHY_DF.into()), None, Some(20));
        assert_eq!(unknown_then_shared.root_shared_with_worktree, None);
    }

    #[test]
    #[serial]
    fn test_sample_host_disks_measures_root_on_the_live_host() {
        let tmp = tempfile::tempdir().unwrap();
        let sample = sample_host_disks(tmp.path());
        let root_free = sample
            .root_free
            .expect("df -Pk / must report available bytes");
        assert!(root_free <= sample.root_total.unwrap());
        let worktree_free = sample
            .worktree_free
            .expect("df -Pk must measure the worktree");
        assert!(worktree_free <= sample.worktree_total.unwrap());
        #[cfg(unix)]
        assert!(sample.root_shared_with_worktree.is_some());
    }
}
