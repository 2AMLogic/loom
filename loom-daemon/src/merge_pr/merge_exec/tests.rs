use std::cell::RefCell;

use super::*;

struct FakeHost {
    merges: RefCell<Vec<MergeCallResult>>,
    gets: RefCell<Vec<String>>,
    sleeps: RefCell<Vec<u64>>,
    merge_calls: RefCell<Vec<(String, String, String, String)>>,
    updates: RefCell<Vec<Result<(), UpdateBranchError>>>,
    update_calls: RefCell<Vec<(String, String, String, String)>>,
}

impl FakeHost {
    fn new(merges: Vec<MergeCallResult>, gets: Vec<&str>) -> Self {
        Self {
            merges: RefCell::new(merges),
            gets: RefCell::new(gets.into_iter().map(String::from).collect()),
            sleeps: RefCell::new(Vec::new()),
            merge_calls: RefCell::new(Vec::new()),
            updates: RefCell::new(Vec::new()),
            update_calls: RefCell::new(Vec::new()),
        }
    }

    /// Queue what the pinned branch update answers, in order; an exhausted queue
    /// accepts.
    fn with_updates(self, results: Vec<Result<(), UpdateBranchError>>) -> Self {
        *self.updates.borrow_mut() = results;
        self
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

    fn update_branch(
        &self,
        repo: &str,
        pr_number: &str,
        head_repo: &str,
        expected_head_sha: &str,
    ) -> Result<(), UpdateBranchError> {
        self.update_calls.borrow_mut().push((
            repo.to_string(),
            pr_number.to_string(),
            head_repo.to_string(),
            expected_head_sha.to_string(),
        ));
        let mut q = self.updates.borrow_mut();
        if q.is_empty() {
            Ok(())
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

/// The strict-base refusal as the 2AMLogic fleet incident recorded it
/// (2AMLogic/sky130-gcedram#341) — the same fixture as `response`'s tests.
const STRICT_BASE_REFUSAL: &[u8] =
    b"405 Repository rule violations found\n\n4 of 4 required status checks are expected.";

const GATED_HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BEHIND_JSON: &str = r#"{"merged":false,"mergeable_state":"behind","head":{"repo":{"full_name":"owner/repo"},"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}"#;
const NEW_HEAD_JSON: &str = r#"{"merged":false,"mergeable_state":"blocked","head":{"repo":{"full_name":"owner/repo"},"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#;

fn strict_inputs() -> Inputs {
    Inputs::new("owner/repo", "42", GATED_HEAD, "squash")
}

/// #17231: strict base, BEHIND head. ONE update pinned to the gated head, the
/// head re-read, exit 5 — and never a second merge call.
#[test]
fn strict_base_refusal_updates_the_branch_once_and_holds_exit_5() {
    let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![BEHIND_JSON, NEW_HEAD_JSON])
        .with_updates(vec![Ok(())]);
    let res = execute(&strict_inputs(), &host);
    assert_eq!(res.exit_code(), 5);
    assert_eq!(host.merge_calls.borrow().len(), 1);
    assert_eq!(
        *host.update_calls.borrow(),
        [(
            "owner/repo".to_string(),
            "42".to_string(),
            "owner/repo".to_string(),
            GATED_HEAD.to_string()
        )]
    );
    assert!(host.sleeps.borrow().is_empty(), "the first re-read already saw the new head");
    let Outcome::StrictBaseUpdated { warning } = &res.outcome else {
        panic!("expected StrictBaseUpdated, got {:?}", res.outcome);
    };
    let warning = String::from_utf8_lossy(warning);
    assert!(
        warning.starts_with(
            "Merge held: PR #42 is behind its base branch, which requires branches to be up to date \
             (strict required status checks, #17231): the forge refused the merge with: "
        ),
        "{warning}"
    );
    assert!(warning.contains("4 of 4 required status checks are expected."), "{warning}");
    assert!(
        warning.contains("Branch updated from base once: head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -> bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb."),
        "{warning}"
    );
    let wire = String::from_utf8(res.render_wire()).unwrap();
    assert!(wire.starts_with("LOOM-MERGE-EXEC HOLD\n"), "{wire}");
}

/// The forge answers 202 and merges asynchronously: the re-read is bounded,
/// and a head that has not moved yet is reported as such — still exit 5, so
/// the next pass reads the new head. Never a second update.
#[test]
fn strict_base_reread_is_bounded_when_the_head_has_not_moved_yet() {
    let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![BEHIND_JSON; 6])
        .with_updates(vec![Ok(())]);
    let res = execute(&strict_inputs(), &host);
    assert_eq!(res.exit_code(), 5);
    assert_eq!(host.update_calls.borrow().len(), 1);
    assert_eq!(*host.sleeps.borrow(), vec![2, 2, 2, 2]);
    let Outcome::StrictBaseUpdated { warning } = &res.outcome else {
        panic!("expected StrictBaseUpdated, got {:?}", res.outcome);
    };
    let warning = String::from_utf8_lossy(warning);
    assert!(warning.contains("the new head was not observed after 5 reads"), "{warning}");
}

/// A refused update is the one strict outcome that must NOT re-queue: exit 1,
/// naming the remedy, so the stall reaches a human.
#[test]
fn strict_base_refused_update_exits_1_and_names_the_remedy() {
    let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![BEHIND_JSON, BEHIND_JSON])
        .with_updates(vec![Err(UpdateBranchError::Failed(
            b"HTTP 422: pull request branch is already up to date".to_vec(),
        ))]);
    let res = execute(&strict_inputs(), &host);
    assert_eq!(res.exit_code(), 1);
    assert_eq!(host.update_calls.borrow().len(), 1);
    let Outcome::Failed { message } = &res.outcome else {
        panic!("expected Failed, got {:?}", res.outcome);
    };
    let message = String::from_utf8_lossy(message);
    assert!(
        message.starts_with(
            "Merge blocked: PR #42 is behind its base branch and the branch update was refused"
        ),
        "{message}"
    );
    assert!(
        message.contains(
            "the branch update was refused: HTTP 422: pull request branch is already up to date"
        ),
        "{message}"
    );
    assert!(message.contains("gh pr update-branch 42"), "{message}");
}

#[test]
fn strict_base_requires_both_a_gated_head_and_verifiable_head_metadata() {
    for (pin, snapshot) in [
        ("", BEHIND_JSON.to_string()),
        ("abc123", BEHIND_JSON.to_string()),
        (GATED_HEAD, BEHIND_JSON.replace(r#""repo":{"full_name":"owner/repo"},"#, "")),
        (GATED_HEAD, BEHIND_JSON.replace(r#"{"full_name":"owner/repo"}"#, "null")),
        (GATED_HEAD, BEHIND_JSON.replace("owner/repo", "")),
        (GATED_HEAD, BEHIND_JSON.replace("owner/repo", "../repo")),
        (GATED_HEAD, BEHIND_JSON.replace(GATED_HEAD, "")),
    ] {
        let inputs = Inputs::new("owner/repo", "42", pin, "squash");
        let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![&snapshot]);
        assert_eq!(execute(&inputs, &host).exit_code(), 1, "{snapshot}");
        assert!(host.update_calls.borrow().is_empty());
    }
}

#[test]
fn strict_base_passes_the_forks_repository_to_the_write_gate() {
    let snapshot = BEHIND_JSON.replace("owner/repo", "fork/project");
    let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![&snapshot, &snapshot])
        .with_updates(vec![Err(UpdateBranchError::Failed(
            b"head outside write scope".to_vec(),
        ))]);
    let res = execute(&strict_inputs(), &host);
    assert_eq!(res.exit_code(), 1);
    assert_eq!(
        *host.update_calls.borrow(),
        [("owner/repo".into(), "42".into(), "fork/project".into(), GATED_HEAD.into())]
    );
}

#[test]
fn strict_base_reports_the_head_that_moved_before_or_during_the_update() {
    let new_head = json_head_sha(NEW_HEAD_JSON);
    let already_moved = BEHIND_JSON.replace(GATED_HEAD, &new_head);
    for (snapshot, expected_updates) in [(already_moved.as_str(), 0), (BEHIND_JSON, 1)] {
        let host =
            FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![snapshot, NEW_HEAD_JSON])
                .with_updates(vec![Err(UpdateBranchError::Failed(
                    b"HTTP 422: head changed".to_vec(),
                ))]);
        let res = execute(&strict_inputs(), &host);
        assert_eq!(res.exit_code(), 3);
        let Outcome::HeadMoved {
            stale_sha,
            current_sha,
            ..
        } = res.outcome
        else {
            panic!("expected moved head");
        };
        assert_eq!(stale_sha, GATED_HEAD);
        assert_eq!(current_sha, new_head);
        assert_eq!(host.update_calls.borrow().len(), expected_updates);
        assert!(host.sleeps.borrow().is_empty());
    }
}

#[test]
fn strict_base_keeps_the_update_error_when_the_head_reread_fails() {
    let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![BEHIND_JSON, "{}"])
        .with_updates(vec![Err(UpdateBranchError::Failed(
            b"HTTP 403: forbidden".to_vec(),
        ))]);
    let res = execute(&strict_inputs(), &host);
    assert_eq!(res.exit_code(), 1);
    let wire = String::from_utf8(res.render_wire()).unwrap();
    assert!(wire.contains("HTTP 403: forbidden"));
    assert!(!wire.contains("head did not move"));
}

/// #12063's rule stands wherever the base is not strict: the same refusal
/// text on a head GitHub does not report `behind` is the plain hold — exit 5,
/// and no update push at all.
#[test]
fn required_check_refusal_on_a_non_strict_base_holds_without_any_update() {
    for state in ["clean", "blocked", "unstable", ""] {
        let pr_json = if state.is_empty() {
            r#"{"merged":false}"#.to_string()
        } else {
            format!(r#"{{"merged":false,"mergeable_state":"{state}"}}"#)
        };
        let host = FakeHost::new(vec![err_call(STRICT_BASE_REFUSAL)], vec![pr_json.as_str()]);
        let res = execute(&default_inputs(), &host);
        assert_eq!(res.exit_code(), 5, "{state}");
        assert!(host.update_calls.borrow().is_empty(), "{state}: no update on a non-strict base");
        assert_eq!(host.merge_calls.borrow().len(), 1, "{state}");
        assert!(matches!(res.outcome, Outcome::HeldRequiredCheck { .. }), "{state}");
    }
}

/// The regression the issue names: a PR that is behind its base in git terms
/// merges as it is on a non-strict repo — no refusal, and no update push.
#[test]
fn a_behind_pr_on_a_non_strict_base_merges_without_any_update_push() {
    let host = FakeHost::new(
        vec![ok_call()],
        vec![r#"{"merged":true,"merged_at":"2026-12-07T10:00:00Z","mergeable_state":"clean"}"#],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 0);
    assert_eq!(host.merge_calls.borrow().len(), 1);
    assert!(host.update_calls.borrow().is_empty());
}

/// The dangerous direction: a head that moved past the approved SHA is exit 3
/// even when the body also carries the required-check text and the state says
/// `behind`.
#[test]
fn a_head_mismatch_is_never_answered_with_a_branch_update() {
    let host = FakeHost::new(
        vec![err_call(
            b"Head branch was modified. Review and try the merge again. (HTTP 409)\n4 of 4 required status checks are expected.",
        )],
        vec![BEHIND_JSON, NEW_HEAD_JSON],
    );
    let res = execute(&default_inputs(), &host);
    assert_eq!(res.exit_code(), 3);
    assert!(host.update_calls.borrow().is_empty());
}

/// #17578: the merge asks the captain for its permit before the first forge
/// write, as a verdict (the last to wait).
mod write_permit {
    use super::*;
    use crate::fleet_dispatch::write_permit::{Answer, Permit, Settled};
    use std::cell::RefCell;

    /// A host whose captain's answer is fixed, recording what it was asked
    /// to settle.
    struct Gated<'a> {
        inner: &'a FakeHost,
        answer: Answer,
        asks: Cell<usize>,
        settled: RefCell<Vec<(String, Settled)>>,
    }

    impl Gated<'_> {
        fn new(inner: &FakeHost, answer: Answer) -> Gated<'_> {
            Gated {
                inner,
                answer,
                asks: Cell::new(0),
                settled: RefCell::new(Vec::new()),
            }
        }
    }

    use std::cell::Cell;

    impl Host for Gated<'_> {
        fn merge_pr(
            &self,
            repo: &str,
            pr_number: &str,
            expected_head_sha: &str,
            merge_method: &str,
        ) -> MergeCallResult {
            self.inner
                .merge_pr(repo, pr_number, expected_head_sha, merge_method)
        }

        fn get_pr_nocache(&self, repo: &str, pr_number: &str) -> String {
            self.inner.get_pr_nocache(repo, pr_number)
        }

        fn update_branch(
            &self,
            repo: &str,
            pr_number: &str,
            head_repo: &str,
            expected_head_sha: &str,
        ) -> Result<(), UpdateBranchError> {
            self.inner
                .update_branch(repo, pr_number, head_repo, expected_head_sha)
        }

        fn sleep_secs(&self, secs: u64) {
            self.inner.sleep_secs(secs);
        }

        fn write_permit(&self) -> Option<Answer> {
            self.asks.set(self.asks.get() + 1);
            Some(self.answer.clone())
        }

        fn settle_write_permit(&self, permit: &Permit, settled: Settled) {
            self.settled.borrow_mut().push((permit.id.clone(), settled));
        }
    }

