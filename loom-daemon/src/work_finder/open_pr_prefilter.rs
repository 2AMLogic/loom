//! The work finder's batched open-PR listing read (Issue #8865).
//!
//! One read of a workspace's open-PR listing ([`answer_in`]) answers, for
//! every issue named, whether it has a verified open linked PR — the same
//! verdict the #4123 open-PR guard inside the registry's dispatch reaches,
//! from one listing instead of one probe per issue. The listing is the
//! ETag-cached walk of [`crate::worktree_ops::linked_pr_listing`]; a page
//! where nothing moved costs no rate limit.
//!
//! # Who asks
//!
//! The red-main autofiler ([`super::main_red_autofile`], #11766), through
//! [`RegistryDispatcher::autofile_red_main`](super::RegistryDispatcher::autofile_red_main):
//! an issue that already has an open linked PR is not filed a second fix, the
//! PR is reused. It takes the verified-open part ([`blocked_in`]).
//!
//! Until #17567 the old `loom:issue` scheduling tick also ran this as a
//! pre-filter on its dispatch pass; that pass, and the pre-filter with it,
//! was removed in #17747. The step engine ([`crate::step_dispatch`]) has its
//! own open-PR handling: an issue joined by an open PR is one item with it,
//! never a Builder step of its own.
//!
//! # What it cannot do
//!
//! - **Admit.** "Not in the answer" is never a permit: an issue the listing
//!   gave no verdict keeps no record of that, and every guard that reads a
//!   PR still checks for itself.
//! - **Remove on a guess.** Only a verified `Open` verdict from a listing
//!   that was read says an issue has an open PR. Guards switched off, no
//!   resolvable repo, a poisoned lock: nothing was asked
//!   ([`OpenPrAnswer::NotAsked`]). A listing that could not be read is
//!   [`OpenPrAnswer::Unreadable`]: no candidate is verified.
//! - **Outlive the tick.** The answer is held for one tick. A PR that closes
//!   unmerged frees its issue on the next read that shows it. (The listing
//!   under it may be up to
//!   [`LISTING_REUSE_FOR`](crate::worktree_ops::linked_pr_listing::LISTING_REUSE_FOR)
//!   old when the read failed, #12025.)
//!
//! # The #6788 memo
//!
//! The guard's verified-open-PR memo is kept fed here: `Open(pr)` records or
//! refreshes the entry, a verified "no open PR" removes it, and an unreadable
//! or reused (#12025) listing changes nothing. Removal is what frees an issue
//! on the tick its PR is gone, rather than up to 900 s later.
//!
//! # Cost
//!
//! One listing read per ask, however many issues are named. The autofiler
//! asks only on a red `main`, once per tick per repo.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::sweep_registry::SweepRegistry;
use crate::worktree_ops::gh::OpenPrProbe;

/// The conditional-read caller name of the listing read.
const CALLER: &str = "work_finder.open_pr_prefilter";

/// What a workspace's open-PR listing answered about the issues it was
/// asked about (#12025).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenPrAnswer {
    /// No listing was consulted (guards off, no resolvable repo): the map is
    /// empty, and nothing is verified.
    NotAsked(HashMap<u32, u32>),
    /// A listing answered: `blocked` maps the asked issues with a verified
    /// open linked PR to it, `none_open` holds those verified to have none.
    /// An asked issue in neither has no verdict.
    Listed {
        blocked: HashMap<u32, u32>,
        none_open: HashSet<u32>,
    },
    /// The listing could not be read: no issue is verified.
    Unreadable,
}

impl OpenPrAnswer {
    /// The verified-open issues, each mapped to its PR.
    #[must_use]
    pub fn into_blocked(self) -> HashMap<u32, u32> {
        match self {
            Self::NotAsked(blocked) | Self::Listed { blocked, .. } => blocked,
            Self::Unreadable => HashMap::new(),
        }
    }
}

