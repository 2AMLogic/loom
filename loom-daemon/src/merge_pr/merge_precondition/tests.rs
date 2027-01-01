use std::cell::{Cell, RefCell};
use std::io;

use serde_json::json;

use super::*;
use crate::merge_pr::checks_failure::required;

const HEAD: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
const FRESH: &str = "bbbb2222cccc3333dddd4444eeee5555ffff6666";
const BODY: &str = "## Champion Hold Released\n\noperator: alice";

#[derive(Default)]
struct FakeHost {
    pr_json: String,
    /// `None` answers a clean gate (no required contexts).
    gate: Option<Result<GateInputs, String>>,
    gate_asks: RefCell<Vec<String>>,
    notes: RefCell<Vec<String>>,
    bypass_bodies: RefCell<Vec<String>>,
    bypass_fails: Cell<bool>,
    comments: RefCell<Vec<String>>,
    comment_ok: Cell<bool>,
    labels: RefCell<Vec<String>>,
    label_ok: Cell<bool>,
    repins: RefCell<Vec<(String, String)>>,
    branches: Vec<String>,
}

impl FakeHost {
    fn new(pr_json: &str) -> Self {
        Self {
            pr_json: pr_json.to_string(),
            comment_ok: Cell::new(true),
            label_ok: Cell::new(true),
            ..Self::default()
        }
    }

    fn pending(&self) -> Option<(String, String)> {
        Some(("alice".to_string(), BODY.to_string()))
    }

    fn calls(&self) -> Vec<String> {
        let mut calls = self
            .bypass_bodies
            .borrow()
            .iter()
            .map(|b| format!("BYPASS {b}"))
            .collect::<Vec<_>>();
        calls.extend(
            self.comments
                .borrow()
                .iter()
                .map(|c| format!("COMMENT {c}")),
        );
        calls.extend(self.labels.borrow().iter().map(|l| format!("LABEL {l}")));
        calls.extend(
            self.repins
                .borrow()
                .iter()
                .map(|(r, s)| format!("REPIN {r} {s}")),
        );
        calls
    }
}

impl Host for FakeHost {
    fn get_pr_nocache(&self, repo: &str, pr: &str) -> String {
        assert_eq!((repo, pr), ("owner/repo", "42"));
        self.pr_json.clone()
    }

    fn required_checks(
        &self,
        _repo: &str,
        _base_ref: &str,
        head_sha: &str,
    ) -> Result<GateInputs, String> {
        self.gate_asks.borrow_mut().push(head_sha.to_string());
        match &self.gate {
            None => Ok((Vec::new(), Vec::new(), Vec::new())),
            Some(Err(why)) => Err(why.clone()),
            Some(Ok(inputs)) => Ok(inputs.clone()),
        }
    }

    fn note(&self, text: &str) {
        self.notes.borrow_mut().push(text.to_string());
    }

    fn post_bypass_comment(&self, _repo: &str, _pr: &str, body: &str) -> Result<(), String> {
        self.bypass_bodies.borrow_mut().push(body.to_string());
        if self.bypass_fails.get() {
            Err("gh api failed: boom".to_string())
        } else {
            Ok(())
        }
    }

    fn post_hold_release_comment(&self, _repo: &str, _pr: &str, body: &str) -> bool {
        self.comments.borrow_mut().push(body.to_string());
        self.comment_ok.get()
    }

    fn remove_label(&self, _repo: &str, _pr: &str, label: &str) -> bool {
        self.labels.borrow_mut().push(label.to_string());
        self.label_ok.get()
    }

    fn repin(&self, ref_name: &str, sha: &str) {
        self.repins
            .borrow_mut()
            .push((ref_name.to_string(), sha.to_string()));
    }

    fn local_branch_exists(&self, branch: &str) -> bool {
        self.branches.iter().any(|b| b == branch)
    }
}

fn base_inputs() -> Inputs {
    Inputs {
        repo: "owner/repo".to_string(),
        pr: "42".to_string(),
        head_sha: HEAD.to_string(),
        expected_head_sha: String::new(),
        base_ref: "main".to_string(),
        forge_type: "github".to_string(),
        dry_run: false,
        allow_red_required: Vec::new(),
        allow_missing_required: Vec::new(),
        release_hold: false,
        hold_release: None,
        branch: "feature/issue-42".to_string(),
        pin_written: false,
        merge_method: "squash".to_string(),
        cleanup_worktree: true,
    }
}

