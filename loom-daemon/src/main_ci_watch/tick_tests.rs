//! The watch's state machine against a scripted forge: every path the tick
//! can take, with the forge's answers and the calls the tick made asserted
//! side by side.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use chrono::{DateTime, TimeZone, Utc};

use super::*;
use crate::forge_wait_checks::verdict::{Failed, Rollup};
use crate::main_ci_watch::verdict::{self, Required};

const NWO: &str = "o/r";
const REQ: &str = "CI Result";

fn sha(c: char) -> String {
    std::iter::repeat_n(c, 40).collect()
}

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 4, hour, 0, 0).unwrap()
}

fn hours_later(d: DateTime<Utc>, hours: i64) -> DateTime<Utc> {
    d + chrono::Duration::hours(hours)
}

fn stamp_of(d: DateTime<Utc>) -> String {
    d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn rollup(rows: &[(&str, &str, Option<&str>)]) -> Rollup {
    let mut r = Rollup::default();
    for (name, status, conclusion) in rows {
        r.total += 1;
        r.seen.insert((*name).to_string());
        let settled = *status == "completed";
        match conclusion {
            Some("cancelled") => {
                if !settled {
                    r.pending.push((*name).to_string());
                }
                r.cancelled.push((*name).to_string());
            }
            Some(c) if matches!(*c, "failure" | "timed_out" | "startup_failure") => {
                r.failing.push((*name).to_string());
                r.failed_detail.push(Failed {
                    name: (*name).to_string(),
                    url: "-".to_string(),
                    run_id: "-".to_string(),
                });
            }
            Some(_) => {}
            None if !settled => r.pending.push((*name).to_string()),
            None => {}
        }
    }
    r
}

fn green() -> Rollup {
    rollup(&[(REQ, "completed", Some("success"))])
}

fn red() -> Rollup {
    rollup(&[(REQ, "completed", Some("failure"))])
}

fn facts(state: PullState, head: &str, merge_commit: &str) -> PullFacts {
    PullFacts {
        state,
        head: head.to_string(),
        merge_commit: merge_commit.to_string(),
        merged_at: stamp_of(at(1)),
        base: "main".to_string(),
        labels: Some(Vec::new()),
    }
}

/// The forge, scripted by each test and recording what the tick did.
#[derive(Default)]
struct Fake {
    pulls: BTreeMap<u64, PullFacts>,
    rollups: BTreeMap<String, Rollup>,
    required: Vec<RequiredCheck>,
    /// When set, the required-context lookup fails with this text.
    required_error: Option<String>,
    queue: bool,
    mode_error: Option<String>,
    branches: BTreeMap<String, String>,
    /// `branch ␟ marker` → the open PR on that branch carrying that marker.
    adoptable: BTreeMap<String, u64>,
    construct: VecDeque<Result<String, ConstructError>>,
    construct_plans: Vec<revert::OwnedPlan>,
    merge: VecDeque<MergeOutcome>,
    open_results: VecDeque<Result<u64, String>>,
    merge_readback: Option<Option<PullFacts>>,
    pushes: Vec<(String, String)>,
    opened: Vec<(String, String, String, String)>,
    merges: Vec<(u64, String)>,
    labels: Vec<u64>,
    comments: Vec<(u64, String)>,
    comments_readable: bool,
    comment_ok: bool,
    ci_reads: Vec<String>,
    pulls_read: Vec<u64>,
    /// Answers served, in order, before [`Fake::pulls`] for that PR: a PR
    /// that changes between two reads of one tick.
    pull_script: BTreeMap<u64, VecDeque<PullFacts>>,
    /// The grant-widening answer for every PR (default: no widening).
    widening: Option<Result<Vec<String>, String>>,
    widening_reads: Vec<(u64, String)>,
}

impl Fake {
    fn new() -> Self {
        Self {
            required: vec![RequiredCheck {
                context: REQ.into(),
                app_id: None,
            }],
            comments_readable: true,
            comment_ok: true,
            ..Self::default()
        }
    }
}

impl Forge for Fake {
    fn nwo(&self) -> &str {
        NWO
    }

    fn default_branch(&mut self) -> Option<String> {
        Some("main".to_string())
    }

    fn queue_mode(&self) -> Result<bool, String> {
        self.mode_error.clone().map_or(Ok(self.queue), Err)
    }

    fn pull(&mut self, pr: u64) -> Option<PullFacts> {
        self.pulls_read.push(pr);
        if let Some(next) = self.pull_script.get_mut(&pr).and_then(VecDeque::pop_front) {
            return Some(next);
        }
        self.pulls.get(&pr).cloned()
    }

    fn grant_widening(&mut self, pr: u64, head: &str) -> Result<Vec<String>, String> {
        self.widening_reads.push((pr, head.to_string()));
        self.widening.clone().unwrap_or(Ok(Vec::new()))
    }

    fn required(&mut self, _base: &str) -> Result<Vec<RequiredCheck>, String> {
        match &self.required_error {
            Some(why) => Err(why.clone()),
            None => Ok(self.required.clone()),
        }
    }

    fn ci(
        &mut self,
        sha: &str,
        required: &[RequiredCheck],
        _landing: Option<&Landed>,
    ) -> Option<CiVerdict> {
        self.ci_reads.push(sha.to_string());
        Some(verdict::decide(
            self.rollups.get(sha)?,
            &Required::Known(required.iter().map(|r| r.context.clone()).collect()),
        ))
    }

    fn remote_branch(&mut self, branch: &str) -> Result<Option<String>, String> {
        Ok(self.branches.get(branch).cloned())
    }

    fn construct(
        &mut self,
        plan: &revert::Plan<'_>,
        _message: &str,
    ) -> Result<String, ConstructError> {
        self.construct_plans.push(revert::OwnedPlan::from(plan));
        self.construct.pop_front().unwrap_or_else(|| Ok(sha('e')))
    }

    fn push_branch(&mut self, branch: &str, head: &str) -> Result<(), String> {
        self.pushes.push((branch.to_string(), head.to_string()));
        self.branches.insert(branch.to_string(), head.to_string());
        Ok(())
    }

    fn adopt(&mut self, branch: &str, _base: &str, marker: &str) -> Result<Option<u64>, String> {
        Ok(self
            .adoptable
            .get(&format!("{branch}\u{1}{marker}"))
            .copied())
    }

    fn open_pr(
        &mut self,
        branch: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<u64, String> {
        // The first PR a test opens is #900, the second #901, …
        let next = 900 + u64::try_from(self.opened.len()).unwrap_or(0);
        self.opened.push((
            branch.to_string(),
            base.to_string(),
            title.to_string(),
            body.to_string(),
        ));
        self.open_results.pop_front().unwrap_or(Ok(next))
    }

    fn request_review(&mut self, pr: u64) -> bool {
        self.labels.push(pr);
        true
    }

    fn merge_pr(&mut self, pr: u64, head: &str) -> MergeOutcome {
        self.merges.push((pr, head.to_string()));
        let outcome = self
            .merge
            .pop_front()
            .unwrap_or_else(|| MergeOutcome::Merged {
                merged_at: stamp_of(at(2)),
            });
        if matches!(outcome, MergeOutcome::Merged { .. }) {
            // The forge's own state follows a confirmed merge, as it does
            // on GitHub: a later read sees the PR merged.
            match self
                .merge_readback
                .take()
                .unwrap_or_else(|| Some(facts(PullState::Merged, head, &sha('d'))))
            {
                Some(observed) => {
                    self.pulls.insert(pr, observed);
                }
                None => {
                    self.pulls.remove(&pr);
                }
            }
        }
        outcome
    }

    fn pr_comments(&mut self, _pr: u64) -> Option<Vec<String>> {
        self.comments_readable
            .then(|| self.comments.iter().map(|(_, b)| b.clone()).collect())
    }

    fn comment(&mut self, pr: u64, body: &str) -> bool {
        if self.comment_ok {
            self.comments.push((pr, body.to_string()));
        }
        self.comment_ok
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::for_root(dir.path());
    (dir, store)
}

/// [`store`], callable where a local `store` binding shadows it.
fn fresh_store() -> (tempfile::TempDir, Store) {
    store()
}

fn put(store: &Store, w: &Watch) {
    store.store(w).unwrap();
}

fn registered(pr: u64, head: &str) -> Watch {
    Watch::registered(NWO, pr, head, "champion", &stamp_of(at(0))).unwrap()
}

fn watching(pr: u64, landed: &str) -> Watch {
    let mut w = registered(pr, &sha('a'));
    w.landed = Some(Landed {
        commit: landed.to_string(),
        merged_at: stamp_of(at(1)),
        tied_at: stamp_of(at(2)),
        base: "main".to_string(),
        required: Some(vec![RequiredCheck {
            context: REQ.into(),
            app_id: None,
        }]),
        required_failures: 0,
        failed: Vec::new(),
    });
    w.state = WatchState::Watching;
    w
}

fn reverting(pr: u64, landed: &str) -> Watch {
    let mut w = watching(pr, landed);
    w.landed.as_mut().unwrap().failed = vec![REQ.to_string()];
    w.revert = Some(Revert::new(revert::branch_name(pr, landed), stamp_of(at(3))));
    w.state = WatchState::Reverting;
    w
}

/// The revert PR `pr` was opened on the head this watch built and recorded
/// (the constructed head, [`revert_pr_is_ready`]'s `sha('e')`).
fn opened_by_this_watch(w: &mut Watch, pr: u64) {
    let r = w.revert.as_mut().unwrap();
    r.built = Some(sha('e'));
    r.pr = Some(pr);
}

fn events(emitted: &crate::observability::ops::capture::Captured, event: &str) -> usize {
    emitted
        .records
        .iter()
        .filter(
            |r| matches!(r, crate::telemetry::TelemetryRecord::MainCiWatch(r) if r.event == event),
        )
        .count()
}

/// The revert PR is open on the constructed head and its required check is green.
fn revert_pr_is_ready(f: &mut Fake, pr: u64) -> String {
    let head = sha('e');
    f.pulls.insert(pr, facts(PullState::Open, &head, ""));
    f.rollups.insert(head.clone(), green());
    head
}

// ---------------------------------------------------------------------------
// Registered → tied
// ---------------------------------------------------------------------------

#[test]
fn an_open_pr_waits_and_a_merge_at_the_registered_head_is_tied() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = registered(7, &sha('a'));
    put(&store, &w);
    f.pulls.insert(7, facts(PullState::Open, &sha('a'), ""));
    step(&mut f, &store, &mut w, at(1));
    assert_eq!(w.state, WatchState::Registered, "an open PR is not a merge");

    f.pulls
        .insert(7, facts(PullState::Merged, &sha('a'), &sha('b')));
    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut w, at(2));
    });
    assert_eq!(w.state, WatchState::Watching);
    let l = w.landed.as_ref().unwrap();
    assert_eq!(l.commit, sha('b'), "the landed commit is what the PR became");
    assert_eq!(l.base, "main");
    assert_eq!(store.load(7), Some(w.clone()), "the tie is persisted as it happens");
    assert!(f.ci_reads.is_empty(), "the tick that ties a merge does not also judge it");
    assert!(events(&emitted, "landed") <= 1);

    // A restart replays the record from disk: the landing is not recorded twice.
    let mut again = store.load(7).unwrap();
    let (_, replayed) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut again, at(3));
    });
    assert_eq!(events(&replayed, "landed"), 0);
}

