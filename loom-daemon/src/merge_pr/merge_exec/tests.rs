use std::cell::RefCell;

use super::*;

struct FakeHost {
    merges: RefCell<Vec<MergeCallResult>>,
    gets: RefCell<Vec<String>>,
    sleeps: RefCell<Vec<u64>>,
    merge_calls: RefCell<Vec<(String, String, String, String)>>,
}

impl FakeHost {
    fn new(merges: Vec<MergeCallResult>, gets: Vec<&str>) -> Self {
        Self {
            merges: RefCell::new(merges),
            gets: RefCell::new(gets.into_iter().map(String::from).collect()),
            sleeps: RefCell::new(Vec::new()),
            merge_calls: RefCell::new(Vec::new()),
        }
    }
}

impl Host for FakeHost {
    fn merge_pr(
        &self,
        repo: &str,
        pr_number: &str,
        expected_head_sha: &str,
        merge_method: &str,
    ) -> MergeCallResult {
        self.merge_calls.borrow_mut().push((
            repo.to_string(),
            pr_number.to_string(),
            expected_head_sha.to_string(),
            merge_method.to_string(),
        ));
        let mut q = self.merges.borrow_mut();
        if q.is_empty() {
            MergeCallResult {
                success: true,
                response: Vec::new(),
            }
        } else {
            q.remove(0)
        }
    }

    fn get_pr_nocache(&self, _repo: &str, _pr_number: &str) -> String {
        let mut q = self.gets.borrow_mut();
        if q.is_empty() {
            "{}".to_string()
        } else {
            q.remove(0)
        }
    }

    fn sleep_secs(&self, secs: u64) {
        self.sleeps.borrow_mut().push(secs);
    }
}

fn ok_call() -> MergeCallResult {
    MergeCallResult {
        success: true,
        response: Vec::new(),
    }
}

fn err_call(body: &[u8]) -> MergeCallResult {
    MergeCallResult {
        success: false,
        response: body.to_vec(),
    }
}

fn default_inputs() -> Inputs {
    Inputs::new("owner/repo", "42", "abc123", "squash")
}

#[test]
fn required_status_check_pattern_matches_exact_ascii_cases() {
    assert!(is_required_status_check_response(b"Required status check \"ci\" is expected"));
    assert!(is_required_status_check_response(b"1 required status check pending"));
    assert!(is_required_status_check_response(b"\xff\xfe Required status check failed \xc3"));
    assert!(!is_required_status_check_response(b"REQUIRED STATUS CHECK"));
    assert!(is_required_status_check_response(b"Required status checks?"));
    assert!(!is_required_status_check_response(b"Required status-check"));
    assert!(!is_required_status_check_response(b"status check"));
    assert!(!is_required_status_check_response(b""));
}

