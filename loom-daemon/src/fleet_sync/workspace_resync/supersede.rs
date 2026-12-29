//! Keep a lagging host from opening an older resync PR, and close superseded PRs.
//!
//! A host that rolls before its last resync PR landed opens the next one for
//! the new version and leaves the old one open. Champion's after-merge step
//! only closes older ones once a resync merges, so when the newest is itself
//! held, nothing does. This runs under the claim, once the pass has settled at
//! the running version, and closes every older daemon resync PR in the repo.
//!
//! Closing is best effort: a failed list, comment, close or branch delete is
//! logged and the pass outcome is unchanged; the next pass retries.
//!
//! The closed history of the resync branch is read here too
//! ([`closed_for_head`]): a PR that proposed a commit and was closed
//! adjudicated it, so the same commit is never proposed again (#16556).

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use super::git::{self, TRAILER_VERSION};
use crate::fleet_store::resync_claim::Claimant;
use crate::install_compat::Version;

const TITLE_PREFIX: &str = "chore(loom): resync installed Loom to v";

const PAGE_SIZE: usize = 100;

/// One pull request as the list endpoint returns it: open or closed.
#[derive(Deserialize)]
pub(super) struct Pull {
    pub(super) number: u64,
    pub(super) html_url: Option<String>,
    title: String,
    head: Head,
    body: Option<String>,
}

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "ref")]
    branch: String,
    // Check these per row so malformed identity or SHA data can be ignored
    // when the other field establishes that the PR is unrelated.
    #[serde(default)]
    repo: Value,
    #[serde(default)]
    sha: Value,
}

impl Pull {
    fn head_repo(&self) -> Option<&str> {
        self.head
            .repo
            .get("full_name")
            .and_then(Value::as_str)
            .filter(|name| crate::forge_slug::valid_slug(name))
    }

    /// A full, non-null object ID in the same format as the locally read head.
    fn head_sha(&self, oid_len: usize) -> Option<&str> {
        self.head.sha.as_str().filter(|sha| {
            sha.len() == oid_len
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && sha.bytes().any(|b| b != b'0')
        })
    }
}

pub(super) fn list_pulls(claimant: &Claimant<'_>, query: &str) -> Result<Vec<Pull>> {
    let path = format!("repos/{}/pulls?{query}", claimant.repo);
    let reply = claimant.read.get(&path, None, None)?;
    ensure!(reply.status == 200, "HTTP {}", reply.status);
    serde_json::from_str(&reply.body).context("invalid pull request list")
}

fn open_page(claimant: &Claimant<'_>, page: usize) -> Result<Vec<Pull>> {
    list_pulls(claimant, &format!("state=open&per_page={PAGE_SIZE}&page={page}"))
        .with_context(|| format!("listing open PRs on page {page}"))
}

/// The closed PR that proposed `head` from this repo's `branch` into
/// `base`, if its history has one (#16556).
///
/// The query narrows the history to the owner, head branch, base and closed
/// state. Compare the head repository and SHA locally. If the search ends
/// without a match and a page or potentially matching row was unreadable,
/// the caller skips creation and retries on a later pass.
pub(super) fn closed_for_head(
    claimant: &Claimant<'_>,
    branch: &str,
    base: &str,
    head: &str,
) -> Result<Option<u64>> {
    let owner = claimant.repo.split('/').next().unwrap_or_default();
    let mut page = 1;
    let mut unreadable = None;
    loop {
        let query = format!(
            "head={owner}:{branch}&state=closed&base={base}&per_page={PAGE_SIZE}&page={page}"
        );
        let pulls = list_pulls(claimant, &query)
            .with_context(|| format!("listing closed PRs for {branch} on page {page}"))?;
        for pr in &pulls {
            // The owner:branch filter can return heads from same-owner
            // forks. Their SHAs are irrelevant to this repository.
            let repo = pr.head_repo();
            if repo.is_some_and(|repo| !repo.eq_ignore_ascii_case(claimant.repo)) {
                continue;
            }
            let sha = pr.head_sha(head.len());
            if sha.is_some_and(|sha| !sha.eq_ignore_ascii_case(head)) {
                continue;
            }
            let field = match (repo, sha) {
                (Some(_), Some(_)) => return Ok(Some(pr.number)),
                (None, _) => "head repository",
                (_, None) => "head SHA",
            };
            // Keep searching: a later PR can still establish a match.
            unreadable.get_or_insert((pr.number, field));
        }
        if pulls.len() < PAGE_SIZE {
            if let Some((number, field)) = unreadable {
                bail!("closed PR #{number} for {branch} has an unreadable {field}");
            }
            return Ok(None);
        }
        page += 1;
    }
}

