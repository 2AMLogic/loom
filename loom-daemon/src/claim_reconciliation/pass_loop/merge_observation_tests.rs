#![allow(clippy::unwrap_used)]
//! #14902: the merge-observation pass, against an in-memory forge.
//!
//! The convergence fixture at the bottom is the issue's disposable fixture:
//! one scenario driven twice — once as a **script merge** (the retired
//! `merge-pr.sh` passes replayed through [`bookkeeping::run`] with the
//! shell's own pre-merge facts), once as a **direct forge merge** (only the
//! observation tick) — over identically-seeded state, on a workspace that
//! has no merge queue at all (the direct-mode shape: discovery must not
//! consult the merge mode). After one successful tick both give the same
//! eligible issue state, labels and partial-increment comments, and the
//! pinned [`MergeRecord`] shows the recorded identities.

use super::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use crate::merge_pr::post_merge_bookkeeping as bookkeeping;
use crate::merge_pr::post_merge_cleanup as cleanup;

#[path = "merge_observation_ac_route_tests.rs"]
mod ac_route_tests;

const MERGED_AT: &str = "2026-11-21T10:00:00Z";
const AFTER_MERGE: &str = "2026-11-21T11:30:00Z";
const BEFORE_MERGE: &str = "2026-11-20T08:00:00Z";

#[derive(Default, Clone)]
struct FakeIssue {
    state: String,
    labels: Vec<String>,
    body: String,
    is_pr: bool,
    comments: Vec<String>,
}

impl FakeIssue {
    fn open(labels: &[&str]) -> Self {
        Self {
            state: "open".into(),
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            ..Self::default()
        }
    }
    fn closed(labels: &[&str]) -> Self {
        Self {
            state: "closed".into(),
            ..Self::open(labels)
        }
    }
    fn json(&self) -> String {
        let mut v = serde_json::json!({
            "state": self.state,
            "labels": self.labels.iter().map(|l| serde_json::json!({"name": l})).collect::<Vec<_>>(),
            "body": self.body,
        });
        if self.is_pr {
            v["pull_request"] = serde_json::json!({});
        }
        v.to_string()
    }
}

#[derive(Default)]
struct FakeForge {
    issues: RefCell<HashMap<String, FakeIssue>>,
    branch: String,
    body: String,
    commits: String,
    close_targets: RefCell<Option<String>>,
    merged: Vec<MergedPull>,
    timeline: RefCell<HashMap<String, String>>,
    cbm: HashMap<String, String>,
    classify: HashMap<String, (i32, String)>,
    classify_none: Vec<String>,
    /// Use the installed classifier at this fixture root in place of a canned verdict.
    classifier_root: Option<PathBuf>,
    fail_helpers: Vec<&'static str>,
    calls: RefCell<Vec<String>>,
    classify_calls: RefCell<usize>,
    /// How many `close_issue` calls the captain's write budget defers
    /// (#17578): each sends nothing — no close, no comment.
    defer_closes: RefCell<usize>,
    /// The issue author does not clear the promotion gate.
    untrusted_author: bool,
    /// Events the fake's own writes add to a seeded timeline.
    writes: RefCell<u32>,
    /// Comments on every issue that no trust rule attributes.
    outsider_comments: Vec<String>,
}

impl FakeForge {
    fn issue(&self, n: &str) -> FakeIssue {
        self.issues.borrow().get(n).cloned().unwrap_or_default()
    }
    fn labels(&self, n: &str) -> Vec<String> {
        self.issue(n).labels
    }
    fn state(&self, n: &str) -> String {
        self.issue(n).state
    }
    fn headings(&self, n: &str) -> Vec<String> {
        self.issue(n)
            .comments
            .iter()
            .filter_map(|c| c.lines().next().map(|l| l.trim().to_string()))
            .collect()
    }
    fn comment_count(&self, n: &str) -> usize {
        self.issue(n).comments.len()
    }
    /// How many of the issue's comments carry this AC-hold notice (its
    /// `pr=… sha=…` key, as [`dedupe_key`] reads it).
    fn hold_notices(&self, n: &str, key: &str) -> usize {
        let marker = format!("<!-- champion:ac-hold {key} -->");
        self.issue(n)
            .comments
            .iter()
            .filter(|c| c.contains(&marker))
            .count()
    }
    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
    fn timeline_at(&self, n: &str, at: &str) {
        self.timeline.borrow_mut().insert(
            n.to_string(),
            serde_json::json!([{
                "event": "labeled",
                "label": {"name": "loom:building"},
                "created_at": at,
                "actor": {"login": "someone"},
            }])
            .to_string(),
        );
    }
    /// Append `event` to a seeded timeline; an unseeded one stays unreadable.
    fn push_event(&self, n: &str, event: serde_json::Value) {
        if let Some(raw) = self.timeline.borrow_mut().get_mut(n) {
            let mut rows: Vec<serde_json::Value> = serde_json::from_str(raw).unwrap();
            rows.push(event);
            *raw = serde_json::Value::Array(rows).to_string();
        }
    }
    /// A label event the fake's own write leaves, a minute after the last.
    fn wrote_label(&self, n: &str, event: &str, label: &str) {
        let at = {
            let mut writes = self.writes.borrow_mut();
            *writes += 1;
            format!("2026-11-21T11:{:02}:00Z", *writes)
        };
        self.push_event(
            n,
            serde_json::json!({"event": event, "label": {"name": label}, "created_at": at}),
        );
    }
    fn reopened_at(&self, n: &str, at: &str) {
        self.timeline.borrow_mut().insert(
            n.to_string(),
            serde_json::json!([{
                "event": "reopened",
                "created_at": at,
            }])
            .to_string(),
        );
    }
}

// Free helpers so the Forge and bookkeeping::Host impls can share bodies
// without a same-named-method recursion.
fn fake_read_issue(f: &FakeForge, _repo: &str, issue: &str) -> String {
    f.issues
        .borrow()
        .get(issue)
        .map_or_else(|| "{}".to_string(), FakeIssue::json)
}
fn fake_issue_kind(f: &FakeForge, _repo: &str, issue: &str) -> String {
    let i = f.issue(issue);
    if i.is_pr {
        "pr".into()
    } else {
        i.state
    }
}
fn fake_helper(f: &FakeForge, func: &str, args: &[&str]) -> bool {
    f.calls
        .borrow_mut()
        .push(format!("{func} {}", args.join(" ")));
    if f.fail_helpers.contains(&func) {
        return false;
    }
    let mut issues = f.issues.borrow_mut();
    match func {
        "forge_gh_reopen_issue_rl_safe" => {
            if let Some(i) = issues.get_mut(args[1]) {
                i.state = "open".into();
            }
        }
        "forge_gh_swap_label_rl_safe" => {
            if let Some(i) = issues.get_mut(args[1]) {
                i.labels.retain(|l| l != args[2]);
                i.labels.push(args[3].to_string());
            }
        }
        "forge_gh_remove_label_rl_safe" => {
            if let Some(i) = issues.get_mut(args[1]) {
                i.labels.retain(|l| l != args[2]);
            }
            f.wrote_label(args[1], "unlabeled", args[2]);
        }
        "forge_gh_comment_rl_safe" => {
            if let Some(i) = issues.get_mut(args[1]) {
                i.comments.push(args[2].to_string());
            }
        }
        _ => {}
    }
    true
}
fn fake_close_issue(f: &FakeForge, _repo: &str, issue: &str, comment: &str) -> bookkeeping::Close {
    f.calls.borrow_mut().push(format!("close {issue}"));
    {
        let mut deferred = f.defer_closes.borrow_mut();
        if *deferred > 0 {
            *deferred -= 1;
            return bookkeeping::Close::Deferred;
        }
    }
    if let Some(i) = f.issues.borrow_mut().get_mut(issue) {
        i.state = "closed".into();
        i.comments.push(comment.to_string());
    }
    bookkeeping::Close::Closed
}

impl Forge for FakeForge {
    fn merged_pulls(&self) -> Option<Vec<MergedPull>> {
        Some(self.merged.clone())
    }
    fn nwo(&self) -> Option<String> {
        Some("o/r".into())
    }
    fn read_issue(&self, repo: &str, issue: &str) -> String {
        fake_read_issue(self, repo, issue)
    }
    fn commit_messages(&self, _repo: &str, _pr: &str) -> Option<String> {
        (self.commits != UNREADABLE_COMMITS).then(|| self.commits.clone())
    }
    fn issue_kind(&self, repo: &str, issue: &str) -> String {
        fake_issue_kind(self, repo, issue)
    }
    fn close_targets(&self, _repo: &str, _pr: &str) -> Option<String> {
        self.close_targets.borrow().clone()
    }
    fn issue_comments(&self, _repo: &str, issue: &str) -> Vec<String> {
        let mut all = self.issue(issue).comments;
        all.extend(self.outsider_comments.clone());
        all
    }
    fn label_events(&self, _repo: &str, issue: &str) -> Option<String> {
        self.timeline.borrow().get(issue).cloned()
    }
    fn merge_commit_message(&self, _repo: &str, _sha: &str) -> String {
        "Merge pull request #9 from feature/issue-42".into()
    }
    fn closed_by_merge_json(&self, _repo: &str, issue: u64, _pr: u64) -> String {
        self.cbm
            .get(&issue.to_string())
            .cloned()
            .unwrap_or_default()
    }
    fn trusted_evidence(&self, _repo: &str, number: u64, _with_body: bool) -> Vec<String> {
        self.issue(&number.to_string()).comments
    }
    fn author_trusted(&self, _repo: &str, _issue: &str) -> bool {
        !self.untrusted_author
    }
    fn classify_ac(&self, body: &str, evidence: &str, head: &str) -> Option<(i32, String)> {
        *self.classify_calls.borrow_mut() += 1;
        if let Some(root) = &self.classifier_root {
            return GhForge::new(Path::new("gh"), root).classify_ac(body, evidence, head);
        }
        if self.classify_none.iter().any(|h| h == head) {
            return None;
        }
        Some(
            self.classify
                .get(head)
                .cloned()
                .unwrap_or((10, String::new())),
        )
    }
    fn helper(&self, func: &str, args: &[&str]) -> bool {
        fake_helper(self, func, args)
    }
    fn close_issue(&self, repo: &str, issue: &str, comment: &str) -> bookkeeping::Close {
        fake_close_issue(self, repo, issue, comment)
    }
    fn add_label(&self, _repo: &str, issue: &str, label: &str) -> bool {
        self.calls
            .borrow_mut()
            .push(format!("add_label {issue} {label}"));
        if let Some(i) = self.issues.borrow_mut().get_mut(issue) {
            if !i.labels.iter().any(|l| l == label) {
                i.labels.push(label.to_string());
                self.wrote_label(issue, "labeled", label);
            }
        }
        true
    }
}

/// The retired shell side: the three `merge-pr.sh` passes with the shell's
/// own pre-merge facts, no observation, no dedupe — exactly what
/// `_post_merge_bookkeeping` did.
impl bookkeeping::Host for FakeForge {
    fn read_issue(&self, repo: &str, issue: &str) -> String {
        fake_read_issue(self, repo, issue)
    }
    fn commit_messages(&self, repo: &str, pr: &str) -> Option<String> {
        Forge::commit_messages(self, repo, pr)
    }
    fn issue_kind(&self, repo: &str, issue: &str) -> String {
        fake_issue_kind(self, repo, issue)
    }
    fn helper(&self, func: &str, args: &[&str]) -> bool {
        fake_helper(self, func, args)
    }
    fn close_issue(&self, repo: &str, issue: &str, comment: &str) -> bookkeeping::Close {
        fake_close_issue(self, repo, issue, comment)
    }
    fn label_events(&self, repo: &str, issue: &str) -> Option<String> {
        Forge::label_events(self, repo, issue)
    }
    fn timestamp(&self) -> String {
        "T".into()
    }
}

