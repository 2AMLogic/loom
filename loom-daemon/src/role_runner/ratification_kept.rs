//! Reviews the ratification lane keeps on this host (#17855).
//!
//! # The loop this closes
//!
//! A key's session ended in a review that parsed, and right before its marker
//! went out the forge read that guards the post — the re-read of the PR's
//! trusted comments (#16859) — was **shed**: every reader that serves the repo
//! was out of budget, so no request was sent. The lane never mints on an
//! unread history, so it posted nothing; but it also threw the review away,
//! counted one of the three attempts (#15329) and bought a whole new reviewer
//! session on the next pass — for a review it already had. On 2026-12-25
//! that was 98 of 277 finished reviews on one host in six hours.
//!
//! So the parsed review is **kept** here instead, on this host, and the next
//! pass whose reads are served posts it with no new session. Nothing is
//! posted blind: a kept review goes out only after a successful re-read of
//! the PR's head and of its trusted comments. It is dropped — not posted and
//! not kept — when the PR has moved to another head, when another writer
//! marked the key at this head, or when the forge refuses the post or a read
//! (which still counts an attempt, as before). A shed read counts nothing.
//!
//! # The file
//!
//! `<root>/.loom/state/ratification-lane/kept.json`, beside the [attempt
//! ledger](super::ratification_attempts::ledger_path) and like it per host
//! and never git-tracked (`.loom/state/*` is ignored, `init/post_init.rs`).
//! It is written atomically as soon as a review is kept or leaves, and read
//! at the start of every pass, so a kept review survives a daemon restart.
//! It holds the review text — the text the lane posts on the PR — and
//! nothing else reads it: no telemetry and no span carries it. An
//! unreadable file, or one written under other parse rules
//! ([`super::ratification_attempts::LEDGER_RULES`]), is treated as empty: a
//! review parsed under rules the lane no longer applies is reviewed again.
//! A failed save keeps the reviews in daemon memory, so this host still
//! posts them; deleting the file is the manual reset, and the key is
//! reviewed again as it was before this change.

use super::ratification_attempts::LEDGER_RULES;
use super::ratification_lane::Key;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The kept reviews' file, beside the attempt ledger.
pub const KEPT_FILE: &str = "kept.json";

/// Where the pass keeps reviews: [`KEPT_FILE`] beside the attempt `ledger`
/// (`.loom/state/ratification-lane/kept.json`).
#[must_use]
pub fn kept_path(ledger: &Path) -> PathBuf {
    ledger.with_file_name(KEPT_FILE)
}

/// The key a wire name (`ee` | `market`) names.
fn key_of(name: &str) -> Option<Key> {
    [Key::Ee, Key::Market]
        .into_iter()
        .find(|k| k.wire() == name)
}

/// One kept review: what [`super::ratification_lane::parse_review`] read
/// from a session's output for `key` at `head_sha` of `pr`, waiting for a
/// pass whose reads are served to post it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptReview {
    /// The target repo (`owner/name`).
    pub repo: String,
    pub pr: u64,
    /// The full 40-hex head the review is for.
    pub head_sha: String,
    /// `ee` | `market`.
    pub key: String,
    /// The review's normalized verdict token.
    pub token: String,
    /// The review text, as parsed: it is escaped and split into parts at
    /// post time, exactly as a fresh review's is.
    pub text: String,
    /// The session that produced the review, if known when it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// When the lane kept it.
    pub at: DateTime<Utc>,
}

impl KeptReview {
    fn is(&self, repo: &str, pr: u64, head_sha: &str, key: Key) -> bool {
        self.pr == pr
            && key_of(&self.key) == Some(key)
            && self.repo.eq_ignore_ascii_case(repo)
            && self.head_sha.eq_ignore_ascii_case(head_sha)
    }

    /// The key the review is for, when its wire name is one this lane knows.
    #[must_use]
    pub fn key(&self) -> Option<Key> {
        key_of(&self.key)
    }
}

/// The file's contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    /// [`LEDGER_RULES`] when the reviews were parsed.
    pub rules: u32,
    pub reviews: Vec<KeptReview>,
}

impl Default for Kept {
    fn default() -> Self {
        Self {
            rules: LEDGER_RULES,
            reviews: Vec::new(),
        }
    }
}