#[test]
fn a_merge_at_another_head_is_not_taken_as_this_watchs_merge() {
    // The authorization was for one exact head. A merge — and a CI result —
    // at any other SHA is not this watch's to judge.
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = registered(7, &sha('a'));
    put(&store, &w);
    f.pulls
        .insert(7, facts(PullState::Merged, &sha('9'), &sha('8')));
    f.rollups.insert(sha('8'), red());
    step(&mut f, &store, &mut w, at(1));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("landed_head_mismatch"));
    assert!(
        f.ci_reads.is_empty(),
        "no CI result is read for a merge the watch does not cover"
    );
    assert!(f.construct_plans.is_empty(), "and nothing is reverted");
    assert_eq!(f.comments.len(), 1, "the uncovered merge is surfaced on the PR");
    assert!(f.comments[0].1.contains("landed_head_mismatch"));
}

#[test]
fn a_pr_that_moves_on_before_merging_is_abandoned() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = registered(7, &sha('a'));
    put(&store, &w);
    f.pulls.insert(7, facts(PullState::Open, &sha('c'), ""));
    step(&mut f, &store, &mut w, at(1));
    assert_eq!(w.state, WatchState::Abandoned);
    assert!(f.comments.is_empty(), "a PR that simply moved on is not a human's problem");

    let mut w = registered(8, &sha('a'));
    put(&store, &w);
    f.pulls.insert(8, facts(PullState::Closed, &sha('a'), ""));
    step(&mut f, &store, &mut w, at(1));
    assert_eq!(w.state, WatchState::Abandoned);
    assert!(w.detail.as_deref().unwrap().starts_with("pr_closed"));
}

#[test]
fn a_queued_head_older_than_a_week_keeps_its_watch_and_is_tied_when_it_lands() {
    // An open PR at exactly the admitted head can still land (a long queue,
    // a delayed merge): its registration is kept, however old, so the merge
    // it becomes is watched.
    let (_dir, store) = store();
    let mut f = Fake::new();
    put(&store, &registered(7, &sha('a')));
    f.pulls.insert(7, facts(PullState::Open, &sha('a'), ""));
    run_pass(&mut f, &store, || false, hours_later(at(0), 8 * 24));
    let w = store.load(7).unwrap();
    assert_eq!(w.state, WatchState::Registered, "an open admitted head is not abandoned");
    assert!(w.detail.is_none());

    f.pulls
        .insert(7, facts(PullState::Merged, &sha('a'), &sha('b')));
    let reads = f.pulls_read.len();
    run_pass(&mut f, &store, || false, hours_later(at(0), 9 * 24));
    assert_eq!(f.pulls_read.len(), reads + 1, "the second pass reads the PR");
    let w = store.load(7).unwrap();
    assert_eq!(w.state, WatchState::Watching, "the late merge is tied");
    assert_eq!(w.landed.as_ref().unwrap().commit, sha('b'));
}

#[test]
fn a_pr_that_cannot_be_read_changes_nothing() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = registered(7, &sha('a'));
    put(&store, &w);
    step(&mut f, &store, &mut w, at(1));
    assert_eq!(w.state, WatchState::Registered);
    assert_eq!(w.updated_at, stamp_of(at(0)), "nothing was concluded, nothing was saved");
}

// ---------------------------------------------------------------------------
// Watching → green / reverting
// ---------------------------------------------------------------------------

#[test]
fn green_ends_the_watch_and_records_nothing_further() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = watching(7, &sha('b'));
    put(&store, &w);
    f.rollups.insert(sha('b'), green());
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Green);
    assert_eq!(store.load(7), Some(w.clone()));
    assert!(w.revert.is_none());
    assert!(w.notify.is_none(), "a green merge is not news for a human");
}