/// A `closed-by-merge` GraphQL answer for `issue`.
fn cbm(issue: u64, state: &str, closed_at: &str, closer: serde_json::Value) -> String {
    serde_json::json!({"data":{"repository":{
        "pullRequest":{"number":9,"mergedAt":MERGED_AT,"mergeCommit":{"oid":"m1"},
                       "commits":{"nodes":[{"commit":{"oid":"c1"}}]}},
        "issue":{"number":issue,"state":state,"closedAt":closed_at,
                 "timelineItems":{"nodes":[{"closer":closer}]}}
    }}})
    .to_string()
}

fn this_merge(issue: u64) -> String {
    cbm(
        issue,
        "closed",
        "2026-11-21T10:00:01Z",
        serde_json::json!({"__typename":"PullRequest","number":9}),
    )
}
fn closed_before_merge(issue: u64) -> String {
    cbm(
        issue,
        "closed",
        "2026-11-21T09:00:00Z",
        serde_json::json!({"__typename":"PullRequest","number":8}),
    )
}

fn merged_row() -> MergedPull {
    MergedPull {
        number: 9,
        head: "h1".into(),
        merge_commit: "m1".into(),
        merged_at: MERGED_AT.into(),
        branch: "feature/issue-42".into(),
        body: String::new(),
    }
}

fn run(f: &FakeForge, store: &RecordStore, gate: bool) -> Stats {
    // The default #14904 world: an empty workspace — no worktrees on disk,
    // so the cleanup pass completes having removed nothing, exactly as a
    // tick over a host that never held this merge's checkouts should.
    with_empty_world(|w| run_pass(f, w, store, gate, || false))
}

/// Run `body` with a default empty workspace world — the shape a tick over
/// a host that holds none of this merge's checkouts sees. A scoped helper
/// because [`CleanupWorld`] borrows its host and closures: it cannot be
/// returned, only framed where it is used.
fn with_empty_world<R>(body: impl FnOnce(&CleanupWorld<'_>) -> R) -> R {
    let host = FakeHost::default();
    let default_branch = || Some("main".to_string());
    let landed = |_branch: &str, _default: Option<&str>, _hint: &str| cleanup::Landed::default();
    let world = CleanupWorld {
        root: Path::new("/ws"),
        host: &host,
        preserve: false,
        default_branch: &default_branch,
        landed: &landed,
    };
    body(&world)
}

// ---------------------------------------------------------------------------
// pure helpers
// ---------------------------------------------------------------------------

#[test]
fn parse_merged_pulls_keeps_only_pinnable_merged_rows() {
    let raw = serde_json::json!([
        {"number": 9, "merged_at": MERGED_AT, "merge_commit_sha": "m1",
         "head": {"sha": "h1", "ref": "feature/issue-42"}, "body": "Part of #5"},
        {"number": 10, "merged_at": null, "merge_commit_sha": null,
         "head": {"sha": "h2", "ref": "x"}, "body": ""},
        {"number": 11, "merged_at": MERGED_AT, "merge_commit_sha": "",
         "head": {"sha": "h3", "ref": "x"}, "body": ""},
        {"number": 12, "merged_at": MERGED_AT, "merge_commit_sha": "m2",
         "head": {"sha": "", "ref": "x"}, "body": ""}
    ])
    .to_string();
    let rows = parse_merged_pulls(&raw);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].number, 9);
    assert_eq!(rows[0].head, "h1");
    assert_eq!(rows[0].merge_commit, "m1");
    assert_eq!(rows[0].branch, "feature/issue-42");
    assert_eq!(rows[0].body, "Part of #5");
}

#[test]
fn claim_predates_merge_answer_the_three_ways() {
    let events = |at: &str| {
        serde_json::json!([{"event": "labeled", "label": {"name": "loom:building"},
            "created_at": at, "actor": {"login": "a"}},
            {"event": "unlabeled", "label": {"name": "loom:building"}, "created_at": at}])
        .to_string()
    };
    assert_eq!(claim_predates_merge(&events(BEFORE_MERGE), MERGED_AT), Some(true));
    assert_eq!(claim_predates_merge(&events(AFTER_MERGE), MERGED_AT), Some(false));
    assert_eq!(claim_predates_merge("[]", MERGED_AT), None);
    assert_eq!(claim_predates_merge(&events(BEFORE_MERGE), "not a time"), None);
    let unlabeled_only = serde_json::json!([{"event": "unlabeled", "label": {"name": "x"},
        "created_at": BEFORE_MERGE}])
    .to_string();
    assert_eq!(claim_predates_merge(&unlabeled_only, MERGED_AT), None);
}

#[test]
fn reopened_after_merge_answers_the_four_ways() {
    let events = |at: &str| {
        serde_json::json!([{"event": "labeled", "label": {"name": "x"}, "created_at": at},
            {"event": "reopened", "created_at": at}])
        .to_string()
    };
    // Absent (a readable timeline with no reopen) and before: still close.
    assert_eq!(reopened_after_merge("[]", MERGED_AT), Some(false));
    assert_eq!(reopened_after_merge(&events(BEFORE_MERGE), MERGED_AT), Some(false));
    // After: a deliberate reopen the replay must not undo.
    assert_eq!(reopened_after_merge(&events(AFTER_MERGE), MERGED_AT), Some(true));
    // The newest reopen decides, whatever the page order.
    let both = serde_json::json!([
        {"event": "reopened", "created_at": AFTER_MERGE},
        {"event": "reopened", "created_at": BEFORE_MERGE}])
    .to_string();
    assert_eq!(reopened_after_merge(&both, MERGED_AT), Some(true));
    // Malformed: the unreadable read (an empty string), broken JSON, a
    // broken merged_at — each unknown, never a guess.
    assert_eq!(reopened_after_merge("", MERGED_AT), None);
    assert_eq!(reopened_after_merge("not json", MERGED_AT), None);
    assert_eq!(reopened_after_merge(&events(AFTER_MERGE), "not a time"), None);
}

#[test]
fn incomplete_records_expire_at_the_ttl_boundary() {
    let now = "2026-11-28T10:00:00Z";
    // Exactly the 7-day TTL old: the record gets its whole bound.
    assert!(!incomplete_record_expired("2026-11-21T10:00:00Z", now));
    // One second past it: expired.
    assert!(incomplete_record_expired("2026-11-21T09:59:59Z", now));
    // Younger: still retried.
    assert!(!incomplete_record_expired("2026-11-27T23:00:00Z", now));
    // A corrupt stamp cannot age out — reclaim it.
    assert!(incomplete_record_expired("not a time", now));
    // A clock that cannot be read keeps the record.
    assert!(!incomplete_record_expired("2026-11-21T10:00:00Z", "not a time"));
}

#[test]
fn comment_dedupe_matches_headings_and_markers() {
    let partial = "## Partial Increment Merged\n\nPR #9 merged with a non-closing reference";
    assert!(comment_already_posted(partial, &[partial.into()]));
    assert!(comment_already_posted(
        partial,
        &["prefix\n## Partial Increment Merged (remainder held)\n\nPR #9 merged".into()]
    ));
    // A different PR's notice on the same issue is not a duplicate.
    assert!(!comment_already_posted(
        partial,
        &["## Partial Increment Merged\n\nPR #10 merged".into()]
    ));
    let premature = "## Premature Auto-Close Reverted\n\nPR #9 referenced";
    assert!(comment_already_posted(
        premature,
        &["## Premature Auto-Close Reverted\n\nPR #9 referenced".into()]
    ));
    assert!(!comment_already_posted(premature, &["## Other\nPR #9".into()]));
    let hold = "<!-- champion:ac-hold pr=9 sha=h1 -->\nbody";
    assert!(comment_already_posted(hold, &[format!("x\n{hold}\ny")]));
    assert!(!comment_already_posted(
        hold,
        &["<!-- champion:ac-hold pr=9 sha=OTHER -->".into()]
    ));
    assert!(!comment_already_posted("plain comment", &[partial.into()]));
}

#[test]
fn ac_gate_is_on_unless_explicitly_false() {
    assert!(ac_gate_enabled_from(&serde_json::json!({})));
    assert!(!ac_gate_enabled_from(
        &serde_json::json!({"champion": {"outOfBandAcGate": false}})
    ));
    assert!(ac_gate_enabled_from(
        &serde_json::json!({"champion": {"outOfBandAcGate": true}})
    ));
    // The string "false" is not the boolean false (#12703).
    assert!(ac_gate_enabled_from(
        &serde_json::json!({"champion": {"outOfBandAcGate": "false"}})
    ));
}

#[test]
fn records_round_trip_and_corruption_reads_as_unobserved() {
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let mut rec = MergeRecord {
        repo: "o/r".into(),
        pr: 9,
        head: "h1".into(),
        merge_commit: "m1".into(),
        merged_at: MERGED_AT.into(),
        branch: "feature/issue-42".into(),
        body: "Part of #5".into(),
        observed_at: now_timestamp(),
        done: vec![PARTIAL_RESET.into()],
    };
    assert!(!rec.complete());
    store.store(&rec).unwrap();
    assert_eq!(store.load(9).as_ref(), Some(&rec));
    rec.mark(CLOSE_CHECK);
    rec.mark(BRANCH_CLOSE);
    rec.mark(STRIP);
    assert!(!rec.complete(), "the worktree-cleanup pass (#14904) is still owed");
    rec.mark(WORKTREE_CLEANUP);
    assert!(rec.complete());
    assert_eq!(
        rec.done,
        [
            "partial-reset",
            "close-check",
            "branch-close",
            "strip",
            "worktree-cleanup"
        ]
    );
    store.store(&rec).unwrap();
    assert!(store.load(9).unwrap().complete());

    std::fs::write(dir.path().join(".loom/state/merge-bookkeeping/pr-10.json"), "{").unwrap();
    assert!(store.load(10).is_none());
}

// ---------------------------------------------------------------------------
// the pass against the fake
// ---------------------------------------------------------------------------

#[test]
fn unreadable_close_targets_defer_the_whole_record() {
    let mut f = FakeForge::default();
    f.issues
        .borrow_mut()
        .insert("5".into(), FakeIssue::open(&["loom:building"]));
    f.merged = vec![merged_row()];
    // close_targets stays None: the read itself failed.
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let stats = run(&f, &store, false);
    assert_eq!(stats.merges_seen, 1);
    assert_eq!(stats.records_completed, 0);
    // The identity is pinned but no pass ran: a missing fact defers, it
    // never reads as "no targets".
    let rec = store.load(9).unwrap();
    assert!(rec.done.is_empty());
    assert_eq!(f.state("5"), "open");
    assert_eq!(f.labels("5"), ["loom:building"]);
    assert!(f.calls().is_empty());
}

#[test]
fn suppression_stops_between_merges() {
    let mut f = FakeForge::default();
    let mut row = merged_row();
    row.number = 9;
    let row2 = MergedPull {
        number: 10,
        body: row.body.clone(),
        ..row.clone()
    };
    f.merged = vec![row, row2];
    f.close_targets.borrow_mut().replace(String::new());
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let stats = with_empty_world(|w| run_pass(&f, w, &store, false, || true));
    assert_eq!(stats.merges_seen, 2);
    assert_eq!(stats.records_completed, 0);
    assert!(store.load(9).is_none());
    assert!(store.load(10).is_none());
}

