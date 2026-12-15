//! The cycle grant's forge side (#17447): the consumption that makes a
//! grant single-use, and the gather pass that closes a granted cycle and
//! emits the grant's lifecycle spans. The rules and parsers are
//! [`crate::champion_hold::doctor_grant`].
//!
//! # Consumption (the step spawn)
//!
//! Under the PR lease, the dispatcher verifies the current grant, head and
//! holds, then reserves the grant with a durable receipt. A launch refusal
//! restores routing and cancels the receipt before the lease is released.
//! A started child spends the grant even if it exits without pushing.
//!
//! # The close pass (the gather)
//!
//! After the pass, the PR is on its ordinary way: Doctor's hand-back puts it
//! on Judge, and the ratification lane reviews the new head for its missing
//! keys, exactly as for any held PR. When a reviewer blocks the head the
//! pass produced, the PR is back at the cap: the thrash bound posts its own
//! record for a streak it completes, and for every other close (the
//! Doctor-cycle cap's record predates the verdict) this pass posts the cap
//! record ([`close_cap_comment`]), so the cap stands after the verdict
//! however the PR was capped. The operator routing the consumption took off
//! goes back on, once (the record then reads `routing=restored`, so a human's
//! later removal is never undone).
//!
//! # Telemetry
//!
//! One `doctor_grant.issued` span per grant a daemon first sees at the PR's
//! head, one `doctor_grant.expired` per grant it first sees unconsumed at
//! another verified head or superseded by a newer grant, and one
//! `doctor_grant.consumed` per consumption, emitted by
//! the dispatcher that consumed. A process-wide ledger keeps a repeated tick
//! from emitting a transition twice; it resets with the daemon, as the
//! thrash ledger does.
//!
//! Writes happen only on a fresh listing, behind the write scope (the `Gh`
//! writer is the vetted target or refuses) and the rate-limit breaker.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::champion_hold::doctor_grant::{
    self, close_cap_comment, consumed_body, restored_body, Consumed, Grant,
};

use crate::cli::pr_lease::{write_target, Gh};
use crate::comment_trust::TrustPolicy;
use crate::forge_listing::RestIssue;
use crate::sweep_registry::step_spawn::StepRefusal;
use crate::work_finder::step_item::{
    canonical_labels, decide_pr, LinkedIssueLabels, PullInput, PullMarkers, Step, TrustedComments,
    Verdict,
};

/// The spawn refusals of a granted Doctor step (the `loom.dispatch.step`
/// span's reason).
pub const REASON_UNVERIFIED: &str = "grant_unverified";
pub const REASON_CONSUMED: &str = "grant_consumed";
pub const REASON_STALE: &str = "grant_stale";
pub const REASON_GONE: &str = "grant_gone";
pub const REASON_ROUTING: &str = "grant_routing";

const OPERATOR: &str = "loom:operator";
const CHANGES: &str = "loom:changes-requested";
const TREATING: &str = "loom:treating";

// ---------------------------------------------------------------------------
// The ledger
// ---------------------------------------------------------------------------

/// Per `(repo, PR, grant comment id)`, the transitions already emitted;
/// per `(repo, PR)`, the consumption a cap record was already posted for.
#[derive(Default)]
struct Ledger {
    emitted: HashMap<(String, u32, u64), u8>,
    closed: HashMap<(String, u32), u64>,
}

const ISSUED: u8 = 1;
const EXPIRED: u8 = 2;
const CONSUMED: u8 = 4;

/// In memory only: it resets with the daemon, and the records on the thread
/// are what hold after that.
fn ledger() -> &'static Mutex<Ledger> {
    static LEDGER: OnceLock<Mutex<Ledger>> = OnceLock::new();
    LEDGER.get_or_init(Default::default)
}

