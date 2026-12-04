//! What a launched Judge role tick did, as `loom.found_work`,
//! `loom.noop_reason`, `loom.judge_verdict` and `loom.head_sha` on its
//! `loom.role_attempt` span and `found_work` / `noop_reason` / `verdicts` on
//! its `role_tick.outcome` (#12362). Telemetry only.
//!
//! Every input is local: the tick's pick journal (the `Applied` entry
//! `forge verdict-labels` appends, and the claim handoff / prompt PR), and the
//! tail of the role's own log. No forge call, no label read.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::super::pick_journal::{self, JournalEntry};
use crate::observability::ops::quota::tail::{CursorAction, FileCursor};
use crate::telemetry::JudgeVerdictRecord;

/// `loom.found_work`.
pub const FOUND_WORK: &str = "loom.found_work";
/// `loom.noop_reason`.
pub const NOOP_REASON: &str = "loom.noop_reason";
/// `loom.head_sha`.
pub const HEAD_SHA: &str = "loom.head_sha";
/// `loom.judge_verdict`.
pub const JUDGE_VERDICT: &str = "loom.judge_verdict";

/// The reason an unassigned tick that won no claim and wrote no verdict
/// reports when its session named none.
pub const NO_CLAIM_NO_VERDICT: &str = "no_claim_no_verdict";

/// The journal `by` of a verdict write (`forge verdict-labels`).
const VERDICT_BY: &str = pick_journal::VERDICT_LABELS_BY;

/// How much of the role log's tail is searched for the session's outcome line.
const MAX_LOG_TAIL: usize = 64 * 1024;

/// One launched Judge tick's observed result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgeTick {
    /// A claim was won (or the prompt named a PR) or a verdict was written.
    pub found_work: bool,
    /// Why no work was found; set exactly when `found_work` is `false`.
    pub noop_reason: Option<String>,
    /// One entry per PR a verdict was written on, in PR order.
    pub verdicts: Vec<JudgeVerdictRecord>,
    /// The PR of the newest verdict write.
    last_pr: Option<u32>,
}

impl JudgeTick {
    /// The newest verdict written, if any.
    #[must_use]
    pub fn latest(&self) -> Option<&JudgeVerdictRecord> {
        let pr = self.last_pr?;
        self.verdicts.iter().find(|v| v.pr_number == pr)
    }

    /// The PR the tick wrote its newest verdict on.
    #[must_use]
    pub fn verdict_pr(&self) -> Option<u32> {
        self.last_pr
    }
}

/// The tick's result from its journal entries, the PR it claimed (or was
/// assigned), and the session's own outcome reason.
#[must_use]
pub fn from_entries(
    entries: &[JournalEntry],
    claimed_pr: Option<u64>,
    session_reason: Option<String>,
) -> JudgeTick {
    let mut verdicts: Vec<JudgeVerdictRecord> = Vec::new();
    let mut last_pr = None;
    for entry in entries {
        let JournalEntry::Applied {
            number,
            action,
            by,
            head_sha,
            ..
        } = entry
        else {
            continue;
        };
        if by != VERDICT_BY || !matches!(action.as_str(), "approved" | "changes_requested") {
            continue;
        }
        let record = JudgeVerdictRecord {
            pr_number: *number,
            head_sha: head_sha.clone(),
            verdict: action.clone(),
        };
        // Newest write per PR wins (a superseded approval is re-written).
        verdicts.retain(|v| v.pr_number != *number);
        verdicts.push(record);
        last_pr = Some(*number);
    }
    verdicts.sort_by_key(|v| v.pr_number);
    let found_work = claimed_pr.is_some() || !verdicts.is_empty();
    JudgeTick {
        found_work,
        noop_reason: (!found_work)
            .then(|| session_reason.unwrap_or_else(|| NO_CLAIM_NO_VERDICT.to_string())),
        verdicts,
        last_pr,
    }
}