/// A gate over one required context `lint`, from its check-run rows.
fn gate(runs: serde_json::Value) -> Result<GateInputs, String> {
    Ok((vec!["lint".to_string()], required::parse_check_runs(&runs)?, Vec::new()))
}

fn completed(conclusion: &str) -> Result<GateInputs, String> {
    gate(json!([{"name": "lint", "status": "completed", "conclusion": conclusion}]))
}

fn missing() -> Result<GateInputs, String> {
    gate(json!([]))
}

struct Run {
    records: Vec<Record>,
    outcome: Outcome,
}

fn drive(inputs: &Inputs, host: &FakeHost) -> Run {
    let records = RefCell::new(Vec::new());
    let outcome = super::run(inputs, host, |record| {
        records.borrow_mut().push(record);
        Ok(())
    })
    .unwrap();
    Run {
        records: records.into_inner(),
        outcome,
    }
}

fn texts(records: &[Record], tag: &str) -> Vec<String> {
    records
        .iter()
        .filter(|r| r.tag() == tag)
        .map(|r| match r {
            Record::Warning(t)
            | Record::StderrWarning(t)
            | Record::Info(t)
            | Record::Success(t)
            | Record::Plain(t)
            | Record::StderrError(t)
            | Record::Precondition(t) => t.clone(),
            _ => unreachable!(),
        })
        .collect()
}

fn tags(records: &[Record]) -> Vec<&'static str> {
    records.iter().map(Record::tag).collect()
}

/// The one non-green context every gate fixture here reports.
fn named(detail: &str) -> Vec<(String, String)> {
    vec![("lint".to_string(), detail.to_string())]
}