/// Whether this caller is the one to emit `transition` of grant `id` on
/// `pr`: the first in this process.
fn claim(slug: &str, pr: u32, id: u64, bit: u8) -> bool {
    let mut ledger = ledger()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (slug.to_string(), pr, id);
    if ledger.emitted.get(&key).is_some_and(|seen| seen & bit != 0) {
        return false;
    }
    *ledger.emitted.entry(key).or_default() |= bit;
    true
}

/// The lifecycle transitions, as span attributes name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    Issued,
    Expired,
    Consumed,
}

impl Transition {
    fn bit(self) -> u8 {
        match self {
            Transition::Issued => ISSUED,
            Transition::Expired => EXPIRED,
            Transition::Consumed => CONSUMED,
        }
    }

    fn name(self) -> crate::telemetry::trace::SpanName {
        use crate::telemetry::trace::SpanName as S;
        match self {
            Transition::Issued => S::DoctorGrantIssued,
            Transition::Expired => S::DoctorGrantExpired,
            Transition::Consumed => S::DoctorGrantConsumed,
        }
    }

    fn token(self) -> &'static str {
        match self {
            Transition::Issued => "issued",
            Transition::Expired => "expired",
            Transition::Consumed => "consumed",
        }
    }
}

/// One `doctor_grant.<transition>` span: an instant span, its own root,
/// naming the repo, PR, the granted head and the grant comment.
fn emit(slug: &str, pr: u32, grant: &Grant, cap: &'static str, transition: Transition) {
    use crate::telemetry::trace::{SpanRecord, SpanStatus, TraceAttributes, TraceContext};
    if !crate::observability::ops::spans_exported() {
        return;
    }
    let at = chrono::Utc::now();
    let pr_text = pr.to_string();
    let id = grant.id.to_string();
    let instant = crate::telemetry::trace::instant(at);
    let context =
        TraceContext::derived(transition.name().as_str(), &[slug, &pr_text, &id, &instant]);
    let mut attributes: TraceAttributes = vec![
        ("loom.doctor_grant.id".to_string(), id),
        ("loom.doctor_grant.transition".to_string(), transition.token().to_string()),
        ("loom.head_sha".to_string(), grant.head.clone()),
        ("loom.doctor_grant.cap".to_string(), cap.to_string()),
        (
            "loom.doctor_grant.scope_chars".to_string(),
            grant.scope.chars().count().to_string(),
        ),
    ]
    .into_iter()
    .collect();
    attributes.insert("loom.repo".to_string(), slug.to_string());
    attributes.insert("loom.pr_number".to_string(), pr_text);
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    crate::observability::ops::emit_span(SpanRecord {
        context,
        parent_span_id: None,
        name: transition.name(),
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    });
}

/// Which cap a grant lifts on a PR, as the span names it.
fn cap_of(markers: &PullMarkers) -> &'static str {
    if markers.explicit_cycle_cap {
        "doctor_cycle_cap"
    } else if markers.doctor_cycle_capped {
        "review_thrash"
    } else {
        "none"
    }
}

/// Emit each supersession once. Expiration by head movement needs a
/// verified listing head; a missing head leaves the transition undecided.
pub fn observe(slug: &str, pr: u32, markers: &PullMarkers, head: Option<&str>) {
    let report = |grant: &Grant, transition: Transition| {
        if claim(slug, pr, grant.id, transition.bit()) {
            emit(slug, pr, grant, cap_of(markers), transition);
        }
    };
    for grant in &markers.superseded_grants {
        report(grant, Transition::Expired);
    }
    if let (Some(grant), Some(head)) =
        (&markers.cycle_grant, head.filter(|h| doctor_grant::full_head(h)))
    {
        let transition = if grant.is_at(Some(head)) {
            Transition::Issued
        } else {
            Transition::Expired
        };
        report(grant, transition);
    }
}

/// Record the consumption of `grant` on `pr`: its one `consumed` span.
pub(crate) fn note_consumed(slug: &str, pr: u32, grant: &Grant) {
    if claim(slug, pr, grant.id, CONSUMED) {
        emit(slug, pr, grant, "consumed", Transition::Consumed);
    }
}

