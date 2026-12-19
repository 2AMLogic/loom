//! Incremental line reader for append-only usage stores (Issue #8930).
//!
//! Each burn sample reads only the bytes appended since the previous one: a
//! per-file cursor is the byte offset just past the last complete line. A
//! trailing line with no newline yet is left for the next poll, so a record
//! that is mid-write is never decoded half-written.
//!
//! - **Files are keyed by canonical path**, so a store reachable through a
//!   symlinked directory (a pooled Codex profile's `sessions/`, #8694) is read
//!   once.
//! - **Truncation or replacement resets the cursor.** A file shorter than its
//!   cursor, or (on Unix) one whose device/inode changed, is read again from
//!   the start with fresh per-file state. The caller's event filter and
//!   message-id memory keep that from re-counting.
//! - **Only recently written files are tracked.** A file not modified since
//!   `active_since` is dropped from the set, which bounds memory to the files
//!   in use. If it is written again it comes back as a new file and is read
//!   from the start, so the caller's `active_since` must be no later than the
//!   oldest record it would still count ([`super::burn::Emit::active_since`]).
//! - **A line longer than [`MAX_LINE_BYTES`] is skipped**, never held whole.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;

use chrono::{DateTime, Utc};

/// Longest line decoded. A usage record is small; a transcript line holding a
/// huge tool result is not usage and is skipped rather than buffered.
pub const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;

/// Samples at both ends of a consumed range. Rollouts and role logs normally
/// grow by appending. A truncate-and-regrow that changes either sample resets
/// the cursor. An in-place edit strictly between the samples can go undetected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RangeSamples {
    pub(crate) start: u64,
    first: Vec<u8>,
    last: std::collections::VecDeque<u8>,
}

impl RangeSamples {
    const SAMPLE_BYTES: usize = 512;

    pub(crate) fn new(start: u64) -> Self {
        Self {
            start,
            ..Self::default()
        }
    }

    /// Take samples from the very bytes used by the parser.
    pub(crate) fn extend(&mut self, bytes: &[u8]) {
        let first_len = (Self::SAMPLE_BYTES - self.first.len()).min(bytes.len());
        self.first.extend_from_slice(&bytes[..first_len]);
        let suffix = &bytes[bytes.len().saturating_sub(Self::SAMPLE_BYTES)..];
        let discard = (self.last.len() + suffix.len()).saturating_sub(Self::SAMPLE_BYTES);
        self.last.drain(..discard);
        self.last.extend(suffix);
    }

    /// At most two sample reads. On a match, leave the descriptor at the resume offset.
    pub(crate) fn matches(&self, file: &mut File, end: u64) -> std::io::Result<bool> {
        let mut buf = [0; Self::SAMPLE_BYTES];
        file.seek(SeekFrom::Start(self.start))?;
        file.read_exact(&mut buf[..self.first.len()])?;
        if buf[..self.first.len()] != self.first {
            return Ok(false);
        }
        let after_first = self.start + self.first.len() as u64;
        let tail_len = (end.saturating_sub(after_first)).min(self.last.len() as u64) as usize;
        file.seek(SeekFrom::Start(end - tail_len as u64))?;
        file.read_exact(&mut buf[..tail_len])?;
        Ok(buf[..tail_len]
            .iter()
            .eq(self.last.iter().skip(self.last.len() - tail_len)))
    }
}

/// Per-file incremental read cursor (`offset` + `size` + `mtime` + Unix `(dev, ino)`).
///
/// Shared by every append-only file reader so unchanged files are skipped on
/// `stat` alone, appends seek to `offset`, and truncations or replacements
/// fall back to a full read from byte 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileCursor {
    /// Byte offset already consumed (the start point for the next read).
    pub offset: u64,
    /// File length observed when this cursor was recorded.
    pub size: u64,
    /// File modification time observed when this cursor was recorded.
    pub mtime: Option<std::time::SystemTime>,
    /// Unix `(dev, ino)` observed when this cursor was recorded, to detect
    /// rename replacements even when the replacement file is longer.
    pub identity: Option<(u64, u64)>,
}

/// How an on-disk file's current metadata compares against a saved [`FileCursor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorAction {
    /// Same `size`, `mtime`, and file identity: do not open.
    Unchanged,
    /// File grew in place (`len > size`, same identity, `offset > 0`): seek
    /// to `offset` and read only the newly appended bytes.
    Append(u64),
    /// Uninitialized cursor, truncated file (`len < size` or `len < offset`),
    /// replaced file (different identity), or overwritten in place at the same
    /// size (`mtime` changed): reset state and read from byte 0.
    Reset,
}

impl FileCursor {
    /// Record a cursor after consuming up to `offset` bytes from a file whose
    /// `stat` returned `meta`.
    #[must_use]
    pub fn from_meta(offset: u64, meta: &std::fs::Metadata) -> Self {
        Self {
            offset,
            size: meta.len(),
            mtime: meta.modified().ok(),
            identity: identity(meta),
        }
    }