#[test]
fn pending_cancelled_and_missing_results_never_revert() {
    for (label, rollup) in [
        ("pending", rollup(&[(REQ, "in_progress", None)])),
        ("cancelled", rollup(&[(REQ, "completed", Some("cancelled"))])),
        ("missing", Rollup::default()),
        ("not registered", rollup(&[("lint", "completed", Some("success"))])),
    ] {
        let (_dir, store) = store();
        let mut f = Fake::new();
        let mut w = watching(7, &sha('b'));
        put(&store, &w);
        f.rollups.insert(sha('b'), rollup);
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(w.state, WatchState::Watching, "{label}");
        assert!(f.construct_plans.is_empty(), "{label}: no revert");
        assert_eq!(w.updated_at, stamp_of(at(0)), "{label}: not a state change");
    }
}

#[test]
fn a_ci_that_never_settles_is_unresolved_once_the_window_passes() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = watching(7, &sha('b'));
    put(&store, &w);
    f.rollups
        .insert(sha('b'), rollup(&[(REQ, "completed", Some("cancelled"))]));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Watching);
    // Still inside the window; past it, the watch says so instead of waiting forever.
    let past = hours_later(at(2), super::super::settle_window_secs() / 3600 + 1);
    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut w, past);
    });
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.detail.as_deref().unwrap().starts_with("ci_never_settled"));
    assert!(f.construct_plans.is_empty(), "an unsettled CI is never a revert");
    assert!(events(&emitted, "unresolved") <= 1);
}

#[test]
fn a_failed_required_lookup_never_concludes_until_the_retries_are_spent() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    f.required_error = Some("HTTP 403 for the protection read".to_string());
    let mut w = watching(7, &sha('b'));
    w.landed.as_mut().unwrap().required = None;
    f.rollups.insert(sha('b'), red());
    put(&store, &w);
    for _ in 1..MAX_REQUIRED_FAILURES {
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(w.state, WatchState::Watching, "an unknown required set is no verdict");
        assert!(f.ci_reads.is_empty(), "CI is not even read while the required set is unknown");
    }
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("required_lookup_failed"));
    assert!(f.construct_plans.is_empty());
}

#[test]
fn a_branch_that_requires_nothing_cannot_decide() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    f.required = vec![];
    let mut w = watching(7, &sha('b'));
    w.landed.as_mut().unwrap().required = None;
    f.rollups.insert(sha('b'), red());
    put(&store, &w);
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("no_required_checks"));
    assert!(f.ci_reads.is_empty(), "a failure there could never be a required one");
}

#[test]
fn a_ci_that_cannot_be_read_is_not_a_verdict() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = watching(7, &sha('b'));
    put(&store, &w);
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Watching);
    assert_eq!(w.updated_at, stamp_of(at(0)));
}

#[test]
fn a_later_merge_that_goes_red_is_reverted_and_the_earlier_one_kept() {
    // Two protected merges land. The first is green; the second is red. Only
    // the second is reverted, and the first stays green: each watch judges
    // its own landed commit and no other SHA's result.
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut first = watching(1, &sha('b'));
    let mut second = watching(2, &sha('d'));
    put(&store, &first);
    put(&store, &second);
    f.rollups.insert(sha('b'), green());
    f.rollups.insert(sha('d'), red());
    step(&mut f, &store, &mut first, at(4));
    step(&mut f, &store, &mut second, at(4));
    assert_eq!(first.state, WatchState::Green);
    assert_eq!(second.state, WatchState::Reverting);
    assert_eq!(
        f.ci_reads,
        vec![sha('b'), sha('d')],
        "each watch read exactly its own landed commit"
    );
    assert_eq!(second.revert.as_ref().unwrap().branch, revert::branch_name(2, &sha('d')));

    let head = revert_pr_is_ready(&mut f, 900);
    step(&mut f, &store, &mut second, at(5));
    step(&mut f, &store, &mut second, at(5));
    assert_eq!(second.state, WatchState::Reverted);
    assert_eq!(first.state, WatchState::Green, "the green merge is untouched");
    assert_eq!(f.merges, vec![(900, head)]);
    assert_eq!(
        f.construct_plans,
        vec![revert::OwnedPlan::of(
            "main",
            &sha('d'),
            2,
            &sha('a'),
            &revert::branch_name(2, &sha('d'))
        )],
        "the revert undoes the red merge's own PR head"
    );
}

// ---------------------------------------------------------------------------
// Reverting → reverted
// ---------------------------------------------------------------------------

#[test]
fn a_red_merge_opens_a_revert_and_lands_it_through_its_required_checks() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = watching(7, &sha('b'));
    put(&store, &w);
    f.rollups.insert(sha('b'), red());

    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverting);
    let branch = revert::branch_name(7, &sha('b'));
    assert_eq!(w.revert.as_ref().unwrap().branch, branch);
    assert_eq!(w.landed.as_ref().unwrap().failed, vec![REQ.to_string()]);
    assert_eq!(store.load(7), Some(w.clone()), "the red verdict is persisted before any write");

    // Build the branch, push it, open the PR.
    let head = revert_pr_is_ready(&mut f, 900);
    step(&mut f, &store, &mut w, at(5));
    assert_eq!(
        f.construct_plans,
        vec![revert::OwnedPlan::of(
            "main",
            &sha('b'),
            7,
            &sha('a'),
            &branch
        )]
    );
    assert_eq!(f.pushes, vec![(branch.clone(), head.clone())]);
    assert_eq!(f.opened.len(), 1);
    let opened = &f.opened[0];
    assert_eq!(opened.0, branch);
    assert_eq!(opened.1, "main", "the revert PR targets the default branch");
    assert!(
        revert::carries_marker(&opened.3, 7, &sha('b'), &sha('a')),
        "the PR carries the marker tying it to the merge"
    );
    assert!(f.merges.is_empty(), "the PR is not merged in the tick that opened it");
    assert_eq!(w.revert.as_ref().unwrap().pr, Some(900));
    assert_eq!(store.load(7), Some(w.clone()), "the PR number is persisted before the merge");

    // The revert head's required check is green: merge, pinned to that head.
    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut w, at(5));
    });
    assert_eq!(w.state, WatchState::Reverted);
    assert_eq!(f.merges, vec![(900, head)]);
    assert_eq!(w.revert.as_ref().unwrap().commit.as_deref(), Some(sha('d').as_str()));
    assert_eq!(store.load(7), Some(w.clone()));
    assert!(events(&emitted, "reverted") <= 1);
    assert_eq!(f.comments.len(), 1, "the merge's PR is told it was reverted");
    assert!(f.comments[0].1.contains("Reverted automatically"));
    assert!(f.comments[0].1.contains(&notice_marker(&w)));

    // Terminal: a further step does nothing at all.
    let reads = f.ci_reads.len();
    step(&mut f, &store, &mut w, at(6));
    assert_eq!(f.ci_reads.len(), reads);
    assert_eq!(f.merges.len(), 1);
}

#[test]
fn the_revert_waits_for_its_own_required_checks() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    f.pulls.insert(900, facts(PullState::Open, &sha('e'), ""));
    f.rollups
        .insert(sha('e'), rollup(&[(REQ, "in_progress", None)]));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverting);
    assert!(f.merges.is_empty(), "a pending revert is never merged");
    assert_eq!(f.ci_reads, vec![sha('e').to_string()], "the revert head's CI is what is read");

    f.rollups.insert(sha('e'), green());
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverted);
    assert_eq!(f.merges.len(), 1);
}

