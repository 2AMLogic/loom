//! The local writer releases the hold before it can confirm the stage or post
//! the notice. Keep the intended notice across that gap, outside the blocked
//! population and shared by this user's worktrees for the same forge/repo.

use super::{
    has_label, post_comment, read_issue, record, unpark_protected, Artifact, LocalWriter, Notified,
    NotifyClearedBlockersArgs, UnparkEdit, Unparked,
};
use crate::forge_etag_store::{host_scope, Target};
use crate::fs_util::{write_atomic, AtomicOpts, FileLock};
use crate::short_hash::short_sha16;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) struct Store(PathBuf);

impl Store {
    pub(super) fn for_target(target: &Target) -> Option<Self> {
        let repo = target.repo.as_deref()?;
        let scope = format!("{}/{repo}", host_scope(target)).to_ascii_lowercase();
        let base = dirs::state_dir().or_else(dirs::data_local_dir)?;
        Some(Self(base.join("loom/unpark-notices").join(short_sha16(&scope))))
    }

    // One stable lock per repository. Both recovery and a new release hold it
    // from the live issue read through posting and retiring the receipt.
    pub(super) fn lock(&self) -> Result<FileLock> {
        Ok(FileLock::lock_exclusive(&self.0.join("lock"))?)
    }

    fn path(&self, number: i64) -> PathBuf {
        self.0.join(format!("{number}.json"))
    }

    pub(super) fn numbers(&self) -> Result<Vec<i64>> {
        let entries = match fs::read_dir(&self.0) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            result => result?,
        };
        let mut numbers = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            if let Some(n) = name.to_str().and_then(|s| s.strip_suffix(".json")) {
                numbers.push(n.parse()?);
            }
        }
        numbers.sort_unstable();
        Ok(numbers)
    }

    fn load(&self, number: i64) -> Result<Option<Notice>> {
        match fs::read(self.path(number)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn retry(
        &self,
        number: i64,
        closed: &[i64],
        args: &NotifyClearedBlockersArgs,
        writer: &LocalWriter<'_>,
    ) -> Result<Option<Notified>> {
        let _lock = if args.dry_run {
            None
        } else {
            Some(self.lock()?)
        };
        let Some(notice) = self.load(number)? else {
            return Ok(None);
        };
        if !args.resweep && !notice.cited.iter().any(|n| closed.contains(n)) {
            return Ok(None);
        }
        let (repo, mode) = if args.dry_run {
            (writer.scanned.context("unresolved repository")?, Delivery::Preview)
        } else {
            (writer.target()?, Delivery::Retry)
        };
        if !notice.deliver(self, repo, number, writer.root, mode)? {
            return Ok(None);
        }
        Ok(Some(Notified {
            kind: Artifact::Issue,
            number,
            cited: notice.cited,
            reasons: vec![],
            posted: !args.dry_run,
            // A dry run previews the pending comment; the hold is already gone.
            unparked: (!args.dry_run).then_some(Unparked::To(notice.edit.destination)),
            why: None,
        }))
    }

    pub(super) fn save(&self, number: i64, notice: &Notice) -> Result<()> {
        Ok(write_atomic(
            &self.path(number),
            &serde_json::to_vec(notice)?,
            AtomicOpts {
                private: true,
                sync_dir: true,
            },
        )?)
    }

    pub(super) fn retire(&self, number: i64) -> Result<()> {
        Ok(fs::remove_file(self.path(number))?)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Notice {
    cited: Vec<i64>,
    edit: UnparkEdit,
    marker: String,
    park: String,
    comment: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Delivery {
    New,
    Retry,
    Preview,
}

fn park_fingerprint(body: &str) -> String {
    let records = crate::park_record::parse(body);
    short_sha16(
        &records
            .iter()
            .map(crate::park_record::render)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

impl Notice {
    pub(super) fn new(cited: &[i64], edit: UnparkEdit, body: &str, comment: String) -> Self {
        // An advisory or an earlier unpark can already carry the same blocker
        // markers. Identify this specific delivery if a POST loses its reply.
        let id = uuid::Uuid::new_v4();
        Self {
            cited: cited.to_vec(),
            edit,
            park: park_fingerprint(body),
            marker: format!("<!-- loom:unpark-notice id={id} -->"),
            comment,
        }
    }

    /// True for a new POST or its dry-run preview. On an unknown outcome keep the
    /// receipt. Retiring it for an issue that moved past the recorded stage is
    /// reported as an error, like the other retirements, and posts nothing.
    /// Retrying reads live state and comments and never edits labels.
    pub(super) fn deliver(
        &self,
        store: &Store,
        repo: &str,
        number: i64,
        root: &Path,
        mode: Delivery,
    ) -> Result<bool> {
        if mode != Delivery::New {
            let comments = crate::comment_trust::records::fetch_trusted_comments(
                repo,
                &number.to_string(),
                root,
                false,
            )
            .context("could not verify the pending unpark notice")?;
            if comments
                .iter()
                .filter_map(|c| c["body"].as_str())
                .any(|body| body.lines().any(|line| line == self.marker))
            {
                if mode != Delivery::Preview {
                    store.retire(number)?;
                }
                return Ok(false);
            }
        }
        // Read labels last, after the potentially paginated comment walk.
        let issue =
            read_issue(number, repo, root).context("unpark result could not be confirmed")?;
        let labels = issue.labels;
        if issue.state != "open"
            || has_label(&labels, "loom:blocked")
            || park_fingerprint(issue.body.as_deref().unwrap_or_default()) != self.park
        {
            if mode != Delivery::Preview {
                store.retire(number)?;
            }
            anyhow::bail!("unpark deferred: issue closed, re-blocked, or park changed");
        }
        if let Some(later) = self.edit.superseded_by(&labels) {
            if mode != Delivery::Preview {
                store.retire(number)?;
            }
            anyhow::bail!(
                "unpark notice superseded: the issue has moved from {} to {later}",
                self.edit.destination.label()
            );
        }
        ensure!(
            self.edit.confirmed(&labels) && !unpark_protected(&labels),
            "unpark result could not be confirmed: issue labels differ from the edit"
        );
        if mode == Delivery::Preview {
            return Ok(true);
        }
        if mode == Delivery::New {
            record(
                number,
                false,
                Some((
                    self.edit.added().into_iter().map(str::to_owned).collect(),
                    self.edit.removed().into_iter().map(str::to_owned).collect(),
                )),
            );
        }
        let body = format!("{}\n{}", self.comment, self.marker);
        ensure!(
            post_comment(Artifact::Issue, number, &body, repo, root),
            "could not post the unpark notice; retained for retry"
        );
        record(number, true, None);
        store.retire(number)?;
        Ok(true)
    }
}