/// Parse the `reason=` of one `LOOM_STEP_OUTCOME role=judge` line.
fn parse_judge_outcome_reason(line: &str) -> Option<String> {
    let rest = line
        .trim()
        .strip_prefix(crate::step_dispatch::outcome_ledger::OUTCOME_LINE_PREFIX)?;
    let field = |key: &str| {
        rest.split_whitespace()
            .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
    };
    (field("role")? == "judge")
        .then(|| field("reason").map(str::to_string))
        .flatten()
        .filter(|r| !r.is_empty())
}

/// The `reason=` of the last `LOOM_STEP_OUTCOME role=judge` line in `log`,
/// searched only after the last `# LOOM_RUNTIME_RESOLVED` marker so an earlier
/// tick's line is never read as this one's. `None` when there is no marker or
/// no such line.
#[must_use]
pub fn session_reason(log: &str) -> Option<String> {
    let start = log.rfind(crate::launch_record::RUNTIME_RESOLVED_MARKER)?;
    let section = &log[start..];
    let mut cut = section.len().saturating_sub(MAX_LOG_TAIL);
    while !section.is_char_boundary(cut) {
        cut += 1;
    }
    section[cut..]
        .lines()
        .rev()
        .find_map(parse_judge_outcome_reason)
}

/// Upper bound on cached `role-judge.log` cursors kept in memory.
const MAX_CACHED_JUDGE_LOGS: usize = 256;

#[derive(Debug, Clone, Default)]
struct JudgeLogState {
    marker_offset: Option<u64>,
    last_reason: Option<(u64, String)>,
}

impl JudgeLogState {
    fn fold_line(&mut self, line_offset: u64, line: &str) {
        if line.contains(crate::launch_record::RUNTIME_RESOLVED_MARKER) {
            self.marker_offset = Some(line_offset);
            self.last_reason = None;
        }
        if self.marker_offset.is_some() {
            if let Some(reason) = parse_judge_outcome_reason(line) {
                self.last_reason = Some((line_offset, reason));
            }
        }
    }

    fn reason_within_tail(&self, file_len: u64) -> Option<String> {
        let marker = self.marker_offset?;
        let (reason_offset, reason) = self.last_reason.as_ref()?;
        let tail_start = file_len.saturating_sub(MAX_LOG_TAIL as u64).max(marker);
        (*reason_offset >= tail_start).then(|| reason.clone())
    }
}

#[derive(Debug, Clone, Default)]
struct CachedJudgeLog {
    cursor: FileCursor,
    state: JudgeLogState,
    trailing: Option<(u64, String)>,
}

impl CachedJudgeLog {
    fn effective_reason(&self) -> Option<String> {
        if let Some((offset, trailing)) = self.trailing.as_ref() {
            let mut state = self.state.clone();
            state.fold_line(*offset, trailing);
            state.reason_within_tail(self.cursor.size)
        } else {
            self.state.reason_within_tail(self.cursor.size)
        }
    }
}

#[derive(Debug, Default)]
struct JudgeLogCursorCache {
    entries: HashMap<PathBuf, CachedJudgeLog>,
    #[cfg(test)]
    opens: u64,
    #[cfg(test)]
    bytes_read: u64,
}

static JUDGE_LOG_CACHE: OnceLock<Mutex<JudgeLogCursorCache>> = OnceLock::new();

fn judge_log_cache() -> &'static Mutex<JudgeLogCursorCache> {
    JUDGE_LOG_CACHE.get_or_init(|| Mutex::new(JudgeLogCursorCache::default()))
}

struct JudgeLogChunk {
    lines: Vec<(u64, String)>,
    trailing: Option<(u64, String)>,
    next_offset: u64,
    post_meta: Option<std::fs::Metadata>,
    bytes_read: u64,
}

