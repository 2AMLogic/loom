//! The forge side of the shared restore veto (#11480) for the release paths
//! that run outside a `SweepRegistry`: the startup quarantine reconciliation
//! and claim reconciliation's reclaim. The verdict itself is
//! [`crate::work_finder::restore_veto`]; this module only reads the labels it
//! needs, over REST, and fails open like those paths' other probes.
//!
//! Issue #16162: the same one read also carries the issue body, which those
//! two writers hand to the tracker guard
//! ([`crate::step_dispatch::gather::tracker_restore_veto`]) before they
//! re-add `loom:issue` — so the guard costs no extra forge call.

use std::path::Path;

use crate::claim_reconciliation::gh_call;

/// Off-switch for the open-PR hold (#11852): an issue keeps `loom:building`
/// while its PR is open, on every release path and in claim reconciliation.
/// On by default; `0`/`false`/`no`/`off` turns it off, restoring the old
/// release (`loom:issue` re-added beside an open PR).
pub const OPEN_PR_VETO_ENV: &str = "LOOM_RELEASE_OPEN_PR_VETO";

/// Whether the open-PR hold is on ([`OPEN_PR_VETO_ENV`], default on).
pub(crate) fn open_pr_veto_enabled() -> bool {
    std::env::var(OPEN_PR_VETO_ENV).map_or(true, |v| {
        !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off")
    })
}

/// Telemetry name of the label read (an `issue.view-state` op).
pub(crate) const LABELS_OP: &str = "release_veto.issue_labels";

/// What one release read of an issue answered: the label that forbids
/// re-adding `loom:issue` (#11480), if any, and the body from the same
/// projection (Issue #16162) for the tracker guard.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReleaseRead {
    /// The veto label; `None` when nothing vetoes.
    pub(crate) veto: Option<String>,
    /// The issue body; `None` when the projection carried none.
    pub(crate) body: Option<String>,
}

/// The label on `issue` that forbids re-adding `loom:issue`, ignoring the
/// caller's own `removing` labels, plus the body the read carried. `None`
/// when the read failed: an unverifiable item is released as it was before
/// #11480, so a forge hiccup never strands a claim — and with no body, the
/// tracker guard fails open the same way.
pub(crate) fn veto(
    gh_bin: &Path,
    root: &Path,
    issue: u32,
    removing: &[&str],
) -> Option<ReleaseRead> {
    let (labels, body) = read(gh_bin, root, issue)?;
    Some(ReleaseRead {
        veto: crate::work_finder::restore_veto(&labels, removing).map(str::to_string),
        body,
    })
}

/// [`veto`] for a quarantine release, which must also not re-add
/// `loom:issue` to an issue that is claimed right now (#11517): a live
/// `loom:building` vetoes too, since this path never removes it.
pub(crate) fn quarantine_veto(gh_bin: &Path, root: &Path, issue: u32) -> Option<ReleaseRead> {
    let (labels, body) = read(gh_bin, root, issue)?;
    let veto = if crate::work_finder::is_frozen(&labels) {
        Some(crate::work_finder::FROZEN_LABEL.to_string())
    } else {
        let building = crate::work_finder::BUILDING_LABEL;
        if labels.iter().any(|l| l == building) {
            Some(building.to_string())
        } else {
            crate::work_finder::restore_veto(&labels, &["loom:blocked"]).map(str::to_string)
        }
    };
    Some(ReleaseRead { veto, body })
}

/// The issue's label names and body over REST (`{labels, body}`); `None`
/// when the read failed.
fn read(gh_bin: &Path, root: &Path, issue: u32) -> Option<(Vec<String>, Option<String>)> {
    #[derive(serde::Deserialize)]
    struct Projected {
        #[serde(default)]
        labels: Vec<String>,
        body: Option<String>,
    }
    let path = format!("repos/{{owner}}/{{repo}}/issues/{issue}");
    let jq = "{labels: [(.labels // [])[] | .name], body: .body}";
    let stdout = gh_call::ok_stdout(
        gh_call::read(LABELS_OP, gh_bin, root).args(["api", &path, "--jq", jq]),
    )?;
    let projected: Projected = serde_json::from_slice(&stdout).ok()?;
    Some((projected.labels, projected.body))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_gh(dir: &Path, labels_json: &str) -> std::path::PathBuf {
        let gh = dir.join("gh");
        std::fs::write(&gh, format!("#!/bin/sh\nprintf '%s' '{labels_json}'\n")).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        gh
    }

    #[test]
    fn a_veto_label_is_reported_and_the_callers_own_label_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"{"labels":["loom:blocked","loom:needs-capability"],"body":"x"}"#,
        );
        assert_eq!(
            veto(&gh, dir.path(), 1950, &["loom:blocked"])
                .and_then(|r| r.veto)
                .as_deref(),
            Some("loom:needs-capability")
        );
        let gh = fake_gh(dir.path(), r#"{"labels":["loom:blocked","loom:important"]}"#);
        assert_eq!(veto(&gh, dir.path(), 1950, &["loom:blocked"]).and_then(|r| r.veto), None);
    }

    #[test]
    fn a_quarantine_release_is_vetoed_by_a_live_claim() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), r#"{"labels":["loom:blocked","loom:building"]}"#);
        assert_eq!(
            quarantine_veto(&gh, dir.path(), 2980)
                .and_then(|r| r.veto)
                .as_deref(),
            Some("loom:building")
        );
        let gh = fake_gh(dir.path(), r#"{"labels":["loom:blocked"]}"#);
        assert_eq!(quarantine_veto(&gh, dir.path(), 2980).and_then(|r| r.veto), None);
    }

    #[test]
    fn an_unreadable_answer_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), "not json");
        assert_eq!(veto(&gh, dir.path(), 7, &[]), None);
    }

    /// #16162: the body rides the same read, and a projection without one
    /// yields `None` — the tracker guard then fails open.
    #[test]
    fn the_body_rides_the_veto_read() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"{"labels":["loom:building"],"body":"hub\n<!-- loom:tracker -->"}"#,
        );
        assert_eq!(
            veto(&gh, dir.path(), 16162, &[]).and_then(|r| r.body),
            Some("hub\n<!-- loom:tracker -->".to_string())
        );
        let gh = fake_gh(dir.path(), r#"{"labels":["loom:building"]}"#);
        assert_eq!(veto(&gh, dir.path(), 16162, &[]).and_then(|r| r.body), None);
    }
}
