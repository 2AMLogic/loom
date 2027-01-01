//! Inputs for the two issue steps sharing Champion's promotion lane (#18137).
//! A state change can end a captain hold. Only a complete resolution or
//! an actual return to promotion can end a future ladder rung.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::{ForgeRepo, Item, RestIssue, Step};
use crate::fleet_store::{self, roster::Roster};
use crate::stale_blocked::{batch::RefState, resolved};
use crate::step_dispatch::input_fingerprint::{labels_field, revision, InputFingerprint};
use crate::step_dispatch::reeval_ladder::{self, HoldObservation};
use crate::step_role::StepRole;

/// Gitea reports a merge flag on the embedded PR and may use a zero
/// timestamp for an unmerged PR. A non-null timestamp alone cannot decide.
pub(super) fn gitea_state(row: &serde_json::Value) -> Option<RefState> {
    let pr = row.get("pull_request").filter(|v| !v.is_null());
    let state = match (row.get("state")?.as_str()?, pr) {
        ("open" | "opened", _) => "OPEN",
        ("closed", None) => "CLOSED",
        ("closed", Some(p)) if crate::forge_gitea_view::merged(p) => "MERGED",
        ("closed", Some(p)) if p.is_object() => "CLOSED_UNMERGED",
        _ => return None,
    };
    Some(RefState {
        state: state.into(),
        is_pr: pr.is_some(),
        closed_at: row
            .get("closed_at")
            .and_then(|v| v.as_str())
            .map(String::from),
        ..Default::default()
    })
}

/// Read only the fleet store's validated roster, never a repository
/// named solely by an issue body. Missing or invalid means local only.
fn cached_roster(root: &Path) -> Option<Roster> {
    let location = fleet_store::require_location(root).ok()?;
    let cache = fleet_store::default_cache_dir(&location).ok()?;
    let snapshot = fleet_store::fetch::read_cache(&cache, &location).ok()??;
    fleet_store::roster::from_snapshot(&snapshot, &dirs::home_dir()?).ok()?
}

fn fleet_repos(repo: &ForgeRepo, roster: &Roster) -> HashSet<String> {
    roster
        .records
        .iter()
        .filter(|r| r.fleet && !r.firewall)
        .filter_map(|r| repo.remote_slug(r.remote.as_deref()?))
        .map(|slug| slug.to_ascii_lowercase())
        .collect()
}

pub(super) fn gather(items: &mut [Item], rows: &[RestIssue], repo: &ForgeRepo, gh: &Path) -> u64 {
    let mut fleet = None;
    let mut reads = 0;
    fill(items, rows, &repo.slug, |slug, number| {
        if !slug.eq_ignore_ascii_case(&repo.slug) {
            let allowed = fleet.get_or_insert_with(|| {
                cached_roster(&repo.root)
                    .map(|r| fleet_repos(repo, &r))
                    .unwrap_or_default()
            });
            if !allowed.contains(slug) {
                return None;
            }
        }
        if crate::gh_invocation::read_deadline::passed() {
            return None;
        }
        reads += 1;
        repo.blocker_state(gh, slug, number)
    });
    reads
}

/// The listing covers local open rows. Absence is never evidence of
/// closure. Share positive, negative and failed reads within this gather.
pub(super) fn fill(
    items: &mut [Item],
    rows: &[RestIssue],
    slug: &str,
    mut read: impl FnMut(&str, u64) -> Option<RefState>,
) {
    let local = slug.to_ascii_lowercase();
    let rows: HashMap<_, _> = rows.iter().map(|r| (u64::from(r.number), r)).collect();
    let mut states = HashMap::new();
    for item in items {
        let Some(step @ (Step::ChampionReevaluate | Step::ChampionPromote)) = item.step() else {
            continue;
        };
        let Some(row) = item.issue.and_then(|n| rows.get(&u64::from(n))) else {
            continue;
        };
        let body = row.body.as_deref().unwrap_or_default();
        let refs: BTreeSet<_> = crate::park_record::blockers(body)
            .into_iter()
            .map(|b| (b.repo.unwrap_or_else(|| local.clone()).to_ascii_lowercase(), b.number))
            .collect();
        let evidence = refs
            .iter()
            .map(|(repo, n)| {
                let state = states
                    .entry((repo.clone(), *n))
                    .or_insert_with(|| {
                        if repo == &local
                            && rows
                                .get(n)
                                .is_some_and(|r| r.state.eq_ignore_ascii_case("open"))
                        {
                            return Some(RefState {
                                state: "OPEN".into(),
                                ..Default::default()
                            });
                        }
                        read(repo, *n)
                    })
                    .as_ref()?;
                match state.state.as_str() {
                    "OPEN" | "CLOSED_UNMERGED" | "CLOSED" | "MERGED" => {
                        Some((repo, n, state.state.clone(), state.closed_at.clone()))
                    }
                    _ => None,
                }
            })
            .collect::<Option<Vec<_>>>();
        let blockers = evidence.as_ref().and_then(revision);
        // Curator can remove the blocked label while leaving the park
        // record and rung in place (#13331). This is a different release
        // from Champion observing the last blocker close.
        let release = match step {
            Step::ChampionPromote
                if !refs.is_empty()
                    || reeval_ladder::parse(body)
                        .iter()
                        .any(|r| r.step == StepRole::ChampionPromote) =>
            {
                revision(&("unparked", &refs))
            }
            Step::ChampionReevaluate
                if evidence.as_ref().is_some_and(|states| {
                    !states.is_empty() && states.iter().all(|(_, _, state, _)| resolved(state))
                }) =>
            {
                blockers
            }
            _ => None,
        };
        item.hold_observation = release.map(HoldObservation::issue);
        item.inputs = Some(InputFingerprint {
            labels: Some(labels_field(row.labels.iter().map(String::as_str))),
            blockers,
            hold_observation: item.hold_observation,
            ..Default::default()
        });
    }
}
