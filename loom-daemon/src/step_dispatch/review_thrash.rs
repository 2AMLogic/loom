//! The thrash bound's cap record (#17167): what the gather writes when
//! [`crate::champion_hold::review_thrash`] fires on a held PR.
//!
//! The detector answers from the PR's trusted comments, which the gather
//! already reads for every `loom:blocked` PR ([`super::gather`]'s marker
//! read); [`PullMarkers::thrash_record_due`] is a fired streak with no cap
//! record after it. This pass posts that record — [`Thrash::cap_comment`],
//! opening with `champion_hold::DOCTOR_CYCLE_CAP_MARKER` and carrying the
//! per-reviewer, per-head table — once per completed streak: the comment is
//! what makes the next read's record stand, so a post that fails is retried
//! on the next tick, and one that lands is not repeated until a streak
//! completes again at a newer verdict. The marker read is cached per update
//! time and comment count, so a tick inside the forge's read-after-write lag
//! would still see the streak as unrecorded: a process-wide ledger of the
//! completions recorded keeps that tick from posting a second copy.
//!
//! Nothing else is written. The PR is `loom:blocked` already (that is the
//! hold), the verdict label is the reviewer's, and the record is what parks
//! the PR: Champion's Capped-PR Recovery Pass keys on the cap marker after
//! the hold and takes the PR to the operator inbox once (#11905). Two hosts
//! gathering one repo can both post before either reads the other's; the
//! duplicate records the same streak, and the recommendation is the pass's
//! own once.
//!
//! Writes happen only on a fresh listing, behind the write-scope gate (#9548)
//! and the rate-limit breaker. Each record is one `review_thrash.park` span
//! and one `review_thrash.head` span per head of the streak, so each head's
//! count of blocking verdicts per reviewer is on the trace.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::champion_hold::review_thrash::{Reviewer, Thrash};
use crate::forge_listing::RestIssue;
use crate::work_finder::step_item::{PullMarkers, TrustedComments};

/// The held PRs among `rows` whose cap record is due: their markers this
/// tick carry a streak no record stands for. Pure.
#[must_use]
pub fn due(rows: &[RestIssue], markers: &HashMap<u32, PullMarkers>) -> Vec<(u32, Thrash)> {
    rows.iter()
        .filter(|r| r.is_pull_request && crate::work_finder::is_blocked_hold(&r.labels))
        .filter_map(|r| {
            markers
                .get(&r.number)?
                .thrash_record_due
                .clone()
                .map(|thrash| (r.number, thrash))
        })
        .collect()
}

/// The forge I/O the pass needs, so tests run without a network.
pub trait CapForge {
    /// Post the cap record on PR `pr`.
    ///
    /// # Errors
    ///
    /// The forge refused or could not be reached; the text is logged.
    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String>;
}

/// Post each due record, in `due`'s order. A post that fails leaves the
/// streak due (nothing else changed on the PR), so the next tick reads the
/// thread again and posts. Returns what was posted.
pub fn apply<F: CapForge>(mut forge: Option<&mut F>, due: &[(u32, Thrash)]) -> Vec<(u32, Thrash)> {
    let mut posted = Vec::new();
    for (pr, thrash) in due {
        let Some(f) = forge.as_deref_mut() else {
            continue;
        };
        match f.comment(*pr, &thrash.cap_comment()) {
            Ok(()) => posted.push((*pr, thrash.clone())),
            Err(e) => log::warn!("review_thrash: posting the cap record on PR #{pr} failed: {e}"),
        }
    }
    posted
}

/// The streak completions this process has recorded: `(repo, pr)` → the
/// [`Thrash::completed_at`] of the newest record it posted there.
type Ledger = HashMap<(String, u32), usize>;

/// The process-wide [`Ledger`]. In memory only: it resets with the daemon,
/// and the record already on the thread is what holds after that.
fn ledger() -> &'static std::sync::Mutex<Ledger> {
    static LEDGER: std::sync::OnceLock<std::sync::Mutex<Ledger>> = std::sync::OnceLock::new();
    LEDGER.get_or_init(Default::default)
}

