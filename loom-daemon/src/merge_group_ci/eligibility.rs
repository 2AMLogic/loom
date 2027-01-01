//! Merge-queue pilot eligibility: may this repository run Loom's queue mode?
//!
//! Read-only by construction. [`evaluate`] is a pure function over
//! [`RepoFacts`] plus the parsed workflows; [`probe`] gathers those facts with
//! `GET` reads only (`repos/{nwo}` and `repos/{nwo}/rules/branches/{branch}`),
//! through the counted [`GhInvocation`] facade with [`AccessIntent::Read`].
//! Nothing here enqueues, edits a ruleset, or changes branch protection —
//! enabling a queue is a protected-settings change that needs a named human
//! (#10257).
//!
//! Every prerequisite fails closed: a fact that could not be read is a named
//! failure (`*_UNKNOWN`), never a pass, so an unreadable repository can never
//! come out "eligible".
//!
//! Pilot rules must require [`REQUIRED_CHECK_CONTEXT`] and bind it to the
//! external writer App ([`Source`]): a `merge_group` workflow is the merge
//! group's own file, so a queued PR can edit it, and a context listed by name
//! alone is satisfied by a status from any source (#16590). No Actions job is
//! asked to publish it; one that still does fails the prerequisite.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::audit::{self, AuditReport, Code};
use super::workflow::Workflow;
use crate::cmd_out::{decode_json, Query};
use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
use crate::forge_merge_queue::status_route;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// One active rule on the branch (`GET repos/{nwo}/rules/branches/{branch}`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Rule {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ruleset_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Json>,
}

/// Everything the verdict depends on, as read from the forge. `None` always
/// means "could not be determined", never "absent".
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct RepoFacts {
    #[serde(default)]
    pub repository: Option<String>,
    /// `owner.type`: `Organization` or `User`.
    #[serde(default)]
    pub owner_type: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    /// Whether this credential can push (needed to enqueue). `None` when the
    /// `permissions` object was not visible.
    #[serde(default)]
    pub can_push: Option<bool>,
    /// The effective active rules on `branch`. `None` when unreadable.
    #[serde(default)]
    pub rules: Option<Vec<Rule>>,
    /// The `statuses` permission (`read`, `write`, `none`) of the writer App's
    /// installation on the owner. `None` when no writer App is configured or
    /// its installation could not be read; then the prerequisite is not
    /// evaluated, because `repos/{nwo}.permissions` says nothing for an App
    /// token (see [`Perms::can_push`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_statuses: Option<String>,
    /// `statusCommand` when `forge.mergeQueue.statusCommand` is configured:
    /// the status posts go through it, so the writer App's `statuses`
    /// permission is not a prerequisite (#12679). Absent means the writer posts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_route: Option<String>,
    /// Why the configured status command is unusable: a malformed setting or
    /// a refused `--dry-run` probe. Only set with `status_route`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_command_error: Option<String>,
    /// The GitHub App ID of the external writer for the owner (`forge.githubApp`,
    /// or the `forge.identities.writers[]` entry whose `owners` names it): the
    /// identity the queue-mode daemon posts `loom/merge-authorization` as, so
    /// the App the rules must bind that context to. `None` when no writer is
    /// configured, the roster could not be read, or the broker route lacks an
    /// independently enrolled `forge.mergeQueue.statusCommandAppId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_app_id: Option<String>,
}

/// Who may satisfy one required status-check context, per its rule entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Only this GitHub App's status or check run satisfies the rule
    /// (`integration_id`).
    App(u64),
    /// The entry names no App, so GitHub accepts the context from any source.
    Any,
    /// The entry's `integration_id` is not an App ID: an unresolved
    /// desired-state placeholder. It binds nothing.
    Unresolved(String),
}

impl Source {
    pub(super) fn of(entry: &Json) -> Self {
        match entry.get("integration_id") {
            None | Some(Json::Null) => Source::Any,
            Some(Json::String(raw)) => Source::Unresolved(raw.clone()),
            Some(v) => match v.as_u64() {
                Some(id) if id > 0 => Source::App(id),
                _ => Source::Unresolved(v.to_string()),
            },
        }
    }
}

/// [`RepoFacts::status_route`] when a status command is configured.
pub const ROUTE_STATUS_COMMAND: &str = "statusCommand";