fn partial_fixture() -> FakeForge {
    let mut f = FakeForge::default();
    f.branch = "feature/issue-42".into();
    f.body = "Slice one.\n\nPart of #5\n".into();
    f.merged = vec![MergedPull {
        body: f.body.clone(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace(String::new());
    f.issues
        .borrow_mut()
        .insert("5".into(), FakeIssue::open(&["loom:building"]));
    f.timeline_at("5", BEFORE_MERGE);
    f
}

#[test]
fn an_open_partial_increment_is_swapped_and_commented_once() {
    let f = partial_fixture();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert_eq!(f.state("5"), "open");
    assert_eq!(f.labels("5"), ["loom:issue"]);
    assert_eq!(f.comment_count("5"), 1);
    assert!(f.headings("5") == ["## Partial Increment Merged"]);
    let rec = store.load(9).unwrap();
    assert!(rec.complete());
    // The recorded identities (#14902): repository, PR, landed head, merge
    // commit — everything a retry refers to.
    assert_eq!(
        (rec.repo.as_str(), rec.pr, rec.head.as_str(), rec.merge_commit.as_str()),
        ("o/r", 9, "h1", "m1")
    );
    // Replay: the completed record is never revisited.
    let (comments, labels, state) = (f.comment_count("5"), f.labels("5"), f.state("5"));
    let calls = f.calls().len();
    run(&f, &store, false);
    assert_eq!(f.comment_count("5"), comments);
    assert_eq!(f.labels("5"), labels);
    assert_eq!(f.state("5"), state);
    assert!(f.calls().len() >= calls);
    assert!(!f.calls()[calls..].iter().any(|c| c.contains("5")));
}

#[test]
fn a_newer_builder_claim_survives_the_observed_pass() {
    let f = partial_fixture();
    f.timeline_at("5", AFTER_MERGE);
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert_eq!(f.state("5"), "open");
    assert_eq!(f.labels("5"), ["loom:building"]);
    assert_eq!(f.comment_count("5"), 0);
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn an_unreadable_claim_timeline_fails_closed_and_leaves_the_pass_open() {
    let f = partial_fixture();
    f.timeline.borrow_mut().remove("5");
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert_eq!(f.labels("5"), ["loom:building"]);
    assert_eq!(f.comment_count("5"), 0);
    // The pass is not marked done: a transient read failure retries rather
    // than losing the eligible swap. Make the timeline readable and the
    // next tick completes the record and the swap.
    let rec = store.load(9).unwrap();
    assert!(!rec.complete());
    f.timeline_at("5", BEFORE_MERGE);
    run(&f, &store, false);
    assert_eq!(f.labels("5"), ["loom:issue"]);
    assert_eq!(f.comment_count("5"), 1);
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn a_preventive_reopens_only_what_this_merge_closed() {
    // #6: closed by this merge (attribution YES) with a stray closing
    // reference — the #4569 shape, re-derived post-merge.
    let mut f = partial_fixture();
    f.issues.borrow_mut().insert(
        "6".into(),
        FakeIssue {
            body: String::new(),
            ..FakeIssue::closed(&["loom:building"])
        },
    );
    f.merged[0].body = "Part of #5\nPart of #6\n\n…accidentally said close #6…\n".into();
    f.cbm.insert("6".into(), this_merge(6));
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert_eq!(f.state("6"), "open");
    assert_eq!(f.labels("6"), ["loom:issue"]);
    let h = f.headings("6");
    assert!(h.contains(&"## Premature Auto-Close Reverted".to_string()));
    assert!(h.contains(&"## Partial Increment Merged".to_string()));

    // #7: closed BEFORE the merge by another PR — an unrelated historical
    // close survives the replay of the same merge.
    let mut f2 = partial_fixture();
    f2.issues
        .borrow_mut()
        .insert("7".into(), FakeIssue::closed(&["loom:building"]));
    f2.merged[0].body = "Part of #5\nPart of #7\n".into();
    f2.cbm.insert("7".into(), closed_before_merge(7));
    let dir2 = tempfile::tempdir().unwrap();
    run(&f2, &RecordStore::for_root(dir2.path()), false);
    assert_eq!(f2.state("7"), "closed");
    assert_eq!(f2.labels("7"), ["loom:building"]);
    assert_eq!(f2.comment_count("7"), 0);
}

#[test]
fn missing_attribution_skips_the_dependent_reopen() {
    let mut f = partial_fixture();
    f.issues
        .borrow_mut()
        .insert("6".into(), FakeIssue::closed(&["loom:building"]));
    f.merged[0].body = "Part of #5\nPart of #6\n\n…close #6…\n".into();
    // No `closed_by_merge` answer at all: the pre-merge facts cannot be
    // established, so the reopen does not happen.
    let dir = tempfile::tempdir().unwrap();
    run(&f, &RecordStore::for_root(dir.path()), false);
    assert_eq!(f.state("6"), "closed");
    assert_eq!(f.labels("6"), ["loom:building"]);
    assert_eq!(f.comment_count("6"), 0);
}

#[test]
fn a_held_remainder_swaps_to_the_operator_label() {
    let mut f = partial_fixture();
    let mut issue = FakeIssue::open(&["loom:building"]);
    issue.body = "<!-- loom:remainder-hold reason=\"scope\" -->".into();
    f.issues.borrow_mut().insert("10".into(), issue);
    f.timeline_at("10", BEFORE_MERGE);
    f.merged[0].body = "Part of #5\nPart of #10\n".into();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert_eq!(f.state("10"), "open");
    assert_eq!(f.labels("10"), ["loom:operator"]);
    assert!(f.headings("10") == ["## Partial Increment Merged (remainder held)"]);
}

// ---------------------------------------------------------------------------
// the close check (Champion Step 4)
// ---------------------------------------------------------------------------

#[allow(clippy::field_reassign_with_default)]
fn close_target_fixture() -> (FakeForge, tempfile::TempDir) {
    let mut f = FakeForge::default();
    f.merged = vec![MergedPull {
        body: "Closes #3\n".into(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace("3\n".to_string());
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::open(&["loom:building"]));
    // A readable timeline with no post-merge reopen: the close gate's
    // `Some(false)` shape (#15145).
    f.timeline_at("3", BEFORE_MERGE);
    let dir = tempfile::tempdir().unwrap();
    (f, dir)
}

#[test]
fn an_open_linked_issue_is_closed_by_the_observation() {
    let (f, dir) = close_target_fixture();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "closed");
    assert_eq!(f.comment_count("3"), 1);
    assert!(f.calls().iter().any(|c| c == "close 3"));
}

#[test]
fn a_target_reopened_after_the_merge_is_not_closed_again() {
    let (f, dir) = close_target_fixture();
    f.reopened_at("3", AFTER_MERGE);
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(!f.calls().iter().any(|c| c == "close 3"));
    // A verified reopen is a decision, not a failure (#15145): the pass
    // completed having deliberately closed nothing, so it does not loop.
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn a_target_reopened_only_before_the_merge_still_closes() {
    let (f, dir) = close_target_fixture();
    f.reopened_at("3", BEFORE_MERGE);
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "closed");
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn an_unreadable_reopen_timeline_leaves_the_close_check_unmarked() {
    let (f, dir) = close_target_fixture();
    f.timeline.borrow_mut().remove("3");
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(!f.calls().iter().any(|c| c == "close 3"));
    assert!(!store.load(9).unwrap().complete());
    // Readable again: a later tick closes it and completes the record.
    f.reopened_at("3", BEFORE_MERGE);
    run(&f, &store, true);
    assert_eq!(f.state("3"), "closed");
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn an_already_closed_linked_issue_is_confirmed_not_recommented() {
    let (f, dir) = close_target_fixture();
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&["loom:building"]));
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "closed");
    assert_eq!(f.comment_count("3"), 0);
    assert!(!f.calls().iter().any(|c| c == "close 3"));
    // The strip pass (which runs after the close check) took the stale claim.
    assert_eq!(f.labels("3"), [] as [String; 0]);
}

#[test]
fn an_unreadable_state_is_never_closed_and_leaves_the_pass_open() {
    let (f, dir) = close_target_fixture();
    f.issues.borrow_mut().remove("3");
    f.close_targets.borrow_mut().replace("3\n".to_string());
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert!(!f.calls().iter().any(|c| c == "close 3"));
    assert!(!store.load(9).unwrap().complete());
    // The issue appearing (a readable state) lets a later tick close it.
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::open(&[]));
    run(&f, &store, true);
    assert_eq!(f.state("3"), "closed");
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn unverified_out_of_band_ac_holds_the_issue_open() {
    let (mut f, dir) = close_target_fixture();
    f.classify
        .insert("h1".into(), (12, "next run\tConfirm on the next real run".into()));
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    // Held open, notice posted once, operator label applied.
    assert_eq!(f.state("3"), "open");
    assert_eq!(f.comment_count("3"), 1);
    assert!(f.issue("3").comments[0].starts_with("<!-- champion:ac-hold pr=9 sha=h1 -->"));
    assert!(f.labels("3").contains(&"loom:operator".to_string()));
    // A later pass that observes this merge again — another host's record
    // store, or a record dropped at the retry TTL — reaches the hold with the
    // notice already on the issue: it is not posted a second time, and the
    // issue is still held (#16871).
    let hold_posts = |f: &FakeForge| {
        f.calls()
            .iter()
            .filter(|c| c.contains("champion:ac-hold"))
            .count()
    };
    assert_eq!(hold_posts(&f), 1);
    store.remove(9).unwrap();
    run(&f, &store, true);
    assert_eq!(*f.classify_calls.borrow(), 2, "the second pass reached the gate again");
    assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 1);
    assert_eq!(f.comment_count("3"), 1);
    assert_eq!(hold_posts(&f), 1, "the second pass posted the notice again");
    assert_eq!(f.state("3"), "open");
    assert!(f.labels("3").contains(&"loom:operator".to_string()));
}

/// #16871: a notice for this PR and head already on the issue is recognized on
/// the real hold path. An earlier pass posted it but its reopen did not land,
/// so the issue is still closed: the hold reopens and labels it as on any
/// pass, and only the comment is skipped.
#[test]
fn an_ac_hold_notice_already_on_the_issue_is_not_posted_again() {
    let (mut f, dir) = close_target_fixture();
    f.classify.insert(
        "h1".into(),
        (12, "out-of-band\tOut-of-band: none; all criteria are CI-checkable.".into()),
    );
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&[]));
    f.issues.borrow_mut().get_mut("3").unwrap().comments.push(
        "<!-- champion:ac-hold pr=9 sha=h1 -->\n**Loom is holding this issue open.** (an earlier pass's \
         wording)"
            .into(),
    );
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(f.labels("3").contains(&"loom:operator".to_string()));
    assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 1);
    assert_eq!(f.comment_count("3"), 1);
    assert!(
        !f.calls().iter().any(|c| c.contains("champion:ac-hold")),
        "the notice was posted again: {:?}",
        f.calls()
    );
}

/// #16871: the dedupe is keyed on the notice's own `pr=`/`sha=` marker, so a
/// hold for another head of this PR, or posted by another PR, does not
/// suppress this one.
#[test]
fn an_ac_hold_for_a_different_head_gets_its_own_notice() {
    let (mut f, dir) = close_target_fixture();
    f.classify
        .insert("h1".into(), (12, "next run\tConfirm on the next real run".into()));
    {
        let mut issues = f.issues.borrow_mut();
        let issue = issues.get_mut("3").unwrap();
        issue.comments.push(
            "<!-- champion:ac-hold pr=9 sha=OLD -->\n**Loom is holding this issue open.**".into(),
        );
        issue.comments.push(
            "<!-- champion:ac-hold pr=8 sha=h0 -->\n**Loom is holding this issue open.**".into(),
        );
    }
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.comment_count("3"), 3);
    assert!(f.issue("3").comments[2].starts_with("<!-- champion:ac-hold pr=9 sha=h1 -->"));
    assert_eq!(f.state("3"), "open");
}

