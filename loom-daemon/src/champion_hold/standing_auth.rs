//! The effective `champion.standingAuthorizations`, and how a private-clone
//! seat learns it (#17695).
//!
//! A bare-metal session reads the same config tiers as the daemon that
//! dispatched it. A private-clone seat cannot: it mounts neither the machine
//! defaults file nor the host checkout with `.loom-local/fleet-repo.json`, so
//! its own tiers answer with the set the repository commits, or with nothing.
//! Either looks like a normal answer.
//!
//! So the host resolves the set and passes that one value on the job's own
//! exec ([`for_seat`], [`SEAT_ENV`]). In a seat it is the only source
//! ([`in_seat`]): a missing or unusable value is [`Seat::Unresolved`], never an
//! empty set and never the clone's tiers.

use std::path::Path;

use anyhow::{bail, Result};
use serde_json::Value;

use crate::config_resolver::{get_path, resolve_effective_config_checked};

/// The config key.
pub const KEY: &str = "champion.standingAuthorizations";

/// The variable the host sets on a private-clone job: the set as compact JSON.
/// The name avoids `KEY`, `SECRET` and `TOKEN`, which Codex's default shell
/// environment policy filters out.
pub const SEAT_ENV: &str = "LOOM_DISPATCHED_STANDING_AUTHORIZATIONS";

/// The largest value passed. Linux refuses an exec whose environment has one
/// string over 128 KiB, which would fail the whole launch.
const SEAT_ENV_MAX: usize = 64 * 1024;

/// The `tier` `config get` reports for a set the dispatching host passed.
pub const DISPATCHER_TIER: &str = "dispatcher";
/// The `tier` `config get` reports in a seat that was not told the set.
pub const UNRESOLVED_TIER: &str = "unresolved";

/// The line a hold notice carries when its run could not establish the set, in
/// place of an `auth=` digest.
pub const UNRESOLVED_MARKER: &str = "<!-- champion:standing-auth state=unresolved -->";
/// What such a hold reads as where a digest is expected. It equals no digest,
/// so the hold is drawn again (on the re-evaluation ladder) until a run that
/// knows the set records one.
pub const UNRESOLVED_DIGEST: &str = "unresolved";

/// The effective set for the repo at `root`, as a private-clone job is told it.
/// An unset key is `[]`: every reader of the key treats the two alike, and an
/// explicit value leaves the seat nothing to fall back from.
///
/// # Errors
/// A tier that exists but cannot be read or parsed (the set is then unknown,
/// not smaller), or a value too large for one environment string.
pub fn for_seat(root: &Path) -> Result<String> {
    let effective = resolve_effective_config_checked(root)?;
    let set = get_path(&effective, KEY)
        .filter(|v| !v.is_null())
        .map_or_else(|| "[]".to_owned(), Value::to_string);
    if set.len() > SEAT_ENV_MAX {
        bail!("{KEY} is {} bytes, over the {SEAT_ENV_MAX} a seat can be passed", set.len());
    }
    Ok(set)
}

/// What a process knows about the set from where it runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Seat {
    /// Not in a private-clone seat: the config tiers answer.
    NotASeat,
    /// The dispatching host's value, verbatim.
    Set(Value),
    /// In a seat that was not told the set, and why.
    Unresolved(String),
}

/// [`Seat`] for a lookup against `workspace` in this process.
#[must_use]
pub fn in_seat(workspace: &Path) -> Seat {
    // The identity record is the seat's own, so a shell that dropped its
    // environment is still recognised as being in one.
    let seat = std::env::var("LOOM_PRIVATE_WORKSPACE").as_deref() == Ok("1")
        || Path::new("/workspace/identity.json").exists();
    if !seat {
        return Seat::NotASeat;
    }
    let clone = std::env::var_os("LOOM_PRIVATE_CLONE");
    let passed = std::env::var(SEAT_ENV).ok();
    seat_value(workspace, clone.as_deref().map(Path::new), passed.as_deref())
}

/// The passed value holds for the job's own clone only: a seat has clones of
/// other repositories, whose sets can differ.
fn seat_value(workspace: &Path, clone: Option<&Path>, passed: Option<&str>) -> Seat {
    let Some(passed) = passed else {
        return Seat::Unresolved(format!(
            "the dispatching host did not pass {KEY} to this seat (its daemon predates #17695, or \
             it could not read its own config: see the start of this session's log)"
        ));
    };
    let inside = clone
        .and_then(|clone| clone.canonicalize().ok())
        .zip(workspace.canonicalize().ok())
        .is_some_and(|(clone, workspace)| workspace.starts_with(clone));
    if !inside {
        return Seat::Unresolved(format!(
            "{} is not in the clone this job was dispatched for ({})",
            workspace.display(),
            clone.map_or_else(|| "unnamed".to_owned(), |c| c.display().to_string())
        ));
    }
    match serde_json::from_str(passed) {
        Ok(Value::Null) | Err(_) => {
            Seat::Unresolved(format!("the {KEY} the dispatching host passed is not usable JSON"))
        }
        Ok(set) => Seat::Set(set),
    }
}

/// The set this process may act on for the repo at `root`: the dispatcher's in
/// a seat, the config tiers otherwise. `None` when it cannot be established,
/// which must confer no authorization.
#[must_use]
pub fn resolved(root: &Path) -> Option<Value> {
    resolved_from(root, in_seat(root))
}

