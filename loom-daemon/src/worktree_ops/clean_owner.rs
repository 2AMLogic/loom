//! The repository owner behind `head=<owner>:<branch>` PR lookups, and the
//! guards that keep a stale owner from turning into a false "no PR".
//!
//! [`repo_owner`] answers from [`crate::forge_repo_facts`] (no forge call on a
//! warm record) instead of `gh api repos/{owner}/{repo} --jq .owner.login` on
//! every pass. A remembered owner can be stale after a rename or transfer, and
//! GitHub answers a `head=` filter with the wrong owner with `[]` — which
//! [`super::clean::select_pr_status`] reads as [`PrStatus::NoPr`]. So, for an
//! owner that came from a fact:
//!
//! - every row of a non-empty answer must name the canonical repo as its
//!   `base.repo.full_name`, else the answer is [`PrStatus::Unknown`]
//!   ([`pr_status_validated`]);
//! - an empty answer is re-confirmed against the forge before it may be
//!   `NoPr` ([`pr_status_confirmed`], at most one confirm per root per
//!   [`crate::forge_repo_facts::PassScope`]).
//!
//! With `LOOM_REPO_FACTS=0` (or a root pinned to legacy) every function here
//! issues exactly the pre-facts calls.
//!
//! The repo is the checkout's own (W6, [`super::forge_state`]): gh's base
//! repo with `GH_REPO` / `LOOM_REPO` ignored, and a listing built from a
//! fact names that repo explicitly instead of gh's placeholder.

use std::path::Path;

use super::clean::{self, PrStatus};
use crate::forge_repo_facts::{self as facts, GhRepoEnv, Lookup, OwnerFact};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation, ReadClass};

/// One row of `GET repos/{o}/{r}/pulls…` (or `pulls/<n>`).
#[derive(Debug, serde::Deserialize)]
pub(crate) struct PrRowRest {
    /// The PR number (identity check of a single-PR read, W6).
    #[serde(default)]
    pub(crate) number: Option<u64>,
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) merged_at: Option<String>,
    #[serde(default)]
    pub(crate) closed_at: Option<String>,
    #[serde(default)]
    pub(crate) head: Option<PrHeadRest>,
    /// `base.repo.full_name`: the repository the PR targets — the canonical
    /// (post-redirect) name, which validates the owner that built the filter.
    #[serde(default)]
    pub(crate) base: Option<PrSideRest>,
}

/// The `head` of a REST pull-request payload. `sha` is the safety criterion
/// for force-deleting a `pr-<N>` worktree's local branch (issue #5939,
/// mirroring `merge-pr.sh`'s #4100 rule); `repo.owner.login` is the fork
/// owner the `head=` filter matched.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct PrHeadRest {
    #[serde(default, rename = "ref")]
    pub(crate) branch: Option<String>,
    #[serde(default)]
    pub(crate) sha: Option<String>,
    #[serde(default)]
    pub(crate) repo: Option<PrRepoRest>,
}

/// The `base` side of a REST pull-request payload.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct PrSideRest {
    #[serde(default)]
    pub(crate) repo: Option<PrRepoRest>,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct PrRepoRest {
    /// The numeric repository id: rename-proof identity (W6).
    #[serde(default)]
    pub(crate) id: Option<u64>,
    #[serde(default)]
    pub(crate) full_name: Option<String>,
    #[serde(default)]
    pub(crate) owner: Option<PrOwnerRest>,
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct PrOwnerRest {
    #[serde(default)]
    pub(crate) login: Option<String>,
}

impl PrRowRest {
    /// `base.repo.full_name`, when present.
    pub(crate) fn base_full_name(&self) -> Option<&str> {
        self.base.as_ref()?.repo.as_ref()?.full_name.as_deref()
    }

    /// `head.repo.owner.login`, when present.
    pub(crate) fn head_owner(&self) -> Option<&str> {
        self.head
            .as_ref()?
            .repo
            .as_ref()?
            .owner
            .as_ref()?
            .login
            .as_deref()
    }
}

/// Why [`fetch_pr_rows`] has no rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowsError {
    /// `gh` gave no answer, failed, or printed something unparseable.
    Failed,
    /// The repository answered 404 / 410.
    Gone,
}

