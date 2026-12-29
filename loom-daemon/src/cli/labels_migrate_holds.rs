//! `loom-daemon labels migrate --holds` (#11861): the one-time pass that
//! takes `loom:operator` off every item a role, not a human, put it on.
//!
//! Since #11861 `loom:operator` is a no-op for every role: only a human
//! removes it. Two kinds of open item carry it for an automated reason, and
//! each moves to `loom:blocked`, which the automation re-evaluates:
//!
//! 1. **Champion-held pull requests.** A PR whose trusted comments carry a
//!    standing merge-risk or critical-file hold marker
//!    ([`crate::champion_hold::standing_hold`]) gains a reason-only park
//!    record and `loom:blocked`, then loses `loom:operator` itself (the only
//!    name Champion ever wrote; the retired sub-kinds are a human's or another
//!    role's and are left for the retired-name migration). This holds at
//!    `loom:pr` and at `loom:changes-requested` (a hold out at Doctor, #6720):
//!    Doctor works a `loom:changes-requested` + `loom:blocked` PR whose trusted
//!    hold marker stands. **`loom:pr` is never touched**: `loom:pr` +
//!    `loom:blocked` with a standing hold marker is the one shape the
//!    verdict-label invariant allows (the janitor exception), so the Judge's
//!    approval survives and a released hold merges without a fresh review.
//! 2. **Dependency-only escalations.** A proposal (`loom:curated`,
//!    `loom:architect`, `loom:hermit`, `loom:auditor`) Champion escalated for
//!    a timing finding is handed to
//!    [`crate::dep_classify::cli::migrate_escalation`]: blockers closed
//!    → the hold comes off (Pass 0's un-escalation, one last time); blockers
//!    still open → `loom:blocked` + one park record per blocker, which stays
//!    until a human, Guide or Champion lifts it once they close (#11301).
//! 3. **No-op holds (#12024).** An issue the daemon's no-op hold (#10156)
//!    parked as a human gate, before #12024, carries `loom:operator` and a
//!    trusted hold notice (`<!-- loom:noop-hold-kind=hold (#10156) -->`) with
//!    no release notice after it
//!    ([`crate::sweep_registry::standing_noop_hold_fingerprint`]). It
//!    gains the daemon's `no-op hold` park record and `loom:blocked`, then
//!    loses `loom:operator`. A daemon then adopts the park from the forge and
//!    releases it when the issue's fingerprint changes, exactly like a hold
//!    applied since #12024. Checked before the escalation shape: a no-op hold
//!    usually sits on a `loom:curated` issue.
//!
//! Every other operator-held item is a human's hold and is left alone, and so
//! is a held PR the Capped-PR Recovery Pass routed to a human (#11905). That
//! includes a PR held only by the retired `loom:operator-only`: since #11861
//! `loom:operator` parks a PR too, so the plain retired-label migration keeps
//! it parked and the #11795 Q1 "+ `loom:blocked`" pre-pass is not needed.
//!
//! **Order.** Run this pass *before* `labels migrate --apply --keep-labels`.
//! It lists items under the retired operator names too, but removes only
//! `loom:operator` itself; an item held under a retired name keeps it, and
//! the retired-name migration then turns it into `loom:operator`.
//!
//! Safety is `labels migrate`'s: dry run by default, the write-scope gate
//! before any call on `--apply`, open items only, add before remove, every
//! write paced under the shared secondary write limit (#11789), and a rate
//! limit stops the run (exit 4) for an idempotent rerun.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use crate::champion_hold::capped_routing::routing_stands;
use crate::champion_hold::classify::{operator_adder, OperatorAdder};
use crate::champion_hold::{standing_hold, HoldKind, HOLD_BY};
use crate::dep_classify::cli::EscalationMigration;
use crate::sweep_registry::park_hold::{DAEMON_HOLD_BY, NOOP_HOLD_REASON};
use crate::sweep_registry::standing_noop_hold_fingerprint;
use serde::Serialize;

