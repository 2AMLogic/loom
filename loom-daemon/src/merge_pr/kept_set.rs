//! The kept-set gate (#17672): the one place that decides whether a PR that
//! changes a protected file may merge.
//!
//! The ruling (#16708, #16712) needs two Judge approvals of the same head from
//! different runtimes before a protected ("kept-set") file merges. It used to
//! live only in Champion's full prompt, behind an axis that had to read red
//! first, so the minimal prompt merged those PRs on one approval. Here it is
//! code. The merge queue ([`crate::forge_merge_queue`]) asks it, and
//! `loom-daemon merge-pr kept-set` exposes it. `merge-pr.sh` does not call that
//! verb yet: the call follows once the fleet runs a release that has it.
//!
//! # The decision ([`evaluate`])
//!
//! At the exact head being merged, in order:
//!
//! 1. The full file list, `previous_filename` included, against
//!    [`waiver::KEPT_SET`]. No hit: admitted, nothing else is read.
//! 2. A trusted operator release of this head
//!    ([`super::hold_release::RELEASED_MARKER`]), or of a head it was reached
//!    from only by clean merges of the base branch.
//! 3. An eligible resync waiver (#13096).
//! 4. An opted-in additive-migrations class (#13102), for a PR whose only
//!    kept-set files are migrations.
//! 5. A permission increase (`forge grant-widening`) is the operator's alone:
//!    held, and two approvals do not lift it.
//! 6. Two approvals of this head from different runtimes
//!    ([`independent::prove`]).
//!
//! Anything else is held. A list the forge truncated is held like a protected
//! one. A read that *failed* is [`Decision::Unreadable`]: refused too, but it
//! writes nothing, so a forge blip never puts a hold on an ordinary PR.
//! `loom:auto-merge-ok` and `--allow-unapproved` are not exceptions.
//!
//! # The hold ([`plan_hold`])
//!
//! A bare refusal would strand the PR: a second Judge is dispatched, and
//! `--release-hold` works, only for `loom:pr` + `loom:blocked` with a
//! `champion:protected-merge` marker at the head. So a refusal records that
//! hold, once per head. A hold the gate opened itself carries [`GATE_MARKER`]
//! and ends when the gate admits the PR ([`own_hold`]). A hold Champion
//! opened keeps Champion's release rules: the gate only adds the head to it.

use serde_json::Value;

use super::hold_release::{Lineage, RELEASED_MARKER};
use crate::champion_hold::standing_auth;
use crate::champion_hold::{self, HoldKind};
use crate::fleet_sync::workspace_resync::waiver;
use crate::forge_grant_widening::Verdict as Grants;
use crate::forge_pr_diff::{FileEntry, ListError};
use crate::park_record;
use crate::verdict_gate::{independent, same_sha};

pub(crate) mod forge;
mod migrations;

pub(crate) use migrations::additive_class;

/// Marks a hold comment this gate wrote.
pub(crate) const GATE_MARKER: &str = "<!-- champion:kept-set-gate -->";

/// `merge-pr.sh`'s exit code for a held PR. The full Champion prompt already
/// uses 10 for "a Champion hold stands, not merged".
pub(crate) const EXIT_HELD: i32 = 10;

/// How many file names or reasons a comment lists.
const LISTED: usize = 10;

/// The PR as the gate reads it, from one REST pull object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pull {
    pub number: u64,
    pub head: String,
    pub base_ref: String,
    pub base_sha: String,
    pub labels: Vec<String>,
    pub body: String,
    pub author: String,
    pub author_is_bot: bool,
    pub changed_files: Option<usize>,
}

impl Pull {
    /// `None` when the object lacks its head, base or labels.
    pub(crate) fn from_rest(v: &Value) -> Option<Self> {
        let text = |p: &str| v.pointer(p).and_then(Value::as_str);
        Some(Self {
            number: v.get("number")?.as_u64()?,
            head: text("/head/sha")
                .filter(|h| h.len() >= 7 && h.bytes().all(|b| b.is_ascii_hexdigit()))?
                .to_string(),
            base_ref: text("/base/ref")
                .filter(|b| {
                    !b.is_empty() && !b.chars().any(|c| c.is_control() || c.is_whitespace())
                })?
                .to_string(),
            base_sha: text("/base/sha")
                .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))?
                .to_owned(),
            labels: v
                .get("labels")?
                .as_array()?
                .iter()
                .map(|l| l.get("name")?.as_str().map(str::to_string))
                .collect::<Option<_>>()?,
            body: text("/body").unwrap_or_default().to_string(),
            author: text("/user/login").unwrap_or_default().to_string(),
            author_is_bot: text("/user/type") == Some("Bot"),
            changed_files: v
                .get("changed_files")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok()),
        })
    }

    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