/// `repos/<repo>/pulls?state=all&head=<owner>:<branch>&per_page=30` — the
/// one REST list call [`clean::check_pr_status_for_branch_rest`] has always
/// made (same `clean.pr_status_rest` row). `<repo>` is the fact's canonical
/// repo when the owner came from one, else gh's placeholder; `GH_REPO` is
/// stripped either way (W6). Unconditional: a listing is not dropped by
/// `gh-cached --invalidate`, so a stored one could outlive a merge.
pub(crate) fn fetch_pr_rows(
    repo_root: &Path,
    owner: &str,
    branch: &str,
    fact: Option<&facts::Fact>,
) -> Result<Vec<PrRowRest>, RowsError> {
    let path = super::forge_state::pulls_by_head_path(fact, owner, branch);
    let out = super::forge_state::hygiene_get(
        "clean.pr_status_rest",
        None,
        repo_root,
        &path,
        fact,
        crate::gh_invocation::ReadClass::Hygiene,
    )
    .ok_or(RowsError::Failed)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("HTTP 404") || stderr.contains("HTTP 410") {
            return Err(RowsError::Gone);
        }
        return Err(RowsError::Failed);
    }
    serde_json::from_slice::<Vec<PrRowRest>>(&out.stdout).map_err(|_| RowsError::Failed)
}

/// A PR on the branch that merged at another commit than the checkout's tip
/// (#17893), or whose row names no head at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergedPr {
    pub(crate) merged_at: String,
    /// The PR's final head; `None` when the forge's row carries none, which
    /// is unusable evidence rather than the absence of a merged PR.
    pub(crate) head: Option<String>,
}

/// One private-workspace seat pass's reading of a branch's PR state at an
/// exact tip (#14678): merged-only, and distinct from
/// [`finished_pr_at_head`], which also accepts a closed-unmerged PR because
/// preparation-time force-removal (#14483) treats both as finished. The
/// periodic seat pass preserves a closed-unmerged worktree, so it needs the
/// distinction, plus the merge timestamp the grace gate measures from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrAtHead {
    /// A PR whose head is exactly this tip merged; carries `merged_at`.
    Merged(String),
    /// PRs on this branch merged, none at `tip` (#17893): carries every one
    /// of them, since only Git can tell which final head reaches the
    /// checked-out commit (a reused branch has several lines). The seat pass
    /// proves that before it removes the checkout. A caller that needs the merge at the exact tip — the
    /// issue-branch cleanup, the by-number read — never sees one.
    MergedBeyond(Vec<MergedPr>),
    /// An open PR on this branch (any tip): an open PR always wins over a
    /// historical merge, mirroring [`finished_pr_in_rows`'s] precedence.
    Open,
    /// A PR on this branch closed without merging.
    ClosedNoMerge,
    /// No PR row matched this branch at all.
    NoPr,
    /// The record could not be trusted (truncated, foreign, unparseable).
    Unknown,
}

/// Fresh GitHub PR evidence for the periodic private-workspace seat pass
/// (#14678): the PR state of `branch` at `tip`, merged-only semantics. Uses
/// the same request and row-validation strictness as
/// [`finished_pr_at_head`]; only the classification of the matched rows
/// differs.
pub(crate) fn pr_at_head(
    repo_root: &Path,
    host: &str,
    slug: &str,
    branch: &str,
    tip: &str,
) -> PrAtHead {
    finished_pr_request(repo_root, host, slug, slug, branch)
        .and_then(super::gh::bounded_via)
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<Vec<PrRowRest>>(&out.stdout).ok())
        .map_or(PrAtHead::Unknown, |rows| pr_at_head_in_rows(&rows, slug, branch, tip))
}

