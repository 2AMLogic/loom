//! Concrete [`WorkSource`] / [`WorkDispatcher`] implementations that wire the
//! finder to the live forge (`gh`) and the daemon's [`SweepRegistry`].
//!
//! These adapters are the runtime glue and shell out to `gh` / spawn
//! children, so they are not unit-tested directly (mirroring
//! [`crate::epic_supervisor::forge`]).
//!
//! Extracted from the inline `pub mod forge { … }` block in `work_finder.rs`
//! into its own file (#8572), like [`super::registry_refresh`]. Pure move — the
//! module's position in the module tree, and therefore every `super::` path
//! inside it, is unchanged.

use super::{WorkDispatcher, WorkItem, WorkSource};
use crate::sweep_registry::SweepRegistry;
use crate::types::SweepState;
use anyhow::Result;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// A forge-backed [`WorkSource`] that lists open `loom:issue` items via
/// `gh`. Mirrors [`crate::epic_supervisor::forge::GhEpicSource`].
///
/// Nothing constructs one in production since #17567: the step engine
/// ([`crate::step_dispatch`]) lists its own rows. It is kept, with
/// [`WorkSource`], because its [`WorkSource::list_ready_issues`] is the only
/// place the Curator intake reconcile (#10041) is invoked; see #17750.
pub struct GhWorkSource {
    gh_bin: PathBuf,
    repo: Option<String>,
    /// Working directory the `gh` query runs in. When set (multi-workspace
    /// fan-out, #3928) `gh` auto-detects the repo from that root's git
    /// remote, so each registered workspace is polled against its own repo
    /// without a single machine-global `LOOM_REPO`. `None` keeps today's
    /// behavior (inherit the daemon's cwd).
    cwd: Option<PathBuf>,
    /// Whether the last [`WorkSource::list_ready_issues`] call read every
    /// listing whole (#11139); see [`WorkSource::listing_complete`].
    complete: bool,
}

impl GhWorkSource {
    /// Construct a source using `gh` from `PATH`, honoring `LOOM_REPO` for
    /// the `--repo` flag when set.
    #[must_use]
    pub fn new() -> Self {
        Self {
            gh_bin: PathBuf::from(crate::gh_invocation::gh_bin()),
            repo: std::env::var("LOOM_REPO").ok(),
            cwd: None,
            complete: true,
        }
    }

    /// Construct a source scoped to a specific workspace `root` (#3928): the
    /// `gh` query runs with `current_dir(root)` so it targets that repo's own
    /// remote. `LOOM_REPO`, when set, is still honored as a machine-global
    /// `--repo` override (preserving the single-workspace behavior
    /// byte-for-byte); in a genuine multi-repo deployment it is left unset so
    /// each root's cwd selects its repo.
    #[must_use]
    pub fn for_root(root: &Path) -> Self {
        Self {
            gh_bin: PathBuf::from(crate::gh_invocation::gh_bin()),
            repo: std::env::var("LOOM_REPO").ok(),
            cwd: Some(root.to_path_buf()),
            complete: true,
        }
    }

    /// Override the `gh` binary path (for tests / non-standard installs).
    #[must_use]
    pub fn with_gh_bin(mut self, bin: PathBuf) -> Self {
        self.gh_bin = bin;
        self
    }
}

impl Default for GhWorkSource {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkSource for GhWorkSource {
    fn list_ready_issues(&mut self) -> Result<Vec<WorkItem>> {
        // Curator intake reconcile (#10041): cadence-gated, fail-soft, REST-only;
        // gives every unlabeled issue `loom:triage` so Curator has one queue.
        // A label-transition write, so it runs on every tick, outside the gate.
        if let Some(root) = self.cwd.as_deref() {
            crate::intake_reconcile::maybe_run(&self.gh_bin, root);
        }
        self.list_ready_issues_uncached()
    }

