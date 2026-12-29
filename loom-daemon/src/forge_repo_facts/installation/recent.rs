//! The bounded stand-in of a recently verified listing for the write-scope
//! probe (#18042; see the parent module's docs).

use std::path::Path;

use super::{enabled, label, load, lookup_with_freshness, state, Answer, Credential, Kind};

/// How old a verified listing may be and still stand in for one that a
/// transient failure kept from being read.
pub(crate) const SNAPSHOT_RECENT_MAX_SECS: i64 = 600;

/// [`super::lookup`] for a write-permission decision: when the listing cannot
/// be had for a transient reason, a repo on one verified within
/// [`SNAPSHOT_RECENT_MAX_SECS`] still answers [`Answer::Listed`]. `true`
/// marks such an answer, which the caller must not cache.
///
/// Never for visibility: an old listing is no basis for "public".
pub(crate) fn lookup_or_recent(gh: &Path, cred: &Credential, owner_repo: &str) -> (Answer, bool) {
    if !enabled() {
        return (Answer::Disabled, false);
    }
    let (answer, may_stand_in) = lookup_with_freshness(gh, cred, owner_repo, false);
    if !may_stand_in || answer != Answer::Unavailable {
        return (answer, false);
    }
    let key = cred.key();
    let now = state::now();
    // `load` drops a future stamp, so the age is never negative.
    let Some(snap) = load(&key, now).filter(|s| {
        s.kind == Kind::Installation
            && !s.refused
            && s.verified_at > 0
            && now - s.verified_at < SNAPSHOT_RECENT_MAX_SECS
    }) else {
        return (answer, false);
    };
    let Some(entry) = snap.find(owner_repo) else {
        return (answer, false);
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
    (Answer::Listed(Some(entry)), true)
}
