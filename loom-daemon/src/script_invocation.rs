//! Usage records for shipped operator scripts that have no in-repo caller
//! (#17622): `loom-daemon script-invocation record|list` and the daemon-side
//! export of what `record` wrote.
//!
//! # The shape
//!
//! A recorded script (the closed set in
//! [`crate::telemetry::kinds::script_invocation::RECORDED_SCRIPTS`]) reaches
//! `loom-daemon script-invocation record --script <basename>` as its first
//! act. That is a one-shot process: it has no handle on the export queue,
//! which the long-running daemon owns. So it appends one
//! [`ScriptInvocationRecord`] line to a **host-local journal** and exits. It
//! opens no socket and reads no config.
//!
//! The journal is per host, not per workspace, because one of the scripts
//! (`verify-token-precedence.sh`) is not tied to a repository and the question
//! the data answers is "does anyone on this host run it".
//!
//! # The journal
//!
//! `<dir>/invocations-<YYYY-MM-DD>.jsonl`, one file per UTC day, one record per
//! line, where `<dir>` is `$LOOM_SCRIPT_INVOCATION_DIR` or
//! `~/.loom/script-invocations`. The directory is created `0700` and the files
//! `0600`. Each line is a single `O_APPEND` write, so concurrent runs
//! interleave whole lines and need no lock.
//!
//! Growth is bounded two ways. A day file that has reached [`MAX_DAY_BYTES`]
//! takes no more lines, so a script polled in a loop cannot fill the disk (the
//! run is then not recorded; the day already shows heavy use). Day files older
//! than [`RETAIN_DAYS`] are removed when a new day's file is started.
//!
//! # Export
//!
//! [`export_host_journal`] runs on the daemon's backfill pass, which exists
//! only while observability export is enabled. It offers every journal line it
//! has not offered before, as a `script.invocation` envelope stamped with this
//! host's identity and the run's own time, and remembers a byte offset per day
//! file in `<dir>/export-cursor.json`. With export disabled (the default) the
//! pass never runs and nothing leaves the host.
//!
//! Delivery is at-least-once: a daemon that stops between offering a line and
//! saving the cursor offers it again. A re-offered line is the same envelope
//! (same `invocation_id`, same `emitted_at`), so it carries the same
//! `loom.record_id`.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{NaiveDate, Utc};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use crate::observability::queue::{Admission, QueueSink};
use crate::telemetry::kinds::script_invocation::{ScriptInvocationRecord, RECORDED_SCRIPTS};
use crate::telemetry::{TelemetryEnvelope, TelemetryRecord};

/// Overrides the journal directory (default `~/.loom/script-invocations`), or
/// turns recording off when set to `off` or `0`. The daemon must see the same
/// directory as the scripts for export to find the journal.
///
/// `off` exists for runs that are not use: the shell suites run the recorded
/// scripts many times, and `defaults/scripts/tests/lib/assert.sh` sets it so
/// that a test run on a developer or fleet host is never counted, or exported,
/// as an operator running the script.
pub const JOURNAL_DIR_ENV: &str = "LOOM_SCRIPT_INVOCATION_DIR";

/// A day file takes no more lines once it holds this many bytes (about 1,000
/// records).
pub const MAX_DAY_BYTES: u64 = 256 * 1024;

/// Day files older than this are removed when a new day's file is started.
pub const RETAIN_DAYS: i64 = 400;

const DAY_PREFIX: &str = "invocations-";
const DAY_SUFFIX: &str = ".jsonl";
const CURSOR_FILE: &str = "export-cursor.json";

#[derive(Debug, Args)]
pub struct ScriptInvocationArgs {
    #[command(subcommand)]
    pub action: ScriptInvocationAction,
}

#[derive(Debug, Subcommand)]
pub enum ScriptInvocationAction {
    /// Append one usage record for a run of a recorded script.
    ///
    /// Writes one line to the host-local journal and makes no network call.
    /// Called by the script itself, which ignores this command's output and
    /// exit code.
    Record {
        /// The script's shipped basename (for example `check-shutdown.sh`).
        #[arg(long)]
        script: String,
    },

    /// List the invocations recorded on this host, oldest first.
    List {
        /// Only this script's invocations.
        #[arg(long)]
        script: Option<String>,

        /// Emit a JSON array of records instead of one line per invocation.
        #[arg(long)]
        json: bool,
    },
}