/// A failed prerequisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Prereq {
    /// GitHub documents merge queues for organization-owned repositories.
    OwnerNotOrganization,
    OwnerTypeUnknown,
    PermissionUnknown,
    InsufficientPermission,
    MergeQueueUnknown,
    NoMergeQueueRule,
    NoRequiredChecks,
    MissingRequiredSuite,
    RequiredSuiteUncovered,
    WorkflowNotQualified,
    /// The writer App's installation has `statuses` below `write`, so the
    /// handoff could not post the `loom/merge-authorization` head status.
    WriterCannotPostStatuses,
    /// `forge.mergeQueue.statusCommand` is set but malformed or refused its
    /// `--dry-run` probe, so the handoff could not post the head status.
    StatusCommandRefused,
    /// The authorization entry is absent or lacks a concrete GitHub App ID.
    AuthorizationSourceUnbound,
    /// The rules bind `loom/merge-authorization` to a GitHub App other than
    /// the external writer, whose status could then never satisfy them.
    AuthorizationSourceMismatch,
    /// The App the `loom/merge-authorization` binding must name could not be
    /// determined, so the binding cannot be checked.
    AuthorizationSourceUnknown,
    /// A workflow still publishes `loom/merge-authorization` from Actions.
    /// Only the external writer may.
    ActionsAuthorizationPublisher,
}

impl Prereq {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Prereq::OwnerNotOrganization => "OWNER_NOT_ORGANIZATION",
            Prereq::OwnerTypeUnknown => "OWNER_TYPE_UNKNOWN",
            Prereq::PermissionUnknown => "PERMISSION_UNKNOWN",
            Prereq::InsufficientPermission => "INSUFFICIENT_PERMISSION",
            Prereq::MergeQueueUnknown => "MERGE_QUEUE_UNKNOWN",
            Prereq::NoMergeQueueRule => "NO_MERGE_QUEUE_RULE",
            Prereq::NoRequiredChecks => "NO_REQUIRED_CHECKS",
            Prereq::MissingRequiredSuite => "MISSING_REQUIRED_SUITE",
            Prereq::RequiredSuiteUncovered => "REQUIRED_SUITE_UNCOVERED",
            Prereq::WorkflowNotQualified => "WORKFLOW_NOT_QUALIFIED",
            Prereq::WriterCannotPostStatuses => "WRITER_CANNOT_POST_STATUSES",
            Prereq::StatusCommandRefused => "STATUS_COMMAND_REFUSED",
            Prereq::AuthorizationSourceUnbound => "AUTHORIZATION_SOURCE_UNBOUND",
            Prereq::AuthorizationSourceMismatch => "AUTHORIZATION_SOURCE_MISMATCH",
            Prereq::AuthorizationSourceUnknown => "AUTHORIZATION_SOURCE_UNKNOWN",
            Prereq::ActionsAuthorizationPublisher => "ACTIONS_AUTHORIZATION_PUBLISHER",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    pub prereq: Prereq,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Eligibility {
    pub eligible: bool,
    pub facts: RepoFacts,
    /// Required status-check contexts from the branch's rules.
    pub required_checks: Vec<String>,
    /// The GitHub App the rules bind `loom/merge-authorization` to, when that
    /// context is required and every entry for it names the external writer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_source: Option<u64>,
    /// The `merge_queue` rule's parameters, when one is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_queue: Option<Json>,
    pub failures: Vec<Failure>,
    pub audit: AuditReport,
}

/// Every required check and its publisher. A partial list cannot prove
/// that all required checks passed, even alongside a complete second rule.
pub(crate) fn required_sources(rules: &[Rule]) -> Option<Vec<(String, Source)>> {
    let mut sources = Vec::new();
    for rule in rules.iter().filter(|r| r.kind == "required_status_checks") {
        let checks = rule
            .parameters
            .as_ref()?
            .get("required_status_checks")?
            .as_array()?;
        if checks.is_empty() {
            return None;
        }
        for entry in checks {
            let context = entry.get("context")?.as_str()?;
            if context.trim().is_empty() {
                return None;
            }
            sources.push((context.to_string(), Source::of(entry)));
        }
    }
    Some(sources)
}

fn required_contexts(sources: &[(String, Source)]) -> Vec<String> {
    let mut out: Vec<String> = sources.iter().map(|(c, _)| c.clone()).collect();
    out.sort();
    out.dedup();
    out
}

/// The GitHub App the rules bind [`REQUIRED_CHECK_CONTEXT`] to, when that is
/// the external writer (`writer_app_id`). Pure.
///
/// Every entry for the context must name the writer. One with no App accepts
/// a status from any source, and one bound to another App can never be
/// satisfied by the writer, so either leaves the queue unenforced or stalled.
///
/// # Errors
///
/// The first entry that does not name the writer, as a named prerequisite
/// with its remedy.
fn authorization_binding(
    sources: &[(String, Source)],
    writer_app_id: Option<&str>,
) -> Result<u64, (Prereq, String)> {
    let context = REQUIRED_CHECK_CONTEXT;
    let writer = writer_app_id
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id > 0);
    let mut bound = None;
    for (entry, source) in sources {
        if entry != context {
            continue;
        }
        match (source, writer) {
            (Source::App(id), Some(writer)) if *id == writer => bound = Some(*id),
            (Source::App(id), Some(writer)) => {
                return Err((
                    Prereq::AuthorizationSourceMismatch,
                    format!("required commit status `{context}` is bound to GitHub App {id}, but the external writer configured for this owner is App {writer}, so a status the writer posts can never satisfy it (bind the context to App {writer})"),
                ));
            }
            (Source::App(_), None) => {
                return Err((
                    Prereq::AuthorizationSourceUnknown,
                    format!("required commit status `{context}` is bound to a GitHub App, but the publisher is unknown; verify the owner's writer configuration or enroll the broker's App ID at `forge.mergeQueue.statusCommandAppId` in the target's trusted configuration"),
                ));
            }
            (Source::Unresolved(raw), _) => {
                return Err((
                    Prereq::AuthorizationSourceUnbound,
                    format!("required commit status `{context}` has `integration_id: {raw:?}`, which is not a GitHub App ID; resolve it to the external writer's App ID before applying the ruleset"),
                ));
            }
            (Source::Any, _) => {
                return Err((
                    Prereq::AuthorizationSourceUnbound,
                    format!("required commit status `{context}` is bound to no GitHub App (`integration_id`), so a status from any source would satisfy it, a queued PR's own workflow included; bind the context to the external writer's App ID"),
                ));
            }
        }
    }
    bound.ok_or_else(|| {
        (
            Prereq::AuthorizationSourceUnbound,
            format!(
                "the rules on the branch carry no entry for required commit status `{context}`"
            ),
        )
    })
}