fn read_judge_log_from(path: &Path, offset: u64) -> Option<JudgeLogChunk> {
    let mut file = std::fs::File::open(path).ok()?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut reader = BufReader::new(file);
    let mut lines = Vec::new();
    let mut trailing = None;
    let mut position = offset;
    let mut bytes_read = 0u64;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let line_offset = position;
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        bytes_read += n as u64;
        let ends_with_newline = buf.last() == Some(&b'\n');
        let line = String::from_utf8_lossy(&buf)
            .trim_end_matches(&['\r', '\n'][..])
            .to_string();
        if ends_with_newline {
            position += n as u64;
            lines.push((line_offset, line));
        } else {
            trailing = Some((line_offset, line));
            break;
        }
    }
    let post_meta = reader.into_inner().metadata().ok();
    Some(JudgeLogChunk {
        lines,
        trailing,
        next_offset: position,
        post_meta,
        bytes_read,
    })
}

fn session_reason_for_log_in(
    cache_mutex: &Mutex<JudgeLogCursorCache>,
    path: &Path,
) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let (offset, is_reset) = {
        let cache = cache_mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cache.entries.get(&key) {
            Some(entry) => match entry.cursor.classify(&meta) {
                CursorAction::Unchanged => return entry.effective_reason(),
                CursorAction::Append(offset) => (offset, false),
                CursorAction::Reset => (0, true),
            },
            None => (0, true),
        }
    };

    let Some(chunk) = read_judge_log_from(path, offset) else {
        if is_reset {
            let mut cache = cache_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.remove(&key);
        }
        return None;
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

    if is_reset {
        let mut state = JudgeLogState::default();
        for (line_offset, line) in &chunk.lines {
            state.fold_line(*line_offset, line);
        }
        let entry = CachedJudgeLog {
            cursor: FileCursor::from_meta(chunk.next_offset, final_meta),
            state,
            trailing: chunk.trailing,
        };
        let reason = entry.effective_reason();
        cache.entries.insert(key, entry);
        if cache.entries.len() > MAX_CACHED_JUDGE_LOGS {
            let mut by_age: Vec<(Option<std::time::SystemTime>, PathBuf)> = cache
                .entries
                .iter()
                .map(|(k, v)| (v.cursor.mtime, k.clone()))
                .collect();
            by_age.sort_by_key(|(mtime, _)| *mtime);
            let drop_count = cache.entries.len() - MAX_CACHED_JUDGE_LOGS / 2;
            for (_, old_key) in by_age.into_iter().take(drop_count) {
                cache.entries.remove(&old_key);
            }
        }
        return reason;
    }

    let new_id = FileCursor::from_meta(0, final_meta).identity;
    if let Some(entry) = cache.entries.get_mut(&key) {
        if entry.cursor.offset == offset
            && (entry.cursor.identity.is_none() || entry.cursor.identity == new_id)
        {
            for (line_offset, line) in &chunk.lines {
                entry.state.fold_line(*line_offset, line);
            }
            entry.cursor.offset = chunk.next_offset;
            entry.cursor.update_meta(final_meta);
            entry.trailing = chunk.trailing;
        }
        return entry.effective_reason();
    }

    drop(cache);
    let full = read_judge_log_from(path, 0)?;
    let full_meta = full.post_meta.as_ref().unwrap_or(&meta);
    let mut state = JudgeLogState::default();
    for (line_offset, line) in &full.lines {
        state.fold_line(*line_offset, line);
    }
    let entry = CachedJudgeLog {
        cursor: FileCursor::from_meta(full.next_offset, full_meta),
        state,
        trailing: full.trailing,
    };
    let reason = entry.effective_reason();
    let mut cache = cache_mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(test)]
    {
        cache.opens += 1;
        cache.bytes_read += full.bytes_read;
    }
    cache.entries.insert(key, entry);
    reason
}

/// Observe the Judge tick that just ran for `root`: its journal is peeked, not
/// taken (the drain after the span closes still needs it).
#[must_use]
pub fn observe(root: &Path, claimed_pr: Option<u64>) -> JudgeTick {
    let entries = pick_journal::peek(root)
        .map(|j| j.entries)
        .unwrap_or_default();
    let log = crate::role_runner::role_log_path(&root.join(".loom").join("logs"), "judge");
    let reason = session_reason_for_log_in(judge_log_cache(), &log);
    from_entries(&entries, claimed_pr, reason)
}

#[cfg(test)]
#[path = "judge_tick/tests.rs"]
mod tests;
