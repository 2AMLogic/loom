//! Who may be a member of a merge batch (ADR-0029 §4), decided from facts the
//! caller read fresh.
//!
//! Every fact is optional and an absent one admits nothing. A refusal says
//! whether it is **confirmed** ([`Ineligible::Excluded`]) or only **not
//! established** ([`Ineligible::Unknown`]): a landing gate aborts a batch on the
//! first and waits on the second (§6, "unknown is not permission").

use crate::claim_reconciliation::{verdict_marker_regex, VerdictKind, VERDICT_HOLD_LABELS};
use crate::merge_pr::checks_failure::required::{self, Status, Verdict};
use crate::merge_pr::consolidate;
use crate::merge_pr::labels;
use crate::merge_pr::sequence;
use crate::merge_pr::stale_checks::CheckRun;

use super::git::is_oid;

/// Labels that keep a PR out whatever else it carries: every hold, claim,
/// contradicting verdict, repair route and reservation. The registry's own
/// contradiction set ([`labels::contradiction`]) applies on top.
const EXCLUDING_LABELS: [&str; 11] = [
    "loom:changes-requested",
    "loom:review-requested",
    "loom:ci-failure",
    "loom:merge-conflict",
    "loom:reviewing",
    "loom:treating",
    "loom:building",
    "loom:curating",
    "loom:evaluating",
    "loom:abort",
    labels::SEQUENCED,
];

/// One PR comment, with whether its author is trusted
/// ([`crate::comment_trust::TrustPolicy`], which the caller applies). An
/// untrusted comment is prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub body: String,
    pub trusted: bool,
}

/// The PR object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullFacts {
    pub open: bool,
    pub draft: bool,
    pub head: String,
    pub head_ref: String,
    pub base_ref: String,
    /// The head branch lives in the repository itself, not in a fork.
    pub same_repository: bool,
    /// Already in a merge queue; `None` when not read.
    pub queued: Option<bool>,
    /// Stacked on another open PR; `None` when not read.
    pub stacked: Option<bool>,
    pub labels: Vec<String>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    /// Where a renamed file came from.
    pub previous_path: Option<String>,
}

/// The PR's full file list, as read at `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    pub head: String,
    /// The PR object's `changed_files`: the list must be this long.
    pub changed_files: Option<usize>,
    pub files: Vec<ChangedFile>,
}

/// The required status checks and what `head` reports for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckFacts {
    pub head: String,
    pub required: Vec<String>,
    pub runs: Vec<CheckRun>,
    pub statuses: Vec<Status>,
}

/// The Champion criteria that need their own evaluator, at `head`.
/// `Some(true)`: the criterion would not stop this PR merging alone.
/// `Some(false)`: it would. `None`: not evaluated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Criteria {
    pub head: String,
    pub mergeable: Option<bool>,
    pub recency: Option<bool>,
    pub merge_risk: Option<bool>,
    pub critical_files: Option<bool>,
    /// The kept-set gate ([`crate::merge_pr::kept_set`]).
    pub protected_files: Option<bool>,
    pub ratification: Option<bool>,
    pub release_hold: Option<bool>,
}

/// One PR's facts, each from a fresh read. `None` is "not read".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFacts {
    pub number: u32,
    pub pull: Option<PullFacts>,
    pub comments: Option<Vec<Comment>>,
    pub files: Option<FileFacts>,
    pub checks: Option<CheckFacts>,
    pub criteria: Option<Criteria>,
    /// A Champion step other than this one holds the PR's live merge claim
    /// (`defaults/docs/lease-record.md`, `step=champion_merge`). It may be
    /// past its label read already. `None` when not read.
    pub merge_claimed: Option<bool>,
}

/// Why a PR may not be a member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ineligible {
    /// A fact says no.
    Excluded(String),
    /// A fact is missing, stale or unreadable.
    Unknown(String),
}

/// The required contexts a PR must already satisfy to be handed to the merge
/// queue. The handoff itself posts `loom/merge-authorization`, so on an
/// approved PR it is normally absent or pending, and that says nothing against
/// the PR. A red one does: it is a refused or revoked authorization, and it
/// stays required, as does every other context.
#[must_use]
pub fn before_handoff(
    mut required: Vec<String>,
    runs: &[CheckRun],
    statuses: &[Status],
) -> Vec<String> {
    let context = crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
    let only = [context.to_string()];
    if matches!(required::assess(&only, runs, statuses, &[], &[]), Verdict::Hold { .. }) {
        required.retain(|c| c != context);
    }
    required
}