    fn wait(reason: &str) -> Answer {
        Answer::Wait {
            reason: reason.into(),
            retry_after_s: Some(30),
        }
    }

    fn grant() -> Answer {
        Answer::Granted {
            permit: Some(Permit::new("http://captain", "w-3")),
        }
    }

    fn merged() -> FakeHost {
        FakeHost::new(
            vec![MergeCallResult {
                success: true,
                response: Vec::new(),
            }],
            vec![r#"{"merged":true,"merged_at":"2026-12-22T03:00:00Z"}"#],
        )
    }

    /// Held or queued: no forge write, the `HOLD` sentinel and exit 5 — the
    /// caller re-queues on a later pass — and the captain is asked once, as
    /// a verdict, with nothing to settle.
    #[test]
    fn a_held_merge_writes_nothing_and_holds() {
        for reason in ["write_held", "write_queued"] {
            let inner = merged();
            let gated = Gated::new(&inner, wait(reason));
            let result = execute(&Inputs::new("o/r", "7", "abc", "squash"), &gated);
            assert!(matches!(result.outcome, Outcome::WriteDeferred { .. }), "{reason}");
            assert_eq!(result.exit_code(), EXIT_REQUIRED_CHECK_HOLD);
            let wire = String::from_utf8(result.render_wire()).unwrap();
            assert!(wire.contains("LOOM-MERGE-EXEC HOLD\n"), "{wire}");
            assert!(wire.contains(reason), "{wire}");
            assert!(wire.contains("retry after 30s"), "{wire}");
            assert!(inner.merge_calls.borrow().is_empty(), "no merge was sent");
            assert_eq!(inner.gets.borrow().len(), 1, "and no read either");
            assert_eq!(gated.asks.get(), 1);
            assert!(gated.settled.borrow().is_empty());
        }
    }

    /// Granted and merged: the permit is released once, after the merge.
    #[test]
    fn a_granted_merge_is_released_once_it_lands() {
        let inner = merged();
        let gated = Gated::new(&inner, grant());
        let result = execute(&Inputs::new("o/r", "7", "abc", "squash"), &gated);
        assert!(matches!(result.outcome, Outcome::Merged { .. }));
        assert_eq!(inner.merge_calls.borrow().len(), 1);
        assert_eq!(*gated.settled.borrow(), vec![("w-3".to_string(), Settled::Landed)]);
    }

    /// A granted merge GitHub refuses as content creation reports the
    /// refusal with its `Retry-After`: the fleet hold arms. An unrelated
    /// refusal releases the permit and keeps its ordinary failure.
    #[test]
    fn a_blocked_merge_reports_the_block_and_an_ordinary_one_does_not() {
        let block = "gh: You have exceeded a secondary rate limit and have been temporarily \
                     blocked from content creation. Please wait a few minutes before you try \
                     again. (HTTP 403; retry-after: 90)";
        let refused = |response: &str| {
            FakeHost::new(
                vec![MergeCallResult {
                    success: false,
                    response: response.as_bytes().to_vec(),
                }],
                vec![
                    r#"{"merged":false,"state":"open"}"#,
                    r#"{"head":{"sha":"abc"}}"#,
                ],
            )
        };
        let inner = refused(block);
        let gated = Gated::new(&inner, grant());
        let result = execute(&Inputs::new("o/r", "7", "abc", "squash"), &gated);
        assert!(matches!(result.outcome, Outcome::Failed { .. }));
        assert_eq!(
            *gated.settled.borrow(),
            vec![(
                "w-3".to_string(),
                Settled::Blocked {
                    retry_after_s: Some(90)
                }
            )]
        );

        let inner = refused("HTTP 405: Pull Request is not mergeable");
        let gated = Gated::new(&inner, grant());
        let result = execute(&Inputs::new("o/r", "7", "abc", "squash"), &gated);
        assert!(matches!(result.outcome, Outcome::Failed { .. }));
        assert_eq!(*gated.settled.borrow(), vec![("w-3".to_string(), Settled::Landed)]);
    }

    /// Fleet mode off, a fail-open, or a host that asks nothing (every
    /// test host before #17578): the merge goes as it did.
    #[test]
    fn an_ungated_merge_goes_as_it_did() {
        let inner = merged();
        let result = execute(&Inputs::new("o/r", "7", "abc", "squash"), &inner);
        assert!(matches!(result.outcome, Outcome::Merged { .. }));
        for answer in [
            Answer::Off,
            Answer::FailOpen {
                reason: "transport".into(),
            },
            Answer::Granted { permit: None },
        ] {
            let inner = merged();
            let gated = Gated::new(&inner, answer);
            let result = execute(&Inputs::new("o/r", "7", "abc", "squash"), &gated);
            assert!(matches!(result.outcome, Outcome::Merged { .. }));
            assert!(gated.settled.borrow().is_empty(), "nothing to answer");
        }
    }
}

#[test]
fn base_change_during_backoff_needs_a_new_file_decision() {
    let mut inputs = default_inputs();
    inputs.checked_base = Some(("main".into(), "abc".into()));
    let original = r#"{"base":{"ref":"main","sha":"abc"}}"#;
    for changed in [
        r#"{"base":{"ref":"other","sha":"abc"}}"#,
        r#"{"base":{"ref":"main","sha":"def"}}"#,
        "{}",
    ] {
        let host = FakeHost::new(
            vec![err_call(b"Base branch was modified")],
            vec![original, original, changed],
        );
        let result = execute(&inputs, &host);
        assert!(matches!(result.outcome, Outcome::ComparisonChanged { .. }), "{result:?}");
        assert_eq!(host.merge_calls.borrow().len(), 1);
    }
}
