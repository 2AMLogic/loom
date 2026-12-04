//! `session.summary` for Codex sessions (Issue #11862).
//!
//! The Claude pass ([`super::transcript_ingest`]) summarizes Claude Code
//! transcripts; a Codex run left no session record at all. This module adapts a
//! Codex rollout (`$CODEX_HOME/sessions/**/rollout-*.jsonl`) into the same
//! [`ParsedTranscript`] shape, so [`super::session_summary`] builds the one wire
//! record for both runtimes (a separate Codex-only record type would duplicate
//! the schema).
//!
//! # Wire safety
//!
//! The adapter reads timestamps, ids, the model name, token counters and tool
//! *names* — never a prompt, a tool's arguments or its output. Files are opened
//! only through [`crate::codex_usage::RolloutPath::read_capped`], whose guard
//! refuses everything but `sessions/**/rollout-*.jsonl`.
//!
//! # Memory discipline
//!
//! The same as the Claude pass: each rollout is `stat`ed first, an unchanged
//! one (ledger size+mtime) is skipped without being opened, one over
//! [`IngestOptions::max_transcript_bytes`] is skipped and counted in
//! `skipped_oversize`, and only then is one file read, under that same byte
//! ceiling. At most one rollout is held in memory at a time.
//!
//! # What stays absent
//!
//! A rollout with no `session_meta.cwd`, no usable timestamp or no token
//! usage emits no summary: a record fabricated from nothing would read as a
//! zero-length, zero-token session. The record's `tool_errors` is not
//! derivable from a rollout without reading tool output, so it is left at its
//! schema default rather than guessed.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::db::ActivityDb;
use super::transcript_ingest::{
    emit_session_records, lookup_ledger, upsert_ledger, IngestOptions, IngestStats,
};
use super::transcript_parse::{ParsedTranscript, UsageBucket};
use crate::codex_usage::{parse_instant, string_field, RolloutFoldState};
use crate::observability::ops::quota::tail::{BoundaryFingerprint, CursorAction, FileCursor};

/// Runtime label stamped on Codex records (#8664's `loom.runtime` vocabulary).
const RUNTIME: &str = "codex";

/// Ledger-key prefix keeping Codex rollouts apart from Claude's
/// projects-relative transcript keys.
const LEDGER_PREFIX: &str = "codex:";

/// Upper bound on cached rollout summary cursors kept in memory.
const MAX_CACHED_SUMMARIES: usize = 8_192;

/// Incremental per-rollout summary state so active rollouts only fold newly
/// appended lines on subsequent passes instead of re-reading from byte 0.
#[derive(Debug, Clone, Default)]
struct RolloutSummaryState {
    first_timestamp: Option<DateTime<Utc>>,
    last_timestamp: Option<DateTime<Utc>>,
    branch: Option<String>,
    turns: u64,
    tool_calls: BTreeMap<String, u64>,
    tool_call_order: Vec<String>,
    fold: RolloutFoldState,
}

impl RolloutSummaryState {
    fn fold_line(&mut self, line: &str) {
        self.fold.fold_line(line);
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        if let Some(ts) = string_field(&value, "timestamp").and_then(|t| parse_instant(&t)) {
            self.first_timestamp = Some(self.first_timestamp.map_or(ts, |f| f.min(ts)));
            self.last_timestamp = Some(self.last_timestamp.map_or(ts, |l| l.max(ts)));
        }
        let Some(payload) = value.get("payload") else {
            return;
        };
        let kind = payload.get("type").and_then(serde_json::Value::as_str);
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("session_meta") => {
                self.branch = payload.get("git").and_then(|g| string_field(g, "branch"));
            }
            Some("event_msg") if kind == Some("user_message") => self.turns += 1,
            Some("response_item") => {
                let tool = match kind {
                    Some("function_call" | "custom_tool_call") => string_field(payload, "name"),
                    Some("local_shell_call") => Some("local_shell".to_string()),
                    Some("web_search_call") => Some("web_search".to_string()),
                    _ => None,
                };
                if let Some(tool) = tool {
                    *self.tool_calls.entry(tool.clone()).or_insert(0) += 1;
                    self.tool_call_order.push(tool);
                }
            }
            _ => {}
        }
    }

    fn to_parsed_transcript(&self) -> Option<ParsedTranscript> {
        let cwd = self.fold.directory.clone()?;
        let first_timestamp = self.first_timestamp?;
        let mut parsed = ParsedTranscript {
            cwd: Some(cwd),
            session_id: self.fold.session_id.clone(),
            branch: self.branch.clone(),
            first_timestamp: Some(first_timestamp),
            last_timestamp: self.last_timestamp,
            turns: self.turns,
            tool_calls: self.tool_calls.clone(),
            tool_call_order: self.tool_call_order.clone(),
            ..ParsedTranscript::default()
        };
        // Token rows reuse `codex_usage`'s delta folding, so the summary's counters
        // equal what the usage path attributes.
        parsed.buckets = self
            .fold
            .rows_for_own_directory()
            .into_iter()
            .map(|row| UsageBucket {
                model: row.model,
                day: row.created_at.format("%Y-%m-%d").to_string(),
                timestamp: row.created_at,
                tokens_input: row.input,
                tokens_output: row.output,
                tokens_cache_read: row.cache_read,
                tokens_cache_write: row.cache_write,
                messages: 0,
            })
            .collect();
        parsed.has_usage().then_some(parsed)
    }
}

