//! Merge-batch selection, construction and verification (#17953, ADR-0029),
//! against fake PR facts and temporary local repositories. No forge.

use super::eligibility::{
    check, ChangedFile, CheckFacts, Comment, Criteria, FileFacts, Ineligible, PrFacts, PullFacts,
};
use super::verify::{verify, Live, Refusal};
use super::*;
use crate::merge_pr::checks_failure::required::Status;
use crate::test_git_helpers::{commit_file, run};

const H: &str = "a111111111111111111111111111111111111111";

// --- Fake facts -----------------------------------------------------------

fn approval(head: &str, verdict: &str) -> Comment {
    Comment {
        body: format!("<!-- loom:verdict-sha sha={head} verdict={verdict} -->"),
        trusted: true,
    }
}

/// Facts under which `number` is eligible at `head`.
fn facts(number: u32, head: &str) -> PrFacts {
    PrFacts {
        number,
        pull: Some(PullFacts {
            open: true,
            draft: false,
            head: head.to_string(),
            head_ref: format!("feature/issue-{number}"),
            base_ref: "main".to_string(),
            same_repository: true,
            queued: Some(false),
            stacked: Some(false),
            labels: vec!["loom:pr".to_string()],
            body: String::new(),
        }),
        comments: Some(vec![approval(head, "approved")]),
        files: Some(FileFacts {
            head: head.to_string(),
            changed_files: Some(1),
            files: vec![ChangedFile {
                path: "src/a.rs".to_string(),
                previous_path: None,
            }],
        }),
        checks: Some(CheckFacts {
            head: head.to_string(),
            required: vec!["ci".to_string()],
            runs: vec![],
            statuses: vec![status("success")],
        }),
        criteria: Some(Criteria {
            head: head.to_string(),
            mergeable: Some(true),
            recency: Some(true),
            merge_risk: Some(true),
            critical_files: Some(true),
            protected_files: Some(true),
            ratification: Some(true),
            release_hold: Some(true),
        }),
        merge_claimed: Some(false),
    }
}

#[test]
fn the_handoffs_own_context_is_only_required_once_it_says_no() {
    use super::eligibility::before_handoff;
    let context = "loom/merge-authorization";
    let required = vec!["ci".to_string(), context.to_string()];
    let reported = |state: &str| {
        vec![Status {
            context: context.to_string(),
            state: state.to_string(),
            created_at: None,
        }]
    };
    // No individual handoff yet: the context says nothing about the PR.
    assert_eq!(before_handoff(required.clone(), &[], &[]), ["ci"]);
    assert_eq!(before_handoff(required.clone(), &[], &reported("pending")), ["ci"]);
    // Refused or revoked, or already granted: it stays as it is.
    for state in ["failure", "error", "success"] {
        assert_eq!(before_handoff(required.clone(), &[], &reported(state)), required, "{state}");
    }
}

fn status(state: &str) -> Status {
    Status {
        context: "ci".to_string(),
        state: state.to_string(),
        created_at: None,
    }
}

fn pull(f: &mut PrFacts) -> &mut PullFacts {
    f.pull.as_mut().unwrap()
}

fn labelled(mut f: PrFacts, label: &str) -> PrFacts {
    pull(&mut f).labels.push(label.to_string());
    f
}

fn verdict_of(edit: impl FnOnce(&mut PrFacts)) -> Result<String, Ineligible> {
    let mut f = facts(1, H);
    edit(&mut f);
    check(&f, "main", None)
}

#[track_caller]
fn excluded(edit: impl FnOnce(&mut PrFacts)) {
    let got = verdict_of(edit);
    assert!(matches!(got, Err(Ineligible::Excluded(_))), "{got:?}");
}

#[track_caller]
fn unknown(edit: impl FnOnce(&mut PrFacts)) {
    let got = verdict_of(edit);
    assert!(matches!(got, Err(Ineligible::Unknown(_))), "{got:?}");
}

// --- Eligibility ----------------------------------------------------------

#[test]
fn complete_facts_are_eligible_at_their_head() {
    assert_eq!(verdict_of(|_| ()), Ok(H.to_string()));
}