// ---------------------------------------------------------------------------
// Consumption
// ---------------------------------------------------------------------------

/// The forge I/O a consumption needs, so tests run without a network.
pub(crate) trait ConsumeForge {
    fn trusted_comments(&mut self, pr: u32) -> Option<Vec<Value>>;
    fn live_pull(&mut self, pr: u32) -> Option<LivePull>;
    fn thrash_heads(&self) -> usize;
    fn repo(&self) -> &str;
    fn routed_since(&mut self, pr: u32, receipt: u64) -> Result<bool, String>;
    fn operator_application(&mut self, pr: u32) -> Option<(String, chrono::DateTime<chrono::Utc>)>;
    fn comment(&mut self, pr: u32, body: &str) -> Result<u64, String>;
    fn remove_label(&mut self, pr: u32, label: &str) -> Result<(), String>;
    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String>;
    fn patch(&mut self, comment: u64, body: &str) -> Result<(), String>;
}

pub(crate) struct LivePull {
    head: String,
    labels: Vec<String>,
    body: String,
    base_ref: Option<String>,
    linked: LinkedIssueLabels,
    skips: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Receipt {
    comment: u64,
    routed: bool,
}

/// Champion labels before posting its recommendation. When a previous cycle
/// restored that label it also stamped its receipt. An intervening label
/// application has a different actor or a later forge timestamp.
fn owns_routing(records: &[Value], applied: &(String, chrono::DateTime<chrono::Utc>)) -> bool {
    records.iter().any(|record| {
        let body = record["body"].as_str().unwrap_or_default();
        let at = if body.starts_with(crate::champion_hold::CAPPED_HOLD_RECOMMENDATION_MARKER) {
            crate::comment_trust::records::created_at(record)
        } else if doctor_grant::restored_routing(body) {
            record["updated_at"].as_str().and_then(|s| s.parse().ok())
        } else {
            None
        };
        at.is_some_and(|t| applied.1 <= t)
            && record
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(&applied.0))
    })
}

/// Whether `labels` carry the label, under any of its names.
fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

