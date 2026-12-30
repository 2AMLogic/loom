//! Where an unmet out-of-band criterion goes (#18044).
//!
//! The classifier says THAT a criterion is unmet; this module says WHO can
//! meet it: a fleet worker (back to `loom:issue`, for that step only), the
//! Curator (`loom:triage`: the match is doubtful) or a person
//! (`loom:operator`, as before). The contract, with the vocabulary, is
//! `defaults/docs/out-of-band-ac-gate.md` § "Routing an unmet criterion".
//! Anything that cannot be evaluated is the operator hold.
//!
//! A returned issue is bounded: after [`PASS_LIMIT`] worker passes that add
//! no evidence it is held. The count is read off the issue timeline (Builder
//! claims since the merge), so it survives a restart and re-processing a
//! merge record cannot raise it. An [`AcStep`] file beside the merge records
//! is only the list of issues to look at.

use std::sync::OnceLock;

use regex::Regex;

use super::{
    claim_predates_merge, comment_once, hold_for_unverified_ac, issue_body_from_json, mk_rec,
    AcHold, Forge, MergeRecord, RecordStore,
};
use crate::merge_pr::post_merge_bookkeeping as bookkeeping;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Worker passes without evidence after which a returned issue is held.
pub const PASS_LIMIT: usize = 2;

const ISSUE: &str = "loom:issue";
const BUILDING: &str = "loom:building";
const TRIAGE: &str = "loom:triage";
const OPERATOR: &str = "loom:operator";
const FROZEN: &str = "loom:frozen";

const HOLD_MARKER: &str = "<!-- champion:ac-hold ";

/// The three routes, ordered so that the greatest one of several criteria is
/// the report's route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    /// A batch or simulation job a fleet worker can run.
    Queue,
    /// The match is doubtful: the Curator reads it.
    Triage,
    /// A person is needed, or the question cannot be answered.
    Operator,
}

impl Route {
    fn token(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Triage => "triage",
            Self::Operator => "operator",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Queue => ISSUE,
            Self::Triage => TRIAGE,
            Self::Operator => OPERATOR,
        }
    }
}

/// Words that mean a person: bench hardware, a login, a deploy, a purchase,
/// waiting over days or on a schedule, or a hand step. Listed in the contract
/// document; keep the two in step.
const PERSON_TERMS: &[&str] = &[
    // hardware on a bench
    r"bench(es)?",
    r"hardware",
    r"oscilloscopes?",
    r"multimeters?",
    r"silicon",
    r"physical",
    r"real devices?",
    r"solder(ed|ing)?",
    // a login
    r"log(s|ged|ging)?[ -]?in(to)?",
    r"logins?",
    r"sign(s|ed|ing)?[ -]?in(to)?",
    r"credentials?",
    r"passwords?",
    r"2fa",
    r"mfa",
    r"api keys?",
    r"access tokens?",
    // a deploy
    r"(re)?deploy(s|ed|ing|ments?)?",
    r"prod",
    r"production",
    r"live site",
    r"roll(ed|s|ing)?[ -]?out",
    // a purchase
    r"purchas(e|es|ed|ing)",
    r"buy(s|ing)?",
    r"bought",
    r"pay(s|ing|ments?)?",
    r"paid",
    r"billing",
    r"invoices?",
    r"costs? money",
    r"spend(s|ing)?",
    r"procure(d|s|ment)?",
    r"subscriptions?",
    r"tape[- ]?out",
    // observation over days, or waiting on a schedule
    r"over the next",
    r"observed over",
    r"observ(e|es|ing) over",
    r"over a period",
    r"in the wild",
    r"days?",
    r"weeks?",
    r"months?",
    r"fortnight",
    r"overnight",
    r"soak",
    r"daily",
    r"weekly",
    r"nightly",
    r"cron",
    r"scheduled",
    r"next (real )?runs?",
    // a person, by name
    r"manual(ly)?",
    r"by hand",
    r"operators?",
    r"humans?",
    r"maintainers?",
    r"in person",
    r"approv(e|es|ed|al)",
    r"sign[- ]?off",
];

/// Words that name a batch or simulation job.
const WORKER_TERMS: &[&str] = &[
    r"batch (fleet|jobs?|runs?|submit|submissions?|backend)",
    r"spot batch",
    r"simulat(e|es|ion|ions)",
    r"klt sim",
    r"monte[- ]carlo",
    r"ngspice",
    r"spice",
    r"corner sweeps?",
    r"pvt (corners?|sweeps?|grid)",
];