/// The reads one decision needs. Every `Err` is a failed read.
pub(crate) trait Source {
    fn pull(&self) -> Result<Pull, String>;
    fn files(&self) -> Result<Vec<FileEntry>, ListError>;
    /// Trusted comment records, oldest first.
    fn comments(&self) -> Result<Vec<Value>, String>;
    /// Whether an operator wrote `comment`, which a release needs.
    fn is_operator(&self, comment: &Value) -> bool;
    /// How `pull.head` relates to the older head `recorded`.
    fn lineage(&self, recorded: &str, pull: &Pull) -> Lineage;
    /// `Some(tag)` when the resync waiver holds at `head`.
    fn resync(&self, head: &str) -> Option<String>;
    /// `Some(class id)` when an opted-in additive-migrations class covers
    /// every kept-set file of the PR.
    fn migrations(&self, pull: &Pull, files: &[FileEntry]) -> Option<String>;
    fn grants(&self, head: &str) -> Grants;
}

/// Why a PR may merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Basis {
    NoKeptFile,
    OperatorRelease { by: String, head: String },
    ResyncWaiver(String),
    AdditiveMigrations(String),
    TwoRuntimes(Vec<String>),
}

impl Basis {
    /// The token the decision record carries.
    pub(crate) fn token(&self) -> &'static str {
        match self {
            Basis::NoKeptFile => "none",
            Basis::OperatorRelease { .. } => "operator-release",
            Basis::ResyncWaiver(_) => "resync-waiver",
            Basis::AdditiveMigrations(_) => "additive-migrations",
            Basis::TwoRuntimes(_) => "two-runtimes",
        }
    }

    fn sentence(&self) -> String {
        match self {
            Basis::NoKeptFile => "it changes no protected (kept-set) file".into(),
            Basis::OperatorRelease { by, head } => format!(
                "it changes protected (kept-set) files, and `{}` released it at `{head}`",
                plain(by)
            ),
            Basis::ResyncWaiver(tag) => format!(
                "it changes protected (kept-set) files, and the resync waiver proved them to be \
                 copies of release `{}`",
                plain(tag)
            ),
            Basis::AdditiveMigrations(id) => format!(
                "its only protected (kept-set) files are additive SQL migrations, which the \
                 `{}` standing authorization covers",
                plain(id)
            ),
            Basis::TwoRuntimes(runtimes) => format!(
                "it changes protected (kept-set) files, and Judges on two runtimes ({}) approved \
                 this head",
                plain(&runtimes.join(", "))
            ),
        }
    }
}

/// What a held PR waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// A second approval can lift it.
    Review,
    /// The approvals are there; the permission check could not be read. The
    /// next attempt reads it again.
    Retry,
    /// Only an operator release can.
    Operator,
}

