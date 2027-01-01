//! The cycle grant's forge side (#17447): the consumption that makes a
//! grant single-use, and the gather pass that closes a granted cycle and
//! emits the grant's lifecycle spans. The rules and parsers are
//! [`crate::champion_hold::doctor_grant`].
//!
//! # Consumption (the step spawn)
//!
//! Under the PR lease, the dispatcher verifies the current grant, head and
//! holds, then reserves the grant with a durable receipt before spawning.
//! A confirmed refusal is saved locally until the forge records cancellation.
//! An unknown launch stays reserved to preserve single use.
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
//! later removal is never undone). A consumption that found the label
//! already off (`routing=kept`) took nothing off, so this pass restores
//! nothing: Champion's Capped-PR Recovery Pass routes that cap episode
//! instead ([`crate::champion_hold::capped_routing`], #17616).
//!
//! # Telemetry
//!
//! One `doctor_grant.issued` span per grant a daemon first sees at the PR's
//! head, one `doctor_grant.expired` per grant it first sees unconsumed at
//! another verified head or superseded by a newer grant, one
//! `doctor_grant.consumed` per consumption, emitted by
//! the dispatcher that consumed, and one `doctor_grant.refused` per grant
//! and reason for a grant that stands at the PR's head and admits no Doctor
//! step (#17778). A process-wide ledger keeps a repeated tick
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
    canonical_labels, decide_pr, Inputs, LinkedIssueLabels, PullInput, PullMarkers, Step,
    TrustedComments, Verdict,
};

/// The spawn refusals of a granted Doctor step (the `loom.dispatch.step`
/// span's reason).
pub const REASON_UNVERIFIED: &str = "grant_unverified";
pub const REASON_CONSUMED: &str = "grant_consumed";
pub const REASON_STALE: &str = "grant_stale";
pub const REASON_GONE: &str = "grant_gone";
pub const REASON_ROUTING: &str = "grant_routing";

const REFUSAL_KEY: &str = "loom.doctor_grant.refusal";
const EXPIRY_KEY: &str = "loom.doctor_grant.expiry";

const OPERATOR: &str = "loom:operator";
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
    /// The refusal reasons already reported for a grant, in first-seen order.
    refused: HashMap<(String, u32, u64), Vec<String>>,
}

const ISSUED: u8 = 1;
const EXPIRED: u8 = 2;
const CONSUMED: u8 = 4;
const REFUSED: u8 = 8;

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

/// Whether this caller is the one to report `reason` for grant `id` on `pr`:
/// the first in this process to see that reason. A grant refused for a new
/// reason is reported again; returning to an earlier reason is not.
fn claim_refusal(slug: &str, pr: u32, id: u64, reason: &str) -> bool {
    let mut ledger = ledger()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (slug.to_string(), pr, id);
    let seen = ledger.refused.entry(key).or_default();
    if seen.iter().any(|r| r == reason) {
        return false;
    }
    seen.push(reason.to_string());
    true
}

/// The lifecycle transitions, as span attributes name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    Issued,
    Expired,
    Consumed,
    /// A grant standing at the PR's head that the draw refused (#17778).
    Refused,
}

impl Transition {
    fn bit(self) -> u8 {
        match self {
            Transition::Issued => ISSUED,
            Transition::Expired => EXPIRED,
            Transition::Consumed => CONSUMED,
            Transition::Refused => REFUSED,
        }
    }

    fn name(self) -> crate::telemetry::trace::SpanName {
        use crate::telemetry::trace::SpanName as S;
        match self {
            Transition::Issued => S::DoctorGrantIssued,
            Transition::Expired => S::DoctorGrantExpired,
            Transition::Consumed => S::DoctorGrantConsumed,
            Transition::Refused => S::DoctorGrantRefused,
        }
    }

    fn token(self) -> &'static str {
        match self {
            Transition::Issued => "issued",
            Transition::Expired => "expired",
            Transition::Consumed => "consumed",
            Transition::Refused => "refused",
        }
    }
}

