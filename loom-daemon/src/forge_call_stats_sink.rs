//! The per-host append-only sink files of [`super`] (moved out of the
//! parent in #10607 so it stays small): one `calls-<epoch-hour>.jsonl` per
//! hour, owner-only, pruned past [`super::RETAIN_HOURS`].
//!
//! [`hour_file`] and [`append_hourly`] are the hourly owner-only JSONL sink
//! itself; [`crate::gh_invocation::telemetry`] keeps its
//! `failures-<epoch-hour>.jsonl` records through them under its own prefix
//! and retention window (#15930).

use std::io::Write;
use std::path::{Path, PathBuf};

use super::{SinkLine, RETAIN_HOURS};

pub(crate) fn hour_file(dir: &Path, prefix: &str, hour: i64) -> PathBuf {
    dir.join(format!("{prefix}{hour}.jsonl"))
}

pub(crate) fn append_hourly<T: serde::Serialize>(
    dir: &Path,
    prefix: &str,
    retain_hours: i64,
    timestamp_secs: i64,
    record: &T,
) -> std::io::Result<()> {
    // Same owner-only rules as the ETag store: a 0700 dir we own, 0600 files.
    if !crate::forge_etag_store::private_dir(dir, true) {
        return Err(std::io::Error::other("untrusted sink dir"));
    }
    let mut buf = serde_json::to_vec(record)?;
    buf.push(b'\n');
    let hour = timestamp_secs.div_euclid(3600);
    let path = hour_file(dir, prefix, hour);
    let mut create = std::fs::OpenOptions::new();
    create.append(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut create, 0o600);
    let (mut file, fresh) = match create.open(&path) {
        Ok(f) => (f, true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            (std::fs::OpenOptions::new().append(true).open(&path)?, false)
        }
        Err(e) => return Err(e),
    };
    // One write of one short line: atomic under O_APPEND.
    file.write_all(&buf)?;
    if fresh {
        prune_hourly(dir, prefix, hour, retain_hours);
    }
    Ok(())
}

/// Remove the `prefix` hour files more than `retain_hours` older than
/// `current_hour`.
fn prune_hourly(dir: &Path, prefix: &str, current_hour: i64, retain_hours: i64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let hour = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix(prefix))
            .and_then(|n| n.strip_suffix(".jsonl"))
            .and_then(|n| n.parse::<i64>().ok());
        if hour.is_some_and(|h| h < current_hour - retain_hours) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(super) fn sink_file(dir: &Path, hour: i64) -> PathBuf {
    hour_file(dir, "calls-", hour)
}

pub(super) fn append(dir: &Path, line: &SinkLine) -> std::io::Result<()> {
    append_hourly(dir, "calls-", RETAIN_HOURS, line.t, line)
}

/// The raw sink text of every hour file covering `since..=now`.
pub(super) fn read_since(dir: &Path, since: i64, now: i64) -> String {
    let mut raw = String::new();
    for hour in since.div_euclid(3600)..=now.div_euclid(3600) {
        if let Ok(text) = std::fs::read_to_string(sink_file(dir, hour)) {
            raw.push_str(&text);
        }
    }
    raw
}
