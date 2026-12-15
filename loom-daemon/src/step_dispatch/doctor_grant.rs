//! The cycle grant's forge side (#17447): the consumption that makes a
//! grant single-use, and the gather pass that closes a granted cycle and
//! emits the grant's lifecycle spans. The rules and parsers are
//! [`crate::champion_hold::doctor_grant`].
//!
//! # Consumption (the step spawn)
//!
//! A Doctor step the classifier drew under a grant carries it
//! ([`crate::work_finder::step_item::Item::cycle_grant`]). Once the step
//! holds the PR's Doctor lease — the one mutex two hosts share —
//! [`consume_with`] re-reads the trusted thread and the PR's live head, and
//! only then spends the grant: it takes the recovery pass's `loom:operator`
//! off (Doctor's own gate refuses that label) and posts one record opening
//! with [`CONSUMED_PREFIX`]. The record is durable and shared, so repeated
//! ticks, a competing host with a stale marker cache, and a restart all read
//! the grant as spent; a second dispatcher that reaches the lease finds the
//! record on its re-read and is refused `grant_consumed`. Nothing else is
//! consumed: a stale head (`grant_stale`), an unreadable thread or PR
//! (`grant_unverified`) or a label write that failed (`grant_routing`)
//! refuse the step with the grant unspent.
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
//! another head, and one `doctor_grant.consumed` per consumption, emitted by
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
use crate::work_finder::step_item::PullMarkers;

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
    closed: HashMap<(String, u32), usize>,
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