use super::labels_migrate::{
    classify, delete_issue_label, dry_run_hint, gh_read, max_exit, mode_banner, open_issues_page,
    pace_write, paginate_open, parse_json_lines, push_fleet_header, run_targets_with, ForgeError,
    Target,
};

/// The proposal and curated labels Pass 0 scanned for escalations.
pub(crate) const ESCALATION_LABELS: [&str; 4] = [
    "loom:curated",
    "loom:architect",
    "loom:hermit",
    "loom:auditor",
];

/// An open issue or PR and its labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HoldItem {
    pub number: u64,
    pub labels: Vec<String>,
    pub is_pr: bool,
}

/// The reads and writes this pass makes.
pub(crate) trait HoldsForge {
    /// Page `page` of OPEN issues and PRs carrying `label`.
    fn open_page(&self, label: &str, page: u32) -> Result<Vec<HoldItem>, ForgeError>;
    /// The bodies of an item's comments from trusted authors, oldest first.
    fn trusted_comments(&self, number: u64) -> Result<Vec<String>, ForgeError>;
    /// Whether a capped-hold routing answers the PR's thread as it stands
    /// ([`routing_stands`], #17616). `bodies` are its trusted comments; the
    /// live forge reads the records instead, so the grant close's restoration
    /// is placed by its edit time.
    fn capped_routed(&self, _number: u64, bodies: &[String]) -> Result<bool, ForgeError> {
        Ok(routing_stands(bodies))
    }
    /// Who last applied the `loom:operator` the PR carries, from its label
    /// events (#17616). `Ok(None)` when no event names an actor: unknown is
    /// never the fleet.
    fn operator_adder(&self, number: u64) -> Result<Option<OperatorAdder>, ForgeError>;
    /// Write the hold's reason-only park record, then add `loom:blocked`.
    fn park_hold(&self, number: u64, kind: HoldKind) -> Result<(), ForgeError>;
    /// Write the daemon's `no-op hold` park record, then add `loom:blocked`
    /// (#12024).
    fn park_noop_hold(&self, number: u64) -> Result<(), ForgeError>;
    /// Remove `label` from one item ([`ForgeError::NotFound`]: not there).
    fn remove_label(&self, number: u64, label: &str) -> Result<(), ForgeError>;
    /// Hand one escalated proposal to the dependency classifier.
    fn migrate_escalation(&self, number: u64, apply: bool) -> EscalationMigration;
}

/// One report line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub(crate) enum Event {
    /// A Champion-held PR moved (or would move) to `loom:blocked`; `loom:pr`
    /// kept.
    Hold {
        item: u64,
        hold: &'static str,
        removed: Vec<String>,
    },
    /// A daemon no-op hold moved (or would move) off `loom:operator` onto
    /// `loom:blocked` + its park record (#12024).
    NoopHold {
        item: u64,
    },
    /// An escalation whose blockers closed: the operator hold comes off.
    Release {
        item: u64,
    },
    /// An escalation still waiting: parked on these blockers.
    Park {
        item: u64,
        blocked_by: Vec<String>,
    },
    /// Left as it is.
    Left {
        item: u64,
        why: String,
    },
    Failed {
        item: u64,
        why: String,
    },
    Stopped {
        why: String,
    },
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Event::Hold {
                item,
                hold,
                removed,
            } => write!(
                f,
                "HOLD #{item} {hold} -> loom:blocked + park record (loom:pr kept; removes {})",
                removed.join(", ")
            ),
            Event::NoopHold { item } => write!(
                f,
                "NOOP-HOLD #{item} loom:operator -> loom:blocked + no-op park record (#12024)"
            ),
            Event::Release { item } => {
                write!(f, "RELEASE #{item} (dependency-only, blockers closed)")
            }
            Event::Park { item, blocked_by } => {
                write!(f, "PARK #{item} -> loom:blocked, Blocked by {}", blocked_by.join(" "))
            }
            Event::Left { item, why } => write!(f, "LEFT #{item} ({why})"),
            Event::Failed { item, why } => write!(f, "FAILED #{item}: {why}"),
            Event::Stopped { why } => {
                write!(f, "STOPPED ({why}); rerun later, every step is idempotent")
            }
        }
    }
}