/// `due` minus the completions this process already recorded: the marker
/// read is cached per update time and comment count, so a tick that lands
/// inside the forge's read-after-write lag still sees the streak as unrecorded
/// and would post a second copy. A completion only moves forward (it is a
/// position in a thread that only grows), so anything at or before the one
/// recorded was posted.
fn unrecorded(slug: &str, due: Vec<(u32, Thrash)>, ledger: &mut Ledger) -> Vec<(u32, Thrash)> {
    due.into_iter()
        .filter(|(pr, thrash)| {
            ledger
                .get(&(slug.to_string(), *pr))
                .is_none_or(|at| thrash.completed_at > *at)
        })
        .collect()
}

/// Remember the completions of the records just posted.
fn note(slug: &str, posted: &[(u32, Thrash)], ledger: &mut Ledger) {
    for (pr, thrash) in posted {
        ledger.insert((slug.to_string(), *pr), thrash.completed_at);
    }
}

/// The production forge: `gh` through the counted comment path
/// ([`crate::forge_comment`]).
struct GhForge<'a> {
    gh: &'a Path,
    root: &'a Path,
    nwo: &'a str,
}

impl CapForge for GhForge<'_> {
    fn comment(&mut self, pr: u32, body: &str) -> Result<(), String> {
        crate::forge_comment::post_comment(self.gh, Some(self.root), self.nwo, pr, true, body)
            .map(|_| ())
    }
}