/// Reserve the verified grant and remove only its recovery routing.
fn consume_with(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    policy: &TrustPolicy,
    sweep: &str,
) -> Result<Receipt, StepRefusal> {
    let Some(records) = forge.trusted_comments(pr) else {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            format!("PR #{pr}'s comments could not be re-read; the cycle grant is unspent"),
        ));
    };
    let trusted = TrustedComments::filtered(policy, records);
    let mut markers =
        PullMarkers::from_trusted_bounded(&trusted, forge.repo(), pr, forge.thrash_heads())
            .with_cycle_grant(&trusted, policy);
    match &markers.cycle_grant {
        Some(standing)
            if standing.id == grant.id
                && standing.head == grant.head
                && standing.scope == grant.scope
                && standing.by == grant.by => {}
        Some(_) => {
            return Err(StepRefusal::new(
                REASON_GONE,
                format!("PR #{pr}'s latest cycle grant is not the one this step drew under"),
            ));
        }
        None if markers.grant_cycle.is_some() => {
            return Err(StepRefusal::new(
                REASON_CONSUMED,
                format!("PR #{pr}'s cycle grant was already consumed; one pass per grant"),
            ));
        }
        None => {
            return Err(StepRefusal::new(
                REASON_GONE,
                format!("PR #{pr}'s cycle grant no longer stands"),
            ));
        }
    }
    let Some(live) = forge.live_pull(pr) else {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            format!("PR #{pr}'s head could not be re-read; the cycle grant is unspent"),
        ));
    };
    let head = live.head;
    if !grant.is_at(Some(&head)) {
        return Err(StepRefusal::new(
            REASON_STALE,
            format!(
                "PR #{pr} is at head {}, not the granted {}; the grant admits nothing here",
                head, grant.head
            ),
        ));
    }
    markers.bind_cycle_grant(Some(&head));
    let routed = has(&live.labels, OPERATOR);
    let labels = canonical_labels(&live.labels);
    let pull = PullInput {
        number: pr,
        body: Some(live.body),
        base_ref: live.base_ref,
        markers,
        ..PullInput::default()
    };
    // Use the same PR classification as the draw (sequencing, orphan-stack
    // replacements and park records included). Only the owned claim is exempt.
    if !pull.markers.doctor_cycle_capped
        || !crate::work_finder::is_blocked_hold(&labels)
        || decide_pr(&pull, &labels).1 != Verdict::Step(Step::Doctor)
        || live
            .linked
            .label_pass(&labels, false, true, &live.skips, Some(TREATING))
            .is_some()
        || live.labels.iter().any(|label| {
            label != OPERATOR && crate::work_finder::OPERATOR_HOLD_NAMES.contains(&label.as_str())
        })
        || (routed
            && !forge
                .operator_application(pr)
                .is_some_and(|app| owns_routing(trusted.records(), &app)))
    {
        return Err(StepRefusal::new(
            REASON_ROUTING,
            format!("PR #{pr}'s live holds do not admit this cycle"),
        ));
    }
    let pending_routing = pull
        .markers
        .grant_cycle
        .as_ref()
        .filter(|c| c.routing_removed && c.blocked_at_current(Some(&head)));
    let restore_routing = if let Some(cycle) = pending_routing.filter(|_| !routed) {
        !forge
            .routed_since(pr, cycle.comment)
            .map_err(|e| StepRefusal::new(REASON_UNVERIFIED, e))?
    } else {
        routed
    };
    // Record first. If the write is ambiguous, no child launches and no label
    // is removed. A second host sees the reservation under the same PR lease.
    let body = format!(
        "{}\n<!-- loom:doctor-grant-dispatch sweep={sweep} -->",
        consumed_body(grant, restore_routing)
    );
    let comment = forge
        .comment(pr, &body)
        .map_err(|e| StepRefusal::new(REASON_UNVERIFIED, format!("PR #{pr} grant receipt: {e}")))?;
    let receipt = Receipt { comment, routed };
    if routed {
        if let Err(e) = forge.remove_label(pr, OPERATOR) {
            cancel(forge, pr, grant, &receipt)?;
            return Err(StepRefusal::new(REASON_ROUTING, e));
        }
    }
    Ok(receipt)
}

/// Only a confirmed failure before the child exists may reopen the grant.
/// Restore its former routing before making the durable receipt retryable.
fn cancel(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    receipt: &Receipt,
) -> Result<(), StepRefusal> {
    let failed = |e| {
        StepRefusal::new(
            REASON_ROUTING,
            format!("PR #{pr} could not restore grant {}: {e}", grant.id),
        )
    };
    if receipt.routed {
        forge.add_label(pr, OPERATOR).map_err(failed)?;
    }
    let routing = if receipt.routed { "restored" } else { "kept" };
    let prefix = doctor_grant::CANCELLED;
    let id = grant.id;
    let body = format!("{prefix}grant={id} routing={routing} -->\nDoctor did not launch. The grant is available for retry.");
    forge.patch(receipt.comment, &body).map_err(failed)
}

/// The production forge for a consumption: `gh` through the vetted write
/// target, as the lease claims write.
struct GhConsume<'a> {
    gh: Gh,
    slug: &'a str,
    root: &'a Path,
}