fn resolved_from(root: &Path, seat: Seat) -> Option<Value> {
    match seat {
        Seat::NotASeat => serde_json::from_str(&for_seat(root).ok()?).ok(),
        Seat::Set(set) => Some(set),
        Seat::Unresolved(_) => None,
    }
}

/// The digest of [`resolved`], for the hold that records it.
#[must_use]
pub fn resolved_digest(root: &Path) -> String {
    resolved(root).map_or_else(|| UNRESOLVED_DIGEST.to_owned(), |set| super::digest_of(Some(&set)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::digest_of;
    use super::*;
    use crate::config_resolver::{FLEET_REPO_CONFIG_REL, LEGACY_CONFIG_REL, PRIVATE_DEFAULTS_ENV};
    use serial_test::serial;

    #[test]
    fn a_seat_answers_with_the_dispatchers_set_or_none() {
        let tmp = tempfile::tempdir().unwrap();
        let set = serde_json::json!([{"id": "from-dispatcher"}]);
        assert_eq!(resolved_from(tmp.path(), Seat::Set(set.clone())), Some(set));
        assert_eq!(resolved_from(tmp.path(), Seat::Unresolved("not told".into())), None);
    }

    fn config(id: &str) -> String {
        serde_json::json!({"champion": {"standingAuthorizations": [{"id": id, "filePatterns": ["*"]}]}})
            .to_string()
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// What a session in `clone` sees after a launch from `host`.
    fn dispatched(host: &Path, clone: &Path) -> Seat {
        seat_value(clone, Some(clone), Some(&for_seat(host).unwrap()))
    }

    fn id(seat: &Seat) -> String {
        match seat {
            Seat::Set(set) => set[0]["id"].as_str().unwrap_or("").to_owned(),
            other => panic!("not resolved: {other:?}"),
        }
    }

    /// The seat and the daemon agree on value and digest whichever tier the
    /// host's set comes from, and a set only the clone commits is never seen.
    #[test]
    #[serial(loom_config_env)]
    fn a_seat_resolves_what_its_dispatcher_resolves() {
        let machine = tempfile::tempdir().unwrap();
        let defaults = machine.path().join("defaults.json");
        std::fs::write(&defaults, config("machine")).unwrap();
        std::env::set_var(PRIVATE_DEFAULTS_ENV, &defaults);
        let (host, clone) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let agrees = |want: &str| {
            let seat = dispatched(host.path(), clone.path());
            assert_eq!(id(&seat), want);
            let Seat::Set(set) = seat else { unreachable!() };
            assert_eq!(
                digest_of(Some(&set)),
                super::super::standing_auth_digest(host.path()),
                "{want}"
            );
        };
        agrees("machine");
        // The repository commits a class of its own; the fleet tier replaces it.
        write(host.path(), LEGACY_CONFIG_REL, &config("committed"));
        write(clone.path(), LEGACY_CONFIG_REL, &config("committed"));
        write(host.path(), FLEET_REPO_CONFIG_REL, &config("fleet"));
        agrees("fleet");
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    #[test]
    #[serial(loom_config_env)]
    fn an_unset_key_is_passed_as_the_empty_set() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let (host, clone) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // Committed in the clone only: a revision the host has not resolved.
        write(clone.path(), LEGACY_CONFIG_REL, &config("committed"));
        let seat = dispatched(host.path(), clone.path());
        assert_eq!(seat, Seat::Set(serde_json::json!([])));
        assert_eq!(super::super::standing_auth_digest(host.path()), digest_of(None));
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    #[test]
    #[serial(loom_config_env)]
    fn the_host_passes_nothing_it_could_not_read_and_only_this_key() {
        std::env::set_var(PRIVATE_DEFAULTS_ENV, "");
        let host = tempfile::tempdir().unwrap();
        write(
            host.path(),
            FLEET_REPO_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":[{"id":"a"}],"outOfBandAcGate":true},"tokens":{"pool":"private"}}"#,
        );
        assert_eq!(for_seat(host.path()).unwrap(), r#"[{"id":"a"}]"#);
        write(host.path(), FLEET_REPO_CONFIG_REL, "{not json");
        assert!(for_seat(host.path()).is_err(), "a broken tier is not an empty set");
        write(host.path(), FLEET_REPO_CONFIG_REL, &config(&"x".repeat(SEAT_ENV_MAX)));
        assert!(for_seat(host.path()).is_err());
        std::env::remove_var(PRIVATE_DEFAULTS_ENV);
    }

    #[test]
    fn a_seat_without_a_usable_value_is_unresolved() {
        let (clone, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write(clone.path(), LEGACY_CONFIG_REL, &config("committed"));
        let unresolved = |workspace: &Path, clone: Option<&Path>, passed: Option<&str>| {
            matches!(seat_value(workspace, clone, passed), Seat::Unresolved(_))
        };
        let own = Some(clone.path());
        assert!(unresolved(clone.path(), own, None));
        for bad in ["", "null", "[{"] {
            assert!(unresolved(clone.path(), own, Some(bad)), "{bad:?}");
        }
        assert!(unresolved(other.path(), own, Some("[]")), "another repository's clone");
        assert!(unresolved(clone.path(), None, Some("[]")));
        let worktree = clone.path().join(".loom/worktrees/issue-1");
        std::fs::create_dir_all(&worktree).unwrap();
        assert_eq!(seat_value(&worktree, own, Some("[]")), Seat::Set(serde_json::json!([])));
    }
}