/// Counters for the `SUMMARY` line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Summary {
    pub holds: usize,
    /// No-op holds moved off `loom:operator` (#12024).
    pub noop_holds: usize,
    pub released: usize,
    pub parked: usize,
    pub left: usize,
    /// Operator-held items neither shape matched: a human's holds.
    pub untouched: usize,
    pub writes: usize,
    pub remaining: usize,
}

/// One repo's result.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Report {
    pub repo: String,
    pub apply: bool,
    pub events: Vec<Event>,
    pub summary: Summary,
    pub exit: i32,
    pub rate_limited: bool,
}

impl Report {
    fn render(&self, out: &mut String) {
        let mode = mode_banner(self.apply);
        out.push_str(&format!("MODE holds {mode}\n"));
        for e in &self.events {
            out.push_str(&format!("{e}\n"));
        }
        let s = &self.summary;
        out.push_str(&format!(
            "SUMMARY holds={} noop_holds={} released={} parked={} left={} untouched={} writes={} \
             remaining={}\n",
            s.holds, s.noop_holds, s.released, s.parked, s.left, s.untouched, s.writes, s.remaining
        ));
    }
}

struct Stop;

fn stop_on_limit(r: &mut Report, e: &ForgeError) -> Result<(), Stop> {
    if let ForgeError::RateLimited(_) = e {
        r.events.push(Event::Stopped { why: e.to_string() });
        r.rate_limited = true;
        return Err(Stop);
    }
    Ok(())
}

/// Every open item carrying any operator-hold name, deduplicated, labels
/// merged, by number.
fn operator_held(forge: &dyn HoldsForge) -> Result<Vec<HoldItem>, ForgeError> {
    let mut all: BTreeMap<u64, HoldItem> = BTreeMap::new();
    for name in crate::work_finder::OPERATOR_HOLD_NAMES.iter() {
        let listed = paginate_open(
            |page| forge.open_page(name, page),
            |limit| format!("more than {limit} open items carry {name}; listing truncated"),
        )?;
        for it in listed {
            all.entry(it.number).or_insert(it);
        }
    }
    Ok(all.into_values().collect())
}

/// Run the pass on one repo.
pub(crate) fn run(forge: &dyn HoldsForge, repo: &str, apply: bool) -> Report {
    let mut r = Report {
        repo: repo.to_string(),
        apply,
        events: Vec::new(),
        summary: Summary::default(),
        exit: 0,
        rate_limited: false,
    };
    let items = match operator_held(forge) {
        Ok(i) => i,
        Err(e) => {
            if stop_on_limit(&mut r, &e).is_ok() {
                r.events.push(Event::Stopped {
                    why: format!("could not list operator-held items: {e}"),
                });
            }
            r.exit = 4;
            return r;
        }
    };
    for item in &items {
        if one(forge, item, apply, &mut r).is_err() {
            r.exit = 4;
            return r;
        }
    }
    if r.exit == 0 && r.summary.remaining > 0 {
        r.exit = 3;
    }
    r
}