/// #13900, carried over from `test-classify-ac-verification.sh` Test 23 when
/// #14905 retired Champion's own `hold_issue_on_unverified_ac` block: the hold
/// notice shows the evidence-marker SHAPE with a `<head>` placeholder and names
/// the real head only in prose. A rendered `sha=<head literal>` marker would be
/// read by the classifier (issue comments are its evidence corpus) as proof the
/// out-of-band step ran, and the hold would satisfy itself.
#[test]
fn the_hold_notice_never_embeds_a_live_ac_verified_marker() {
    let (mut f, dir) = close_target_fixture();
    f.classify
        .insert("h1".into(), (12, "next run\tConfirm on the next real run".into()));
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    let notice = f.issue("3").comments[0].clone();
    // The marker shape is shown to the human ...
    assert!(notice.contains("<!-- loom:ac-verified sha=<head> -->"), "{notice}");
    // ... every occurrence of the marker prefix is the placeholder, never the head ...
    for part in notice.split("loom:ac-verified sha=").skip(1) {
        assert!(part.starts_with("<head>"), "live-looking marker in hold notice: {notice}");
    }
    // ... and the real head is still named, in prose.
    assert!(notice.contains("merged head `h1`"), "{notice}");
}

#[test]
fn a_marker_for_a_different_head_holds_like_a_missing_one() {
    let (mut f, dir) = close_target_fixture();
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&[]));
    f.classify.insert("h1".into(), (13, String::new()));
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(f.labels("3").contains(&"loom:operator".to_string()));
}

/// #17154: a classifier that could not run — the script missing or unable to
/// spawn (`None`), or exiting 1 — is a host fault, not evidence about the
/// issue. The old fail-closed hold reopened closed, merged issues and routed
/// them to the operator by the hundred. Now the issue is left exactly as
/// found, the fault is reported, and the close check stays unmarked so a
/// later tick retries.
#[test]
fn a_classifier_that_cannot_run_leaves_the_issue_as_found_and_retries() {
    for script_missing in [true, false] {
        let (mut f, dir) = close_target_fixture();
        f.issues
            .borrow_mut()
            .insert("3".into(), FakeIssue::closed(&[]));
        if script_missing {
            f.classify_none.push("h1".into());
        } else {
            f.classify.insert("h1".into(), (1, String::new()));
        }
        let store = RecordStore::for_root(dir.path());
        run(&f, &store, true);
        // Neither held nor touched: still closed, unlabeled, no notice, and
        // no reopen or label was even attempted.
        assert_eq!(f.state("3"), "closed");
        assert!(f.labels("3").is_empty());
        assert_eq!(f.comment_count("3"), 0);
        assert_eq!(*f.classify_calls.borrow(), 1, "script_missing={script_missing}");
        for call in f.calls() {
            assert!(
                !call.contains("reopen")
                    && !call.contains("add_label")
                    && !call.contains("ac-hold"),
                "script_missing={script_missing}: {call}"
            );
        }
        // The fault is reported, naming the issue and the PR, and nothing
        // reads as a hold.
        let mut out = Vec::new();
        let rec = rec_for(9, chrono::Duration::zero(), &[]);
        assert!(!close_check(&f, &store, &rec, "3\n", true, &mut out));
        assert!(
            out.iter().any(|(level, text)| level == "WARNING"
                && text.contains("classifier could not run")
                && text.contains("#3")
                && text.contains("#9")),
            "script_missing={script_missing}: {out:?}"
        );
        assert!(
            !out.iter().any(|(level, _)| level == "SUCCESS"),
            "script_missing={script_missing}: {out:?}"
        );
        assert!(!store.load(9).unwrap().complete());
        // The classifier working again lets the next tick finish the check —
        // here with no AC checklist, so the issue simply stays closed.
        f.classify_none.clear();
        f.classify.insert("h1".into(), (10, String::new()));
        run(&f, &store, true);
        assert_eq!(f.state("3"), "closed");
        assert!(f.labels("3").is_empty());
        assert_eq!(f.comment_count("3"), 0);
        assert!(store.load(9).unwrap().complete());
    }
}

/// #17154: a hold without its reason on the issue is a silent `loom:operator`
/// hold. When the notice cannot be posted the hold is skipped — no reopen, no
/// label — and the close check stays unmarked, so the next pass retries once
/// the comment can post.
#[test]
fn a_hold_notice_that_cannot_post_skips_the_hold_and_retries_later() {
    let (mut f, dir) = close_target_fixture();
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&[]));
    f.classify
        .insert("h1".into(), (12, "next run\tConfirm on the next real run".into()));
    f.fail_helpers.push("forge_gh_comment_rl_safe");
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    // Nothing held: still closed, unlabeled, no notice, and no reopen or
    // label was even attempted.
    assert_eq!(f.state("3"), "closed");
    assert!(f.labels("3").is_empty());
    assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 0);
    assert_eq!(f.comment_count("3"), 0);
    for call in f.calls() {
        assert!(!call.contains("reopen") && !call.contains("add_label"), "{call}");
    }
    assert!(!store.load(9).unwrap().complete());
    // The notice can post again: the next tick holds as on any pass.
    f.fail_helpers.clear();
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(f.labels("3").contains(&"loom:operator".to_string()));
    assert_eq!(f.hold_notices("3", "pr=9 sha=h1"), 1);
    assert!(f.issue("3").comments[0].starts_with("<!-- champion:ac-hold pr=9 sha=h1 -->"));
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn the_ac_gate_off_never_consults_the_classifier() {
    let (f, dir) = close_target_fixture();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert_eq!(*f.classify_calls.borrow(), 0);
    assert_eq!(f.state("3"), "closed");
}

#[test]
fn negated_only_references_reopen_what_this_merge_closed() {
    let (mut f, dir) = close_target_fixture();
    f.merged[0].body = "does not fix #3\n".into();
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&[]));
    f.cbm.insert("3".into(), this_merge(3));
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(f
        .issue("3")
        .comments
        .iter()
        .any(|c| c.contains("negated (#1057)")));

    // A historical close is left alone.
    let (mut f2, dir2) = close_target_fixture();
    f2.merged[0].body = "does not fix #3\n".into();
    f2.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::closed(&[]));
    f2.cbm.insert("3".into(), closed_before_merge(3));
    run(&f2, &RecordStore::for_root(dir2.path()), true);
    assert_eq!(f2.state("3"), "closed");
    assert_eq!(f2.comment_count("3"), 0);
}

#[test]
fn an_open_negated_only_issue_stays_open() {
    let (mut f, dir) = close_target_fixture();
    f.merged[0].body = "does not fix #3\n".into();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open");
    assert!(!f.calls().iter().any(|c| c == "close 3"));
}

// ---------------------------------------------------------------------------
// branch close + strip, and their ordering
// ---------------------------------------------------------------------------

