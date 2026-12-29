//! The bounded stand-in of a recently verified listing for the write-scope
//! probe (#18042; see the parent module's docs).

use std::path::Path;

use super::shared::publication_lock;
use super::{enabled, label, load, lookup_with_freshness, state, Answer, Credential, Snapshot};

/// How old a verified listing may be and still stand in for one that a
/// transient failure kept from being read.
pub(crate) const SNAPSHOT_RECENT_MAX_SECS: i64 = 600;

/// What [`lookup_or_recent`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scoped {
    pub(crate) answer: Answer,
    /// From an old listing: the caller must not cache it.
    pub(crate) old: bool,
    /// The credential has listed as an installation, so a per-repo read
    /// cannot decide for it.
    pub(crate) installation: bool,
}

/// [`super::lookup`] for a write-permission decision: when the listing cannot
/// be had for a transient reason, a repo on one verified within
/// [`SNAPSHOT_RECENT_MAX_SECS`] still answers [`Answer::Listed`], marked
/// [`Scoped::old`].
///
/// Never for visibility: an old listing is no basis for "public".
pub(crate) fn lookup_or_recent(gh: &Path, cred: &Credential, owner_repo: &str) -> Scoped {
    let scoped = |answer, old, installation| Scoped {
        answer,
        old,
        installation,
    };
    if !enabled() {
        return scoped(Answer::Disabled, false, false);
    }
    let (answer, may_stand_in) = lookup_with_freshness(gh, cred, owner_repo, false);
    if answer != Answer::Unavailable {
        return scoped(answer, false, false);
    }
    let key = cred.key();
    let now = state::now();
    // `load` drops future-stamped listings, so the age is never negative.
    let snapshot = {
        let _publication = publication_lock(&key);
        load(&key, now)
    };
    let Some(snap) = snapshot.filter(Snapshot::known_installation) else {
        return scoped(answer, false, false);
    };
    if !may_stand_in
        || !snap.verified_installation()
        || snap.refused
        || now - snap.verified_at >= SNAPSHOT_RECENT_MAX_SECS
    {
        return scoped(answer, false, true);
    }
    let Some(entry) = snap.find(owner_repo) else {
        return scoped(answer, false, true);
    };
    let first = state::with(|s| s.recent_logged.insert(key.clone(), snap.verified_at))
        != Some(snap.verified_at);
    if first {
        log::warn!(
            "forge_repo_facts: installation snapshot for {} could not be read; write-scope is \
             answering listed repos (first: {owner_repo}) from the old listing verified {}s ago \
             (bound {SNAPSHOT_RECENT_MAX_SECS}s, #18042)",
            label(&key, cred),
            now - snap.verified_at
        );
    }
    scoped(Answer::Listed(Some(entry)), true, true)
}