/// One `doctor_grant.<transition>` span: an instant span, its own root,
/// naming the repo, PR, the granted head and the grant comment. `detail` is
/// the one attribute a transition adds: a refusal's or an expiry's reason.
fn emit(
    slug: &str,
    pr: u32,
    grant: &Grant,
    cap: &'static str,
    transition: Transition,
    detail: Option<(&str, &str)>,
) {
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
    if let Some((key, value)) = detail {
        attributes.insert(key.to_string(), value.to_string());
    }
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
    let report = |grant: &Grant, transition: Transition, expiry: Option<&str>| {
        if claim(slug, pr, grant.id, transition.bit()) {
            let detail = expiry.map(|cause| (EXPIRY_KEY, cause));
            emit(slug, pr, grant, cap_of(markers), transition, detail);
        }
    };
    for grant in &markers.superseded_grants {
        report(grant, Transition::Expired, Some("superseded"));
    }
    if let (Some(grant), Some(head)) =
        (&markers.cycle_grant, head.filter(|h| doctor_grant::full_head(h)))
    {
        if grant.is_at(Some(head)) {
            report(grant, Transition::Issued, None);
        } else {
            report(grant, Transition::Expired, Some("head_moved"));
        }
    }
}

/// Record the consumption of `grant` on `pr`: its one `consumed` span.
pub(crate) fn note_consumed(slug: &str, pr: u32, grant: &Grant) {
    if claim(slug, pr, grant.id, CONSUMED) {
        emit(slug, pr, grant, "consumed", Transition::Consumed, None);
    }
}

/// #17778: a grant that stands at the PR's head and admits no Doctor step
/// is reported, not passed over as `blocked`. One `doctor_grant.refused`
/// span with the reason, and one warning, per grant and reason per daemon.
fn note_refusal(slug: &str, pull: &PullInput, unbound: &PullMarkers) {
    let Some(grant) = &pull.markers.cycle_grant else {
        return;
    };
    let Some(reason) = pull
        .grant_refusal(&canonical_labels(&pull.labels))
        .filter(|reason| *reason != "cap_lifted")
    else {
        return;
    };
    let pr = pull.number;
    if !claim_refusal(slug, pr, grant.id, reason) {
        return;
    }
    log::warn!(
        "work_finder: {slug}: PR #{pr}: the Doctor cycle grant (comment {}) at {} stands but \
         admits no Doctor step: {reason}",
        grant.id,
        grant.head
    );
    // Binding can add a cap when a consumed cycle still stops Doctor at this
    // head. The unbound markers identify caps already present on the thread.
    let cap = if !unbound.doctor_cycle_capped && pull.markers.doctor_cycle_capped {
        "consumed_cycle"
    } else {
        cap_of(unbound)
    };
    emit(slug, pr, grant, cap, Transition::Refused, Some((REFUSAL_KEY, reason)));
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
    fn refusal_root(&self) -> Option<&Path>;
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
    body: String,
    restore_routing: bool,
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
            .with_cycle_grant(&trusted, policy, &format!("{}#{pr}", forge.repo()));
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
    // A receipt still marked removed owes the inbox, even across a push
    // without handback whose roll record has not arrived yet. Transfer that
    // debt before the new receipt supersedes its predecessor.
    let pending_routing = pull
        .markers
        .grant_cycle
        .filter(|cycle| cycle.routing_removed);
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
        "{}\n{}",
        consumed_body(grant, restore_routing),
        doctor_grant::dispatch_marker(sweep)
    );
    // A POST can commit even when the caller receives no ID. Until this
    // dispatch acknowledges its particular receipt, every host can recover
    // it under the Doctor lease without guessing whether a child started.
    let preparing = format!("{body}\n{}", doctor_grant::PREPARING);
    let comment = forge
        .comment(pr, &preparing)
        .map_err(|e| StepRefusal::new(REASON_UNVERIFIED, format!("PR #{pr} grant receipt: {e}")))?;
    let receipt = Receipt {
        comment,
        body,
        restore_routing,
    };
    if routed {
        let remove = match forge.live_pull(pr) {
            Some(current)
                if grant.is_at(Some(&current.head))
                    && !crate::operator_decision::render::has_decision_block(&current.body) =>
            {
                forge.remove_label(pr, OPERATOR)
            }
            _ => Err(format!("PR #{pr}'s head or decision changed before removing routing")),
        };
        if let Err(e) = remove {
            cancel(forge, pr, grant, &receipt)?;
            return Err(StepRefusal::new(REASON_ROUTING, e));
        }
    }
    if let Err(error) = forge.patch(comment, &receipt.body) {
        cancel(forge, pr, grant, &receipt)?;
        return Err(StepRefusal::new(REASON_UNVERIFIED, error));
    }
    Ok(receipt)
}

