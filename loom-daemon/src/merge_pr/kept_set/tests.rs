//! The gate against a fake PR that keeps its own labels, body and comments,
//! so a refusal is judged by the state it leaves behind.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::{Cell, RefCell};

use serde_json::json;

use super::forge::{enforce, Outcome, Sink};
use super::*;
use crate::champion_hold::{protected_hold, standing_hold, ProtectedHold};
use crate::forge_merge_queue::forge::KeptSetStop;
use crate::merge_pr::hold_release;

const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
const OLD: &str = "ed058db8c0000000000000000000000000000000";
const NOW: &str = "2026-12-23T08:00:00Z";
const AUTH: &str = "0123456789abcdef";
const GUARD: &str = ".loom/hooks/guard-destructive.sh";

struct Fake {
    head: String,
    after_files: Cell<Option<(&'static str, &'static str, &'static str)>>,
    listed: Cell<bool>,
    labels: RefCell<Vec<String>>,
    body: RefCell<String>,
    comments: RefCell<Vec<Value>>,
    files: Result<Vec<Value>, ListError>,
    changed: Cell<usize>,
    lineage: Lineage,
    resync: Option<String>,
    classes: Value,
    grants: Grants,
    comments_down: Cell<bool>,
    comment_fails: Cell<bool>,
    label_fails: Cell<bool>,
    unblock_attempts: Cell<u32>,
    /// Reads past the file list, which an ordinary PR must not cost.
    deep_reads: Cell<u32>,
}

impl Fake {
    fn new(files: Vec<Value>) -> Self {
        Self {
            head: HEAD.into(),
            after_files: Cell::new(None),
            listed: Cell::new(false),
            labels: RefCell::new(vec!["loom:pr".into()]),
            body: RefCell::new("Closes #1".into()),
            comments: RefCell::new(Vec::new()),
            changed: Cell::new(files.len()),
            files: Ok(files),
            lineage: Lineage::Other,
            resync: None,
            classes: json!([]),
            grants: Grants::NoWidening,
            comments_down: Cell::new(false),
            comment_fails: Cell::new(false),
            label_fails: Cell::new(false),
            unblock_attempts: Cell::new(0),
            deep_reads: Cell::new(0),
        }
    }

    /// A guard-hook PR approved once, by Claude.
    fn guard() -> Self {
        let f = Self::new(vec![file(GUARD)]);
        f.approve(HEAD, "claude");
        f
    }

    fn say(&self, login: &str, kind: &str, body: &str) {
        let id = self.comments.borrow().len() as u64 + 1;
        self.comments.borrow_mut().push(json!({
            "id": id, "body": body, "user": {"login": login, "type": kind},
        }));
    }

    fn approve(&self, head: &str, runtime: &str) {
        let n = self.comments.borrow().len();
        let session = format!("step-judge-7-{n}");
        self.say(
            "fleet[bot]",
            "Bot",
            &format!("<!-- loom:pr-lease role=judge host=h sweep={session} step=judge runtime={runtime} -->"),
        );
        self.say(
            "fleet[bot]",
            "Bot",
            &format!(
                "ok\n<!-- loom:verdict-runtime runtime={runtime} session={session} -->\n\
                 <!-- loom:verdict-sha sha={head} verdict=approved -->"
            ),
        );
    }

    fn release(&self, head: &str) {
        self.say(
            "operator",
            "User",
            &format!("**Champion hold released by operator** @operator\n\n<!-- {RELEASED_MARKER} head={head} -->"),
        );
    }

    fn bodies(&self) -> Vec<String> {
        crate::comment_trust::records::bodies(&self.comments.borrow())
    }

    fn unlabel(&self, l: &str) {
        self.labels.borrow_mut().retain(|x| x != l);
    }

    fn has(&self, l: &str) -> bool {
        self.labels.borrow().iter().any(|x| x == l)
    }

    fn run(&self) -> Outcome {
        enforce(self, Some(self), HEAD, AUTH, NOW, &|_| true)
    }

    fn basis(&self) -> Option<Basis> {
        match self.run() {
            Outcome::Admitted { basis, .. } => Some(basis),
            _ => None,
        }
    }