impl Wait {
    fn state(self) -> &'static str {
        match self {
            Wait::Review | Wait::Retry => "waiting",
            Wait::Operator => "operator",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Held {
    pub wait: Wait,
    /// The protected paths, or empty when the list was truncated.
    pub files: Vec<String>,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Admit(Basis),
    Hold(Held),
    /// A read failed. Refuse, write nothing, retry later.
    Unreadable(String),
    /// The PR's head is no longer the one asked about.
    HeadMoved(String),
}

/// A decision with what it was made from, for the writes that follow it.
pub(crate) struct Evaluation {
    pub decision: Decision,
    pub pull: Option<Pull>,
    /// Trusted comment bodies; `None` when they were not read.
    pub bodies: Option<Vec<String>>,
}

/// The protected paths among `files`: a changed file, or the path a rename
/// moved away from.
pub(crate) fn kept_files(files: &[FileEntry]) -> Vec<String> {
    let mut out: Vec<String> = files
        .iter()
        .flat_map(|f| std::iter::once(&f.filename).chain(f.previous_filename.as_ref()))
        .filter(|p| is_kept(p))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

fn is_kept(path: &str) -> bool {
    waiver::KEPT_SET.iter().any(|p| waiver::glob(p, path))
}

/// Decide whether the PR may merge at `head`. See the module docs.
pub(crate) fn evaluate(src: &dyn Source, head: &str) -> Evaluation {
    let done = |decision, pull, bodies| Evaluation {
        decision,
        pull,
        bodies,
    };
    let pull = match src.pull() {
        Ok(p) => p,
        Err(e) => {
            return done(Decision::Unreadable(format!("the PR could not be read: {e}")), None, None)
        }
    };
    if !pull.head.eq_ignore_ascii_case(head) {
        return done(Decision::HeadMoved(pull.head.clone()), Some(pull), None);
    }
    let (decision, bodies) = evaluate_comparison(src, &pull);
    // The forge pages files by PR number. A retarget can change the diff
    // without moving the head or changing the file count. Fence all evidence
    // reads before accepting the decision or writing its hold.
    let decision = match src.pull() {
        Err(e) => Decision::Unreadable(format!("the PR comparison could not be rechecked: {e}")),
        Ok(now) if now.head != pull.head => Decision::HeadMoved(now.head),
        Ok(now) if now.base_ref != pull.base_ref || now.base_sha != pull.base_sha => {
            Decision::Unreadable("the PR base changed while reading the comparison".into())
        }
        Ok(now) if now != pull => {
            Decision::Unreadable("PR metadata changed while reading protected-file evidence".into())
        }
        Ok(_) => decision,
    };
    done(decision, Some(pull), bodies)
}

fn evaluate_comparison(src: &dyn Source, pull: &Pull) -> (Decision, Option<Vec<String>>) {
    let files = match src.files() {
        Ok(f) => Some(f),
        Err(ListError::Truncated) => None,
        Err(ListError::Fetch(e)) => {
            let why = format!("the PR's file list could not be read: {e}");
            return (Decision::Unreadable(why), None);
        }
    };
    let kept = match &files {
        Some(list)
            if pull.changed_files.is_some_and(|n| list.len() != n)
                || list.is_empty() && pull.changed_files != Some(0) =>
        {
            let why = format!(
                "the PR's file list is incomplete: {} of {} files",
                list.len(),
                pull.changed_files
                    .map_or_else(|| "an unknown number of".to_string(), |n| n.to_string())
            );
            return (Decision::Unreadable(why), None);
        }
        Some(list) => kept_files(list),
        None => Vec::new(),
    };
    if files.is_some() && kept.is_empty() {
        return (Decision::Admit(Basis::NoKeptFile), None);
    }
    let comments = match src.comments() {
        Ok(c) => c,
        Err(e) => {
            let why = format!("the PR's trusted comments could not be read: {e}");
            return (Decision::Unreadable(why), None);
        }
    };
    let decision = decide_protected(src, pull, files.as_deref(), kept, &comments);
    let bodies = crate::comment_trust::records::bodies(&comments);
    (decision, Some(bodies))
}

fn decide_protected(
    src: &dyn Source,
    pull: &Pull,
    files: Option<&[FileEntry]>,
    kept: Vec<String>,
    comments: &[Value],
) -> Decision {
    if let Some(basis) = released(src, pull, comments) {
        return Decision::Admit(basis);
    }
    let hold = |wait, why| {
        Decision::Hold(Held {
            wait,
            files: kept.clone(),
            why,
        })
    };
    // Asked before any waiver: a waiver covers the files it proved, not a
    // permission increase elsewhere in the same diff.
    let grants = match src.grants(&pull.head) {
        Grants::Widening(lines) => {
            return hold(Wait::Operator, format!("it widens a permission: {}", listed(&lines)))
        }
        Grants::Unreadable(why) => Some(why),
        Grants::NoWidening => None,
    };
    if let (Some(files), None) = (files, &grants) {
        if let Some(tag) = src.resync(&pull.head) {
            return Decision::Admit(Basis::ResyncWaiver(tag));
        }
        if let Some(id) = src.migrations(pull, files) {
            return Decision::Admit(Basis::AdditiveMigrations(id));
        }
    }
    let proof = independent::with_labels(
        independent::prove(Some(comments), Some(&pull.head), Some(&pull.head)),
        Some(&pull.labels),
    );
    match (proof, grants) {
        (independent::Proof::Complete { reviews, .. }, None) => {
            Decision::Admit(Basis::TwoRuntimes(reviews.into_iter().map(|r| r.runtime).collect()))
        }
        (independent::Proof::Complete { .. }, Some(why)) => hold(
            Wait::Retry,
            format!(
                "two runtimes approved it, but whether it widens a permission could not be \
                 established: {}",
                code(&why)
            ),
        ),
        (independent::Proof::Incomplete { reason, .. }, _) => hold(
            Wait::Review,
            format!(
                "it does not have approvals of this head from two different runtimes: {}",
                code(&reason)
            ),
        ),
        (independent::Proof::Unread(why), _) => {
            Decision::Unreadable(format!("the two-runtime proof could not be read: {why}"))
        }
    }
}

/// An operator release that covers `pull.head`: the newest one recorded for
/// this head, else the newest one of all when only the base branch was merged
/// in since.
fn released(src: &dyn Source, pull: &Pull, comments: &[Value]) -> Option<Basis> {
    let target = crate::forge_cmd::url_encode(&pull.base_ref);
    let releases: Vec<(String, String)> = comments
        .iter()
        .filter(|c| src.is_operator(c))
        .filter_map(|comment| release_in(comment, &target))
        .collect();
    let basis = |(by, head): &(String, String)| Basis::OperatorRelease {
        by: by.clone(),
        head: head.clone(),
    };
    if let Some(r) = releases.iter().rfind(|(_, h)| same_sha(h, &pull.head)) {
        return Some(basis(r));
    }
    let newest = releases.last()?;
    (src.lineage(&newest.1, pull) == Lineage::BaseMerge).then(|| basis(newest))
}

/// `(author, head)` of the operator release a trusted comment records.
///
/// The marker must be a line of its own, outside a code fence, in a comment a
/// person posted. A role's comment never is a release, even one that quotes
/// the marker: `merge-pr.sh --release-hold` posts under the operator's login.
fn release_in(comment: &Value, target: &str) -> Option<(String, String)> {
    let text = |p: &str| comment.pointer(p).and_then(Value::as_str);
    let (body, login) = (text("/body")?, text("/user/login")?);
    let visible = park_record::blank_block_code(body);
    let (mut found, mut rest) = (None, Vec::new());
    for line in visible.lines().map(str::trim) {
        match released_head(line, target) {
            Some(head) => found = Some(head.to_string()),
            None => rest.push(line),
        }
    }
    // Judged without the release line, which itself looks like Champion's.
    let role = text("/user/type") == Some("Bot")
        || champion_hold::is_champion_output(&rest.join("\n"))
        || body.contains(crate::claim_reconciliation::VERDICT_MARKER_PREFIX);
    found
        .filter(|_| !role)
        .map(|head| (login.to_string(), head))
}

/// The head a line that is exactly a release marker names.
fn released_head<'a>(line: &'a str, target: &str) -> Option<&'a str> {
    let fields = line
        .strip_prefix("<!-- ")?
        .strip_prefix(RELEASED_MARKER)?
        .strip_prefix(" head=")?
        .strip_suffix(" -->")?;
    // Head-only records predate branch binding and are also the manual Gitea format.
    let head = match fields.split_once(" base=") {
        Some((head, base)) if base == target => head,
        Some(_) => return None,
        None => fields,
    };
    ((7..=40).contains(&head.len()) && head.bytes().all(|b| b.is_ascii_hexdigit())).then_some(head)
}

// ------------------------------------------------------------------ the hold

/// The writes that put a refused PR on hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HoldPlan {
    /// The notice to post; `None` when one already stands at this head.
    pub comment: Option<String>,
    /// Whether the park record or `loom:blocked` is missing.
    pub park: bool,
    /// The park record's reason.
    pub reason: &'static str,
}

