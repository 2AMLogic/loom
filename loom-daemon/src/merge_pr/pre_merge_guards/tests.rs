use std::cell::RefCell;
use std::path::Path;

use super::*;

const SHA: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";

/// A host with scripted answers that records every call, so a test can pin
/// which guards ran, in what order, and with what arguments.
struct FakeHost {
    children: Vec<Child>,
    pin: Result<(), PinRefusal>,
    policy: Report,
    scope_block: Option<String>,
    calls: RefCell<Vec<String>>,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            children: Vec::new(),
            pin: Ok(()),
            policy: Report {
                warnings: Vec::new(),
                verdict: PolicyVerdict::Pass,
            },
            scope_block: None,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn with_children(mut self, numbers: &[i64]) -> Self {
        self.children = numbers
            .iter()
            .map(|n| Child {
                number: *n,
                head_ref_name: format!("feature/issue-{n}"),
            })
            .collect();
        self
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl Host for FakeHost {
    fn open_children(&self, repo: &str, branch: &str) -> Vec<Child> {
        self.calls
            .borrow_mut()
            .push(format!("children {repo} {branch}"));
        self.children.clone()
    }

    fn pin_parent_tip(
        &self,
        repo_root: &Path,
        branch: &str,
        head_sha: &str,
    ) -> Result<(), PinRefusal> {
        self.calls
            .borrow_mut()
            .push(format!("pin {} {branch} {head_sha}", repo_root.display()));
        self.pin.clone()
    }

    fn version_policy(&self, inputs: &PolicyInputs<'_>) -> Report {
        self.calls.borrow_mut().push(format!(
            "policy {} {} {} {} dry={}",
            inputs.repo_root.display(),
            inputs.default_branch,
            inputs.branch,
            inputs.head_sha,
            inputs.dry_run
        ));
        self.policy.clone()
    }

    fn workflow_scope_block(&self, repo: &str, pr: &str) -> Option<String> {
        self.calls.borrow_mut().push(format!("scope {repo} {pr}"));
        self.scope_block.clone()
    }
}

fn inputs() -> Inputs {
    Inputs {
        repo: "owner/repo".to_string(),
        pr: "42".to_string(),
        branch: "feature/issue-42".to_string(),
        head_sha: SHA.to_string(),
        repo_root: PathBuf::from("/repo"),
        default_branch: "main".to_string(),
        forge_type: GITHUB.to_string(),
        dry_run: false,
        allow_stacked_children: false,
    }
}

fn child_commands(records: &[Record]) -> String {
    records
        .iter()
        .filter_map(|r| match r {
            Record::WarningLines(t) | Record::Warning(t) => Some(t.as_str()),
            Record::PinWritten => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_clean_pr_runs_the_three_guards_in_the_scripts_order() {
    let host = FakeHost::new();
    let result = run(&inputs(), &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(result.records, Vec::new());
    assert_eq!(result.exit_code(), 0);
    assert_eq!(
        host.calls(),
        vec![
            "children owner/repo feature/issue-42",
            "policy /repo main feature/issue-42 aaaa1111bbbb2222cccc3333dddd4444eeee5555 dry=false",
            "scope owner/repo 42",
        ]
    );
}

#[test]
fn an_unstackable_parent_branch_costs_no_forge_query() {
    let host = FakeHost::new().with_children(&[501]);
    let mut inputs = inputs();
    inputs.branch = "feature/foo".to_string();
    let result = run(&inputs, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(result.records, Vec::new());
    assert_eq!(
        host.calls(),
        vec![
            "policy /repo main feature/foo aaaa1111bbbb2222cccc3333dddd4444eeee5555 dry=false",
            "scope owner/repo 42",
        ]
    );
}

#[test]
fn a_non_github_forge_skips_the_two_github_only_guards() {
    let host = FakeHost::new().with_children(&[501]);
    let mut inputs = inputs();
    inputs.forge_type = "gitea".to_string();
    let result = run(&inputs, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(
        host.calls(),
        vec![
            "policy /repo main feature/issue-42 aaaa1111bbbb2222cccc3333dddd4444eeee5555 dry=false"
        ]
    );
}

#[test]
fn open_children_pin_the_parent_tip_and_name_each_child() {
    let host = FakeHost::new().with_children(&[501, 502]);
    let inputs = inputs();
    let result = run(&inputs, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(
        result.records,
        vec![
            Record::PinWritten,
            Record::WarningLines(pinned_message(&StackedInputs {
                pr_number: "42",
                branch: "feature/issue-42",
                head_sha: SHA,
                children: &host.children,
                allow_stacked_children: false,
                dry_run: false,
            }))
        ]
    );
    let text = child_commands(&result.records);
    assert!(text.contains("reconcile-stack.sh 501 feature/issue-42"), "{text}");
    assert!(text.contains("reconcile-stack.sh 502 feature/issue-42"), "{text}");
    assert!(text.contains("refs/loom/parent/feature/issue-42"), "{text}");
    // The pin is attempted between the child query and the next guard.
    let calls = host.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[1], "pin /repo feature/issue-42 aaaa1111bbbb2222cccc3333dddd4444eeee5555");
    assert!(calls[2].starts_with("policy "), "{calls:?}");
}

#[test]
fn a_tip_that_cannot_be_pinned_blocks_before_the_later_guards() {
    let mut host = FakeHost::new().with_children(&[501]);
    host.pin = Err(PinRefusal::ObjectUnreadable);
    let inputs = inputs();
    let result = run(&inputs, &host);
    assert_eq!(
        result.outcome,
        Outcome::Blocked(blocked_message(&StackedInputs {
            pr_number: "42",
            branch: "feature/issue-42",
            head_sha: SHA,
            children: &host.children,
            allow_stacked_children: false,
            dry_run: false,
        }))
    );
    // The pin was not written, so nothing may claim it was, and nothing later ran.
    assert_eq!(result.records, Vec::new());
    assert_eq!(result.exit_code(), EXIT_BLOCKED);
    assert_eq!(host.calls().len(), 2, "{:?}", host.calls());
}

#[test]
fn an_unsafe_branch_name_is_refused_with_its_own_text() {
    let mut host = FakeHost::new().with_children(&[501]);
    host.pin = Err(PinRefusal::InvalidRef(
        crate::refname::check_refname("--upload-pack=/tmp/x").unwrap_err(),
    ));
    let result = run(&inputs(), &host);
    assert_eq!(
        result.outcome,
        Outcome::Blocked(invalid_ref_message(
            "42",
            &crate::refname::check_refname("--upload-pack=/tmp/x").unwrap_err()
        ))
    );
    assert_eq!(result.records, Vec::new());
}

#[test]
fn allow_stacked_children_warns_once_and_leaves_the_tip_unpinned() {
    let host = FakeHost::new().with_children(&[501]);
    let mut inputs = inputs();
    inputs.allow_stacked_children = true;
    let result = run(&inputs, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(result.records.len(), 1, "{:?}", result.records);
    assert!(matches!(&result.records[0], Record::Warning(_)));
    assert!(child_commands(&result.records).contains("--allow-stacked-children"));
    assert!(!host.calls().iter().any(|c| c.starts_with("pin")), "{:?}", host.calls());
}

#[test]
fn dry_run_reports_the_pin_and_writes_no_ref() {
    let host = FakeHost::new().with_children(&[501]);
    let mut inputs = inputs();
    inputs.dry_run = true;
    let result = run(&inputs, &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(result.records.len(), 1, "{:?}", result.records);
    assert!(matches!(&result.records[0], Record::Warning(_)));
    assert!(child_commands(&result.records).starts_with("[dry-run] 1 open stacked child"));
    assert!(child_commands(&result.records).contains("No ref was written."));
    assert!(!host.calls().iter().any(|c| c.starts_with("pin")), "{:?}", host.calls());
    // --dry-run reaches the guards that take it.
    assert!(
        host.calls()
            .iter()
            .any(|c| c.starts_with("policy ") && c.ends_with("dry=true")),
        "{:?}",
        host.calls()
    );
}

#[test]
fn version_policy_warnings_replay_one_warning_per_line() {
    let mut host = FakeHost::new();
    host.policy = Report {
        warnings: vec!["first\nsecond".to_string(), "trailing:\n".to_string()],
        verdict: PolicyVerdict::Pass,
    };
    let result = run(&inputs(), &host);
    assert_eq!(result.outcome, Outcome::Proceed);
    // A trailing newline is a trailing empty line, as the verb's records were.
    assert_eq!(
        result.records,
        vec![
            Record::Warning("first".to_string()),
            Record::Warning("second".to_string()),
            Record::Warning("trailing:".to_string()),
            Record::Warning(String::new()),
        ]
    );
}

#[test]
fn a_confirmed_version_edit_blocks_with_its_message_intact() {
    let mut host = FakeHost::new();
    host.policy = Report {
        warnings: vec!["a warning first".to_string()],
        verdict: PolicyVerdict::Block("Merge blocked: …\n  indented detail".to_string()),
    };
    let result = run(&inputs(), &host);
    assert_eq!(
        result.outcome,
        Outcome::Blocked("Merge blocked: …\n  indented detail".to_string())
    );
    assert_eq!(result.records, vec![Record::Warning("a warning first".to_string())]);
    assert_eq!(result.exit_code(), EXIT_BLOCKED);
    assert!(!host.calls().iter().any(|c| c.starts_with("scope")), "{:?}", host.calls());
}

#[test]
fn an_invalid_version_policy_ref_blocks_regardless_of_dry_run() {
    let err = crate::refname::check_refname("--upload-pack=/tmp/x").unwrap_err();
    let mut host = FakeHost::new();
    host.policy = Report {
        warnings: Vec::new(),
        verdict: PolicyVerdict::InvalidRef(err.clone()),
    };
    let mut inputs = inputs();
    inputs.dry_run = true;
    let result = run(&inputs, &host);
    assert_eq!(
        result.outcome,
        Outcome::Blocked(version_policy::invalid_ref_message("42", &err))
    );
    assert_eq!(result.records, Vec::new());
}

#[test]
fn a_workflow_scope_refusal_blocks_and_dry_run_only_reports_it() {
    let refusal = "Merge refused: PR #42 changes .github/workflows/ but the active gh token lacks the 'workflow' scope";
    let mut host = FakeHost::new();
    host.scope_block = Some(refusal.to_string());
    let result = run(&inputs(), &host);
    assert_eq!(result.outcome, Outcome::Blocked(refusal.to_string()));
    assert_eq!(result.records, Vec::new());

    let mut dry_host = FakeHost::new();
    dry_host.scope_block = Some(refusal.to_string());
    let mut inputs = inputs();
    inputs.dry_run = true;
    let result = run(&inputs, &dry_host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(
        result.records,
        vec![Record::Warning(format!("[dry-run] Would BLOCK: {refusal}"))]
    );
}

#[test]
fn a_merge_batch_candidate_is_refused_before_any_other_guard() {
    // #17954 / ADR-0029 §8: an approved, green candidate still never lands
    // through the ordinary direct path — only the batch lander may land it.
    let host = FakeHost::new();
    let mut candidate = inputs();
    candidate.branch = "loom/batch/main".to_string();
    let result = run(&candidate, &host);
    let refusal = batch_candidate_message("42", "loom/batch/main");
    assert_eq!(result.outcome, Outcome::Blocked(refusal.clone()));
    assert_eq!(result.records, Vec::new());
    assert_eq!(host.calls(), Vec::<String>::new(), "no forge query is spent on it");
    assert!(refusal.contains("#42") && refusal.contains("loom/batch/main"), "{refusal}");

    // A dry run reports the refusal and keeps going, like every other guard.
    let dry_host = FakeHost::new();
    candidate.dry_run = true;
    let result = run(&candidate, &dry_host);
    assert_eq!(result.outcome, Outcome::Proceed);
    assert_eq!(
        result.records.first(),
        Some(&Record::Warning(format!("[dry-run] Would BLOCK: {refusal}")))
    );

    // A branch that merely resembles the namespace is an ordinary PR.
    for ordinary in ["feature/loom/batch/main", "loom/batch", "loom/batches/main"] {
        let host = FakeHost::new();
        let mut inputs = inputs();
        inputs.branch = ordinary.to_string();
        assert_eq!(run(&inputs, &host).outcome, Outcome::Proceed, "{ordinary}");
    }
}

#[test]
fn the_wire_announces_the_line_count_of_a_multi_line_warning() {
    let result = RunResult {
        records: vec![
            Record::PinWritten,
            Record::WarningLines("a\n\nb".to_string()),
            Record::Warning("x".to_string()),
        ],
        outcome: Outcome::Blocked("m1\nm2".to_string()),
    };
    assert_eq!(
        String::from_utf8(result.render_wire()).unwrap(),
        "PIN-WRITTEN\nWARNING-LINES\t3\na\n\nb\nWARNING\tx\n\
         LOOM-PRE-MERGE-GUARDS BLOCK\nm1\nm2\n"
    );
}

#[test]
fn a_clean_run_ends_in_the_done_terminator() {
    let result = run(&inputs(), &FakeHost::new());
    assert_eq!(String::from_utf8(result.render_wire()).unwrap(), "LOOM-PRE-MERGE-GUARDS DONE\n");
}

#[test]
fn a_terminator_inside_a_multi_line_warning_is_only_payload() {
    // A checker's output is interpolated into a refusal the shell replayed;
    // a line of it that spells a terminator must be consumed by the count
    // the wrapper already read, never parsed as the end of the run.
    let result = RunResult {
        records: vec![Record::WarningLines(
            "LOOM-PRE-MERGE-GUARDS BLOCK\nLOOM-PRE-MERGE-GUARDS DONE".to_string(),
        )],
        outcome: Outcome::Proceed,
    };
    assert_eq!(
        String::from_utf8(result.render_wire()).unwrap(),
        "WARNING-LINES\t2\n\
         LOOM-PRE-MERGE-GUARDS BLOCK\n\
         LOOM-PRE-MERGE-GUARDS DONE\n\
         LOOM-PRE-MERGE-GUARDS DONE\n"
    );
}