#[test]
fn the_pr_object_must_be_open_ready_local_and_unstacked() {
    excluded(|f| pull(f).open = false);
    excluded(|f| pull(f).draft = true);
    excluded(|f| pull(f).base_ref = "release".to_string());
    excluded(|f| pull(f).same_repository = false);
    excluded(|f| pull(f).queued = Some(true));
    excluded(|f| pull(f).stacked = Some(true));
    unknown(|f| pull(f).queued = None);
    unknown(|f| pull(f).stacked = None);
    unknown(|f| pull(f).head = "HEAD".to_string());
    unknown(|f| f.pull = None);
}

#[test]
fn an_existing_candidate_is_never_a_member() {
    excluded(|f| pull(f).head_ref = "loom/batch/main".to_string());
    excluded(|f| pull(f).head_ref = "loom/consolidated/cons-ab12cd34".to_string());
    excluded(|f| {
        pull(f).body = crate::merge_pr::consolidate::mapping_body("cons-1", H, H, &[(2, H)], "r");
    });
}

#[test]
fn every_hold_claim_contradiction_and_repair_label_excludes() {
    for label in [
        "loom:blocked",
        "loom:operator",
        "loom:operator-only",
        "loom:frozen",
        "loom:changes-requested",
        "loom:review-requested",
        "loom:ci-failure",
        "loom:merge-conflict",
        "loom:sequenced",
        "loom:reviewing",
        "loom:treating",
        "loom:building",
        "loom:curating",
        "loom:evaluating",
        "loom:abort",
    ] {
        excluded(|f| pull(f).labels.push(label.to_string()));
    }
}

#[test]
fn approval_needs_the_label_and_a_trusted_current_marker() {
    let other = "b222222222222222222222222222222222222222";
    excluded(|f| pull(f).labels.clear());
    // The label alone is not an approval.
    excluded(|f| f.comments = Some(vec![]));
    excluded(|f| f.comments = Some(vec![approval(other, "approved")]));
    excluded(|f| f.comments.as_mut().unwrap()[0].trusted = false);
    excluded(|f| {
        f.comments
            .as_mut()
            .unwrap()
            .push(approval(H, "changes-requested"));
    });
    unknown(|f| f.comments = None);
    // An untrusted rejection is prose.
    let mut outsider = approval(H, "changes-requested");
    outsider.trusted = false;
    assert!(verdict_of(|f| f.comments.as_mut().unwrap().push(outsider)).is_ok());
}

#[test]
fn required_checks_must_be_green_on_this_head() {
    excluded(|f| f.checks.as_mut().unwrap().statuses = vec![status("failure")]);
    unknown(|f| f.checks.as_mut().unwrap().statuses = vec![status("pending")]);
    unknown(|f| f.checks.as_mut().unwrap().statuses.clear());
    unknown(|f| f.checks.as_mut().unwrap().head = "c".repeat(40));
    unknown(|f| f.checks = None);
}

#[test]
fn workflow_edits_and_incomplete_file_lists_keep_a_pr_out() {
    let file = |path: &str, previous: Option<&str>| ChangedFile {
        path: path.to_string(),
        previous_path: previous.map(str::to_string),
    };
    excluded(|f| {
        f.files.as_mut().unwrap().files = vec![file(".github/workflows/ci.yml", None)];
    });
    // Renamed out of the workflow directory.
    excluded(|f| {
        f.files.as_mut().unwrap().files =
            vec![file("docs/ci.yml", Some(".github/workflows/ci.yml"))];
    });
    unknown(|f| f.files.as_mut().unwrap().changed_files = Some(101));
    unknown(|f| f.files.as_mut().unwrap().changed_files = None);
    unknown(|f| f.files.as_mut().unwrap().head = "c".repeat(40));
    unknown(|f| f.files = None);
}

#[test]
fn every_champion_criterion_must_be_evaluated_and_pass() {
    type Field = fn(&mut Criteria) -> &mut Option<bool>;
    let fields: [Field; 7] = [
        |c| &mut c.mergeable,
        |c| &mut c.recency,
        |c| &mut c.merge_risk,
        |c| &mut c.critical_files,
        |c| &mut c.protected_files,
        |c| &mut c.ratification,
        |c| &mut c.release_hold,
    ];
    for field in fields {
        excluded(|f| *field(f.criteria.as_mut().unwrap()) = Some(false));
        unknown(|f| *field(f.criteria.as_mut().unwrap()) = None);
    }
    unknown(|f| f.criteria.as_mut().unwrap().head = "c".repeat(40));
    unknown(|f| f.criteria = None);
    // A confirmed exclusion outranks a missing fact.
    excluded(|f| {
        f.comments = None;
        f.criteria.as_mut().unwrap().merge_risk = Some(false);
    });
}