/// The newest `champion:protected-merge` state of the standing `kind` hold:
/// `(state, head, written by this gate)`.
fn protected_state<S: AsRef<str>>(bodies: &[S], kind: HoldKind) -> Option<(String, String, bool)> {
    let (notice, update) = champion_hold::protected_markers(kind)?;
    let start = bodies
        .iter()
        .rposition(|b| b.as_ref().starts_with(notice))?;
    bodies[start..].iter().rev().find_map(|b| {
        let b = b.as_ref();
        if !b.starts_with(notice) && b.lines().next() != Some(update) {
            return None;
        }
        b.lines().find_map(|l| {
            let (state, head) = l
                .strip_prefix("<!-- champion:protected-merge state=")?
                .strip_suffix(" -->")?
                .split_once(" head=")?;
            Some((state.to_string(), head.to_string(), b.lines().any(|l| l == GATE_MARKER)))
        })
    })
}

/// What must be written so that `held` stands on the PR as a Champion hold at
/// its head. `None` when the PR is not in a shape a hold may be put on (not
/// approved, or carrying another hold): the refusal stands, nothing is written.
pub(crate) fn plan_hold(
    pull: &Pull,
    bodies: &[String],
    held: &Held,
    auth: &str,
    at: &str,
) -> Option<HoldPlan> {
    let unlabelled = !crate::work_finder::is_blocked_hold(&pull.labels);
    if !approved_for_hold(&pull.labels, unlabelled) {
        return None;
    }
    let standing = champion_hold::standing_hold(bodies);
    let kind = standing.unwrap_or(HoldKind::MergeRisk);
    let reason = kind.reason();
    // An existing label may belong to a dependency or a human park. Never
    // start a new episode or append a park over it and claim the shared label.
    if !unlabelled && (standing.is_none() || parked_body(&pull.body, reason, false, at).is_some()) {
        return None;
    }
    let recorded = protected_state(bodies, kind).filter(|(_, h, _)| same_sha(h, &pull.head));
    let comment = match (standing, recorded) {
        // It has its own release keys; the gate only keeps the label on.
        (Some(HoldKind::Ratification), _) => None,
        // Champion's own state at this head is Champion's to change.
        (Some(_), Some((state, _, by_gate))) if !by_gate || state == held.wait.state() => None,
        (standing, _) => Some(notice(pull, held, standing.is_some().then_some(kind), auth)),
    };
    Some(HoldPlan {
        comment,
        park: unlabelled,
        reason,
    })
}