#[test]
#[allow(clippy::field_reassign_with_default)]
fn the_branch_derived_issue_closes_before_the_strip_reads_it() {
    let mut f = FakeForge::default();
    f.merged = vec![MergedPull {
        body: String::new(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace(String::new());
    f.issues
        .borrow_mut()
        .insert("42".into(), FakeIssue::open(&["loom:building"]));
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::open(&["loom:building"]));
    f.merged[0].body = "Closes #3\n".into();
    f.close_targets.borrow_mut().replace("3\n".to_string());
    // Both closes pass their reopen gates (#15145): readable timelines,
    // no post-merge reopen.
    f.timeline_at("3", BEFORE_MERGE);
    f.timeline_at("42", BEFORE_MERGE);
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("42"), "closed");
    assert_eq!(f.labels("3"), [] as [String; 0]);
    // Ordering: the close check's close of #3 precedes the strip's label
    // removal on the same issue (partial-reset -> close check -> branch
    // close -> strip).
    let calls = f.calls();
    let close_at = calls.iter().position(|c| c == "close 3").unwrap();
    let strip_at = calls
        .iter()
        .position(|c| c.starts_with("forge_gh_remove_label_rl_safe") && c.contains(" 3 "))
        .unwrap();
    assert!(close_at < strip_at);
}

#[test]
fn a_partial_failure_resumes_from_the_last_completed_pass() {
    let f = partial_fixture();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    // Interrupt after the partial-reset landed but before the record
    // recorded it: the next observation replays the merge identity and
    // converges without a duplicate comment.
    // The partial-reset ran (as the shell would have run it), then the
    // process died after persisting the pass mark but nothing else.
    let shell_inputs = bookkeeping::Inputs {
        repo: "o/r".into(),
        pr_number: "9".into(),
        pr_branch: "feature/issue-42".into(),
        pr_body: f.merged[0].body.clone(),
        conflicted: String::new(),
        open_before_merge: "5".into(),
        merged_at: None,
    };
    match bookkeeping::run(
        bookkeeping::Pass::PartialReset,
        &shell_inputs,
        &bookkeeping::Facts::default(),
        &f,
    ) {
        bookkeeping::Outcome::Done(_) => {}
        bookkeeping::Outcome::Need(n) => panic!("unexpected need {n:?}"),
        bookkeeping::Outcome::Defer(_) => panic!("unexpected defer"),
    }
    let mut rec = MergeRecord {
        repo: "o/r".into(),
        pr: 9,
        head: "h1".into(),
        merge_commit: "m1".into(),
        merged_at: MERGED_AT.into(),
        branch: "feature/issue-42".into(),
        body: f.merged[0].body.clone(),
        observed_at: now_timestamp(),
        done: Vec::new(),
    };
    rec.mark(PARTIAL_RESET);
    store.store(&rec).unwrap();
    let stats = run(&f, &store, false);
    assert_eq!(stats.records_expired, 0);
    assert_eq!(f.comment_count("5"), 1);
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn a_deferred_record_retries_after_its_pr_leaves_the_discovery_window() {
    let mut f = partial_fixture();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    // Tick 1: close targets unreadable -> the record is pinned but deferred.
    *f.close_targets.borrow_mut() = None;
    run(&f, &store, false);
    assert!(!store.load(9).unwrap().complete());
    // PR 9 is evicted from the listing; targets become readable again.
    f.merged.clear();
    *f.close_targets.borrow_mut() = Some(String::new());
    let stats = run(&f, &store, false);
    assert_eq!(stats.merges_seen, 0);
    assert_eq!(stats.records_completed, 1);
    assert!(store.load(9).unwrap().complete());
}

#[test]
#[allow(clippy::field_reassign_with_default)]
fn the_branch_derived_close_respects_a_post_merge_reopen() {
    let mut f = FakeForge::default();
    f.merged = vec![MergedPull {
        body: String::new(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace(String::new());
    f.issues
        .borrow_mut()
        .insert("42".into(), FakeIssue::open(&["loom:building"]));
    f.reopened_at("42", AFTER_MERGE);
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("42"), "open");
    assert!(!f.calls().iter().any(|c| c == "close 42"));
    // The verified reopen completed the pass: no retry loop (#15145).
    assert!(store.load(9).unwrap().complete());
}

#[test]
#[allow(clippy::field_reassign_with_default)]
fn the_branch_derived_close_defers_on_an_unreadable_reopen_timeline() {
    let mut f = FakeForge::default();
    f.merged = vec![MergedPull {
        body: String::new(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace(String::new());
    f.issues
        .borrow_mut()
        .insert("42".into(), FakeIssue::open(&["loom:building"]));
    // No timeline for #42: the observation-driven branch close defers.
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("42"), "open");
    assert!(!f.calls().iter().any(|c| c == "close 42"));
    let rec = store.load(9).unwrap();
    assert!(!rec.complete());
    assert!(!rec.done.iter().any(|d| d == BRANCH_CLOSE));
    // Readable, with no post-merge reopen: a later tick closes it.
    f.reopened_at("42", BEFORE_MERGE);
    run(&f, &store, true);
    assert_eq!(f.state("42"), "closed");
    assert!(store.load(9).unwrap().complete());
}

/// #17578: a branch close the captain's write budget deferred sent nothing,
/// so the pass stays unmarked; the next tick closes the issue exactly once,
/// with one comment.
#[test]
#[allow(clippy::field_reassign_with_default)]
fn a_deferred_branch_close_is_retried_and_closes_once() {
    let mut f = FakeForge::default();
    f.merged = vec![MergedPull {
        body: String::new(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace(String::new());
    f.issues
        .borrow_mut()
        .insert("42".into(), FakeIssue::open(&["loom:building"]));
    f.timeline_at("42", BEFORE_MERGE);
    *f.defer_closes.borrow_mut() = 1;
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("42"), "open", "a deferred close sent nothing");
    assert_eq!(f.comment_count("42"), 0);
    let rec = store.load(9).unwrap();
    assert!(!rec.complete());
    assert!(
        !rec.done.iter().any(|d| d == BRANCH_CLOSE),
        "a deferral must not be recorded as done"
    );
    // Granted on the next tick: closed, once.
    run(&f, &store, true);
    assert_eq!(f.state("42"), "closed");
    assert_eq!(f.comment_count("42"), 1);
    assert!(store.load(9).unwrap().complete());
    // A further tick has nothing left to do: still one close, one comment.
    run(&f, &store, true);
    assert_eq!(f.calls().iter().filter(|c| *c == "close 42").count(), 2);
    assert_eq!(f.comment_count("42"), 1);
}

/// #17578: the same for the close check's linked-issue close (`Closes #N`).
#[test]
#[allow(clippy::field_reassign_with_default)]
fn a_deferred_linked_close_is_retried_and_closes_once() {
    let mut f = FakeForge::default();
    f.merged = vec![MergedPull {
        body: "Closes #3\n".into(),
        ..merged_row()
    }];
    f.close_targets.borrow_mut().replace("3\n".to_string());
    f.issues
        .borrow_mut()
        .insert("3".into(), FakeIssue::open(&["loom:building"]));
    f.timeline_at("3", BEFORE_MERGE);
    *f.defer_closes.borrow_mut() = 1;
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, true);
    assert_eq!(f.state("3"), "open", "a deferred close sent nothing");
    assert_eq!(f.comment_count("3"), 0);
    let rec = store.load(9).unwrap();
    assert!(!rec.done.iter().any(|d| d == CLOSE_CHECK));
    run(&f, &store, true);
    assert_eq!(f.state("3"), "closed");
    assert_eq!(f.comment_count("3"), 1);
    assert!(store.load(9).unwrap().complete());
}

/// A stored record for PR `pr` with the `done` passes marked, first observed
/// `age` before now: the reclamation sweep compares that stamp with the
/// clock, so it is derived here rather than passed in as text.
fn rec_for(pr: u64, age: chrono::Duration, done: &[&str]) -> MergeRecord {
    MergeRecord {
        repo: "o/r".into(),
        pr,
        head: "h1".into(),
        merge_commit: "m1".into(),
        merged_at: MERGED_AT.into(),
        branch: "feature/issue-42".into(),
        body: String::new(),
        observed_at: (chrono::Utc::now() - age).to_rfc3339(),
        done: done.iter().map(|s| (*s).to_string()).collect(),
    }
}

#[test]
fn an_expired_incomplete_record_is_dropped_and_young_or_complete_survive() {
    let f = FakeForge::default();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let week_ago = chrono::Duration::days(8);
    let fresh = chrono::Duration::zero();
    store.store(&rec_for(20, week_ago, &PASSES)).unwrap();
    store.store(&rec_for(21, week_ago, &[])).unwrap();
    store.store(&rec_for(22, fresh, &[])).unwrap();
    let stats = run(&f, &store, false);
    // Only the expired incomplete record is reclaimed (#15145): the
    // complete one keeps making its merge invisible, the young one is
    // still retried.
    assert_eq!(stats.records_expired, 1);
    assert!(store.load(20).unwrap().complete());
    assert!(store.load(21).is_none());
    assert!(!store.load(22).unwrap().complete());
}

#[test]
fn ghforge_resolve_pins_identity_and_refuses_without_one() {
    let gh = Path::new("/nonexistent/gh");
    let root = Path::new("/tmp");
    let f = GhForge::resolve(gh, root, |_, _| Some("o/r".into())).unwrap();
    assert_eq!(Forge::nwo(&f).as_deref(), Some("o/r"));
    assert!(GhForge::resolve(gh, root, |_, _| None).is_none());
    assert!(GhForge::resolve(gh, root, |_, _| Some("noslash".into())).is_none());
    // The unresolved constructor is the defect the review measured.
    assert_eq!(Forge::nwo(&GhForge::new(gh, root)), None);
}

#[test]
fn a_resolved_ghforge_reaches_the_discovery_listing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gh.log");
    let bin = dir.path().join("fake-gh.sh");
    std::fs::write(
        &bin,
        format!("#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\necho '[]'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let forge = GhForge::resolve(&bin, dir.path(), |_, _| Some("o/r".into())).unwrap();
    let stats = with_empty_world(|w| {
        run_pass(&forge, w, &RecordStore::for_root(dir.path()), false, || false)
    });
    assert_eq!(stats.merges_seen, 0);
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(calls.contains("pulls?state=closed"), "listing never issued: {calls:?}");
}

// ---------------------------------------------------------------------------
// the convergence fixture (AC: script merge vs direct forge merge)
// ---------------------------------------------------------------------------

/// The one scenario both entry points drive. Issues:
///
/// - `#3`  close target, closed at merge, still `loom:building` → stripped
/// - `#5`  open partial increment, `loom:building`, claim predates merge →
///   swapped to `loom:issue` + one partial comment
/// - `#6`  partial increment auto-closed by a stray `close #6` → the #4569
///   reopen, swap, then re-closed by the close check and stripped of
///   `loom:issue` (#11517)
/// - `#7`  partial increment closed BEFORE the merge by another PR →
///   untouched (unrelated historical close)
/// - `#8`  open partial increment re-claimed AFTER the merge → the daemon
///   gate keeps the newer claim (the one intended divergence: the shell's
///   synchronous pass had no gate)
/// - `#10` held-remainder partial increment → `loom:operator` (#9264)
/// - `#11` close target that lost its Builder label → nothing to do
/// - `#42` the `feature/issue-42` branch issue, open, undeclared →
///   branch-derived close (#12615)
#[allow(clippy::field_reassign_with_default)]
fn seeded_forge() -> FakeForge {
    let mut f = FakeForge::default();
    f.branch = "feature/issue-42".into();
    f.commits = "wip\n".into();
    f.merged = vec![MergedPull {
        number: 9,
        head: "h1".into(),
        merge_commit: "m1".into(),
        merged_at: MERGED_AT.into(),
        branch: "feature/issue-42".into(),
        body: "Implements a slice.\n\nPart of #5\nPart of #6\nPart of #7\nPart of #8\nPart of #10\n\nThe checklist said to close #6 in passing, which was not intended.\n\nCloses #3\n".into(),
    }];
    f.close_targets
        .borrow_mut()
        .replace("3\n6\n11\n".to_string());
    let mut issues = f.issues.borrow_mut();
    issues.insert("3".into(), FakeIssue::closed(&["loom:building"]));
    issues.insert("5".into(), FakeIssue::open(&["loom:building"]));
    issues.insert(
        "6".into(),
        FakeIssue {
            state: "closed".into(),
            labels: vec!["loom:building".into()],
            ..FakeIssue::default()
        },
    );
    issues.insert("7".into(), FakeIssue::closed(&["loom:building"]));
    issues.insert("8".into(), FakeIssue::open(&["loom:building"]));
    issues.insert(
        "10".into(),
        FakeIssue {
            state: "open".into(),
            labels: vec!["loom:building".into()],
            body: "<!-- loom:remainder-hold reason=\"operator scope\" -->".into(),
            ..FakeIssue::default()
        },
    );
    issues.insert("11".into(), FakeIssue::closed(&[]));
    issues.insert("42".into(), FakeIssue::open(&["loom:building"]));
    drop(issues);
    for n in ["3", "5", "6", "7", "10", "11", "42"] {
        f.timeline_at(n, BEFORE_MERGE);
    }
    // #8 was re-claimed after the merge.
    f.timeline_at("8", AFTER_MERGE);
    // The #4569 attribution for #6: this merge closed it.
    f.cbm.insert("6".into(), this_merge(6));
    // #7 was closed before the merge by another PR.
    f.cbm.insert("7".into(), closed_before_merge(7));
    f
}

/// Snapshot of everything the fixture compares: state, sorted labels, and
/// audit-comment headings (bodies carry timestamps, headings do not).
type Snapshot = (String, Vec<String>, Vec<String>);

fn snapshot(f: &FakeForge, n: &str) -> Snapshot {
    let i = f.issue(n);
    let mut labels = i.labels.clone();
    labels.sort();
    let mut headings = i
        .comments
        .iter()
        .filter_map(|c| c.lines().next().map(|l| l.trim().to_string()))
        .collect::<Vec<_>>();
    headings.sort();
    (i.state, labels, headings)
}

#[test]
fn script_merge_and_direct_forge_merge_converge_after_one_tick() {
    // -- the script merge: the retired shell passes, with the shell's own
    //    pre-merge facts, then one observation tick --
    let script = seeded_forge();
    let script_store = RecordStore::for_root(tempfile::tempdir().unwrap().path());
    let shell_inputs = |body: String| bookkeeping::Inputs {
        repo: "o/r".into(),
        pr_number: "9".into(),
        pr_branch: "feature/issue-42".into(),
        pr_body: body,
        conflicted: "6".into(),
        open_before_merge: "5 6 8 10".into(),
        merged_at: None,
    };
    let shell_facts = bookkeeping::Facts {
        close_targets: Some("3\n6\n11\n".into()),
        close_targets_unreadable: false,
    };
    for pass in [
        bookkeeping::Pass::PartialReset,
        bookkeeping::Pass::BranchClose,
        bookkeeping::Pass::Strip,
    ] {
        match bookkeeping::run(
            pass,
            &shell_inputs(script.merged[0].body.clone()),
            &shell_facts,
            &script,
        ) {
            bookkeeping::Outcome::Done(_) => {}
            bookkeeping::Outcome::Need(n) => panic!("unexpected need {n:?}"),
            bookkeeping::Outcome::Defer(_) => panic!("unexpected defer"),
        }
    }
    let script_stats = run(&script, &script_store, true);

    // -- the equivalent merge made directly on the forge: one tick only --
    let direct = seeded_forge();
    let direct_store = RecordStore::for_root(tempfile::tempdir().unwrap().path());
    let direct_stats = run(&direct, &direct_store, true);

    assert_eq!(script_stats, direct_stats);
    assert_eq!(script_stats.records_completed, 1);

    for n in ["3", "5", "6", "7", "10", "11", "42"] {
        assert_eq!(
            snapshot(&script, n),
            snapshot(&direct, n),
            "issue #{n} diverged between the script and direct merges"
        );
    }
    // The one intended divergence (#14902's newer-claim gate): the shell's
    // synchronous pass reset the post-merge claim; the observed pass keeps
    // the live claim it can only attribute to a newer Builder.
    assert_eq!(
        snapshot(&script, "8"),
        (
            "open".into(),
            vec!["loom:issue".to_string()],
            vec!["## Partial Increment Merged".to_string()]
        )
    );
    assert_eq!(
        snapshot(&direct, "8"),
        ("open".into(), vec!["loom:building".to_string()], Vec::<String>::new())
    );

    // End states, spelled out once so a failure reads:
    // - #3 stripped, - #5 swapped, - #6 reopened then re-closed and stripped
    // to nothing (#11517), - #7 untouched, - #10 held for the operator,
    // - #42 branch-closed.
    assert_eq!(
        snapshot(&direct, "3"),
        ("closed".into(), Vec::<String>::new(), Vec::<String>::new())
    );
    assert_eq!(
        snapshot(&direct, "5"),
        (
            "open".into(),
            vec!["loom:issue".to_string()],
            vec!["## Partial Increment Merged".to_string()]
        )
    );
    assert_eq!(snapshot(&direct, "6").0, "closed");
    assert_eq!(snapshot(&direct, "6").1, Vec::<String>::new());
    assert_eq!(
        snapshot(&direct, "6").2,
        vec![
            "## Partial Increment Merged".to_string(),
            "## Premature Auto-Close Reverted".to_string(),
            "Closed by PR #9 (merge observed by Loom post-merge bookkeeping, #14902).".to_string(),
        ]
    );
    assert_eq!(
        snapshot(&direct, "7"),
        ("closed".into(), vec!["loom:building".to_string()], Vec::<String>::new())
    );
    assert_eq!(
        snapshot(&direct, "10"),
        (
            "open".into(),
            vec!["loom:operator".to_string()],
            vec!["## Partial Increment Merged (remainder held)".to_string()]
        )
    );
    assert_eq!(
        snapshot(&direct, "11"),
        ("closed".into(), Vec::<String>::new(), Vec::<String>::new())
    );
    assert_eq!(snapshot(&direct, "42").0, "closed");
    assert_eq!(snapshot(&direct, "42").1, vec!["loom:building".to_string()]);
    assert_eq!(snapshot(&direct, "42").2.len(), 1);

    // Recorded identities, shown (#14902): both sides pinned the same
    // repository, PR, landed head and merge commit, and completed all four
    // passes over them.
    for store in [&script_store, &direct_store] {
        let rec = store.load(9).unwrap();
        assert_eq!(
            (
                rec.repo.as_str(),
                rec.pr,
                rec.head.as_str(),
                rec.merge_commit.as_str(),
                rec.branch.as_str()
            ),
            ("o/r", 9, "h1", "m1", "feature/issue-42")
        );
        assert_eq!(
            rec.done,
            [
                "partial-reset",
                "close-check",
                "branch-close",
                "strip",
                "worktree-cleanup"
            ]
        );
        assert!(rec.body.contains("Part of #5"));
    }

    // Re-observing the same merge converges: nothing moves, no new comments.
    let before: Vec<(&str, Snapshot)> = ["3", "5", "6", "7", "10", "11", "42"]
        .iter()
        .map(|n| (*n, snapshot(&direct, n)))
        .collect();
    run(&direct, &direct_store, true);
    for (n, was) in before {
        assert_eq!(snapshot(&direct, n), was, "replay moved issue #{n}");
    }
}

// ---------------------------------------------------------------------------
// #14904: the worktree-cleanup pass
// ---------------------------------------------------------------------------

const WS: &str = "/ws";
const ISSUE_WT: &str = "/ws/.loom/worktrees/issue-42";
const JUDGE_WT: &str = "/ws/.loom/worktrees/pr-9";

/// The cleanup orchestrator's host, faked: `dirs` IS the filesystem (a
/// successful teardown really removes the directory), `calls` the ordered
/// irreversible-effect log the parity fixture compares. Modelled on the
/// orchestrator's own `post_merge_cleanup/tests.rs` harness.
#[derive(Default)]
struct FakeHost {
    dirs: RefCell<HashSet<String>>,
    sentinels: HashSet<String>,
    porcelain: String,
    status: String,
    teardown_fails: bool,
    /// Each worktree's HEAD (#15959); absent = unreadable.
    heads: HashMap<String, String>,
    /// Each worktree's `.loom-managed` mtime (#15959); absent = unreadable.
    mtimes: HashMap<String, SystemTime>,
    calls: RefCell<Vec<String>>,
}

impl FakeHost {
    /// The eligible workspace: a clean managed `issue-<N>` worktree and a
    /// co-existing Judge `pr-<N>` review worktree (#6264), both on the
    /// merged branch, plus the primary checkout on `main`.
    fn healthy() -> Self {
        let mut h = FakeHost::default();
        for d in [ISSUE_WT, JUDGE_WT] {
            h.dirs.borrow_mut().insert(d.to_string());
            h.sentinels.insert(d.to_string());
            h.own_checkout(d);
        }
        h.porcelain = format!(
            "worktree {WS}\nHEAD aaa\nbranch refs/heads/main\n\n\
             worktree {ISSUE_WT}\nHEAD h1\nbranch refs/heads/feature/issue-42\n\n\
             worktree {JUDGE_WT}\nHEAD h1\nbranch refs/heads/feature/issue-42\n"
        );
        h
    }
    /// A worktree that is the merged PR's own: at `h1`, its sentinel dated
    /// the day before the merge.
    fn own_checkout(&mut self, d: &str) {
        self.heads.insert(d.to_string(), "h1".into());
        self.mtimes.insert(d.to_string(), at(BEFORE_MERGE));
    }
    /// The #15959 shape: `d` re-created after the merge as a fresh checkout
    /// of `origin/main` — clean, not at the merged head, sentinel newer than
    /// the merge.
    fn fresh_after_merge(&mut self, d: &str) {
        self.heads.insert(d.to_string(), "main-tip".into());
        self.mtimes.insert(d.to_string(), at(AFTER_MERGE));
    }
    fn gone(&self, d: &str) -> bool {
        !self.dirs.borrow().contains(d)
    }
    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
    fn called(&self, prefix: &str) -> bool {
        self.calls.borrow().iter().any(|c| c.starts_with(prefix))
    }
}

/// An RFC 3339 instant as the host reports file mtimes.
fn at(rfc3339: &str) -> SystemTime {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&chrono::Utc)
        .into()
}

impl cleanup::Host for FakeHost {
    fn is_dir(&self, p: &str) -> bool {
        self.dirs.borrow().contains(p)
    }
    fn worktree_list(&self, _: &str) -> String {
        self.porcelain.clone()
    }
    fn git_status(&self, _: &str) -> String {
        self.status.clone()
    }
    fn git_ignored(&self, _: &str) -> Option<String> {
        // Recorded so a test can pin the #13599 property: the ignored-data
        // guard only runs on the --worktree-path override path, which a
        // forge observation must never take.
        self.calls.borrow_mut().push("git-ignored".into());
        Some(String::new())
    }
    fn link_paths(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
    fn size_kib(&self, _: &str, _: &[String]) -> u64 {
        0
    }
    fn sentinel_present(&self, p: &str) -> bool {
        self.sentinels.contains(p)
    }
    fn worktree_head(&self, p: &str) -> Option<String> {
        self.heads.get(p).cloned()
    }
    fn sentinel_mtime(&self, p: &str) -> Option<SystemTime> {
        self.mtimes.get(p).copied()
    }
    fn canonical(&self, p: &str) -> Option<String> {
        Some(p.to_string())
    }
    fn cwd(&self) -> Option<String> {
        None
    }
    fn chdir(&self, _: &str) {}
    fn cleanup_targets(&self, _: &str, branch: &str, pr: &str) -> Option<(String, String, String)> {
        Some(match crate::merge_pr::cleanup_paths::issue_number_of(branch) {
            Some(n) => (
                format!("{WS}/.loom/worktrees/issue-{n}"),
                n.to_string(),
                format!("{WS}/.loom/worktrees/pr-{pr}"),
            ),
            None => (format!("{WS}/.loom/worktrees/pr-{pr}"), String::new(), String::new()),
        })
    }
    fn resolve_cargo_target(&self, w: &str) -> String {
        format!("{w}/target")
    }
    fn teardown(&self, _: &str, path: &str) -> String {
        self.calls.borrow_mut().push(format!("teardown {path}"));
        if self.teardown_fails {
            return "LOOM-WORKTREE-TEARDOWN FAILED\nWARNING\tstuck\n".into();
        }
        self.dirs.borrow_mut().remove(path);
        "LOOM-WORKTREE-TEARDOWN REMOVED\nSUCCESS\tRemoved worktree\n".into()
    }
    fn reclaim_cargo_target(&self, _: &str, w: &str, r: &str) -> Option<cleanup::Record> {
        self.calls.borrow_mut().push(format!("reclaim {w} {r}"));
        None
    }
    fn record_removal(&self, _: &str, w: &str, b: Option<&str>) {
        self.calls
            .borrow_mut()
            .push(format!("ledger {w} {}", b.unwrap_or("-")));
    }
    fn delete_branch(
        &self,
        _: &cleanup::Inputs,
        branch: &str,
        sha: &str,
        out: &mut Vec<cleanup::Record>,
    ) {
        self.calls
            .borrow_mut()
            .push(format!("delete-branch {branch} [{sha}]"));
        out.push(("INFO".into(), format!("branch-step {branch}")));
    }
}

/// The default-branch resolver's answer for the fake workspace.
fn ws_main() -> Option<String> {
    Some("main".to_string())
}

/// One of the two answers the #7812 ladder gives a pinned merged head: the
/// local tip is that head (`landed`), or the branch moved past it
/// (`not-landed` — the #7872 `merged-head-mismatch` rung: preserve).
fn ladder_saying(landed: bool) -> fn(&str, Option<&str>, &str) -> cleanup::Landed {
    fn tip_is_head(_: &str, _: Option<&str>, _: &str) -> cleanup::Landed {
        cleanup::Landed {
            landed: true,
            verdict: "landed".into(),
            evidence: "merged-head-match".into(),
        }
    }
    fn tip_moved(_: &str, _: Option<&str>, _: &str) -> cleanup::Landed {
        cleanup::Landed {
            landed: false,
            verdict: "not-landed".into(),
            evidence: "merged-head-mismatch".into(),
        }
    }
    if landed {
        tip_is_head
    } else {
        tip_moved
    }
}

fn world_for<'a>(
    host: &'a FakeHost,
    preserve: bool,
    landed: &'a dyn Fn(&str, Option<&str>, &str) -> cleanup::Landed,
) -> CleanupWorld<'a> {
    CleanupWorld {
        root: Path::new(WS),
        host,
        preserve,
        default_branch: &ws_main,
        landed,
    }
}

/// The eligible forge: PR #9 merged on `feature/issue-42`, issue #42 one of
/// its close targets and already closed — every cleanup gate opens.
fn eligible_forge() -> FakeForge {
    let f = FakeForge {
        merged: vec![merged_row()],
        ..FakeForge::default()
    };
    f.close_targets.borrow_mut().replace("42\n".into());
    f.issues
        .borrow_mut()
        .insert("42".into(), FakeIssue::closed(&[]));
    f
}

/// The partial-increment forge: `Part of #42` declared, so issue #42 stays
/// open by design and the branch-derived close must skip it.
fn partial_of_42_forge() -> FakeForge {
    let f = FakeForge {
        merged: vec![MergedPull {
            body: "Slice one.\n\nPart of #42\n".into(),
            ..merged_row()
        }],
        ..FakeForge::default()
    };
    f.close_targets.borrow_mut().replace(String::new());
    f.issues
        .borrow_mut()
        .insert("42".into(), FakeIssue::open(&["loom:building"]));
    f.timeline_at("42", BEFORE_MERGE);
    f
}

/// Drive the orchestrator the way `merge-pr.sh`'s fact loop does: the
/// shell's own inputs (no observation, the script's variables) and the
/// facts it fetched itself.
fn script_cleanup(host: &FakeHost, facts: &cleanup::Facts) {
    let inputs = cleanup::Inputs {
        repo_root: WS.into(),
        pr_number: "9".into(),
        pr_branch: "feature/issue-42".into(),
        pr_head_sha: "h1".into(),
        default_branch: Some("main".into()),
        cleanup_worktree: true,
        cleanup_primary: true,
        preserve_env: false,
        worktree_path_override: String::new(),
        remove_ignored: false,
        // merge-pr.sh passes the forge's merged_at when it has one (#15959).
        merged_at: Some(MERGED_AT.into()),
    };
    match cleanup::run(&inputs, facts, host) {
        cleanup::Outcome::Done { .. } => {}
        cleanup::Outcome::Need(n) => panic!("script side unexpectedly asked for {n:?}"),
    }
}

#[test]
fn script_and_observed_merges_leave_the_same_worktree_disposition() {
    // The script side: the same orchestrator with the facts merge-pr.sh
    // fetches (close targets from the forge, branch_has_landed with the
    // merged head as its hint).
    let script_host = FakeHost::healthy();
    script_cleanup(
        &script_host,
        &cleanup::Facts {
            close_targets: Some("42\n".into()),
            landed: Some(ladder_saying(true)("", None, "")),
            ..cleanup::Facts::default()
        },
    );

    // The equivalent merge made directly on the forge: one tick over an
    // identically seeded workspace.
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = FakeHost::healthy();
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    let stats = run_pass(&f, &world, &store, false, || false);
    assert_eq!(stats.records_completed, 1);

    // On-disk paths: both eligible worktrees are gone on both sides.
    for h in [&script_host, &host] {
        assert!(h.gone(ISSUE_WT), "the issue worktree survived");
        assert!(h.gone(JUDGE_WT), "the Judge review worktree survived");
    }
    // Local refs and target directories: the branch delete carried the
    // pinned head, the cargo target was reclaimed and both removals were
    // ledgered — the same effects, in the same order, on both sides.
    assert_eq!(host.calls(), script_host.calls());
    assert!(host.called("delete-branch feature/issue-42 [h1]"));
    assert!(host.called("reclaim /ws/.loom/worktrees/issue-42"));
    // An external merge conveys no user authorization to clean a
    // user-supplied path: the override arm (and its ignored-data guard)
    // is unreachable from an observation.
    assert!(!host.called("git-ignored"));

    let rec = store.load(9).unwrap();
    assert!(rec.complete());
    assert_eq!(rec.done.last().unwrap(), "worktree-cleanup");
}

#[test]
fn a_branch_discovered_worktree_gets_the_same_disposition() {
    // The convention path is absent; a managed worktree elsewhere tracks
    // the merged branch (#3334 discovery fallback).
    let mk = || {
        let mut h = FakeHost::default();
        h.dirs.borrow_mut().insert("/ws/hatch".into());
        h.sentinels.insert("/ws/hatch".into());
        h.own_checkout("/ws/hatch");
        h.porcelain = format!(
            "worktree {WS}\nHEAD aaa\nbranch refs/heads/main\n\n\
             worktree /ws/hatch\nHEAD h1\nbranch refs/heads/feature/issue-42\n"
        );
        h
    };
    let script_host = mk();
    script_cleanup(
        &script_host,
        &cleanup::Facts {
            close_targets: Some("42\n".into()),
            landed: Some(ladder_saying(true)("", None, "")),
            ..cleanup::Facts::default()
        },
    );
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = mk();
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);
    assert!(host.gone("/ws/hatch"));
    assert_eq!(host.calls(), script_host.calls());
}

#[test]
fn an_open_issue_and_a_branch_that_advanced_preserve_the_worktree() {
    let f = partial_of_42_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = FakeHost::healthy();
    // The ladder is asked once, with the record's pinned identity: the
    // branch, the workspace's default branch and the merged head as the
    // known-merged-head hint (the local branch tip check).
    let hints: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let landed = |branch: &str, default: Option<&str>, hint: &str| {
        hints
            .borrow_mut()
            .push(format!("{branch}|{}|{hint}", default.unwrap_or("-")));
        ladder_saying(false)(branch, default, hint)
    };
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);

    assert!(!host.called("teardown"), "an open issue's worktree was removed");
    assert!(!host.called("ledger"));
    // The branch delete was still attempted, against the pinned head.
    assert!(host.called("delete-branch feature/issue-42 [h1]"));
    assert_eq!(
        hints.into_inner(),
        ["feature/issue-42|main|h1".to_string()],
        "the landed fact did not carry the pinned head as its hint"
    );
    // The issue stayed open and the record still completed: preserving is
    // a disposition, not a failure.
    assert_eq!(f.state("42"), "open");
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn a_replayed_merge_does_not_remove_a_worktree_created_after_it() {
    // #15959, the reported shape. PR #9 was a `Part of #42` increment, so
    // #42 stays open and the #6694 landed override authorizes removal. Its
    // worktree was re-created AFTER the merge by the next increment's
    // Builder: a fresh checkout of `origin/main`, clean, whose HEAD contains
    // the merged head — which is exactly what the ladder answers "landed".
    let f = partial_of_42_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let mut host = FakeHost::healthy();
    host.fresh_after_merge(ISSUE_WT);
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);

    run_pass(&f, &world, &store, false, || false);

    assert!(!host.called(&format!("teardown {ISSUE_WT}")), "the fresh worktree was removed");
    assert!(!host.gone(ISSUE_WT));
    // The Judge review worktree at the merged head is the merged PR's own,
    // and goes as before: the pass really ran, and the gate is surgical.
    assert!(host.called(&format!("teardown {JUDGE_WT}")));
    assert!(host.gone(JUDGE_WT));
    // Preserving is a finished disposition, not a retry loop: the record
    // completes, so the replay that would have hit this worktree again next
    // tick stops here too.
    let rec = store.load(9).unwrap();
    assert_eq!(rec.done.last().unwrap(), WORKTREE_CLEANUP);
    assert!(rec.complete());
}

#[test]
fn the_script_side_and_the_observation_agree_on_a_worktree_created_after_the_merge() {
    // The same workspace through both callers: the shell with the forge's
    // merged_at, and the tick with the record's.
    let mk = || {
        let mut host = FakeHost::healthy();
        host.fresh_after_merge(ISSUE_WT);
        host
    };
    let script_host = mk();
    script_cleanup(
        &script_host,
        &cleanup::Facts {
            close_targets: Some("42\n".into()),
            landed: Some(ladder_saying(true)("", None, "")),
            ..cleanup::Facts::default()
        },
    );
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = mk();
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);

    for h in [&script_host, &host] {
        assert!(!h.gone(ISSUE_WT), "a fresh worktree was removed");
        assert!(h.gone(JUDGE_WT), "the merged PR's own review worktree survived");
    }
    assert_eq!(host.calls(), script_host.calls());
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn dirty_and_user_owned_worktrees_are_preserved() {
    for case in ["dirty", "unmanaged"] {
        let f = eligible_forge();
        let dir = tempfile::tempdir().unwrap();
        let store = RecordStore::for_root(dir.path());
        let mut host = FakeHost::healthy();
        if case == "dirty" {
            host.status = "?? uncommitted\n".into();
        } else {
            host.sentinels.clear();
        }
        let landed = ladder_saying(true);
        let world = world_for(&host, false, &landed);
        run_pass(&f, &world, &store, false, || false);
        assert!(!host.called("teardown"), "{case}: a worktree was removed");
        assert!(!host.called("ledger"), "{case}: a removal was ledgered");
        assert!(store.load(9).unwrap().complete(), "{case}: record incomplete");
    }
}

#[test]
fn the_workspace_preserve_setting_skips_cleanup_entirely() {
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = FakeHost::healthy();
    let landed = ladder_saying(true);
    let world = world_for(&host, true, &landed);
    run_pass(&f, &world, &store, false, || false);
    assert!(!host.called("teardown"));
    // Preserve leaves the local branch in place too, as the script's arm does.
    assert!(!host.called("delete-branch"));
    assert!(!host.gone(ISSUE_WT));
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn the_primary_checkout_is_never_removed() {
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let mut host = FakeHost::default();
    // The only worktree tracking the merged branch is the primary checkout
    // itself; the discovery fallback must note it, not remove it.
    host.dirs.borrow_mut().insert(WS.to_string());
    host.porcelain = format!("worktree {WS}\nHEAD h1\nbranch refs/heads/feature/issue-42\n");
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);
    assert!(!host.called("teardown"), "the primary checkout was removed");
    assert!(!host.gone(WS));
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn unreadable_close_targets_defer_the_cleanup_too() {
    let f = eligible_forge();
    *f.close_targets.borrow_mut() = None;
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = FakeHost::healthy();
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);
    // An indeterminate forge read deferred the whole record before any
    // pass — cleanup included: nothing removed, nothing deleted.
    assert!(host.calls().is_empty(), "host was touched: {:?}", host.calls());
    assert!(store.load(9).unwrap().done.is_empty());
}

#[test]
fn an_unreadable_issue_state_preserves_rather_than_guesses() {
    // Issue #42 is not a close target and absent from the forge: the state
    // read comes back empty, which the #4186 gate must read as Preserve —
    // never as "closed". The landed override could still authorize removal
    // on its own evidence; this fixture's branch has none (the ladder
    // answers not-landed), so the unreadable state is the deciding input.
    let f = eligible_forge();
    f.issues.borrow_mut().remove("42");
    f.close_targets.borrow_mut().replace(String::new());
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let host = FakeHost::healthy();
    let landed = ladder_saying(false);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);
    assert!(!host.called("teardown"));
    assert!(!host.gone(ISSUE_WT));
    // The cleanup pass itself completed (it answered, and preserved).
    let rec = store.load(9).unwrap();
    assert!(rec.done.iter().any(|d| d == "worktree-cleanup"));
    assert!(rec.complete());
}

#[test]
fn an_already_gone_target_and_replay_are_harmless() {
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    // The shell (or the periodic reaper) already cleaned this workspace:
    // nothing exists on disk for the tick to find.
    let host = FakeHost::healthy();
    script_cleanup(
        &host,
        &cleanup::Facts {
            close_targets: Some("42\n".into()),
            landed: Some(ladder_saying(true)("", None, "")),
            ..cleanup::Facts::default()
        },
    );
    assert!(host.gone(ISSUE_WT) && host.gone(JUDGE_WT));
    let after_script = host.calls();
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);
    // No second teardown, no second ledger line, no duplicate reclaim —
    // only the (already-removed) branch step may repeat.
    let after_tick = host.calls();
    assert!(
        !after_tick[after_script.len()..]
            .iter()
            .any(|c| c.starts_with("teardown")
                || c.starts_with("ledger")
                || c.starts_with("reclaim")),
        "replay re-did an effect: {after_tick:?}"
    );
    assert!(store.load(9).unwrap().complete());

    // Replay again: the completed record is never revisited at all.
    let before = host.calls().len();
    run_pass(&f, &world, &store, false, || false);
    assert_eq!(host.calls().len(), before);
}

#[test]
fn cleanup_failure_leaves_the_confirmed_merge_intact() {
    let f = eligible_forge();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let mut host = FakeHost::healthy();
    host.teardown_fails = true;
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    run_pass(&f, &world, &store, false, || false);
    // The removal failed loudly and nothing was ledgered for a tree still
    // on disk …
    assert!(host.called("teardown"));
    assert!(!host.called("ledger"));
    assert!(!host.gone(ISSUE_WT));
    // … and the confirmed merge is intact: the bookkeeping passes ran, the
    // issue keeps the state they converged to, and the record is complete
    // (a failed best-effort removal is recoverable by the reaper or
    // `loom-clean`, exactly as a failed shell cleanup was).
    assert_eq!(f.state("42"), "closed");
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn eligibility_is_decided_per_workspace() {
    // One forge, two workspaces (two hosts, two record stores) — the shape
    // of one merge observed on two hosts. Each runs its own tick.
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let store_a = RecordStore::for_root(dir_a.path());
    let store_b = RecordStore::for_root(dir_b.path());

    // Host A: eligible. Host B: eligible too — A's completed action must
    // not suppress B's own cleanup.
    let host_a = FakeHost::healthy();
    let host_b = FakeHost::healthy();
    let f = eligible_forge();
    let landed = ladder_saying(true);
    let world_a = world_for(&host_a, false, &landed);
    run_pass(&f, &world_a, &store_a, false, || false);
    let world_b = world_for(&host_b, false, &landed);
    run_pass(&f, &world_b, &store_b, false, || false);
    assert!(host_a.gone(ISSUE_WT) && host_a.gone(JUDGE_WT));
    assert!(host_b.gone(ISSUE_WT) && host_b.gone(JUDGE_WT));
    assert!(store_a.load(9).unwrap().complete());
    assert!(store_b.load(9).unwrap().complete());

    // Host C: dirty — its OWN eligibility decides, so it preserves while an
    // identically-seeded sibling workspace cleans.
    let dir_c = tempfile::tempdir().unwrap();
    let store_c = RecordStore::for_root(dir_c.path());
    let mut host_c = FakeHost::healthy();
    host_c.status = "?? wip\n".into();
    let world_c = world_for(&host_c, false, &landed);
    run_pass(&f, &world_c, &store_c, false, || false);
    assert!(!host_c.called("teardown"));
}

#[test]
fn records_completed_before_this_pass_get_their_cleanup() {
    // A record pinned by a daemon running before #14904: the four
    // bookkeeping passes are done, the PR has left the discovery window.
    // The deferred loop must still finish its worktree cleanup.
    let mut f = eligible_forge();
    f.merged.clear();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    let rec = MergeRecord {
        repo: "o/r".into(),
        pr: 9,
        head: "h1".into(),
        merge_commit: "m1".into(),
        merged_at: MERGED_AT.into(),
        branch: "feature/issue-42".into(),
        body: String::new(),
        observed_at: now_timestamp(),
        done: vec![
            PARTIAL_RESET.to_string(),
            CLOSE_CHECK.to_string(),
            BRANCH_CLOSE.to_string(),
            STRIP.to_string(),
        ],
    };
    assert!(!rec.complete());
    store.store(&rec).unwrap();

    let host = FakeHost::healthy();
    let landed = ladder_saying(true);
    let world = world_for(&host, false, &landed);
    let stats = run_pass(&f, &world, &store, false, || false);
    assert_eq!(stats.merges_seen, 0);
    assert_eq!(stats.records_expired, 0);
    assert_eq!(stats.records_completed, 1);
    assert!(host.gone(ISSUE_WT) && host.gone(JUDGE_WT));
    assert!(store.load(9).unwrap().complete());
}

#[test]
fn the_ladder_answer_maps_onto_the_cleanup_fact() {
    use crate::worktree_cli::branch_landed::{Answer, Evidence, ForgeStatus, Verdict};
    let mk = |verdict: Verdict, evidence: Evidence| Answer {
        verdict,
        evidence,
        pr_number: Some("9".into()),
        pr_head_sha: Some("h1".into()),
        forge_status: ForgeStatus::Hinted,
    };
    let fact = landed_from_answer(mk(Verdict::Landed, Evidence::MergedHeadMatch));
    assert!(fact.landed);
    assert_eq!(fact.verdict, "landed");
    assert_eq!(fact.evidence, "merged-head-match");
    // `not-landed` and the fail-closed `unknown` both count as not landed —
    // the shell's rc treated them the same way.
    assert!(!landed_from_answer(mk(Verdict::NotLanded, Evidence::MergedHeadMismatch)).landed);
    assert!(!landed_from_answer(mk(Verdict::Unknown, Evidence::Inconclusive)).landed);
}

/// `GhForge` runs its bookkeeping I/O on the shared `SystemHost` (#15641)
/// and keeps its own per-PR commit-message memo: one fetch per PR, however
/// many passes ask, every call from the workspace root.
#[test]
#[serial_test::serial]
fn ghforge_shares_the_bookkeeping_host_and_memos_commit_messages_per_pr() {
    use crate::gh_invocation::test_support::{calls, rows_after, stub};

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gh.log");
    let gh = stub(
        dir.path(),
        "gh-forge",
        r#"printf '%s\n' "$PWD $*" >> "@LOG@"
case "$1 $2" in
  "api repos/o/r/pulls/9/commits") echo '[{"commit":{"message":"a"}}]' ;;
  "api repos/o/r/pulls/10/commits") echo '[{"commit":{"message":"b"}}]' ;;
  "api repos/o/r/issues/5/timeline?per_page=100") echo '[{"event":"labeled"}]' ;;
esac"#
            .replace("@LOG@", &log.display().to_string())
            .as_str(),
    );
    let forge = GhForge::new(&gh, dir.path());
    let rows = rows_after(|| {
        assert_eq!(forge.commit_messages("o/r", "9").as_deref(), Some("a"));
        assert_eq!(forge.commit_messages("o/r", "9").as_deref(), Some("a"));
        assert_eq!(forge.commit_messages("o/r", "10").as_deref(), Some("b"));
        assert_eq!(
            forge.label_events("o/r", "5").as_deref().map(str::trim),
            Some(r#"[{"event":"labeled"}]"#)
        );
        assert_eq!(forge.read_issue("o/r", "5"), "");
        assert_eq!(forge.issue_kind("o/r", "5"), "");
        assert_eq!(
            forge.close_issue("o/r", "5", "closed by the merge"),
            bookkeeping::Close::Closed
        );
    });
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines.iter().filter(|l| l.contains("/commits")).count(),
        2,
        "one fetch per PR: {lines:?}"
    );
    let root = dir.path().canonicalize().unwrap();
    assert!(
        lines
            .iter()
            .all(|l| l.starts_with(&root.display().to_string())),
        "{lines:?}"
    );
    for (op, n) in [
        ("merged_obs.commits", 2),
        ("merged_obs.timeline", 1),
        ("merged_obs.issue_read", 1),
        ("merged_obs.issue_kind", 1),
        ("merged_obs.issue_close", 1),
    ] {
        assert_eq!(calls(&rows, op), n, "{op}: {rows:?}");
    }
    assert_eq!(calls(&rows, "post_merge.issue_close"), 0, "{rows:?}");
}

