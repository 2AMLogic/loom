//! Host-local usage journal for four shipped operator scripts (#17622).
//!
//! Each script calls `loom-daemon script-invocation record --script <basename>`
//! at startup. The CLI appends one line for the run and exits. The daemon's
//! telemetry exporter never reads this journal (#12536).
//!
//! The journal is per host because the scripts can run outside a workspace.
//!
//! # The journal
//!
//! `<dir>/invocations-<YYYY-MM-DD>.jsonl`, one file per UTC day, one record per
//! line, where `<dir>` is `$LOOM_SCRIPT_INVOCATION_DIR` or
//! `~/.loom/script-invocations`. The directory is created `0700` and the files
//! `0600`. Each line is a single `O_APPEND` write, so concurrent runs
//! interleave whole lines and need no lock.
//!
//! A day file stops accepting records at 256 KiB. Starting a new day's file
//! removes day files older than 400 days.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use crate::telemetry::provenance::Provenance;

const RECORDED_SCRIPTS: &[&str] = &[
    "check-shutdown.sh",
    "validate-roles.sh",
    "verify-token-precedence.sh",
    "check-onidle-status.sh",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ScriptInvocationRecord {
    invocation_id: String,
    script: String,
    at: DateTime<Utc>,
    loom: Provenance,
}

impl ScriptInvocationRecord {
    fn new(script: &str, at: DateTime<Utc>) -> Option<Self> {
        RECORDED_SCRIPTS.contains(&script).then(|| Self {
            invocation_id: uuid::Uuid::new_v4().to_string(),
            script: script.to_owned(),
            at,
            loom: Provenance::current(),
        })
    }
}

/// Overrides the journal directory, or turns recording off with `off` or `0`.
const JOURNAL_DIR_ENV: &str = "LOOM_SCRIPT_INVOCATION_DIR";

/// A day file takes no more lines once it holds this many bytes (about 1,000
/// records).
const MAX_DAY_BYTES: u64 = 256 * 1024;

/// Day files older than this are removed when a new day's file is started.
const RETAIN_DAYS: i64 = 400;

const DAY_PREFIX: &str = "invocations-";
const DAY_SUFFIX: &str = ".jsonl";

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

/// Resolve the CLI setting once. An empty result means recording is disabled.
fn journal_dir(setting: Option<&str>) -> Result<Option<PathBuf>> {
    if let Some(value) = setting.filter(|v| !v.trim().is_empty()) {
        if value.trim().eq_ignore_ascii_case("off") || value.trim() == "0" {
            return Ok(None);
        }
        return Ok(Some(PathBuf::from(value)));
    }
    let home = dirs::home_dir().with_context(|| {
        format!("script-invocation: no journal directory (set {JOURNAL_DIR_ENV} or HOME)")
    })?;
    Ok(Some(home.join(".loom").join("script-invocations")))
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
enum Appended {
    /// The record is the last line of this file.
    Written(PathBuf),
    /// This day's file is at [`MAX_DAY_BYTES`]; the record was not written.
    DayFull(PathBuf),
}

/// Append `record` to its day file under `dir`, creating the directory
/// (`0700`) and the file (`0600`) as needed.
fn append(dir: &Path, record: &ScriptInvocationRecord) -> std::io::Result<Appended> {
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
fn read_records(dir: &Path, script: Option<&str>) -> Vec<ScriptInvocationRecord> {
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

/// `loom-daemon script-invocation …`.
pub fn dispatch(args: ScriptInvocationArgs) -> Result<()> {
    let setting = std::env::var(JOURNAL_DIR_ENV).ok();
    let Some(dir) = journal_dir(setting.as_deref())? else {
        // Off is a setting, not a failure: `record` is a silent no-op.
        if let ScriptInvocationAction::List { json, .. } = args.action {
            if json {
                println!("[]");
            } else {
                eprintln!("Script-invocation recording is off ({JOURNAL_DIR_ENV}).");
            }
        }
        return Ok(());
    };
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