/// [`JOURNAL_DIR_ENV`]'s value, when set and not blank.
fn journal_setting() -> Option<String> {
    std::env::var(JOURNAL_DIR_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Whether [`JOURNAL_DIR_ENV`] turns recording off (`off` or `0`).
#[must_use]
pub fn recording_disabled() -> bool {
    journal_setting().is_some_and(|value| {
        let value = value.trim();
        value.eq_ignore_ascii_case("off") || value == "0"
    })
}

/// The journal directory: [`JOURNAL_DIR_ENV`] when set and non-empty, else
/// `~/.loom/script-invocations`. `None` when recording is off
/// ([`recording_disabled`]) or neither resolves.
///
/// Under `cfg(test)` there is no home fallback, so a unit test that reaches
/// the export pass never reads, exports or writes a cursor into the journal
/// of the developer running it.
#[must_use]
pub fn journal_dir() -> Option<PathBuf> {
    if recording_disabled() {
        return None;
    }
    if let Some(dir) = journal_setting() {
        return Some(PathBuf::from(dir));
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        dirs::home_dir().map(|home| home.join(".loom").join("script-invocations"))
    }
}

fn day_file_name(day: NaiveDate) -> String {
    format!("{DAY_PREFIX}{}{DAY_SUFFIX}", day.format("%Y-%m-%d"))
}

fn day_of(file_name: &str) -> Option<NaiveDate> {
    let day = file_name
        .strip_prefix(DAY_PREFIX)?
        .strip_suffix(DAY_SUFFIX)?;
    NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
}

/// The journal's day files under `dir`, oldest first.
fn day_files(dir: &Path) -> Vec<(NaiveDate, String)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(NaiveDate, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            Some((day_of(&name)?, name))
        })
        .collect();
    files.sort();
    files
}

/// What [`append`] did with a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Appended {
    /// The record is the last line of this file.
    Written(PathBuf),
    /// This day's file is at [`MAX_DAY_BYTES`]; the record was not written.
    DayFull(PathBuf),
}

/// Append `record` to its day file under `dir`, creating the directory
/// (`0700`) and the file (`0600`) as needed.
pub fn append(dir: &Path, record: &ScriptInvocationRecord) -> std::io::Result<Appended> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;

    let day = record.at.date_naive();
    let path = dir.join(day_file_name(day));
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');

    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A symlink planted at the path must not redirect the write.
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&path)?;
    let len = file.metadata()?.len();
    if len >= MAX_DAY_BYTES {
        return Ok(Appended::DayFull(path));
    }
    // One write of one short line: atomic under O_APPEND.
    file.write_all(&line)?;
    if len == 0 {
        prune(dir, day);
    }
    Ok(Appended::Written(path))
}

/// Remove the day files more than [`RETAIN_DAYS`] older than `today`.
fn prune(dir: &Path, today: NaiveDate) {
    for (day, name) in day_files(dir) {
        if (today - day).num_days() > RETAIN_DAYS {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
}

/// Every record in the journal under `dir`, oldest day first and in file
/// order within a day, optionally only those of `script`. A line that does
/// not parse is skipped.
#[must_use]
pub fn read_records(dir: &Path, script: Option<&str>) -> Vec<ScriptInvocationRecord> {
    day_files(dir)
        .into_iter()
        .filter_map(|(_, name)| std::fs::read_to_string(dir.join(name)).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str::<ScriptInvocationRecord>(line).ok())
                .collect::<Vec<_>>()
        })
        .filter(|record| script.is_none_or(|wanted| record.script == wanted))
        .collect()
}

/// How far each day file has been offered to the export queue, by file name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct ExportCursor {
    #[serde(default)]
    offsets: BTreeMap<String, u64>,
}

fn load_cursor(path: &Path) -> ExportCursor {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_cursor(path: &Path, cursor: &ExportCursor) -> std::io::Result<()> {
    let json = serde_json::to_vec(cursor)?;
    crate::fs_util::write_atomic(
        path,
        &json,
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: false,
        },
    )
}

/// The bytes of `path` from `offset` on, and the offset they start at. A file
/// shorter than `offset` was replaced, so it is read from the start. At most
/// twice [`MAX_DAY_BYTES`] is read per call; the rest waits for the next pass.
fn read_from(path: &Path, offset: u64) -> std::io::Result<(u64, Vec<u8>)> {
    let mut file = std::fs::File::open(path)?;
    let start = if file.metadata()?.len() < offset {
        0
    } else {
        offset
    };
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MAX_DAY_BYTES * 2).read_to_end(&mut bytes)?;
    Ok((start, bytes))
}