    fn held(&self) -> Held {
        match self.run() {
            Outcome::Held { held, .. } => held,
            other => panic!("expected a hold, got {other:?}"),
        }
    }
}

/// The queue handoff's gate over a permission-widening PR whose Champion hold
/// label is off and whose release record is `release`, posted by `login`, a
/// `kind` account. `head` is the PR's head now (#18107).
pub(crate) fn released_widening_gate(
    head: &str,
    login: &'static str,
    kind: &'static str,
    release: String,
) -> impl Fn(&str) -> Result<String, KeptSetStop> {
    let head = head.to_string();
    move |approved| {
        let mut f = Fake::new(vec![file(GUARD)]);
        f.head.clone_from(&head);
        f.grants = Grants::Widening(vec!["a new allow entry".into()]);
        f.approve(approved, "claude");
        f.say(login, kind, &release);
        enforce(&f, Some(&f), approved, AUTH, NOW, &|_| true).queue_decision(&f, 7, approved)
    }
}

fn file(name: &str) -> Value {
    json!({"filename": name, "status": "modified", "patch": "+x"})
}

impl Source for Fake {
    fn pull(&self) -> Result<Pull, String> {
        let (head, base_ref, base_sha) = self
            .after_files
            .get()
            .filter(|_| self.listed.get())
            .unwrap_or((&self.head, "main", OLD));
        Ok(Pull {
            number: 7,
            head: head.into(),
            base_ref: base_ref.into(),
            base_sha: base_sha.into(),
            labels: self.labels.borrow().clone(),
            body: self.body.borrow().clone(),
            author: "dev".into(),
            author_is_bot: false,
            changed_files: Some(self.changed.get()),
        })
    }
    fn files(&self) -> Result<Vec<FileEntry>, ListError> {
        self.listed.set(true);
        let list = self.files.clone()?;
        Ok(serde_json::from_value(Value::Array(list)).unwrap())
    }
    fn comments(&self) -> Result<Vec<Value>, String> {
        self.deep_reads.set(self.deep_reads.get() + 1);
        if self.comments_down.get() {
            return Err("HTTP 502".into());
        }
        Ok(self.comments.borrow().clone())
    }
    fn is_operator(&self, comment: &Value) -> bool {
        comment["user"]["login"] == "operator"
    }
    fn lineage(&self, _recorded: &str, _pull: &Pull) -> Lineage {
        self.lineage.clone()
    }
    fn resync(&self, _head: &str) -> Option<String> {
        self.resync.clone()
    }
    fn migrations(&self, pull: &Pull, files: &[FileEntry]) -> Option<String> {
        additive_class(
            &self.classes,
            pull,
            files,
            &|_| Ok("CREATE TABLE IF NOT EXISTS t (id INTEGER);".into()),
            &|| true,
        )
    }
    fn grants(&self, _head: &str) -> Grants {
        self.grants.clone()
    }
}

impl Sink for Fake {
    fn comment(&self, body: &str) -> Result<(), String> {
        if self.comment_fails.get() {
            return Err("comment write failed".into());
        }
        self.say("fleet[bot]", "Bot", body);
        Ok(())
    }
    fn park(&self, reason: &str, at: &str) -> Result<(), String> {
        let unlabelled = !self.has("loom:blocked");
        let body = parked_body(&self.body.borrow(), reason, unlabelled, at);
        if let Some(b) = body {
            *self.body.borrow_mut() = b;
        }
        if self.label_fails.get() {
            return Err("HTTP 403".into());
        }
        if unlabelled {
            self.labels.borrow_mut().push("loom:blocked".into());
        }
        Ok(())
    }
    fn unblock(&self) -> Result<(), String> {
        self.unblock_attempts.set(self.unblock_attempts.get() + 1);
        if self.label_fails.get() {
            return Err("label removal failed".into());
        }
        self.unlabel("loom:blocked");
        Ok(())
    }
}

/// The PR is where a different-runtime Judge is dispatched and an operator
/// release is accepted.
fn assert_ready_for_review_and_release(f: &Fake) {
    let bodies = f.bodies();
    let kind = standing_hold(&bodies).expect("a hold stands");
    assert!(
        matches!(protected_hold(&bodies, kind), ProtectedHold::Waiting(h) if h == HEAD),
        "{bodies:?}"
    );
    assert!(independent::approved_hold_labels(&f.labels.borrow()));
    assert!(!champion_hold::superseding_park(&f.body.borrow()));
    let wanted = independent::second_review_wanted(&f.comments.borrow(), HEAD).unwrap();
    assert_eq!(wanted.exclude_runtimes, ["claude"]);
    let release = hold_release::evaluate(
        "7",
        "main",
        &f.labels.borrow().join("\n"),
        &bodies.join("\n"),
        HEAD,
        "operator",
        Ok(&hold_release::Freshness::default()),
        false,
        &|_| Lineage::Same,
    );
    assert!(matches!(release, hold_release::Decision::Release(_)), "{release:?}");
}

#[test]
fn a_guard_change_with_one_approval_is_held_once_and_left_reviewable() {
    let f = Fake::guard();
    let held = f.held();
    assert_eq!(held.wait, Wait::Review);
    assert_eq!(held.files, [GUARD]);
    assert_ready_for_review_and_release(&f);
    let (comments, body) = (f.comments.borrow().len(), f.body.borrow().clone());
    for _ in 0..3 {
        f.held();
    }
    assert_eq!(f.comments.borrow().len(), comments, "one notice per head");
    assert_eq!(*f.body.borrow(), body, "one park record");
}

#[test]
fn two_runtimes_at_the_head_admit_it_and_end_the_gates_hold() {
    let f = Fake::guard();
    f.held();
    f.approve(HEAD, "codex");
    let Outcome::Admitted { basis, cleanup, .. } = f.run() else {
        panic!("two runtimes approved")
    };
    assert_eq!(basis, Basis::TwoRuntimes(vec!["claude".into(), "codex".into()]));
    assert_eq!(cleanup, HoldCleanup::UnblockAndClear);
    let record = decision_comment(&basis, HEAD, cleanup != HoldCleanup::None, false);
    assert!(record
        .starts_with(&format!("<!-- loom:merge-decision head={HEAD} kept-set=two-runtimes -->")));
    f.comment(&record).unwrap();
    assert_eq!(standing_hold(&f.bodies()), None);
}

#[test]
fn a_same_runtime_or_older_head_approval_does_not_count() {
    let f = Fake::guard();
    f.approve(HEAD, "claude");
    assert_eq!(f.held().wait, Wait::Review);
    let f = Fake::guard();
    f.approve(OLD, "codex");
    assert_eq!(f.held().wait, Wait::Review);
}

#[test]
fn an_operator_release_counts_at_its_head_and_across_a_clean_base_merge() {
    let f = Fake::guard();
    f.release(HEAD);
    assert!(matches!(f.basis(), Some(Basis::OperatorRelease { by, .. }) if by == "operator"));

    let mut f = Fake::guard();
    f.release(OLD);
    f.held();
    f.lineage = Lineage::BaseMerge;
    assert!(matches!(f.basis(), Some(Basis::OperatorRelease { head, .. }) if head == OLD));
    f.lineage = Lineage::Unreadable("no clone".into());
    f.held();
}

#[test]
fn only_a_persons_own_marker_line_is_a_release() {
    let marker = format!("<!-- {RELEASED_MARKER} head={HEAD} -->");
    for (login, kind, body) in [
        ("fleet[bot]", "Bot", marker.clone()),
        ("operator", "User", format!("post `{marker}` to release")),
        ("operator", "User", format!("example:\n```\n{marker}\n```")),
        ("operator", "User", format!("Example:\n\n    {marker}")),
        ("operator", "User", format!("~~~~\n~~~\n{marker}\n~~~~")),
        ("operator", "User", format!("~~~~\n```\n{marker}\n~~~~")),
        // A role that runs under a person's login.
        (
            "operator",
            "User",
            format!("<!-- champion:merge-failed head={HEAD} -->\n{marker}"),
        ),
        (
            "operator",
            "User",
            format!("{marker}\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"),
        ),
    ] {
        let f = Fake::guard();
        f.say(login, kind, &body);
        assert_eq!(f.basis(), None, "{login}: {body}");
    }
    for body in [
        marker.clone(),
        format!("Read it, fine to land.\n\n{marker}"),
        format!("{marker}\nRead it, fine to land."),
    ] {
        let f = Fake::guard();
        f.say("operator", "User", &body);
        assert!(f.basis().is_some(), "{body}");
    }
}

#[test]
fn a_rename_out_of_a_protected_path_is_held() {
    let f = Fake::new(vec![json!({
        "filename": "docs/old-hook.txt", "previous_filename": GUARD, "status": "renamed",
    })]);
    f.approve(HEAD, "claude");
    assert_eq!(f.held().files, [GUARD]);
}

#[test]
fn an_unreadable_answer_refuses_and_writes_nothing() {
    let mut lost = Fake::guard();
    lost.files = Err(ListError::Fetch("HTTP 502".into()));
    let short = Fake::guard();
    short.changed.set(5);
    let silent = Fake::guard();
    silent.comments_down.set(true);
    for f in [lost, short, silent] {
        let before = f.comments.borrow().len();
        assert!(matches!(f.run().queue_decision(&f, 7, HEAD), Err(KeptSetStop::Unavailable(_))));
        assert_eq!(f.comments.borrow().len(), before);
        assert!(!f.has("loom:blocked"));
    }
}

#[test]
fn a_truncated_file_list_is_held_like_a_protected_one() {
    let mut f = Fake::new(vec![file("src/app.ts")]);
    f.files = Err(ListError::Truncated);
    f.approve(HEAD, "claude");
    assert!(f.held().files.is_empty());
    assert_ready_for_review_and_release(&f);
}

#[test]
fn an_ordinary_pr_merges_without_a_further_read() {
    let f = Fake::new(vec![file("src/app.ts")]);
    assert_eq!(f.basis(), Some(Basis::NoKeptFile));
    assert_eq!(f.deep_reads.get(), 0);
}

#[test]
fn the_head_asked_about_must_be_the_live_one() {
    let mut f = Fake::guard();
    f.head = OLD.into();
    assert_eq!(f.run(), Outcome::HeadMoved(OLD.into()));
    assert_eq!(f.run().queue_decision(&f, 7, HEAD), Err(KeptSetStop::HeadMoved(OLD.into())));
}

#[test]
fn an_eligible_resync_waiver_still_merges() {
    let mut f = Fake::new(vec![file(GUARD), file(".loom/scripts/merge-pr.sh")]);
    f.resync = Some("v1.2.3".into());
    assert_eq!(f.basis(), Some(Basis::ResyncWaiver("v1.2.3".into())));
}

#[test]
fn the_additive_migrations_class_covers_migrations_alone() {
    let class = json!({
        "id": "additive-migrations", "additiveMigrations": true,
        "conditions": ["judgeApproval", "greenCi"], "filePatterns": ["*migrations/*.sql"],
    });
    let added = json!({"filename": "db/migrations/7.sql", "status": "added", "patch": "+x"});
    let with = |class: Value, files: Vec<Value>| {
        let mut f = Fake::new(files);
        f.classes = json!([class]);
        f.basis()
    };
    assert_eq!(
        with(class.clone(), vec![added.clone(), file("src/app.ts")]),
        Some(Basis::AdditiveMigrations("additive-migrations".into()))
    );
    // Another protected file, an edited migration, no opt-in, or a condition
    // or pattern this reader cannot evaluate: the class does not apply.
    assert_eq!(with(class.clone(), vec![added.clone(), file(GUARD)]), None);
    assert_eq!(with(class.clone(), vec![file("db/migrations/1.sql")]), None);
    for (key, value) in [
        ("additiveMigrations", json!("true")),
        ("lockedDepsOnly", json!(true)),
        ("lockedDepsOnly", json!("false")),
        ("checkWorkflowSecrets", json!(true)),
        ("checkWorkflowWriteAll", json!(true)),
        ("conditions", json!(["judgeApproval", "somethingNew"])),
        ("conditions", json!([])),
        ("forbiddenDiffPatterns", json!(["(?!x)y"])),
        ("forbiddenDiffPatterns", json!(["x"])),
        ("privilegedContentPatterns", json!(["CREATE"])),
        ("excludeFilePatterns", json!(["db/*"])),
        ("excludeFilePatterns", json!("db/*")),
        ("filePatterns", json!(["other/*"])),
    ] {
        let mut c = class.clone();
        c[key] = value.clone();
        assert_eq!(with(c, vec![added.clone()]), None, "{key}={value}");
    }
}

#[test]
fn a_permission_increase_waits_for_the_operator_whatever_is_approved() {
    let mut f = Fake::guard();
    f.approve(HEAD, "codex");
    f.grants = Grants::Widening(vec!["ci.yml: contents: read -> write".into()]);
    assert_eq!(f.held().wait, Wait::Operator);
    assert!(matches!(
        protected_hold(&f.bodies(), HoldKind::MergeRisk),
        ProtectedHold::Bound(Some(h)) if h == HEAD
    ));
    f.release(HEAD);
    assert!(f.basis().is_some());
    // Not knowing whether it widens one is not "it does not".
    let mut f = Fake::guard();
    f.approve(HEAD, "codex");
    f.grants = Grants::Unreadable("no diff".into());
    assert_eq!(f.held().wait, Wait::Retry);
    let notice = f.bodies().pop().unwrap();
    assert!(notice.contains("No further approval is needed"), "{notice}");
    assert!(!notice.contains("asked to review"), "{notice}");
    f.grants = Grants::NoWidening;
    assert!(f.basis().is_some(), "a readable check lifts it");
}

#[test]
fn a_hold_whose_label_was_removed_is_still_refused_and_restored() {
    // The notice Champion's prompt writes, at an older head and at this one.
    for (at, posts) in [(OLD, 1), (HEAD, 0)] {
        let f = Fake::guard();
        f.say(
            "fleet[bot]",
            "Bot",
            &format!(
                "<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={at} -->\n\
                 <!-- champion:protected-merge state=waiting head={at} -->\nheld"
            ),
        );
        let before = f.comments.borrow().len();
        for _ in 0..2 {
            assert!(matches!(
                f.run(),
                Outcome::Held {
                    recorded: Ok(()),
                    ..
                }
            ));
        }
        assert_eq!(f.comments.borrow().len(), before + posts, "hold at {at}");
        assert_ready_for_review_and_release(&f);
        // Champion opened this hold, so the gate does not end it.
        assert!(!gate_owned(&f.bodies()));
        f.approve(HEAD, "codex");
        assert!(matches!(
            f.run(),
            Outcome::Admitted {
                cleanup: HoldCleanup::None,
                ..
            }
        ));
    }
}

#[test]
fn an_independent_champion_hold_is_not_turned_into_a_wait_for_review() {
    let f = Fake::guard();
    f.say(
        "fleet[bot]",
        "Bot",
        &format!(
            "<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={HEAD} -->\n\
             <!-- champion:protected-merge state=independent head={HEAD} -->"
        ),
    );
    let before = f.comments.borrow().len();
    f.held();
    assert_eq!(f.comments.borrow().len(), before);
    assert!(f.has("loom:blocked"));
}

#[test]
fn a_critical_file_hold_is_updated_in_place() {
    let f = Fake::guard();
    f.say(
        "fleet[bot]",
        "Bot",
        &format!("<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head={OLD} -->"),
    );
    f.held();
    assert_eq!(standing_hold(&f.bodies()), Some(HoldKind::CriticalFile));
    assert_ready_for_review_and_release(&f);
}

#[test]
fn the_gate_ends_only_its_own_hold() {
    let f = Fake::guard();
    f.held();
    let own = |f: &Fake, open: bool| own_hold(&f.pull().unwrap(), &f.bodies(), NOW, &|_| open);
    assert!(own(&f, true));
    // A park another actor added since: ended only once its blocker closed.
    let parked = f.body.borrow().clone();
    let with = |extra: &str| format!("{}\n{extra}\n", parked.trim_end());
    *f.body.borrow_mut() = with("<!-- loom:park Blocked by: #9 by=guide -->");
    assert!(!own(&f, true) && own(&f, false));
    *f.body.borrow_mut() =
        with("<!-- loom:park Blocked by: (unstated) by=human reason=\"wait\" -->");
    assert!(!own(&f, false));
    *f.body.borrow_mut() = parked;
    f.labels.borrow_mut().push("loom:operator".into());
    assert!(!own(&f, false));
    f.unlabel("loom:operator");
    // Champion reassessed it as a hold of its own.
    f.say(
        "fleet[bot]",
        "Bot",
        &format!(
            "<!-- champion:protected-assessment kind=merge-risk -->\n\
             <!-- champion:protected-merge state=independent head={HEAD} -->"
        ),
    );
    assert!(!own(&f, false));
}

#[test]
fn a_dependency_parked_before_the_first_handoff_keeps_its_label() {
    let f = Fake::guard();
    let body = "Closes #1\n\n<!-- loom:park Blocked by: #9 by=guide -->";
    *f.body.borrow_mut() = body.into();
    f.labels.borrow_mut().push("loom:blocked".into());
    let comments = f.bodies();

    assert!(f.run().queue_decision(&f, 7, HEAD).is_err());
    assert_eq!(f.bodies(), comments, "no protected hold was opened");
    assert_eq!(*f.body.borrow(), body, "the dependency park was left in place");

    f.approve(HEAD, "codex");
    assert!(matches!(
        f.run(),
        Outcome::Admitted {
            cleanup: HoldCleanup::None,
            ..
        }
    ));
    assert!(f.has("loom:blocked"), "queue authorization still sees the dependency");
}

#[test]
fn queue_handoff_retries_failed_label_removal() {
    let f = Fake::guard();
    f.held();
    f.approve(HEAD, "codex");

    f.label_fails.set(true);
    let failed = f.run().queue_decision(&f, 7, HEAD);
    assert_eq!(
        failed,
        Err(KeptSetStop::Unavailable(
            "the protected-file hold could not be ended: label removal failed".into()
        ))
    );
    assert!(f.has("loom:blocked"));
    assert!(gate_owned(&f.bodies()), "the notice stands until removal succeeds");

    f.label_fails.set(false);
    assert!(f.run().queue_decision(&f, 7, HEAD).is_ok());
    assert!(!f.has("loom:blocked"));
    assert_eq!(standing_hold(&f.bodies()), None);
    assert_eq!(f.unblock_attempts.get(), 2);
}

#[test]
fn queue_handoff_retries_only_the_notice_after_label_removal() {
    let f = Fake::guard();
    f.held();
    f.approve(HEAD, "codex");

    f.comment_fails.set(true);
    assert!(f.run().queue_decision(&f, 7, HEAD).is_err());
    assert!(!f.has("loom:blocked"));
    assert!(gate_owned(&f.bodies()));

    f.comment_fails.set(false);
    assert!(f.run().queue_decision(&f, 7, HEAD).is_ok());
    assert_eq!(standing_hold(&f.bodies()), None);
    assert_eq!(f.unblock_attempts.get(), 1);
}

#[test]
fn a_hold_is_put_only_on_an_approved_pr_free_of_other_holds() {
    for label in [
        "loom:changes-requested",
        "loom:review-requested",
        "loom:sequenced",
        "loom:operator",
        "loom:frozen",
    ] {
        let f = Fake::guard();
        f.labels.borrow_mut().push(label.into());
        let before = f.comments.borrow().len();
        assert!(
            matches!(
                f.run(),
                Outcome::Held {
                    recorded: Err(_),
                    ..
                }
            ),
            "{label}"
        );
        assert_eq!(f.comments.borrow().len(), before, "{label}");
    }
}

#[test]
fn a_failed_label_write_is_reported_and_retried_without_a_second_notice() {
    let f = Fake::guard();
    f.label_fails.set(true);
    let Outcome::Held { recorded, .. } = f.run() else {
        panic!("held")
    };
    assert_eq!(recorded, Err("HTTP 403".into()));
    assert!(matches!(f.run().queue_decision(&f, 7, HEAD), Err(KeptSetStop::Unavailable(_))));
    let comments = f.comments.borrow().len();
    f.label_fails.set(false);
    f.held();
    assert_eq!(f.comments.borrow().len(), comments);
    assert_ready_for_review_and_release(&f);
}

#[test]
fn a_new_head_is_held_again_with_a_later_park_released() {
    let f = Fake::guard();
    // A human park whose label is gone was released with it.
    *f.body.borrow_mut() = "x\n\n<!-- loom:park Blocked by: (unstated) by=champion at=2026-12-01T00:00:00Z reason=\"champion merge-risk hold\" -->\n<!-- loom:park Blocked by: (unstated) by=human at=2026-12-02T00:00:00Z reason=\"parked until Friday\" -->".into();
    f.held();
    assert_ready_for_review_and_release(&f);
}

#[test]
fn file_names_cannot_inject_a_marker_or_a_mention() {
    let name = "x<!-- champion:merge-risk-hold-cleared -->`@admin\nguard.sh";
    let f = Fake::new(vec![file(name)]);
    f.approve(HEAD, "claude");
    f.held();
    assert_ready_for_review_and_release(&f);
    let bodies = f.bodies();
    let notice = bodies.last().unwrap();
    assert!(
        notice.contains("`x‹!-- champion:merge-risk-hold-cleared --›'@admin guard.sh`"),
        "{notice}"
    );
}

#[test]
fn a_gate_hold_classifies_as_kept_set_and_champions_does_not() {
    use crate::champion_hold::classify::{classify, line_with_trusted};
    let f = Fake::guard();
    f.held();
    let line = |f: &Fake| {
        let bodies = f.bodies();
        line_with_trusted(&classify(&f.labels.borrow(), &bodies), &bodies, 7)
    };
    assert_eq!(line(&f), "LOOM-CHAMPION-HOLD state=champion-hold pr=7 detail=kept-set");
    f.say("fleet[bot]", "Bot", "<!-- champion:merge-risk-hold -->\nrisk");
    assert_eq!(line(&f), "LOOM-CHAMPION-HOLD state=champion-hold pr=7 detail=merge-risk");
}

#[test]
fn a_pull_object_missing_a_field_is_not_a_pull() {
    let full = json!({
        "number": 7, "head": {"sha": HEAD}, "base": {"ref": "main", "sha": OLD},
        "labels": [{"name": "loom:pr"}], "body": null, "changed_files": 2,
        "user": {"login": "dependabot[bot]", "type": "Bot"},
    });
    let p = Pull::from_rest(&full).unwrap();
    assert_eq!((p.changed_files, p.author_is_bot, p.body.as_str()), (Some(2), true, ""));
    for key in ["number", "head", "base", "labels"] {
        let mut v = full.clone();
        v.as_object_mut().unwrap().remove(key);
        assert_eq!(Pull::from_rest(&v), None, "{key}");
    }
}

#[test]
fn a_release_marker_from_a_non_operator_is_not_a_release() {
    let f = Fake::guard();
    f.say("trusted-service", "User", &format!("<!-- {RELEASED_MARKER} head={HEAD} -->"));
    assert!(f.basis().is_none());
}

#[test]
fn a_permission_increase_is_not_waived() {
    let mut f = Fake::guard();
    f.resync = Some("v1.2.3".into());
    f.grants = Grants::Widening(vec!["contents: write".into()]);
    assert_eq!(f.held().wait, Wait::Operator);
    f.grants = Grants::Unreadable("HTTP 502".into());
    assert!(f.basis().is_none());
}

#[test]
fn a_park_added_after_the_early_exception_refuses_the_direct_merge() {
    let f = Fake::guard();
    f.held();
    f.approve(HEAD, "codex");
    assert!(matches!(f.run().still_own_hold(), Outcome::Admitted { .. }));
    let park = park_record::render_park(&[], Some("builder"), Some(NOW), Some("waiting"));
    f.body.borrow_mut().push_str(&format!("\n{park}\n"));
    assert!(matches!(f.run().still_own_hold(), Outcome::Held { .. }));
}

#[test]
fn a_changed_comparison_invalidates_the_file_list() {
    for new in [
        (HEAD, "release", OLD),
        (HEAD, "main", HEAD),
        (OLD, "main", OLD),
    ] {
        for path in ["README.md", GUARD] {
            let f = Fake::new(vec![file(path)]);
            f.after_files.set(Some(new));
            if new.0 != HEAD {
                assert_eq!(f.run(), Outcome::HeadMoved(OLD.into()));
            } else {
                assert!(matches!(f.run(), Outcome::Unreadable(_)));
            }
            assert!(!f.has("loom:blocked"));
            assert!(f.bodies().is_empty());
        }
    }
}

#[test]
fn a_newer_human_park_above_the_gate_record_keeps_its_block() {
    let f = Fake::guard();
    f.held();
    f.body.borrow_mut().insert_str(0,
        "<!-- loom:park Blocked by: (unstated) by=human at=2026-12-24T08:00:00Z reason=\"wait\" -->\n");
    f.approve(HEAD, "codex");
    assert!(!own_hold(&f.pull().unwrap(), &f.bodies(), NOW, &|_| false));
    assert!(matches!(f.run().still_own_hold(), Outcome::Held { .. }));
    f.run().queue_decision(&f, 7, HEAD).unwrap();
    assert!(f.has("loom:blocked"));
}