#[test]
fn a_revert_head_that_goes_red_is_left_for_a_human() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    f.pulls.insert(900, facts(PullState::Open, &sha('e'), ""));
    f.rollups.insert(sha('e'), red());
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.detail.as_deref().unwrap().starts_with("revert_ci_red"));
    assert!(f.merges.is_empty());
    assert_eq!(f.comments.len(), 1);
    assert!(
        f.comments[0].1.contains("open as PR #900"),
        "the notice says where the revert is"
    );
}

#[test]
fn a_conflicting_revert_is_unresolved_and_surfaced_once() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    f.construct
        .push_back(Err(ConstructError::Conflict(vec!["src/lib.rs".to_string()])));
    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut w, at(4));
    });
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.detail.as_deref().unwrap().starts_with("revert_conflict"));
    assert!(w.detail.as_deref().unwrap().contains("src/lib.rs"));
    assert!(
        f.pushes.is_empty() && f.opened.is_empty(),
        "a conflicting revert publishes nothing"
    );
    assert_eq!(f.comments.len(), 1, "the conflict is surfaced on the merge's PR");
    assert!(f.comments[0].1.contains("revert_conflict"));
    assert!(events(&emitted, "unresolved") <= 1);

    step(&mut f, &store, &mut w, at(5));
    assert_eq!(f.comments.len(), 1, "a concluded watch posts its notice once");
    assert_eq!(f.construct_plans.len(), 1);
}

#[test]
fn a_notice_is_not_reposted_after_a_crash_following_the_post() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    f.construct
        .push_back(Err(ConstructError::Conflict(vec!["a.rs".to_string()])));
    f.comment_ok = false;
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.notify.is_some(), "an unposted notice stays pending");

    // The post went through but the record was never saved: the PR already
    // carries the marker, so it is not posted again.
    f.comment_ok = true;
    f.comments.push((7, notice(&w)));
    step(&mut f, &store, &mut w, at(5));
    assert!(w.notify.is_none());
    assert_eq!(f.comments.len(), 1);

    // An unreadable comment stream leaves the notice pending.
    let mut w = reverting(8, &sha('b'));
    w.state = WatchState::Unresolved;
    w.detail = Some("revert_conflict: x".to_string());
    w.notify = Some(notice(&w));
    put(&store, &w);
    f.comments_readable = false;
    step(&mut f, &store, &mut w, at(5));
    assert!(w.notify.is_some(), "not read, not assumed absent, not duplicated");
}

#[test]
fn a_crash_between_the_push_and_the_record_is_adopted_not_repeated() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    // The build was recorded and pushed, the PR was opened, and then the
    // process died before the record learned the PR: the open call itself
    // reports failure. The branch is at the recorded build, so it is adopted.
    f.open_results.push_back(Err("process killed".to_string()));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverting);
    assert_eq!(w.revert.as_ref().unwrap().attempts, 1);
    assert_eq!(f.construct_plans.len(), 1);

    let marker = revert::marker(7, &sha('b'), &sha('a'));
    f.adoptable
        .insert(format!("{}\u{1}{marker}", revert::branch_name(7, &sha('b'))), 900);
    let head = revert_pr_is_ready(&mut f, 900);
    step(&mut f, &store, &mut w, at(5));
    assert_eq!(w.revert.as_ref().unwrap().pr, Some(900));
    assert_eq!(
        f.construct_plans.len(),
        1,
        "the branch an earlier attempt pushed is adopted, not rebuilt"
    );
    assert_eq!(f.pushes.len(), 1);
    assert_eq!(f.opened.len(), 1, "and its PR is not opened a second time");

    step(&mut f, &store, &mut w, at(5));
    assert_eq!(w.state, WatchState::Reverted);
    assert_eq!(f.merges, vec![(900, head)]);
}

#[test]
fn a_crash_after_the_merge_never_merges_twice() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    let before = w.clone();
    put(&store, &w);
    let head = revert_pr_is_ready(&mut f, 900);
    crate::observability::ops::capture::without_global_sink(|| step(&mut f, &store, &mut w, at(4)));
    assert_eq!(w.state, WatchState::Reverted);

    // The merge call returned, the process died before the record was saved:
    // the store still says the revert is in flight. The PR is re-read first.
    let mut replayed = before;
    crate::observability::ops::capture::without_global_sink(|| {
        step(&mut f, &store, &mut replayed, at(4))
    });
    assert_eq!(replayed.state, WatchState::Reverted);
    assert_eq!(replayed.revert.as_ref().unwrap().commit.as_deref(), Some(sha('d').as_str()));
    assert_eq!(f.merges, vec![(900, head)], "one merge call, ever");

    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut replayed, at(5));
    });
    assert_eq!(
        events(&emitted, "reverted"),
        1,
        "the first available sink receives the pending event"
    );
    let (_, again) = crate::observability::ops::capture::capture(|| {
        run_pass(&mut f, &store, || false, at(6));
    });
    assert_eq!(events(&again, "reverted"), 0);
}

#[test]
fn a_refused_merge_is_surfaced_after_bounded_retries() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    revert_pr_is_ready(&mut f, 900);
    for _ in 0..MAX_MERGE_REFUSALS - 1 {
        f.merge
            .push_back(MergeOutcome::Failed(" protected branch required reviews".into()));
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(w.state, WatchState::Reverting);
    }
    f.merge
        .push_back(MergeOutcome::Failed("review required".into()));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_merge_refused"));
    assert_eq!(f.merges.len(), usize::try_from(MAX_MERGE_REFUSALS).unwrap());
    assert_eq!(f.comments.len(), 1);
}

#[test]
fn a_push_to_the_revert_branch_is_never_merged() {
    // The revert PR's head is green — but it is not the head this watch
    // built. Someone pushed to the branch, and no green CI on a commit Loom
    // did not make is Loom's to merge.
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    w.revert.as_mut().unwrap().pr = Some(900);
    w.revert.as_mut().unwrap().built = Some(sha('e'));
    put(&store, &w);
    f.pulls.insert(900, facts(PullState::Open, &sha('f'), ""));
    f.rollups.insert(sha('f'), green());
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_head_moved"));
    assert!(f.ci_reads.is_empty(), "a foreign head's CI is not even read");
    assert!(f.merges.is_empty());

    // A revert PR on a branch this watch recorded no build for is not Loom's,
    // marker or no marker: its green head is never merged, nor its CI read.
    let mut w = reverting(8, &sha('d'));
    w.revert.as_mut().unwrap().pr = Some(901);
    put(&store, &w);
    revert_pr_is_ready(&mut f, 901);
    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(&mut f, &store, &mut w, at(4));
    });
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_branch_foreign"));
    assert!(f.merges.is_empty(), "an unbuilt head is never merged");
    assert!(f.ci_reads.is_empty(), "and its CI is not even read");
    assert_eq!(store.load(8), Some(w.clone()), "the hold is persisted");
    assert!(events(&emitted, "unresolved") <= 1);
    assert!(
        f.comments
            .iter()
            .any(|(pr, b)| *pr == 8 && b.contains("revert_branch_foreign")),
        "a human is told on the merge's PR"
    );
}