impl Kept {
    /// The review kept for `(repo, pr, head_sha, key)`.
    #[must_use]
    pub fn get(&self, repo: &str, pr: u64, head_sha: &str, key: Key) -> Option<&KeptReview> {
        self.reviews.iter().find(|r| r.is(repo, pr, head_sha, key))
    }

    /// Remove and return the review kept for `(repo, pr, head_sha, key)`.
    pub fn take(&mut self, repo: &str, pr: u64, head_sha: &str, key: Key) -> Option<KeptReview> {
        let at = self
            .reviews
            .iter()
            .position(|r| r.is(repo, pr, head_sha, key))?;
        Some(self.reviews.remove(at))
    }

    /// Keep `review`, replacing any review kept for the same key of the same
    /// PR at the same head: one key of one PR at one head has at most one.
    pub fn insert(&mut self, review: KeptReview) {
        if let Some(key) = key_of(&review.key) {
            self.take(&review.repo, review.pr, &review.head_sha, key);
        }
        self.reviews.push(review);
    }

    /// Add the reviews of `other` not kept here, and replace a kept review
    /// `other` has a newer copy of. Returns whether anything changed.
    pub fn merge(&mut self, other: &Kept) -> bool {
        let mut changed = false;
        for review in &other.reviews {
            let Some(key) = key_of(&review.key) else {
                continue;
            };
            match self.get(&review.repo, review.pr, &review.head_sha, key) {
                Some(kept) if kept.at >= review.at => {}
                _ => {
                    self.insert(review.clone());
                    changed = true;
                }
            }
        }
        changed
    }

    /// Drop `repo`'s reviews whose PR the forge no longer lists open at the
    /// head they were kept for, and return them for the log. `listed` is the
    /// `(pr, head)` of every open PR the listing served this pass; `None` —
    /// a listing that is empty, which may be a shed or a failed read — is no
    /// evidence that a PR closed or moved, so it drops nothing. Another
    /// repo's reviews are not this listing's to judge.
    pub fn prune(
        &mut self,
        repo: &str,
        listed: Option<&HashSet<(u64, String)>>,
    ) -> Vec<KeptReview> {
        let Some(listed) = listed else {
            return Vec::new();
        };
        let mut dropped = Vec::new();
        self.reviews.retain(|r| {
            if !r.repo.eq_ignore_ascii_case(repo) {
                return true;
            }
            let current = listed.contains(&(r.pr, r.head_sha.to_ascii_lowercase()));
            if !current {
                dropped.push(r.clone());
            }
            current
        });
        dropped
    }
}

/// Read the kept reviews at `path`. A missing file is empty; a file written
/// under other [`LEDGER_RULES`] is empty too, and so is a review whose key
/// this lane does not know.
///
/// # Errors
///
/// The file exists but cannot be read or does not parse; the caller treats
/// that as empty (fail open) and logs it.
pub fn load(path: &Path) -> Result<Kept, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Kept::default()),
        Err(e) => return Err(format!("{} could not be read: {e}", path.display())),
    };
    let mut kept: Kept = serde_json::from_str(&text)
        .map_err(|e| format!("{} did not parse: {e}", path.display()))?;
    if kept.rules != LEDGER_RULES {
        return Ok(Kept::default());
    }
    kept.reviews.retain(|r| key_of(&r.key).is_some());
    Ok(kept)
}