fn pr_doc(sha: &str) -> String {
    format!(r#"{{"head":{{"sha":"{sha}"}}}}"#)
}

#[test]
fn a_clean_run_hands_back_the_fresh_head() {
    let host = FakeHost::new(&pr_doc(FRESH));
    let run = drive(&base_inputs(), &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(run.outcome.exit_code(), 0);
    assert_eq!(tags(&run.records), ["PRECONDITION"]);
    assert_eq!(texts(&run.records, "PRECONDITION"), [FRESH]);
    assert_eq!(*host.gate_asks.borrow(), [FRESH]);
    assert!(host.calls().is_empty(), "a clean gate writes nothing");
}

#[test]
fn an_unreadable_pr_read_keeps_the_first_head() {
    for doc in [
        "{}",
        "not json",
        r#"{"head":{}}"#,
        r#"{"head":{"sha":null}}"#,
        r#"{"head":{"sha":false}}"#,
        r#"{"head":{"sha":""}}"#,
        "[]",
        "null",
    ] {
        let host = FakeHost::new(doc);
        let run = drive(&base_inputs(), &host);
        assert_eq!(run.outcome, Outcome::Proceed, "{doc}");
        assert_eq!(texts(&run.records, "PRECONDITION"), [HEAD], "{doc}");
        assert_eq!(*host.gate_asks.borrow(), [HEAD], "the gate reads the head being merged: {doc}");
    }
    // `$(...)` strips the trailing newlines `jq -r` added; nothing else.
    let host = FakeHost::new(r#"{"head":{"sha":"c\nd\n\n"}}"#);
    assert_eq!(texts(&drive(&base_inputs(), &host).records, "PRECONDITION"), ["c\nd"]);
}

#[test]
fn fresh_head_sha_follows_jq_and_the_capture() {
    assert_eq!(fresh_head_sha(&pr_doc(FRESH)), FRESH);
    assert_eq!(fresh_head_sha(r#"{"head":{"sha":7}}"#), "7");
    assert_eq!(fresh_head_sha(r#"{"head":{"sha":true}}"#), "true");
    assert_eq!(fresh_head_sha(""), "");
}

#[test]
fn a_pin_equal_to_the_fresh_head_gates_on_the_callers_sha() {
    let host = FakeHost::new(&pr_doc(FRESH));
    let mut inputs = base_inputs();
    inputs.expected_head_sha = FRESH.to_string();
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(texts(&run.records, "PRECONDITION"), [FRESH]);
    assert_eq!(*host.gate_asks.borrow(), [FRESH]);
}

#[test]
fn a_moved_head_exits_8_before_the_gate_reads_anything() {
    let host = FakeHost::new(&pr_doc(FRESH));
    let mut inputs = base_inputs();
    inputs.expected_head_sha = HEAD.to_string();
    inputs.hold_release = host.pending();
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::HeadMismatch);
    assert_eq!(run.outcome.exit_code(), 8);
    assert_eq!(tags(&run.records), ["PLAIN", "STDERR-ERROR"]);
    assert_eq!(
        texts(&run.records, "PLAIN"),
        [format!(
            "LOOM-EXPECTED-HEAD-MISMATCH pr=42 expected={HEAD} actual={FRESH}"
        )]
    );
    let stderr = run.records[1].clone();
    assert_eq!(
        stderr,
        Record::StderrError(format!(
            "Merge refused: PR #42 head is {FRESH}, not the --expected-head {HEAD} the caller \
evaluated (#11859). Nothing was merged or written; re-evaluate the current head."
        ))
    );
    assert!(host.gate_asks.borrow().is_empty(), "no gate after a moved head");
    assert!(host.calls().is_empty(), "nothing is written after a moved head");
    assert!(!run.records.iter().any(Record::is_write_claim));
}

#[test]
fn an_unreadable_head_under_a_pin_is_named_unknown_and_unreadable() {
    let (plain, stderr) = head_mismatch("42", HEAD, "").unwrap();
    assert!(plain.ends_with("actual=unknown"), "{plain}");
    assert!(stderr.contains("head is unreadable"), "{stderr}");
    assert!(head_mismatch("42", "", FRESH).is_none(), "no pin, no refusal");
}

#[test]
fn a_red_required_context_refuses() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(completed("failure"));
    let run = drive(&base_inputs(), &host);
    let Outcome::Blocked(message) = &run.outcome else {
        panic!("expected a refusal, got {:?}", run.outcome);
    };
    assert_eq!(run.outcome.exit_code(), 1);
    assert_eq!(message, &required::refusal("42", FRESH, &named("failure")));
    assert!(run.records.is_empty(), "a refusal prints nothing before `error`");
    assert!(host.calls().is_empty(), "a red context posts no audit comment");
}

#[test]
fn a_missing_required_context_holds_and_leaves_the_pending_release_alone() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(missing());
    let mut inputs = base_inputs();
    inputs.release_hold = true;
    inputs.hold_release = host.pending();
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::Hold);
    assert_eq!(run.outcome.exit_code(), 5);
    assert_eq!(tags(&run.records), ["STDERR-WARNING", "STDERR-WARNING", "STDERR-WARNING"]);
    let lines = texts(&run.records, "STDERR-WARNING");
    assert_eq!(
        lines[0],
        format!("Merge held: PR #42 — {}", required::hold_reason(FRESH, &named("not reported")))
    );
    assert_eq!(lines[1], EXITING_5);
    assert_eq!(lines[2], RELEASE_HOLD_KEPT.replace("{pr}", "42"));
    assert!(host.calls().is_empty(), "#14101: a gate that holds leaves the hold in place");
    assert!(!run.records.iter().any(Record::is_write_claim));
}

#[test]
fn the_release_note_is_printed_only_under_release_hold() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(missing());
    let run = drive(&base_inputs(), &host);
    assert_eq!(run.outcome, Outcome::Hold);
    assert_eq!(tags(&run.records), ["STDERR-WARNING", "STDERR-WARNING"]);
}

#[test]
fn an_allowed_red_context_posts_the_audit_comment_then_warns() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(completed("failure"));
    let mut inputs = base_inputs();
    inputs.allow_red_required = vec!["lint".to_string()];
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(tags(&run.records), ["BYPASS-COMMENT", "WARNING", "PRECONDITION"]);
    let bypassed = required::Bypassed {
        red: vec![("lint".into(), "failure".into())],
        missing: Vec::new(),
    };
    assert_eq!(*host.bypass_bodies.borrow(), [required::bypass_comment("42", FRESH, &bypassed)]);
    assert_eq!(texts(&run.records, "WARNING"), [required::bypass_summary("42", &bypassed)]);
    assert!(run.records[0].is_write_claim());
}

#[test]
fn an_allowed_missing_context_is_audited_and_never_lifts_a_red_one() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(missing());
    let mut inputs = base_inputs();
    inputs.allow_missing_required = vec!["lint".to_string()];
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(host.bypass_bodies.borrow().len(), 1);

    host.gate = Some(completed("failure"));
    assert_eq!(drive(&inputs, &host).outcome.exit_code(), 1);
}