/// A foreign head staged on the predictable revert branch name before the
/// watch got there, with or without a PR carrying the public marker.
fn assert_foreign_branch_is_held(f: &mut Fake, store: &Store, w: &mut Watch) {
    let (_, emitted) = crate::observability::ops::capture::capture(|| {
        step(f, store, w, at(4));
    });
    assert_eq!(w.state, WatchState::Unresolved);
    let detail = w.detail.as_deref().unwrap();
    assert!(detail.starts_with("revert_branch_foreign"), "{detail}");
    assert!(detail.contains(&sha('f')), "the foreign head is named: {detail}");
    let r = w.revert.as_ref().unwrap();
    assert_eq!(r.pr, None, "no PR is adopted");
    assert!(f.construct_plans.is_empty(), "nothing is built over it");
    assert!(f.pushes.is_empty(), "nothing is pushed");
    assert!(f.opened.is_empty(), "no PR is opened on it");
    assert!(f.labels.is_empty(), "no PR is offered to review");
    assert!(f.merges.is_empty(), "nothing is merged");
    assert_eq!(store.load(w.pr), Some(w.clone()), "the hold survives a restart");
    assert!(events(&emitted, "unresolved") <= 1);
    assert_eq!(f.comments.len(), 1, "the merge's PR is told once");
    assert!(f.comments[0].1.contains("revert_branch_foreign"));

    // A restart, or any later tick, does nothing further.
    let mut again = store.load(w.pr).unwrap();
    step(f, store, &mut again, at(5));
    assert!(f.pushes.is_empty() && f.opened.is_empty() && f.merges.is_empty());
    assert_eq!(f.comments.len(), 1);
}

#[test]
fn a_foreign_revert_branch_with_no_pr_is_held_for_a_human() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    let branch = revert::branch_name(7, &sha('b'));
    f.branches.insert(branch, sha('f'));
    f.rollups.insert(sha('f'), green());
    assert_foreign_branch_is_held(&mut f, &store, &mut w);
}

#[test]
fn a_foreign_revert_branch_with_a_marker_pr_is_held_for_a_human() {
    // The marker is public and deterministic, and a same-repository branch
    // is "trusted" by `adopt`: neither makes the head one Loom built.
    for queue in [false, true] {
        let (_dir, store) = store();
        let mut f = Fake::new();
        f.queue = queue;
        let mut w = reverting(7, &sha('b'));
        put(&store, &w);
        let branch = revert::branch_name(7, &sha('b'));
        f.branches.insert(branch.clone(), sha('f'));
        let marker = revert::marker(7, &sha('b'), &sha('a'));
        f.adoptable.insert(format!("{branch}\u{1}{marker}"), 950);
        f.pulls.insert(950, facts(PullState::Open, &sha('f'), ""));
        f.rollups.insert(sha('f'), green());
        assert_foreign_branch_is_held(&mut f, &store, &mut w);
    }
}

#[test]
fn a_revert_pr_into_another_base_is_never_merged_or_reported_reverted() {
    for state in [PullState::Open, PullState::Merged] {
        let (_dir, store) = store();
        let mut f = Fake::new();
        let mut w = reverting(7, &sha('b'));
        put(&store, &w);
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(w.revert.as_ref().unwrap().pr, Some(900));
        let mut p = facts(state, &sha('e'), &sha('c'));
        p.base = "release".to_string();
        f.pulls.insert(900, p);
        f.rollups.insert(sha('e'), green());
        step(&mut f, &store, &mut w, at(5));
        assert_eq!(w.state, WatchState::Unresolved);
        let detail = w.detail.as_deref().unwrap();
        assert!(detail.starts_with("revert_branch_foreign"), "{detail}");
        assert!(f.merges.is_empty(), "nothing is merged into the wrong base");
    }
}

#[test]
fn a_revert_branch_moved_after_the_push_is_never_merged() {
    // The watch built `e`, recorded it, and pushed it. Before the PR existed
    // (a crash after the push, then a foreign push), the branch moved to `f`.
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    let branch = revert::branch_name(7, &sha('b'));
    f.open_results.push_back(Err("process killed".to_string()));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(f.pushes, vec![(branch.clone(), sha('e'))]);
    assert_eq!(w.revert.as_ref().unwrap().built, Some(sha('e')));
    f.branches.insert(branch.clone(), sha('f'));
    f.rollups.insert(sha('f'), green());
    step(&mut f, &store, &mut w, at(5));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_branch_foreign"));
    assert_eq!(f.opened.len(), 1, "the failed open is the only one");
    assert!(f.merges.is_empty());

    // The same push after the PR was opened: the PR's head is no longer the
    // one built, and its green CI is never Loom's to merge.
    let (_dir, store) = fresh_store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.revert.as_ref().unwrap().pr, Some(900));
    f.branches.insert(branch, sha('f'));
    f.pulls.insert(900, facts(PullState::Open, &sha('f'), ""));
    f.rollups.insert(sha('f'), green());
    step(&mut f, &store, &mut w, at(5));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_head_moved"));
    assert!(f.merges.is_empty());
    assert!(f.ci_reads.iter().all(|s| *s != sha('f')), "the moved head's CI is not read");
}

#[test]
fn a_restart_between_the_build_and_the_push_rebuilds_and_never_adopts() {
    // A tick built `c`, recorded it, and died before pushing: the record
    // names a build that was never published.
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    w.revert.as_mut().unwrap().built = Some(sha('c'));
    put(&store, &w);
    let branch = revert::branch_name(7, &sha('b'));

    // A new process reads the record from disk. No branch: build again, and
    // the new build replaces the recorded one before it is pushed.
    let mut w = store.load(7).unwrap();
    let head = revert_pr_is_ready(&mut f, 900);
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(f.construct_plans.len(), 1, "an unpublished build is rebuilt");
    assert_eq!(f.pushes, vec![(branch.clone(), head.clone())]);
    assert_eq!(w.revert.as_ref().unwrap().built, Some(head.clone()));
    let mut w = store.load(7).unwrap();
    step(&mut f, &store, &mut w, at(5));
    assert_eq!(w.state, WatchState::Reverted);
    assert_eq!(f.merges, vec![(900, head)], "only the head this watch built lands");

    // The same restart, but someone staged the branch in the gap: the head
    // there is not the recorded build, so it is held — not adopted.
    let (_dir, store) = fresh_store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    w.revert.as_mut().unwrap().built = Some(sha('c'));
    put(&store, &w);
    f.branches.insert(branch, sha('f'));
    let mut w = store.load(7).unwrap();
    assert_foreign_branch_is_held(&mut f, &store, &mut w);
}

#[cfg(unix)]
#[test]
fn a_build_that_cannot_be_recorded_is_never_pushed() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    let records = dir.path().join(".loom/state/main-ci-watch");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o555)).unwrap();
    let writable = std::fs::write(records.join("probe"), b"").is_ok();
    if !writable {
        step(&mut f, &store, &mut w, at(4));
    }
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o755)).unwrap();
    if writable {
        // Running as a user the mode bits do not bind (root): not testable here.
        return;
    }
    assert_eq!(f.construct_plans.len(), 1);
    assert!(f.pushes.is_empty(), "an unrecorded build publishes nothing");
    assert!(f.opened.is_empty() && f.merges.is_empty());
    assert_eq!(w.state, WatchState::Reverting, "a retry, not a conclusion");
}

#[test]
fn a_strict_base_update_holds_and_the_moved_head_stops_the_next_tick() {
    // #17231: the forge updated the BEHIND revert branch instead of merging
    // it (`merge_outcome` maps that to `Held`). The tick waits, and the next
    // tick's head-pin check finds the update commit, not the built head.
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    let built = revert_pr_is_ready(&mut f, 900);
    f.merge
        .push_back(MergeOutcome::Held("strict base: branch updated".into()));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverting, "a strict-base update is a hold");
    assert_eq!(w.revert.as_ref().unwrap().merge_refusals, 0, "not a refusal");
    assert_eq!(f.merges, vec![(900, built.clone())]);

    // The update moved the PR to a merge commit of `main` into the branch.
    f.pulls.insert(900, facts(PullState::Open, &sha('9'), ""));
    f.rollups.insert(sha('9'), green());
    let reads = f.ci_reads.len();
    step(&mut f, &store, &mut w, at(5));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_head_moved"));
    assert_eq!(f.ci_reads.len(), reads, "the check fires before any CI read");
    assert_eq!(f.merges.len(), 1, "and before any further merge call");
}