fn vocabulary(terms: &[&str]) -> Option<Regex> {
    Regex::new(&format!(r"(^|[^a-z0-9])({})([^a-z0-9]|$)", terms.join("|"))).ok()
}

/// The route of one unmet criterion.
#[must_use]
pub fn route_for_criterion(text: &str) -> Route {
    static PERSON: OnceLock<Option<Regex>> = OnceLock::new();
    static WORKER: OnceLock<Option<Regex>> = OnceLock::new();
    let (Some(person), Some(worker)) = (
        PERSON.get_or_init(|| vocabulary(PERSON_TERMS)),
        WORKER.get_or_init(|| vocabulary(WORKER_TERMS)),
    ) else {
        return Route::Operator;
    };
    let norm = text
        .to_lowercase()
        .replace(['`', '*', '_'], "")
        // A testbench is a simulation file, not a bench.
        .replace("test bench", "testbench")
        .replace("test-bench", "testbench");
    if norm.trim().is_empty() || person.is_match(&norm) {
        Route::Operator
    } else if worker.is_match(&norm) {
        Route::Queue
    } else {
        Route::Triage
    }
}

/// The route of a classifier report (`<phrase>\t<criterion>` lines): any
/// criterion that needs a person holds the issue, else any doubtful one sends
/// it to the Curator. An empty or unreadable report cannot be evaluated.
#[must_use]
pub fn route_for_report(report: &str) -> Route {
    report
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            l.split_once('\t')
                .map_or(Route::Operator, |(_, text)| route_for_criterion(text))
        })
        .max()
        .unwrap_or(Route::Operator)
}

fn timeline(events: &str) -> Option<Vec<Value>> {
    if events.trim().is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    for page in serde_json::Deserializer::from_str(events).into_iter::<Value>() {
        let Ok(Value::Array(items)) = page else {
            return None;
        };
        rows.extend(items);
    }
    Some(rows)
}

fn instant(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok()
}

/// The times of every `event` on `label` in the timeline.
fn label_times<'a>(
    rows: &'a [Value],
    event: &'a str,
    label: &'a str,
) -> impl Iterator<Item = chrono::DateTime<chrono::FixedOffset>> + 'a {
    rows.iter()
        .filter(move |e| {
            e.get("event").and_then(Value::as_str) == Some(event)
                && e.pointer("/label/name").and_then(Value::as_str) == Some(label)
        })
        .filter_map(|e| instant(e.get("created_at")?.as_str()?))
}

/// Worker passes on the issue since `since` (the merge that left the step
/// undone): its `loom:building` claims. A removal of `loom:operator` restarts
/// the count, so an issue a person releases gets its passes again. `None`
/// when the timeline or `since` cannot be read.
#[must_use]
pub fn worker_passes(events: &str, since: &str) -> Option<usize> {
    let rows = timeline(events)?;
    let since = instant(since)?;
    let from = label_times(&rows, "unlabeled", OPERATOR)
        .filter(|t| *t > since)
        .max()
        .unwrap_or(since);
    Some(
        label_times(&rows, "labeled", BUILDING)
            .filter(|t| *t > from)
            .count(),
    )
}

/// One issue returned for a step, which the pass limit watches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcStep {
    pub issue: String,
    /// Merge time of the first PR that left the step undone.
    pub since: String,
    /// The latest merge the issue was returned for.
    pub rec: MergeRecord,
}

impl RecordStore {
    fn step_path(&self, issue: &str) -> std::path::PathBuf {
        self.dir.join(format!("ac-step-{issue}.json"))
    }

    /// The watched step of `issue`, if one parses.
    #[must_use]
    pub fn step(&self, issue: &str) -> Option<AcStep> {
        serde_json::from_str(&std::fs::read_to_string(self.step_path(issue)).ok()?).ok()
    }

    /// Every watched step.
    #[must_use]
    pub fn steps(&self) -> Vec<AcStep> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        rd.flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("ac-step-"))
            .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
            .collect()
    }

    fn watch_step(&self, issue: &str, rec: &MergeRecord) -> std::io::Result<()> {
        let since = self
            .step(issue)
            .map_or_else(|| rec.merged_at.clone(), |s| s.since);
        let step = AcStep {
            issue: issue.to_string(),
            since,
            rec: rec.clone(),
        };
        let text = serde_json::to_string_pretty(&step)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        crate::fs_util::write_atomic(
            &self.step_path(issue),
            text.as_bytes(),
            crate::fs_util::AtomicOpts::default(),
        )
    }

    fn unwatch_step(&self, issue: &str) {
        if let Err(e) = std::fs::remove_file(self.step_path(issue)) {
            log::debug!("merge_observation: could not drop the step file of #{issue}: {e}");
        }
    }
}