// --- Repository fixture ---------------------------------------------------

struct Fixture {
    dir: tempfile::TempDir,
    base: String,
}

fn numbered(lines: usize, word: &str) -> String {
    (0..lines).map(|i| format!("{word} {i}\n")).collect()
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join(".gitattributes"), "stamp merge=ours\n").unwrap();
        std::fs::write(dir.path().join("stamp"), "base\n").unwrap();
        let base = commit_file(dir.path(), "shared.txt", &numbered(20, "line"), "base");
        Self { dir, base }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// A head branched off `from` that writes `file`.
    fn head_from(&self, from: &str, file: &str, content: &str) -> String {
        run(self.path(), &["checkout", "-q", "--detach", from]);
        std::fs::create_dir_all(self.path().join(file).parent().unwrap()).unwrap();
        commit_file(self.path(), file, content, file)
    }

    fn head(&self, file: &str, content: &str) -> String {
        self.head_from(&self.base, file, content)
    }

    /// Three members that touch nothing in common.
    fn disjoint(&self) -> Vec<PrFacts> {
        (1..=3)
            .map(|n| facts(n, &self.head(&format!("f{n}"), "x\n")))
            .collect()
    }

    fn prepare_with(&self, bounds: Bounds, candidates: &[PrFacts]) -> Result<Preparation, String> {
        prepare(
            "git",
            self.path(),
            &Request {
                base: &self.base,
                default_branch: "main",
                bounds,
                identity: Identity {
                    name: "Loom Test".to_string(),
                    email: "loom@example.com".to_string(),
                },
                candidates,
            },
        )
    }

    fn prepare(&self, candidates: &[PrFacts]) -> Preparation {
        self.prepare_with(bounds(2, 8, 1500), candidates).unwrap()
    }

    fn verify(&self, record: &BatchRecord, facts: &[PrFacts]) -> Result<(), Refusal> {
        let live = Live {
            base: &record.base,
            candidate_head: &record.candidate_head,
            default_branch: "main",
        };
        verify("git", self.path(), record, &live, facts)
    }

    /// A prepared three-member batch and the facts it was built from.
    fn batch(&self) -> (BatchRecord, Vec<PrFacts>) {
        let candidates = self.disjoint();
        (prepared(&self.prepare(&candidates)).clone(), candidates)
    }

    fn commit_tree(&self, tree: &str, parents: &[&str]) -> String {
        let mut args = vec!["commit-tree", tree, "-m", "forged"];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        run(self.path(), &args)
    }

    fn rev(&self, rev: &str) -> String {
        run(self.path(), &["rev-parse", rev])
    }
}

fn bounds(min_members: usize, max_members: usize, max_diff_lines: u64) -> Bounds {
    Bounds {
        min_members,
        max_members,
        max_diff_lines,
    }
}

#[track_caller]
fn prepared(p: &Preparation) -> &BatchRecord {
    match &p.outcome {
        Outcome::Prepared(record) => record,
        Outcome::BelowMinimum { .. } => panic!("no batch: {p:?}"),
    }
}

fn numbers(record: &BatchRecord) -> Vec<u32> {
    record.members.iter().map(|m| m.number).collect()
}

fn reason(p: &Preparation, number: u32) -> &SkipReason {
    &p.skipped
        .iter()
        .find(|s| s.number == number)
        .unwrap()
        .reason
}

// --- Selection and bounds -------------------------------------------------

#[test]
fn members_are_taken_by_priority_then_number_whatever_the_input_order() {
    let fx = Fixture::new();
    let mut all: Vec<PrFacts> = (1..=6)
        .map(|n| facts(n, &fx.head(&format!("f{n}"), "x\n")))
        .collect();
    for (number, label) in [
        (6, "loom:very-important"),
        (5, "loom:very-important"),
        (4, "loom:important"),
        (2, "loom:important"),
    ] {
        all[number - 1] = labelled(all[number - 1].clone(), label);
    }
    let expected = vec![5, 6, 2, 4, 1, 3];
    let first = fx.prepare(&all);
    assert_eq!(numbers(prepared(&first)), expected);
    all.reverse();
    all.swap(0, 3);
    let second = fx.prepare(&all);
    assert_eq!(numbers(prepared(&second)), expected);
    assert_eq!(prepared(&first).id, prepared(&second).id);
}

