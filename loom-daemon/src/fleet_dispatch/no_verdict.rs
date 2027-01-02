//! The captain's ledger of Judge passes that ended without a verdict
//! (#18047).
//!
//! The per-head bound (`judge_backstop`, #15967) counts the passes a PR took
//! at one head. Each pass is recorded on its released lease comment, which
//! fleet mode is to stop creating. This ledger keeps the same pass on the
//! captain: a worker records it when its release does, and any worker reads
//! it back at a later release. [`super::no_verdict_client`] is the worker's
//! side.
//!
//! - **Durable.** Unlike the assignment table, it survives a captain restart
//!   or roll: each record is one JSON line appended and synced to a file
//!   before the call is answered, and the file is replayed at start. A line a
//!   crash tore is skipped.
//! - **One pass, one record.** A retried record is the pass it repeats
//!   ([`same_pass`]), so it counts once.
//! - **Cleared as the comments are.** `lease pr backstop-clear` drops the
//!   passes at a head recorded inside the backstop's window; older ones stand.
//! - **Bounded by count, never by age**, as the bound itself ignores age:
//!   past [`MAX_PASSES`] the PRs whose newest pass is oldest are dropped.
//! - **Repo names** compare without case, as in [`super::queue`].

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::proto::NoVerdictPass;
use crate::judge_backstop::WINDOW_HOURS;

/// The ledger's file, under the captain's loom dir.
pub const LEDGER_FILE: &str = "fleet-dispatch/no-verdict-passes.jsonl";

/// The most passes kept, and the most lines a file may hold before a start
/// rewrites it.
pub const MAX_PASSES: usize = 20_000;

/// The sweep id of a claimant that had none (`cli/pr_lease.rs`): unrelated
/// passes share it, so it alone identifies nothing.
pub const UNKNOWN_SWEEP: &str = "pr-lease-unknown";

/// Whether two records at one head are the same pass: one claimant records
/// one pass per head. Claimants without a sweep id are told apart by their
/// lease comment.
#[must_use]
pub fn same_pass(a: (&str, &str, u64), b: (&str, &str, u64)) -> bool {
    (a.0, a.1) == (b.0, b.1) && (a.1 != UNKNOWN_SWEEP || a.2 == b.2)
}

/// One line of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Line {
    Pass {
        repo: String,
        item: u64,
        pass: NoVerdictPass,
    },
    Clear {
        repo: String,
        item: u64,
        head: String,
        at: DateTime<Utc>,
    },
}

/// The ledger, its passes in memory and its file.
#[derive(Debug)]
pub struct Ledger {
    path: PathBuf,
    passes: HashMap<(String, u64), Vec<NoVerdictPass>>,
    count: usize,
    max: usize,
    /// The file ends inside a line: the next append starts a new one.
    torn: bool,
}

