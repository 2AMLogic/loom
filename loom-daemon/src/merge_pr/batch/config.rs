//! The per-repository `champion.mergeBatch` contract and the route it may take
//! (#17954, ADR-0029 §3).
//!
//! Batching is **off by default**. An unknown key or an invalid value is an
//! error, and an error means batching does not run: nothing is clamped or
//! defaulted around a typo. `LOOM_MERGE_BATCH` can only turn batching off.
//!
//! [`route`] is the second half of §3: with batching on, which of the two
//! existing merge paths a batch may use here, or why neither. A refusal builds
//! no batch, names its reason, and leaves ordinary per-PR merging alone.

use serde_json::Value;

use super::Bounds;
use crate::config_resolver::get_path;
use crate::forge_merge_queue::mode::MergeMode;

/// Dotted config key of the settings object.
pub const KEY: &str = "champion.mergeBatch";

/// Disable-only override: `0`/`false`/`no`/`off` turn batching off, and
/// `1`/`true`/`yes`/`on` change nothing (they do **not** turn it on).
pub const ENV: &str = "LOOM_MERGE_BATCH";

/// The resolved settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// The repository said something about batching (the key or the override
    /// is present). With nothing said, batching is off and nothing is read.
    pub configured: bool,
    pub bounds: Bounds,
    /// Abort an unlanded batch after this long.
    pub max_age_hours: u32,
    /// Pause batching after this many aborts in a row.
    pub max_consecutive_aborts: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            configured: false,
            bounds: Bounds::default(),
            max_age_hours: 12,
            max_consecutive_aborts: 3,
        }
    }
}

/// What the override says. `Err` is a value that is neither off nor on.
fn env_disables(env: Option<&str>) -> Result<Option<bool>, String> {
    let Some(raw) = env.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => Ok(Some(true)),
        "1" | "true" | "yes" | "on" => Ok(Some(false)),
        _ => Err(format!(
            "invalid ${ENV} value {raw:?}: it can only turn batching off (`0`, `false`, `no`, \
             `off`)"
        )),
    }
}

fn count(key: &str, value: &Value) -> Result<u64, String> {
    value
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("`{KEY}.{key}` must be a positive integer, not {value}"))
}

fn narrow<T: TryFrom<u64>>(key: &str, n: u64) -> Result<T, String> {
    T::try_from(n).map_err(|_| format!("`{KEY}.{key}` is out of range: {n}"))
}

/// The pure resolution: `env` is the raw [`ENV`] value, `config` the merged
/// effective config tree.
///
/// # Errors
///
/// A settings value that is not an object, an unknown key, a value of the
/// wrong type or out of range, bounds [`Bounds::validate`] refuses, or an
/// override that is neither off nor on. Batching does not run on an error.
pub fn resolve_from(env: Option<&str>, config: &Value) -> Result<Settings, String> {
    let disabled = env_disables(env)?;
    let mut settings = Settings {
        configured: disabled.is_some(),
        ..Settings::default()
    };
    match get_path(config, KEY) {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            settings.configured = true;
            for (key, value) in map {
                match key.as_str() {
                    "enabled" => {
                        settings.enabled = value.as_bool().ok_or_else(|| {
                            format!("`{KEY}.enabled` must be true or false, not {value}")
                        })?;
                    }
                    "minMembers" => settings.bounds.min_members = narrow(key, count(key, value)?)?,
                    "maxMembers" => settings.bounds.max_members = narrow(key, count(key, value)?)?,
                    "maxDiffLines" => settings.bounds.max_diff_lines = count(key, value)?,
                    "maxAgeHours" => settings.max_age_hours = narrow(key, count(key, value)?)?,
                    "maxConsecutiveAborts" => {
                        settings.max_consecutive_aborts = narrow(key, count(key, value)?)?;
                    }
                    other => return Err(format!("unknown key `{KEY}.{other}`")),
                }
            }
        }
        Some(other) => return Err(format!("`{KEY}` must be an object, not {other}")),
    }
    settings.bounds.validate()?;
    if disabled == Some(true) {
        settings.enabled = false;
    }
    Ok(settings)
}

/// [`resolve_from`] for the workspace at `root`: env > config > default.
///
/// # Errors
///
/// See [`resolve_from`].
pub fn resolve(root: &std::path::Path) -> Result<Settings, String> {
    let env = std::env::var(ENV).ok();
    resolve_from(env.as_deref(), &crate::config_resolver::resolve_effective_config(root))
}

/// The merge path a batch uses. Both are the existing paths: neither adds a
/// merge call or a bypass actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Direct,
    Queue,
}

impl Route {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Direct => "direct",
            Route::Queue => "queue",
        }
    }
}

/// What the default branch's rules say, from one fresh read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// The merge method of every active `merge_queue` rule on the default
    /// branch (`MERGE`, `SQUASH`, `REBASE`); `None` inside is a rule that names
    /// no method. Empty: the branch has no merge queue.
    pub queue_methods: Vec<Option<String>>,
    /// The repository allows merge commits.
    pub merge_commits_allowed: bool,
    /// The method an ordinary direct merge would use here (`merge`, `squash`
    /// or `rebase`).
    pub direct_method: String,
    /// `loom/merge-authorization` is a required check bound to the writer App.
    /// `None`: not read.
    pub authorization_bound: Option<bool>,
}