impl ConsumeForge for GhConsume<'_> {
    fn trusted_comments(&mut self, pr: u32) -> Option<Vec<Value>> {
        crate::comment_trust::records::fetch_trusted_comments(
            self.slug,
            &pr.to_string(),
            self.root,
            false,
        )
    }

    fn live_pull(&mut self, pr: u32) -> Option<LivePull> {
        use crate::cli::forge_verdict_cmd::{live_linked_labels, read_pull};
        let doc = read_pull(self.slug, pr.into(), self.root)?;
        if doc["state"] != "open" {
            return None;
        }
        let linked = live_linked_labels(self.slug, pr.into(), Some(&doc), self.root).ok()?;
        Some(LivePull {
            head: doc.pointer("/head/sha")?.as_str()?.to_owned(),
            labels: crate::verdict_gate::label_names(&doc)?,
            body: doc["body"].as_str().unwrap_or_default().to_owned(),
            base_ref: doc
                .pointer("/base/ref")
                .and_then(Value::as_str)
                .map(str::to_owned),
            linked,
            skips: crate::work_finder::resolve_extra_skip_labels_with_config(
                &crate::work_finder::read_work_finder_config(self.root),
            ),
        })
    }

    fn repo(&self) -> &str {
        self.slug
    }

    fn routed_since(&mut self, pr: u32, receipt: u64) -> Result<bool, String> {
        routed_since(&self.gh, pr, receipt)
    }

    fn thrash_heads(&self) -> usize {
        crate::hyperparams::review_thrash_heads(self.root)
    }

    fn operator_application(&mut self, pr: u32) -> Option<(String, chrono::DateTime<chrono::Utc>)> {
        let event = crate::claim_reconciliation::verdict_send_back::latest_label_event(
            &self.gh.bin,
            self.root,
            pr,
            OPERATOR,
        )?;
        Some((event.actor, event.at))
    }

    fn comment(&mut self, pr: u32, body: &str) -> Result<u64, String> {
        self.gh
            .post_detail(u64::from(pr), body)
            .map_err(post_failure)
    }

    fn patch(&mut self, comment: u64, body: &str) -> Result<(), String> {
        self.gh
            .patch(comment, body)
            .map_err(|_| format!("editing grant receipt {comment} failed"))
    }

    fn remove_label(&mut self, pr: u32, label: &str) -> Result<(), String> {
        self.gh
            .remove_label(u64::from(pr), label)
            .then_some(())
            .ok_or_else(|| format!("`{label}` could not be removed"))
    }

    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String> {
        self.gh
            .add_label(u64::from(pr), label)
            .then_some(())
            .ok_or_else(|| format!("`{label}` could not be added"))
    }
}

/// Launch under the Doctor lease, emitting consumption only after a child starts.
pub(crate) fn launch<T>(
    target: Option<&(PathBuf, PathBuf, String)>,
    pr: u32,
    grant: &Grant,
    sweep: &str,
    spawn: impl FnOnce() -> Result<T, StepRefusal>,
) -> Result<T, StepRefusal> {
    let Some((gh_bin, root, slug)) = target else {
        return Err(StepRefusal::new(REASON_UNVERIFIED, format!("PR #{pr} has no listing target")));
    };
    let gh = Gh {
        bin: gh_bin.clone(),
        root: root.clone(),
        write_repo: write_target(root),
    };
    let launched = launch_with(
        &mut GhConsume { gh, root, slug },
        pr,
        grant,
        &TrustPolicy::for_root(root),
        sweep,
        spawn,
    )?;
    note_consumed(slug, pr, grant);
    Ok(launched)
}

fn launch_with<T>(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    policy: &TrustPolicy,
    sweep: &str,
    spawn: impl FnOnce() -> Result<T, StepRefusal>,
) -> Result<T, StepRefusal> {
    let receipt = consume_with(forge, pr, grant, policy, sweep)?;
    spawn().or_else(|failure| {
        cancel(forge, pr, grant, &receipt)?;
        Err(failure)
    })
}

// ---------------------------------------------------------------------------
// The close pass
// ---------------------------------------------------------------------------

/// What the gather owes one PR whose granted cycle ended in a blocking
/// review: the cap record when no cap record follows the verdict, and the
/// operator routing when the consumption took it off and the close has not
/// put it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub close: bool,
    pub route: bool,
    pub cycle: Consumed,
}