/// [`pr_at_head`]'s row classification, pure for tests. The same strict shape
/// [`finished_pr_in_rows`] enforces: a truncated listing, a foreign base or a
/// head-branch mismatch makes the whole record unusable ([`PrAtHead::Unknown`]).
/// A merge at another commit than `tip` is [`PrAtHead::MergedBeyond`]
/// (#17893), after a merge at the tip itself.
pub(crate) fn pr_at_head_in_rows(
    rows: &[PrRowRest],
    slug: &str,
    branch: &str,
    tip: &str,
) -> PrAtHead {
    if rows.len() >= 100 {
        return PrAtHead::Unknown;
    }
    let mut at_tip = PrAtHead::NoPr;
    // Every merge on the branch that is not at the tip.
    let mut beyond = Vec::new();
    for row in rows {
        if !row
            .base_full_name()
            .is_some_and(|base| base.eq_ignore_ascii_case(slug))
        {
            return PrAtHead::Unknown;
        }
        let Some(head) = row.head.as_ref() else {
            return PrAtHead::Unknown;
        };
        let Some(head_repository) = head
            .repo
            .as_ref()
            .and_then(|repo| repo.full_name.as_deref())
        else {
            return PrAtHead::Unknown;
        };
        if !head_repository.eq_ignore_ascii_case(slug) {
            continue;
        }
        if head.branch.as_deref() != Some(branch) {
            return PrAtHead::Unknown;
        }
        let status =
            clean::classify_pr_row(&row.state, row.merged_at.as_deref(), row.closed_at.as_deref());
        match status {
            PrStatus::Open => return PrAtHead::Open,
            PrStatus::Merged { merged_at } => {
                if head.sha.as_deref() == Some(tip) {
                    at_tip = PrAtHead::Merged(merged_at);
                } else {
                    let head = head.sha.clone();
                    beyond.push(MergedPr { merged_at, head });
                }
            }
            PrStatus::ClosedNoMerge { .. } => {
                if at_tip == PrAtHead::NoPr {
                    at_tip = PrAtHead::ClosedNoMerge;
                }
            }
            PrStatus::NoPr | PrStatus::Unknown => return PrAtHead::Unknown,
        }
    }
    if matches!(at_tip, PrAtHead::Merged(_)) || beyond.is_empty() {
        return at_tip;
    }
    PrAtHead::MergedBeyond(beyond)
}

/// Fresh GitHub PR evidence for an independent clone. Use the clone's
/// verified origin rather than resolving a base from its Git config. One
/// complete page suffices; if it could be truncated, preserve the worktree.
pub(crate) fn finished_pr_at_head(
    repo_root: &Path,
    host: &str,
    slug: &str,
    branch: &str,
    tip: &str,
) -> bool {
    finished_pr_rows(repo_root, host, slug, slug, branch)
        .is_some_and(|rows| finished_pr_in_rows(&rows, slug, slug, branch, tip).is_some())
}

/// Unconditional branch listing for exact-head confirmation. The request
/// encodes the branch as one query parameter, including unusual ref names.
pub(crate) fn finished_pr_rows(
    repo_root: &Path,
    host: &str,
    slug: &str,
    head_slug: &str,
    branch: &str,
) -> Option<Vec<PrRowRest>> {
    finished_pr_request(repo_root, host, slug, head_slug, branch)
        .and_then(super::gh::bounded_via)
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice(&out.stdout).ok())
}

fn finished_pr_request(
    repo_root: &Path,
    host: &str,
    slug: &str,
    head_slug: &str,
    branch: &str,
) -> Option<GhInvocation> {
    let target = GhTarget::repo(slug).ok()?;
    let (owner, _) = head_slug.split_once('/')?;
    let mut url = pulls_url(host, slug)?;
    url.query_pairs_mut()
        .append_pair("state", "all")
        .append_pair("head", &format!("{owner}:{branch}"))
        .append_pair("per_page", "100");
    let endpoint = format!("{}?{}", url.path().trim_start_matches('/'), url.query()?);

    // Parameters are already in the URL. gh api defaults to GET with
    // this argv and would pick POST if given form-field arguments.
    Some(
        GhInvocation::new(
            Operation::new("clean.pr_status_rest"),
            AccessIntent::Read,
            target,
            super::gh::GH_PROBE_TIMEOUT,
        )
        .args(["api", "--hostname", host, &endpoint])
        .current_dir(repo_root)
        .read_class(ReadClass::Hygiene)
        .strip_env("GH_REPO"),
    )
}