fn one(forge: &dyn HoldsForge, item: &HoldItem, apply: bool, r: &mut Report) -> Result<(), Stop> {
    let has = |l: &str| item.labels.iter().any(|x| x == l);
    if crate::work_finder::is_frozen(&item.labels) {
        r.summary.untouched += 1;
        return Ok(());
    }
    if item.is_pr {
        return pr_hold(forge, item, apply, r);
    }
    if has(crate::work_finder::OPERATOR_HOLD_LABEL) && noop_hold(forge, item, apply, r)? {
        return Ok(());
    }
    // An escalation is moved only off `loom:operator` itself; a retired name
    // stays for the retired-name migration (#11861 review).
    if !ESCALATION_LABELS.iter().any(|l| has(l)) || !has(crate::work_finder::OPERATOR_HOLD_LABEL) {
        r.summary.untouched += 1;
        return Ok(());
    }
    let n = item.number;
    match forge.migrate_escalation(n, apply) {
        EscalationMigration::Release => {
            r.events.push(Event::Release { item: n });
            r.summary.released += 1;
            count_write(r, apply);
        }
        EscalationMigration::Park(blocked_by) => {
            r.events.push(Event::Park {
                item: n,
                blocked_by,
            });
            r.summary.parked += 1;
            count_write(r, apply);
        }
        // Not an escalation at all (no record), or a merits one: a human's.
        EscalationMigration::Leave(why) if why == "no-escalation-record" => {
            r.summary.untouched += 1;
        }
        EscalationMigration::Leave(why) => {
            r.events.push(Event::Left { item: n, why });
            r.summary.left += 1;
        }
        EscalationMigration::Failed(why) => {
            if crate::rate_limit_breaker::indicates_rate_limit(&why) {
                return stop_on_limit(r, &ForgeError::RateLimited(why));
            }
            r.events.push(Event::Failed { item: n, why });
            r.summary.remaining += 1;
        }
    }
    Ok(())
}

/// An issue the daemon's no-op hold parked on `loom:operator` before #12024:
/// move it to `loom:blocked` + the `no-op hold` park record, then remove
/// `loom:operator`. Returns `Ok(true)` when the item was this shape (handled,
/// or failed and counted), `Ok(false)` to let the other shapes look at it.
fn noop_hold(
    forge: &dyn HoldsForge,
    item: &HoldItem,
    apply: bool,
    r: &mut Report,
) -> Result<bool, Stop> {
    let n = item.number;
    let comments = match forge.trusted_comments(n) {
        Ok(c) => c,
        Err(e) => {
            stop_on_limit(r, &e)?;
            r.events.push(Event::Failed {
                item: n,
                why: format!("comments unreadable: {e}"),
            });
            r.summary.remaining += 1;
            return Ok(true);
        }
    };
    if standing_noop_hold_fingerprint(&comments).is_none() {
        return Ok(false);
    }
    r.events.push(Event::NoopHold { item: n });
    r.summary.noop_holds += 1;
    if !apply {
        r.summary.remaining += 1;
        return Ok(true);
    }
    // Add before remove: an interrupted run leaves the issue held twice,
    // never released.
    if let Err(e) = forge.park_noop_hold(n) {
        stop_on_limit(r, &e)?;
        r.events.push(Event::Failed {
            item: n,
            why: format!("park failed, operator hold left in place: {e}"),
        });
        r.summary.remaining += 1;
        return Ok(true);
    }
    r.summary.writes += 1;
    match forge.remove_label(n, crate::work_finder::OPERATOR_HOLD_LABEL) {
        Ok(()) => r.summary.writes += 1,
        Err(ForgeError::NotFound(_)) => {}
        Err(e) => {
            stop_on_limit(r, &e)?;
            r.events.push(Event::Failed {
                item: n,
                why: format!("remove loom:operator failed: {e}"),
            });
            r.summary.remaining += 1;
        }
    }
    Ok(true)
}

/// A dry run leaves the work pending; an applied step counts as written.
fn count_write(r: &mut Report, apply: bool) {
    if apply {
        r.summary.writes += 1;
    } else {
        r.summary.remaining += 1;
    }
}

