//! `loom-daemon config get <key>` — read one key of the resolved effective
//! config (#12591).
//!
//! Thin clap wiring over [`crate::config_resolver`]; the variant in `main.rs`
//! is one line.
//!
//! Prints one JSON object: `{"key", "found", "value", "tier", "source"}`.
//! `tier` names the highest-precedence tier that supplied the key (`local`,
//! `fleet-repo`, `project`, `committed`, `defaults`), `source` is that tier's
//! file. Exit codes: `0` key found, `1` key unset in every tier (the object is
//! still printed, `found: false`), `2` error (bad arguments).
//!
//! # In a private-clone seat
//!
//! `champion.standingAuthorizations` is the dispatching host's value there, not
//! the clone's tiers (#17695, [`crate::champion_hold::standing_auth`]): `tier`
//! is `dispatcher`. When the host did not pass it, `tier` is `unresolved`,
//! `value` is null, `reason` says why, and `--digest` prints nothing and fails.
//! That answer still says `found: true` and exits `0`, because prompts older
//! than #17695 read anything else as "use the committed file"; a null value they
//! treat as no classes.

use std::path::Path;

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};

use crate::champion_hold::standing_auth::{self, Seat};
use crate::config_resolver::{get_path, resolve_effective_config, source_of};

/// `loom-daemon config` arguments.
#[derive(Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print the effective value of a dotted config key (e.g.
    /// `champion.standingAuthorizations`) for a repo as JSON, with the tier it
    /// came from. Read-only.
    Get {
        /// Dotted key path.
        key: String,
        /// Accepted for symmetry with other verbs; output is always JSON.
        #[arg(long)]
        json: bool,
        /// Print only the short digest of `champion.standingAuthorizations`
        /// (the `auth=` value Champion records in a hold marker, #12933).
        #[arg(long)]
        digest: bool,
        /// Repo root to resolve against. Defaults to the current directory.
        #[arg(long, value_name = "PATH", default_value = ".")]
        workspace: String,
    },
}

pub fn dispatch(args: ConfigArgs) -> Result<()> {
    match args.command {
        ConfigCommand::Get {
            key,
            workspace,
            digest: true,
            ..
        } => {
            if key != standing_auth::KEY {
                bail!("--digest is only defined for {}", standing_auth::KEY);
            }
            let workspace = Path::new(&workspace);
            println!("{}", digest(workspace, standing_auth::in_seat(workspace))?);
            Ok(())
        }
        ConfigCommand::Get { key, workspace, .. } => {
            let workspace = Path::new(&workspace);
            let report = if key == standing_auth::KEY {
                standing_auth_report(workspace, standing_auth::in_seat(workspace))?
            } else {
                lookup(workspace, &key)?
            };
            println!("{report}");
            if report["found"] == Value::Bool(true) {
                Ok(())
            } else {
                std::process::exit(1);
            }
        }
    }
}

fn digest(repo_root: &Path, seat: Seat) -> Result<String> {
    match seat {
        Seat::NotASeat => Ok(crate::champion_hold::standing_auth_digest(repo_root)),
        Seat::Set(set) => Ok(crate::champion_hold::digest_of(Some(&set))),
        Seat::Unresolved(reason) => bail!("{} is unresolved: {reason}", standing_auth::KEY),
    }
}

fn standing_auth_report(repo_root: &Path, seat: Seat) -> Result<Value> {
    Ok(match seat {
        Seat::NotASeat => lookup(repo_root, standing_auth::KEY)?,
        Seat::Set(set) => json!({
            "key": standing_auth::KEY,
            "found": true,
            "value": set,
            "tier": standing_auth::DISPATCHER_TIER,
            "source": format!("env:{}", standing_auth::SEAT_ENV),
        }),
        Seat::Unresolved(reason) => json!({
            "key": standing_auth::KEY,
            "found": true,
            "value": null,
            "tier": standing_auth::UNRESOLVED_TIER,
            "source": null,
            "reason": reason,
        }),
    })
}