#[test]
fn an_audit_comment_that_did_not_land_is_a_note_not_a_refusal() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(completed("failure"));
    host.bypass_fails.set(true);
    let mut inputs = base_inputs();
    inputs.allow_red_required = vec!["lint".to_string()];
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(
        *host.notes.borrow(),
        ["Warning: could not post the --allow-red-required audit comment on PR #42: gh api failed: boom"]
    );
}

#[test]
fn the_hold_release_claims_then_writes_in_the_shells_order() {
    let host = FakeHost::new(&pr_doc(FRESH));
    let mut inputs = base_inputs();
    inputs.hold_release = host.pending();
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(tags(&run.records), ["HOLD-RELEASE", "SUCCESS", "PRECONDITION"]);
    assert_eq!(host.calls(), [format!("COMMENT {BODY}"), "LABEL loom:blocked".to_string()]);
    assert_eq!(texts(&run.records, "SUCCESS"), ["Released Champion hold on PR #42 as @alice"]);
    assert!(run.records[0].is_write_claim());
}

#[test]
fn a_hold_release_write_that_did_not_land_refuses_the_merge() {
    for (comment_ok, label_ok, calls, message) in [
        (
            false,
            true,
            vec![format!("COMMENT {BODY}")],
            "--release-hold: could not post the audit comment on PR #42; loom:blocked was NOT removed.",
        ),
        (
            true,
            false,
            vec![format!("COMMENT {BODY}"), "LABEL loom:blocked".to_string()],
            "--release-hold: audit comment posted but could not remove loom:blocked from PR #42; remove it and re-run.",
        ),
    ] {
        let host = FakeHost::new(&pr_doc(FRESH));
        host.comment_ok.set(comment_ok);
        host.label_ok.set(label_ok);
        let mut inputs = base_inputs();
        inputs.hold_release = host.pending();
        let run = drive(&inputs, &host);
        assert_eq!(run.outcome, Outcome::Blocked(message.to_string()), "{message}");
        assert_eq!(tags(&run.records), ["HOLD-RELEASE"], "the claim precedes the first write");
        assert_eq!(host.calls(), calls);
    }
}

#[test]
fn nothing_is_written_under_dry_run() {
    for gate in [None, Some(completed("failure")), Some(missing())] {
        for (red, missing) in [(false, false), (true, false), (false, true)] {
            let mut host = FakeHost::new(&pr_doc(FRESH));
            host.gate = gate.clone();
            host.bypass_fails.set(true);
            let mut inputs = base_inputs();
            inputs.dry_run = true;
            inputs.release_hold = true;
            inputs.hold_release = host.pending();
            inputs.allow_red_required = if red { vec!["lint".into()] } else { Vec::new() };
            inputs.allow_missing_required = if missing {
                vec!["lint".into()]
            } else {
                Vec::new()
            };
            let run = drive(&inputs, &host);
            assert_eq!(run.outcome, Outcome::DryRun, "{gate:?} red={red} missing={missing}");
            assert_eq!(run.outcome.exit_code(), 0);
            assert!(host.calls().is_empty(), "dry-run writes nothing");
            assert!(host.notes.borrow().is_empty());
            assert!(!run.records.iter().any(Record::is_write_claim));
            assert!(
                !run.records.iter().any(|r| r.tag() == "STDERR-WARNING"),
                "a dry run holds nothing"
            );
            assert_eq!(texts(&run.records, "PRECONDITION"), Vec::<String>::new());
        }
    }
}

#[test]
fn a_dry_run_reports_the_would_be_outcomes() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(completed("failure"));
    host.branches = vec!["feature/issue-42".to_string()];
    let mut inputs = base_inputs();
    inputs.dry_run = true;
    let run = drive(&inputs, &host);
    let refusal = required::refusal("42", FRESH, &named("failure"));
    assert_eq!(
        texts(&run.records, "WARNING"),
        [format!("[dry-run] Would BLOCK merge of PR #42: {refusal}")]
    );
    assert_eq!(
        texts(&run.records, "INFO"),
        [
            "[dry-run] Would merge PR #42 (squash) and delete remote branch 'feature/issue-42'"
                .to_string(),
            "[dry-run] Would clean up local worktree".to_string(),
            "[dry-run] Would delete local branch 'feature/issue-42'".to_string(),
        ]
    );

    host.gate = Some(missing());
    let run = drive(&inputs, &host);
    assert_eq!(
        texts(&run.records, "WARNING"),
        [format!(
            "[dry-run] Would HOLD merge of PR #42 (exit 5): Merge held: PR #42 — {}",
            required::hold_reason(FRESH, &named("not reported"))
        )]
    );

    inputs.cleanup_worktree = false;
    inputs.merge_method = "rebase".to_string();
    let run = drive(&inputs, &host);
    assert_eq!(
        texts(&run.records, "INFO"),
        [
            "[dry-run] Would merge PR #42 (rebase) and delete remote branch 'feature/issue-42'"
                .to_string(),
            "[dry-run] --no-cleanup-worktree: would leave local worktree and local branch \
'feature/issue-42' in place"
                .to_string(),
        ]
    );
}