fn approved_for_hold(labels: &[String], unlabelled: bool) -> bool {
    if unlabelled {
        let mut shape = labels.to_vec();
        shape.push(park_record::apply::BLOCKED_LABEL.to_string());
        independent::approved_hold_labels(&shape)
    } else {
        independent::approved_hold_labels(labels)
    }
}

/// `body` with the hold's park record appended, or `None` when it stands.
/// With the label gone, any later park in the body was released with it, so
/// the hold is recorded afresh after it.
fn parked_body(body: &str, reason: &str, unlabelled: bool, at: &str) -> Option<String> {
    let records = park_record::parse(body);
    let last_hold = records.iter().rposition(champion_hold::is_hold_record);
    let stands = last_hold.is_some_and(|i| {
        records[i].reason.as_deref() == Some(reason) && (!unlabelled || i + 1 == records.len())
    });
    (!stands).then(|| {
        let record =
            park_record::render_park(&[], Some(champion_hold::HOLD_BY), Some(at), Some(reason));
        format!("{}\n\n{record}\n", body.trim_end())
    })
}

/// The hold comment: a new merge-risk notice, or (`onto`) an update of the
/// hold that already stands.
fn notice(pull: &Pull, held: &Held, onto: Option<HoldKind>, auth: &str) -> String {
    let (head, pr) = (&pull.head, pull.number);
    let first = match onto.and_then(champion_hold::protected_markers) {
        Some((_, update)) => update,
        None => champion_hold::MERGE_RISK_HOLD_MARKER,
    };
    let files = if held.files.is_empty() {
        "The forge truncated this PR's file list, so protected files cannot be ruled out.".into()
    } else {
        format!("Protected files: {}.", listed(&held.files))
    };
    let next = match held.wait {
        Wait::Review => {
            "A Judge on another runtime is asked to review this head. Once two runtimes have \
             approved it, the next merge attempt goes through. Where no second runtime reviews \
             (one installed runtime, or Gitea), an operator release is the only way."
        }
        Wait::Retry => {
            "No further approval is needed. The next merge attempt checks the permissions again, \
             and goes through if none is widened."
        }
        Wait::Operator => "Only an operator can approve a permission increase.",
    };
    let state = if auth == standing_auth::UNRESOLVED_DIGEST {
        format!("<!-- champion:hold-state head={head} -->\n{}", standing_auth::UNRESOLVED_MARKER)
    } else {
        format!("<!-- champion:hold-state head={head} auth={auth} -->")
    };
    format!(
        "{first}\n\
         {state}\n\
         <!-- champion:protected-merge state={} head={head} -->\n\
         {GATE_MARKER}\n\
         **Merge held: this PR changes protected files (#16708)**\n\n\
         The merge was refused at `{head}`: {}.\n\n\
         {files}\n\n\
         {next}\n\n\
         To release it now, an operator runs `./.loom/scripts/merge-pr.sh {pr} --release-hold`. \
         Details: `.loom/docs/kept-set-gate.md`.",
        held.wait.state(),
        held.why,
    )
}