/// The held PRs among `rows` whose granted cycle the gather must close.
/// `heads` is each PR's head as the open-PR listing gave it (a PR with no
/// vouched head is never touched). A streak the thrash pass is recording
/// this tick ([`PullMarkers::thrash_record_due`]) needs no second record.
/// Pure.
#[must_use]
pub fn due(
    rows: &[RestIssue],
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
) -> Vec<(u32, Due)> {
    rows.iter()
        .filter(|r| r.is_pull_request && crate::work_finder::is_blocked_hold(&r.labels))
        .filter_map(|r| {
            let m = markers.get(&r.number)?;
            let cycle = m.grant_cycle.clone()?;
            let head = heads.get(&r.number)?;
            let close = m.thrash_record_due.is_none() && cycle.close_due(Some(head));
            let blocked = cycle.blocked_at_current(Some(head));
            let route = cycle.routing_removed
                && blocked
                && r.labels.iter().any(|l| l == CHANGES)
                && !has(&r.labels, TREATING);
            if !(close || route) {
                return None;
            }
            Some((
                r.number,
                Due {
                    close,
                    route,
                    cycle,
                },
            ))
        })
        .collect()
}

/// The forge I/O the close pass needs, so tests run without a network.
pub trait CloseForge {
    /// Whether the inbox label was applied after this receipt, even if
    /// someone has since cleared it. A failed read defers reconciliation.
    fn routed_since(&mut self, pr: u32, receipt: u64) -> Result<bool, String>;
    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String>;
    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String>;
    /// Replace a comment's body.
    fn patch(&mut self, comment: u64, body: &str) -> Result<(), String>;
}

/// Close each due cycle, in `due`'s order: the cap record first, then the
/// operator routing, then the consumption record marked `routing=restored`.
/// A write that fails is retried on a later tick (nothing else changed).
/// Returns the PRs whose cap record was posted.
pub fn apply<F: CloseForge>(mut forge: Option<&mut F>, due: &[(u32, Due)]) -> Vec<u32> {
    let mut posted = Vec::new();
    for (pr, d) in due {
        let Some(f) = forge.as_deref_mut() else {
            continue;
        };
        let mut closed = !d.close;
        if d.close {
            match f.comment(*pr, &close_cap_comment(&d.cycle)) {
                Ok(()) => closed = true,
                Err(e) => log::warn!(
                    "doctor_grant: posting the cap record on PR #{pr} failed: {e}; retrying"
                ),
            }
        }
        if closed && d.route {
            if let Err(e) = restore_routing(f, *pr, &d.cycle) {
                log::warn!("doctor_grant: restoring operator routing on PR #{pr}: {e}; retrying");
            }
        }
        if closed && d.close {
            posted.push(*pr);
        }
    }
    posted
}

/// Label and receipt are separate forge writes. On retry the label's
/// timeline event survives both a lost PATCH and a human clearing the inbox.
fn restore_routing(forge: &mut impl CloseForge, pr: u32, cycle: &Consumed) -> Result<(), String> {
    let body = restored_body(&cycle.body).ok_or("malformed grant receipt")?;
    if !forge.routed_since(pr, cycle.comment)? {
        forge.add_label(pr, OPERATOR)?;
    }
    forge.patch(cycle.comment, &body)
}

fn routed_since_receipt(events: &[Value], receipt: u64) -> Option<bool> {
    let at = events
        .iter()
        .position(|e| e["event"] == "commented" && e["id"].as_u64() == Some(receipt))?;
    Some(
        events[at + 1..]
            .iter()
            .any(|e| e["event"] == "labeled" && e["label"]["name"] == OPERATOR),
    )
}