#[test]
fn an_unreadable_gate_refuses_and_a_dry_run_only_reports_it() {
    let mut host = FakeHost::new(&pr_doc(HEAD));
    host.gate = Some(Err("gh api repos/x failed: boom".to_string()));
    let run = drive(&base_inputs(), &host);
    assert_eq!(
        run.outcome,
        Outcome::Blocked(
            "Merge blocked: PR #42's required-context conclusion gate (#10688) could not read the \
forge: gh api repos/x failed: boom. An unreadable gate is not permission to merge; re-run once \
the forge API is healthy."
                .to_string()
        )
    );
    assert_eq!(run.outcome.exit_code(), 1);

    let mut inputs = base_inputs();
    inputs.dry_run = true;
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::DryRun);
    assert_eq!(texts(&run.records, "WARNING").len(), 1);
    assert!(texts(&run.records, "WARNING")[0]
        .starts_with("[dry-run] Would BLOCK merge of PR #42: Merge blocked:"));
}

#[test]
fn the_gate_is_github_only() {
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(Err("unreadable".to_string()));
    let mut inputs = base_inputs();
    inputs.forge_type = "gitea".to_string();
    inputs.dry_run = true;
    let run = drive(&inputs, &host);
    assert_eq!(run.outcome, Outcome::DryRun);
    assert!(host.gate_asks.borrow().is_empty());
    assert_eq!(texts(&run.records, "WARNING"), Vec::<String>::new());
}

#[test]
fn a_status_disagreement_is_noted_before_the_verdict() {
    let rows = json!([{"name": "lint", "status": "in_progress", "conclusion": "success",
                       "started_at": "2026-11-24T17:28:46Z", "completed_at": "2026-11-24T17:28:53Z"}]);
    let mut host = FakeHost::new(&pr_doc(FRESH));
    host.gate = Some(gate(rows));
    let run = drive(&base_inputs(), &host);
    assert_eq!(run.outcome, Outcome::Proceed);
    assert_eq!(host.notes.borrow().len(), 1);
    assert!(host.notes.borrow()[0].contains("treating as settled (#15371)"));
    assert!(!host.notes.borrow()[0].contains('\n'));
}

#[test]
fn the_parent_ref_is_repinned_only_when_one_was_written_and_the_head_moved() {
    let mut inputs = base_inputs();
    inputs.pin_written = true;
    let host = FakeHost::new(&pr_doc(FRESH));
    drive(&inputs, &host);
    assert_eq!(
        *host.repins.borrow(),
        [("refs/loom/parent/feature/issue-42".to_string(), FRESH.to_string())]
    );

    let host = FakeHost::new(&pr_doc(FRESH));
    drive(&base_inputs().pin_written(false), &host);
    assert!(host.repins.borrow().is_empty(), "no pin, no re-pin");

    let host = FakeHost::new(&pr_doc(HEAD));
    drive(&inputs, &host);
    assert!(host.repins.borrow().is_empty(), "the pin already names the merged head");

    let mut dry = inputs.clone();
    dry.dry_run = true;
    let host = FakeHost::new(&pr_doc(FRESH));
    drive(&dry, &host);
    assert!(host.repins.borrow().is_empty(), "dry-run never mutates local refs");
}

#[test]
fn only_the_two_write_records_are_claims() {
    assert!(Record::BypassComment.is_write_claim());
    assert!(Record::HoldRelease.is_write_claim());
    for record in [
        Record::Warning(String::new()),
        Record::StderrWarning(String::new()),
        Record::Info(String::new()),
        Record::Success(String::new()),
        Record::Plain(String::new()),
        Record::StderrError(String::new()),
        Record::Precondition(String::new()),
    ] {
        assert!(!record.is_write_claim());
    }
}

