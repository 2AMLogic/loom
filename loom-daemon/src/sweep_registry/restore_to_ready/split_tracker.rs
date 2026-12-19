//! A finished split tracker is never handed back to the Builder queue (Issue
//! #17222; the #13635 rule for the daemon's own release).
//!
//! # The bug
//!
//! A parent that was split into children carries no code of its own once
//! they have closed, and the Builder prompt refuses it (`builder.md` →
//! "Split-parent refusal"). In a daemon-dispatched step that refusal is a
//! step exit like any other: the reaper released the claim through
//! [`restore_label_to_ready_checked`](SweepRegistry::restore_label_to_ready_checked),
//! which re-added `loom:issue`, and the tracker went straight back into the
//! queue. #14461 drew three Builder passes that way (two on 2026-11-19, one
//! on 2026-12-07). The prompt paths had asked the split state since #13635;
//! no daemon writer did.
//!
//! # The rule
//!
//! **A release that would re-add `loom:issue` first asks
//! [`crate::parent_link::finished_split_tracker`], and on a verified
//! "children exist and every one is closed" removes the stale `loom:building`
//! claim only.** The children carry the code, so the tracker re-enters
//! intake/curation, where Curator closes it as already covered. A parent
//! whose body carries `<!-- loom:split-rescoped -->` was revised after the
//! split and is not finished (#15242): it is restored like any other issue.
//!
//! Same shape as the other carve-outs on this path. It is asked **last**, so
//! only a release that would otherwise re-add the queue label pays for it (a
//! veto label, a PR, a closed or never-ready issue or the tracker marker
//! already decide the outcome without a read), and it is fail-open: an
//! unreadable child list or parent body is never evidence, so the release
//! goes ahead as before and logs that. Skipped under `skip_label_flip`, like
//! every forge probe on the release path.
//!
//! # Cost
//!
//! Two reads on a normal release — the native sub-issue list and the marker
//! search — and a third for the parent body only once the children all read
//! closed. Each is bounded by the reaper's own `gh` deadline (#3973), not by
//! the facade's default.

use super::*;

impl SweepRegistry {
    /// The children of `issue` when it is a finished split tracker the writer
    /// `site` must not re-queue (Issue #17222): `None` for any other issue
    /// and for one whose split state could not be read.
    pub(super) fn finished_split_tracker(&self, site: &str, issue: u32) -> Option<Vec<u32>> {
        if self.config.skip_label_flip {
            return None;
        }
        let Some((owner, repo)) = self.resolve_owner_repo() else {
            log::warn!(
                "{site}: the split state of #{issue} could not be read (its repository is \
                 unresolved) — `loom:issue` unchecked (fail-open, #17222)"
            );
            return None;
        };
        crate::parent_link::finished_split_tracker(
            site,
            &self.resolved_gh(),
            &self.config.workspace_root,
            &format!("{owner}/{repo}"),
            issue,
            reap_gh_timeout(),
        )
    }
}