#[derive(Debug, Clone, Default)]
struct CachedSummary {
    cursor: FileCursor,
    tail: BoundaryFingerprint,
    state: RolloutSummaryState,
    trailing: Option<String>,
}

impl CachedSummary {
    fn effective_parsed(&self) -> Option<ParsedTranscript> {
        if let Some(trailing) = self.trailing.as_deref() {
            let mut state = self.state.clone();
            state.fold_line(trailing);
            state.to_parsed_transcript()
        } else {
            self.state.to_parsed_transcript()
        }
    }
}

#[derive(Debug, Default)]
struct SummaryCursorCache {
    entries: HashMap<PathBuf, CachedSummary>,
    #[cfg(test)]
    opens: u64,
    #[cfg(test)]
    bytes_read: u64,
}

impl SummaryCursorCache {
    fn evict_if_full(&mut self) {
        if self.entries.len() <= MAX_CACHED_SUMMARIES {
            return;
        }
        let target = MAX_CACHED_SUMMARIES / 2;
        let mut by_age: Vec<(Option<std::time::SystemTime>, PathBuf)> = self
            .entries
            .iter()
            .map(|(k, v)| (v.cursor.mtime, k.clone()))
            .collect();
        by_age.sort_by_key(|(mtime, _)| *mtime);
        let drop_count = self.entries.len().saturating_sub(target);
        for (_, key) in by_age.into_iter().take(drop_count) {
            self.entries.remove(&key);
        }
    }
}

static SUMMARY_CACHE: OnceLock<Mutex<SummaryCursorCache>> = OnceLock::new();

fn summary_cache() -> &'static Mutex<SummaryCursorCache> {
    SUMMARY_CACHE.get_or_init(|| Mutex::new(SummaryCursorCache::default()))
}

/// Adapt one rollout's lines into a [`ParsedTranscript`], or `None` when the
/// rollout cannot honestly be summarized (see the module doc).
#[must_use]
pub fn parse_rollout(lines: &[String]) -> Option<ParsedTranscript> {
    let mut state = RolloutSummaryState::default();
    for line in lines {
        state.fold_line(line);
    }
    state.to_parsed_transcript()
}

/// Summarize every changed Codex rollout in the pass window, once per file
/// version (the same size+mtime ledger the Claude pass uses), reading only
/// appended bytes for active rollouts via a per-file [`FileCursor`]. Codex
/// rollouts count into the pass's shared `skipped_by_window` /
/// `skipped_unchanged` / `skipped_oversize` counters.
///
/// # Errors
///
/// Propagates ledger SQLite failures.
pub fn ingest_codex(db: &ActivityDb, opts: &IngestOptions, stats: &mut IngestStats) -> Result<()> {
    ingest_codex_in(db, opts, stats, summary_cache())
}