    /// Refresh `size`, `mtime`, and `identity` from `meta`, keeping `offset`.
    pub fn update_meta(&mut self, meta: &std::fs::Metadata) {
        self.size = meta.len();
        self.mtime = meta.modified().ok();
        self.identity = identity(meta);
    }

    /// Whether this cursor has been initialized from a prior `stat`.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.mtime.is_some() || self.identity.is_some() || self.size > 0 || self.offset > 0
    }

    /// Decide whether to skip, seek-append, or full-reset for `meta`.
    #[must_use]
    pub fn classify(&self, meta: &std::fs::Metadata) -> CursorAction {
        if !self.is_initialized() {
            return CursorAction::Reset;
        }
        let len = meta.len();
        let mtime = meta.modified().ok();
        let id = identity(meta);
        if self.identity.is_some() && self.identity != id {
            return CursorAction::Reset;
        }
        if len < self.size || len < self.offset {
            return CursorAction::Reset;
        }
        if len == self.size {
            if self.mtime == mtime {
                return CursorAction::Unchanged;
            }
            return CursorAction::Reset;
        }
        if self.offset == 0 {
            CursorAction::Reset
        } else {
            CursorAction::Append(self.offset)
        }
    }
}

#[cfg(unix)]
fn identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Per-file cursors plus caller state `S` (e.g. Codex's running counters).
#[derive(Debug)]
pub struct TailSet<S> {
    files: HashMap<PathBuf, (FileCursor, S)>,
}

impl<S> Default for TailSet<S> {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
        }
    }
}

impl<S: Default> TailSet<S> {
    /// The files currently tracked, so a caller whose discovery is bounded
    /// (Codex's date directories) can keep polling a long-running file.
    pub fn tracked(&self) -> impl Iterator<Item = &PathBuf> {
        self.files.keys()
    }

    /// Read every complete line appended to `paths` since the previous poll,
    /// calling `on_line(state, line)` for each. Files modified before
    /// `active_since`, missing, or no longer listed are dropped.
    pub fn poll(
        &mut self,
        paths: impl IntoIterator<Item = PathBuf>,
        active_since: DateTime<Utc>,
        mut on_line: impl FnMut(&mut S, &str),
    ) {
        let mut next: HashMap<PathBuf, (FileCursor, S)> = HashMap::new();
        for path in paths {
            // Stat before resolving: most files are idle, and skipping them
            // costs one `stat` rather than a path canonicalisation.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let recent = meta
                .modified()
                .is_ok_and(|modified| DateTime::<Utc>::from(modified) >= active_since);
            if !meta.is_file() || !recent {
                continue;
            }
            let key = path.canonicalize().unwrap_or(path);
            if next.contains_key(&key) {
                continue;
            }
            let (mut cursor, mut state) = self.files.remove(&key).unwrap_or_default();
            match cursor.classify(&meta) {
                CursorAction::Unchanged => {}
                CursorAction::Append(_) => {
                    // An unreadable file keeps its cursor and is retried next poll.
                    if read_lines_from(&key, &mut cursor.offset, MAX_LINE_BYTES, |line| {
                        on_line(&mut state, line);
                    })
                    .is_ok()
                    {
                        cursor.update_meta(&meta);
                    }
                }
                CursorAction::Reset => {
                    let mut fresh_offset = 0;
                    let mut fresh_state = S::default();
                    if read_lines_from(&key, &mut fresh_offset, MAX_LINE_BYTES, |line| {
                        on_line(&mut fresh_state, line);
                    })
                    .is_ok()
                    {
                        cursor = FileCursor::from_meta(fresh_offset, &meta);
                        state = fresh_state;
                    }
                }
            }
            next.insert(key, (cursor, state));
        }
        self.files = next;
    }
}

/// Decode complete lines of `path` from `*offset`, advancing it past the last
/// newline read.
fn read_lines_from(
    path: &std::path::Path,
    offset: &mut u64,
    max_line: u64,
    mut on_line: impl FnMut(&str),
) -> std::io::Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(*offset))?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut position = *offset;
    let mut skipping = false;
    loop {
        buf.clear();
        let read = (&mut reader).take(max_line).read_until(b'\n', &mut buf)?;
        if read == 0 {
            break;
        }
        position += read as u64;
        if buf.last() != Some(&b'\n') {
            if read as u64 >= max_line {
                // Over-long: discard it through its newline.
                skipping = true;
                continue;
            }
            // A partial last line, still being written.
            break;
        }
        *offset = position;
        if std::mem::take(&mut skipping) {
            continue;
        }
        if let Ok(line) = std::str::from_utf8(&buf) {
            on_line(line.trim_end());
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "tail_tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::assert_bounded_append_io;
