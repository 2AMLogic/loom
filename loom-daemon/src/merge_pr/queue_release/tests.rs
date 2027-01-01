//! The queue release through `merge_precondition::run`, against a fake host
//! whose writes land in one ordered log.
#![allow(clippy::unwrap_used)]

use std::cell::{Cell, RefCell};

use chrono::{TimeZone, Utc};
use serde_json::json;

use super::*;
use crate::merge_pr::checks_failure::required::Inputs as GateInputs;
use crate::merge_pr::checks_failure::required::Status;
use crate::merge_pr::merge_precondition::{self, Inputs, Outcome, Record};
use crate::merge_pr::stale_checks::CheckRun;

const HEAD: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
const BASE: &str = "cccc3333dddd4444eeee5555ffff6666aaaa1111";
const MOVED: &str = "bbbb2222cccc3333dddd4444eeee5555ffff6666";
const BODY: &str = "**Champion hold released by operator** @alice";
const AUTHZ: &str = REQUIRED_CHECK_CONTEXT;
const LABEL: &str = "LABEL loom:blocked";

struct FakeHost {
    gate: Result<GateInputs, String>,
    mode: Result<MergeMode, String>,
    queue: Result<Vec<(String, Source)>, String>,
    labels: Vec<&'static str>,
    body: &'static str,
    blocker_open: bool,
    /// The head each successive PR read answers; the last one repeats. An
    /// empty head is an unreadable read.
    heads: Vec<&'static str>,
    /// The base on the final PR read, which can change independently of the head.
    live_base: serde_json::Value,
    reads: Cell<usize>,
    queue_reads: Cell<usize>,
    comment_ok: bool,
    label_ok: bool,
    /// What a second actor changes while the audit POST is in flight.
    during_post: Option<(&'static str, serde_json::Value)>,
    writes: RefCell<Vec<String>>,
}

impl FakeHost {
    /// A proven queue whose gate waits for the unreported authorization only.
    fn new() -> Self {
        Self {
            gate: Ok(gate(&[AUTHZ, "ci"], &[("ci", Some("success"))], &[])),
            mode: Ok(MergeMode::Queue),
            queue: Ok(sources(&[AUTHZ, "ci"])),
            labels: vec!["loom:pr", "loom:blocked"],
            body: "Closes #1",
            blocker_open: true,
            heads: vec![HEAD],
            live_base: json!({"ref": "main", "sha": BASE}),
            reads: Cell::new(0),
            queue_reads: Cell::new(0),
            comment_ok: true,
            label_ok: true,
            during_post: None,
            writes: RefCell::new(Vec::new()),
        }
    }
}

fn sources(names: &[&str]) -> Vec<(String, Source)> {
    names
        .iter()
        .map(|name| (name.to_string(), Source::Any))
        .collect()
}

/// `runs` settle with the given conclusion, or are still running.
fn gate(required: &[&str], runs: &[(&str, Option<&str>)], statuses: &[(&str, &str)]) -> GateInputs {
    (
        required.iter().map(ToString::to_string).collect(),
        runs.iter()
            .map(|(name, conclusion)| CheckRun {
                app_id: None,
                name: (*name).to_string(),
                status: if conclusion.is_some() {
                    "completed".into()
                } else {
                    "in_progress".into()
                },
                conclusion: conclusion.map(Into::into),
                settled: conclusion.is_some(),
                started_at: Utc.with_ymd_and_hms(2026, 12, 31, 0, 0, 0).single(),
                completed_at: None,
            })
            .collect(),
        statuses
            .iter()
            .map(|(context, state)| Status {
                context: (*context).to_string(),
                state: (*state).to_string(),
                created_at: None,
            })
            .collect(),
    )
}

impl Host for FakeHost {
    fn get_pr_nocache(&self, _repo: &str, _pr: &str) -> String {
        let n = self.reads.get();
        self.reads.set(n + 1);
        let head = self.heads[n.min(self.heads.len() - 1)];
        if head.is_empty() {
            "{}".to_string()
        } else {
            let mut pr = json!({
                "number": 42,
                "body": self.body,
                "labels": self.labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
                "head": {"sha": head},
                "base": self.live_base,
            });
            if let Some((field, value)) = &self.during_post {
                if !self.writes.borrow().is_empty() {
                    pr[*field] = value.clone();
                }
            }
            pr.to_string()
        }
    }
    fn required_checks(&self, _: &str, _: &str, _: &str) -> Result<GateInputs, String> {
        self.gate.clone()
    }
    fn note(&self, _: &str) {}
    fn post_bypass_comment(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        self.writes.borrow_mut().push("BYPASS".into());
        Ok(())
    }
    fn post_hold_release_comment(&self, _: &str, _: &str, body: &str) -> bool {
        self.writes.borrow_mut().push(format!("COMMENT {body}"));
        self.comment_ok
    }
    fn remove_label(&self, _: &str, _: &str, label: &str) -> bool {
        self.writes.borrow_mut().push(format!("LABEL {label}"));
        self.label_ok
    }
    fn merge_mode(&self) -> Result<MergeMode, String> {
        self.mode.clone()
    }
    fn queue_required_checks(&self, _: &str, _: &str) -> Result<QueueChecks, String> {
        self.queue_reads.set(self.queue_reads.get() + 1);
        self.queue.clone().map(|rules| QueueChecks {
            rules,
            classic: Vec::new(),
        })
    }
    fn blocked_release_at(
        &self,
        _: &str,
        _: u64,
        _: usize,
    ) -> Option<chrono::DateTime<chrono::Utc>> {
        None
    }