impl Ledger {
    /// The ledger kept at `path`, replayed; a missing file is an empty one.
    ///
    /// # Errors
    ///
    /// The file exists and could not be read, or needed compaction and could
    /// not be rewritten. The caller then serves no ledger, so that nobody
    /// mistakes an unreadable history for an empty one.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_bounded(path, MAX_PASSES)
    }

    fn open_bounded(path: &Path, max: usize) -> io::Result<Self> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut ledger = Self {
            path: path.to_path_buf(),
            passes: HashMap::new(),
            count: 0,
            max,
            torn: bytes.last().is_some_and(|b| *b != b'\n'),
        };
        let (mut lines, mut unread) = (0, 0);
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            lines += 1;
            match serde_json::from_slice(line) {
                Ok(line) => ledger.apply(line),
                Err(_) => unread += 1,
            }
        }
        if unread > 0 {
            log::warn!("fleet-dispatch: skipped {unread} unreadable line(s) of {}", path.display());
        }
        if lines > max {
            ledger.compact()?;
        }
        Ok(ledger)
    }

    /// Record `pass` on `(repo, item)`. `Ok(false)`: it was recorded before,
    /// and nothing changed.
    ///
    /// # Errors
    ///
    /// The line could not be written; the pass is then not recorded.
    pub fn record(&mut self, repo: &str, item: u64, pass: NoVerdictPass) -> io::Result<bool> {
        let known = self.passes.get(&key(repo, item)).is_some_and(|all| {
            all.iter()
                .any(|p| p.head == pass.head && same_pass(p.key(), pass.key()))
        });
        if known {
            return Ok(false);
        }
        let line = Line::Pass {
            repo: repo.to_string(),
            item,
            pass,
        };
        self.append(&line)?;
        self.apply(line);
        Ok(true)
    }

    /// Every pass recorded on `(repo, item)` at `head`, oldest first.
    #[must_use]
    pub fn at_head(&self, repo: &str, item: u64, head: &str) -> Vec<NoVerdictPass> {
        let mut passes: Vec<_> = self
            .passes
            .get(&key(repo, item))
            .into_iter()
            .flatten()
            .filter(|p| p.head.eq_ignore_ascii_case(head))
            .cloned()
            .collect();
        passes.sort_by_key(|p| p.at);
        passes
    }

    /// Drop the passes on `(repo, item)` at `head` recorded less than
    /// [`WINDOW_HOURS`] before `now`; how many there were.
    ///
    /// # Errors
    ///
    /// The clear could not be written; the passes then stand.
    pub fn clear(
        &mut self,
        repo: &str,
        item: u64,
        head: &str,
        now: DateTime<Utc>,
    ) -> io::Result<usize> {
        let cleared = self
            .at_head(repo, item, head)
            .iter()
            .filter(|p| in_window(p, now))
            .count();
        if cleared > 0 {
            let line = Line::Clear {
                repo: repo.to_string(),
                item,
                head: head.to_string(),
                at: now,
            };
            self.append(&line)?;
            self.apply(line);
        }
        Ok(cleared)
    }

    fn apply(&mut self, line: Line) {
        match line {
            Line::Pass { repo, item, pass } => {
                self.passes.entry(key(&repo, item)).or_default().push(pass);
                self.count += 1;
                while self.count > self.max {
                    self.drop_oldest_pr();
                }
            }
            Line::Clear {
                repo,
                item,
                head,
                at,
            } => {
                if let Some(all) = self.passes.get_mut(&key(&repo, item)) {
                    let before = all.len();
                    all.retain(|p| !p.head.eq_ignore_ascii_case(&head) || !in_window(p, at));
                    self.count -= before - all.len();
                }
            }
        }
    }

    fn drop_oldest_pr(&mut self) {
        let oldest = self
            .passes
            .iter()
            .min_by_key(|(_, all)| all.iter().map(|p| p.at).max())
            .map(|(pr, _)| pr.clone());
        let dropped = oldest.and_then(|pr| self.passes.remove(&pr));
        self.count -= dropped.map_or(self.count, |all| all.len());
    }

    fn append(&mut self, line: &Line) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut bytes = if self.torn { vec![b'\n'] } else { Vec::new() };
        bytes.extend(serde_json::to_vec(line)?);
        bytes.push(b'\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        // Until the write is known whole, the file may end inside a line.
        self.torn = true;
        file.write_all(&bytes)?;
        file.sync_data()?;
        self.torn = false;
        Ok(())
    }

    /// Rewrite the file as the passes that stand.
    fn compact(&mut self) -> io::Result<()> {
        let mut bytes = Vec::new();
        for ((repo, item), all) in &self.passes {
            for pass in all {
                serde_json::to_writer(
                    &mut bytes,
                    &Line::Pass {
                        repo: repo.clone(),
                        item: *item,
                        pass: pass.clone(),
                    },
                )?;
                bytes.push(b'\n');
            }
        }
        crate::fs_util::write_atomic(&self.path, &bytes, crate::fs_util::AtomicOpts::default())?;
        self.torn = false;
        Ok(())
    }
}

fn key(repo: &str, item: u64) -> (String, u64) {
    (repo.to_ascii_lowercase(), item)
}