/// Emit the transitions a read of `markers` shows for the first time in
/// this process: a standing grant at the PR's head is `issued`, at another
/// head or with no vouched head it is `expired`. `consumed` is the
/// consuming dispatcher's to emit ([`consume_with`]). Pure but for the
/// ledger.
pub fn observe(slug: &str, pr: u32, markers: &PullMarkers, head: Option<&str>) {
    let Some(grant) = markers.cycle_grant.as_ref() else {
        return;
    };
    let transition = if grant.is_at(head) {
        Transition::Issued
    } else {
        Transition::Expired
    };
    if claim(slug, pr, grant.id, transition.bit()) {
        emit(slug, pr, grant, cap_of(markers), transition);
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
pub trait ConsumeForge {
    /// The PR's trusted comments, oldest first, read live; `None` when
    /// unreadable.
    fn trusted_comments(&mut self, pr: u32) -> Option<Vec<Value>>;
    /// The open PR's live head and labels; `None` when unreadable or closed.
    fn head_and_labels(&mut self, pr: u32) -> Option<(String, Vec<String>)>;
    /// Post a comment; the text is logged on failure.
    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String>;
    /// Remove one label (absent is success).
    fn remove_label(&mut self, pr: u32, label: &str) -> Result<(), String>;
    /// Add one label back, undoing a removal whose consumption did not land.
    fn add_label(&mut self, pr: u32, label: &str) -> Result<(), String>;
}

/// Whether `labels` carry the label, under any of its names.
fn has(labels: &[String], label: &str) -> bool {
    labels.iter().any(|l| l == label)
}

/// Spend `grant` on `pr`: verify it still stands for the PR's live head,
/// take the operator routing off, post the one consumption record. Returns
/// whether the routing came off. Every refusal leaves the grant unspent.
pub fn consume_with(
    forge: &mut impl ConsumeForge,
    pr: u32,
    grant: &Grant,
    policy: &TrustPolicy,
) -> Result<bool, StepRefusal> {
    let Some(records) = forge.trusted_comments(pr) else {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            format!("PR #{pr}'s comments could not be re-read; the cycle grant is unspent"),
        ));
    };
    let reading = doctor_grant::read(&records, policy);
    match &reading.standing {
        Some(standing) if standing.id == grant.id && standing.head == grant.head => {}
        Some(_) => {
            return Err(StepRefusal::new(
                REASON_GONE,
                format!("PR #{pr}'s latest cycle grant is not the one this step drew under"),
            ));
        }
        None if reading.consumed.is_some() => {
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
    let Some((head, labels)) = forge.head_and_labels(pr) else {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            format!("PR #{pr}'s head could not be re-read; the cycle grant is unspent"),
        ));
    };
    if !grant.is_at(Some(&head)) {
        return Err(StepRefusal::new(
            REASON_STALE,
            format!(
                "PR #{pr} is at head {}, not the granted {}; the grant admits nothing here",
                &head[..head.len().min(12)],
                &grant.head[..grant.head.len().min(12)]
            ),
        ));
    }
    let routed = has(&labels, OPERATOR);
    if routed {
        forge.remove_label(pr, OPERATOR).map_err(|e| {
            StepRefusal::new(REASON_ROUTING, format!("`{OPERATOR}` stayed on PR #{pr}: {e}"))
        })?;
    }
    match forge.comment(pr, &consumed_body(grant, routed)) {
        Ok(()) => Ok(routed),
        Err(e) => {
            // The record is what spends the grant; without it the label
            // goes back, so the retry on the next tick finds the PR as it
            // was and the close can still restore the routing.
            if routed {
                // Put the label back: the grant is unspent, so the retry on
                // the next tick must find the PR as it was.
                if let Err(undo) = forge.add_label(pr, OPERATOR) {
                    log::warn!(
                        "doctor_grant: PR #{pr}: the consumption record failed ({e}) and \
                         `{OPERATOR}` could not be put back ({undo})"
                    );
                }
            }
            Err(StepRefusal::new(
                REASON_UNVERIFIED,
                format!(
                    "PR #{pr}'s consumption record could not be posted ({e}); the grant is \
                         unspent"
                ),
            ))
        }
    }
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

    fn head_and_labels(&mut self, pr: u32) -> Option<(String, Vec<String>)> {
        let (open, head, labels) = self.gh.pr_head(u64::from(pr))?;
        open.then_some((head, labels))
    }

    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String> {
        self.gh
            .post_detail(u64::from(pr), body)
            .map(|_| ())
            .map_err(post_failure)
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

/// [`consume_with`] on the forge of `target` (the registry's `(gh, root,
/// slug)`): what a granted Doctor step runs once it holds the PR's lease,
/// and the one emitter of the grant's `consumed` span. `None` with no
/// target: nothing can be verified, so nothing is spent.
pub fn consume(
    target: Option<&(PathBuf, PathBuf, String)>,
    pr: u32,
    grant: &Grant,
) -> Result<bool, StepRefusal> {
    let Some((gh_bin, root, slug)) = target else {
        return Err(StepRefusal::new(
            REASON_UNVERIFIED,
            format!("PR #{pr} has no listing target; the cycle grant is unspent"),
        ));
    };
    let gh = Gh {
        bin: gh_bin.clone(),
        root: root.clone(),
        write_repo: write_target(root),
    };
    let policy = TrustPolicy::for_root(root);
    let routed = consume_with(&mut GhConsume { gh, slug, root }, pr, grant, &policy)?;
    note_consumed(slug, pr, grant);
    log::warn!(
        "sweep_registry: {slug}: PR #{pr} cycle grant consumed at head {}: one Doctor pass under \
         {by}'s scope (#17447)",
        &grant.head[..grant.head.len().min(12)],
        by = grant.by
    );
    Ok(routed)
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
            let close = m.thrash_record_due.is_none() && cycle.close_due(Some(head)).is_some();
            let blocked = cycle.blocked_at_current(Some(head));
            let route = cycle.routing_removed
                && blocked
                && r.labels.iter().any(|l| l == CHANGES)
                && !r.labels.iter().any(|l| l == OPERATOR || l == TREATING);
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
            match f.add_label(*pr, OPERATOR) {
                Ok(()) => {
                    if let Some(body) = restored_body(d.cycle.body.as_str()) {
                        if let Err(e) = f.patch(d.cycle.comment, &body) {
                            log::warn!(
                                "doctor_grant: marking the consumption on PR #{pr} restored \
                                 failed: {e}; the routing label is on"
                            );
                        }
                    }
                }
                Err(e) => log::warn!(
                    "doctor_grant: `{OPERATOR}` could not go back on PR #{pr}: {e}; retrying"
                ),
            }
        }
        if closed && d.close {
            posted.push(*pr);
        }
    }
    posted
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
                    .is_some_and(|at| *at >= d.cycle.at)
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
    for (pr, m) in markers {
        observe(slug, *pr, m, heads.get(pr).map(String::as_str));
    }
    let owed = due(rows, markers, heads);
    if stale_listing || owed.is_empty() {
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
                ledger.closed.insert((slug.to_string(), *pr), d.cycle.at);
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