// --- `Refs #N` for the branch issue (#18055) --------------------------------

/// PR #9 from `feature/issue-42` merged with `body`; #42 and #7 are open and
/// `loom:building` on claims that predate the merge.
fn branch_42_forge(body: &str, targets: &str) -> FakeForge {
    let f = FakeForge {
        merged: vec![MergedPull {
            body: body.into(),
            ..merged_row()
        }],
        ..FakeForge::default()
    };
    f.close_targets.borrow_mut().replace(targets.into());
    for n in ["42", "7"] {
        f.issues
            .borrow_mut()
            .insert(n.into(), FakeIssue::open(&["loom:building"]));
        f.timeline_at(n, BEFORE_MERGE);
    }
    f
}

fn observe(f: &FakeForge) {
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(f, &store, false);
    assert!(store.load(9).unwrap().complete());
    // Replay changes nothing.
    let calls = f.calls().len();
    run(f, &store, false);
    assert_eq!(f.calls().len(), calls);
}

fn assert_partial_of_42(f: &FakeForge, label: &str, body: &str) {
    assert_eq!(f.state("42"), "open", "{body:?}");
    assert_eq!(f.labels("42"), [label], "{body:?}");
    assert_eq!(f.comment_count("42"), 1, "{body:?}: {:?}", f.headings("42"));
    assert!(f.headings("42")[0].starts_with("## Partial Increment Merged"), "{body:?}");
    assert!(!f.calls().iter().any(|c| c.starts_with("close")), "{body:?}");
}

