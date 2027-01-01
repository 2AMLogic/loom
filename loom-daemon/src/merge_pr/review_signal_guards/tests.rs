//! Tests for the review-signal guard sequence (#8191 slice).

#![allow(clippy::unwrap_used)]

use std::cell::RefCell;

use super::*;
use crate::merge_pr::checks_failure::required::Status;
use crate::merge_pr::hold_release::BaseTip;
use crate::merge_pr::stale_checks::CheckRun;
use chrono::{DateTime, Utc};

const SHA: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
const OTHER: &str = "bbbb2222cccc3333dddd4444eeee5555ffff6666";
const BASE: &str = "0123456789abcdef0123456789abcdef01234567";

/// A host with scripted answers that records every call, so a test can pin
/// which guard ran, in what order, and with what arguments.
struct FakeHost {
    comments: Vec<String>,
    login: String,
    freshness: Result<Freshness, String>,
    post_ok: bool,
    after: Option<u32>,
    calls: RefCell<Vec<String>>,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            comments: Vec::new(),
            login: String::new(),
            freshness: Ok(Freshness::default()),
            post_ok: true,
            after: None,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl Host for FakeHost {
    fn trusted_comments(&self, repo: &str, pr: &str) -> Vec<String> {
        self.calls
            .borrow_mut()
            .push(format!("comments {repo} {pr}"));
        self.comments.clone()
    }

    fn operator_login(&self) -> String {
        self.calls.borrow_mut().push("login".to_string());
        self.login.clone()
    }

    fn hold_release_freshness(
        &self,
        repo: &str,
        base_ref: &str,
        head_sha: &str,
    ) -> Result<Freshness, String> {
        self.calls
            .borrow_mut()
            .push(format!("freshness {repo} {base_ref} {head_sha}"));
        self.freshness.clone()
    }

    fn hold_release_lineage(
        &self,
        repo: &str,
        pr: &str,
        recorded: &str,
        head_sha: &str,
        base_ref: &str,
    ) -> Lineage {
        self.calls
            .borrow_mut()
            .push(format!("lineage {repo} {pr} {recorded} {head_sha} {base_ref}"));
        Lineage::Same
    }

    fn post_override_comment(&self, repo: &str, pr: &str, body: &str) -> bool {
        self.calls
            .borrow_mut()
            .push(format!("post {repo} {pr} {body}"));
        self.post_ok
    }

    fn sequenced_after(&self, repo: &str, pr: &str) -> Option<u32> {
        self.calls.borrow_mut().push(format!("after {repo} {pr}"));
        self.after
    }

    fn now_timestamp(&self) -> String {
        "2026-12-21T06:00:00Z".to_string()
    }
}

struct RunResult {
    records: Vec<Record>,
    outcome: Outcome,
}

impl RunResult {
    fn wire(&self) -> String {
        let mut bytes = Vec::new();
        for record in &self.records {
            record.write_wire(&mut bytes).unwrap();
        }
        self.outcome.write_wire(&mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    }
}

fn run(inputs: &Inputs, host: &dyn Host) -> RunResult {
    let mut records = Vec::new();
    let outcome = super::run(inputs, host, |record| {
        records.push(record);
        Ok(())
    })
    .unwrap();
    RunResult { records, outcome }
}

fn inputs(labels: &str) -> Inputs {
    Inputs {
        repo: "owner/repo".to_string(),
        pr: "42".to_string(),
        head_sha: SHA.to_string(),
        labels: labels.to_string(),
        base_ref: "main".to_string(),
        forge_type: "github".to_string(),
        dry_run: false,
        allow_unapproved: false,
        release_hold: false,
        allow_stale_checks: false,
        override_commented: false,
    }
}

fn warnings(records: &[Record]) -> Vec<String> {
    records
        .iter()
        .filter_map(|r| match r {
            Record::Warning(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

/// A releasable hold: `ci` green at the head, `main` tip before it.
fn releasable() -> Freshness {
    Freshness {
        required: vec!["ci".into()],
        runs: vec![CheckRun {
            app_id: None,
            name: "ci".into(),
            status: "completed".into(),
            settled: true,
            conclusion: Some("success".into()),
            started_at: None,
            completed_at: Some(at("2026-11-22T10:00:00Z")),
        }],
        statuses: Vec::<Status>::new(),
        base_tip: Some(BaseTip {
            sha: BASE.into(),
            committed_at: at("2026-11-22T09:00:00Z"),
        }),
        base_ref: "main".into(),
        merge_queue: false,
    }
}

fn hold_comments(head: &str) -> Vec<String> {
    vec![format!(
        "<!-- champion:hold-state head={head} -->\n<!-- loom:verdict-sha sha={head} \
verdict=approved -->"
    )]
}

// --- order ----------------------------------------------------------------------

#[test]
fn an_approved_pr_reads_the_trusted_comments_once_and_proceeds() {
    let host = FakeHost::new();
    let result = run(&inputs("loom:pr"), &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(result.outcome.exit_code(), 0);
    assert!(result.records.is_empty(), "{:?}", result.records);
    assert_eq!(host.calls(), ["comments owner/repo 42"]);
}

#[test]
fn a_stale_hold_state_marker_warns_without_blocking() {
    let mut host = FakeHost::new();
    host.comments = hold_comments(OTHER);
    let result = run(&inputs("loom:pr"), &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(warnings(&result.records), [hold_state::message("42", OTHER, SHA)]);
}

#[test]
fn a_marker_naming_this_head_says_nothing() {
    let mut host = FakeHost::new();
    host.comments = hold_comments(SHA);
    let result = run(&inputs("loom:pr"), &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert!(result.records.is_empty());
}

// --- the loom:pr guard ----------------------------------------------------------

#[test]
fn a_missing_loom_pr_blocks_before_any_later_guard_or_read() {
    let host = FakeHost::new();
    let result = run(&inputs("loom:other"), &host);
    assert_eq!(result.outcome.exit_code(), 1);
    let Outcome::Blocked(msg) = &result.outcome else {
        panic!("expected a block")
    };
    assert!(msg.starts_with("Merge blocked: PR #42 does not carry the `loom:pr` label"));
    assert!(result.records.is_empty());
    assert!(host.calls().is_empty(), "no forge read precedes a refusal");
}

#[test]
fn dry_run_reports_a_missing_loom_pr_as_one_warning_and_proceeds() {
    let host = FakeHost::new();
    let mut i = inputs("loom:other");
    i.dry_run = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    let w = warnings(&result.records);
    assert_eq!(w.len(), 1);
    assert!(w[0].starts_with("[dry-run] Would BLOCK merge of PR #42: Merge blocked: PR #42"));
    assert!(result.wire().starts_with("WARNING-LINES\t"));
    assert!(host.calls().is_empty(), "a preview has zero forge side effects");
}

#[test]
fn an_override_posts_its_audit_comment_once_per_run() {
    let host = FakeHost::new();
    let mut i = inputs("loom:other");
    i.allow_unapproved = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(host.calls().len(), 1, "{:?}", host.calls());
    let post = &host.calls()[0];
    assert!(post.starts_with("post owner/repo 42 ## Merge Proceeded Without `loom:pr` (Override)"));
    assert!(post.contains("*Recorded by merge-pr.sh at 2026-12-21T06:00:00Z*"));
    let Verdict::Overridden(override_message) =
        loom_pr_guard::assess("42", "loom:other", SHA, true)
    else {
        panic!("expected an override")
    };
    assert!(warnings(&result.records)[0].contains(&override_message));
    assert_eq!(result.records, [Record::Warning(override_message), Record::OverrideComment]);
}

#[test]
fn a_failed_override_claim_stops_before_the_forge_write() {
    let host = FakeHost::new();
    let mut i = inputs("documentation");
    i.allow_unapproved = true;
    let result = super::run(&i, &host, |record| {
        if record == Record::OverrideComment {
            Err(io::ErrorKind::BrokenPipe.into())
        } else {
            Ok(())
        }
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(host.calls().is_empty());
}

#[test]
fn a_run_that_already_posted_the_override_comment_never_posts_another() {
    let host = FakeHost::new();
    let mut i = inputs("loom:other");
    i.allow_unapproved = true;
    i.override_commented = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert!(host.calls().is_empty());
    assert!(!result.records.contains(&Record::OverrideComment));
    assert_eq!(warnings(&result.records).len(), 1, "the warning is unconditional");
}

#[test]
fn a_dry_run_override_posts_nothing() {
    let host = FakeHost::new();
    let mut i = inputs("loom:other");
    i.allow_unapproved = true;
    i.dry_run = true;
    let result = run(&i, &host);
    assert!(host.calls().is_empty());
    assert!(!result.records.contains(&Record::OverrideComment));
}

#[test]
fn a_failed_post_costs_only_the_note() {
    let mut host = FakeHost::new();
    host.post_ok = false;
    let mut i = inputs("loom:other");
    i.allow_unapproved = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(warnings(&result.records).len(), 2);
    assert_eq!(
        warnings(&result.records)[1],
        "Could not post loom:pr override audit comment on PR #42 (merge proceeds anyway; the \
warning above is still the log record)"
    );
}

// --- --release-hold -------------------------------------------------------------

#[test]
fn a_release_hands_the_write_back_and_strips_loom_blocked_for_the_next_guard() {
    let mut host = FakeHost::new();
    host.login = "alice".into();
    host.comments = hold_comments(SHA);
    host.freshness = Ok(releasable());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    // The loom:pr guard's hold-state warning reads the comments first, then
    // the release decision reads them again — two reads, as the shell made.
    assert_eq!(
        host.calls(),
        [
            "comments owner/repo 42".to_string(),
            "login".to_string(),
            "comments owner/repo 42".to_string(),
            format!("freshness owner/repo main {SHA}"),
        ]
    );
    let [Record::HoldRelease { operator, body }, Record::Labels(labels)] =
        result.records.as_slice()
    else {
        panic!("{:?}", result.records)
    };
    assert_eq!(operator, "alice");
    assert!(body.contains("@alice"));
    assert!(!body.ends_with('\n'));
    assert_eq!(labels, "loom:pr");
}

#[test]
fn without_release_hold_the_same_labels_are_a_contradiction() {
    let host = FakeHost::new();
    let result = run(&inputs("loom:pr\nloom:blocked"), &host);
    assert_eq!(result.outcome.exit_code(), 1);
    let Outcome::Blocked(msg) = result.outcome else {
        panic!("expected a block")
    };
    assert_eq!(msg, labels::message("42", "loom:blocked", "loom:pr\nloom:blocked", SHA));
    assert_eq!(host.calls(), ["comments owner/repo 42"]);
}

#[test]
fn allow_stale_checks_is_announced_and_the_override_recorded() {
    let mut host = FakeHost::new();
    host.login = "alice".into();
    host.comments = hold_comments(SHA);
    host.freshness = Ok(releasable());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    i.allow_stale_checks = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(
        warnings(&result.records),
        [
            "--allow-stale-checks: PR #42 is being released WITHOUT the stale-check guard \
(#16144); the audit comment records the override."
        ]
    );
}

#[test]
fn a_dry_run_release_reports_and_defers_the_write() {
    let mut host = FakeHost::new();
    host.login = "alice".into();
    host.comments = hold_comments(SHA);
    host.freshness = Ok(releasable());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    i.dry_run = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(
        warnings(&result.records),
        [
            "[dry-run] Would release the Champion hold on PR #42 as @alice (comment + remove \
loom:blocked), then merge"
        ]
    );
    assert!(!result
        .records
        .iter()
        .any(|r| matches!(r, Record::HoldRelease { .. })));
    assert_eq!(result.records.last(), Some(&Record::Labels("loom:pr".to_string())));
}

#[test]
fn a_refused_release_blocks_and_leaves_the_label_set_alone() {
    let mut host = FakeHost::new();
    host.login = "alice".into();
    host.freshness = Err("forge unreadable".into());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    let result = run(&i, &host);
    let Outcome::Blocked(msg) = &result.outcome else {
        panic!("expected a block")
    };
    assert!(msg.starts_with("Merge blocked: --release-hold refused for PR #42"));
    assert!(msg.ends_with("Nothing was written."));
    assert_eq!(result.outcome.exit_code(), 1);
    assert!(!result
        .records
        .iter()
        .any(|r| matches!(r, Record::Labels(_))));
}

#[test]
fn a_dry_run_refused_release_falls_through_to_the_contradiction_guard() {
    let mut host = FakeHost::new();
    host.login = "alice".into();
    host.freshness = Err("forge unreadable".into());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    i.dry_run = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    let w = warnings(&result.records);
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w[0].starts_with(
        "[dry-run] Would BLOCK merge of PR #42: Merge blocked: \
--release-hold refused"
    ));
    assert!(w[1].starts_with("[dry-run] Would BLOCK merge of PR #42: Merge blocked: PR #42"));
}

#[test]
fn an_unreadable_operator_login_refuses_the_release() {
    let mut host = FakeHost::new();
    host.login = String::new();
    host.comments = hold_comments(SHA);
    host.freshness = Ok(releasable());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    let result = run(&i, &host);
    let Outcome::Blocked(msg) = result.outcome else {
        panic!("expected a block")
    };
    assert!(msg.contains("the releasing operator's forge login could not be read."));
}

// --- the verdict-label contradiction guard --------------------------------------

#[test]
fn a_sequenced_only_contradiction_holds_with_exit_7() {
    let mut host = FakeHost::new();
    host.after = Some(41);
    let result = run(&inputs("loom:pr\nloom:sequenced"), &host);
    assert_eq!(result.outcome, Outcome::SequencedHold);
    assert_eq!(result.outcome.exit_code(), 7);
    assert_eq!(host.calls(), ["comments owner/repo 42", "after owner/repo 42"]);
    assert_eq!(
        result.records,
        [
            Record::Plain("LOOM-SEQUENCED-HOLD pr=42 after=41".to_string()),
            Record::StderrWarningLines(labels::message(
                "42",
                "loom:sequenced",
                "loom:pr\nloom:sequenced",
                SHA
            )),
            Record::StderrWarningLines(EXITING_7.to_string()),
        ]
    );
    let wire = result.wire();
    assert!(wire.ends_with("LOOM-REVIEW-SIGNAL-GUARDS SEQUENCED-HOLD\n"));
}

#[test]
fn dry_run_reports_a_sequenced_hold_as_one_warning() {
    let host = FakeHost::new();
    let mut i = inputs("loom:pr\nloom:sequenced");
    i.dry_run = true;
    let result = run(&i, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    let w = warnings(&result.records);
    assert_eq!(w.len(), 1);
    assert!(w[0].starts_with(
        "[dry-run] Would HOLD merge of PR #42 (exit 7): \
LOOM-SEQUENCED-HOLD pr=42 after=unknown\nMerge blocked:"
    ));
    // The verb read the sequence marker before the shell looked at --dry-run,
    // so the `after=` value is real on a preview too.
    assert_eq!(host.calls(), ["comments owner/repo 42", "after owner/repo 42"]);
}

#[test]
fn an_empty_repo_keeps_a_sequenced_contradiction_at_exit_1() {
    let host = FakeHost::new();
    let mut i = inputs("loom:pr\nloom:sequenced");
    i.repo = String::new();
    let result = run(&i, &host);
    assert_eq!(result.outcome.exit_code(), 1);
    assert_eq!(host.calls(), ["comments  42"]);
}

#[test]
fn a_sequenced_label_beside_another_blocker_still_refuses() {
    let host = FakeHost::new();
    let result = run(&inputs("loom:pr\nloom:sequenced\nloom:changes-requested"), &host);
    assert_eq!(result.outcome.exit_code(), 1);
    assert_eq!(
        host.calls(),
        ["comments owner/repo 42"],
        "no sequence-marker read: the exit-7 line is not rendered"
    );
}

// --- the wire -------------------------------------------------------------------

#[test]
fn the_wire_announces_every_multi_line_payload_and_its_count() {
    let mut host = FakeHost::new();
    host.login = "alice".into();
    host.comments = hold_comments(SHA);
    host.freshness = Ok(releasable());
    let mut i = inputs("loom:pr\nloom:blocked");
    i.release_hold = true;
    let result = run(&i, &host);
    let wire = result.wire();
    let mut lines = wire.lines();
    let head = lines.next().unwrap();
    let count: usize = head
        .strip_prefix("HOLD-RELEASE-LINES\t")
        .and_then(|r| r.split('\t').next())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(head, format!("HOLD-RELEASE-LINES\t{count}\talice"));
    let body: Vec<&str> = lines.by_ref().take(count).collect();
    assert_eq!(body.len(), count);
    assert_eq!(lines.next(), Some("LABELS-LINES\t1"));
    assert_eq!(lines.next(), Some("loom:pr"));
    assert_eq!(lines.next(), Some(DONE));
    assert_eq!(lines.next(), None);
}

#[test]
fn a_terminator_spelled_inside_an_announced_payload_is_only_payload() {
    let forged = format!("loom:pr\n{DONE}\n{BLOCK}");
    let result = RunResult {
        records: vec![Record::Labels(forged.clone())],
        outcome: Outcome::Proceed,
    };
    let wire = result.wire();
    assert_eq!(wire, format!("LABELS-LINES\t3\n{forged}\n{DONE}\n"));
}

#[test]
fn a_release_with_a_lower_case_hold_still_strips() {
    // `without_blocked` is whole-line and untrimmed, as `grep -vx` was.
    assert_eq!(without_blocked("loom:blocked\nloom:pr"), "loom:pr");
    assert_eq!(without_blocked("loom:pr"), "loom:pr");
    assert_eq!(without_blocked(""), "");
    assert_eq!(without_blocked("loom:blocked"), "");
    assert_eq!(without_blocked(" loom:blocked\nloom:blockeds"), " loom:blocked\nloom:blockeds");
    assert_eq!(without_blocked("a\n\nb"), "a\n\nb");
}

#[test]
fn the_refusal_payload_is_verbatim_and_the_done_terminator_has_none() {
    let host = FakeHost::new();
    let result = run(&inputs("loom:other"), &host);
    let wire = result.wire();
    let Outcome::Blocked(msg) = result.outcome else {
        panic!("expected a block")
    };
    assert_eq!(wire, format!("{BLOCK}\n{msg}\n"));
    assert!(run(&inputs("loom:pr"), &FakeHost::new())
        .wire()
        .ends_with(&format!("{DONE}\n")));
}
