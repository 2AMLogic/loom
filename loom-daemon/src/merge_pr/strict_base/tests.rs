use std::cell::RefCell;

use super::*;
use crate::merge_pr::merge_exec::MergeCallResult;

const GATED: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";

struct RecordingHost {
    update: Result<(), Vec<u8>>,
    update_calls: RefCell<Vec<(String, String, String)>>,
    gets: RefCell<Vec<String>>,
    reads: RefCell<usize>,
    sleeps: RefCell<Vec<u64>>,
}

impl RecordingHost {
    fn new(update: Result<(), Vec<u8>>, gets: Vec<&str>) -> Self {
        Self {
            update,
            update_calls: RefCell::new(Vec::new()),
            gets: RefCell::new(gets.into_iter().map(String::from).collect()),
            reads: RefCell::new(0),
            sleeps: RefCell::new(Vec::new()),
        }
    }
}

impl Host for RecordingHost {
    fn merge_pr(
        &self,
        _repo: &str,
        _pr_number: &str,
        _expected_head_sha: &str,
        _merge_method: &str,
    ) -> MergeCallResult {
        panic!("recover never calls the merge API");
    }

    fn get_pr_nocache(&self, _repo: &str, _pr_number: &str) -> String {
        *self.reads.borrow_mut() += 1;
        let mut q = self.gets.borrow_mut();
        if q.is_empty() {
            "{}".to_string()
        } else {
            q.remove(0)
        }
    }

    fn update_branch(
        &self,
        repo: &str,
        pr_number: &str,
        expected_head_sha: &str,
    ) -> Result<(), Vec<u8>> {
        self.update_calls.borrow_mut().push((
            repo.to_string(),
            pr_number.to_string(),
            expected_head_sha.to_string(),
        ));
        self.update.clone()
    }

    fn sleep_secs(&self, secs: u64) {
        self.sleeps.borrow_mut().push(secs);
    }
}

const OLD_HEAD: &str =
    r#"{"merged":false,"head":{"sha":"aaaa1111bbbb2222cccc3333dddd4444eeee5555"}}"#;
const NEW_HEAD: &str =
    r#"{"merged":false,"head":{"sha":"ffff9999eeee8888dddd7777cccc6666bbbb5555"}}"#;

#[test]
fn an_accepted_update_is_pinned_to_the_gated_head_and_stops_at_the_new_head() {
    let host = RecordingHost::new(Ok(()), vec![OLD_HEAD, NEW_HEAD, "{}"]);
    assert_eq!(
        recover(&host, "owner/repo", "42", GATED),
        Recovery::Updated(Updated {
            gated_head: GATED.to_string(),
            new_head: Some("ffff9999eeee8888dddd7777cccc6666bbbb5555".to_string()),
        })
    );
    assert_eq!(
        *host.update_calls.borrow(),
        [("owner/repo".to_string(), "42".to_string(), GATED.to_string())]
    );
    assert_eq!(*host.reads.borrow(), 2, "one read per poll, none past the new head");
    assert_eq!(*host.sleeps.borrow(), vec![2]);
}

#[test]
fn a_head_that_never_moves_costs_exactly_rereads_reads_and_no_more() {
    let host = RecordingHost::new(Ok(()), vec![]);
    assert_eq!(
        recover(&host, "owner/repo", "42", GATED),
        Recovery::Updated(Updated {
            gated_head: GATED.to_string(),
            new_head: None,
        })
    );
    assert_eq!(*host.reads.borrow(), REREADS);
    assert_eq!(
        *host.sleeps.borrow(),
        vec![REREAD_DELAY_SECS; REREADS - 1],
        "the first read is immediate; every later one waits"
    );
    assert_eq!(host.update_calls.borrow().len(), 1, "one update, never a retry");
}

#[test]
fn a_refused_update_reads_nothing_and_carries_the_diagnostic_verbatim() {
    let host = RecordingHost::new(Err(b"HTTP 422: merge conflict\n".to_vec()), vec![NEW_HEAD]);
    assert_eq!(
        recover(&host, "owner/repo", "42", GATED),
        Recovery::UpdateFailed {
            diagnostic: b"HTTP 422: merge conflict\n".to_vec()
        }
    );
    assert_eq!(*host.reads.borrow(), 0, "nothing to re-read: the head did not move");
    assert!(host.sleeps.borrow().is_empty());
}

#[test]
fn the_hold_warning_quotes_the_refusal_and_names_both_heads() {
    let response =
        b"405 Repository rule violations found\n\n4 of 4 required status checks are expected.";
    let updated = Updated {
        gated_head: "abc".to_string(),
        new_head: Some("def".to_string()),
    };
    let warning = updated_warning("42", response, &updated);
    let warning = String::from_utf8(warning).unwrap();
    assert_eq!(
        warning,
        "Merge held: PR #42 is behind its base branch, which requires branches to be up to date \
         (strict required status checks, #17231): the forge refused the merge with: \
         405 Repository rule violations found\n\n4 of 4 required status checks are expected. \
         Branch updated from base once: head abc -> def. Nothing was merged; re-attempt once the \
         new head's required checks report."
    );
}

#[test]
fn the_hold_warning_says_so_when_the_new_head_was_not_observed() {
    let updated = Updated {
        gated_head: "abc".to_string(),
        new_head: None,
    };
    let warning = updated_warning("42", b"", &updated);
    let warning = String::from_utf8(warning).unwrap();
    assert!(warning.contains("Branch update accepted"), "{warning}");
    assert!(warning.contains("the head still read abc after 5 re-reads"), "{warning}");
    assert!(!warning.contains("->"), "{warning}");
}

#[test]
fn the_refusal_after_a_failed_update_is_loud_and_actionable() {
    let message = update_failed_message("42", b"refused", b"HTTP 403: forbidden\n");
    let message = String::from_utf8(message).unwrap();
    assert!(
        message.starts_with("Merge blocked: PR #42 is behind its base branch, which requires branches to be up to date"),
        "{message}"
    );
    assert!(
        message.contains("the branch update was refused: HTTP 403: forbidden\n The forge had refused the merge with: refused "),
        "{message}"
    );
    assert!(message.contains("`gh pr update-branch 42`"), "{message}");
    assert!(message.contains("Nothing was merged and the head did not move"), "{message}");
}

#[test]
fn the_refusal_snippet_is_cut_at_300_characters() {
    let long = format!("Required status check {}", "x".repeat(400));
    let updated = Updated {
        gated_head: "abc".to_string(),
        new_head: None,
    };
    let warning = updated_warning("42", long.as_bytes(), &updated);
    let head = "Merge held: PR #42 is behind its base branch, which requires branches to be up to date (strict required status checks, #17231): the forge refused the merge with: ";
    let quoted = &warning[head.len()..head.len() + 300];
    assert_eq!(quoted.len(), 300);
    assert!(quoted.starts_with(b"Required status check xxx"), "{quoted:?}");
}
