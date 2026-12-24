//! The role runner under step dispatch (#11909): Champion runs its non-item
//! queues only, and the item roles do not run on intervals.
//!
//! The work finder draws every item at every stage and spawns the step its
//! state calls for (`step_dispatch`, design #11894): a Curator, a Champion
//! promotion or merge, a Judge, a Doctor, a Builder. The role runner must
//! not act on the same items, or the two would double-act. So:
//!
//! - **Champion** is dispatched as `/loom:champion --non-item`
//!   (`champion-targeted.md`): proposals, epics, Doctor-cap parked PRs,
//!   rollout checks and the batch-wide census, which have no item to draw.
//!   `autonomous.roleRunner.championMode` (#11859) is retired and has no
//!   modes left (#11911): the key is still parsed, and any value but
//!   `"non-item"` is ignored with a warning, once per value.
//! - **Curator, Judge and Doctor** ([`STEP_ROLES`]) never tick on an
//!   interval or on the idle edge: the daemon spawns no interval loop for
//!   them (`daemon_service`), so naming one in `autonomous.roleRunner.roles`
//!   has no effect, and naming one in `onIdle` is ignored with a warning,
//!   once per name.
//!
//! Guide, Auditor, Hermit and Architect keep the interval: they have no item
//! to draw.

use std::collections::BTreeSet;
use std::sync::{Mutex, OnceLock};

use super::{resolve_roles, RoleRunnerConfig, RoleSpec};

/// The one role `championMode` applied to.
pub const CHAMPION_ROLE: &str = "champion";

/// The retired config key, under `autonomous.roleRunner`.
pub const CHAMPION_MODE_KEY: &str = "championMode";

/// The argument `/loom:champion` reads as "non-item queues only"
/// (`champion.md` → "Argument Handling").
pub const NON_ITEM_ARG: &str = "--non-item";

/// The roles whose item work the step engine runs, and which therefore never
/// tick on the role runner.
pub const STEP_ROLES: [&str; 3] = ["curator", "judge", "doctor"];

/// The one `championMode` spelling that still matches what the role runner
/// does. Case and surrounding whitespace are ignored.
pub const NON_ITEM_MODE: &str = "non-item";

/// The configured `championMode` when it names a behaviour that no longer
/// exists: anything but [`NON_ITEM_MODE`], rendered as its JSON text. `None`
/// when the key is absent or says `"non-item"`.
///
/// The key is still parsed, never rejected, so a host whose config sets it
/// keeps starting (#11911).
#[must_use]
pub fn retired_champion_mode(block: &serde_json::Value) -> Option<String> {
    let raw = block.get(CHAMPION_MODE_KEY)?;
    let is_non_item = raw
        .as_str()
        .is_some_and(|mode| mode.trim().eq_ignore_ascii_case(NON_ITEM_MODE));
    (!is_non_item).then(|| raw.to_string())
}

/// Warn, once per distinct value, that an `autonomous.roleRunner` block sets
/// `championMode` to something other than `"non-item"`. The value is ignored:
/// Champion runs non-item only.
pub fn warn_retired_champion_mode(block: &serde_json::Value) {
    let Some(value) = retired_champion_mode(block) else {
        return;
    };
    let first = warned()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((CHAMPION_MODE_KEY.to_string(), value.clone()));
    if first {
        log::warn!(
            "role_runner: autonomous.roleRunner.{CHAMPION_MODE_KEY} = {value} is retired and \
             ignored: Champion runs its non-item queues only (#11909, #11911)"
        );
    }
}

/// The argument to append to `role`'s slash command, if any: Champion's
/// `--non-item`.
#[must_use]
pub fn prompt_arg(role: &str) -> Option<&'static str> {
    (role == CHAMPION_ROLE).then_some(NON_ITEM_ARG)
}

/// Whether `role` is one of [`STEP_ROLES`].
#[must_use]
pub fn is_step_role(role: &str) -> bool {
    STEP_ROLES.contains(&role)
}

fn warned() -> &'static Mutex<BTreeSet<(String, String)>> {
    static WARNED: OnceLock<Mutex<BTreeSet<(String, String)>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// The roles `config` runs as interval loops: [`resolve_roles`] without the
/// [`STEP_ROLES`], which run as work-finder steps. What status and health
/// report as ticking (#12049).
#[must_use]
pub fn resolve_interval_roles(config: &RoleRunnerConfig) -> Vec<RoleSpec> {
    without_step_roles(resolve_roles(config), None)
}

/// `specs` without the [`STEP_ROLES`]. `key` names the config list they came
/// from (`roles`, `onIdle`), or is `None` for the built-in default, which
/// needs no warning; a configured step role is warned about once per name.
#[must_use]
pub fn without_step_roles(specs: Vec<RoleSpec>, key: Option<&str>) -> Vec<RoleSpec> {
    specs
        .into_iter()
        .filter(|s| {
            if !is_step_role(s.name) {
                return true;
            }
            if let Some(key) = key {
                let first = warned()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert((key.to_string(), s.name.to_string()));
                if first {
                    log::warn!(
                        "role_runner: autonomous.roleRunner.{key} names {:?}, which the work \
                         finder now runs as steps; ignored (#11909)",
                        s.name
                    );
                }
            }
            false
        })
        .collect()
}