/// Whether `path` is a workflow file, which no batch may change.
#[must_use]
pub fn is_workflow_path(path: &str) -> bool {
    path.starts_with(".github/workflows/")
}

/// The first confirmed exclusion and the first unknown: a confirmed one wins,
/// whatever order the facts are looked at in.
#[derive(Default)]
struct Findings {
    excluded: Option<String>,
    unknown: Option<String>,
}

impl Findings {
    fn exclude(&mut self, why: impl Into<String>) {
        self.excluded.get_or_insert_with(|| why.into());
    }

    fn unknown(&mut self, why: impl Into<String>) {
        self.unknown.get_or_insert_with(|| why.into());
    }

    /// `true` excludes; `None` is unknown.
    fn refuse_if(&mut self, fact: Option<bool>, why: &str) {
        match fact {
            Some(false) => {}
            Some(true) => self.exclude(why),
            None => self.unknown(format!("not read: whether {why}")),
        }
    }
}

/// Every §4 condition. `Ok` is the head the PR is eligible at.
///
/// `own_batch` is the batch being verified: its own reservation on a member is
/// expected, so it does not exclude. Selection passes `None`.
///
/// # Errors
///
/// The PR may not be a member, or that it may could not be established.
pub fn check(
    facts: &PrFacts,
    default_branch: &str,
    own_batch: Option<&str>,
) -> Result<String, Ineligible> {
    let Some(pull) = &facts.pull else {
        return Err(Ineligible::Unknown("the PR was not read".into()));
    };
    let head = pull.head.as_str();
    if !is_oid(head) {
        return Err(Ineligible::Unknown(format!("`{head}` is not a head SHA")));
    }
    let trusted: Option<Vec<String>> = facts.comments.as_ref().map(|all| {
        all.iter()
            .filter(|c| c.trusted)
            .map(|c| c.body.clone())
            .collect()
    });
    let mut f = Findings::default();
    check_pull(&mut f, pull, default_branch);
    check_labels(&mut f, pull, trusted.as_deref(), own_batch);
    // A member already reserved is refused by the merge gate itself, so a
    // later claim on it takes nothing. Selection has no such protection.
    if own_batch.is_none() {
        f.refuse_if(facts.merge_claimed, "another merge step holds its claim");
    }
    match &trusted {
        Some(bodies) => check_approval(&mut f, bodies, head),
        None => f.unknown("the comments were not read"),
    }
    match &facts.checks {
        Some(checks) if checks.head == head => check_checks(&mut f, checks),
        Some(_) => f.unknown("the check evidence is for another head"),
        None => f.unknown("the required checks were not read"),
    }
    match &facts.files {
        Some(files) if files.head == head => check_files(&mut f, files),
        Some(_) => f.unknown("the file list is for another head"),
        None => f.unknown("the file list was not read"),
    }
    match &facts.criteria {
        Some(criteria) if criteria.head == head => check_criteria(&mut f, criteria),
        Some(_) => f.unknown("the Champion criteria are for another head"),
        None => f.unknown("the Champion criteria were not evaluated"),
    }
    match (f.excluded, f.unknown) {
        (Some(why), _) => Err(Ineligible::Excluded(why)),
        (None, Some(why)) => Err(Ineligible::Unknown(why)),
        (None, None) => Ok(head.to_string()),
    }
}

fn check_pull(f: &mut Findings, pull: &PullFacts, default_branch: &str) {
    if !pull.open {
        f.exclude("the PR is not open");
    }
    if pull.draft {
        f.exclude("the PR is a draft");
    }
    if pull.base_ref != default_branch {
        f.exclude(format!("the PR targets `{}`, not the default branch", pull.base_ref));
    }
    if !pull.same_repository {
        f.exclude("the head branch is in another repository");
    }
    f.refuse_if(pull.queued, "it is already queued");
    f.refuse_if(pull.stacked, "it is stacked");
    let candidate = [super::BRANCH_NAMESPACE, consolidate::BRANCH_NAMESPACE]
        .iter()
        .any(|ns| {
            pull.head_ref
                .strip_prefix(ns)
                .is_some_and(|rest| rest.starts_with('/'))
        });
    if candidate || consolidate::parse_mapping(&pull.body).is_some() {
        f.exclude("the PR is itself a candidate");
    }
}