    fn listing_complete(&self) -> bool {
        self.complete
    }
}

impl GhWorkSource {
    fn list_ready_issues_uncached(&mut self) -> Result<Vec<WorkItem>> {
        // ETag-cached REST listing (#4428), replacing the per-tick GraphQL
        // `gh issue list`. Every page of it (#11139): a repo with more than
        // 100 ready issues no longer starves its oldest ones. Page 1 failing
        // fails the listing; any later shortfall keeps the rows read and
        // marks this repo's queue incomplete.
        self.complete = true;
        let mut items = self.list_label("loom:issue", true)?;
        // No priority side listing (#11508, operator ruling): priority changes
        // order, never eligibility, so a `loom:important` /
        // `loom:very-important` issue is dispatched only once it is
        // `loom:issue`, like everything else. No starred-at or star
        // inheritance is resolved here either.
        // #10118: marker-bearing fixes still in triage / curated. The lane drops
        // them again unless this repo's `main` is red (`main_red_fix::evaluate`).
        // Only a trusted filer's marker counts (#9548); the policy is resolved
        // at most once per tick, and only if a marker-bearing row needs it.
        let mut policy: Option<crate::comment_trust::TrustPolicy> = None;
        let root = self.cwd.clone().unwrap_or_else(|| PathBuf::from("."));
        // First page only (#11139): these listings are large (this repo has
        // ~300 `loom:triage`) and churn on every filing, so walking them would
        // cost several requests a tick for rows the lane drops unless `main`
        // is red; a fresh fix filing sorts first (newest first).
        for label in super::main_red_fix::UNPROMOTED_LABELS {
            let rows = self.list_side_label(label, false);
            items = super::main_red_fix::merge_red_fix_candidates(items, rows, |author| {
                policy
                    .get_or_insert_with(|| crate::comment_trust::TrustPolicy::for_root(&root))
                    .trusts(author)
            });
        }
        Ok(items)
    }
}

impl GhWorkSource {
    /// A listing other than `loom:issue` (the unpromoted red-main fixes, #10118). Its failure
    /// never costs the `loom:issue` rows: log, feed the rate-limit breaker,
    /// and carry on without it, but the repo's queue is then incomplete
    /// (#11139). `all_pages` as [`Self::list_label`].
    fn list_side_label(&mut self, label: &str, all_pages: bool) -> Vec<WorkItem> {
        self.list_label(label, all_pages).unwrap_or_else(|e| {
            log::warn!("work_finder: listing {label} issues failed ({e}); skipping that listing");
            crate::rate_limit_breaker::global_observe_failure(&e.to_string(), "work_finder");
            self.complete = false;
            Vec::new()
        })
    }

    /// The ETag-cached REST listing of open issues carrying `label` (#4428):
    /// a page where nothing changed costs zero rate limit (304). REST issue
    /// listings include PRs, so `pull_request`-marked rows are dropped.
    ///
    /// `all_pages` (#11139) walks every page; a single-page listing still
    /// makes one request, its page 1 the same cache entry as before. A walk
    /// that fell short after page 1 (a page failed, the page cap, a mid-walk
    /// change) returns what it read and clears [`Self::complete`]; only page
    /// 1 failing is an error. Without `all_pages`, page 1 alone.
    fn list_label(&mut self, label: &str, all_pages: bool) -> Result<Vec<WorkItem>> {
        // #12310: the work finder's listings are discovery.
        let _discovery = crate::gh_invocation::purpose::discovery();
        let (gh, cwd, repo) = (&self.gh_bin, self.cwd.as_deref(), self.repo.as_deref());
        let listing = if all_pages {
            crate::forge_listing::list_issues_cached_paged_as(
                "work_finder",
                gh,
                cwd,
                repo,
                label,
                "open",
            )?
        } else {
            crate::forge_listing::PagedListing {
                rows: crate::forge_listing::list_issues_cached_as(
                    "work_finder",
                    gh,
                    cwd,
                    repo,
                    label,
                    "open",
                )?,
                incomplete: None,
            }
        };
        if let Some(e) = &listing.incomplete {
            log::warn!(
                "work_finder: the {label} listing is incomplete ({e:#}); using the {} rows read \
                 and marking this repo's queue incomplete",
                listing.rows.len()
            );
            crate::rate_limit_breaker::global_observe_failure(&format!("{e:#}"), "work_finder");
            self.complete = false;
        }
        Ok(listing
            .rows
            .into_iter()
            .filter(|r| !r.is_pull_request)
            // The REST listing already returns `body` (#4827) — carrying it
            // onto the item costs no extra request and lets the re-check
            // interval marker be read without a per-issue `gh issue view`.
            .map(|r| {
                WorkItem::with_created_at(r.number, r.labels, r.created_at)
                    .with_body(r.body)
                    .with_updated_at(r.updated_at)
                    .with_open_sub_issues(r.open_sub_issues)
                    .with_author(r.author.as_deref().map(|login| {
                        crate::comment_trust::Author::new(
                            Some(login),
                            r.author_association.as_deref(),
                        )
                    }))
            })
            .collect())
    }
}

/// A concrete [`WorkDispatcher`] backed by the daemon [`SweepRegistry`].
///
/// Since #17567 the step engine ([`crate::step_dispatch`]) dispatches every
/// item itself; the registry's step spawn takes the claim lock and flips the
/// claim label. What this adapter still answers is the red-main-fix lane's
/// view of one workspace ([`super::main_red_fix::evaluate`]): `in_flight()`
/// reads the registry's `Running` entries.
pub struct RegistryDispatcher {
    registry: Arc<Mutex<SweepRegistry>>,
}

impl RegistryDispatcher {
    /// Construct a dispatcher over the shared registry.
    #[must_use]
    pub fn new(registry: Arc<Mutex<SweepRegistry>>) -> Self {
        Self { registry }
    }