fn pr_hold(
    forge: &dyn HoldsForge,
    item: &HoldItem,
    apply: bool,
    r: &mut Report,
) -> Result<(), Stop> {
    let n = item.number;
    let comments = match forge.trusted_comments(n) {
        Ok(c) => c,
        Err(e) => {
            stop_on_limit(r, &e)?;
            r.events.push(Event::Failed {
                item: n,
                why: format!("comments unreadable: {e}"),
            });
            r.summary.remaining += 1;
            return Ok(());
        }
    };
    let Some(kind) = standing_hold(&comments) else {
        // A human's hold on a PR: `loom:operator` parks it as it is.
        r.summary.untouched += 1;
        return Ok(());
    };
    // The capped-hold recommendation's `loom:operator` (#11905) routes the PR
    // to a human; it is not the pre-#11861 hold label, and only a human
    // removes it. `loom:blocked` is already on (the pass reads that pair).
    let routed = match forge.capped_routed(n, &comments) {
        Ok(routed) => routed,
        Err(e) => {
            stop_on_limit(r, &e)?;
            r.events.push(Event::Failed {
                item: n,
                why: format!("comments unreadable: {e}"),
            });
            r.summary.remaining += 1;
            return Ok(());
        }
    };
    if routed {
        r.summary.untouched += 1;
        return Ok(());
    }
    // With no routing standing, `loom:operator` is Champion's pre-#11861 hold
    // label only when the fleet App applied it (#17616). A routing expires
    // when Doctor is admitted again, and a person may label the PR after
    // that: their label, or one whose events name no actor, parks the PR as
    // it is. An unread history removes nothing either, and is reported.
    if item
        .labels
        .iter()
        .any(|l| l == crate::work_finder::OPERATOR_HOLD_LABEL)
    {
        match forge.operator_adder(n) {
            Ok(Some(OperatorAdder::Fleet)) => {}
            Ok(Some(OperatorAdder::Other) | None) => {
                r.summary.untouched += 1;
                return Ok(());
            }
            Err(e) => {
                stop_on_limit(r, &e)?;
                r.events.push(Event::Failed {
                    item: n,
                    why: format!("label events unreadable, loom:operator left in place: {e}"),
                });
                r.summary.remaining += 1;
                return Ok(());
            }
        }
    }
    let hold = match kind {
        HoldKind::MergeRisk => "merge-risk",
        HoldKind::Ratification => "ratification",
        HoldKind::CriticalFile => "critical-file",
    };
    // Only `loom:operator` itself, the one name Champion ever wrote for its
    // hold (#5502). `loom:operator-only` / `-decision` / `-mechanical` were a
    // human's or another role's: never removed here; the retired-name
    // migration maps them to `loom:operator`, a park, beside the new hold.
    let removed: Vec<String> = item
        .labels
        .iter()
        .filter(|l| l.as_str() == crate::work_finder::OPERATOR_HOLD_LABEL)
        .cloned()
        .collect();
    r.events.push(Event::Hold {
        item: n,
        hold,
        removed: removed.clone(),
    });
    r.summary.holds += 1;
    if !apply {
        r.summary.remaining += 1;
        return Ok(());
    }
    // Add before remove: an interrupted run leaves the PR held twice, never
    // released, and `loom:pr` is never part of either write.
    if let Err(e) = forge.park_hold(n, kind) {
        stop_on_limit(r, &e)?;
        r.events.push(Event::Failed {
            item: n,
            why: format!("park failed, operator hold left in place: {e}"),
        });
        r.summary.remaining += 1;
        return Ok(());
    }
    r.summary.writes += 1;
    for l in &removed {
        match forge.remove_label(n, l) {
            Ok(()) => r.summary.writes += 1,
            Err(ForgeError::NotFound(_)) => {}
            Err(e) => {
                stop_on_limit(r, &e)?;
                r.events.push(Event::Failed {
                    item: n,
                    why: format!("remove {l} failed: {e}"),
                });
                r.summary.remaining += 1;
            }
        }
    }
    Ok(())
}

/// [`HoldsForge`] over `gh api` (REST), scoped to one repo and checkout.
pub(crate) struct GhHoldsForge {
    repo: String,
    /// `repo`'s own workspace, whose review policy, trust and roster decide
    /// its holds (#17858).
    root: PathBuf,
    /// Why no such workspace was found; every read that needs one refuses.
    unbound: Option<String>,
}