fn ingest_codex_in(
    db: &ActivityDb,
    opts: &IngestOptions,
    stats: &mut IngestStats,
    cache_mutex: &Mutex<SummaryCursorCache>,
) -> Result<()> {
    if opts.summary_sink.is_none() && opts.analysis_sink.is_none() {
        return Ok(());
    }
    let window = opts.since.map(|since| (since, Utc::now()));
    for rollout in crate::codex_usage::rollout_paths(opts.codex_home_dir.as_deref(), window) {
        let path = rollout.path();
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let modified: DateTime<Utc> = meta.modified().map_or_else(|_| Utc::now(), Into::into);
        if opts.since.is_some_and(|since| modified < since) {
            stats.skipped_by_window += 1;
            continue;
        }
        let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
        let mtime = modified.timestamp();
        let key = ledger_key(path);
        let previous = lookup_ledger(db, &key)?;
        if !opts.force
            && previous
                .as_ref()
                .is_some_and(|p| p.file_size == size && p.file_mtime == mtime)
        {
            stats.skipped_unchanged += 1;
            continue;
        }
        if meta.len() > opts.max_transcript_bytes {
            log::warn!(
                "transcript-ingest: skipping oversized Codex rollout {} ({} bytes)",
                path.display(),
                meta.len()
            );
            stats.skipped_oversize += 1;
            continue;
        }
        let cache_key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let (cached_unchanged, offset, expected_tail, is_reset) = {
            let cache = cache_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if opts.force {
                (None, 0, None, true)
            } else {
                match cache.entries.get(&cache_key) {
                    Some(entry) => match entry.cursor.classify(&meta) {
                        CursorAction::Unchanged => (Some(entry.effective_parsed()), 0, None, false),
                        CursorAction::Append(offset) => (None, offset, Some(entry.tail), false),
                        CursorAction::Reset => (None, 0, None, true),
                    },
                    None => (None, 0, None, true),
                }
            }
        };

        let parsed = if let Some(cached) = cached_unchanged {
            cached
        } else {
            // Bounded by the same ceiling, so a rollout that grew past it since
            // the stat above is still not loaded whole.
            let Some(chunk) =
                rollout.read_capped_from(offset, expected_tail, opts.max_transcript_bytes)
            else {
                log::warn!(
                    "transcript-ingest: skipping Codex rollout {} (unreadable or over {} bytes)",
                    path.display(),
                    opts.max_transcript_bytes
                );
                if is_reset {
                    let mut cache = cache_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    cache.entries.remove(&cache_key);
                }
                stats.skipped_oversize += 1;
                continue;
            };
            let final_meta = chunk.post_meta.as_ref().unwrap_or(&meta);
            let mut cache = cache_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            #[cfg(test)]
            {
                cache.opens += 1;
                cache.bytes_read += chunk.bytes_read;
            }
            #[cfg(not(test))]
            let _ = chunk.bytes_read;

            if is_reset || chunk.was_reset {
                let mut state = RolloutSummaryState::default();
                for line in &chunk.lines {
                    state.fold_line(line);
                }
                let entry = CachedSummary {
                    cursor: FileCursor::from_meta(chunk.next_offset, final_meta),
                    tail: chunk.tail,
                    state,
                    trailing: chunk.trailing,
                };
                let parsed = entry.effective_parsed();
                cache.entries.insert(cache_key, entry);
                cache.evict_if_full();
                parsed
            } else if let Some(entry) = cache.entries.get_mut(&cache_key) {
                if entry.cursor.offset == offset {
                    for line in &chunk.lines {
                        entry.state.fold_line(line);
                    }
                    entry.cursor.offset = chunk.next_offset;
                    entry.cursor.update_meta(final_meta);
                    entry.tail = chunk.tail;
                    entry.trailing = chunk.trailing;
                }
                entry.effective_parsed()
            } else {
                drop(cache);
                let Some(full) = rollout.read_capped_from(0, None, opts.max_transcript_bytes)
                else {
                    stats.skipped_oversize += 1;
                    continue;
                };
                let full_meta = full.post_meta.as_ref().unwrap_or(&meta);
                let mut state = RolloutSummaryState::default();
                for line in &full.lines {
                    state.fold_line(line);
                }
                let entry = CachedSummary {
                    cursor: FileCursor::from_meta(full.next_offset, full_meta),
                    tail: full.tail,
                    state,
                    trailing: full.trailing,
                };
                let parsed = entry.effective_parsed();
                let mut cache = cache_mutex
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                #[cfg(test)]
                {
                    cache.opens += 1;
                    cache.bytes_read += full.bytes_read;
                }
                cache.entries.insert(cache_key, entry);
                cache.evict_if_full();
                parsed
            }
        };

        let session = match parsed {
            Some(parsed) => {
                emit_session_records(opts, stats, path, &parsed, RUNTIME);
                parsed.session_id.unwrap_or_else(|| key.clone())
            }
            // Remembered anyway, like the Claude pass's usage-free
            // transcripts, so an unsummarizable rollout is not re-read every
            // pass; it is re-read once it changes.
            None => key.clone(),
        };
        upsert_ledger(&db.conn, &key, &session, None, size, mtime, 0)?;
    }
    Ok(())
}

fn ledger_key(path: &Path) -> String {
    format!(
        "{LEDGER_PREFIX}{}",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests;