fn check_labels(
    f: &mut Findings,
    pull: &PullFacts,
    trusted: Option<&[String]>,
    own_batch: Option<&str>,
) {
    let reserved = pull.labels.iter().any(|l| l == labels::SEQUENCED);
    // Is the one reservation on the PR this batch's own, at this head?
    let own = reserved
        && own_batch.is_some_and(|batch| match trusted {
            Some(bodies) => sequence::parse_live(bodies)
                .is_some_and(|m| m.plan == batch && m.follower_head == pull.head),
            None => {
                f.unknown("the reservation's marker was not read");
                true
            }
        });
    let carried: Vec<&str> = pull
        .labels
        .iter()
        .map(|l| l.trim())
        .filter(|l| !(own && *l == labels::SEQUENCED))
        .collect();
    if !carried.contains(&"loom:pr") {
        f.exclude("the PR does not carry `loom:pr`");
    }
    let excluding = |l: &str| {
        EXCLUDING_LABELS.contains(&l)
            || VERDICT_HOLD_LABELS.contains(&l)
            || l == crate::work_finder::FROZEN_LABEL
    };
    if let Some(label) = carried.iter().find(|l| excluding(l)) {
        f.exclude(format!("the PR carries `{label}`"));
    }
    if let Some(label) = labels::contradiction(&carried.join("\n")) {
        f.exclude(format!("the PR carries `{label}`"));
    }
}

/// The newest trusted verdict of either kind must approve this head. The label
/// alone is never enough.
fn check_approval(f: &mut Findings, trusted: &[String], head: &str) {
    let (Some(approved), Some(rejected)) = (
        verdict_marker_regex(VerdictKind::Approved),
        verdict_marker_regex(VerdictKind::ChangesRequested),
    ) else {
        f.unknown("the verdict marker pattern did not compile");
        return;
    };
    for body in trusted.iter().rev() {
        let yes = approved.captures_iter(body).last();
        let no = rejected.captures_iter(body).last();
        let at =
            |c: &Option<regex::Captures<'_>>| c.as_ref().and_then(|c| c.get(0)).map(|m| m.start());
        if at(&no) > at(&yes) {
            f.exclude("the newest trusted verdict requests changes");
            return;
        }
        if let Some(yes) = yes {
            if !head.starts_with(&yes[1]) {
                f.exclude("the newest trusted approval is for another head");
            }
            return;
        }
    }
    f.exclude("no trusted approval names this head");
}

fn check_checks(f: &mut Findings, checks: &CheckFacts) {
    match required::assess(&checks.required, &checks.runs, &checks.statuses, &[], &[]) {
        Verdict::Clean => {}
        Verdict::Refuse { red, .. } => {
            f.exclude(format!("required checks failed: {}", required::list(&red)));
        }
        Verdict::Hold { waiting, .. } => {
            f.unknown(format!("required checks are not green: {}", required::list(&waiting)));
        }
        // No override is passed, so this cannot be reached; it admits nothing.
        Verdict::Bypassed(_) => f.unknown("a required check was bypassed"),
    }
}

fn check_files(f: &mut Findings, files: &FileFacts) {
    let workflow = files
        .files
        .iter()
        .flat_map(|c| std::iter::once(&c.path).chain(c.previous_path.as_ref()))
        .find(|p| is_workflow_path(p));
    if let Some(path) = workflow {
        f.exclude(format!("the PR changes a workflow: `{path}`"));
    }
    if files.changed_files != Some(files.files.len()) {
        f.unknown("the file list is incomplete");
    }
}

fn check_criteria(f: &mut Findings, c: &Criteria) {
    for (name, passed) in [
        ("mergeable", c.mergeable),
        ("recency", c.recency),
        ("merge-risk", c.merge_risk),
        ("critical-files", c.critical_files),
        ("protected-files", c.protected_files),
        ("ratification", c.ratification),
        ("release-hold", c.release_hold),
    ] {
        match passed {
            Some(true) => {}
            Some(false) => f.exclude(format!("the `{name}` criterion stops this PR")),
            None => f.unknown(format!("the `{name}` criterion was not evaluated")),
        }
    }
}