/// `https://{host}/repos/<owner>/<name>/pulls`: the base of the private
/// clone's two PR reads, built from the clone's own repository URL.
fn pulls_url(host: &str, slug: &str) -> Option<reqwest::Url> {
    let (owner, name) = slug.split_once('/')?;
    let mut url = reqwest::Url::parse(&format!("https://{host}/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .extend(["repos", owner, name, "pulls"]);
    Some(url)
}

/// One PR read by number for the private clone's seat pass (#17485): fresh
/// GitHub evidence that the PR a Loom-managed detached review checkout's
/// marker names is merged in `slug` at exactly `tip`. Read by number rather
/// than by head branch, as [`pr_at_head`] reads: a merged PR's source
/// branch is usually deleted, which would leave a review checkout of it
/// with no branch to be asked about. The same request shape and
/// row-validation strictness.
pub(crate) fn pr_by_number(
    repo_root: &Path,
    host: &str,
    slug: &str,
    pr: u64,
    tip: &str,
) -> PrAtHead {
    pr_number_request(repo_root, host, slug, pr)
        .and_then(super::gh::bounded_via)
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<PrRowRest>(&out.stdout).ok())
        .map_or(PrAtHead::Unknown, |row| pr_by_number_in_row(&row, slug, pr, tip))
}

/// `GET repos/<repo>/pulls/<n>` as one bounded read under the clone's own
/// credential scope, with no query to encode.
fn pr_number_request(repo_root: &Path, host: &str, slug: &str, pr: u64) -> Option<GhInvocation> {
    let url = pulls_url(host, slug)?;
    let endpoint = format!("{}/{pr}", url.path().trim_start_matches('/'));

    Some(
        GhInvocation::new(
            Operation::new("clean.pr_by_number_rest"),
            AccessIntent::Read,
            GhTarget::repo(slug).ok()?,
            super::gh::GH_PROBE_TIMEOUT,
        )
        .args(["api", "--hostname", host, &endpoint])
        .current_dir(repo_root)
        .read_class(ReadClass::Hygiene)
        .strip_env("GH_REPO"),
    )
}

/// [`pr_by_number`]'s classification, pure for tests. The PR is evidence
/// only for the repository and the commit asked about: a row that is not
/// the PR requested (`number`), does not target `slug` as its base, or
/// cannot be read makes the record [`PrAtHead::Unknown`] — never a removal.
/// A PR merged at another commit than `tip` leaves no merge **at this tip**
/// ([`PrAtHead::NoPr`]), whatever the checkout's path or marker claims.
pub(crate) fn pr_by_number_in_row(row: &PrRowRest, slug: &str, pr: u64, tip: &str) -> PrAtHead {
    if row.number != Some(pr) {
        return PrAtHead::Unknown;
    }
    if !row
        .base_full_name()
        .is_some_and(|base| base.eq_ignore_ascii_case(slug))
    {
        return PrAtHead::Unknown;
    }
    let Some(head) = row.head.as_ref() else {
        return PrAtHead::Unknown;
    };
    let status =
        clean::classify_pr_row(&row.state, row.merged_at.as_deref(), row.closed_at.as_deref());
    match status {
        PrStatus::Open => PrAtHead::Open,
        PrStatus::Merged { merged_at } if head.sha.as_deref() == Some(tip) => {
            PrAtHead::Merged(merged_at)
        }
        PrStatus::Merged { .. } => PrAtHead::NoPr,
        PrStatus::ClosedNoMerge { .. } => PrAtHead::ClosedNoMerge,
        PrStatus::NoPr | PrStatus::Unknown => PrAtHead::Unknown,
    }
}

pub(crate) fn finished_pr_in_rows<'a>(
    rows: &'a [PrRowRest],
    slug: &str,
    head_slug: &str,
    branch: &str,
    tip: &str,
) -> Option<&'a PrRowRest> {
    if rows.len() >= 100 {
        return None;
    }
    let mut finished = None;
    for row in rows {
        if !row
            .base_full_name()
            .is_some_and(|base| base.eq_ignore_ascii_case(slug))
        {
            return None;
        }
        let head = row.head.as_ref()?;
        let head_repository = head
            .repo
            .as_ref()
            .and_then(|repo| repo.full_name.as_deref())?;
        if !head_repository.eq_ignore_ascii_case(head_slug) {
            continue;
        }
        if head.branch.as_deref() != Some(branch) {
            return None;
        }
        // A newer open PR on the same branch takes precedence over a historical merge.
        if !row.state.eq_ignore_ascii_case("closed") {
            return None;
        }
        let status =
            clean::classify_pr_row(&row.state, row.merged_at.as_deref(), row.closed_at.as_deref());
        if head.sha.as_deref() == Some(tip)
            && matches!(
                status,
                PrStatus::Merged { .. } | PrStatus::ClosedNoMerge { closed_at: Some(_) }
            )
        {
            finished.get_or_insert(row);
        }
    }
    finished
}