/// Write the kept reviews to `path` atomically (temp file, fsync, rename).
///
/// # Errors
///
/// Any I/O failure; the caller keeps the reviews in process memory.
pub fn save(path: &Path, kept: &Kept) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(kept).map_err(|e| e.to_string())?;
    crate::fs_util::write_atomic(path, &text, crate::fs_util::AtomicOpts::default())
        .map_err(|e| format!("{} could not be written: {e}", path.display()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn review(repo: &str, pr: u64, head: &str, key: Key, at: i64) -> KeptReview {
        KeptReview {
            repo: repo.into(),
            pr,
            head_sha: head.into(),
            key: key.wire().into(),
            token: "approve".into(),
            session: None,
            text: format!("## {}-key review: fixture", key.wire()),
            at: DateTime::<Utc>::UNIX_EPOCH + chrono::TimeDelta::seconds(at),
        }
    }

    fn listed(pr: u64, head: &str) -> HashSet<(u64, String)> {
        HashSet::from([(pr, head.to_string())])
    }

    #[test]
    fn a_key_of_a_pr_at_a_head_keeps_one_review_whatever_the_repo_casing() {
        let mut kept = Kept::default();
        kept.insert(review("o/r", 7, HEAD, Key::Ee, 1));
        kept.insert(review("O/R", 7, HEAD, Key::Ee, 2));
        kept.insert(review("o/r", 7, HEAD, Key::Market, 3));
        assert_eq!(kept.reviews.len(), 2, "{kept:?}");
        assert_eq!(kept.get("o/r", 7, HEAD, Key::Ee).map(|r| r.at.timestamp()), Some(2));
        assert!(kept.get("o/r", 7, &"f".repeat(40), Key::Ee).is_none());
        assert!(kept.get("o/r", 8, HEAD, Key::Ee).is_none());
        assert!(kept.get("o/other", 7, HEAD, Key::Ee).is_none());
        assert_eq!(
            kept.take("o/r", 7, HEAD, Key::Market).map(|r| r.key),
            Some("market".to_string())
        );
        assert!(kept.take("o/r", 7, HEAD, Key::Market).is_none());
        assert_eq!(kept.reviews.len(), 1);
    }

    #[test]
    fn no_listing_drops_nothing_and_a_listing_drops_what_moved_or_closed() {
        let mut kept = Kept::default();
        kept.insert(review("o/r", 7, HEAD, Key::Ee, 1));
        kept.insert(review("o/r", 8, HEAD, Key::Ee, 1));
        kept.insert(review("o/other", 7, HEAD, Key::Ee, 1));
        assert!(kept.prune("o/r", None).is_empty(), "no listing is no evidence");
        assert_eq!(kept.reviews.len(), 3);
        // #7 was pushed to another head and #8 closed: their reviews go; the
        // other repo's stays, whatever its PR is doing.
        let dropped = kept.prune("o/r", Some(&listed(7, &"f".repeat(40))));
        assert_eq!(dropped.iter().map(|r| r.pr).collect::<Vec<_>>(), [7, 8]);
        assert_eq!(kept.reviews.len(), 1);
        assert_eq!(kept.reviews[0].repo, "o/other");
    }

    #[test]
    fn the_file_round_trips_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = kept_path(&super::super::ratification_attempts::ledger_path(dir.path()));
        assert!(path.ends_with(".loom/state/ratification-lane/kept.json"));
        assert_eq!(load(&path).unwrap(), Kept::default(), "a missing file is empty");
        let mut kept = Kept::default();
        kept.insert(review("o/r", 7, HEAD, Key::Market, 5));
        save(&path, &kept).unwrap();
        // The next process on this host reads the same review back.
        assert_eq!(load(&path).unwrap(), kept);
        kept.take("o/r", 7, HEAD, Key::Market);
        save(&path, &kept).unwrap();
        assert_eq!(load(&path).unwrap().reviews.len(), 0);
    }

    #[test]
    fn an_unreadable_or_foreign_rules_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(KEPT_FILE);
        std::fs::write(&path, "{not json").unwrap();
        assert!(load(&path).unwrap_err().contains("did not parse"));
        std::fs::write(
            &path,
            serde_json::to_string(&Kept {
                rules: 0,
                reviews: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(load(&path).unwrap(), Kept::default(), "other parse rules keep nothing");
        // A file with no `rules` at all does not parse: it is treated as empty.
        std::fs::write(&path, r#"{"reviews":[]}"#).unwrap();
        assert!(load(&path).is_err());
        // A review under a key this lane does not know is nobody's.
        let mut kept = Kept::default();
        kept.insert(review("o/r", 7, HEAD, Key::Ee, 1));
        kept.reviews[0].key = "other".into();
        save(&path, &kept).unwrap();
        assert_eq!(load(&path).unwrap().reviews.len(), 0);
    }

    #[test]
    fn unsaved_reviews_merge_into_the_next_load_and_the_newer_copy_wins() {
        let mut file = Kept::default();
        file.insert(review("o/r", 7, HEAD, Key::Ee, 1));
        let mut memory = Kept::default();
        memory.insert(review("o/r", 7, HEAD, Key::Ee, 9));
        memory.insert(review("o/r", 7, HEAD, Key::Market, 4));
        assert!(file.merge(&memory));
        assert_eq!(file.reviews.len(), 2, "{file:?}");
        assert_eq!(file.get("o/r", 7, HEAD, Key::Ee).map(|r| r.at.timestamp()), Some(9));
        assert!(!file.merge(&memory), "nothing new the second time");
    }
}