/// The verified-open part of [`answer_in`]: each asked issue that has a
/// verified open linked PR, mapped to it. Empty whenever that cannot be
/// verified.
#[must_use]
pub fn blocked_in(registry: &Arc<Mutex<SweepRegistry>>, candidates: &[u32]) -> HashMap<u32, u32> {
    answer_in(registry, candidates).into_blocked()
}

/// The verdict for each of `candidates` from one read of the workspace's
/// open-PR listing, or from the last good read of the past few minutes when
/// this one fails (#12025). [`OpenPrAnswer::Unreadable`] when neither is
/// there; [`OpenPrAnswer::NotAsked`] when the guards are off or the repo
/// cannot be resolved, as the registry's own open-PR guard would not probe
/// either.
///
/// The registry lock is taken twice, briefly, and never across the listing
/// read: once to copy the three inputs of the read
/// (`SweepRegistry::open_pr_listing_target`), and once after a fresh read to
/// fold the verified verdicts into the #6788 memo
/// (`SweepRegistry::fold_listing_verdicts`). Resolving the repo in the first
/// can itself call `gh` (see that method); the listing read cannot stall a
/// status IPC call the way the in-`dispatch()` guard chain can (#9573).
#[must_use]
pub fn answer_in(registry: &Arc<Mutex<SweepRegistry>>, candidates: &[u32]) -> OpenPrAnswer {
    if candidates.is_empty() {
        return OpenPrAnswer::NotAsked(HashMap::new());
    }
    let target = match registry.lock() {
        Ok(reg) => reg.open_pr_listing_target(),
        Err(poisoned) => {
            log::error!("work_finder: sweep registry mutex poisoned ({poisoned:?})");
            None
        }
    };
    let Some((gh, root, owner_repo)) = target else {
        return OpenPrAnswer::NotAsked(HashMap::new());
    };
    let timeout = Some(crate::sweep_registry::reaper::reap_gh_timeout());
    let asked = (owner_repo.as_str(), candidates);
    let read_started = chrono::Utc::now();
    let listed =
        crate::worktree_ops::linked_pr_listing::probe_many(CALLER, &gh, &root, asked, timeout);
    let Some(listed) = listed else {
        log::debug!(
            "work_finder: open-PR listing read for {owner_repo} has no listing this tick and \
             none recent; none of its {} issue(s) is verified, and the open-PR memo is left as \
             it was (#8865, #12025)",
            candidates.len()
        );
        return OpenPrAnswer::Unreadable;
    };
    let verdicts = listed.verdicts;
    if let Some(age) = listed.reused {
        log::debug!(
            "work_finder: open-PR listing read for {owner_repo}: listing read failed; using the \
             last good listing, {}s old (#12025)",
            age.as_secs()
        );
    } else {
        // Keep the #6788 memo fed: these candidates no longer reach the 2.6
        // probe that used to write it. A second short lock, after the read,
        // no forge call inside it. Never from a reused listing: its verdicts
        // are not as of `read_started`.
        match registry.lock() {
            Ok(reg) => reg.fold_listing_verdicts(read_started, &verdicts),
            Err(poisoned) => {
                log::error!("work_finder: sweep registry mutex poisoned ({poisoned:?})");
            }
        }
    }
    let mut blocked = HashMap::new();
    let mut none_open = HashSet::new();
    for (issue, verdict) in &verdicts {
        match verdict {
            OpenPrProbe::Open(pr) => {
                blocked.insert(*issue, *pr);
            }
            OpenPrProbe::NoneOpen => {
                none_open.insert(*issue);
            }
            OpenPrProbe::ProbeFailed => {}
        }
    }
    log::debug!(
        "work_finder: open-PR listing read for {owner_repo}: {} of {} issue(s) have an open \
         linked PR, from one listing read (#8865)",
        blocked.len(),
        candidates.len()
    );
    OpenPrAnswer::Listed { blocked, none_open }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "open_pr_prefilter_forge_tests.rs"]
mod forge_tests;