/// Decide eligibility from facts alone. Pure: no I/O, no forge access.
#[must_use]
pub fn evaluate(
    facts: &RepoFacts,
    workflows: &[Workflow],
    unparseable: &[(String, String)],
) -> Eligibility {
    let mut failures = Vec::new();
    let mut fail = |prereq: Prereq, detail: String| failures.push(Failure { prereq, detail });

    match facts.owner_type.as_deref() {
        Some("Organization") => {}
        Some(other) => fail(
            Prereq::OwnerNotOrganization,
            format!("owner type is `{other}`; GitHub's merge queue is documented for organization-owned repositories, so this repository cannot pilot queue mode (transferring it needs operator authorization)"),
        ),
        None => fail(
            Prereq::OwnerTypeUnknown,
            "the repository owner's type could not be read".to_string(),
        ),
    }
    match facts.can_push {
        Some(true) => {}
        Some(false) => fail(
            Prereq::InsufficientPermission,
            "this credential cannot push to the repository, so it could not enqueue".to_string(),
        ),
        None => fail(
            Prereq::PermissionUnknown,
            "this credential's repository permissions are not visible; treated as not eligible"
                .to_string(),
        ),
    }
    if facts.status_route.as_deref() == Some(ROUTE_STATUS_COMMAND) {
        if let Some(why) = &facts.status_command_error {
            fail(
                Prereq::StatusCommandRefused,
                format!("`forge.mergeQueue.statusCommand` cannot post the `loom/merge-authorization` status: {why}"),
            );
        }
    } else if let Some(level) = facts.writer_statuses.as_deref().filter(|l| *l != "write") {
        fail(
            Prereq::WriterCannotPostStatuses,
            format!("the writer App's installation has `statuses: {level}`; queue handoff posts the `loom/merge-authorization` commit status and needs `statuses: write` (granting it is an App permission change that needs operator authorization)"),
        );
    }
    let branch = facts.branch.as_deref().unwrap_or("the default branch");
    let (merge_queue, required, sources) = match &facts.rules {
        None => {
            fail(
                Prereq::MergeQueueUnknown,
                format!("the active rules on {branch} could not be read; whether a merge queue is configured is unknown"),
            );
            (None, Vec::new(), Vec::new())
        }
        Some(rules) => {
            let mq = rules.iter().find(|r| r.kind == "merge_queue");
            if mq.is_none() {
                fail(
                    Prereq::NoMergeQueueRule,
                    format!("no active `merge_queue` rule on {branch} (adding one is a ruleset change that needs operator authorization)"),
                );
            }
            let sources = required_sources(rules).unwrap_or_else(|| {
                fail(
                    Prereq::MergeQueueUnknown,
                    format!("incomplete required_status_checks rule on {branch}"),
                );
                Vec::new()
            });
            let req = required_contexts(&sources);
            if req.iter().all(|c| c == REQUIRED_CHECK_CONTEXT) {
                fail(
                    Prereq::NoRequiredChecks,
                    format!("no required CI checks on {branch}; a queue needs a test check on the combined tree"),
                );
            }
            (mq.map(|r| r.parameters.clone().unwrap_or(Json::Null)), req, sources)
        }
    };

    let mut suites = required.clone();
    suites.retain(|c| c != REQUIRED_CHECK_CONTEXT);
    let mut authorization_source = None;
    if facts.rules.is_some() {
        // The external writer is the only publisher: the rule must name it,
        // and no workflow may hold the authority to post the context.
        match authorization_binding(&sources, facts.writer_app_id.as_deref()) {
            Ok(app) => authorization_source = Some(app),
            Err((prereq, detail)) => fail(prereq, detail),
        }
    }
    if let Some(publisher) = super::authorization_status::producer(workflows) {
        fail(
            Prereq::ActionsAuthorizationPublisher,
            format!("workflow `{publisher}` runs `forge merge-queue group-check` from Actions with `statuses: write`; only the external writer may publish `{REQUIRED_CHECK_CONTEXT}`, so remove that step and the permission"),
        );
    }
    let report = audit::audit(workflows, unparseable, &suites);
    for f in &report.findings {
        let prereq = match f.code {
            Code::MissingRequiredSuite => Prereq::MissingRequiredSuite,
            Code::RequiredSuiteUncovered => Prereq::RequiredSuiteUncovered,
            _ => Prereq::WorkflowNotQualified,
        };
        fail(prereq, f.to_string());
    }

    Eligibility {
        eligible: failures.is_empty(),
        facts: facts.clone(),
        required_checks: required,
        authorization_source,
        merge_queue,
        failures,
        audit: report,
    }
}