/// Persist a confirmed refusal before any forge writes. The per-receipt
/// record survives a daemon restart and cannot cancel a later pass.
fn refusal_path(root: Option<&Path>, pr: u32, grant: u64, receipt: u64) -> Option<PathBuf> {
    Some(
        root?
            .join(".loom/state/doctor-grant-refusals")
            .join(format!("{pr}-{grant}-{receipt}")),
    )
}

fn remember_refusal(root: Option<&Path>, pr: u32, grant: u64, receipt: u64) -> Option<PathBuf> {
    let path = refusal_path(root, pr, grant, receipt)?;
    if let Err(error) = crate::fs_util::write_atomic(&path, b"", Default::default()) {
        log::warn!("doctor_grant: could not retain refusal of receipt {receipt}: {error}");
        return None;
    }
    Some(path)
}

fn forget_refusal(path: Option<PathBuf>) {
    if let Some(path) = path {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::warn!("doctor_grant: removing refusal record {}: {error}", path.display());
            }
        }
    }
}

fn with_local_refusal(mut cycle: Consumed, root: Option<&Path>, pr: u32) -> Consumed {
    cycle.cancel_pending |= cycle.result.is_none()
        && !cycle.no_fix
        && refusal_path(root, pr, cycle.grant, cycle.comment).is_some_and(|path| path.is_file());
    cycle
}

fn cancel(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    receipt: &Receipt,
) -> Result<(), StepRefusal> {
    let journal = remember_refusal(forge.refusal_root(), pr, grant.id, receipt.comment);
    publish_cancellation(forge, pr, grant, receipt, journal)
}

/// Publish cancellation before restoring routing. Once the forge has the
/// proof, any dispatcher can finish the remaining writes.
fn publish_cancellation(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    receipt: &Receipt,
    journal: Option<PathBuf>,
) -> Result<(), StepRefusal> {
    let failed = |e| {
        StepRefusal::new(
            REASON_ROUTING,
            format!("PR #{pr} could not restore grant {}: {e}", grant.id),
        )
    };
    let body = if receipt.restore_routing {
        receipt
            .body
            .replacen(" -->", &format!(" {} -->", doctor_grant::CANCEL_PENDING), 1)
    } else {
        cancelled_body(grant.id, false)
    };
    if let Err(patch_error) = forge.patch(receipt.comment, &body) {
        let proof = doctor_grant::cancellation_proof(grant.id, receipt.comment);
        forge.comment(pr, &proof).map_err(|post_error| {
            failed(format!("{patch_error}; recording the launch refusal also failed: {post_error}"))
        })?;
        forget_refusal(journal);
        return Ok(());
    }
    forget_refusal(journal);
    if !receipt.restore_routing {
        return Ok(());
    }
    let live = forge.live_pull(pr);
    if let Some(live) = live.filter(|live| {
        grant.is_at(Some(&live.head)) && crate::work_finder::is_blocked_hold(&live.labels)
    }) {
        if !has(&live.labels, OPERATOR)
            && !forge.routed_since(pr, receipt.comment).map_err(failed)?
        {
            forge.add_label(pr, OPERATOR).map_err(failed)?;
        }
        forge
            .patch(receipt.comment, &cancelled_body(grant.id, true))
            .map_err(failed)?;
    }
    Ok(())
}