fn routed_since(gh: &Gh, pr: u32, receipt: u64) -> Result<bool, String> {
    let repo = gh.write_repo.as_ref().map_err(Clone::clone)?;
    crate::claim_reconciliation::verdict_send_back::issue_timeline(&gh.bin, &gh.root, repo, pr)
        .and_then(|events| routed_since_receipt(&events, receipt))
        .ok_or_else(|| format!("could not verify inbox history for receipt {receipt}"))
}

struct GhClose {
    gh: Gh,
}

/// A failed comment POST's bounded reason.
fn post_failure(e: crate::cli::pr_lease::PostFailure) -> String {
    match e {
        crate::cli::pr_lease::PostFailure::WriterLimited(limited) => format!("{limited:?}"),
        crate::cli::pr_lease::PostFailure::Other(reason) => reason,
    }
}

impl CloseForge for GhClose {
    fn routed_since(&mut self, pr: u32, receipt: u64) -> Result<bool, String> {
        routed_since(&self.gh, pr, receipt)
    }

    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String> {
        self.gh
            .post_detail(u64::from(pr), body)
            .map(|_| ())
            .map_err(post_failure)
    }

    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String> {
        self.gh
            .add_label(u64::from(pr), label)
            .then_some(())
            .ok_or_else(|| "the write did not hold".to_string())
    }

    fn patch(&mut self, comment: u64, body: &str) -> Result<(), String> {
        self.gh.patch(comment, body).map_err(|gone| {
            if gone {
                "the record is gone"
            } else {
                "the edit failed"
            }
            .to_string()
        })
    }
}

/// `due` minus the cycles whose cap record this process already posted: the
/// marker read is cached per row revision, so a tick inside the forge's
/// read-after-write lag would post a second copy.
fn unposted(slug: &str, due: Vec<(u32, Due)>, ledger: &mut Ledger) -> Vec<(u32, Due)> {
    due.into_iter()
        .map(|(pr, mut d)| {
            if d.close
                && ledger
                    .closed
                    .get(&(slug.to_string(), pr))
                    .is_some_and(|grant| *grant >= d.cycle.grant)
            {
                d.close = false;
            }
            (pr, d)
        })
        .filter(|(_, d)| d.close || d.route)
        .collect()
}

/// The production entry, once per repo per gather: the lifecycle spans of
/// the grants the markers show, then the closes `rows` and this tick's
/// `markers` ask for, posted unless the listing is stale. Returns how many
/// cap records were posted.
pub fn tick(
    slug: &str,
    root: &Path,
    gh_bin: &Path,
    rows: &[RestIssue],
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
    stale_listing: bool,
) -> usize {
    if stale_listing {
        return 0;
    }
    for (pr, m) in markers {
        observe(slug, *pr, m, heads.get(pr).map(String::as_str));
    }
    let owed = due(rows, markers, heads);
    if owed.is_empty() {
        return 0;
    }
    let owed = {
        let mut ledger = ledger()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unposted(slug, owed, &mut ledger)
    };
    if owed.is_empty() {
        return 0;
    }
    let gh = Gh {
        bin: gh_bin.to_path_buf(),
        root: root.to_path_buf(),
        write_repo: write_target(root),
    };
    let writes = !crate::rate_limit_breaker::global_skip_pass("doctor_grant")
        && crate::write_scope::gate_repo_with(
            root,
            slug,
            gh_bin,
            "doctor cycle grant close (#17447)",
        );
    let posted = if writes {
        apply(Some(&mut GhClose { gh }), &owed)
    } else {
        apply(None::<&mut GhClose>, &owed)
    };
    {
        let mut ledger = ledger()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pr in &posted {
            if let Some((_, d)) = owed.iter().find(|(p, _)| p == pr) {
                ledger.closed.insert((slug.to_string(), *pr), d.cycle.grant);
            }
        }
    }
    for pr in &posted {
        log::warn!(
            "work_finder: {slug}: PR #{pr} back at the rework cap: the granted Doctor cycle ended \
             in a blocking review (#17447)"
        );
    }
    posted.len()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "doctor_grant_tests.rs"]
mod tests;