/// Offer every journal line under `dir` not offered before to `queue`, as a
/// `script.invocation` envelope from `host_id`. Returns how many were
/// admitted.
///
/// Admission is bounded ([`QueueSink::offer_backfill`]): a queue at its
/// backfill limit defers, and the pass stops with the cursor before the
/// deferred line. A line that does not parse, or parses to a record that is
/// not exportable, is passed over for good. The cursor is saved **before**
/// anything is offered as well as after: a journal directory the daemon
/// cannot write would otherwise re-offer every line on every pass.
pub fn export_pending(dir: &Path, host_id: &str, queue: &dyn QueueSink) -> usize {
    let files = day_files(dir);
    if files.is_empty() {
        return 0;
    }
    let cursor_path = dir.join(CURSOR_FILE);
    let mut cursor = load_cursor(&cursor_path);
    cursor
        .offsets
        .retain(|name, _| files.iter().any(|(_, file)| file == name));
    let pending = files.iter().any(|(_, name)| {
        let offered = cursor.offsets.get(name).copied().unwrap_or(0);
        std::fs::metadata(dir.join(name)).is_ok_and(|meta| meta.len() != offered)
    });
    if !pending {
        return 0;
    }
    if let Err(error) = save_cursor(&cursor_path, &cursor) {
        log::warn!(
            "script_invocation: export skipped, cannot write {}: {error}",
            cursor_path.display()
        );
        return 0;
    }

    let mut admitted = 0;
    'files: for (_, name) in &files {
        let offered = cursor.offsets.get(name).copied().unwrap_or(0);
        let Ok((start, bytes)) = read_from(&dir.join(name), offered) else {
            continue;
        };
        let mut consumed = 0;
        // Only whole lines: a line still being written has no newline yet.
        while let Some(end) = bytes[consumed..].iter().position(|b| *b == b'\n') {
            let line = &bytes[consumed..consumed + end];
            let record = serde_json::from_slice::<ScriptInvocationRecord>(line)
                .ok()
                .filter(ScriptInvocationRecord::is_exportable);
            if let Some(record) = record {
                let at = record.at;
                let mut envelope =
                    TelemetryEnvelope::new(host_id, TelemetryRecord::ScriptInvocation(record));
                // The run's own time, so a line offered twice is one envelope.
                envelope.emitted_at = at;
                if !matches!(queue.offer_backfill(envelope), Ok(Admission::Admitted)) {
                    cursor.offsets.insert(name.clone(), start + consumed as u64);
                    break 'files;
                }
                admitted += 1;
            }
            consumed += end + 1;
            cursor.offsets.insert(name.clone(), start + consumed as u64);
        }
    }
    if let Err(error) = save_cursor(&cursor_path, &cursor) {
        log::warn!(
            "script_invocation: cannot save {}; {admitted} record(s) may be offered again: {error}",
            cursor_path.display()
        );
    }
    admitted
}

/// [`export_pending`] for this host's journal, from the daemon's backfill
/// pass. `0` when no journal directory resolves.
pub fn export_host_journal(queue: &dyn QueueSink) -> usize {
    journal_dir()
        .map_or(0, |dir| export_pending(&dir, &crate::host_identity::host_identity(), queue))
}

/// `loom-daemon script-invocation …`.
pub fn dispatch(args: ScriptInvocationArgs) -> Result<()> {
    if recording_disabled() {
        // Off is a setting, not a failure: `record` is a silent no-op.
        if let ScriptInvocationAction::List { json, .. } = args.action {
            if json {
                println!("[]");
            } else {
                eprintln!("Script-invocation recording is off ({JOURNAL_DIR_ENV}).");
            }
        }
        return Ok(());
    }
    let dir = journal_dir().with_context(|| {
        format!("script-invocation: no journal directory (set {JOURNAL_DIR_ENV} or HOME)")
    })?;
    match args.action {
        ScriptInvocationAction::Record { script } => {
            let Some(record) = ScriptInvocationRecord::new(&script, Utc::now()) else {
                bail!(
                    "script-invocation: {script:?} is not a recorded script (recorded: {})",
                    RECORDED_SCRIPTS.join(", ")
                );
            };
            let appended = append(&dir, &record).with_context(|| {
                format!("script-invocation: cannot record under {}", dir.display())
            })?;
            if let Appended::DayFull(path) = appended {
                eprintln!(
                    "script-invocation: {} is at its daily size limit; this run was not recorded",
                    path.display()
                );
            }
            Ok(())
        }
        ScriptInvocationAction::List { script, json } => {
            let records = read_records(&dir, script.as_deref());
            if json {
                println!("{}", serde_json::to_string_pretty(&records)?);
            } else if records.is_empty() {
                eprintln!("No script invocations recorded under {}.", dir.display());
            } else {
                for record in &records {
                    println!(
                        "{}  {}",
                        record.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                        record.script
                    );
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "script_invocation_tests.rs"]
mod tests;