fn cancelled_body(id: u64, restored: bool) -> String {
    let routing = if restored { "restored" } else { "kept" };
    let prefix = doctor_grant::CANCELLED;
    format!("{prefix}grant={id} routing={routing} -->\nDoctor did not launch. The grant is available for retry.")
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

    fn refusal_root(&self) -> Option<&Path> {
        Some(self.root)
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

/// A reservation stays exclusive through the wrapper's preflight. The
/// receipt also keeps a launch with no conclusive evidence from being retried.
#[derive(Debug)]
pub(crate) struct Reservation {
    pub(crate) refusal_nonce: uuid::Uuid,
    gh: Gh,
    slug: String,
    pr: u32,
    grant: Grant,
    receipt: Receipt,
    sweep: String,
}

impl Reservation {
    pub(crate) fn started(&self) {
        note_consumed(&self.slug, self.pr, &self.grant);
    }

    pub(crate) fn cancel(&self) -> Result<(), StepRefusal> {
        let root = &self.gh.root;
        let journal = remember_refusal(Some(root), self.pr, self.grant.id, self.receipt.comment);
        let policy = TrustPolicy::for_root(root);
        if !crate::cli::pr_lease::doctor_dispatch_owns(&self.gh, &policy, self.pr, &self.sweep) {
            return Err(StepRefusal::new(
                REASON_UNVERIFIED,
                "the Doctor grant lease is no longer verified",
            ));
        }
        let mut forge = GhConsume {
            gh: self.gh.clone(),
            root,
            slug: &self.slug,
        };
        publish_cancellation(&mut forge, self.pr, &self.grant, &self.receipt, journal)
    }
}

pub(crate) fn launch<T>(
    target: Option<&(PathBuf, PathBuf, String)>,
    pr: u32,
    grant: &Grant,
    sweep: &str,
    spawn: impl FnOnce(uuid::Uuid) -> Result<T, StepRefusal>,
) -> Result<(T, Option<Reservation>), StepRefusal> {
    let Some((gh_bin, root, slug)) = target else {
        return Err(StepRefusal::new(REASON_UNVERIFIED, format!("PR #{pr} has no listing target")));
    };
    if !supports_grants(root) {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            "Doctor cycle grants require a GitHub PR lease",
        ));
    }
    let gh = Gh {
        bin: gh_bin.clone(),
        root: root.clone(),
        write_repo: write_target(root),
    };
    let policy = TrustPolicy::for_root(root);
    if !gh
        .write_repo
        .as_ref()
        .is_ok_and(|repo| repo.eq_ignore_ascii_case(slug))
        || !crate::cli::pr_lease::doctor_dispatch_owns(&gh, &policy, pr, sweep)
    {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            "the Doctor grant lease is not verified for this repository",
        ));
    }
    let refusal_nonce = uuid::Uuid::new_v4();
    let (child, receipt) = launch_with(
        &mut GhConsume {
            gh: gh.clone(),
            root,
            slug,
        },
        pr,
        grant,
        &policy,
        sweep,
        || spawn(refusal_nonce),
    )?;
    let reservation = Reservation {
        refusal_nonce,
        gh,
        slug: slug.clone(),
        pr,
        grant: grant.clone(),
        receipt,
        sweep: sweep.to_owned(),
    };
    Ok((child, Some(reservation)))
}

fn supports_grants(root: &Path) -> bool {
    !crate::gitea_read::on_gitea(root)
}

fn launch_with<T>(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    policy: &TrustPolicy,
    sweep: &str,
    spawn: impl FnOnce() -> Result<T, StepRefusal>,
) -> Result<(T, Receipt), StepRefusal> {
    let receipt = consume_with(forge, pr, grant, policy, sweep)?;
    match spawn() {
        Ok(child) => Ok((child, receipt)),
        Err(failure) => {
            cancel(forge, pr, grant, &receipt)?;
            Err(failure)
        }
    }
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
    pub head: String,
}