#[test]
fn a_held_merge_waits_and_a_moved_revert_head_stops() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    revert_pr_is_ready(&mut f, 900);
    f.merge
        .push_back(MergeOutcome::Held("required check pending".into()));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverting, "a hold is not a refusal");
    assert_eq!(w.revert.as_ref().unwrap().merge_refusals, 0);

    f.merge
        .push_back(MergeOutcome::HeadMoved { current: sha('f') });
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_head_moved"));
}

#[test]
fn a_revert_that_never_lands_or_is_closed_is_unresolved() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    w.revert.as_mut().unwrap().pr = Some(900);
    put(&store, &w);
    f.pulls.insert(900, facts(PullState::Closed, &sha('e'), ""));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.detail.as_deref().unwrap().starts_with("revert_pr_closed"));

    let mut w = reverting(8, &sha('b'));
    put(&store, &w);
    step(
        &mut f,
        &store,
        &mut w,
        hours_later(at(3), super::super::settle_window_secs() / 3600 + 1),
    );
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_not_landed"));
    assert!(f.construct_plans.is_empty(), "a watch already out of time builds nothing");
}

#[test]
fn failed_attempts_are_retried_until_the_bound() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    for _ in 0..MAX_REVERT_ATTEMPTS - 1 {
        f.construct
            .push_back(Err(ConstructError::Failed("fetch timed out".into())));
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(w.state, WatchState::Reverting);
    }
    f.construct
        .push_back(Err(ConstructError::Failed("the scratch worktree could not be created".into())));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.detail.as_deref().unwrap().starts_with("revert_failed"));
    assert_eq!(f.construct_plans.len(), usize::try_from(MAX_REVERT_ATTEMPTS).unwrap());
}

#[test]
fn gits_final_answers_are_surfaced_at_once_not_retried() {
    for (error, token) in [
        (ConstructError::NothingToRevert, "nothing_to_revert"),
        (ConstructError::NotOnBase, "revert_not_on_branch"),
    ] {
        let (_dir, store) = store();
        let mut f = Fake::new();
        let mut w = reverting(7, &sha('b'));
        put(&store, &w);
        f.construct.push_back(Err(error));
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(w.state, WatchState::Unresolved, "{token}");
        assert!(w.detail.as_deref().unwrap().starts_with(token), "{token}");
        assert_eq!(w.revert.as_ref().unwrap().attempts, 0, "{token}: not an attempt");
        assert!(f.pushes.is_empty() && f.opened.is_empty(), "{token}: nothing published");
    }
}

// ---------------------------------------------------------------------------
// Queue repositories
// ---------------------------------------------------------------------------

#[test]
fn a_queue_repository_offers_the_revert_to_review_instead_of_merging() {
    // The queue's own required check demands a Judge's authorization: Loom
    // does not forge one, so the revert PR is handed to the pipeline and the
    // watch waits for the queue to land it.
    let (_dir, store) = store();
    let mut f = Fake::new();
    f.queue = true;
    let mut w = reverting(7, &sha('b'));
    put(&store, &w);
    let head = revert_pr_is_ready(&mut f, 900);
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.revert.as_ref().unwrap().pr, Some(900));
    assert!(w.revert.as_ref().unwrap().review_requested);
    assert_eq!(f.labels, vec![900]);
    assert!(f.merges.is_empty(), "a green revert head is not merged past the queue");

    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverting, "still queued");
    assert_eq!(f.labels, vec![900], "the label is added once");

    f.pulls
        .insert(900, facts(PullState::Merged, &head, &sha('d')));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverted);
    assert!(f.merges.is_empty());
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

#[test]
fn registration_pins_the_head_and_is_idempotent() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    f.pulls.insert(7, facts(PullState::Open, &sha('a'), ""));
    let Registered::New(w) =
        register(&mut f, &store, NWO, 7, &sha('a'), "champion", at(0)).unwrap()
    else {
        panic!("a first registration is new");
    };
    assert_eq!(w.state, WatchState::Registered);
    assert_eq!(store.load(7), Some(w.clone()), "exit 0 means the record is on disk");

    let Registered::Already(again) =
        register(&mut f, &store, NWO, 7, &sha('a'), "champion", at(1)).unwrap()
    else {
        panic!("the same head is already registered");
    };
    assert_eq!(again, w, "and nothing was rewritten");

    // A PR that has already merged at the registered head is accepted too:
    // the tick ties it on its next pass.
    f.pulls
        .insert(8, facts(PullState::Merged, &sha('a'), &sha('b')));
    assert!(matches!(
        register(&mut f, &store, NWO, 8, &sha('a'), "champion", at(1)).unwrap(),
        Registered::New(w) if w.landed.is_none() && w.state == WatchState::Registered
    ));
}

#[test]
fn registration_refuses_a_stale_head_and_writes_nothing() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    f.pulls.insert(7, facts(PullState::Open, &sha('c'), ""));
    let err = register(&mut f, &store, NWO, 7, &sha('a'), "champion", at(0)).unwrap_err();
    assert!(err.contains("is at head"), "{err}");
    assert!(store.load(7).is_none(), "a refused registration writes nothing");

    f.pulls.insert(8, facts(PullState::Closed, &sha('a'), ""));
    assert!(register(&mut f, &store, NWO, 8, &sha('a'), "champion", at(0)).is_err());

    assert!(
        register(&mut f, &store, NWO, 9, &sha('a'), "champion", at(0)).is_err(),
        "an unreadable PR is no registration"
    );
    assert!(register(&mut f, &store, NWO, 10, "abc", "champion", at(0)).is_err());
    assert!(store.all().is_empty());
}

#[test]
fn a_live_watch_keeps_its_head_and_a_dead_one_may_be_replaced() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    f.pulls.insert(7, facts(PullState::Open, &sha('c'), ""));
    put(&store, &watching(7, &sha('b')));
    let err = register(&mut f, &store, NWO, 7, &sha('c'), "champion", at(0)).unwrap_err();
    assert!(err.contains("already has a watch"), "a landed commit stays tied to one head");

    let mut dead = registered(8, &sha('a'));
    dead.state = WatchState::Abandoned;
    put(&store, &dead);
    f.pulls.insert(8, facts(PullState::Open, &sha('c'), ""));
    assert!(matches!(
        register(&mut f, &store, NWO, 8, &sha('c'), "champion", at(0)).unwrap(),
        Registered::New(w) if w.head == sha('c')
    ));

    // A dead registration that names the same head is re-registered too: the
    // PR came back to it, and "already on disk" would be a dead watch.
    let mut dead = registered(9, &sha('c'));
    dead.state = WatchState::Abandoned;
    put(&store, &dead);
    f.pulls.insert(9, facts(PullState::Open, &sha('c'), ""));
    assert!(matches!(
        register(&mut f, &store, NWO, 9, &sha('c'), "champion", at(0)).unwrap(),
        Registered::New(w) if w.state == WatchState::Registered
    ));
}

// ---------------------------------------------------------------------------
// Restarts and the pass
// ---------------------------------------------------------------------------

