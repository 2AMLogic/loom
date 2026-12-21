//! The durable watch record and its per-workspace store (#16710).
//!
//! One file per watched PR, `.loom/state/main-ci-watch/pr-<N>.json`, written
//! atomically at every state change and read back by the next tick — which is
//! the whole of the restart story: a watcher that dies between two steps
//! resumes from whatever the last completed step persisted, and an action the
//! record says is still pending is re-derived from the forge before it is
//! repeated (see [`super::tick`]).
//!
//! The `seen/` directory beside the records holds one empty marker per
//! telemetry event already emitted ([`Store::mark`], created with
//! `create_new`), so a record is exported exactly once per host however many
//! times the tick replays it — the same dedupe `forge_merge_queue::events`
//! uses for its queue events.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where a watch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchState {
    /// Registered before the merge; the PR has not landed yet.
    Registered,
    /// The merge is tied to a landed commit; its required CI is being read.
    Watching,
    /// A required check concluded failing; the revert is in flight.
    Reverting,
    /// Every required context succeeded on the landed commit.
    Green,
    /// The revert landed.
    Reverted,
    /// The watch could not conclude, or the revert could not land: a human
    /// has to act. [`Watch::detail`] says why.
    Unresolved,
    /// The registered head never landed (the PR moved on, or closed unmerged).
    Abandoned,
}

impl WatchState {
    /// Whether no tick will ever step this watch again.
    #[must_use]
    pub fn terminal(self) -> bool {
        matches!(
            self,
            WatchState::Green
                | WatchState::Reverted
                | WatchState::Unresolved
                | WatchState::Abandoned
        )
    }

    /// The token the store, the log lines and the CLI print.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            WatchState::Registered => "registered",
            WatchState::Watching => "watching",
            WatchState::Reverting => "reverting",
            WatchState::Green => "green",
            WatchState::Reverted => "reverted",
            WatchState::Unresolved => "unresolved",
            WatchState::Abandoned => "abandoned",
        }
    }
}

/// The commit a registered head became on the default branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    /// The PR's `merge_commit_sha` once merged: a squash commit, a merge
    /// commit, or the merge-queue group commit — whatever the PR became.
    pub commit: String,
    /// The PR's `merged_at`, RFC 3339.
    pub merged_at: String,
    /// When this watch tied the merge, RFC 3339.
    pub tied_at: String,
    /// The default branch whose required contexts decide the verdict.
    pub base: String,
    /// The base branch's required contexts, once their lookup succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
    /// Consecutive failed required-context lookups so far.
    #[serde(default)]
    pub required_failures: u32,
    /// The required contexts that concluded failing, once the verdict is red.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

/// The revert a red verdict started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revert {
    /// The revert branch, [`super::revert::branch_name`].
    pub branch: String,
    /// When the verdict turned red, RFC 3339 — the revert window starts here.
    pub started_at: String,
    /// The revert PR, once one exists for the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// The revert PR's head at the last read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The head this watch built, recorded before it is pushed: the only
    /// head it will ever adopt or merge. A revert branch or PR at any other
    /// head — staged before the watch got there, or pushed to afterwards —
    /// ends the watch `Unresolved` for a human rather than merge a commit it
    /// did not build; so does a revert PR with nothing recorded here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built: Option<String>,
    /// The commit the revert landed as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Construction, push and PR-creation attempts that failed so far.
    #[serde(default)]
    pub attempts: u32,
    /// Consecutive refused merge calls.
    #[serde(default)]
    pub merge_refusals: u32,
    /// `loom:review-requested` was added to the revert PR (queue mode).
    #[serde(default)]
    pub review_requested: bool,
}

impl Revert {
    #[must_use]
    pub fn new(branch: String, started_at: String) -> Self {
        Self {
            branch,
            started_at,
            pr: None,
            head: None,
            built: None,
            commit: None,
            attempts: 0,
            merge_refusals: 0,
            review_requested: false,
        }
    }
}

/// One watched protected merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    /// `owner/repo`.
    pub repo: String,
    pub pr: u64,
    /// The admitted PR head — the commit Champion vouched for.
    pub head: String,
    /// RFC 3339.
    pub registered_at: String,
    /// Who registered it (a role name, or `human`).
    pub registered_by: String,
    pub state: WatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<Landed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert: Option<Revert>,
    /// A `token: sentence` account of an `Unresolved` or `Abandoned` end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// A terminal notice still to be posted on the PR ([`super::tick::notice`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<String>,
    /// RFC 3339.
    pub updated_at: String,
}

impl Watch {
    /// A fresh registration for `(repo, pr, head)`.
    ///
    /// # Errors
    ///
    /// `head` is not a full 40-hex commit SHA: a watch pinned to anything
    /// else could be tied to a commit it was never vouched for.
    pub fn registered(repo: &str, pr: u64, head: &str, by: &str, at: &str) -> Result<Self, String> {
        if !super::revert::is_sha40(head) {
            return Err(format!(
                "head `{head}` is not a full 40-character commit SHA; register the exact admitted head"
            ));
        }
        if pr == 0 {
            return Err("the PR number must be positive".to_string());
        }
        Ok(Self {
            repo: repo.to_string(),
            pr,
            head: head.to_ascii_lowercase(),
            registered_at: at.to_string(),
            registered_by: if by.is_empty() { "human" } else { by }.to_string(),
            state: WatchState::Registered,
            landed: None,
            revert: None,
            detail: None,
            notify: None,
            updated_at: at.to_string(),
        })
    }