/// The held PRs among `rows` whose granted cycle the gather must close.
/// `heads` is each PR's head as the open-PR listing gave it (a PR with no
/// vouched head is never touched). A streak the thrash pass is recording
/// this tick ([`PullMarkers::thrash_record_due`]) needs no second record.
/// Reads confirmed refusals retained locally through a forge outage.
#[must_use]
pub fn due(
    rows: &[RestIssue],
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
    refusal_root: Option<&Path>,
) -> Vec<(u32, Due)> {
    rows.iter()
        .filter(|r| r.is_pull_request)
        .filter_map(|r| {
            let d = current_due(
                &r.labels,
                markers.get(&r.number)?,
                heads.get(&r.number)?,
                refusal_root,
                r.number,
            )?;
            Some((r.number, d))
        })
        .collect()
}

fn current_due(
    labels: &[String],
    markers: &PullMarkers,
    head: &str,
    refusal_root: Option<&Path>,
    pr: u32,
) -> Option<Due> {
    if !doctor_grant::full_head(head)
        || !crate::work_finder::is_blocked_hold(labels)
        || has(labels, TREATING)
        || has(labels, "loom:frozen")
    {
        return None;
    }
    let mut cycle = with_local_refusal(markers.grant_cycle.clone()?, refusal_root, pr);
    // A submitted head that has reached approval follows its ordinary
    // review/ratification close, even if Doctor's process was still winding
    // down at the roll. Only that close decides when the inbox is due.
    if cycle.handed_back_at(Some(head))
        && has(labels, "loom:pr")
        && !has(labels, "loom:changes-requested")
    {
        cycle.roll = None;
    }
    let close = markers.thrash_record_due.is_none() && cycle.close_due(Some(head));
    let route = !has(labels, "loom:review-requested")
        && !has(labels, "loom:reviewing")
        && (cycle.roll.is_some()
            || cycle.routing_due_at(Some(head))
            || (cycle.cancel_pending && head.eq_ignore_ascii_case(&cycle.head)));
    (close || route).then(|| Due {
        close,
        route,
        cycle,
        head: head.to_owned(),
    })
}

fn still_due(planned: &Due, mut live: Due) -> Option<Due> {
    if live.cycle.grant != planned.cycle.grant
        || live.cycle.comment != planned.cycle.comment
        || !live.head.eq_ignore_ascii_case(&planned.head)
    {
        return None;
    }
    live.close &= planned.close;
    live.route &= planned.route;
    (live.close || live.route).then_some(live)
}

/// The forge I/O the close pass needs, so tests run without a network.
pub trait CloseForge {
    /// Re-read due work while excluding concurrent Doctor claims.
    fn with_current(
        &mut self,
        pr: u32,
        planned: &Due,
        write: impl FnOnce(&mut Self, &Due) -> bool,
    ) -> bool;

    /// Whether the inbox label was applied after this receipt, even if
    /// someone has since cleared it. A failed read defers reconciliation.
    fn routed_since(&mut self, pr: u32, receipt: u64) -> Result<bool, String>;
    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String>;
    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String>;
    /// Replace a comment's body.
    fn patch(&mut self, comment: u64, body: &str) -> Result<(), String>;
    fn refusal_root(&self) -> Option<&Path>;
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
        if f.with_current(*pr, d, |forge, current| apply_current(forge, *pr, current)) {
            posted.push(*pr);
        }
    }
    posted
}

fn apply_current(forge: &mut impl CloseForge, pr: u32, due: &Due) -> bool {
    if due.close {
        if let Err(e) = forge.comment(pr, &close_cap_comment(&due.cycle)) {
            log::warn!("doctor_grant: posting the cap record on PR #{pr} failed: {e}; retrying");
            return false;
        }
    }
    if due.route {
        if let Err(e) = restore_routing(forge, pr, &due.cycle, &due.head) {
            log::warn!("doctor_grant: restoring operator routing on PR #{pr}: {e}; retrying");
        }
    }
    due.close
}