    /// Run `f` under the registry lock. A poisoned mutex is logged once, here,
    /// and yields `T::default()` (empty set/map, `0`, `false`) so the lane
    /// treats an unreadable registry as "nothing to report".
    fn with_registry<T: Default>(&self, f: impl FnOnce(&mut SweepRegistry) -> T) -> T {
        match self.registry.lock() {
            Ok(mut reg) => f(&mut reg),
            Err(poisoned) => {
                log::error!("work_finder: sweep registry mutex poisoned ({poisoned:?})");
                T::default()
            }
        }
    }
}

impl WorkDispatcher for RegistryDispatcher {
    fn in_flight(&self) -> HashSet<u32> {
        self.with_registry(|reg| {
            // Reap-on-read (Issue #3893): reconcile liveness before reporting
            // so a sweep whose child has exited is not still "in flight".
            reg.reap_liveness();
            let mut set = HashSet::new();
            for info in reg.list(Some(&SweepState::Running)) {
                // A step holds its item's slot like a sweep (#11898).
                if let Some(n) = info.kind.item_number() {
                    set.insert(n);
                }
            }
            set
        })
    }

    /// The red-main-fix lane's CI fallback (#9244) for this workspace's repo.
    fn main_red_via_ci(&self) -> bool {
        let root = match self.registry.lock() {
            Ok(reg) => reg.config().workspace_root.clone(),
            Err(_) => return false,
        };
        super::main_red_fix::ci_main_red(&root)
    }

    /// The red-main-fix escalation (#10118) for this workspace's repo; a fix
    /// this registry is already running is not waiting.
    fn escalate_red_fix(&mut self, red: bool, waiting: &[u32]) {
        let root = match self.registry.lock() {
            Ok(reg) => reg.config().workspace_root.clone(),
            Err(_) => return,
        };
        let in_flight = self.in_flight();
        let waiting: Vec<u32> = waiting
            .iter()
            .copied()
            .filter(|n| !in_flight.contains(n))
            .collect();
        super::main_red_fix::escalate_global(&root, red, &waiting);
    }

    /// The red-main auto-filed fix issue (#11766) for this workspace's repo.
    fn autofile_red_main(&mut self, lane: super::RedMainLane) {
        let target = match self.registry.lock() {
            Ok(reg) => reg
                .open_pr_listing_target()
                .map(|(gh, root, nwo)| (root, (gh, nwo))),
            Err(_) => return,
        };
        let Some((root, target)) = target else {
            return;
        };
        let open_prs = |issues: &[u32]| {
            super::open_pr_prefilter::blocked_in(&self.registry, issues)
                .into_keys()
                .collect()
        };
        super::main_red_autofile::tick(&root, lane, Some(target), &open_prs);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "forge_tests.rs"]
mod tests;