#[test]
fn observed_refs_for_the_branch_issue_is_a_partial_increment() {
    for body in [
        "Part of #42",
        "Refs #42",
        "Refs #42 (does not close it: one check remains)",
        "#42 stays open: one acceptance criterion is not met\nRefs #42",
        "Partial: does not close the issue\nRefs #42",
        "Not `Closes`: one check is only partly met\nRefs #42",
    ] {
        let f = branch_42_forge(body, "");
        observe(&f);
        assert_partial_of_42(&f, "loom:issue", body);
        assert_eq!(f.labels("7"), ["loom:building"], "{body:?}");
    }
    for body in ["Part of #42", "Refs #42"] {
        let f = branch_42_forge(body, "");
        f.issues.borrow_mut().get_mut("42").unwrap().body =
            "<!-- loom:remainder-hold reason=\"x\" -->".into();
        observe(&f);
        assert_partial_of_42(&f, "loom:operator", body);
    }
}

#[test]
fn observed_refs_replay_preserves_a_newer_claim() {
    let f = branch_42_forge("Refs #42", "");
    f.timeline_at("42", AFTER_MERGE);
    observe(&f);
    assert_eq!(f.state("42"), "open");
    assert_eq!(f.labels("42"), ["loom:building"]);
    assert_eq!(f.comment_count("42"), 0);
}