#[test]
fn a_restart_neither_loses_an_outstanding_watch_nor_repeats_its_conclusion() {
    let (dir, store) = store();
    let mut f = Fake::new();
    let w = watching(7, &sha('b'));
    put(&store, &w);
    let idle = watching(8, &sha('d'));
    put(&store, &idle);
    f.rollups.insert(sha('b'), green());
    f.rollups
        .insert(sha('d'), rollup(&[(REQ, "in_progress", None)]));

    // A new process: a store built afresh over the same directory.
    let store = Store::for_root(dir.path());
    run_pass(&mut f, &store, || false, at(4));
    let w = store.load(7).unwrap();
    let idle = store.load(8).unwrap();
    assert_eq!(w.state, WatchState::Green);
    assert_eq!(idle.state, WatchState::Watching, "the outstanding watch is still open");
    assert_eq!(store.open(), vec![idle.clone()]);

    let reads = f.ci_reads.len();
    run_pass(&mut f, &store, || false, at(5));
    assert_eq!(f.ci_reads.len(), reads + 1, "only the open watch is read again");
    assert_eq!(store.load(7), Some(w), "the concluded watch is not revisited");
}

#[test]
fn a_pass_stops_between_watches_when_the_rate_limit_is_spent() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    put(&store, &watching(7, &sha('b')));
    put(&store, &watching(8, &sha('d')));
    f.rollups.insert(sha('b'), green());
    let spent = std::cell::Cell::new(false);
    run_pass(
        &mut f,
        &store,
        || {
            let was = spent.get();
            spent.set(true);
            was
        },
        at(4),
    );
    assert_eq!(f.ci_reads, vec![sha('b')], "the second watch waits for the next tick");
    assert_eq!(store.load(7).unwrap().state, WatchState::Green);
    assert_eq!(store.load(8).unwrap().state, WatchState::Watching);
}

#[test]
fn a_pr_document_is_read_for_exactly_the_fields_the_tie_needs() {
    let merged = serde_json::json!({
        "merged": true, "state": "closed", "merge_commit_sha": "B".repeat(40),
        "head": {"sha": "A".repeat(40)}, "merged_at": "2026-12-04T01:00:00Z"
    });
    let p = PullFacts::from_json(&merged).unwrap();
    assert_eq!(p.state, PullState::Merged);
    assert_eq!(p.head, sha('a'), "SHAs are lower-cased");
    assert_eq!(p.merge_commit, sha('b'));

    let open =
        serde_json::json!({"merged": false, "state": "open", "head": {"sha": "a".repeat(40)}});
    assert_eq!(PullFacts::from_json(&open).unwrap().state, PullState::Open);

    for broken in [
        serde_json::json!({"state": "closed"}),
        serde_json::json!({"merged": "true", "state": "open", "head": {"sha": "a".repeat(40)}}),
        serde_json::json!({"merged": false, "state": "draft", "head": {"sha": "a".repeat(40)}}),
        serde_json::json!({"merged": false, "state": "open"}),
    ] {
        assert!(PullFacts::from_json(&broken).is_none(), "{broken} is not a fact");
    }
}

#[test]
fn the_notice_names_the_landing_and_is_idempotent_by_marker() {
    let mut w = reverting(7, &sha('b'));
    w.revert.as_mut().unwrap().pr = Some(900);
    w.state = WatchState::Unresolved;
    w.detail = Some("revert_conflict: in `a.rs`".to_string());
    let n = notice(&w);
    assert!(n.contains("revert_conflict: in `a.rs`"));
    assert!(n.contains("open as PR #900"));
    assert!(!notice_marker(&w).is_empty());
    assert!(n.starts_with(&notice_marker(&w)));
    let mut other = w.clone();
    other.state = WatchState::Reverted;
    assert_ne!(notice_marker(&w), notice_marker(&other), "one marker per outcome");
    assert!(crate::merge_pr::refs::closing_refs(&n).is_empty(), "a notice closes nothing");
}

#[test]
fn main_watch_rejects_a_release_branch_landing() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut p = facts(PullState::Merged, &sha('a'), &sha('b'));
    p.base = "release".into();
    f.pulls.insert(7, p);
    put(&store, &registered(7, &sha('a')));
    run_pass(&mut f, &store, || false, at(2));
    let w = store.load(7).unwrap();
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.landed.is_none() && f.ci_reads.is_empty());
    assert!(w.detail.unwrap().starts_with("landed_base_mismatch"));
}

#[test]
fn a_direct_merge_waits_for_positive_readback_across_ticks() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    let head = revert_pr_is_ready(&mut f, 900);
    f.merge_readback = Some(None);
    put(&store, &w);
    run_pass(&mut f, &store, || false, at(4));
    assert!(store.load(7).unwrap().revert.unwrap().awaiting_receipt);
    for (state, commit) in [(PullState::Open, ""), (PullState::Merged, "abc")] {
        f.pulls.insert(900, facts(state, &head, commit));
        run_pass(&mut f, &store, || false, at(4));
        assert_eq!(store.load(7).unwrap().state, WatchState::Reverting);
        assert!(f.comments.is_empty());
    }
    f.pulls
        .insert(900, facts(PullState::Merged, &head, &sha('d')));
    run_pass(&mut f, &store, || false, at(5));
    assert_eq!(store.load(7).unwrap().revert.unwrap().commit, Some(sha('d')));
    assert_eq!(f.merges.len(), 1);
}

#[test]
fn both_merge_paths_reject_a_receipt_for_a_different_head_or_base() {
    for direct in [true, false] {
        for wrong_head in [true, false] {
            let (_dir, store) = store();
            let mut f = Fake::new();
            let mut w = reverting(7, &sha('b'));
            opened_by_this_watch(&mut w, 900);
            revert_pr_is_ready(&mut f, 900);
            let mut receipt = facts(PullState::Merged, &sha('e'), &sha('d'));
            if wrong_head {
                receipt.head = sha('a');
            } else {
                receipt.base = "release".into();
            }
            if direct {
                f.merge_readback = Some(Some(receipt));
            } else {
                f.pulls.insert(900, receipt);
            }
            put(&store, &w);
            run_pass(&mut f, &store, || false, at(4));
            let w = store.load(7).unwrap();
            assert_eq!(w.state, WatchState::Unresolved);
            assert!(w.revert.unwrap().commit.is_none());
            assert!(f
                .comments
                .iter()
                .all(|(_, body)| !body.contains("Reverted automatically")));
        }
    }
}

#[test]
fn invalid_merge_mode_holds_until_the_queue_can_take_the_revert() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    revert_pr_is_ready(&mut f, 900);
    put(&store, &w);
    f.mode_error = Some("invalid merge mode".into());
    run_pass(&mut f, &store, || false, at(4));
    assert!(f.merges.is_empty() && f.labels.is_empty() && f.ci_reads.is_empty());
    f.mode_error = None;
    f.queue = true;
    run_pass(&mut f, &store, || false, at(5));
    assert_eq!(f.labels, vec![900]);
    assert!(f.merges.is_empty());
}

#[test]
fn a_busy_watch_is_skipped_and_reloaded_after_its_owner_finishes() {
    let (dir, store) = store();
    let mut f = Fake::new();
    put(&store, &reverting(7, &sha('b')));
    let second = Store::for_root(dir.path());
    let guard = store.try_lock(7).unwrap().unwrap();
    run_pass(&mut f, &second, || false, at(4));
    assert!(f.construct_plans.is_empty());
    assert!(register(&mut f, &second, NWO, 7, &sha('a'), "champion", at(4)).is_err());
    drop(guard);
    run_pass(&mut f, &second, || false, at(4));
    run_pass(&mut f, &store, || false, at(4));
    assert_eq!(f.construct_plans.len(), 1);
    assert_eq!(f.opened.len(), 1);
}