    fn blocker_open(&self, _: &str, _: &crate::park_record::BlockerRef) -> bool {
        self.blocker_open
    }
    fn repin(&self, _: &str, _: &str) {
        self.writes.borrow_mut().push("REPIN".into());
    }
    fn local_branch_exists(&self, _: &str) -> bool {
        false
    }
}

fn inputs() -> Inputs {
    Inputs {
        repo: "owner/repo".into(),
        pr: "42".into(),
        head_sha: HEAD.into(),
        expected_head_sha: String::new(),
        base_ref: "main".into(),
        base_sha: BASE.into(),
        forge_type: "github".into(),
        dry_run: false,
        allow_red_required: Vec::new(),
        allow_missing_required: Vec::new(),
        release_hold: true,
        hold_release: Some(("alice".into(), BODY.into())),
        branch: "feature/issue-42".into(),
        pin_written: false,
        merge_method: "squash".into(),
        cleanup_worktree: true,
    }
}

fn drive(inputs: &Inputs, host: &FakeHost) -> (Outcome, Vec<Record>) {
    let mut records = Vec::new();
    let outcome = merge_precondition::run(inputs, host, |r| {
        records.push(r);
        Ok(())
    })
    .unwrap();
    (outcome, records)
}

fn said(records: &[Record]) -> String {
    records
        .iter()
        .filter_map(|r| match r {
            Record::StderrWarning(t) | Record::Success(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn comment() -> String {
    format!("COMMENT {BODY}")
}

#[test]
fn the_release_is_recorded_audit_first_and_the_merge_left_to_champion() {
    let host = FakeHost::new();
    let (outcome, records) = drive(&inputs(), &host);
    assert_eq!(outcome, Outcome::Hold);
    assert_eq!(outcome.exit_code(), 5);
    assert_eq!(*host.writes.borrow(), [comment(), LABEL.to_string()]);
    assert_eq!(
        records,
        [
            Record::HoldRelease,
            Record::Success("Released Champion hold on PR #42 as @alice".into()),
            Record::StderrWarning(recorded_message("42")),
        ]
    );
    let text = said(&records);
    assert!(text.contains("Champion hands PR #42 to the merge queue"), "{text}");
    assert!(!records.iter().any(|r| matches!(r, Record::Precondition(_))));
}

#[test]
fn a_gate_that_is_not_the_queue_shape_keeps_the_ordinary_hold() {
    let reported = |statuses: &[(&str, &str)], runs: &[(&str, Option<&str>)]| {
        let mut host = FakeHost::new();
        host.gate = Ok(gate(&[AUTHZ], runs, statuses));
        host
    };
    let mut direct = FakeHost::new();
    direct.mode = Ok(MergeMode::Direct);
    let mut other_only = FakeHost::new();
    other_only.gate = Ok(gate(&["ci"], &[], &[]));
    for (name, host) in [
        ("direct mode", direct),
        ("another context alone is missing", other_only),
        ("authorization status pending", reported(&[(AUTHZ, "pending")], &[])),
        ("authorization check running", reported(&[], &[(AUTHZ, None)])),
    ] {
        let (outcome, records) = drive(&inputs(), &host);
        assert_eq!(outcome, Outcome::Hold, "{name}");
        assert!(host.writes.borrow().is_empty(), "{name}");
        assert_eq!(host.queue_reads.get(), 0, "{name}");
        assert!(!records.iter().any(Record::is_write_claim), "{name}");
    }
}

#[test]
fn a_red_or_unreadable_gate_refuses_without_writing() {
    let mut red = FakeHost::new();
    red.gate = Ok(gate(&[AUTHZ, "ci"], &[("ci", Some("failure"))], &[]));
    let mut red_authz = FakeHost::new();
    red_authz.gate = Ok(gate(&[AUTHZ], &[], &[(AUTHZ, "failure")]));
    let mut unreadable = FakeHost::new();
    unreadable.gate = Err("HTTP 502".into());
    for (name, host) in [
        ("red", red),
        ("red authorization", red_authz),
        ("unreadable", unreadable),
    ] {
        let (outcome, _) = drive(&inputs(), &host);
        assert_eq!(outcome.exit_code(), 1, "{name}");
        assert!(host.writes.borrow().is_empty(), "{name}");
    }
}

#[test]
fn a_queue_repository_without_positive_evidence_keeps_the_hold() {
    let case = |edit: &dyn Fn(&mut FakeHost)| {
        let mut host = FakeHost::new();
        edit(&mut host);
        host
    };
    for (why, host) in [
        (
            "not green on head",
            case(&|h| h.gate = Ok(gate(&[AUTHZ, "ci"], &[("ci", None)], &[]))),
        ),
        (
            "`lint` (not reported)",
            case(&|h| h.gate = Ok(gate(&[AUTHZ, "lint"], &[], &[]))),
        ),
        ("bad mode", case(&|h| h.mode = Err("bad mode".into()))),
        ("no merge queue could be proven", case(&|h| h.queue = Err("HTTP 403".into()))),
        ("do not require", case(&|h| h.queue = Ok(sources(&["ci"])))),
        ("labels", case(&|h| h.labels.push("loom:frozen"))),
        ("labels", case(&|h| h.labels = vec!["loom:blocked"])),
        ("base changed", case(&|h| h.live_base["ref"] = json!("release"))),
        ("base changed", case(&|h| h.live_base["sha"] = json!(MOVED))),
        ("could not be re-read", case(&|h| h.live_base = json!({"sha": BASE}))),
        ("could not be re-read", case(&|h| h.live_base = json!({"ref": "main"}))),
        ("head moved", case(&|h| h.heads = vec![MOVED])),
        ("head moved", case(&|h| h.heads = vec![HEAD, MOVED])),
        ("could not be re-read", case(&|h| h.heads = vec![HEAD, ""])),
    ] {
        let (outcome, records) = drive(&inputs(), &host);
        let text = said(&records);
        assert_eq!(outcome.exit_code(), 5, "{why}");
        assert!(host.writes.borrow().is_empty(), "{why}");
        assert!(text.contains("did NOT record a release"), "{why}: {text}");
        assert!(text.contains(why), "{why}: {text}");
        assert!(!records.iter().any(Record::is_write_claim), "{why}");
    }
}

#[test]
fn a_dependency_only_stops_the_release_while_it_is_open() {
    let mut host = FakeHost::new();
    host.body = r#"<!-- loom:park Blocked by: (unstated) by=champion reason="champion critical-file hold" -->
<!-- loom:park Blocked by: #9 by=guide -->"#;
    let (outcome, records) = drive(&inputs(), &host);
    assert_eq!(outcome, Outcome::Hold);
    assert!(said(&records).contains("independent park"));
    assert!(host.writes.borrow().is_empty());
    host.blocker_open = false;
    drive(&inputs(), &host);
    assert_eq!(*host.writes.borrow(), [comment(), LABEL.to_string()]);
}

#[test]
fn a_closed_dependency_cannot_authorize_a_different_or_unreadable_head() {
    for last in [MOVED, ""] {
        let mut host = FakeHost::new();
        host.body = "<!-- loom:park Blocked by: #9 by=guide -->";
        host.blocker_open = false;
        host.heads = vec![HEAD, HEAD, last];
        let (outcome, records) = drive(&inputs(), &host);
        assert_eq!(outcome, Outcome::Hold);
        assert!(said(&records).contains("during park checks"));
        assert!(host.writes.borrow().is_empty());
    }
}

#[test]
fn the_newest_reason_only_park_is_decided_by_champions_ordering() {
    let mut host = FakeHost::new();
    host.body = r#"<!-- loom:park Blocked by: (unstated) by=human at=2026-12-03T00:00:00Z reason="wait" -->
<!-- loom:park Blocked by: (unstated) by=champion at=2026-12-02T00:00:00Z reason="champion critical-file hold" -->"#;
    drive(&inputs(), &host);
    assert!(host.writes.borrow().is_empty());
    host.body = r#"<!-- loom:park Blocked by: (unstated) by=champion at=2026-12-02T00:00:00Z reason="champion critical-file hold" -->
<!-- loom:park Blocked by: (unstated) by=human at=2026-12-01T00:00:00Z reason="old park" -->"#;
    drive(&inputs(), &host);
    assert_eq!(*host.writes.borrow(), [comment(), LABEL.to_string()]);
}

#[test]
fn later_queue_rules_must_also_be_satisfied_on_the_checked_head() {
    let mut host = FakeHost::new();
    host.queue = Ok(sources(&[AUTHZ, "ci", "lint"]));
    for runs in [
        vec![("ci", Some("success"))],
        vec![("ci", Some("success")), ("lint", None)],
        vec![("ci", Some("success")), ("lint", Some("failure"))],
    ] {
        // The first rules read only required ci and authorization.
        host.gate = Ok(gate(&[AUTHZ, "ci"], &runs, &[]));
        let (outcome, records) = drive(&inputs(), &host);
        assert_eq!(outcome, Outcome::Hold);
        assert!(said(&records).contains("`lint`"));
        assert!(host.writes.borrow().is_empty());
    }
    host.gate = Ok(gate(&[AUTHZ, "ci"], &[("ci", Some("success"))], &[("lint", "success")]));
    let (outcome, _) = drive(&inputs(), &host);
    assert_eq!(outcome, Outcome::Hold);
    assert_eq!(*host.writes.borrow(), [comment(), LABEL.to_string()]);
}

#[test]
fn each_bound_publisher_must_have_its_own_green_run() {
    let mut host = FakeHost::new();
    host.queue = Ok(vec![
        (AUTHZ.into(), Source::Any),
        ("ci".into(), Source::App(42)),
        ("ci".into(), Source::App(99)),
    ]);
    let (_, runs, _) = host.gate.as_mut().unwrap();
    runs[0].app_id = Some(42);
    let (_, records) = drive(&inputs(), &host);
    assert!(said(&records).contains("GitHub App 99"));
    assert!(host.writes.borrow().is_empty());
    let (_, runs, _) = host.gate.as_mut().unwrap();
    runs.push(CheckRun {
        app_id: Some(99),
        ..runs[0].clone()
    });
    drive(&inputs(), &host);
    assert_eq!(*host.writes.borrow(), [comment(), LABEL.to_string()]);
}

#[test]
fn a_write_that_did_not_land_is_reported() {
    for (comment_ok, label_ok, writes, message) in [
        (false, true, vec![comment()], "loom:blocked was NOT removed."),
        (true, false, vec![comment(), LABEL.to_string()], "could not remove loom:blocked"),
    ] {
        let mut host = FakeHost::new();
        host.comment_ok = comment_ok;
        host.label_ok = label_ok;
        let (outcome, records) = drive(&inputs(), &host);
        let Outcome::Blocked(text) = &outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert!(text.contains(message), "{text}");
        assert_eq!(*host.writes.borrow(), writes);
        assert_eq!(records, [Record::HoldRelease], "no success is claimed");
    }
}

#[test]
fn a_dry_run_writes_nothing() {
    let host = FakeHost::new();
    let mut i = inputs();
    i.dry_run = true;
    let (outcome, _) = drive(&i, &host);
    assert_eq!(outcome, Outcome::DryRun);
    assert!(host.writes.borrow().is_empty());
}

/// The shell path's question, asked of the live gate.
#[test]
fn the_live_decision_matches_the_native_one() {
    let at = At {
        repo: "owner/repo",
        pr: "42",
        base_ref: "main",
        base_sha: BASE,
        release_head: HEAD,
        checked_head: HEAD,
    };
    let host = FakeHost::new();
    assert_eq!(decide_live(&host, &at, &[], &[]), Decision::Record);
    let mut clean = FakeHost::new();
    clean.gate = Ok(gate(&["ci"], &[("ci", Some("success"))], &[]));
    assert!(matches!(decide_live(&clean, &at, &[], &[]), Decision::Keep(_)));
    let mut overridden = FakeHost::new();
    overridden.gate = Ok(gate(&[AUTHZ, "lint"], &[("lint", Some("failure"))], &[]));
    let kept = decide_live(&overridden, &at, &["lint".to_string()], &[]);
    assert!(matches!(&kept, Decision::Keep(why) if why.contains("override")), "{kept:?}");
    assert!(host.writes.borrow().is_empty() && clean.writes.borrow().is_empty());
}

#[test]
fn a_change_during_the_audit_post_keeps_the_label() {
    let park = r#"<!-- loom:park Blocked by: (unstated) by=human reason="wait" -->"#;
    for (why, field, value) in [
        ("the PR body", "body", json!(park)),
        ("the head is now", "head", json!({"sha": MOVED})),
        ("base changed", "base", json!({"ref": "release", "sha": BASE})),
        ("labels", "labels", json!([{"name": "loom:blocked"}])),
        ("could not be re-read", "head", json!(null)),
    ] {
        for mode in [MergeMode::Queue, MergeMode::Direct] {
            let mut host = FakeHost::new();
            host.mode = Ok(mode);
            host.gate = Ok(gate(&[AUTHZ], &[], &[]));
            if mode == MergeMode::Direct {
                host.gate = Ok(gate(&[], &[], &[]));
            }
            host.during_post = Some((field, value.clone()));
            let (outcome, records) = drive(&inputs(), &host);
            let text = said(&records);
            assert_eq!(outcome, Outcome::Hold, "{why}");
            assert_eq!(*host.writes.borrow(), [comment()], "{why}: the audit only");
            assert!(text.contains("posted ONLY the audit comment"), "{why}: {text}");
            assert!(text.contains(why), "{why}: {text}");
        }
    }
}