/// The production entry, once per repo per gather: the cap records `rows`
/// and this tick's `markers` ask for, posted unless the listing is stale.
/// `gh_bin` is the forge's binary for `root`, `slug` its `owner/repo`.
/// Returns how many records were posted.
pub fn tick(
    slug: &str,
    root: &Path,
    gh_bin: &Path,
    rows: &[RestIssue],
    markers: &HashMap<u32, PullMarkers>,
    stale_listing: bool,
) -> usize {
    let due = due(rows, markers);
    if stale_listing || due.is_empty() {
        return 0;
    }
    // Taken out of the ledger only for the filter, so no lock is held across
    // a forge write.
    let due = {
        let mut recorded = ledger()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        unrecorded(slug, due, &mut recorded)
    };
    let app_derived = due
        .iter()
        .map(|(pr, _)| *pr)
        .filter(|pr| markers.get(pr).is_some_and(|m| m.app_reviewed))
        .collect();
    let due = confirmed(slug, root, due, &app_derived);
    if due.is_empty() {
        return 0;
    }
    // The forge gates — the rate-limit breaker (which counts a skipped pass)
    // and the write scope (which logs a denial) — are consulted only when
    // there is something to write.
    let writes = !crate::rate_limit_breaker::global_skip_pass("review_thrash")
        && crate::write_scope::gate_repo_with(
            root,
            slug,
            gh_bin,
            "review thrash cap record (#17167)",
        );
    let posted = if writes {
        apply(
            Some(&mut GhForge {
                gh: gh_bin,
                root,
                nwo: slug,
            }),
            &due,
        )
    } else {
        apply(None::<&mut GhForge<'_>>, &due)
    };
    note(
        slug,
        &posted,
        &mut ledger()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for (pr, thrash) in &posted {
        log::warn!(
            "work_finder: {slug}: PR #{pr} parked at the review thrash bound: {} consecutive \
             reviewed heads each drew a blocking verdict (#17167)",
            thrash.heads.len()
        );
        emit(slug, *pr, thrash);
    }
    posted.len()
}

/// `due` as it may be recorded. A cap record is durable, and a streak that
/// came from App reviews (`app_derived`), or that could now meet them, can be
/// stale: a saved review page, a later approval, a changed policy. Each such
/// streak is derived again under the current policy from a thread and review
/// history read whole and uncached now. An unread one is left for a later tick.
fn confirmed(
    slug: &str,
    root: &Path,
    due: Vec<(u32, Thrash)>,
    app_derived: &HashSet<u32>,
) -> Vec<(u32, Thrash)> {
    use crate::role_runner::ratification_lane::{AppReviews, Form, GhPrSource};
    let apps = match crate::role_runner::ratification_policy::from_tiers(root) {
        Ok(apps) => apps,
        Err(e) => {
            log::warn!("review_thrash: {slug}: review policy unread, no cap record: {e:#}");
            return Vec::new();
        }
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let heads = crate::hyperparams::review_thrash_heads(root);
    let source = GhPrSource::new(root, slug, &policy);
    still_due(due, apps.form == Form::Comments, app_derived, |pr| {
        let comments = crate::comment_trust::records::fetch_trusted_comments(
            slug,
            &pr.to_string(),
            root,
            false,
        )?;
        let reviews = AppReviews::read(&apps, &source, u64::from(pr)).ok()?;
        let thread = TrustedComments::filtered(&policy, comments)
            .with_app_reviews(reviews, &format!("{slug}#{pr}"));
        PullMarkers::from_trusted_bounded(&thread, slug, pr, heads).thrash_record_due
    })
}

/// The records of `due` that may still be posted: one that App reviews have no
/// part in stands as it is, any other only if `fresh` derives it again.
fn still_due(
    due: Vec<(u32, Thrash)>,
    comments_only: bool,
    app_derived: &HashSet<u32>,
    fresh: impl Fn(u32) -> Option<Thrash>,
) -> Vec<(u32, Thrash)> {
    due.into_iter()
        .filter(|(pr, thrash)| {
            (comments_only && !app_derived.contains(pr)) || fresh(*pr).as_ref() == Some(thrash)
        })
        .collect()
}

/// One `review_thrash.park` span (the streak: its length and each reviewer's
/// blocked-head count) and one `review_thrash.head` span per head (the head,
/// its place in the streak, and each reviewer's count there).
fn emit(slug: &str, pr: u32, thrash: &Thrash) {
    use crate::telemetry::trace::{
        SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext,
    };
    if !crate::observability::ops::spans_exported() {
        return;
    }
    let at = chrono::Utc::now();
    let pr_text = pr.to_string();
    let emit = |name: SpanName, distinct: &str, attributes: Vec<(String, String)>| {
        let instant = crate::telemetry::trace::instant(at);
        let context = TraceContext::derived(name.as_str(), &[slug, &pr_text, distinct, &instant]);
        let mut attributes: TraceAttributes = attributes.into_iter().collect();
        attributes.insert("loom.repo".into(), slug.to_string());
        attributes.insert("loom.pr_number".into(), pr_text.clone());
        crate::telemetry::trace::provenance::stamp(&mut attributes);
        crate::observability::ops::emit_span(SpanRecord {
            context,
            parent_span_id: None,
            name,
            started_at: at,
            ended_at: at,
            status: SpanStatus::Ok,
            attributes,
            events: Vec::new(),
            links: Vec::new(),
        });
    };
    let reviewer_counts = |counts: Vec<(Reviewer, usize)>| {
        counts
            .into_iter()
            .map(|(r, n)| (format!("loom.review_thrash.{}", r.wire()), n.to_string()))
            .collect::<Vec<_>>()
    };
    let mut park = vec![
        ("loom.review_thrash.heads".to_string(), thrash.heads.len().to_string()),
        ("loom.review_thrash.blocking".to_string(), thrash.blocking_total().to_string()),
    ];
    park.extend(reviewer_counts(thrash.per_reviewer().into_iter().collect()));
    emit(SpanName::ReviewThrashPark, "park", park);
    for (index, head) in thrash.heads.iter().enumerate() {
        let index_text = (index + 1).to_string();
        let mut attributes = vec![
            ("loom.head_sha".to_string(), head.head.clone()),
            ("loom.review_thrash.index".to_string(), index_text.clone()),
            ("loom.review_thrash.blocking".to_string(), head.blocking.len().to_string()),
        ];
        attributes.extend(reviewer_counts(
            Reviewer::ALL
                .into_iter()
                .map(|r| (r, head.count(r)))
                .collect(),
        ));
        emit(SpanName::ReviewThrashHead, &index_text, attributes);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "review_thrash_tests.rs"]
mod tests;