/// Whether the hold standing on the PR is one this gate opened, and nothing
/// else holds the PR: the gate may then end it by admitting the PR.
/// `open` says whether a blocker is still open; an unread one counts as open.
pub(crate) fn own_hold(
    pull: &Pull,
    bodies: &[String],
    now: &str,
    open: &dyn Fn(&park_record::BlockerRef) -> bool,
) -> bool {
    hold_cleanup(pull, bodies, now, open) == HoldCleanup::UnblockAndClear
}

/// The writes still needed to end the gate's hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldCleanup {
    None,
    Clear,
    UnblockAndClear,
}

fn hold_cleanup(
    pull: &Pull,
    bodies: &[String],
    now: &str,
    open: &dyn Fn(&park_record::BlockerRef) -> bool,
) -> HoldCleanup {
    let unlabelled = !crate::work_finder::is_blocked_hold(&pull.labels);
    if !approved_for_hold(&pull.labels, unlabelled) || !gate_owned(bodies) {
        return HoldCleanup::None;
    }
    let records = park_record::parse(&pull.body);
    let Some(park) = records.iter().rposition(champion_hold::is_hold_record) else {
        return HoldCleanup::None;
    };
    if champion_hold::superseding_park(&pull.body)
        || records[park].reason.as_deref() != Some(champion_hold::MERGE_RISK_HOLD_REASON)
        || independent_park(records[park + 1..].iter(), now, open)
    {
        return HoldCleanup::None;
    }
    if unlabelled {
        HoldCleanup::Clear
    } else {
        HoldCleanup::UnblockAndClear
    }
}

/// A second park can share the label. Only a closed dependency or an expired
/// transient park can be cleared along with the Champion hold.
pub(crate) fn independent_park<'a>(
    mut records: impl Iterator<Item = &'a park_record::ParkRecord>,
    now: &str,
    open: &dyn Fn(&park_record::BlockerRef) -> bool,
) -> bool {
    records.any(|r| match (&r.blocker, &r.transient) {
        (Some(b), _) => open(b),
        (None, Some(t)) => !park_record::transient_due(t, now),
        (None, None) => true,
    })
}

/// Whether the standing hold is a merge-risk episode this gate opened and
/// Champion has not taken over since.
pub(crate) fn gate_owned<S: AsRef<str>>(bodies: &[S]) -> bool {
    champion_hold::standing_hold(bodies) == Some(HoldKind::MergeRisk)
        && bodies
            .iter()
            .rfind(|b| {
                b.as_ref()
                    .starts_with(champion_hold::MERGE_RISK_HOLD_MARKER)
            })
            .is_some_and(|b| b.as_ref().lines().any(|l| l == GATE_MARKER))
        && protected_state(bodies, HoldKind::MergeRisk).is_some_and(|(_, _, by_gate)| by_gate)
}

// ---------------------------------------------------------------- the record

/// The comment that records why a PR merged at `head`. It also ends the
/// gate's own hold (`settles`).
pub(crate) fn decision_comment(basis: &Basis, head: &str, settles: bool, queued: bool) -> String {
    let did = if queued {
        "Handed to the merge queue"
    } else {
        "Merged"
    };
    let cleared = if settles {
        format!("\n{}", champion_hold::MERGE_RISK_CLEARED_MARKER)
    } else {
        String::new()
    };
    format!(
        "<!-- loom:merge-decision head={head} kept-set={} -->{cleared}\n\
         **Merge decision**: {did} at `{head}`; {}.",
        basis.token(),
        basis.sentence()
    )
}

/// The comment that ends the gate's own hold before a queue handoff, once
/// the shared label has been removed.
pub(crate) fn cleared_comment(basis: &Basis, head: &str) -> String {
    format!(
        "{}\n**Protected-file hold ended**: this PR may merge at `{head}`; {}.",
        champion_hold::MERGE_RISK_CLEARED_MARKER,
        basis.sentence()
    )
}

// ------------------------------------------------------------- forge-safe text

/// PR-controlled text made inert for a trusted comment: no HTML marker, code
/// span end or line break survives.
fn plain(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| match c {
            '<' => '‹',
            '>' => '›',
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(300)
        .collect();
    if s.chars().count() > 300 {
        out.push('…');
    }
    out
}

fn code(s: &str) -> String {
    format!("`{}`", plain(s))
}

fn listed(items: &[String]) -> String {
    let mut out: Vec<String> = items.iter().take(LISTED).map(|s| code(s)).collect();
    if items.len() > LISTED {
        out.push(format!("and {} more", items.len() - LISTED));
    }
    out.join(", ")
}

#[cfg(test)]
pub(crate) mod tests;
