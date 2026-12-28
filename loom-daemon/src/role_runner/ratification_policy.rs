//! Which key review forms count, as a reader of keys learns it (#17858).
//!
//! A private-clone seat mounts none of the dispatching host's fleet or machine
//! config tiers, so the host resolves the policy and passes the counting form
//! and App account ids on the job's exec ([`SEAT_ENV`]), never an endpoint or
//! a credential. In a seat that value is the only source. A policy that cannot
//! be established is an error, which every reader turns into a hold; it is
//! never the comment-only default.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use super::ratification_lane::{Form, Key, ReviewApps};

/// The variable the host sets on a private-clone job.
pub const SEAT_ENV: &str = "LOOM_DISPATCHED_REVIEW_APPS";

/// The policy of the repository at `root` as this host's config tiers say it.
///
/// # Errors
/// A tier that exists but cannot be read, or a `reviewApps` block that cannot
/// work.
pub fn from_tiers(root: &Path) -> Result<ReviewApps> {
    let effective = crate::config_resolver::resolve_effective_config_checked(root)?;
    ReviewApps::from_effective(&effective).map_err(|why| anyhow!(why))
}

/// The policy a reader in this process counts keys under.
///
/// # Errors
/// As [`from_tiers`]; in a seat, when the host passed no policy for this
/// clone.
pub fn load(root: &Path) -> Result<ReviewApps> {
    if !crate::tokens_pool::private_workspace::in_seat() {
        return from_tiers(root);
    }
    // By Git common directory: a nested checkout is another repository.
    if !crate::tokens_pool::private_workspace::in_dispatched_clone(root) {
        bail!("the review policy passed to this seat is for its job's own clone only");
    }
    let passed = std::env::var(SEAT_ENV)
        .map_err(|_| anyhow!("the dispatching host did not pass the review policy to this seat"))?;
    from_passed(&passed)
}

/// The checkout whose policy and trust govern `nwo`: `root` when its origin
/// is that repository, else the registered workspace whose origin is.
///
/// # Errors
/// Neither is: another repository's policy must not decide `nwo`'s keys.
pub(crate) fn target_workspace(root: &Path, nwo: &str) -> Result<PathBuf> {
    let matches = |path: &Path| {
        crate::credential_preflight::nwo_from_git_remote(path)
            .is_some_and(|origin| origin.eq_ignore_ascii_case(nwo))
    };
    if matches(root) {
        return Ok(root.to_path_buf());
    }
    crate::workspace_registry::WorkspaceRegistry::load_default_or_warn(
        "ratification policy",
        module_path!(),
    )
    .roots()
    .into_iter()
    .find(|path| matches(path))
    .map(|path| path.to_path_buf())
    .ok_or_else(|| anyhow!("no workspace on this host has {nwo} as its origin"))
}

/// The value a private-clone job is told.
///
/// # Errors
/// As [`from_tiers`].
pub fn for_seat(root: &Path) -> Result<String> {
    Ok(encode(&from_tiers(root)?))
}

fn encode(apps: &ReviewApps) -> String {
    let id = |key| apps.app(key).map(|app| app.account_id);
    json!({"counts": apps.form.wire(), "ee": id(Key::Ee), "market": id(Key::Market)}).to_string()
}

/// The policy of [`encode`]'s value. Its Apps name no endpoint: a seat counts
/// reviews and posts none.
fn from_passed(passed: &str) -> Result<ReviewApps> {
    let value: Value = serde_json::from_str(passed)?;
    let form = value["counts"]
        .as_str()
        .and_then(Form::parse)
        .ok_or_else(|| anyhow!("the passed review policy names no counting form"))?;
    let app = |name: &str| {
        value[name]
            .as_u64()
            .map(|account_id| super::ratification_lane::App {
                endpoint: String::new(),
                account_id,
                headers_file: None,
            })
    };
    Ok(ReviewApps {
        form,
        ee: app("ee"),
        market: app("market"),
    })
}

/// The history the Doctor-stop check reads at `pr` when App reviews count:
/// the trusted `comments` with the Apps' effective reviews spliced in. `None`
/// when only comments count, so the caller reads them as they are.
///
/// # Errors
/// The policy or the review history could not be read.
pub(crate) fn stop_history(
    root: &Path,
    repo: &str,
    pr: u64,
    comments: &[Value],
) -> Result<Option<Vec<Value>>> {
    let apps = load(root)?;
    let trust = crate::comment_trust::TrustPolicy::for_root(root);
    let source = super::ratification_lane::GhPrSource::new(root, repo, &trust);
    let reviews = super::ratification_lane::AppReviews::read(&apps, &source, pr)
        .map_err(|why| anyhow!(why))?;
    Ok(reviews.map(|r| r.verdict_records(comments, &format!("{repo}#{pr}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seat_reads_the_hosts_form_and_accounts_and_no_endpoint() {
        let apps = ReviewApps::from_effective(&json!({"ratificationLane": {"reviewApps": {
            "counts": "reviews",
            "ee": {"endpoint": "https://ee.example.internal/r", "accountId": 1},
            "market": {"endpoint": "https://market.example.internal/r", "accountId": 2},
        }}}))
        .unwrap();
        let passed = encode(&apps);
        assert!(!passed.contains("example"), "{passed}");
        assert_eq!(from_passed(&passed).unwrap().policy_key(), apps.policy_key());
        assert!(from_passed("").is_err());
        assert!(from_passed("{}").is_err());
    }

    #[test]
    fn one_account_cannot_be_both_keys() {
        let app = json!({"endpoint": "https://a.example.internal/r", "accountId": 1});
        let block = json!({"ratificationLane": {"reviewApps":
            {"counts": "either", "ee": app, "market": app}}});
        assert!(ReviewApps::from_effective(&block).is_err());
    }

    #[test]
    fn a_credential_is_bound_to_the_endpoints_origin() {
        let read = |origin: Option<&str>| {
            let mut ee = json!({"endpoint": "https://moved.example.internal/r", "accountId": 1,
                "headersFile": "/etc/loom/ee.headers"});
            if let Some(origin) = origin {
                ee["headersOrigin"] = origin.into();
            }
            ReviewApps::from_effective(
                &json!({"ratificationLane": {"reviewApps": {"counts": "either", "ee": ee}}}),
            )
        };
        assert!(read(None).is_err());
        assert!(read(Some("https://first.example.internal")).is_err());
        assert!(read(Some("https://moved.example.internal")).is_ok());
    }
}