#[derive(Debug, Deserialize)]
struct RepoView {
    #[serde(default)]
    owner: Option<Owner>,
    #[serde(default)]
    default_branch: Option<String>,
    #[serde(default)]
    permissions: Option<Perms>,
}

#[derive(Debug, Deserialize)]
struct Owner {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Perms {
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    maintain: bool,
    #[serde(default)]
    push: bool,
    #[serde(default)]
    pull: bool,
}

impl Perms {
    /// Whether this credential can push, when the object says anything.
    ///
    /// A GitHub App installation token (`ghs_…`) gets an all-`false`
    /// `permissions` object, `pull` included, even on a repository it just
    /// read. All-false therefore means "not reported", not "denied".
    fn can_push(&self) -> Option<bool> {
        let any = self.admin || self.maintain || self.push || self.pull;
        any.then_some(self.push || self.maintain || self.admin)
    }
}

/// One counted, read-only `GET` through the gh facade. Pinned to the
/// writer (W4-C): a repository's `permissions` and merge settings depend on
/// who asks, and these reads decide whether the writer can act.
fn get(gh: &str, root: &Path, path: &str) -> crate::cmd_out::CmdOutcome {
    GhInvocation::new(
        Operation::new("merge_group_ci.read"),
        AccessIntent::Read,
        GhTarget::None,
        PROBE_TIMEOUT,
    )
    .writer_identity()
    .program(gh)
    .current_dir(root)
    .args(["api", "--method", "GET", path])
    .run()
}

/// The `statuses` level of the installation of the App `app_id` / `slug` in an
/// `GET /orgs/{org}/installations` body (`{"installations":[{"app_id",
/// "app_slug","permissions":{"statuses":"read"}}]}`). A listed installation
/// without a `statuses` key has no access (`none`). `None` when the App is not
/// listed or the body is not that shape. Pure.
#[must_use]
pub fn installation_statuses(body: &Json, app_id: &str, slug: Option<&str>) -> Option<String> {
    let found = body.get("installations")?.as_array()?.iter().find(|i| {
        let id = i
            .get("app_id")
            .map(|v| v.to_string().trim_matches('"').to_string());
        id.as_deref() == Some(app_id)
            || slug.is_some_and(|s| i.get("app_slug").and_then(Json::as_str) == Some(s))
    })?;
    let level = found
        .get("permissions")
        .and_then(|p| p.get("statuses"))
        .and_then(Json::as_str)
        .unwrap_or("none");
    Some(level.to_string())
}

/// The writer App's `statuses` level on `owner` ([`installation_statuses`]),
/// read from the org's installations, not `repos/{nwo}.permissions`. `None`
/// when no writer App is configured for `owner` or the read failed.
#[must_use]
pub fn writer_statuses(gh: &str, root: &std::path::Path, owner: &str) -> Option<String> {
    let roster = crate::forge_identity::cached(root);
    let writer = crate::forge_identity::writer_for_owner(&roster, owner)?;
    match decode_json::<Json, _>(
        get(gh, root, &format!("orgs/{owner}/installations?per_page=100")),
        |_| false,
    ) {
        Query::Populated(body) => {
            installation_statuses(&body, &writer.app_id, writer.slug.as_deref())
        }
        _ => None,
    }
}

/// The App ID of the external writer for `owner` ([`crate::forge_identity::writer_for_owner`]),
/// or `None` when no writer is configured for it.
#[must_use]
pub fn writer_app_id(roster: &crate::forge_identity::Roster, owner: &str) -> Option<String> {
    crate::forge_identity::writer_for_owner(roster, owner).map(|w| w.app_id.clone())
}

/// Gather [`RepoFacts`] with read-only API calls. Any read that fails leaves
/// its fact `None`, which [`evaluate`] reports as a named unknown.
#[must_use]
pub fn probe(gh: &str, nwo: &str, branch: Option<&str>) -> RepoFacts {
    // The workflow audit can point at a candidate checkout. Only the daemon's
    // invocation root and target registry may select an executable status route.
    let root = std::env::current_dir().unwrap_or_default();
    probe_with_registry(gh, &root, nwo, branch, status_route::default_registered_roots().as_deref())
}

pub(super) fn probe_with_registry(
    gh: &str,
    root: &Path,
    nwo: &str,
    branch: Option<&str>,
    registered: Option<&[PathBuf]>,
) -> RepoFacts {
    let route = status_route::resolve_with(root, nwo, registered);
    let command_root = route.trusted_root.as_deref().unwrap_or(root);
    let mut facts = RepoFacts {
        repository: Some(nwo.to_string()),
        ..RepoFacts::default()
    };
    let view =
        match decode_json::<RepoView, _>(get(gh, command_root, &format!("repos/{nwo}")), |_| false)
        {
            Query::Populated(v) => Some(v),
            _ => None,
        };
    if let Some(v) = &view {
        facts.owner_type = v.owner.as_ref().and_then(|o| o.kind.clone());
        facts.can_push = v.permissions.as_ref().and_then(Perms::can_push);
    }
    if let Some((owner, _)) = nwo.split_once('/') {
        facts.writer_app_id = route.publisher_app_id(owner).map(|id| id.to_string());
    }
    match route.command {
        Ok(None) => {
            if let Some((owner, _)) = nwo.split_once('/') {
                facts.writer_statuses = writer_statuses(gh, command_root, owner);
            }
        }
        // Posts go through the command, so neither the writer App's permission
        // nor its identity decides what the ruleset must bind the context to.
        Ok(Some(cmd)) => {
            facts.status_route = Some(ROUTE_STATUS_COMMAND.to_string());
            facts.status_command_error = cmd.probe(command_root, nwo, REQUIRED_CHECK_CONTEXT).err();
        }
        Err(e) => {
            facts.status_route = Some(ROUTE_STATUS_COMMAND.to_string());
            facts.status_command_error = Some(e);
        }
    }
    facts.branch = branch
        .map(str::to_string)
        .or_else(|| view.and_then(|v| v.default_branch))
        .filter(|b| !b.is_empty());
    if let Some(b) = &facts.branch {
        facts.rules = match decode_json::<Vec<Rule>, _>(
            get(gh, command_root, &format!("repos/{nwo}/rules/branches/{b}?per_page=100")),
            |_| false,
        ) {
            Query::Populated(r) => Some(r),
            // An empty body is not "no rules": fail closed to unknown.
            _ => None,
        };
    }
    facts
}

/// [`probe`] with the ambient `gh` binary, resolving the repository from the
/// supplied checkout's remote when `nwo` is not given.
///
/// # Errors
///
/// When no repository was given and none can be resolved here.
pub fn probe_ambient(
    workflow_root: &Path,
    nwo: Option<&str>,
    branch: Option<&str>,
) -> Result<RepoFacts, String> {
    let gh = crate::forge_cmd::gh_bin();
    let nwo = nwo
        .map(str::to_string)
        .or_else(|| crate::forge_cmd::repo_nwo_in(&gh, Some(workflow_root)))
        .ok_or_else(|| "no repository given and none resolvable here (pass --repo)".to_string())?;
    Ok(probe(&gh, &nwo, branch))
}