#[test]
fn json_extractors_match_jq_semantics() {
    assert!(json_is_merged(r#"{"merged":true}"#).unwrap());
    assert!(json_is_merged(r#"{"merged":"true"}"#).unwrap());
    assert!(!json_is_merged(r#"{"merged":false}"#).unwrap());
    assert!(!json_is_merged(r#"{"merged":null}"#).unwrap());
    assert!(!json_is_merged("{}").unwrap());
    assert!(json_is_merged("not json").is_err());

    assert_eq!(json_head_sha(r#"{"head":{"sha":"deadbeef"}}"#), "deadbeef");
    assert_eq!(json_head_sha(r#"{"head":{}}"#), "");
    assert_eq!(json_head_sha("not json"), "");

    assert_eq!(
        json_merged_at(r#"{"merged":true,"merged_at":"2026-12-02T00:00:00Z"}"#),
        "2026-12-02T00:00:00Z"
    );
    assert_eq!(json_merged_at(r#"{"merged":true}"#), "");
}

#[test]
fn immediate_merge_emits_merged_at_and_success_and_exit_0() {
    let host = FakeHost::new(
        vec![ok_call()],
        vec![r#"{"merged":true,"merged_at":"2026-12-02T10:00:00Z"}"#],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 0);
    assert_eq!(
        res.outcome,
        Outcome::Merged {
            merged_at: "2026-12-02T10:00:00Z".to_string()
        }
    );
    assert!(host.sleeps.borrow().is_empty());
    assert_eq!(host.merge_calls.borrow().len(), 1);
    assert_eq!(
        host.merge_calls.borrow()[0],
        (
            "owner/repo".to_string(),
            "42".to_string(),
            "abc123".to_string(),
            "squash".to_string()
        )
    );
    let wire = String::from_utf8(res.render_wire()).unwrap();
    assert!(wire.contains("MERGED_AT\t2026-12-02T10:00:00Z\n"));
    assert!(wire.contains("SUCCESS\tPR #42 merged successfully\n"));
    assert!(wire.ends_with("LOOM-MERGE-EXEC DONE\n"));
}

#[test]
fn verify_merge_retries_once_after_two_seconds() {
    let host = FakeHost::new(
        vec![ok_call()],
        vec![
            "{}",
            r#"{"merged":true,"merged_at":"2026-12-02T10:00:02Z"}"#,
        ],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 0);
    assert_eq!(*host.sleeps.borrow(), vec![2]);
}

#[test]
fn verify_merge_fails_when_still_unmerged_after_retry() {
    let host = FakeHost::new(vec![ok_call()], vec!["{}", r#"{"merged":false}"#]);
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 1);
    assert_eq!(*host.sleeps.borrow(), vec![2]);
    assert_eq!(
        res.outcome,
        Outcome::Failed {
            message: b"Merge API call returned but PR #42 is not merged".to_vec()
        }
    );
}

#[test]
fn head_mismatch_never_retries_and_exits_3_with_both_shas() {
    let host = FakeHost::new(
        vec![err_call(
            b"Head branch was modified. Base branch was modified.",
        )],
        vec![r#"{"merged":false}"#, r#"{"head":{"sha":"newsha999"}}"#],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 3);
    assert_eq!(host.merge_calls.borrow().len(), 1);
    assert!(host.sleeps.borrow().is_empty());
    assert_eq!(
        res.outcome,
        Outcome::HeadMoved {
            stale_sha: "abc123".to_string(),
            current_sha: "newsha999".to_string(),
            message: b"PR #42: Head branch was modified. Base branch was modified.".to_vec(),
        }
    );
    let wire = String::from_utf8(res.render_wire()).unwrap();
    assert!(wire.starts_with("LOOM-MERGE-EXEC HEAD-MOVED|abc123|newsha999\n"));
}

#[test]
fn required_status_check_holds_exit_5_and_truncates_at_300_chars() {
    let long = format!("Required status check pending: {}", "a".repeat(400));
    let host = FakeHost::new(vec![err_call(long.as_bytes())], vec![r#"{"merged":false}"#]);
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 5);
    assert_eq!(host.merge_calls.borrow().len(), 1);
    let Outcome::HeldRequiredCheck { warning } = &res.outcome else {
        panic!("expected HeldRequiredCheck");
    };
    let prefix = "Merge held: PR #42 has a required status check the forge has not accepted: ";
    let tail = warning.strip_prefix(prefix.as_bytes()).unwrap();
    assert_eq!(tail.len(), 300);
    let wire = String::from_utf8(res.render_wire()).unwrap();
    assert!(wire.starts_with("LOOM-MERGE-EXEC HOLD\n"));
}

#[test]
fn base_modified_backs_off_5_then_10_then_fails_on_third_attempt() {
    let host = FakeHost::new(
        vec![
            err_call(b"Base branch was modified"),
            err_call(b"Base branch was modified"),
            err_call(b"Base branch was modified"),
        ],
        vec![
            r#"{"merged":false}"#,
            r#"{"merged":false}"#,
            r#"{"merged":false}"#,
        ],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 1);
    assert_eq!(host.merge_calls.borrow().len(), 3);
    assert_eq!(*host.sleeps.borrow(), vec![5, 10]);
    assert_eq!(
        res.outcome,
        Outcome::Failed {
            message: b"Failed to merge PR #42 after 3 attempts: Branch remains behind base branch"
                .to_vec()
        }
    );
}

#[test]
fn await_405_completes_on_recheck_without_second_merge_call() {
    let host = FakeHost::new(
        vec![err_call(b"Merge already in progress (HTTP 405)")],
        vec![
            r#"{"merged":false}"#,
            r#"{"merged":true}"#,
            r#"{"merged":true}"#,
        ],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 0);
    assert_eq!(host.merge_calls.borrow().len(), 1);
    assert_eq!(*host.sleeps.borrow(), vec![5]);
    assert!(res
        .records
        .iter()
        .any(|(l, m)| l == "SUCCESS" && m == "PR #42 merged (concurrent merge completed)"));
}