#[test]
fn observed_branch_issue_without_a_refs_line_is_still_closed_once() {
    for body in [
        "Summary.",
        "Refs #420",
        "Refs #7",
        "```\nRefs #42\n```",
        "#42 stays open: one acceptance criterion is not met",
        "Partial: does not close the issue",
        "Not `Closes`: one check is only partly met",
    ] {
        let f = branch_42_forge(body, "");
        observe(&f);
        assert_eq!(f.state("42"), "closed", "{body:?}");
        assert_eq!(f.calls().iter().filter(|c| *c == "close 42").count(), 1, "{body:?}");
        assert_eq!(f.labels("7"), ["loom:building"], "{body:?}");
        assert_eq!(f.comment_count("7"), 0, "{body:?}");
    }
}

#[test]
fn observed_real_close_beats_the_refs_line() {
    // The forge closed #42 for this merge: no reopen, no ready swap.
    for body in ["Closes #42", "Closes #42\nRefs #42", "Refs #42"] {
        let mut f = branch_42_forge(body, "42\n");
        f.issues
            .borrow_mut()
            .insert("42".into(), FakeIssue::closed(&["loom:building"]));
        f.cbm.insert("42".into(), this_merge(42));
        observe(&f);
        assert_eq!(f.state("42"), "closed", "{body:?}");
        assert!(!f.labels("42").iter().any(|l| l == "loom:issue"), "{body:?}");
        assert!(f.headings("42").is_empty(), "{body:?}: {:?}", f.headings("42"));
    }
    // A closing commit, the issue not yet closed: no ready swap either.
    let mut f = branch_42_forge("Refs #42", "");
    f.commits = "Closes #42".into();
    observe(&f);
    assert_eq!(f.labels("42"), ["loom:building"]);
    assert_eq!(f.comment_count("42"), 0);
    // Reopened after the merge: the deliberate reopen survives (#15145).
    let f = branch_42_forge("Refs #42\nCloses #42", "42\n");
    f.reopened_at("42", AFTER_MERGE);
    observe(&f);
    assert_eq!(f.state("42"), "open");
    assert!(!f.calls().iter().any(|c| c.starts_with("close")));
}

/// A `FakeForge::commits` value standing for a failed commits read.
const UNREADABLE_COMMITS: &str = "<unreadable>";

#[test]
fn observed_unreadable_commits_keep_the_refs_claim_and_retry() {
    let mut f = branch_42_forge("Refs #42", "");
    f.commits = UNREADABLE_COMMITS.into();
    let dir = tempfile::tempdir().unwrap();
    let store = RecordStore::for_root(dir.path());
    run(&f, &store, false);
    assert!(!store.load(9).unwrap().complete());
    assert_eq!(f.state("42"), "open");
    assert_eq!(f.labels("42"), ["loom:building"]);
    assert_eq!(f.comment_count("42"), 0);
    // The read comes back: the next tick finishes the reset.
    f.commits = String::new();
    run(&f, &store, false);
    assert!(store.load(9).unwrap().complete());
    assert_partial_of_42(&f, "loom:issue", "Refs #42");
}

#[test]
fn observed_close_targets_keep_only_this_repository() {
    let json = br#"{"closingIssuesReferences":[
        {"number":42,"url":"https://github.com/owner/elsewhere/issues/42"},
        {"number":7,"url":"https://github.com/O/R/issues/7"},
        {"number":7,"url":"https://github.com/o/r/issues/7"}]}"#;
    assert_eq!(local_close_targets("o/r", json).as_deref(), Some("7"));
    assert_eq!(
        local_close_targets("o/r", br#"{"closingIssuesReferences":[]}"#).as_deref(),
        Some("")
    );
    assert_eq!(local_close_targets("o/r", b"nope"), None);
    // A foreign close of #42 leaves the local `Refs #42` a partial increment.
    let f = branch_42_forge("Refs #42\nCloses owner/elsewhere#42", "");
    observe(&f);
    assert_partial_of_42(&f, "loom:issue", "foreign close");
}