/// Every `gh api` call of this pass is accounted under this operation.
const OP: &str = "labels.migrate_holds";

/// Forge writes one escalation step may make (body, label add, label
/// removals, comment): paced up front so the step stays under the shared
/// write rate.
const ESCALATION_WRITES: usize = 4;

/// One `[number, [label, ...], is_pr]` JSON line per item.
pub(crate) fn parse_hold_items(stdout: &str) -> Result<Vec<HoldItem>, ForgeError> {
    parse_json_lines::<(u64, Vec<String>, bool)>(stdout).map(|rows| {
        rows.into_iter()
            .map(|(number, labels, is_pr)| HoldItem {
                number,
                labels,
                is_pr,
            })
            .collect()
    })
}

/// `records` with the Apps' effective reviews spliced in, under the policy of
/// `root`, `repo`'s own workspace.
fn migration_history(
    root: &std::path::Path,
    repo: &str,
    number: u64,
    records: Vec<serde_json::Value>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    use crate::role_runner::ratification_policy::stop_history;
    Ok(stop_history(root, repo, number, &records)?.unwrap_or(records))
}

impl HoldsForge for GhHoldsForge {
    fn open_page(&self, label: &str, page: u32) -> Result<Vec<HoldItem>, ForgeError> {
        let jq = ".[] | [.number, [.labels[].name], (.pull_request != null)] | @json";
        parse_hold_items(&open_issues_page(&self.repo, OP, label, page, jq)?)
    }

    fn trusted_comments(&self, number: u64) -> Result<Vec<String>, ForgeError> {
        self.bound()?;
        let path = format!("repos/{}/issues/{number}/comments?per_page=100", self.repo);
        let out = gh_read(&self.repo, OP, &["api", "--paginate", &path])?;
        crate::comment_trust::TrustPolicy::for_root(&self.root)
            .trusted_bodies(&out)
            .ok_or_else(|| ForgeError::Other("comment listing did not parse".to_string()))
    }

    fn capped_routed(&self, number: u64, _: &[String]) -> Result<bool, ForgeError> {
        self.bound()?;
        let path = format!("repos/{}/issues/{number}/comments?per_page=100", self.repo);
        let out = gh_read(&self.repo, OP, &["api", "--paginate", &path])?;
        let records = crate::comment_trust::TrustPolicy::for_root(&self.root)
            .trusted_listing(&out)
            .ok_or_else(|| ForgeError::Other("comment listing did not parse".to_string()))?;
        // #17858: the same effective history the capped routing reads.
        let records = migration_history(&self.root, &self.repo, number, records)
            .map_err(|why| ForgeError::Other(format!("review history: {why:#}")))?;
        let thread: Vec<crate::champion_hold::Record> =
            records.iter().map(crate::champion_hold::Record).collect();
        Ok(routing_stands(&thread))
    }

    fn operator_adder(&self, number: u64) -> Result<Option<OperatorAdder>, ForgeError> {
        self.bound()?;
        let path = format!("repos/{}/issues/{number}/events?per_page=100", self.repo);
        let out = gh_read(&self.repo, OP, &["api", "--paginate", &path])?;
        let events = crate::comment_trust::parse_listing(&out)
            .ok_or_else(|| ForgeError::Other("label event listing did not parse".to_string()))?;
        let fleet = crate::forge_identity::FleetLogins::for_root(&self.root);
        Ok(operator_adder(&events, |login| fleet.contains(login)))
    }

    fn park_hold(&self, number: u64, kind: HoldKind) -> Result<(), ForgeError> {
        self.park_reason_only(number, kind.reason(), HOLD_BY)
    }

    fn park_noop_hold(&self, number: u64) -> Result<(), ForgeError> {
        self.park_reason_only(number, NOOP_HOLD_REASON, DAEMON_HOLD_BY)
    }

    fn remove_label(&self, number: u64, label: &str) -> Result<(), ForgeError> {
        delete_issue_label(&self.repo, OP, number, label)
    }