#[test]
fn batch_identity_binds_the_base_and_the_ordered_pins() {
    let id = batch_id(H, [(1, H), (2, H)]);
    assert!(id.starts_with("batch-") && id.len() == 14, "{id}");
    assert_ne!(id, batch_id(H, [(2, H), (1, H)]));
    assert_ne!(id, batch_id(&"b".repeat(40), [(1, H), (2, H)]));
    assert_ne!(id, batch_id(H, [(1, H), (2, &"b".repeat(40))]));
}

#[test]
fn invalid_bounds_and_inputs_refuse_preparation() {
    assert_eq!(Bounds::default(), bounds(3, 8, 1500));
    let fx = Fixture::new();
    let all = fx.disjoint();
    for bad in [
        bounds(1, 8, 10),
        bounds(4, 3, 10),
        bounds(3, 51, 10),
        bounds(3, 8, 0),
    ] {
        assert!(fx.prepare_with(bad, &all).is_err(), "{bad:?}");
    }
    assert!(fx.prepare_with(bounds(3, 50, 10), &all).is_ok());
    let twice = [all[0].clone(), all[0].clone()];
    assert!(fx.prepare_with(Bounds::default(), &twice).is_err());
    let lost = Fixture {
        base: H.to_string(),
        dir: fx.dir,
    };
    assert!(lost.prepare_with(Bounds::default(), &all).is_err());
}

#[test]
fn the_member_bound_and_the_minimum_are_enforced() {
    let fx = Fixture::new();
    let all = fx.disjoint();
    let two = fx.prepare_with(bounds(2, 2, 1500), &all).unwrap();
    assert_eq!(numbers(prepared(&two)), [1, 2]);
    assert_eq!(reason(&two, 3), &SkipReason::MemberBound);

    let few = fx.prepare_with(bounds(4, 8, 1500), &all).unwrap();
    assert_eq!(
        few.outcome,
        Outcome::BelowMinimum {
            accepted: vec![1, 2, 3]
        }
    );
}

#[test]
fn the_line_bound_counts_the_combined_diff_and_later_members_may_fit() {
    let fx = Fixture::new();
    // 3 lines, then 10 (over), then a one-line replacement: 1 added + 1 deleted.
    let replaced = numbered(20, "line").replace("line 7\n", "seven\n");
    let all = [
        facts(1, &fx.head("f1", &numbered(3, "a"))),
        facts(2, &fx.head("f2", &numbered(10, "b"))),
        facts(3, &fx.head("shared.txt", &replaced)),
    ];
    let p = fx.prepare_with(bounds(2, 8, 5), &all).unwrap();
    assert_eq!(numbers(prepared(&p)), [1, 3]);
    assert_eq!(reason(&p, 2), &SkipReason::DiffBound { lines: 13 });
    let under = fx.prepare_with(bounds(2, 8, 4), &all).unwrap();
    assert_eq!(under.outcome, Outcome::BelowMinimum { accepted: vec![1] });
}

#[test]
fn a_workflow_in_the_combined_diff_is_refused_whatever_the_file_facts_say() {
    let fx = Fixture::new();
    let mut all = fx.disjoint();
    all.push(facts(4, &fx.head(".github/workflows/ci.yml", "on: push\n")));
    let p = fx.prepare(&all);
    assert_eq!(
        reason(&p, 4),
        &SkipReason::WorkflowInDiff(".github/workflows/ci.yml".to_string())
    );
    assert_eq!(numbers(prepared(&p)), [1, 2, 3]);
}

#[test]
fn an_ineligible_member_is_reported_and_the_rest_are_built() {
    let fx = Fixture::new();
    let mut all = fx.disjoint();
    all[1].comments = None;
    let p = fx.prepare(&all);
    assert_eq!(numbers(prepared(&p)), [1, 3]);
    assert!(matches!(reason(&p, 2), SkipReason::Ineligible(Ineligible::Unknown(_))));
}

// --- Construction ---------------------------------------------------------