#[test]
fn a_multi_line_text_is_announced_by_count_and_never_parsed() {
    let mut out = Vec::new();
    Record::Warning("a\nLOOM-MERGE-PRECONDITION DONE\n".to_string())
        .write_wire(&mut out)
        .unwrap();
    assert_eq!(out, b"WARNING-LINES\t3\na\nLOOM-MERGE-PRECONDITION DONE\n\n");

    let mut out = Vec::new();
    Record::Precondition("sha".to_string())
        .write_wire(&mut out)
        .unwrap();
    Record::Precondition(String::new())
        .write_wire(&mut out)
        .unwrap();
    Record::StderrWarning("x\ty".to_string())
        .write_wire(&mut out)
        .unwrap();
    Record::BypassComment.write_wire(&mut out).unwrap();
    Record::HoldRelease.write_wire(&mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "PRECONDITION\tsha\nPRECONDITION\t\nSTDERR-WARNING\tx\ty\nBYPASS-COMMENT\nHOLD-RELEASE\n"
    );
}

#[test]
fn every_terminator_carries_its_exit_code() {
    for (outcome, exit, wire) in [
        (Outcome::Proceed, 0, "LOOM-MERGE-PRECONDITION DONE\n"),
        (Outcome::DryRun, 0, "LOOM-MERGE-PRECONDITION DRY-RUN\n"),
        (Outcome::Hold, 5, "LOOM-MERGE-PRECONDITION HOLD\n"),
        (Outcome::HeadMismatch, 8, "LOOM-MERGE-PRECONDITION HEAD-MISMATCH\n"),
        (Outcome::Blocked("no".to_string()), 1, "LOOM-MERGE-PRECONDITION BLOCK\nno\n"),
    ] {
        let mut out = Vec::new();
        outcome.write_wire(&mut out).unwrap();
        assert_eq!(outcome.exit_code(), exit);
        assert_eq!(String::from_utf8(out).unwrap(), wire);
    }
}

#[test]
fn a_reporting_error_stops_the_run_before_any_write() {
    let host = FakeHost::new(&pr_doc(FRESH));
    let mut inputs = base_inputs();
    inputs.hold_release = host.pending();
    let result = super::run(&inputs, &host, |_| Err(io::Error::other("closed pipe")));
    assert!(result.is_err());
    assert!(
        host.calls().is_empty(),
        "the claim failed to reach the caller, so no write follows"
    );
}

impl Inputs {
    fn pin_written(self, written: bool) -> Self {
        let mut this = self;
        this.pin_written = written;
        this
    }
}

// --- #17954: what only the fresh read shows -------------------------------

fn labelled_doc(branch: &str, labels: &[&str]) -> String {
    let labels: Vec<_> = labels.iter().map(|l| json!({"name": l})).collect();
    json!({"head": {"sha": HEAD, "ref": branch}, "labels": labels}).to_string()
}

#[test]
fn a_reservation_written_after_the_label_guards_holds_the_merge() {
    let host = FakeHost::new(&labelled_doc("feature/issue-42", &["loom:pr", "loom:sequenced"]));
    let run = drive(&base_inputs(), &host);
    assert_eq!(run.outcome, Outcome::SequencedHold);
    assert_eq!(run.outcome.exit_code(), 7);
    assert!(texts(&run.records, "PLAIN")[0].starts_with("LOOM-SEQUENCED-HOLD pr=42 "));
    assert!(!tags(&run.records).contains(&"PRECONDITION"));
}

#[test]
fn a_hold_or_a_candidate_seen_only_by_the_fresh_read_is_refused() {
    for (branch, labels) in [
        ("feature/issue-42", vec!["loom:pr", "loom:changes-requested"]),
        ("loom/batch/main", vec!["loom:pr"]),
    ] {
        let host = FakeHost::new(&labelled_doc(branch, &labels));
        let run = drive(&base_inputs(), &host);
        assert!(matches!(run.outcome, Outcome::Blocked(_)), "{branch}: {:?}", run.outcome);
    }
    let host = FakeHost::new(&labelled_doc("feature/issue-42", &["loom:pr"]));
    assert_eq!(drive(&base_inputs(), &host).outcome, Outcome::Proceed);
}