/// [`clean::select_pr_status`] over REST rows (empty ⇒ `NoPr`).
pub(crate) fn rows_status(rows: &[PrRowRest]) -> PrStatus {
    clean::select_pr_status(rows.iter().map(|row| {
        clean::classify_pr_row(
            row.state.as_str(),
            row.merged_at.as_deref(),
            row.closed_at.as_deref(),
        )
    }))
}

/// The owner of `repo_root`'s own repo (gh's base repo, `GH_REPO` /
/// `LOOM_REPO` ignored — W6), post-redirect.
///
/// From the canonical record when facts are on; the legacy
/// [`clean::repo_owner_rest`] call when they are off or the root is pinned to
/// legacy. `None` when neither can answer — callers keep their GraphQL
/// fallback.
#[must_use]
pub(crate) fn repo_owner(repo_root: &Path) -> Option<OwnerFact> {
    match facts::canonical(repo_root, GhRepoEnv::Ignore) {
        Lookup::Fact(f) => Some(OwnerFact::from_fact(f)),
        Lookup::Unavailable => None,
        Lookup::Legacy => clean::repo_owner_rest(repo_root).map(OwnerFact::legacy),
    }
}

/// Every row must target the canonical repo. A row that does not (or carries
/// no `base.repo`) casts doubt on the record and makes the answer unusable.
/// A fully matching answer refreshes the record for free.
fn rows_match(fact: &facts::Fact, rows: &[PrRowRest], sent_at: i64) -> bool {
    let canonical = fact.full_name();
    for row in rows {
        match row.base_full_name() {
            Some(full) if full.eq_ignore_ascii_case(&canonical) => {}
            seen => {
                if let Some(full) = seen {
                    facts::observe(&fact.host, &fact.configured_nwo, full, sent_at);
                }
                log::warn!(
                    "clean: a pulls row names base {} (head owner {}), not {canonical}; the PR \
                     status is unknown",
                    seen.unwrap_or("<none>"),
                    row.head_owner().unwrap_or("<none>")
                );
                return false;
            }
        }
    }
    if !rows.is_empty() {
        facts::observe(&fact.host, &fact.configured_nwo, &canonical, sent_at);
    }
    true
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// [`clean::check_pr_status_for_branch_rest`] for an owner from
/// [`repo_owner`]: the same call, plus row validation when the owner came
/// from a fact. An empty answer is `NoPr` here — for a decision that may act
/// on `NoPr`, use [`pr_status_confirmed`].
#[must_use]
pub(crate) fn pr_status_validated(repo_root: &Path, owner: &OwnerFact, branch: &str) -> PrStatus {
    let Some(fact) = owner.fact.as_ref() else {
        return clean::check_pr_status_for_branch_rest(repo_root, &owner.owner, branch);
    };
    let sent_at = unix_now();
    match fetch_pr_rows(repo_root, &owner.owner, branch, Some(fact)) {
        Ok(rows) if rows_match(fact, &rows, sent_at) => rows_status(&rows),
        Ok(_) => PrStatus::Unknown,
        Err(RowsError::Gone) => {
            facts::invalidate(repo_root, "pulls listing answered 404/410");
            PrStatus::Unknown
        }
        Err(RowsError::Failed) => PrStatus::Unknown,
    }
}

/// [`pr_status_validated`], with an owner-confirmed `NoPr`: an empty answer
/// built from a remembered owner is `NoPr` only when a forced re-read says
/// that owner is still current; otherwise (a different owner, or a failed
/// read) `Unknown`, which every reaper maps to a skip. For the reapers'
/// `pr_status` probes, inside their [`facts::PassScope`].
#[must_use]
pub(crate) fn pr_status_confirmed(repo_root: &Path, owner: &OwnerFact, branch: &str) -> PrStatus {
    let status = pr_status_validated(repo_root, owner, branch);
    if owner.fact.is_none() || !matches!(status, PrStatus::NoPr) {
        return status;
    }
    if facts::confirm_owner(repo_root, GhRepoEnv::Ignore, &owner.owner) {
        PrStatus::NoPr
    } else {
        PrStatus::Unknown
    }
}

#[cfg(test)]
mod private_clone_tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn finished_pr_lookup_sends_encoded_query_only_get() {
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("fake-gh");
        crate::exec_test_support::write_executable(
            &gh,
            r#"#!/bin/sh
set -eu
test "$#" -eq 4
test "$1" = api
test "$2" = --hostname
test "$3" = forge.example
test "$4" = 'repos/Owner/Repo/pulls?state=all&head=Owner%3Afeature%2Fa%26b%23c%2B%25d%3De&per_page=100'
test -z "${GH_REPO+x}"
printf '%s\n' '[{"state":"closed","closed_at":"2026-11-18T21:12:00Z","base":{"repo":{"full_name":"Owner/Repo"}},"head":{"ref":"feature/a&b#c+%d=e","sha":"abc","repo":{"full_name":"Owner/Repo"}}}]'
"#,
        );
        let request = finished_pr_request(
            dir.path(),
            "forge.example",
            "Owner/Repo",
            "Owner/Repo",
            "feature/a&b#c+%d=e",
        )
        .unwrap()
        .program(&gh);
        let output = crate::worktree_ops::gh::bounded_via(request).unwrap();
        assert!(output.status.success(), "{output:?}");
        let rows: Vec<PrRowRest> = serde_json::from_slice(&output.stdout).unwrap();
        assert!(finished_pr_in_rows(
            &rows,
            "Owner/Repo",
            "Owner/Repo",
            "feature/a&b#c+%d=e",
            "abc"
        )
        .is_some());
    }

    fn row(state: &str, repository: &str, branch: &str, tip: &str) -> Value {
        json!({
            "state": state,
            "head": {"ref": branch, "sha": tip, "repo": {"full_name": repository}},
            "base": {"repo": {"full_name": "Org/Repo"}},
        })
    }

    #[test]
    fn finished_pr_proves_exact_repository_branch_and_head() {
        let qualifies = |rows| {
            let rows: Vec<PrRowRest> = serde_json::from_value(rows).unwrap();
            finished_pr_in_rows(&rows, "org/repo", "org/repo", "topic", "abc").is_some()
        };
        let mut closed = row("closed", "Org/Repo", "topic", "abc");
        closed["closed_at"] = json!("2026-11-18T21:12:00Z");
        assert!(qualifies(json!([closed])));
        let mut merged = closed.clone();
        merged["merged_at"] = closed["closed_at"].clone();
        assert!(qualifies(json!([merged])));

        assert!(!qualifies(json!([])));
        assert!(!qualifies(json!([merged, row("open", "Org/Repo", "topic", "new-tip")])));
        for (field, value) in [
            ("/base/repo/full_name", "Org/Other"),
            ("/head/repo/full_name", "Org/Fork"),
            ("/head/ref", "different-topic"),
            ("/head/sha", "stale-tip"),
        ] {
            let mut wrong = merged.clone();
            *wrong.pointer_mut(field).unwrap() = json!(value);
            assert!(!qualifies(json!([wrong])), "{field}");
        }
        assert!(!qualifies(json!([row("closed", "Org/Repo", "topic", "abc")])));
        assert!(!qualifies(json!(vec![merged; 100])));
    }

    /// One PR as `GET repos/Org/Repo/pulls/42` answers it: merged, its head
    /// on a fork, its source branch already deleted. `edits` are JSON
    /// Pointer overrides applied to that answer.
    fn by_number(edits: &[(&str, Value)]) -> PrRowRest {
        let mut value = json!({
            "number": 42,
            "state": "closed",
            "merged_at": "2026-11-18T21:12:00Z",
            "closed_at": "2026-11-18T21:12:00Z",
            "head": {
                "ref": "feature/gone",
                "sha": "abc",
                "repo": {"full_name": "Org/Fork"}
            },
            "base": {"repo": {"full_name": "Org/Repo"}},
        });
        for (pointer, replacement) in edits {
            *value.pointer_mut(pointer).unwrap() = replacement.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    /// #17485: a Loom-managed detached review checkout's PR is evidence only
    /// for the repository and the commit asked about. Neither the branch —
    /// gone after a merge, or deleted — nor the fork the head lives on is
    /// consulted: the number is the PR's identity, the base is its scope,
    /// and the head SHA is the checkout's.
    #[test]
    fn a_pr_read_by_number_proves_its_repository_and_its_exact_head() {
        let merged_at = "2026-11-18T21:12:00Z".to_owned();
        assert_eq!(
            pr_by_number_in_row(&by_number(&[]), "org/repo", 42, "abc"),
            PrAtHead::Merged(merged_at)
        );
        // A merge at another commit is no merge at this checkout's tip.
        assert_eq!(
            pr_by_number_in_row(&by_number(&[]), "org/repo", 42, "moved-on"),
            PrAtHead::NoPr
        );
        // Still open, or closed without merging: not this pass's to remove.
        for (edits, want) in [
            (
                &[
                    ("/state", json!("open")),
                    ("/merged_at", json!(null)),
                    ("/closed_at", json!(null)),
                ][..],
                PrAtHead::Open,
            ),
            (&[("/merged_at", json!(null))][..], PrAtHead::ClosedNoMerge),
        ] {
            assert_eq!(pr_by_number_in_row(&by_number(edits), "org/repo", 42, "abc"), want);
        }
        // Not the PR asked for, not this repository's, or unreadable: the
        // record is no evidence, whatever the checkout's path or marker
        // claimed. (The merge time is cleared with the odd state, since the
        // classifier reads a merge time as merged whatever the state says.)
        for edits in [
            &[("/number", json!(43))][..],
            &[("/number", json!(null))][..],
            &[("/base/repo/full_name", json!("Org/Other"))][..],
            &[("/base/repo/full_name", json!(null))][..],
            &[("/head", json!(null))][..],
            &[("/state", json!("draft")), ("/merged_at", json!(null))][..],
        ] {
            let row = by_number(edits);
            assert_eq!(
                pr_by_number_in_row(&row, "org/repo", 42, "abc"),
                PrAtHead::Unknown,
                "{edits:?}"
            );
        }
    }

    /// #17485: the read is one `GET` of the PR's own path under the clone's
    /// credential scope — no branch anywhere in it, `GH_REPO` stripped.
    #[test]
    fn a_pr_read_by_number_sends_one_encoded_get() {
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("fake-gh");
        crate::exec_test_support::write_executable(
            &gh,
            r#"#!/bin/sh
set -eu
test "$#" -eq 4
test "$1" = api
test "$2" = --hostname
test "$3" = forge.example
test "$4" = 'repos/Owner/Repo/pulls/17406'
test -z "${GH_REPO+x}"
printf '%s\n' '{"number":17406,"state":"closed","merged_at":"2026-12-16T10:00:00Z","closed_at":"2026-12-16T10:00:00Z","head":{"ref":"feature/gone","sha":"abc","repo":{"full_name":"Owner/Repo"}},"base":{"repo":{"full_name":"Owner/Repo"}}}'
"#,
        );
        let request = pr_number_request(dir.path(), "forge.example", "Owner/Repo", 17_406)
            .unwrap()
            .program(&gh);
        let output = super::super::gh::bounded_via(request).unwrap();
        assert!(output.status.success(), "{output:?}");
        let row: PrRowRest = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            pr_by_number_in_row(&row, "Owner/Repo", 17_406, "abc"),
            PrAtHead::Merged("2026-12-16T10:00:00Z".into())
        );
    }
}
