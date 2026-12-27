//! The writer slug a job may be told is its own (#17921).
//!
//! The merged config cannot say which App a slug belongs to: tiers merge key
//! by key, so a higher tier that replaces `appId` and leaves the optional
//! `slug` out keeps the replaced App's slug beside the new id.

use std::path::Path;

use serde_json::Value;

use super::{identity_from_value, resolve, Identity, Roster};
use crate::config_resolver::{get_path, soft_read_json_object, tier_paths_by_precedence};

/// [`resolve`], keeping a writer's slug only where one config tier names it
/// together with that writer's App id. Every other writer slug is dropped, so
/// the login reads as unknown rather than as another App's.
#[must_use]
pub(crate) fn resolve_paired(root: &Path) -> Roster {
    let declared: Vec<Identity> = tier_paths_by_precedence(root)
        .iter()
        .flat_map(|path| declared_writers(&soft_read_json_object(path)))
        .collect();
    let mut roster = resolve(root);
    for writer in roster.writer.iter_mut().chain(roster.writers.iter_mut()) {
        let paired = declared
            .iter()
            .any(|d| d.app_id == writer.app_id && d.slug == writer.slug);
        if !paired {
            writer.slug = None;
        }
    }
    roster
}

/// The writer entries ONE tier spells out, before any merging.
fn declared_writers(tier: &Value) -> Vec<Identity> {
    let single = ["forge.githubApp", "forge.identities.writer"]
        .iter()
        .filter_map(|key| get_path(tier, key));
    let per_owner = get_path(tier, "forge.identities.writers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    single
        .chain(per_owner)
        .filter_map(identity_from_value)
        .collect()
}