/// What one read of the issue says. Unreadable JSON reads as no labels and an
/// empty state.
struct Snapshot {
    state: String,
    labels: Vec<String>,
}

impl Snapshot {
    fn from_json(json: &str) -> Self {
        let v: Value = serde_json::from_str(json).unwrap_or_default();
        Self {
            state: v
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            labels: v
                .get("labels")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|l| l.get("name")?.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

/// The unmet verdict of one linked issue of one merge.
pub(super) struct Unmet<'a> {
    pub rec: &'a MergeRecord,
    pub issue: &'a str,
    pub issue_json: &'a str,
    pub hold: AcHold,
    /// The classifier's stdout.
    pub report: &'a str,
    /// The issue's trusted comment bodies.
    pub trusted: &'a [String],
}

/// Route one unmet verdict. Returns false when a write did not land, so the
/// close check is left for a later tick.
pub(super) fn route_unmet(
    f: &impl Forge,
    store: &RecordStore,
    u: &Unmet<'_>,
    out: &mut Vec<bookkeeping::Record>,
) -> bool {
    let (rec, issue) = (u.rec, u.issue);
    let snap = Snapshot::from_json(u.issue_json);
    let key = format!("pr={} sha={}", rec.pr, rec.head);
    let hold_marker = format!("{HOLD_MARKER}{key} -->");
    let events = f.label_events(&rec.repo, issue).unwrap_or_default();

    // A hold already decided for this merge stands.
    if u.trusted.iter().any(|b| b.contains(&hold_marker)) {
        return hold(f, u, &snap, None, out);
    }
    // A return or triage already decided for this merge is finished, never
    // decided again.
    for route in [Route::Queue, Route::Triage] {
        let marker = route_marker(route, rec);
        if u.trusted.iter().any(|b| b.contains(&marker)) {
            return apply(f, store, u, route, &snap, &events, out);
        }
        // Deliberately sticky: anyone who can post the marker text can park
        // the issue on the operator. That is the price of failing closed.
        if f.issue_comments(&rec.repo, issue)
            .iter()
            .any(|b| b.contains(&marker))
        {
            let why = "a routing notice on this issue cannot be attributed to a trusted author";
            return hold(f, u, &snap, Some(why), out);
        }
    }

    let route = route_for_report(u.report);
    if route == Route::Operator {
        return hold(f, u, &snap, None, out);
    }
    let since = store
        .step(issue)
        .map_or_else(|| rec.merged_at.clone(), |s| s.since);
    let gate_held = u.trusted.iter().any(|b| b.contains(HOLD_MARKER));
    let refusal = if snap.has(FROZEN) {
        Some("the issue is `loom:frozen`".to_string())
    } else if snap.has(OPERATOR) && !gate_held {
        Some("the issue already carries a `loom:operator` hold this gate did not apply".to_string())
    } else {
        match worker_passes(&events, &since) {
            None => Some("the number of earlier worker passes could not be read".to_string()),
            Some(n) if n >= PASS_LIMIT => Some(limit_reason(n)),
            Some(_) if route == Route::Queue && !f.author_trusted(&rec.repo, issue) => Some(
                "the issue's author does not clear the automatic-promotion check \
                 (`forge promotion-author`)"
                    .to_string(),
            ),
            Some(_) => None,
        }
    };
    if let Some(why) = refusal {
        return hold(f, u, &snap, Some(&why), out);
    }
    // No notice, no routing: the labels are explained on the issue or not
    // changed at all.
    if !comment_once(f, &rec.repo, issue, &notice(route, rec, issue, u.report)) {
        out.push(mk_rec(
            "WARNING",
            format!(
                "Could not post the AC routing notice on issue #{issue} — leaving it as found; a \
                 later pass retries"
            ),
        ));
        return false;
    }
    apply(f, store, u, route, &snap, &events, out)
}

fn limit_reason(passes: usize) -> String {
    format!("{passes} worker passes on this issue added no evidence")
}

/// The operator hold, with `why` posted first when a routable criterion is
/// held anyway.
fn hold(
    f: &impl Forge,
    u: &Unmet<'_>,
    snap: &Snapshot,
    why: Option<&str>,
    out: &mut Vec<bookkeeping::Record>,
) -> bool {
    let view = crate::merge_pr::partial_reset::IssueView::from_json(u.issue_json);
    if !hold_for_unverified_ac(f, u.rec, u.issue, &view, u.hold, u.report, why, out) {
        return false;
    }
    if snap.has(ISSUE) && !remove_label(f, &u.rec.repo, u.issue, ISSUE) {
        out.push(mk_rec("WARNING", format!("Could not take {ISSUE} off held issue #{}", u.issue)));
    }
    true
}

fn remove_label(f: &impl Forge, repo: &str, issue: &str, label: &str) -> bool {
    f.helper("forge_gh_remove_label_rl_safe", &[repo, issue, label])
}

/// Move the issue into `route`'s lane, unless that already happened. The
/// lane's own label goes on last, so finding it in the timeline means every
/// earlier step landed.
fn apply(
    f: &impl Forge,
    store: &RecordStore,
    u: &Unmet<'_>,
    route: Route,
    snap: &Snapshot,
    events: &str,
    out: &mut Vec<bookkeeping::Record>,
) -> bool {
    let (rec, issue) = (u.rec, u.issue);
    let target = route.label();
    if let Err(e) = store.watch_step(issue, rec) {
        out.push(mk_rec(
            "WARNING",
            format!("Could not record the step of issue #{issue} ({e}) — a later pass retries"),
        ));
        return false;
    }
    // Presence alone says so only of an open issue with nothing left to take
    // off: a merge can close an issue that still carries the lane's label.
    let settled =
        snap.state == "open" && snap.has(target) && !snap.has(BUILDING) && !snap.has(OPERATOR);
    let applied = settled
        || timeline(events).is_some_and(|rows| {
            instant(&rec.merged_at)
                .is_some_and(|m| label_times(&rows, "labeled", target).any(|t| t >= m))
        });
    // A claim taken after the merge is a live worker's.
    let claimed = snap.has(BUILDING) && claim_predates_merge(events, &rec.merged_at) == Some(false);
    let held = snap.has(FROZEN)
        || (snap.has(OPERATOR) && !u.trusted.iter().any(|b| b.contains(HOLD_MARKER)));
    if applied || claimed || held {
        return true;
    }
    let reopened =
        snap.state != "closed" || f.helper("forge_gh_reopen_issue_rl_safe", &[&rec.repo, issue]);
    let landed = reopened
        && [OPERATOR, BUILDING, ISSUE, TRIAGE]
            .iter()
            .filter(|l| **l != target && snap.has(l))
            .all(|l| remove_label(f, &rec.repo, issue, l))
        && f.add_label(&rec.repo, issue, target);
    if landed {
        out.push(mk_rec(
            "SUCCESS",
            format!(
                "Issue #{issue}: {target} — unmet out-of-band criterion of PR #{} (route {}, \
                 #18044)",
                rec.pr,
                route.token()
            ),
        ));
    } else {
        out.push(mk_rec(
            "WARNING",
            format!("Could not move issue #{issue} to {target} — a later pass retries"),
        ));
    }
    landed
}

/// Criterion text as a notice may quote it. A notice is a trusted comment, so
/// a marker quoted unchanged would be read as the daemon's own, and an
/// `loom:ac-verified` one as evidence for the criterion (#18089).
pub(super) fn inert(text: &str) -> String {
    text.replace("<!--", "&lt;!--")
}

/// The first line of a return or triage notice.
fn route_marker(route: Route, rec: &MergeRecord) -> String {
    format!("<!-- loom:ac-route route={} pr={} sha={} -->", route.token(), rec.pr, rec.head)
}

/// The notice of a return or a triage. It carries the landed-route marker so
/// the landed pre-filter (#11853) does not bounce a returned issue whose PR
/// has merged. No live `loom:ac-verified` marker may appear here (#13900).
fn notice(route: Route, rec: &MergeRecord, issue: &str, report: &str) -> String {
    let quoted = report
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(_, text)| format!("> - [ ] {}\n", inert(text)))
        .collect::<String>();
    let marker = route_marker(route, rec);
    let landed = crate::work_finder::landed_prefilter::route_marker(
        u32::try_from(rec.pr).unwrap_or(u32::MAX),
    );
    let (pr, head) = (rec.pr, &rec.head);
    let how = format!(
        "post a comment here saying what you ran and what you observed, ending with\n\n    \
         <!-- loom:ac-verified sha=<head> -->\n\nwhere `<head>` is the merged head `{head}`. Then \
         `./.loom/scripts/classify-ac-verification.sh --issue {issue} --pr {pr}` must exit `11` \
         before the issue is closed (`gh issue close {issue} --reason completed`). No new PR is \
         needed."
    );
    let body = if route == Route::Queue {
        format!(
            "**Returned to the build queue for one step.** PR #{pr} merged, but these acceptance \
             criteria are unmet and ask for a batch or simulation job a worker can run:\n\n\
             {quoted}\n**This pass is for that step only**: the PR's work is merged, so do not \
             rebuild it or open a PR, and do not stop because it has merged. \
             Fetch the PR head with `git fetch origin refs/pull/{pr}/head`, then run \
             `git worktree add --detach .loom/worktrees/ac-step-{issue} {head}`. Verify that \
             `git -C .loom/worktrees/ac-step-{issue} rev-parse HEAD` prints `{head}`. If the \
             fetch, checkout or verification fails, leave the criterion open and post no marker. \
             Never substitute a branch tip. Run the quoted criteria from that worktree, confirm \
             the job used that revision and remove the worktree afterwards. If all the criteria \
             passed on that head, {how} Then remove \
             `loom:building` (`verdict` / `closed`).\n\nNot done: comment why, then \
             `+loom:issue -loom:building`, or if it needs a person `+loom:operator \
             -loom:building -loom:issue` (`verdict` / `parked`). Never write \
             `.no-changes-needed` here. A step that exposes a code defect is normal PR work.\
             \n\nAfter {PASS_LIMIT} worker passes with no evidence the issue goes to \
             `loom:operator`."
        )
    } else {
        format!(
            "**Sent to Curator.** PR #{pr} merged, and the out-of-band check matched these \
             acceptance criteria, but it is not clear that they name a step anyone has to \
             perform:\n\n{quoted}\n**Curator**: ordinary prose → reword it so it no longer reads \
             as a live, scheduled or over-time step; a step a person must do → `loom:operator`; a \
             step a worker can run → keep the issue for a Builder. Do not close it as finished \
             while the classifier exits `12` or `13`. For an observation on another or unknown \
             revision, record what you observed and leave the criterion open without a marker. \
             If the criteria passed on the merged PR head, {how}"
        )
    };
    format!("{marker}\n{landed}\n{body}\n\n*Automated by Loom post-merge bookkeeping (#18044)*")
}

/// Hold every watched issue that has used up its worker passes.
pub(super) fn enforce_pass_limit(
    f: &impl Forge,
    store: &RecordStore,
    is_suppressed: &impl Fn() -> bool,
) {
    for step in store.steps() {
        if is_suppressed() {
            break;
        }
        let (rec, issue) = (&step.rec, step.issue.as_str());
        let issue_json = f.read_issue(&rec.repo, issue);
        let snap = Snapshot::from_json(&issue_json);
        if snap.state == "closed" {
            store.unwatch_step(issue);
            continue;
        }
        if snap.state != "open" || [OPERATOR, FROZEN, TRIAGE].iter().any(|l| snap.has(l)) {
            continue;
        }
        let events = f.label_events(&rec.repo, issue).unwrap_or_default();
        let Some(claims) = worker_passes(&events, &step.since) else {
            continue;
        };
        // A claim still held is a pass still running.
        let passes = claims.saturating_sub(usize::from(snap.has(BUILDING)));
        let Ok(number) = issue.parse::<u64>() else {
            continue;
        };
        if passes < PASS_LIMIT {
            continue;
        }
        let trusted = f.trusted_evidence(&rec.repo, number, false);
        let evidence = trusted
            .iter()
            .cloned()
            .chain(f.trusted_evidence(&rec.repo, rec.pr, true))
            .collect::<Vec<_>>()
            .join("\n");
        let Some((rc, report)) =
            f.classify_ac(&issue_body_from_json(&issue_json), &evidence, &rec.head)
        else {
            continue;
        };
        let Some(verdict) = AcHold::from_rc(rc) else {
            // Evidence posted or the criterion reworded: nothing left to watch.
            if rc != 1 {
                store.unwatch_step(issue);
            }
            continue;
        };
        let u = Unmet {
            rec,
            issue,
            issue_json: &issue_json,
            hold: verdict,
            report: &report,
            trusted: &trusted,
        };
        let mut out = Vec::new();
        hold(f, &u, &snap, Some(&limit_reason(passes)), &mut out);
        super::log_records(rec, &out);
    }
}