#[test]
fn each_member_is_one_merge_commit_on_the_previous_tip() {
    let fx = Fixture::new();
    let (record, _) = fx.batch();
    let mut previous = fx.base.clone();
    for member in &record.members {
        let line = run(fx.path(), &["rev-list", "--parents", "-n", "1", &member.merge_commit]);
        let parents: Vec<&str> = line.split(' ').skip(1).collect();
        assert_eq!(parents, [previous.as_str(), member.head.as_str()]);
        assert_eq!(member.tree, fx.rev(&format!("{}^{{tree}}", member.merge_commit)));
        previous = member.merge_commit.clone();
    }
    assert_eq!(record.candidate_head, previous);
    let pins = record.members.iter().map(|m| (m.number, m.head.as_str()));
    assert_eq!(record.id, batch_id(&fx.base, pins));
    let json = serde_json::to_string(&record).unwrap();
    assert_eq!(serde_json::from_str::<BatchRecord>(&json).unwrap(), record);
}

#[test]
fn contained_and_duplicate_heads_get_no_merge_commit() {
    let fx = Fixture::new();
    let first = fx.head("f1", "x\n");
    let second = fx.head_from(&first, "f2", "x\n");
    let third = fx.head("f3", "x\n");
    let all = [
        facts(1, &second),
        facts(2, &first),  // an ancestor of #1
        facts(3, &second), // the same head as #1
        facts(4, &fx.base),
        facts(5, &third),
    ];
    let p = fx.prepare(&all);
    assert_eq!(numbers(prepared(&p)), [1, 5]);
    for n in [2, 3, 4] {
        assert_eq!(reason(&p, n), &SkipReason::AlreadyContained, "#{n}");
    }
}

#[test]
fn base_conflicts_batch_conflicts_and_failures_are_told_apart() {
    let mut fx = Fixture::new();
    let old = fx.base.clone();
    let edit = |to: &str| numbered(20, "line").replace("line 3\n", to);
    let stale = fx.head_from(&old, "shared.txt", &edit("stale\n"));
    let first = fx.head_from(&old, "f1", "x\n");
    fx.base = fx.head_from(&old, "shared.txt", &edit("moved\n"));
    let taken = fx.head("new", "one\n");
    let clash = fx.head("new", "two\n");
    let last = fx.head("f5", "x\n");
    let all = [
        facts(1, &first),
        facts(2, &stale),
        facts(3, &taken),
        facts(4, &clash),
        facts(5, &"d".repeat(40)), // no such object
        facts(6, &last),
    ];
    let p = fx.prepare(&all);
    let record = prepared(&p);
    assert_eq!(numbers(record), [1, 3, 6]);
    assert_eq!(
        p.skipped[0],
        Skipped {
            number: 2,
            head: Some(stale),
            reason: SkipReason::BaseConflict {
                base: fx.base.clone()
            },
        }
    );
    assert_eq!(reason(&p, 4), &SkipReason::BatchConflict);
    assert!(matches!(reason(&p, 5), SkipReason::Unavailable(_)), "{p:?}");
    // Nothing of a skipped member is in the candidate.
    assert_eq!(
        *record,
        prepared(&fx.prepare(&[all[0].clone(), all[2].clone(), all[5].clone()]))
            .to_owned()
            .with_commits_of(record)
    );
    // Base conflicts are still reported when there is no batch.
    let alone = fx.prepare(&[all[1].clone()]);
    assert!(matches!(reason(&alone, 2), SkipReason::BaseConflict { .. }));
}

impl BatchRecord {
    /// `self` with `other`'s commit names, which carry a timestamp.
    fn with_commits_of(mut self, other: &BatchRecord) -> BatchRecord {
        for (mine, theirs) in self.members.iter_mut().zip(&other.members) {
            mine.merge_commit.clone_from(&theirs.merge_commit);
        }
        self.candidate_head.clone_from(&other.candidate_head);
        self
    }
}

#[test]
fn a_git_failure_is_unavailable_not_a_conflict() {
    let fx = Fixture::new();
    let head = fx.head("f1", "content that will go missing\n");
    let blob = fx.rev(&format!("{head}:shared.txt"));
    let other = fx.head("shared.txt", &numbered(20, "other"));
    fx.head_from(&fx.base, "shared.txt", &numbered(20, "third"));
    let moved = fx.rev("HEAD");
    let fx = Fixture {
        base: moved,
        dir: fx.dir,
    };
    // Both sides changed the blob, so merging must read the original's content.
    let object = fx.path().join(".git/objects").join(&blob[..2]);
    std::fs::remove_file(object.join(&blob[2..])).unwrap();
    let p = fx.prepare(&[facts(1, &other)]);
    assert!(matches!(reason(&p, 1), SkipReason::Unavailable(_)), "{p:?}");
}