    fn migrate_escalation(&self, number: u64, apply: bool) -> EscalationMigration {
        if let Err(why) = self.bound() {
            return EscalationMigration::Leave(why.to_string());
        }
        let n = i64::try_from(number).unwrap_or(0);
        let plan = crate::dep_classify::cli::migrate_escalation(&self.root, &self.repo, n, false);
        // Pace only an item that will write (the plan is a read).
        if !apply || !matches!(plan, EscalationMigration::Release | EscalationMigration::Park(_)) {
            return plan;
        }
        for _ in 0..ESCALATION_WRITES {
            pace_write();
        }
        crate::dep_classify::cli::migrate_escalation(&self.root, &self.repo, n, true)
    }
}

impl GhHoldsForge {
    /// Bind `repo` to its workspace, once, before anything is read for it.
    pub(crate) fn new(repo: String, invoking: &std::path::Path) -> Self {
        let bound = crate::role_runner::ratification_policy::target_workspace(invoking, &repo);
        let (root, unbound) = match bound {
            Ok(root) => (root, None),
            Err(why) => (invoking.to_path_buf(), Some(format!("{why:#}"))),
        };
        Self {
            repo,
            root,
            unbound,
        }
    }

    fn bound(&self) -> Result<(), ForgeError> {
        match &self.unbound {
            None => Ok(()),
            Some(why) => Err(ForgeError::Other(format!("review policy: {why}"))),
        }
    }

    /// A reason-only park record, then `loom:blocked`.
    fn park_reason_only(&self, number: u64, reason: &str, by: &str) -> Result<(), ForgeError> {
        self.bound()?;
        // Two writes at most: the body record, then the label.
        pace_write();
        pace_write();
        let req = crate::park_record::apply::ApplyRequest {
            number,
            repo: Some(self.repo.clone()),
            blocked_by: Vec::new(),
            reason: Some(reason.to_string()),
            by: Some(by.to_string()),
            at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            remove_labels: Vec::new(),
            dry_run: false,
            is_pr: false,
            transient: None,
            jitter: 0.0,
        };
        let mut forge =
            crate::operator_decision::cli::GhForge::new(self.root.clone(), Some(self.repo.clone()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = crate::park_record::apply::apply(&mut forge, &req, &mut out, &mut err);
        if code == crate::park_record::apply::exit::OK {
            return Ok(());
        }
        Err(classify(String::from_utf8_lossy(&err).trim().to_string()))
    }
}

/// Run every target, gating `--apply` on write scope first; a rate limit ends
/// the fleet run (every repo shares the identity whose budget ran out).
pub(crate) fn run_targets(
    targets: &[Target],
    apply: bool,
    forge_for: &dyn Fn(&Target) -> Box<dyn HoldsForge>,
    gate: &dyn Fn(&Target) -> Result<(), String>,
) -> Vec<Report> {
    run_targets_with(
        targets,
        apply,
        gate,
        |t, why| Report {
            repo: t.repo.clone(),
            apply,
            events: vec![Event::Stopped { why }],
            summary: Summary::default(),
            exit: 2,
            rate_limited: false,
        },
        |t| run(forge_for(t).as_ref(), &t.repo, apply),
        |r| r.rate_limited,
    )
}

/// Render the reports; returns the exit code.
pub(crate) fn finish(reports: &[Report], apply: bool, fleet: bool, json: bool) -> i32 {
    let exit = max_exit(reports.iter().map(|r| &r.exit));
    if json {
        let v =
            serde_json::json!({ "apply": apply, "holds": true, "repos": reports, "exit": exit });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return exit;
    }
    let mut out = String::new();
    for r in reports {
        if fleet {
            push_fleet_header(&mut out, &r.repo);
        }
        r.render(&mut out);
    }
    print!("{out}");
    dry_run_hint("labels migrate --holds", exit, apply);
    exit
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "labels_migrate_holds_tests.rs"]
mod tests;