fn in_window(pass: &NoVerdictPass, now: DateTime<Utc>) -> bool {
    now - pass.at < Duration::hours(WINDOW_HOURS)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HEAD: &str = "3333333333333333333333333333333333333333";
    const OTHER: &str = "2222222222222222222222222222222222222222";

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn pass(sweep: &str, head: &str, hours_ago: i64) -> NoVerdictPass {
        NoVerdictPass {
            head: head.into(),
            labels: "review-requested".into(),
            lease_host: "host-a".into(),
            sweep: sweep.into(),
            lease: 7,
            at: now() - Duration::hours(hours_ago),
        }
    }

    fn sweeps(l: &Ledger, repo: &str, item: u64, head: &str) -> Vec<String> {
        l.at_head(repo, item, head)
            .into_iter()
            .map(|p| p.sweep)
            .collect()
    }

    #[test]
    fn a_reopened_ledger_has_every_pass_once_and_no_cleared_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/passes.jsonl");
        let mut l = Ledger::open(&path).unwrap();
        assert!(l.record("Acme/W", 7, pass("old", HEAD, 30)).unwrap());
        assert!(l.record("acme/w", 7, pass("s1", HEAD, 2)).unwrap());
        assert!(!l.record("acme/w", 7, pass("s1", HEAD, 1)).unwrap(), "a retry");
        assert!(l.record("acme/w", 7, pass("s1", OTHER, 1)).unwrap());
        assert!(l.record("acme/w", 8, pass("s1", HEAD, 1)).unwrap());
        let mut l = Ledger::open(&path).unwrap();
        assert_eq!(sweeps(&l, "acme/w", 7, HEAD), ["old", "s1"]);
        assert!(!l.record("acme/w", 7, pass("s1", HEAD, 0)).unwrap());

        // A clear drops the head's in-window passes and nothing else.
        assert_eq!(l.clear("acme/w", 7, HEAD, now()).unwrap(), 1);
        assert_eq!(l.clear("acme/w", 7, HEAD, now()).unwrap(), 0);
        for l in [l, Ledger::open(&path).unwrap()] {
            assert_eq!(sweeps(&l, "acme/w", 7, HEAD), ["old"]);
            assert_eq!(sweeps(&l, "acme/w", 7, OTHER), ["s1"]);
            assert_eq!(sweeps(&l, "acme/w", 8, HEAD), ["s1"]);
        }
    }

    #[test]
    fn claimants_without_a_sweep_id_are_told_apart_by_their_lease() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Ledger::open(&dir.path().join("p")).unwrap();
        let mut p = pass(UNKNOWN_SWEEP, HEAD, 1);
        assert!(l.record("a/b", 1, p.clone()).unwrap());
        assert!(!l.record("a/b", 1, p.clone()).unwrap());
        p.lease = 8;
        assert!(l.record("a/b", 1, p).unwrap());
    }

    /// A crash mid-append loses that line alone: what is appended next is
    /// still read back.
    #[test]
    fn a_torn_line_costs_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        Ledger::open(&path)
            .unwrap()
            .record("a/b", 1, pass("s1", HEAD, 3))
            .unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(br#"{"op":"pass","repo":"a/b","it"#);
        fs::write(&path, bytes).unwrap();
        let mut l = Ledger::open(&path).unwrap();
        l.record("a/b", 1, pass("s2", HEAD, 2)).unwrap();
        assert_eq!(sweeps(&Ledger::open(&path).unwrap(), "a/b", 1, HEAD), ["s1", "s2"]);
    }

    #[test]
    fn a_pass_that_cannot_be_written_is_not_recorded_and_an_unreadable_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        // The ledger's directory cannot exist: a file is in its place.
        let mut l = Ledger {
            path: file.join("p"),
            passes: HashMap::new(),
            count: 0,
            max: MAX_PASSES,
            torn: false,
        };
        assert!(l.record("a/b", 1, pass("s1", HEAD, 1)).is_err());
        assert!(l.at_head("a/b", 1, HEAD).is_empty());
        // A directory in the file's place is not an empty ledger.
        assert!(Ledger::open(dir.path()).is_err());
    }

    #[test]
    fn past_the_cap_the_stalest_pr_goes_and_a_start_rewrites_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p");
        let mut l = Ledger::open_bounded(&path, 3).unwrap();
        l.record("a/b", 1, pass("s1", HEAD, 9)).unwrap();
        l.record("a/b", 2, pass("s1", HEAD, 8)).unwrap();
        l.record("a/b", 1, pass("s2", HEAD, 7)).unwrap();
        l.record("a/b", 3, pass("s1", HEAD, 6)).unwrap();
        assert!(l.at_head("a/b", 2, HEAD).is_empty(), "PR 2's newest pass is the oldest");
        let l = Ledger::open_bounded(&path, 3).unwrap();
        assert_eq!(sweeps(&l, "a/b", 1, HEAD), ["s1", "s2"]);
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
        let l = Ledger::open_bounded(&path, 3).unwrap();
        assert_eq!(l.count, 3);
        assert_eq!(sweeps(&l, "a/b", 3, HEAD), ["s1"]);
    }
}