#[test]
fn local_git_settings_change_neither_trees_nor_conflicts() {
    let fx = Fixture::new();
    let theirs = fx.head("stamp", "theirs\n");
    let ours = fx.head("stamp", "ours\n");
    let clean = fx.head("f9", "x\n");
    let all = [facts(1, &ours), facts(2, &theirs), facts(3, &clean)];
    let before = fx.prepare(&all);

    let git = |args: &[&str]| run(fx.path(), args);
    git(&["config", "merge.ours.driver", "true"]);
    git(&["config", "merge.default", "ours"]);
    git(&["config", "rerere.enabled", "true"]);
    git(&["config", "rerere.autoUpdate", "true"]);
    git(&["config", "merge.renames", "false"]);
    let attributes = fx.path().join(".git/info/attributes");
    std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
    std::fs::write(&attributes, "* merge=ours\n").unwrap();
    // The control: in the checkout itself the driver hides the conflict.
    git(&["merge-tree", "--write-tree", &ours, &theirs]);

    let after = fx.prepare(&all);
    assert_eq!(after.skipped, before.skipped);
    assert_eq!(reason(&after, 2), &SkipReason::BatchConflict);
    let trees = |p: &Preparation| -> Vec<String> {
        prepared(p).members.iter().map(|m| m.tree.clone()).collect()
    };
    assert_eq!(trees(&after), trees(&before));
    assert_eq!(fx.verify(prepared(&after), &all), Ok(()));
}

// --- Verification ---------------------------------------------------------

#[track_caller]
fn rejected(got: Result<(), Refusal>) {
    assert!(matches!(got, Err(Refusal::Rejected(_))), "{got:?}");
}

#[track_caller]
fn unavailable(got: Result<(), Refusal>) {
    assert!(matches!(got, Err(Refusal::Unavailable(_))), "{got:?}");
}

/// Recompute the identity of an edited record, so only the edit is wrong.
fn reidentify(mut record: BatchRecord) -> BatchRecord {
    record.id = batch_id(&record.base, record.members.iter().map(|m| (m.number, m.head.as_str())));
    record
}

/// The record a forger would publish for `commits` on top of the chain.
fn forged_tip(mut record: BatchRecord, commit: String) -> BatchRecord {
    record.members.last_mut().unwrap().merge_commit = commit.clone();
    record.candidate_head = commit;
    record
}

#[test]
fn a_prepared_batch_verifies_and_its_own_reservation_is_expected() {
    let fx = Fixture::new();
    let (record, mut all) = fx.batch();
    assert_eq!(fx.verify(&record, &all), Ok(()));

    let reservation = |plan: &str, head: &str| Comment {
        body: format!(
            "<!-- loom:sequence after=9 pred_head={H} follower_head={head} plan={plan} \
             source=pass -->"
        ),
        trusted: true,
    };
    let head = record.members[0].head.clone();
    all[0] = labelled(all[0].clone(), "loom:sequenced");
    rejected(fx.verify(&record, &all));
    let mut mine = all.clone();
    mine[0]
        .comments
        .as_mut()
        .unwrap()
        .push(reservation(&record.id, &head));
    assert_eq!(fx.verify(&record, &mine), Ok(()));
    // Someone else's reservation, or this one for another head.
    for marker in [
        reservation("batch-00000000", &head),
        reservation(&record.id, H),
    ] {
        let mut theirs = all.clone();
        theirs[0].comments.as_mut().unwrap().push(marker);
        rejected(fx.verify(&record, &theirs));
    }
}