fn lookup(repo_root: &Path, key: &str) -> Result<Value> {
    if key.is_empty() || key.split('.').any(str::is_empty) {
        bail!("invalid config key {key:?}");
    }
    // Hermit files from this lookup. Match the premise gate when a broken
    // override would otherwise silently expose a permissive fleet default.
    let effective = if key == crate::premise_check::ReversalPolicy::KEY {
        crate::config_resolver::resolve_effective_config_checked(repo_root)?
    } else {
        resolve_effective_config(repo_root)
    };
    let value = get_path(&effective, key).filter(|v| !v.is_null());
    let source = value.and_then(|_| source_of(repo_root, key));
    Ok(json!({
        "key": key,
        "found": value.is_some(),
        "value": value,
        "tier": source.as_deref().map(|s| crate::config_resolver::tier_name(repo_root, s)),
        "source": source.as_ref().map(|s| s.display().to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_resolver::{FLEET_REPO_CONFIG_REL, LEGACY_CONFIG_REL};
    use serial_test::serial;
    use std::fs;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn lookup_isolated(root: &Path, key: &str) -> Value {
        std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
        let v = lookup(root, key).unwrap();
        std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
        v
    }

    #[test]
    #[serial(loom_config_env)]
    fn fleet_tier_only_class_is_returned_with_its_tier() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            FLEET_REPO_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":[{"id":"a"}]}}"#,
        );
        let v = lookup_isolated(tmp.path(), "champion.standingAuthorizations");
        assert_eq!(v["found"], true);
        assert_eq!(v["tier"], "fleet-repo");
        assert_eq!(v["value"][0]["id"], "a");
    }

    #[test]
    #[serial(loom_config_env)]
    fn committed_class_still_works_and_fleet_tier_wins() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            LEGACY_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":[{"id":"c"}]}}"#,
        );
        let v = lookup_isolated(tmp.path(), "champion.standingAuthorizations");
        assert_eq!(v["tier"], "committed");
        write(
            tmp.path(),
            FLEET_REPO_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":[{"id":"f"}]}}"#,
        );
        let v = lookup_isolated(tmp.path(), "champion.standingAuthorizations");
        assert_eq!(v["tier"], "fleet-repo");
        assert_eq!(v["value"][0]["id"], "f");
    }

    #[test]
    #[serial(loom_config_env)]
    fn unset_key_reports_not_found_and_bad_key_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let v = lookup_isolated(tmp.path(), "champion.standingAuthorizations");
        assert_eq!(v["found"], false);
        assert!(v["tier"].is_null());
        assert!(lookup(tmp.path(), "a..b").is_err());
    }

    #[test]
    #[serial(loom_config_env)]
    fn malformed_value_is_returned_verbatim_for_the_caller_to_reject() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            FLEET_REPO_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":"oops"}}"#,
        );
        let v = lookup_isolated(tmp.path(), "champion.standingAuthorizations");
        assert_eq!(v["value"], "oops");
    }

    /// In a seat the clone's committed set is never the answer: the host's is,
    /// or none is (#17695).
    #[test]
    #[serial(loom_config_env)]
    fn a_seat_reports_the_dispatchers_set_or_that_it_has_none() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            LEGACY_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":[{"id":"committed"}]}}"#,
        );
        let set = json!([{"id": "fleet"}]);
        let v = standing_auth_report(tmp.path(), Seat::Set(set.clone())).unwrap();
        assert_eq!((&v["found"], &v["tier"]), (&json!(true), &json!("dispatcher")));
        assert_eq!(v["value"], set);
        assert_eq!(
            digest(tmp.path(), Seat::Set(set.clone())).unwrap(),
            crate::champion_hold::digest_of(Some(&set))
        );

        let none = || Seat::Unresolved("not passed".into());
        let v = standing_auth_report(tmp.path(), none()).unwrap();
        assert_eq!((&v["tier"], &v["reason"]), (&json!("unresolved"), &json!("not passed")));
        // What keeps an older prompt off the committed file.
        assert_eq!((&v["found"], &v["value"]), (&json!(true), &Value::Null));
        assert!(digest(tmp.path(), none()).is_err());
    }

    #[test]
    #[serial(loom_config_env)]
    fn outside_a_seat_the_tiers_answer() {
        std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            LEGACY_CONFIG_REL,
            r#"{"champion":{"standingAuthorizations":[{"id":"committed"}]}}"#,
        );
        let v = standing_auth_report(tmp.path(), Seat::NotASeat).unwrap();
        assert_eq!(v, lookup(tmp.path(), standing_auth::KEY).unwrap());
        assert_eq!(v["tier"], "committed");
        assert_eq!(
            digest(tmp.path(), Seat::NotASeat).unwrap(),
            crate::champion_hold::standing_auth_digest(tmp.path())
        );
        std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    }
}