    /// The commit this watch judges CI on: the landed commit, or the revert
    /// PR's head while the revert is in flight.
    #[must_use]
    pub fn judged_commit(&self) -> Option<&str> {
        self.landed.as_ref().map(|l| l.commit.as_str())
    }
}

/// The records of one workspace root.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    #[must_use]
    pub fn for_root(root: &Path) -> Self {
        Self {
            dir: root.join(".loom/state/main-ci-watch"),
        }
    }

    fn path(&self, pr: u64) -> PathBuf {
        self.dir.join(format!("pr-{pr}.json"))
    }

    /// The stored watch, if one parses. A corrupt file reads as absent: the
    /// steps are convergent, and a re-registration is idempotent.
    #[must_use]
    pub fn load(&self, pr: u64) -> Option<Watch> {
        let text = std::fs::read_to_string(self.path(pr)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Every watch that a tick may still step, sorted by PR number. An absent
    /// directory is simply no watches — the tick makes no forge call then.
    #[must_use]
    pub fn open(&self) -> Vec<Watch> {
        self.all()
            .into_iter()
            .filter(|w| !w.state.terminal())
            .collect()
    }

    /// Every stored watch, terminal or not, sorted by PR number.
    #[must_use]
    pub fn all(&self) -> Vec<Watch> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<Watch> = rd
            .flatten()
            .filter(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                n.starts_with("pr-") && n.ends_with(".json")
            })
            .filter_map(|e| {
                serde_json::from_str::<Watch>(&std::fs::read_to_string(e.path()).ok()?).ok()
            })
            .collect();
        out.sort_by_key(|w| w.pr);
        out
    }

    /// Write the record atomically (temp file + rename).
    ///
    /// # Errors
    ///
    /// The record could not be persisted. The caller treats that as "the
    /// step did not happen" and retries it on a later tick.
    pub fn store(&self, w: &Watch) -> std::io::Result<()> {
        let text =
            serde_json::to_string_pretty(w).map_err(|e| std::io::Error::other(e.to_string()))?;
        crate::fs_util::write_atomic(
            &self.path(w.pr),
            text.as_bytes(),
            crate::fs_util::AtomicOpts::default(),
        )
    }

    /// Record that the telemetry event `key` of this store was emitted.
    ///
    /// `Ok(true)` the first time, `Ok(false)` when the key was already
    /// marked — the caller emits only on `true`, so a replayed tick or a
    /// restart never exports a second record for the same event.
    ///
    /// # Errors
    ///
    /// The marker directory or file could not be created.
    pub fn mark(&self, key: &str) -> std::io::Result<bool> {
        let dir = self.dir.join("seen");
        std::fs::create_dir_all(&dir)?;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(key))
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_and_defaults_the_optional_fields() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::for_root(dir.path());
        assert!(store.open().is_empty(), "an absent directory is no watches");

        let w = Watch::registered("o/r", 7, &"a".repeat(40), "champion", "2026-12-04T00:00:00Z")
            .unwrap();
        store.store(&w).unwrap();
        assert_eq!(store.load(7), Some(w.clone()));
        assert_eq!(store.open(), vec![w.clone()]);

        let text = std::fs::read_to_string(dir.path().join(".loom/state/main-ci-watch/pr-7.json"))
            .unwrap();
        let back: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back["state"], "registered");
        assert!(back.get("landed").is_none(), "unset fields are not written");
        assert!(back.get("notify").is_none());
    }

    #[test]
    fn a_terminal_watch_is_not_open_but_stays_listed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::for_root(dir.path());
        let mut w =
            Watch::registered("o/r", 7, &"a".repeat(40), "", "2026-12-04T00:00:00Z").unwrap();
        assert_eq!(w.registered_by, "human");
        w.state = WatchState::Green;
        store.store(&w).unwrap();
        assert!(store.open().is_empty());
        assert_eq!(store.all().len(), 1);
        assert!(WatchState::Green.terminal());
        assert!(!WatchState::Reverting.terminal());
    }

    #[test]
    fn a_corrupt_or_partial_record_reads_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::for_root(dir.path());
        std::fs::create_dir_all(&store.dir).unwrap();
        std::fs::write(store.path(7), "{not json").unwrap();
        std::fs::write(store.dir.join(".tmpabc123"), "{}").unwrap();
        assert_eq!(store.load(7), None);
        assert!(store.all().is_empty(), "a staging file is not a record");
    }

    #[test]
    fn a_marked_event_is_new_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::for_root(dir.path());
        assert!(store.mark("landed-7").unwrap());
        assert!(!store.mark("landed-7").unwrap());
        assert!(store.mark("reverted-7").unwrap(), "another key is another event");
    }

    #[test]
    fn registration_refuses_anything_but_a_full_commit_sha() {
        assert!(Watch::registered("o/r", 7, "abc1234", "", "now").is_err());
        assert!(
            Watch::registered("o/r", 7, &"A".repeat(40), "", "now").is_err(),
            "a SHA is lowercase, as GitHub reports it"
        );
        assert!(Watch::registered("o/r", 0, &"a".repeat(40), "", "now").is_err());
    }
}