#[test]
fn a_changed_or_unreadable_member_refuses() {
    let fx = Fixture::new();
    let (record, all) = fx.batch();
    let with = |edit: &dyn Fn(&mut PrFacts)| {
        let mut changed = all.clone();
        edit(&mut changed[1]);
        fx.verify(&record, &changed)
    };
    rejected(with(&|f| pull(f).head = H.to_string()));
    rejected(with(&|f| pull(f).open = false));
    rejected(with(&|f| f.comments = Some(vec![])));
    rejected(with(&|f| {
        let head = f.pull.as_ref().unwrap().head.clone();
        f.comments = Some(vec![
            approval(H, "approved"),
            approval(&head, "changes-requested"),
        ]);
    }));
    rejected(with(&|f| f.comments.as_mut().unwrap()[0].trusted = false));
    rejected(with(&|f| pull(f).labels.push("loom:operator".to_string())));
    unavailable(with(&|f| f.comments = None));
    unavailable(with(&|f| f.pull = None));
    unavailable(with(&|f| f.checks = None));
    unavailable(fx.verify(&record, &all[..2]));
    // A confirmed change outranks another member's missing fact.
    let mut mixed = all.clone();
    mixed[0].comments = None;
    pull(&mut mixed[2]).draft = true;
    rejected(fx.verify(&record, &mixed));
}

#[test]
fn the_record_must_match_what_is_live() {
    let fx = Fixture::new();
    let (record, all) = fx.batch();
    let live = |base: &str, head: &str| {
        verify(
            "git",
            fx.path(),
            &record,
            &Live {
                base,
                candidate_head: head,
                default_branch: "main",
            },
            &all,
        )
    };
    rejected(live(H, &record.candidate_head));
    rejected(live(&record.base, H));

    let mut wrong = record.clone();
    wrong.id = "batch-00000000".to_string();
    rejected(fx.verify(&wrong, &all));
    let mut injected = record.clone();
    injected.base = "--upload-pack=x".to_string();
    rejected(fx.verify(&injected, &all));
}

#[test]
fn extra_missing_reordered_and_rebased_commits_are_rejected() {
    let fx = Fixture::new();
    let (record, all) = fx.batch();
    let [first, second, third] = &record.members[..] else {
        panic!("three members");
    };

    // An extra commit on the candidate, recorded as its head.
    let extra = fx.commit_tree(&third.tree, &[&record.candidate_head]);
    let mut pushed = record.clone();
    pushed.candidate_head = extra.clone();
    rejected(fx.verify(&pushed, &all));
    rejected(fx.verify(&forged_tip(record.clone(), extra), &all));

    // A member missing from the record.
    let mut missing = record.clone();
    missing.members.remove(1);
    rejected(fx.verify(&reidentify(missing), &all));

    // An extra parent.
    let octopus = fx.commit_tree(&third.tree, &[&second.merge_commit, &third.head, &first.head]);
    rejected(fx.verify(&forged_tip(record.clone(), octopus), &all));

    // Parents swapped, and a first parent that skips a step.
    let swapped = fx.commit_tree(&third.tree, &[&third.head, &second.merge_commit]);
    rejected(fx.verify(&forged_tip(record.clone(), swapped), &all));
    let skipping = fx.commit_tree(&third.tree, &[&first.merge_commit, &third.head]);
    rejected(fx.verify(&forged_tip(record.clone(), skipping), &all));

    // Members listed out of order.
    let mut reordered = record.clone();
    reordered.members.swap(0, 1);
    rejected(fx.verify(&reidentify(reordered), &all));

    // Another base, consistently claimed.
    let mut rebased = record.clone();
    rebased.base.clone_from(&first.head);
    rejected(fx.verify(&reidentify(rebased), &all));
}

#[test]
fn a_merge_commit_with_right_parents_and_an_altered_tree_is_rejected() {
    let fx = Fixture::new();
    let (record, all) = fx.batch();
    let [_, second, third] = &record.members[..] else {
        panic!("three members");
    };
    let altered = fx.rev(&format!("{}^{{tree}}", second.head));
    let forged = fx.commit_tree(&altered, &[&second.merge_commit, &third.head]);
    // Claiming the old tree, then claiming the altered one.
    let claimed = forged_tip(record.clone(), forged);
    rejected(fx.verify(&claimed, &all));
    let mut consistent = claimed;
    consistent.members[2].tree = altered;
    rejected(fx.verify(&consistent, &all));
}

#[test]
fn a_missing_object_is_unavailable() {
    let fx = Fixture::new();
    let (record, all) = fx.batch();
    let gone = &record.members[1].merge_commit;
    let object = fx.path().join(".git/objects").join(&gone[..2]);
    std::fs::remove_file(object.join(&gone[2..])).unwrap();
    unavailable(fx.verify(&record, &all));
}