#[test]
fn a_failed_terminal_notice_is_delivered_by_a_later_pass() {
    let (dir, store) = store();
    let mut f = Fake::new();
    put(&store, &reverting(7, &sha('b')));
    f.construct.push_back(Err(ConstructError::NotOnBase));
    f.comment_ok = false;
    crate::observability::ops::capture::without_global_sink(|| {
        run_pass(&mut f, &store, || false, at(4))
    });
    let w = store.load(7).unwrap();
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w.notify.is_some() && !w.pending_events.is_empty());
    let again = Store::for_root(dir.path());
    f.comment_ok = true;
    let (_, emitted) =
        crate::observability::ops::capture::capture(|| run_pass(&mut f, &again, || false, at(5)));
    assert_eq!(f.comments.len(), 1);
    assert_eq!(events(&emitted, "unresolved"), 1);
    assert!(again.open().is_empty());
}

// ---------------------------------------------------------------------------
// The direct merge of a revert: holds, grant widening and the destination
// ---------------------------------------------------------------------------

#[test]
fn a_hold_label_on_the_revert_pr_stops_its_direct_merge() {
    for hold in ["loom:frozen", "loom:operator", "loom:operator-decision"] {
        let (_dir, store) = store();
        let mut f = Fake::new();
        let mut w = reverting(7, &sha('b'));
        opened_by_this_watch(&mut w, 900);
        put(&store, &w);
        let head = revert_pr_is_ready(&mut f, 900);
        f.pulls.get_mut(&900).unwrap().labels = Some(vec!["loom:revert".into(), hold.into()]);
        step(&mut f, &store, &mut w, at(4));
        assert!(f.merges.is_empty(), "{hold}: a held revert is never merged");
        assert_eq!(w.state, WatchState::Reverting, "{hold}: the watch stays pending");

        // The human lifts the hold: the next tick merges.
        f.pulls.get_mut(&900).unwrap().labels = Some(vec!["loom:revert".into()]);
        step(&mut f, &store, &mut w, at(4));
        assert_eq!(f.merges, vec![(900, head)], "{hold}");
        assert_eq!(w.state, WatchState::Reverted, "{hold}");
    }
}

#[test]
fn a_hold_added_while_ci_is_read_is_seen_by_the_pre_merge_read() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    let head = revert_pr_is_ready(&mut f, 900);
    // First read: no hold. The read just before the merge: frozen.
    let mut frozen = facts(PullState::Open, &head, "");
    frozen.labels = Some(vec!["loom:frozen".into()]);
    f.pull_script
        .insert(900, VecDeque::from([facts(PullState::Open, &head, ""), frozen]));
    step(&mut f, &store, &mut w, at(4));
    assert!(f.merges.is_empty());
    assert_eq!(w.state, WatchState::Reverting);
}

#[test]
fn unreadable_labels_are_never_taken_as_no_hold() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    revert_pr_is_ready(&mut f, 900);
    f.pulls.get_mut(&900).unwrap().labels = None;
    step(&mut f, &store, &mut w, at(4));
    assert!(f.merges.is_empty());
    assert_eq!(w.state, WatchState::Reverting);

    // The live reader: a document without a label list has no labels fact.
    let doc = serde_json::json!({
        "merged": false, "state": "open", "head": {"sha": sha('e')}, "base": {"ref": "main"}
    });
    assert_eq!(PullFacts::from_json(&doc).unwrap().labels, None);
    let doc = serde_json::json!({
        "merged": false, "state": "open", "head": {"sha": sha('e')}, "base": {"ref": "main"},
        "labels": [{"name": "loom:frozen"}]
    });
    let p = PullFacts::from_json(&doc).unwrap();
    assert_eq!(p.labels, Some(vec!["loom:frozen".to_string()]));
    assert!(p.hold().unwrap().contains("loom:frozen"));
}

#[test]
fn a_revert_that_widens_a_grant_is_left_for_a_human() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    let head = revert_pr_is_ready(&mut f, 900);
    f.widening = Some(Ok(vec!["app.yml: contents read -> write".into()]));
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(f.widening_reads, vec![(900, head)], "the revert itself is judged, at its head");
    assert!(f.merges.is_empty(), "a widening revert is never merged by the watch");
    assert_eq!(w.state, WatchState::Unresolved);
    let detail = w.detail.as_deref().unwrap();
    assert!(detail.starts_with("revert_widens_grant"), "{detail}");
    assert!(detail.contains("contents read -> write"));
    assert_eq!(f.comments.len(), 1, "the human is told on the original PR");
}

#[test]
fn unreadable_grant_evidence_keeps_the_revert_pending() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    revert_pr_is_ready(&mut f, 900);
    f.widening = Some(Err("the PR's file list may be truncated".into()));
    step(&mut f, &store, &mut w, at(4));
    assert!(f.merges.is_empty());
    assert_eq!(w.state, WatchState::Reverting, "deferred, not concluded");
    f.widening = None;
    step(&mut f, &store, &mut w, at(4));
    assert_eq!(w.state, WatchState::Reverted);
}

#[test]
fn a_base_retargeted_during_the_ci_reads_is_never_merged() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    put(&store, &w);
    let head = revert_pr_is_ready(&mut f, 900);
    let mut moved = facts(PullState::Open, &head, "");
    moved.base = "release".into();
    f.pull_script
        .insert(900, VecDeque::from([facts(PullState::Open, &head, ""), moved]));
    step(&mut f, &store, &mut w, at(4));
    assert!(f.merges.is_empty(), "the destination is re-read before the write");
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_branch_foreign"));
}

// ---------------------------------------------------------------------------
// Deadlines are classified after the evidence is read
// ---------------------------------------------------------------------------

#[test]
fn a_revert_that_landed_during_downtime_is_reverted_not_missing() {
    let (_dir, store) = store();
    let mut f = Fake::new();
    let mut w = reverting(7, &sha('b'));
    opened_by_this_watch(&mut w, 900);
    w.revert.as_mut().unwrap().awaiting_receipt = true;
    put(&store, &w);
    f.pulls
        .insert(900, facts(PullState::Merged, &sha('e'), &sha('d')));
    let late = hours_later(at(3), super::super::settle_window_secs() / 3600 + 1);
    step(&mut f, &store, &mut w, late);
    assert_eq!(f.pulls_read, vec![900], "the receipt is read before the timeout is judged");
    assert_eq!(w.state, WatchState::Reverted);
    assert_eq!(w.revert.as_ref().unwrap().commit.as_deref(), Some(sha('d').as_str()));
    assert!(f.merges.is_empty(), "no write past the window");

    // An unreadable receipt past the window is read again, not reported missing.
    let mut w = reverting(8, &sha('b'));
    opened_by_this_watch(&mut w, 901);
    put(&store, &w);
    step(&mut f, &store, &mut w, late);
    assert_eq!(w.state, WatchState::Reverting);
    // A receipt that shows it never landed is the timeout.
    f.pulls.insert(901, facts(PullState::Open, &sha('e'), ""));
    step(&mut f, &store, &mut w, late);
    assert_eq!(w.state, WatchState::Unresolved);
    assert!(w
        .detail
        .as_deref()
        .unwrap()
        .starts_with("revert_not_landed"));
    assert!(f.merges.is_empty());
}

#[test]
fn a_ci_result_that_concluded_during_downtime_is_a_verdict() {
    let late = hours_later(at(2), super::super::settle_window_secs() / 3600 + 1);
    for (rollup, want) in [(green(), WatchState::Green), (red(), WatchState::Reverting)] {
        let (_dir, store) = store();
        let mut f = Fake::new();
        let mut w = watching(7, &sha('b'));
        put(&store, &w);
        f.rollups.insert(sha('b'), rollup);
        step(&mut f, &store, &mut w, late);
        assert_eq!(f.ci_reads, vec![sha('b')], "the result is read before the deadline");
        assert_eq!(w.state, want);
    }
}