/// A newer open resync blocks both opening and landing this host's older PR.
pub(super) fn higher_open_resync(
    claimant: &Claimant<'_>,
    running: Version,
) -> Result<Option<(u64, Version)>> {
    let mut page = 1;
    loop {
        let pulls = open_page(claimant, page)?;
        for pr in &pulls {
            if let Some(version) = resync_version(pr).filter(|v| *v > running) {
                return Ok(Some((pr.number, version)));
            }
        }
        if pulls.len() < PAGE_SIZE {
            return Ok(None);
        }
        page += 1;
    }
}

/// The version a daemon resync PR proposes, or `None` when `pr` is not one.
///
/// A daemon resync PR has the title [`git::resync_message`] emits, the head
/// branch [`git::resync_branch`] or [`git::floor_branch`] names for that
/// version, and the version
/// trailer in its body. The trailer stands in for the author: the daemon's
/// login is not known here, and nobody else writes it.
fn resync_version(pr: &Pull) -> Option<Version> {
    let text = pr.title.strip_prefix(TITLE_PREFIX)?;
    let version = Version::parse(text).filter(|v| v.to_string() == text)?;
    let named = version.to_string();
    if ![git::resync_branch(&named), git::floor_branch(&named)].contains(&pr.head.branch) {
        return None;
    }
    let body = pr.body.as_deref()?;
    let trailer = format!("{TRAILER_VERSION}: {version}");
    body.lines().any(|l| l.trim() == trailer).then_some(version)
}

/// Close the open daemon resync PRs in the repo that `running` has passed.
///
/// `keep` is the PR for `running` this pass opened or found: a PR for
/// `running` itself is closed only when there is none (the checkout is
/// already current, so it has nothing left to add). A PR above `running` is
/// never touched.
///
/// Returns whether cleanup is still owed: the list could not be read, or a
/// hold turned a comment away.
pub(super) fn close_superseded(
    claimant: &Claimant<'_>,
    running: Version,
    keep: Option<u64>,
) -> bool {
    let nwo = claimant.repo;
    let pulls = match open_page(claimant, 1) {
        Ok(pulls) => pulls,
        Err(e) => {
            log::warn!("workspace_resync: {nwo}: listing resync PRs to supersede: {e:#}");
            return true;
        }
    };
    let mut owed = false;
    for pr in &pulls {
        let number = pr.number;
        let Some(version) = resync_version(pr) else {
            continue;
        };
        let older = version < running || (version == running && keep.is_none());
        if !older || Some(number) == keep {
            continue;
        }
        let reason = match keep {
            Some(n) => format!(
                "Superseded by #{n} (v{running}); this host now runs v{running}. Closing the \
                 resync to v{version}."
            ),
            None => format!(
                "Superseded: the installed Loom here is already v{running}. Closing the resync \
                 to v{version}."
            ),
        };
        owed |= close_one(claimant, number, version, &pr.head.branch, &reason);
    }
    owed
}

/// Whether `answer` is a write hold turning the comment away.
fn is_held(answer: &str) -> bool {
    crate::gh_invocation::owed::held_wait(answer).is_some()
}

/// Returns whether the PR was left open for a later pass to comment on.
fn close_one(
    claimant: &Claimant<'_>,
    number: u64,
    version: Version,
    branch: &str,
    reason: &str,
) -> bool {
    let nwo = claimant.repo;
    let ok = |r: anyhow::Result<crate::fleet_store::fetch::Reply>| {
        r.is_ok_and(|r| (200..300).contains(&r.status))
    };
    let commented = claimant.write.write(
        "POST",
        &format!("repos/{nwo}/issues/{number}/comments"),
        &serde_json::json!({ "body": reason }),
    );
    let held = match &commented {
        Ok(reply) => !(200..300).contains(&reply.status) && is_held(&reply.body),
        Err(e) => is_held(&format!("{e:#}")),
    };
    if held {
        // Closing now would lose the reason: the PR stays open, and a later
        // pass comments and closes it (#18046).
        log::info!("workspace_resync: {nwo}: superseded resync PR #{number} is held");
        return true;
    }
    if !ok(commented) {
        log::warn!("workspace_resync: {nwo}: could not comment on superseded resync PR #{number}");
    }
    let closed = claimant.write.write(
        "PATCH",
        &format!("repos/{nwo}/pulls/{number}"),
        &serde_json::json!({ "state": "closed" }),
    );
    if !ok(closed) {
        // Leave the branch: deleting it under an open PR would close it
        // anyway, but a failed close should look the same next pass.
        log::warn!("workspace_resync: {nwo}: could not close superseded resync PR #{number}");
        return false;
    }
    log::info!("workspace_resync: {nwo}: closed superseded resync PR #{number} (v{version})");
    let deleted = claimant.write.write(
        "DELETE",
        &format!("repos/{nwo}/git/refs/heads/{branch}"),
        &Value::Null,
    );
    if !ok(deleted) {
        log::warn!("workspace_resync: {nwo}: could not delete branch {branch}");
    }
    false
}
