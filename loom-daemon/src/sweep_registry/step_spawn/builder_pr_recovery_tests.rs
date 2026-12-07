//! #17036: a clean-exit Builder step's pushed, PR-less branch is put in a PR
//! before its claim is released.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::sweep_registry::test_support::{fake_gh_graphql_arm, fixture_registry};
use crate::test_git_helpers as git;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const ITEM: u32 = 17_036;
const SWEEP: &str = "step-builder-17036-1";
const SUBJECT: &str = "refactor(x): build the selectors from the selected counts";

fn branch() -> String {
    format!("feature/issue-{ITEM}")
}

fn worktree(ws: &Path) -> PathBuf {
    ws.join(".loom")
        .join("worktrees")
        .join(format!("issue-{ITEM}"))
}

fn write_exec(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// An issue worktree on `feature/issue-N` with one commit per `(path,
/// subject)` over `origin/main`. `pushed`: `refs/remotes/origin/<branch>`
/// sits at HEAD, the state `git push -u origin <branch>` leaves.
fn pushed_worktree(ws: &Path, commits: &[(&str, &str)], pushed: bool) -> PathBuf {
    let wt = worktree(ws);
    std::fs::create_dir_all(&wt).unwrap();
    git::run(&wt, &["init", "-q", "-b", "main"]);
    git::configure(&wt);
    git::commit_file(&wt, "README.md", "base\n", "chore: base");
    git::run(&wt, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git::run(
        &wt,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git::run(&wt, &["checkout", "-q", "-b", &branch()]);
    for (path, subject) in commits {
        git::commit_file(&wt, path, "work\n", subject);
    }
    if pushed {
        git::run(
            &wt,
            &[
                "update-ref",
                &format!("refs/remotes/origin/{}", branch()),
                "HEAD",
            ],
        );
    }
    wt
}

/// A registry with forge writes on and a fake `gh`: a resolvable repo, an
/// empty closes graph, empty answers for everything else.
fn registry(ws: &Path) -> SweepRegistry {
    let fake = ws.join("fake-gh.sh");
    write_exec(
        &fake,
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             if [[ \"$1\" == repo ]]; then echo pr-recovery/test; exit 0; fi\n\
             {}\n\
             echo\n\
             exit 0\n",
            ws.join("gh-calls.log").display(),
            fake_gh_graphql_arm("", 0)
        ),
    );
    let mut config = SweepRegistryConfig::new(ws.to_path_buf());
    config.gh_bin = Some(fake);
    config.skip_label_flip = false;
    config.journal_path = Some(ws.join("sweeps.json"));
    config.outcomes_journal_path = Some(ws.join("outcomes.jsonl"));
    config.outcome_telemetry_path = Some(ws.join("outcome-telemetry.jsonl"));
    SweepRegistry::new(config)
}

/// The repo's `create-pr.sh`, replaced by a stand-in that records its cwd
/// and argv, then runs `then`.
fn fake_create_pr(ws: &Path, then: &str) -> PathBuf {
    let scripts = ws.join(".loom").join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    let record = ws.join("create-pr-argv.txt");
    write_exec(
        &scripts.join("create-pr.sh"),
        &format!(
            "#!/usr/bin/env bash\n\
             {{ printf 'cwd=%s\\n' \"$PWD\"; printf 'arg=%s\\n' \"$@\"; }} > '{record}'\n\
             {then}\n",
            record = record.display()
        ),
    );
    record
}

fn recover(reg: &mut SweepRegistry, role: StepRole, end: StepEnd) -> Option<PrRecovery> {
    reg.recover_builder_pr(SWEEP, ITEM, role, end);
    reg.builder_pr_recoveries.get(SWEEP).copied()
}

fn clean() -> StepEnd {
    StepEnd::Exited(Some(0))
}

fn adoptable() -> BranchFacts {
    BranchFacts {
        on_issue_branch: true,
        pushed: true,
        ahead: true,
        clean: true,
    }
}

/// #17036: only a pushed branch that is ahead of the default branch, on an
/// issue with no open PR, is put in one.
#[test]
fn only_a_pushed_branch_ahead_of_the_default_branch_with_no_open_pr_is_adopted() {
    assert!(adopt(adoptable(), OpenPrProbe::NoneOpen));
    assert!(
        adopt(adoptable(), OpenPrProbe::ProbeFailed),
        "an unanswered probe is no reason to strand finished work: the adopt path is adopt-first"
    );
    assert!(
        !adopt(adoptable(), OpenPrProbe::Open(9)),
        "a PR is already open: a second one would compete with it"
    );
    for unadoptable in [
        BranchFacts {
            ahead: false,
            ..adoptable()
        },
        BranchFacts {
            pushed: false,
            ..adoptable()
        },
        BranchFacts {
            on_issue_branch: false,
            ..adoptable()
        },
        BranchFacts {
            clean: false,
            ..adoptable()
        },
    ] {
        assert!(!adopt(unadoptable, OpenPrProbe::NoneOpen), "{unadoptable:?}");
    }
}

/// The facts come from git alone: HEAD's branch, the remote-tracking ref,
/// and what the branch holds over the default branch.
#[test]
fn git_reads_what_the_branch_holds() {
    let none = TempDir::new().unwrap();
    assert_eq!(branch_facts(&worktree(none.path()), ITEM), None, "no worktree");

    let pushed = TempDir::new().unwrap();
    let wt = pushed_worktree(pushed.path(), &[("lib.rs", "fix: a")], true);
    assert_eq!(branch_facts(&wt, ITEM), Some(adoptable()));
    // An edit left uncommitted: the session stopped mid-work.
    std::fs::write(wt.join("wip.rs"), "half a change\n").unwrap();
    assert_eq!(
        branch_facts(&wt, ITEM),
        Some(BranchFacts {
            clean: false,
            ..adoptable()
        })
    );
    // A Loom runtime file in the worktree is not an edit.
    std::fs::remove_file(wt.join("wip.rs")).unwrap();
    std::fs::create_dir_all(wt.join(".loom").join("state")).unwrap();
    std::fs::write(wt.join(".loom").join("state").join("x.json"), "{}").unwrap();
    assert_eq!(branch_facts(&wt, ITEM), Some(adoptable()));
    // A commit after the push is not on the remote branch.
    git::commit_file(&wt, "more.rs", "work\n", "fix: b");
    assert_eq!(
        branch_facts(&wt, ITEM),
        Some(BranchFacts {
            pushed: false,
            ..adoptable()
        })
    );
    // Another branch checked out in the issue worktree (still past the push).
    git::run(&wt, &["checkout", "-q", "-b", "feature/elsewhere"]);
    assert_eq!(
        branch_facts(&wt, ITEM),
        Some(BranchFacts {
            on_issue_branch: false,
            pushed: false,
            ahead: true,
            clean: true,
        })
    );

    let flat = TempDir::new().unwrap();
    let wt = pushed_worktree(flat.path(), &[], true);
    assert_eq!(
        branch_facts(&wt, ITEM),
        Some(BranchFacts {
            ahead: false,
            ..adoptable()
        }),
        "not ahead of the default branch"
    );

    let unpushed = TempDir::new().unwrap();
    let wt = pushed_worktree(unpushed.path(), &[("lib.rs", "fix: a")], false);
    assert_eq!(
        branch_facts(&wt, ITEM),
        Some(BranchFacts {
            pushed: false,
            ..adoptable()
        }),
        "committed, never pushed"
    );

    let marker = TempDir::new().unwrap();
    let wt = pushed_worktree(marker.path(), &[(".no-changes-needed", "chore: marker")], true);
    assert_eq!(
        branch_facts(&wt, ITEM),
        Some(BranchFacts {
            ahead: false,
            ..adoptable()
        }),
        "a runtime marker is not work"
    );

    // Non-git directory: `git status --porcelain` fails, so `clean` fails closed.
    let non_git = TempDir::new().unwrap();
    assert!(!clean_worktree(non_git.path()), "failed git status must not read as clean");
    assert_eq!(
        branch_facts(non_git.path(), ITEM),
        Some(BranchFacts {
            on_issue_branch: false,
            pushed: false,
            ahead: false,
            clean: false,
        }),
        "every branch fact fails closed when git fails"
    );
}

/// The title is the change's own commit subject; a sync-before-push merge
/// on top of it is never the title.
#[test]
fn the_title_is_the_branchs_own_commit_subject_never_a_sync_merge() {
    let ws = TempDir::new().unwrap();
    let wt = pushed_worktree(ws.path(), &[("lib.rs", SUBJECT)], true);
    assert_eq!(pr_title(&wt).as_deref(), Some(SUBJECT));

    git::run(&wt, &["checkout", "-q", "main"]);
    git::commit_file(&wt, "main.rs", "on main\n", "feat: landed on main");
    git::run(&wt, &["update-ref", "refs/remotes/origin/main", "main"]);
    git::run(&wt, &["checkout", "-q", &branch()]);
    git::run(
        &wt,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge origin/main (Builder: sync before push)",
            "main",
        ],
    );
    assert_eq!(pr_title(&wt).as_deref(), Some(SUBJECT));
    assert!(branch_facts(&wt, ITEM).unwrap().ahead);
}

/// #17036, the defect: a Builder step exits 0 with its branch pushed ahead
/// of the default branch and no PR. The PR exists afterwards — opened
/// through the adopt path, for that branch, with the recovery body — and
/// the daemon's own PR is what the release reads as the issue's open PR.
#[test]
#[serial_test::serial]
fn a_clean_exit_with_a_pushed_branch_and_no_pr_ends_with_a_pr() {
    let ws = TempDir::new().unwrap();
    let wt = pushed_worktree(ws.path(), &[("lib.rs", SUBJECT)], true);
    let record =
        fake_create_pr(ws.path(), "echo https://github.test/pr-recovery/test/pull/9; exit 0");
    let mut reg = registry(ws.path());
    assert_ne!(reg.probe_open_linked_pr(ITEM), OpenPrProbe::Open(1), "no PR is open");

    assert_eq!(recover(&mut reg, StepRole::Builder, clean()), Some(PrRecovery::Opened(9)));

    let recorded = std::fs::read_to_string(&record).unwrap();
    assert!(recorded.contains(&format!("arg=--head\narg={}\n", branch())), "{recorded}");
    assert!(recorded.contains("arg=--label\narg=loom:review-requested\n"), "{recorded}");
    assert!(recorded.contains(&format!("arg=--title\narg={SUBJECT}\n")), "{recorded}");
    assert!(recorded.contains(&format!("arg=Closes #{ITEM}\n")), "{recorded}");
    assert!(
        recorded.contains("\n## Test plan\n"),
        "the adopt path's recovery body names what was not run: {recorded}"
    );
    let cwd = recorded
        .lines()
        .find_map(|l| l.strip_prefix("cwd="))
        .unwrap()
        .to_string();
    assert_eq!(
        std::fs::canonicalize(cwd).unwrap(),
        wt.canonicalize().unwrap(),
        "the script's gates read the worktree, where the pre-PR gate receipt lives"
    );
    assert_eq!(
        reg.probe_open_linked_pr(ITEM),
        OpenPrProbe::Open(9),
        "the release holds the claim for it without another probe"
    );
}

/// #17036: no PR for any other shape. A branch that is not ahead of the
/// default branch or not pushed, no worktree, a PR already open, another
/// role, and any end but a clean exit leave the step's end as it was — the
/// adopt path is not even run.
#[test]
#[serial_test::serial]
fn nothing_is_opened_for_any_other_end_or_branch() {
    const WORK: [(&str, &str); 1] = [("lib.rs", SUBJECT)];
    const BARE: [(&str, &str); 0] = [];

    /// One case: a fresh workspace with the worktree shape given and an
    /// adopt path that would answer with a PR. `None` for no worktree.
    fn case(commits: Option<&[(&str, &str)]>, pushed: bool) -> Case {
        let ws = TempDir::new().unwrap();
        if let Some(commits) = commits {
            pushed_worktree(ws.path(), commits, pushed);
        }
        let record =
            fake_create_pr(ws.path(), "echo https://github.test/pr-recovery/test/pull/9; exit 0");
        let calls = ws.path().join("gh-calls.log");
        let reg = registry(ws.path());
        Case {
            _ws: ws,
            record,
            calls,
            reg,
        }
    }

    struct Case {
        _ws: TempDir,
        record: PathBuf,
        /// Every call the fixture's `gh` answered.
        calls: PathBuf,
        reg: SweepRegistry,
    }

    impl Case {
        /// Nothing is recovered for `(role, end)`, the adopt path did not
        /// run, and the forge was not asked: git alone settles these.
        fn opens_nothing(mut self, role: StepRole, end: StepEnd, why: &str) {
            assert_eq!(recover(&mut self.reg, role, end), None, "{why}");
            assert!(!self.record.exists(), "{why}: the adopt path ran");
            assert!(!self.calls.exists(), "{why}: the forge was asked");
        }
    }

    // Not ahead of the default branch; committed but never pushed; no worktree.
    case(Some(&BARE), true).opens_nothing(StepRole::Builder, clean(), "not ahead");
    case(Some(&WORK), false).opens_nothing(StepRole::Builder, clean(), "not pushed");
    case(None, false).opens_nothing(StepRole::Builder, clean(), "no worktree");

    // An edit left uncommitted: the session did not finish, so its last push
    // is not put in review.
    let mid_edit = case(Some(&WORK), true);
    let wt = worktree(mid_edit.record.parent().unwrap());
    std::fs::write(wt.join("wip.rs"), "half a change\n").unwrap();
    mid_edit.opens_nothing(StepRole::Builder, clean(), "mid-edit");

    // A PR is already open for the issue: nothing to recover, no duplicate.
    let in_review = case(Some(&WORK), true);
    in_review
        .reg
        .record_open_pr_memo(ITEM, OpenPrProbe::Open(4));
    in_review.opens_nothing(StepRole::Builder, clean(), "in review");

    // Any end but a clean exit, and any other role.
    for end in [
        StepEnd::Exited(Some(1)),
        StepEnd::Exited(None),
        StepEnd::TimedOut,
        StepEnd::Cancelled,
    ] {
        case(Some(&WORK), true).opens_nothing(StepRole::Builder, end, "a non-clean end");
    }
    for role in [StepRole::Judge, StepRole::Doctor] {
        case(Some(&WORK), true).opens_nothing(role, clean(), "another role");
    }
}

/// A session whose own word is that it parked, closed or rescoped the item
/// is not second-guessed: a branch it also pushed stays out of review. A
/// `pr_opened` the forge does not show is a claim the recovery makes true.
#[test]
#[serial_test::serial]
fn a_session_that_moved_the_item_another_way_is_not_second_guessed() {
    use crate::sweep_registry::step_spawn::capture::parse_outcome_line;

    let line = |class: &str, reason: &str| {
        parse_outcome_line(&format!(
            "LOOM_STEP_OUTCOME role=builder target={ITEM} class={class} reason={reason}"
        ))
    };
    for reason in ["parked", "closed", "rescoped"] {
        assert!(moved_without_pr(line("verdict", reason).as_ref()), "{reason}");
    }
    assert!(!moved_without_pr(line("verdict", "pr_opened").as_ref()));
    assert!(!moved_without_pr(line("noop", "already_fixed").as_ref()));
    assert!(!moved_without_pr(line("failed", "crash").as_ref()));
    assert!(!moved_without_pr(None));

    /// A workspace with the pushed branch and an adopt path that would
    /// answer with a PR, whose step log ends in the given outcome line.
    fn with_outcome_line(reason: &str) -> (TempDir, PathBuf, SweepRegistry) {
        let ws = TempDir::new().unwrap();
        pushed_worktree(ws.path(), &[("lib.rs", SUBJECT)], true);
        let record =
            fake_create_pr(ws.path(), "echo https://github.test/pr-recovery/test/pull/9; exit 0");
        let log = crate::launch_record::step_log_path(ws.path(), ITEM, StepRole::Builder);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "{} t sweep_id={SWEEP} item={ITEM} step=builder ====\n\
                 LOOM_STEP_OUTCOME role=builder target={ITEM} class=verdict reason={reason}\n",
                crate::sweep_registry::DISPATCH_HEADER_MARKER
            ),
        )
        .unwrap();
        let reg = registry(ws.path());
        (ws, record, reg)
    }
    for reason in ["parked", "closed", "rescoped"] {
        let (_ws, record, mut reg) = with_outcome_line(reason);
        assert_eq!(recover(&mut reg, StepRole::Builder, clean()), None, "{reason}");
        assert!(!record.exists(), "{reason}: the adopt path ran");
    }
    let (_ws, record, mut reg) = with_outcome_line("pr_opened");
    assert_eq!(
        recover(&mut reg, StepRole::Builder, clean()),
        Some(PrRecovery::Opened(9)),
        "the PR the session says it opened is the one that gets opened"
    );
    assert!(record.exists());
}

/// With forge writes off (a hermetic fixture) nothing is opened.
#[test]
fn nothing_is_opened_with_forge_writes_off() {
    let ws = TempDir::new().unwrap();
    pushed_worktree(ws.path(), &[("lib.rs", SUBJECT)], true);
    let record =
        fake_create_pr(ws.path(), "echo https://github.test/pr-recovery/test/pull/9; exit 0");
    let (mut reg, _) = fixture_registry(ws.path());
    assert_eq!(recover(&mut reg, StepRole::Builder, clean()), None);
    assert!(!record.exists());
}

/// The adopt path keeps its gates: a `HEAD` with no passing pre-PR gate
/// receipt (exit 7) is refused, and the work stays on the branch with no PR.
#[test]
#[serial_test::serial]
fn a_refusing_adopt_path_leaves_the_work_on_the_branch() {
    let ws = TempDir::new().unwrap();
    pushed_worktree(ws.path(), &[("lib.rs", SUBJECT)], true);
    let record = fake_create_pr(
        ws.path(),
        "echo 'create-pr.sh: HEAD has no passing pre-PR gate receipt' >&2; exit 7",
    );
    let mut reg = registry(ws.path());

    assert_eq!(recover(&mut reg, StepRole::Builder, clean()), Some(PrRecovery::Refused));

    assert!(record.exists(), "the adopt path was asked");
    assert_ne!(
        reg.probe_open_linked_pr(ITEM),
        OpenPrProbe::Open(1),
        "no PR was opened, and none is claimed"
    );
}

/// When `create-pr.sh` fails/refuses (e.g. exit 6 review-gate collision
/// because another PR is open for the issue on a different head branch),
/// recovery must not fall back to `probe_open_linked_pr` and misclassify that
/// other PR as `PrRecovery::Opened`.
#[test]
#[serial_test::serial]
fn a_refusing_adopt_path_does_not_misclassify_another_open_pr_as_opened() {
    let ws = TempDir::new().unwrap();
    pushed_worktree(ws.path(), &[("lib.rs", SUBJECT)], true);
    let other_pr = ws.path().join("other-pr-open");
    let gh_log = ws.path().join("gh-calls.log");
    let fake_gh = ws.path().join("fake-gh.sh");
    write_exec(
        &fake_gh,
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             if [[ \"$1\" == repo ]]; then echo pr-recovery/test; exit 0; fi\n\
             if [[ -f '{}' ]]; then\n\
               {}\n\
             fi\n\
             {}\n\
             echo\n\
             exit 0\n",
            gh_log.display(),
            other_pr.display(),
            fake_gh_graphql_arm("500", 0),
            fake_gh_graphql_arm("", 0),
        ),
    );
    let mut config = SweepRegistryConfig::new(ws.path().to_path_buf());
    config.gh_bin = Some(fake_gh);
    config.skip_label_flip = false;
    config.journal_path = Some(ws.path().join("sweeps.json"));
    config.outcomes_journal_path = Some(ws.path().join("outcomes.jsonl"));
    config.outcome_telemetry_path = Some(ws.path().join("outcome-telemetry.jsonl"));
    let mut reg = SweepRegistry::new(config);

    // Another PR #500 opens on another branch before/during create-pr.sh,
    // which refuses with exit 6 (EX_REVIEW_GATE_COLLISION).
    let record = fake_create_pr(
        ws.path(),
        &format!(
            "touch '{}'\necho 'create-pr.sh: issue already has open PR #500' >&2\nexit 6",
            other_pr.display()
        ),
    );

    assert_eq!(
        recover(&mut reg, StepRole::Builder, clean()),
        Some(PrRecovery::Refused),
        "exit 6 must stay Refused even when PR #500 is open on the forge"
    );
    assert!(record.exists(), "the adopt path was asked");
    let graphql_probes = std::fs::read_to_string(&gh_log)
        .unwrap()
        .lines()
        .filter(|line| line.starts_with("api graphql"))
        .count();
    assert_eq!(
        graphql_probes, 1,
        "non-zero exit from create-pr.sh must not trigger a fallback forge probe"
    );
}

/// One value feeds every vocabulary, so no two records of one step disagree.
#[test]
fn the_recovery_names_its_token_in_every_vocabulary() {
    use crate::observability::lifecycle::step;
    use crate::step_dispatch::outcome_ledger::{self, OutcomeClass};
    let opened = PrRecovery::Opened(9);
    assert_eq!(opened.opened_pr(), Some(9));
    let verdict = opened.ledger_outcome();
    assert_eq!(
        (verdict.class, verdict.reason.as_str()),
        (OutcomeClass::Verdict, outcome_ledger::PR_RECOVERED)
    );
    assert_eq!(opened.release_outcome(), Some(("verdict", outcome_ledger::PR_RECOVERED)));
    assert_eq!(opened.step_site().class, step::PR_RECOVERED.class);

    let refused = PrRecovery::Refused;
    assert_eq!(refused.opened_pr(), None);
    let failed = refused.ledger_outcome();
    assert_eq!(
        (failed.class, failed.reason.as_str()),
        (OutcomeClass::Failed, outcome_ledger::PUSHED_NO_PR)
    );
    assert_eq!(refused.release_outcome(), None, "a refused recovery is no progress to report");
    assert_eq!(refused.step_site().class, step::NO_PR_PUSHED_BRANCH.class);
}