/// Everything [`route`] decides from. Each unreadable input is its own `Err`
/// or `None`: none of them is permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteFacts<'a> {
    /// The forge kind, as the workspace names it (`github`, `gitea`, ...).
    pub forge: &'a str,
    /// The resolved `champion.mergeMode`.
    pub mode: Result<MergeMode, String>,
    pub rules: Result<Rules, String>,
    /// The fleet version floor (`loom_min_version`); `None` when none is set
    /// or known.
    pub floor: Option<&'a str>,
    /// The version of the daemon deciding.
    pub own_version: &'a str,
    /// The oldest daemon that refuses to merge a candidate or a reserved
    /// member as an ordinary PR. The verb passes
    /// [`crate::install_compat::REQUIRES_DAEMON`], which was raised for it
    /// (#17954) and which `install-compat check` holds against the published
    /// releases, so it cannot quietly name a release that lacks the support.
    pub first_batch_aware: &'a str,
}

/// `X.Y.Z`, with an optional leading `v`. Anything else is not a version.
fn version(raw: &str) -> Option<(u64, u64, u64)> {
    let mut parts = raw.trim().trim_start_matches('v').split('.');
    let mut next = || parts.next()?.parse::<u64>().ok();
    let parsed = (next()?, next()?, next()?);
    parts.next().is_none().then_some(parsed)
}

/// An older daemon would treat the candidate as an ordinary PR and ignore
/// member holds. The floor must therefore be at least the first daemon with
/// batch support, and must not admit a daemon older than the one deciding.
fn check_floor(floor: Option<&str>, first: &str, own_version: &str) -> Result<(), String> {
    let Some(raw) = floor.map(str::trim).filter(|f| !f.is_empty()) else {
        return Err("no fleet version floor (`loom_min_version`) is set".to_string());
    };
    let unreadable = |what: &str, raw: &str| format!("{what} `{raw}` is not an `X.Y.Z` version");
    let at = version(raw).ok_or_else(|| unreadable("the fleet version floor", raw))?;
    let own =
        version(own_version).ok_or_else(|| unreadable("this daemon's version", own_version))?;
    let first_at =
        version(first).ok_or_else(|| unreadable("the first batch-aware version", first))?;
    if at < first_at || at < own {
        return Err(format!(
            "the fleet version floor `{raw}` is too low: it must be at least {first}, the first \
             daemon that knows merge batches, and at least this daemon's {own_version}, or an \
             older daemon would merge the candidate or a reserved member as an ordinary PR"
        ));
    }
    Ok(())
}

/// The §3 route matrix for a repository with batching on.
///
/// # Errors
///
/// Why batching is refused here. Ordinary merging is not affected.
pub fn route(facts: &RouteFacts<'_>) -> Result<Route, String> {
    if !facts.forge.eq_ignore_ascii_case("github") {
        return Err(format!("the forge `{}` is not supported", facts.forge));
    }
    let mode = facts
        .mode
        .clone()
        .map_err(|e| format!("`champion.mergeMode` could not be resolved: {e}"))?;
    check_floor(facts.floor, facts.first_batch_aware, facts.own_version)?;
    let rules = facts
        .rules
        .as_ref()
        .map_err(|e| format!("the default branch's rules could not be read: {e}"))?;
    let queued = !rules.queue_methods.is_empty();
    match mode {
        MergeMode::Direct if queued => Err(
            "`champion.mergeMode` is `direct` but the default branch has a `merge_queue` rule: \
             a direct merge would need a bypass"
                .to_string(),
        ),
        MergeMode::Direct if !rules.merge_commits_allowed => {
            Err("the repository does not allow merge commits".to_string())
        }
        MergeMode::Direct if rules.direct_method != "merge" => Err(format!(
            "a direct merge here would use `{}`, and a batch lands only as a merge commit",
            rules.direct_method
        )),
        MergeMode::Direct => Ok(Route::Direct),
        MergeMode::Queue if !queued => Err(
            "`champion.mergeMode` is `queue` but the default branch has no `merge_queue` rule"
                .to_string(),
        ),
        MergeMode::Queue => {
            if let Some(other) = rules
                .queue_methods
                .iter()
                .find(|m| m.as_deref() != Some("MERGE"))
            {
                return Err(format!(
                    "the `merge_queue` rule's merge method is `{}`, not `MERGE`",
                    other.as_deref().unwrap_or("unset")
                ));
            }
            match rules.authorization_bound {
                Some(true) => Ok(Route::Queue),
                Some(false) => Err(
                    "`loom/merge-authorization` is not a required check bound to the writer App"
                        .to_string(),
                ),
                None => Err("the `loom/merge-authorization` binding could not be read".to_string()),
            }
        }
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
