//! A bounded verb checkpoints the unit it is about to inspect. On restart
//! the inventory comes from Git again. Cursor bytes only compare positions
//! in that inventory; they are never opened as paths or used as keep/remove
//! decisions. An interrupted inspection therefore starts from its first gate.

use super::{read_small_regular, Budget, SeatReclaimArgs};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const RECORD: &str = ".loom-seat-reclaim-v1.json";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) enum Phase {
    #[default]
    Targets,
    Scratch,
    Pytest,
    Worktrees,
    Residue,
    Clones,
    Uv,
}

#[derive(Default, Deserialize, Serialize)]
struct Position {
    phase: Phase,
    // Serde preserves even non-UTF-8 names in OsString. Compare them as
    // paths so siblings and subtrees sort in the order discovery visits.
    group: OsString,
    item: OsString,
}

impl Position {
    fn key(&self) -> (Phase, &Path, &Path) {
        (self.phase, self.group.as_ref(), self.item.as_ref())
    }
}

#[derive(Deserialize, Serialize)]
struct Record {
    account: String,
    volume: (u64, u64),
    windows: [i64; 4],
    pass: Option<String>,
    next: Position,
}

#[derive(Default)]
pub(super) struct Progress {
    record: Option<(PathBuf, Record)>,
}

impl Progress {
    /// Use the container's writable tmpfs. A checkout in tmp still protects
    /// itself, including the checkpoint name if it happens to contain it.
    pub(super) fn path(tmp: &Path, protected: &[PathBuf]) -> Option<PathBuf> {
        if !super::scratch::real_dir(tmp) || !super::scratch::git_metadata_absent(tmp) {
            return None;
        }
        let path = tmp.canonicalize().ok()?.join(RECORD);
        if protected
            .iter()
            .any(|p| path.starts_with(p) || p.starts_with(&path))
        {
            return None;
        }
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => Some(path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(path),
            _ => None,
        }
    }

    /// A discovery walk can pass a completed sibling subtree without
    /// listing it. Ancestors of the retry point still need their live gates.
    pub(super) fn include_subtree(&self, phase: Phase, group: &Path, item: &Path) -> bool {
        let Some((_, record)) = &self.record else {
            return true;
        };
        let next = record.next.key();
        (phase, group, item) >= next
            || (phase == next.0 && group == next.1 && next.2.starts_with(item))
    }

    pub(super) fn load(
        root: &Path,
        record_path: Option<&Path>,
        args: &SeatReclaimArgs,
        budget: &Budget,
        pass: Option<String>,
    ) -> std::io::Result<Self> {
        if budget.0.is_none() {
            return Ok(Self::default());
        }
        let Some(path) = record_path else {
            return Ok(Self::default());
        };
        let meta = root.metadata()?;
        let mut record = Record {
            account: args.account.clone(),
            volume: (meta.dev(), meta.ino()),
            windows: [
                args.max_age_secs,
                args.clone_max_age_secs,
                args.clone_remove_after_secs,
                args.grace_secs,
            ],
            pass,
            next: Position::default(),
        };
        if let Some(old) = read_small_regular(path, 65536)
            .and_then(|s| serde_json::from_str::<Record>(&s).ok())
            .filter(|r| {
                r.account == record.account
                    && r.volume == record.volume
                    && r.windows == record.windows
                    && r.pass == record.pass
            })
        {
            record.next = old.next;
        }
        Ok(Self {
            record: Some((path.to_owned(), record)),
        })
    }

    /// Skip entire completed phases, including their discovery work.
    pub(super) fn phase(&mut self, phase: Phase) -> bool {
        if self
            .record
            .as_ref()
            .is_some_and(|(_, r)| r.next.phase == phase)
        {
            return true;
        }
        self.unit(phase, Path::new(""), Path::new(""))
    }

    /// Units in each phase arrive in (group, item) path order.
    pub(super) fn unit(&mut self, phase: Phase, group: &Path, item: &Path) -> bool {
        let Some((path, record)) = &mut self.record else {
            return true;
        };
        let position = (phase, group, item);
        if position < record.next.key() {
            return false;
        }
        if position != record.next.key() {
            record.next = Position {
                phase,
                group: group.into(),
                item: item.into(),
            };
            // Failure to save a position costs repetition, never a permission
            // to remove something. The previous atomic record is a safe retry.
            let result = serde_json::to_vec(record)
                .map_err(std::io::Error::other)
                .and_then(|body| {
                    crate::fs_util::write_atomic_in_existing_dir(
                        path,
                        &body,
                        crate::fs_util::AtomicOpts {
                            private: true,
                            ..Default::default()
                        },
                    )
                });
            if let Err(error) = result {
                log::warn!("seat_reclaim: could not checkpoint maintenance progress: {error}");
            }
        }
        true
    }

    pub(super) fn finish(path: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_position_belongs_to_one_volume_account_policy_and_pass() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let root = dir.path();
        let budget = Budget::parse(Some("60000"));
        let args = SeatReclaimArgs {
            account: "a".into(),
            max_age_secs: 20,
            clone_max_age_secs: 0,
            clone_remove_after_secs: 0,
            grace_secs: 10,
        };
        let load = |volume: &Path, args: &SeatReclaimArgs, pass: Option<String>| {
            Progress::load(volume, Some(&root.join(RECORD)), args, &budget, pass).unwrap()
        };
        assert!(load(root, &args, None).unit(Phase::Clones, root, &root.join("a")));
        assert!(!load(root, &args, None).phase(Phase::Targets));
        assert!(load(other.path(), &args, None).phase(Phase::Targets));
        assert!(load(
            root,
            &SeatReclaimArgs {
                account: "b".into(),
                ..args.clone()
            },
            None
        )
        .phase(Phase::Targets));
        assert!(load(
            root,
            &SeatReclaimArgs {
                grace_secs: 5,
                ..args.clone()
            },
            None
        )
        .phase(Phase::Targets));
        assert!(load(root, &args, Some("new overdue pass".into())).phase(Phase::Targets));
        std::fs::write(root.join(RECORD), "{malformed").unwrap();
        assert!(load(root, &args, None).phase(Phase::Targets));
        std::fs::remove_file(root.join(RECORD)).unwrap();
        assert!(load(root, &args, None).phase(Phase::Targets));
        let outside = other.path().join("draft");
        std::fs::write(&outside, "only copy").unwrap();
        std::os::unix::fs::symlink(&outside, root.join(RECORD)).unwrap();
        assert!(Progress::path(root, &[]).is_none(), "a symlink is never a checkpoint");
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "only copy");
    }
}