/// Label and receipt are separate forge writes. On retry the label's
/// timeline event survives both a lost PATCH and a human clearing the inbox.
fn restore_routing(
    forge: &mut impl CloseForge,
    pr: u32,
    cycle: &Consumed,
    head: &str,
) -> Result<(), String> {
    if cycle.routing_removed && !forge.routed_since(pr, cycle.comment)? {
        forge.add_label(pr, OPERATOR)?;
    }
    let body = if cycle.cancel_pending {
        cancelled_body(cycle.grant, cycle.routing_removed)
    } else if let Some(settled) = cycle.settled_roll_body(head) {
        settled
    } else {
        restored_body(&cycle.body).ok_or("malformed grant receipt")?
    };
    forge.patch(cycle.comment, &body)?;
    if cycle.cancel_pending {
        forget_refusal(refusal_path(forge.refusal_root(), pr, cycle.grant, cycle.comment));
    }
    Ok(())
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
    slug: String,
}

impl GhClose {
    fn current(&self, pr: u32, planned: &Due, policy: &TrustPolicy) -> Option<Due> {
        let root = &self.gh.root;
        let doc = crate::cli::forge_verdict_cmd::read_pull(&self.slug, pr.into(), root)?;
        if doc["state"] != "open" {
            return None;
        }
        let head = doc.pointer("/head/sha")?.as_str()?;
        let labels = crate::verdict_gate::label_names(&doc)?;
        let records = crate::comment_trust::records::fetch_trusted_comments(
            &self.slug,
            &pr.to_string(),
            root,
            false,
        )?;
        let records = TrustedComments::filtered(policy, records);
        let markers = PullMarkers::from_trusted_bounded(
            &records,
            &self.slug,
            pr,
            crate::hyperparams::review_thrash_heads(root),
        )
        .with_cycle_grant(&records, policy, &format!("{}#{pr}", self.slug));
        still_due(planned, current_due(&labels, &markers, head, Some(root), pr)?)
    }
}

/// A failed comment POST's bounded reason.
fn post_failure(e: crate::cli::pr_lease::PostFailure) -> String {
    match e {
        crate::cli::pr_lease::PostFailure::WriterLimited(limited) => format!("{limited:?}"),
        crate::cli::pr_lease::PostFailure::ContentBlocked(block) => block.stderr_line(),
        crate::cli::pr_lease::PostFailure::Other(reason) => reason,
    }
}

impl CloseForge for GhClose {
    fn with_current(
        &mut self,
        pr: u32,
        planned: &Due,
        write: impl FnOnce(&mut Self, &Due) -> bool,
    ) -> bool {
        let gh = self.gh.clone();
        let policy = TrustPolicy::for_root(&gh.root);
        crate::cli::pr_lease::with_doctor_reconciliation_lease(&gh, pr, &policy, || {
            self.current(pr, planned, &policy)
                .is_some_and(|current| write(self, &current))
        })
        .unwrap_or(false)
    }

    fn refusal_root(&self) -> Option<&Path> {
        Some(&self.gh.root)
    }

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
    inputs: &Inputs,
    root: &Path,
    gh_bin: &Path,
    rows: &[RestIssue],
    markers: &HashMap<u32, PullMarkers>,
    heads: &HashMap<u32, String>,
    stale_listing: bool,
) -> usize {
    if stale_listing || !supports_grants(root) {
        return 0;
    }
    let slug = inputs.repo.slug.as_str();
    for (pr, m) in markers {
        observe(slug, *pr, m, heads.get(pr).map(String::as_str));
    }
    // Refusals use the exact head-bound pull inputs the classifier read.
    for pull in &inputs.pulls {
        if let Some(unbound) = markers.get(&pull.number) {
            note_refusal(slug, pull, unbound);
        }
    }
    let owed = due(rows, markers, heads, Some(root));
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
    let posted = if writes
        && gh
            .write_repo
            .as_ref()
            .is_ok_and(|repo| repo.eq_ignore_ascii_case(slug))
    {
        apply(
            Some(&mut GhClose {
                gh,
                slug: slug.to_owned(),
            }),
            &owed,
        )
    } else {
        Vec::new()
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
