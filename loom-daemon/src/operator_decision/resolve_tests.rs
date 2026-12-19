use super::*;
use crate::comment_trust::TrustPolicy;
use crate::forge_identity::FleetLogins;
use crate::operator_decision::resolution::tests::{body, graphql_history};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

#[derive(Default)]
struct State {
    view: IssueView,
    /// Comments per issue: `(issue, comment)` pairs, oldest first.
    comments: Vec<(u64, Value)>,
    /// The body's edit history, any order (the fallback sorts it).
    history: Vec<BodyEdit>,
    permissions: HashMap<(String, String), String>,
    /// Author JSON stamped on a comment this fake posts.
    poster: Value,
    log: Vec<String>,
}

struct Fake(Rc<RefCell<State>>);

impl ResolveForge for Fake {
    fn repo(&mut self) -> Result<String, String> {
        Ok("Acme/Widgets".into())
    }
    fn view(&mut self, _: u64) -> Result<IssueView, String> {
        Ok(self.0.borrow().view.clone())
    }
    fn comments(&mut self, issue: u64) -> Result<Vec<Value>, String> {
        Ok(self
            .0
            .borrow()
            .comments
            .iter()
            .filter(|(n, _)| *n == issue)
            .map(|(_, c)| c.clone())
            .collect())
    }
    fn body_history(&mut self, _: u64) -> Result<Vec<BodyEdit>, String> {
        let mut s = self.0.borrow_mut();
        s.log.push("history".into());
        Ok(s.history.clone())
    }
    fn collaborator_permission(&mut self, repo: &str, login: &str) -> Option<String> {
        self.0
            .borrow()
            .permissions
            .get(&(repo.to_owned(), login.to_owned()))
            .cloned()
    }
    fn post_comment(&mut self, issue: u64, b: &str) -> Result<(), String> {
        let mut s = self.0.borrow_mut();
        s.log.push("post".into());
        let mut c = s.poster.clone();
        c["body"] = json!(b);
        s.comments.push((issue, c));
        Ok(())
    }
    fn remove_label(&mut self, _: u64, l: &str) -> Result<(), String> {
        let mut s = self.0.borrow_mut();
        s.log.push(format!("remove:{l}"));
        s.view.labels.retain(|x| x != l);
        Ok(())
    }
}

fn operator() -> Value {
    json!({"user": {"login": "rjwalters", "type": "User"}, "author_association": "OWNER"})
}
fn bot() -> Value {
    json!({"user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"}, "author_association": "NONE"})
}

fn state(poster: Value) -> Rc<RefCell<State>> {
    Rc::new(RefCell::new(State {
        view: IssueView {
            title: "hermit: drop the legacy cache".into(),
            body: body("w"),
            labels: vec!["loom:hermit".into(), DECISION_LABEL.into()],
        },
        poster,
        ..State::default()
    }))
}

fn policy() -> TrustPolicy {
    TrustPolicy::new(FleetLogins::of(&crate::forge_identity::Roster::default()), None, Vec::new())
}

fn req(option: &str) -> ResolveRequest {
    ResolveRequest {
        issue: 7,
        option: option.into(),
        effect: Effect::Proceed,
        release: false,
        dry_run: false,
    }
}

struct Out {
    code: i32,
    out: String,
    err: String,
}

fn run(s: &Rc<RefCell<State>>, r: &ResolveRequest, confirm: &mut dyn FnMut(&str) -> bool) -> Out {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = resolve(&mut Fake(s.clone()), &policy(), r, confirm, &mut o, &mut e);
    Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    }
}

fn yes(_: &str) -> bool {
    true
}

fn posts(s: &Rc<RefCell<State>>) -> usize {
    s.borrow().log.iter().filter(|l| *l == "post").count()
}

#[test]
fn dry_run_shows_the_review_and_touches_nothing() {
    let s = state(operator());
    let mut r = req("keep");
    r.dry_run = true;
    let o = run(&s, &r, &mut |_| panic!("a dry run asks nothing"));
    assert_eq!(o.code, 0, "{}", o.err);
    for k in [
        "OPTION=keep",
        "OPTION_LABEL=Option keep",
        "OPTION_WHY=w",
        "EFFECT=proceed",
        "DECISION_DIGEST=",
        "SCOPE_DIGEST=",
        "DRY_RUN=true",
    ] {
        assert!(o.out.contains(k), "{k} in {}", o.out);
    }
    assert!(s.borrow().log.is_empty());
}

#[test]
fn an_unconfirmed_review_records_nothing() {
    let s = state(operator());
    let o = run(&s, &req("keep"), &mut |_| false);
    assert_eq!(o.code, exit::REFUSED);
    assert!(s.borrow().log.is_empty());
}

#[test]
fn records_verifies_then_releases_in_that_order() {
    let s = state(operator());
    let mut r = req("keep");
    r.release = true;
    let mut asked = None;
    let o = run(&s, &r, &mut |e| {
        asked = Some(e.to_string());
        true
    });
    assert_eq!(o.code, 0, "{}", o.err);
    assert_eq!(asked.as_deref(), Some("keep"), "the operator confirms the option id");
    assert!(o.out.contains("RECORDED=true") && o.out.contains("VERIFIED=true"));
    assert!(o.out.contains("RELEASED=true"));
    assert_eq!(s.borrow().log, ["post", &format!("remove:{DECISION_LABEL}")]);
}

#[test]
fn a_retry_keeps_a_single_effective_receipt() {
    let s = state(operator());
    assert_eq!(run(&s, &req("keep"), &mut yes).code, 0);
    let again = run(&s, &req("keep"), &mut yes);
    assert_eq!(again.code, 0, "{}", again.err);
    assert!(again.out.contains("RECORDED=already"));
    assert_eq!(posts(&s), 1);
}

#[test]
fn a_different_standing_resolution_is_refused_not_stacked() {
    let s = state(operator());
    assert_eq!(run(&s, &req("keep"), &mut yes).code, 0);
    let o = run(&s, &req("drop"), &mut yes);
    assert_eq!(o.code, exit::REFUSED, "{}", o.err);
    assert_eq!(posts(&s), 1);
}

#[test]
fn a_scope_change_between_review_and_recording_is_refused() {
    let s = state(operator());
    let racer = s.clone();
    let o = run(&s, &req("keep"), &mut |_| {
        let mut st = racer.borrow_mut();
        st.view.body = st.view.body.replace("Remove it.", "Remove it and more.");
        true
    });
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.err.contains("changed"), "{}", o.err);
    assert_eq!(posts(&s), 0);
}

#[test]
fn a_label_or_comment_change_between_review_and_recording_is_not_a_scope_change() {
    let s = state(operator());
    let racer = s.clone();
    let o = run(&s, &req("keep"), &mut |_| {
        let mut st = racer.borrow_mut();
        st.view.labels.push("loom:important".into());
        st.comments
            .push((7, json!({"body": "hello", "user": {"login": "x", "type": "User"}})));
        true
    });
    assert_eq!(o.code, 0, "{}", o.err);
}

#[test]
fn an_option_that_is_not_published_is_refused() {
    let s = state(operator());
    let o = run(&s, &req("ghost"), &mut yes);
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.err.contains("keep, drop"), "{}", o.err);
    assert!(s.borrow().log.is_empty());
}

#[test]
fn an_unreadable_decision_is_refused_and_names_why() {
    let s = state(operator());
    s.borrow_mut().view.body = "just prose".into();
    let o = run(&s, &req("keep"), &mut yes);
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.err.contains("decision"), "{}", o.err);
    // A block-less body may read the edit history (#15108); it records nothing.
    assert!(s.borrow().log.iter().all(|l| *l != "post"), "{:?}", s.borrow().log);
}

#[test]
fn a_posting_account_the_forge_does_not_call_an_operator_never_releases() {
    let s = state(bot());
    let mut r = req("keep");
    r.release = true;
    let o = run(&s, &r, &mut yes);
    assert_eq!(o.code, UNVERIFIED, "{}", o.err);
    assert!(s.borrow().log.iter().all(|l| !l.starts_with("remove:")), "{:?}", s.borrow().log);
    assert!(s.borrow().view.labels.iter().any(|l| l == DECISION_LABEL));
}

#[test]
fn release_is_only_for_a_proceed_resolution() {
    let s = state(operator());
    let mut r = req("drop");
    r.effect = Effect::Reject;
    r.release = true;
    assert_eq!(run(&s, &r, &mut yes).code, exit::USAGE);
    assert!(s.borrow().log.is_empty());
}

#[test]
fn a_non_proceed_resolution_is_recorded_without_release() {
    let s = state(operator());
    let mut r = req("drop");
    r.effect = Effect::Defer;
    let o = run(&s, &r, &mut yes);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(s.borrow().view.labels.iter().any(|l| l == DECISION_LABEL));
}

// --- #15108: the history fallback and the batch form ---

/// The issue body after an attended ruling replaced the decision block.
fn ruled_body() -> String {
    "## Operator ruling\n\nkeep: the design stands.\n".into()
}

fn edit(at: &str, login: &str, assoc: &str, body: String) -> BodyEdit {
    BodyEdit {
        body,
        edited_at: at.into(),
        editor: json!({"user": {"login": login, "type": "User"}, "author_association": assoc}),
    }
}

fn history_state(poster: Value) -> Rc<RefCell<State>> {
    let s = state(poster);
    s.borrow_mut().view.body = ruled_body();
    s.borrow_mut().history = vec![
        // Newest first, as the GraphQL `last:` window returns them: the
        // ruling edit's own snapshot has no block; the one before it does.
        edit("2026-11-23T20:09:12Z", "rjwalters", "OWNER", ruled_body()),
        edit("2026-11-23T17:44:00Z", "rjwalters", "OWNER", body("w")),
    ];
    s
}

#[test]
fn a_body_with_a_block_never_reads_the_edit_history() {
    let s = state(operator());
    assert_eq!(run(&s, &req("keep"), &mut yes).code, 0);
    assert!(!s.borrow().log.iter().any(|l| l == "history"), "{:?}", s.borrow().log);
}

#[test]
fn a_ruling_that_replaced_the_block_resolves_from_the_history() {
    let s = history_state(operator());
    let o = run(&s, &req("keep"), &mut yes);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.out.contains("RECORDED=true") && o.out.contains("VERIFIED=true"), "{}", o.out);
    // The digests bind to the exact text the operator reviewed: the version
    // that carried the block, not the ruling that replaced it.
    let cur = current("acme/widgets", 7, "hermit: drop the legacy cache", &body("w")).unwrap();
    assert!(
        o.out
            .contains(&format!("DECISION_DIGEST={}", cur.decision_digest)),
        "{}",
        o.out
    );
    assert!(
        o.out
            .contains(&format!("SCOPE_DIGEST={}", cur.scope_digest)),
        "{}",
        o.out
    );
}

#[test]
fn resolve_recovers_a_graphql_edit_by_a_repository_writer() {
    let s = state(operator());
    {
        let mut state = s.borrow_mut();
        state.view.body = ruled_body();
        state.history = graphql_history("repo-writer", "User", &body("w"));
        state
            .permissions
            .insert(("acme/widgets".into(), "repo-writer".into()), "write".into());
    }
    let o = run(&s, &req("keep"), &mut yes);
    assert_eq!(o.code, 0, "{}", o.err);
    assert!(o.out.contains("VERIFIED=true"), "{}", o.out);
}

#[test]
fn no_block_and_no_recoverable_history_refuses_naming_the_fix() {
    let s = state(operator());
    s.borrow_mut().view.body = "just a ruling, the block is gone".into();
    let o = run(&s, &req("keep"), &mut yes);
    assert_eq!(o.code, exit::REFUSED);
    assert!(
        o.err.contains("edit history") && o.err.contains("operator-decision apply"),
        "{}",
        o.err
    );
    assert!(s.borrow().log.iter().all(|l| *l != "post"));
}

#[test]
fn a_history_block_from_an_untrusted_editor_is_refused_and_named() {
    let s = history_state(operator());
    s.borrow_mut().history[1] = edit("2026-11-23T17:44:00Z", "rando", "NONE", body("w"));
    let o = run(&s, &req("keep"), &mut yes);
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.err.contains("`rando`"), "{}", o.err);
    assert!(s.borrow().log.iter().all(|l| *l != "post"));
}

#[test]
fn a_body_that_still_carries_a_block_stays_authoritative() {
    let s = history_state(operator());
    // A malformed block in the body must NOT fall back to the history.
    s.borrow_mut().view.body = "```decision\nnot json\n```\n".into();
    let o = run(&s, &req("keep"), &mut yes);
    assert_eq!(o.code, exit::REFUSED);
    assert!(
        !s.borrow().log.iter().any(|l| l == "history"),
        "a present block must not read the history: {:?}",
        s.borrow().log
    );
}

fn batch(items: &[(u64, &str)], dry_run: bool) -> BatchRequest {
    BatchRequest {
        items: items
            .iter()
            .map(|(n, opt)| ResolveItem {
                repo: "acme/widgets".into(),
                repo_explicit: Some(true),
                issue: *n,
                option: (*opt).into(),
            })
            .collect(),
        effect: Effect::Proceed,
        release: false,
        dry_run,
    }
}

fn run_batch(
    s: &Rc<RefCell<State>>,
    req: &BatchRequest,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Out {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let policy = policy();
    let mut forge_for = |_: &ResolveItem| -> Box<dyn ResolveForge> { Box::new(Fake(s.clone())) };
    let code = resolve_batch(&mut forge_for, &policy, req, confirm, &mut o, &mut e);
    Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    }
}

#[test]
fn a_batch_reviews_every_item_then_records_with_one_confirmation() {
    let s = state(operator());
    let r = batch(&[(7, "keep"), (8, "ghost"), (9, "drop")], false);
    let mut asked = None;
    let o = run_batch(&s, &r, &mut |e| {
        asked = Some(e.to_string());
        true
    });
    // The refused middle item does not stop the others.
    assert_eq!(o.code, exit::REFUSED);
    assert_eq!(
        asked.as_deref(),
        Some("resolve 2"),
        "one confirmation, naming the reviewed count"
    );
    assert!(o.out.contains("ITEM=1/3") && o.out.contains("ITEM=3/3"), "{}", o.out);
    assert!(
        o.out.contains("BATCH_ITEMS=3") && o.out.contains("BATCH_REVIEWED=2"),
        "{}",
        o.out
    );
    assert!(o.out.contains("BATCH_RECORDED=2"), "{}", o.out);
    assert_eq!(posts(&s), 2);
    assert!(o.err.contains("ghost"), "{}", o.err);
}

#[test]
fn a_batch_confirmation_a_single_option_id_cannot_satisfy() {
    let s = state(operator());
    let r = batch(&[(7, "keep")], false);
    // Even an option id literally spelled `resolve` cannot match: the batch
    // expects `resolve <count>`, and ids carry no spaces.
    let o = run_batch(&s, &r, &mut |e| {
        assert!(e.starts_with("resolve "));
        false
    });
    assert_eq!(o.code, exit::REFUSED);
    assert_eq!(posts(&s), 0);
}

#[test]
fn a_batch_dry_run_reviews_everything_and_records_nothing() {
    let s = state(operator());
    let r = batch(&[(7, "keep"), (8, "ghost")], true);
    let o = run_batch(&s, &r, &mut |_| panic!("a dry run asks nothing"));
    assert_eq!(o.code, exit::REFUSED, "the refused item still fails the run");
    assert!(
        o.out.contains("BATCH_REVIEWED=1") && o.out.contains("DRY_RUN=true"),
        "{}",
        o.out
    );
    assert!(s.borrow().log.iter().all(|l| *l != "post"), "{:?}", s.borrow().log);
}

#[test]
fn an_unconfirmed_batch_records_nothing() {
    let s = state(operator());
    let r = batch(&[(7, "keep"), (8, "keep")], false);
    let o = run_batch(&s, &r, &mut |_| false);
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.err.contains("not confirmed"), "{}", o.err);
    assert_eq!(posts(&s), 0);
}

#[test]
fn parse_items_reads_lines_comments_and_blank_lines() {
    let items = parse_items(
        "# slate for 2026-11-23\n\nAcme/Widgets#7 = keep\nother/repo#12=drop\n# done\n",
    )
    .unwrap();
    assert_eq!(
        items,
        vec![
            ResolveItem {
                repo: "acme/widgets".into(),
                repo_explicit: Some(true),
                issue: 7,
                option: "keep".into()
            },
            ResolveItem {
                repo: "other/repo".into(),
                repo_explicit: Some(true),
                issue: 12,
                option: "drop".into()
            },
        ]
    );
    for bad in [
        "acme/widgets#7",
        "acme#7=keep",
        "acme/widgets#0=keep",
        "acme/widgets#seven=keep",
        "justtext=keep",
        "acme/widgets#7=",
        "#only comments\n\n",
    ] {
        assert!(parse_items(bad).is_err(), "{bad}");
    }
}

// --- #15385: batch per-item summary table, multi-repo failures, and retry block ---

#[derive(Default)]
struct MultiRepoState {
    views: HashMap<(String, u64), IssueView>,
    view_errors: VecDeque<Option<&'static str>>,
    comments: HashMap<(String, u64), Vec<Value>>,
    next_post_errors: HashMap<(String, u64), String>,
    remove_label_errors: HashMap<(String, u64), String>,
    poster: Value,
    log: Vec<String>,
}

impl MultiRepoState {
    fn with_issues(items: &[(&str, u64)], poster: Value) -> Rc<RefCell<Self>> {
        let mut s = Self {
            poster,
            ..Self::default()
        };
        for (repo, issue) in items {
            s.views.insert(
                (repo.to_ascii_lowercase(), *issue),
                IssueView {
                    title: format!("decision on {repo}#{issue}"),
                    body: body("w"),
                    labels: vec!["loom:hermit".into(), DECISION_LABEL.into()],
                },
            );
        }
        Rc::new(RefCell::new(s))
    }

    fn comment_count(&self, repo: &str, issue: u64) -> usize {
        self.comments
            .get(&(repo.to_ascii_lowercase(), issue))
            .map_or(0, Vec::len)
    }

    fn is_held(&self, repo: &str, issue: u64) -> bool {
        self.views
            .get(&(repo.to_ascii_lowercase(), issue))
            .is_some_and(|v| v.labels.iter().any(|l| l == DECISION_LABEL))
    }
}

struct MultiRepoFake {
    repo: String,
    state: Rc<RefCell<MultiRepoState>>,
}

impl ResolveForge for MultiRepoFake {
    fn repo(&mut self) -> Result<String, String> {
        Ok(self.repo.clone())
    }

    fn view(&mut self, issue: u64) -> Result<IssueView, String> {
        let key = (self.repo.to_ascii_lowercase(), issue);
        let mut state = self.state.borrow_mut();
        if let Some(error) = state.view_errors.pop_front().flatten() {
            return Err(error.into());
        }
        state
            .views
            .get(&key)
            .cloned()
            .ok_or_else(|| format!("issue {repo}#{issue} not found", repo = self.repo))
    }

    fn comments(&mut self, issue: u64) -> Result<Vec<Value>, String> {
        let key = (self.repo.to_ascii_lowercase(), issue);
        Ok(self
            .state
            .borrow()
            .comments
            .get(&key)
            .cloned()
            .unwrap_or_default())
    }

    fn body_history(&mut self, _: u64) -> Result<Vec<BodyEdit>, String> {
        Ok(Vec::new())
    }

    fn collaborator_permission(&mut self, _: &str, _: &str) -> Option<String> {
        unreachable!("this forge returns an empty edit history")
    }

    fn post_comment(&mut self, issue: u64, b: &str) -> Result<(), String> {
        let key = (self.repo.to_ascii_lowercase(), issue);
        let mut s = self.state.borrow_mut();
        s.log.push(format!("post:{}#{issue}", key.0));
        if let Some(msg) = s.next_post_errors.remove(&key) {
            return Err(msg);
        }
        let mut c = s.poster.clone();
        c["body"] = json!(b);
        s.comments.entry(key).or_default().push(c);
        Ok(())
    }

    fn remove_label(&mut self, issue: u64, l: &str) -> Result<(), String> {
        let key = (self.repo.to_ascii_lowercase(), issue);
        let mut s = self.state.borrow_mut();
        s.log.push(format!("remove:{}#{issue}:{l}", key.0));
        if let Some(msg) = s.remove_label_errors.get(&key) {
            return Err(msg.clone());
        }
        if let Some(v) = s.views.get_mut(&key) {
            v.labels.retain(|x| x != l);
        }
        Ok(())
    }
}

fn run_multi_batch(
    s: &Rc<RefCell<MultiRepoState>>,
    req: &BatchRequest,
    confirm: &mut dyn FnMut(&str) -> bool,
) -> Out {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let policy = policy();
    let mut forge_for = |item: &ResolveItem| -> Box<dyn ResolveForge> {
        Box::new(MultiRepoFake {
            repo: item.repo.clone(),
            state: s.clone(),
        })
    };
    let code = resolve_batch(&mut forge_for, &policy, req, confirm, &mut o, &mut e);
    Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    }
}

fn multi_items(specs: &[(&str, u64, &str)]) -> Vec<ResolveItem> {
    specs
        .iter()
        .map(|(repo, issue, opt)| ResolveItem {
            repo: (*repo).to_string(),
            repo_explicit: Some(true),
            issue: *issue,
            option: (*opt).to_string(),
        })
        .collect()
}

// Match the operator-visible format even when testing a resolver that predates it.
const RETRY_HEADER: &str = "# --- BEGIN RETRY --from ---";

fn summary_rows(out: &str) -> Vec<&str> {
    let mut lines = out.lines();
    let Some(_) = lines.find(|l| *l == "BATCH_SUMMARY") else {
        return Vec::new();
    };
    // Skip column header line.
    let _header = lines.next();
    lines
        .take_while(|l| !l.is_empty() && *l != RETRY_HEADER)
        .collect()
}

fn retry_block(out: &str) -> Option<String> {
    let mut lines = out.lines();
    let begin = lines.find(|l| *l == RETRY_HEADER)?;
    let mut block = vec![begin];
    for line in lines {
        block.push(line);
        if line == "# --- END RETRY --from ---" {
            return Some(block.join("\n"));
        }
    }
    None
}

#[test]
fn a_partial_post_confirmation_batch_reports_every_row_and_emits_a_parseable_retry_block() {
    let specs = [
        ("acme/alpha", 812, "keep"),
        ("acme/beta", 26, "keep"),
        ("acme/gamma", 101, "keep"),
        ("acme/gamma", 98, "keep"),
        ("acme/delta", 331, "keep"),
    ];
    let issues: Vec<(&str, u64)> = specs.iter().map(|(r, n, _)| (*r, *n)).collect();
    let s = MultiRepoState::with_issues(&issues, operator());
    {
        let mut st = s.borrow_mut();
        st.next_post_errors
            .insert(("acme/gamma".into(), 101), "HTTP 403 secondary rate limit on #101".into());
        st.next_post_errors
            .insert(("acme/gamma".into(), 98), "HTTP 403 secondary rate limit on #98".into());
    }

    let req = BatchRequest {
        items: multi_items(&specs),
        effect: Effect::Proceed,
        release: true,
        dry_run: false,
    };
    let mut asked = None;
    let first = run_multi_batch(&s, &req, &mut |e| {
        asked = Some(e.to_string());
        true
    });

    assert_eq!(asked.as_deref(), Some("resolve 5"));
    assert_eq!(first.code, exit::FORGE, "{}", first.err);
    assert!(first.out.contains("BATCH_ITEMS=5"), "{}", first.out);
    assert!(first.out.contains("BATCH_REVIEWED=5"), "{}", first.out);
    assert!(first.out.contains("BATCH_RECORDED=3"), "{}", first.out);
    assert!(first.out.contains("BATCH_FAILED=2"), "{}", first.out);

    // Three verified receipts (including the item after both failures), two missing.
    {
        let st = s.borrow();
        assert_eq!(st.comment_count("acme/alpha", 812), 1);
        assert_eq!(st.comment_count("acme/beta", 26), 1);
        assert_eq!(st.comment_count("acme/gamma", 101), 0);
        assert_eq!(st.comment_count("acme/gamma", 98), 0);
        assert_eq!(st.comment_count("acme/delta", 331), 1);
        assert!(!st.is_held("acme/alpha", 812));
        assert!(!st.is_held("acme/beta", 26));
        assert!(st.is_held("acme/gamma", 101));
        assert!(st.is_held("acme/gamma", 98));
        assert!(!st.is_held("acme/delta", 331));
    }

    let rows = summary_rows(&first.out);
    assert_eq!(rows.len(), 5, "expected 5 summary rows:\n{}", first.out);
    assert!(rows[0].starts_with("acme/alpha#812=keep "));
    assert!(rows[0].contains("ok") && rows[0].contains("verified") && rows[0].contains("released"));
    assert!(rows[1].starts_with("acme/beta#26=keep "));
    assert!(rows[1].contains("ok") && rows[1].contains("verified") && rows[1].contains("released"));
    assert!(rows[2].starts_with("acme/gamma#101=keep "));
    assert!(
        rows[2].contains("failed")
            && rows[2].contains("unverified")
            && rows[2].contains("HTTP 403 secondary rate limit on #101"),
        "{}",
        rows[2]
    );
    assert!(rows[3].starts_with("acme/gamma#98=keep "));
    assert!(
        rows[3].contains("failed")
            && rows[3].contains("unverified")
            && rows[3].contains("HTTP 403 secondary rate limit on #98"),
        "{}",
        rows[3]
    );
    assert!(rows[4].starts_with("acme/delta#331=keep "));
    assert!(rows[4].contains("ok") && rows[4].contains("verified") && rows[4].contains("released"));

    // Feed the printed retry block directly to parse_items.
    let block = retry_block(&first.out).expect("retry block printed on partial failure");
    assert!(
        block.contains("--effect proceed --release"),
        "retry block must show original effect and release settings:\n{block}"
    );
    let retry_items = parse_items(&block).expect("retry block must parse directly as --from");
    assert_eq!(
        retry_items,
        multi_items(&[("acme/gamma", 101, "keep"), ("acme/gamma", 98, "keep")])
    );

    // Rerun with the same options after the transient post failures.
    let retry_req = BatchRequest {
        items: retry_items,
        effect: req.effect,
        release: req.release,
        dry_run: false,
    };
    let mut retry_asked = None;
    let second = run_multi_batch(&s, &retry_req, &mut |e| {
        retry_asked = Some(e.to_string());
        true
    });

    assert_eq!(retry_asked.as_deref(), Some("resolve 2"));
    assert_eq!(second.code, exit::OK, "{}", second.err);
    assert!(second.out.contains("BATCH_RECORDED=2"), "{}", second.out);
    assert!(second.out.contains("BATCH_FAILED=0"), "{}", second.out);
    assert!(
        retry_block(&second.out).is_none(),
        "retry block must be omitted when all items succeed:\n{}",
        second.out
    );

    // All five items now have exactly one receipt each and no remaining holds.
    let st = s.borrow();
    for (repo, issue, _) in &specs {
        assert_eq!(st.comment_count(repo, *issue), 1, "{repo}#{issue}");
        assert!(!st.is_held(repo, *issue), "{repo}#{issue} still held");
    }
}

#[test]
fn retry_omits_a_failed_request_completed_by_a_later_duplicate() {
    let s = MultiRepoState::with_issues(&[("acme/r", 7), ("acme/r", 8)], operator());
    for issue in [7, 8] {
        s.borrow_mut()
            .next_post_errors
            .insert(("acme/r".into(), issue), "first post failed".into());
    }
    let req = BatchRequest {
        items: parse_items("acme/r#7=keep\nacme/r#8=keep\nacme/r#7=keep").unwrap(),
        effect: Effect::Proceed,
        release: true,
        dry_run: false,
    };
    let result = run_multi_batch(&s, &req, &mut yes);
    assert_eq!(result.code, exit::FORGE);
    let rows: Vec<_> = summary_rows(&result.out)
        .into_iter()
        .map(|row| row.split_whitespace().take(4).collect::<Vec<_>>())
        .collect();
    assert_eq!(
        rows,
        [
            ["acme/r#7=keep", "failed", "unverified", "skipped"],
            ["acme/r#8=keep", "failed", "unverified", "skipped"],
            ["acme/r#7=keep", "ok", "verified", "released"],
        ]
    );
    let state = s.borrow();
    assert_eq!(state.comment_count("acme/r", 7), 1);
    assert!(!state.is_held("acme/r", 7));
    assert_eq!(state.comment_count("acme/r", 8), 0);
    assert!(state.is_held("acme/r", 8));

    let block = retry_block(&result.out).expect("issue 8 still needs a retry");
    assert_eq!(parse_items(&block).unwrap(), multi_items(&[("acme/r", 8, "keep")]));
}

#[test]
fn retry_uses_completion_order_when_a_duplicate_issue_read_fails() {
    // The second review precedes the first record. The second record follows it.
    for (read_errors, confirmation, failure_phase, needs_retry) in [
        (vec![None, Some("read failed")], "resolve 1", "review:", false),
        (vec![None, None, None, Some("read failed")], "resolve 2", "record:", true),
    ] {
        let s = MultiRepoState::with_issues(&[("acme/r", 7)], operator());
        s.borrow_mut().view_errors = read_errors.into();
        let req = BatchRequest {
            items: parse_items("acme/r#7=keep\nacme/r#7=keep").unwrap(),
            effect: Effect::Proceed,
            release: true,
            dry_run: false,
        };
        let result = run_multi_batch(&s, &req, &mut |expected| expected == confirmation);
        assert_eq!(result.code, exit::FORGE, "{}", result.err);
        assert_eq!(s.borrow().comment_count("acme/r", 7), 1);
        assert!(!s.borrow().is_held("acme/r", 7));
        let rows = summary_rows(&result.out);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].split_whitespace().eq([
            "acme/r#7=keep",
            "ok",
            "verified",
            "released",
            "-"
        ]));
        assert!(rows[1].split_whitespace().take(5).eq([
            "acme/r#7=keep",
            "failed",
            "unverified",
            "skipped",
            failure_phase
        ]));
        let retry = retry_block(&result.out).map(|block| parse_items(&block).unwrap());
        assert_eq!(retry, needs_retry.then(|| vec![req.items[1].clone()]), "{failure_phase}");
    }
}

#[test]
fn a_batch_reports_review_refusal_in_order_and_counts_prior_receipts_as_recorded() {
    let s = MultiRepoState::with_issues(
        &[("acme/alpha", 7), ("acme/beta", 8), ("acme/gamma", 9)],
        operator(),
    );
    let req = BatchRequest {
        items: multi_items(&[
            ("acme/alpha", 7, "keep"),
            ("acme/beta", 8, "ghost"),
            ("acme/gamma", 9, "drop"),
        ]),
        effect: Effect::Defer,
        release: false,
        dry_run: false,
    };
    let o = run_multi_batch(&s, &req, &mut yes);
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.out.contains("BATCH_RECORDED=2"), "{}", o.out);
    assert!(o.out.contains("BATCH_FAILED=1"), "{}", o.out);

    let rows = summary_rows(&o.out);
    assert_eq!(rows.len(), 3, "{}", o.out);
    assert!(rows[0].starts_with("acme/alpha#7=keep ") && rows[0].contains("verified"));
    assert!(
        rows[1].starts_with("acme/beta#8=ghost ")
            && rows[1].contains("failed")
            && rows[1].contains("unverified")
            && rows[1].contains("review:")
            && rows[1].contains("ghost"),
        "{}",
        rows[1]
    );
    assert!(rows[2].starts_with("acme/gamma#9=drop ") && rows[2].contains("verified"));

    let block = retry_block(&o.out).expect("retry block printed");
    assert!(block.contains("--effect defer"), "{block}");
    assert!(!block.contains("--release"), "{block}");
    assert_eq!(parse_items(&block).unwrap(), multi_items(&[("acme/beta", 8, "ghost")]));

    // Rerunning the two already-recorded items counts matching prior receipts as recorded and omits retry.
    let rerun = BatchRequest {
        items: multi_items(&[("acme/alpha", 7, "keep"), ("acme/gamma", 9, "drop")]),
        effect: Effect::Defer,
        release: false,
        dry_run: false,
    };
    let o2 = run_multi_batch(&s, &rerun, &mut yes);
    assert_eq!(o2.code, exit::OK, "{}", o2.err);
    assert!(o2.out.contains("BATCH_RECORDED=2"), "{}", o2.out);
    assert!(o2.out.contains("BATCH_FAILED=0"), "{}", o2.out);
    assert!(retry_block(&o2.out).is_none(), "{}", o2.out);
    let rows2 = summary_rows(&o2.out);
    assert_eq!(rows2.len(), 2, "{}", o2.out);
    assert!(rows2[0].contains("verified(already)"), "{}", rows2[0]);
    assert!(rows2[1].contains("verified(already)"), "{}", rows2[1]);
    assert_eq!(s.borrow().comment_count("acme/alpha", 7), 1);
    assert_eq!(s.borrow().comment_count("acme/gamma", 9), 1);
}

#[test]
fn a_verified_receipt_with_failed_release_is_reported_separately_and_retry_finishes_release() {
    let s = MultiRepoState::with_issues(&[("acme/alpha", 7), ("acme/beta", 8)], operator());
    s.borrow_mut()
        .remove_label_errors
        .insert(("acme/beta".into(), 8), "HTTP 500 label endpoint down".into());

    let req = BatchRequest {
        items: multi_items(&[("acme/alpha", 7, "keep"), ("acme/beta", 8, "drop")]),
        effect: Effect::Proceed,
        release: true,
        dry_run: false,
    };
    let first = run_multi_batch(&s, &req, &mut yes);
    assert_eq!(first.code, exit::FORGE);
    assert!(first.out.contains("BATCH_RECORDED=2"), "{}", first.out);
    assert!(first.out.contains("BATCH_FAILED=1"), "{}", first.out);

    {
        let st = s.borrow();
        assert_eq!(st.comment_count("acme/alpha", 7), 1);
        assert_eq!(st.comment_count("acme/beta", 8), 1);
        assert!(!st.is_held("acme/alpha", 7));
        assert!(st.is_held("acme/beta", 8));
    }

    let rows = summary_rows(&first.out);
    assert_eq!(rows.len(), 2, "{}", first.out);
    let cols0: Vec<&str> = rows[0].split_whitespace().collect();
    assert_eq!(&cols0[..4], ["acme/alpha#7=keep", "ok", "verified", "released"], "{}", rows[0]);
    let cols1: Vec<&str> = rows[1].split_whitespace().collect();
    assert_eq!(&cols1[..4], ["acme/beta#8=drop", "failed", "verified", "failed"], "{}", rows[1]);
    assert!(
        rows[1].contains("release:") && rows[1].contains("HTTP 500 label endpoint down"),
        "{}",
        rows[1]
    );

    let block = retry_block(&first.out).expect("retry block printed for failed release");
    assert!(block.contains("--effect proceed --release"), "{block}");
    let retry_items = parse_items(&block).expect("retry block parses");
    assert_eq!(retry_items, multi_items(&[("acme/beta", 8, "drop")]));

    // Clear the release error and retry: reuses existing receipt and finishes release.
    s.borrow_mut().remove_label_errors.clear();
    let second = run_multi_batch(
        &s,
        &BatchRequest {
            items: retry_items,
            effect: Effect::Proceed,
            release: true,
            dry_run: false,
        },
        &mut yes,
    );
    assert_eq!(second.code, exit::OK, "{}", second.err);
    assert!(second.out.contains("RECORDED=already"), "{}", second.out);
    assert!(second.out.contains("RELEASED=true"), "{}", second.out);
    assert!(retry_block(&second.out).is_none(), "{}", second.out);
    let rows2 = summary_rows(&second.out);
    assert_eq!(rows2.len(), 1, "{}", second.out);
    let retry_cols: Vec<&str> = rows2[0].split_whitespace().collect();
    assert_eq!(
        &retry_cols[..4],
        ["acme/beta#8=drop", "ok", "verified(already)", "released"],
        "{}",
        rows2[0]
    );
    assert_eq!(
        s.borrow().comment_count("acme/beta", 8),
        1,
        "retry must not post a second receipt"
    );
    assert!(!s.borrow().is_held("acme/beta", 8), "hold must be released");
}

#[test]
fn a_batch_preserves_first_nonzero_exit_code_across_review_and_record_failures() {
    let s = MultiRepoState::with_issues(
        &[("acme/alpha", 7), ("acme/beta", 8), ("acme/gamma", 9)],
        operator(),
    );
    s.borrow_mut()
        .next_post_errors
        .insert(("acme/beta".into(), 8), "HTTP 502 bad gateway".into());

    let req = BatchRequest {
        items: multi_items(&[
            ("acme/beta", 8, "keep"),
            ("acme/alpha", 7, "ghost"),
            ("acme/gamma", 9, "drop"),
        ]),
        effect: Effect::Proceed,
        release: false,
        dry_run: false,
    };
    let o = run_multi_batch(&s, &req, &mut yes);
    // Review-phase REFUSED (1) occurred before record-phase FORGE (4).
    assert_eq!(o.code, exit::REFUSED);
    assert!(o.out.contains("BATCH_RECORDED=1"), "{}", o.out);
    assert!(o.out.contains("BATCH_FAILED=2"), "{}", o.out);
    let rows = summary_rows(&o.out);
    assert_eq!(rows.len(), 3, "{}", o.out);
    assert!(rows[0].starts_with("acme/beta#8=keep ") && rows[0].contains("HTTP 502 bad gateway"));
    assert!(rows[1].starts_with("acme/alpha#7=ghost ") && rows[1].contains("review:"));
    assert!(rows[2].starts_with("acme/gamma#9=drop ") && rows[2].contains("verified"));

    let block = retry_block(&o.out).expect("retry block printed");
    assert_eq!(
        parse_items(&block).unwrap(),
        multi_items(&[("acme/beta", 8, "keep"), ("acme/alpha", 7, "ghost")])
    );
}

#[test]
fn an_attended_terminal_session_passes() {
    assert_eq!(check_attended(None, true, true), Ok(()));
}

#[test]
fn a_dispatched_marker_is_reported_even_in_a_terminal() {
    assert_eq!(
        check_attended(Some("LOOM_SWEEP_ID"), true, true),
        Err(Unattended::Dispatched("LOOM_SWEEP_ID"))
    );
}

#[test]
fn a_dispatched_marker_outranks_a_missing_terminal() {
    // A sweep child has no terminal either; it must read as dispatched, so
    // the CLI never offers it the paste-into-a-terminal hint (#15973).
    assert_eq!(
        check_attended(Some("LOOM_AGENT_SESSION_PID"), false, false),
        Err(Unattended::Dispatched("LOOM_AGENT_SESSION_PID"))
    );
}

#[test]
fn a_missing_terminal_on_either_stream_is_reported() {
    assert_eq!(check_attended(None, false, true), Err(Unattended::NoTerminal));
    assert_eq!(check_attended(None, true, false), Err(Unattended::NoTerminal));
}

#[test]
fn both_refusal_reasons_keep_their_wording() {
    assert_eq!(
        Unattended::Dispatched("LOOM_SWEEP_ID").to_string(),
        "LOOM_SWEEP_ID is set: this is a dispatched run, not an attended session"
    );
    assert_eq!(
        Unattended::NoTerminal.to_string(),
        "stdin/stderr is not a terminal: an operator must run this interactively"
    );
}

// --- #15384: `--prepare` and `--confirmation`, the attested path ---

use crate::operator_decision::attest::{
    self, Checker, NonceStore, Slate, TrustedKey, ATTESTATION_MARKER, SLATE_BEGIN, SLATE_END,
};
use crate::operator_decision::resolution::parse_marker;
use ed25519_dalek::Signer;

const ROUND: &[(&str, u64, &str)] = &[
    ("acme/alpha", 812, "keep"),
    ("acme/beta", 26, "drop"),
    ("acme/gamma", 101, "keep"),
];
const ROUND_ISSUES: &[(&str, u64)] = &[("acme/alpha", 812), ("acme/beta", 26), ("acme/gamma", 101)];

fn keypair(seed: u8) -> (TrustedKey, ed25519_dalek::SigningKey) {
    let sk = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    let public =
        format!("{}{}", attest::ED25519_PREFIX, hex::encode(sk.verifying_key().to_bytes()));
    (TrustedKey::parse("test-client", &public).unwrap(), sk)
}

/// An attestation file over `slate`, as a trusted client writes it.
fn attested(
    key: &TrustedKey,
    sk: &ed25519_dalek::SigningKey,
    slate: &Slate,
    response: &str,
) -> String {
    let document = slate.document();
    let sig = hex::encode(
        sk.sign(&attest::signed_message(response, &document))
            .to_bytes(),
    );
    format!(
        "{ATTESTATION_MARKER} v=1 key={} nonce={} slate={} response={response} sig={sig} -->\n{document}\n",
        key.id,
        slate.nonce,
        slate.digest()
    )
}

struct Ledger {
    dir: tempfile::TempDir,
    store: NonceStore,
}

fn ledger() -> Ledger {
    let dir = tempfile::tempdir().unwrap();
    let store = NonceStore::at(dir.path());
    Ledger { dir, store }
}

fn multi_forge(
    s: &Rc<RefCell<MultiRepoState>>,
) -> impl FnMut(&ResolveItem) -> Box<dyn ResolveForge> {
    let s = s.clone();
    move |item: &ResolveItem| -> Box<dyn ResolveForge> {
        Box::new(MultiRepoFake {
            repo: item.repo.clone(),
            state: s.clone(),
        })
    }
}

fn run_prepare(
    s: &Rc<RefCell<MultiRepoState>>,
    specs: &[(&str, u64, &str)],
    effect: Effect,
    release: bool,
    store: &NonceStore,
    now: u64,
) -> Out {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = prepare(
        &mut multi_forge(s),
        &policy(),
        &PrepareRequest {
            items: multi_items(specs),
            effect,
            release,
        },
        store,
        now,
        &mut o,
        &mut e,
    );
    Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    }
}

/// `--confirmation` as the CLI runs it: parse, then verify and record.
fn run_attested(s: &Rc<RefCell<MultiRepoState>>, checker: &Checker, text: &str, now: u64) -> Out {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = match attest::parse_attestation(text) {
        Ok(att) => {
            resolve_attested(&mut multi_forge(s), &policy(), checker, &att, now, &mut o, &mut e)
        }
        Err(why) => {
            let _ = writeln!(
                e,
                "operator-decision: REFUSED - the attestation does not parse: {why}; nothing \
                 was recorded"
            );
            exit::REFUSED
        }
    };
    Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    }
}

/// The slate `--prepare` printed between its delimiters.
fn prepared_slate(out: &str) -> Slate {
    let lines: Vec<&str> = out.lines().collect();
    let begin = lines.iter().position(|l| *l == SLATE_BEGIN).unwrap();
    let end = lines.iter().position(|l| *l == SLATE_END).unwrap();
    Slate::parse(&lines[begin + 1..end].join("\n")).unwrap()
}

fn assert_nothing_touched(s: &Rc<RefCell<MultiRepoState>>, issues: &[(&str, u64)]) {
    let st = s.borrow();
    assert!(
        st.log
            .iter()
            .all(|l| !l.starts_with("post:") && !l.starts_with("remove:")),
        "{:?}",
        st.log
    );
    assert!(st.comments.is_empty(), "{:?}", st.comments);
    for (repo, issue) in issues {
        assert!(st.is_held(repo, *issue), "{repo}#{issue} lost its hold");
    }
}

#[test]
fn prepare_reviews_without_recording_and_prints_a_complete_slate() {
    for (specs, effect, release) in [
        (ROUND, Effect::Proceed, true),
        (&ROUND[..1], Effect::Defer, false),
        (
            &[("acme/alpha", 812, "keep"), ("acme/gamma", 98, "drop")],
            Effect::Reject,
            false,
        ),
    ] {
        let issues: Vec<(&str, u64)> = specs.iter().map(|(r, n, _)| (*r, *n)).collect();
        let s = MultiRepoState::with_issues(&issues, operator());
        let l = ledger();
        let o = run_prepare(&s, specs, effect, release, &l.store, 1_000);
        assert_eq!(o.code, exit::OK, "{}", o.err);
        assert!(
            o.out.contains(&format!(
                "BATCH_ITEMS={}\nBATCH_REVIEWED={}\nRELEASE={release}\n",
                specs.len(),
                specs.len()
            )),
            "{}",
            o.out
        );
        assert!(!o.out.contains("RECORDED="), "a prepare records nothing: {}", o.out);
        assert!(o.out.contains("QUESTION=") && o.out.contains("OPTION_LABEL="), "{}", o.out);

        let slate = prepared_slate(&o.out);
        assert_eq!(slate.items.len(), specs.len());
        assert_eq!((slate.effect, slate.release), (effect, release));
        assert_eq!(slate.nonce.len(), 64);
        assert!(
            o.out.ends_with(&format!(
                "{}\nSLATE_DIGEST={}\n{SLATE_BEGIN}\n{}\n{SLATE_END}\n",
                attest::PREPARED,
                slate.digest(),
                slate.document()
            )),
            "the slate block closes the output: {}",
            o.out
        );
        for ((repo, issue, option), item) in specs.iter().zip(&slate.items) {
            let view = s.borrow().views[&(repo.to_string(), *issue)].clone();
            let cur = current(repo, *issue, &view.title, &view.body).unwrap();
            let opt = cur
                .decision
                .options
                .iter()
                .find(|o| o.id == *option)
                .unwrap();
            assert_eq!(
                (item.repo.as_str(), item.issue, item.option.as_str()),
                (*repo, *issue, *option)
            );
            assert_eq!(
                (item.decision.as_str(), item.option_digest.as_str(), item.scope.as_str()),
                (
                    cur.decision_digest.as_str(),
                    digest_option(opt).as_str(),
                    cur.scope_digest.as_str()
                ),
                "the slate binds the three digests the review showed"
            );
        }
        assert_nothing_touched(&s, &issues);
    }
}

#[test]
fn a_prepare_with_nothing_reviewed_prints_no_slate_and_keeps_the_exit_code() {
    let s = MultiRepoState::with_issues(&[("acme/alpha", 812)], operator());
    let l = ledger();
    let o = run_prepare(&s, &[("acme/alpha", 812, "ghost")], Effect::Proceed, false, &l.store, 1);
    assert_eq!(o.code, exit::REFUSED);
    assert!(!o.out.contains("PREPARE="), "{}", o.out);
    assert!(o.err.contains("ghost"), "{}", o.err);
    let o = run_prepare(&s, ROUND, Effect::Reject, true, &l.store, 1);
    assert_eq!(o.code, exit::USAGE, "--release needs --effect proceed");
    assert!(!o.out.contains("PREPARE="), "{}", o.out);
    assert!(s.borrow().log.is_empty(), "{:?}", s.borrow().log);
}

#[test]
fn a_valid_attestation_records_what_the_terminal_path_records() {
    let (key, sk) = keypair(9);
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let l = ledger();
    let p = run_prepare(&s, ROUND, Effect::Proceed, true, &l.store, 1_000);
    assert_eq!(p.code, exit::OK, "{}", p.err);
    let slate = prepared_slate(&p.out);
    assert_nothing_touched(&s, ROUND_ISSUES);

    let checker = Checker {
        key: &key,
        store: &l.store,
    };
    let o =
        run_attested(&s, &checker, &attested(&key, &sk, &slate, attest::RESPONSE_OPERATOR), 1_001);
    assert_eq!(o.code, exit::OK, "{}", o.err);
    for k in [
        "ITEM=1/3",
        "BATCH_ITEMS=3",
        "BATCH_REVIEWED=3",
        "RECORDED=true",
        "VERIFIED=true",
        "RELEASED=true",
        "BATCH_RECORDED=3",
        "BATCH_FAILED=0",
    ] {
        assert!(o.out.contains(k), "{k} in {}", o.out);
    }
    assert!(!o.out.contains("DRY_RUN") && !o.out.contains("PREPARE"), "{}", o.out);
    assert!(retry_block(&o.out).is_none(), "{}", o.out);
    {
        let st = s.borrow();
        for (repo, issue) in ROUND_ISSUES {
            assert_eq!(st.comment_count(repo, *issue), 1, "{repo}#{issue}");
            assert!(!st.is_held(repo, *issue), "{repo}#{issue} still held");
        }
        assert_eq!(st.log.iter().filter(|l| l.starts_with("post:")).count(), 3);
        assert_eq!(st.log.iter().filter(|l| l.starts_with("remove:")).count(), 3);
    }

    // The terminal path on an identical forge posts the same bytes, and the
    // gate's own verifier reads both the same way.
    let t = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let term = run_multi_batch(
        &t,
        &BatchRequest {
            items: multi_items(ROUND),
            effect: Effect::Proceed,
            release: true,
            dry_run: false,
        },
        &mut yes,
    );
    assert_eq!(term.code, exit::OK, "{}", term.err);
    for (repo, issue) in ROUND_ISSUES {
        let k = (repo.to_string(), *issue);
        let a = s.borrow().comments[&k][0].clone();
        let b = t.borrow().comments[&k][0].clone();
        assert_eq!(a["body"], b["body"], "{repo}#{issue}");
        let view = s.borrow().views[&k].clone();
        let cur = current(repo, *issue, &view.title, &view.body).unwrap();
        let r = parse_marker(a["body"].as_str().unwrap()).unwrap();
        let label = cur
            .decision
            .options
            .iter()
            .find(|o| o.id == r.option)
            .unwrap()
            .label
            .clone();
        assert_eq!(a["body"], json!(render_comment(&r, &label)));
        let read = |st: &MultiRepoState| {
            verify(&Evidence {
                current: Ok(cur.clone()),
                candidates: candidates(&policy(), &st.comments[&k]),
            })
            .status
        };
        assert_eq!(read(&s.borrow()), read(&t.borrow()));
        assert!(read(&s.borrow()).approves());
    }
}

#[test]
fn a_replayed_attestation_records_nothing_the_second_time() {
    let (key, sk) = keypair(10);
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let l = ledger();
    let p = run_prepare(&s, ROUND, Effect::Proceed, true, &l.store, 1_000);
    let slate = prepared_slate(&p.out);
    let text = attested(&key, &sk, &slate, attest::RESPONSE_OPERATOR);
    // Another instance of the ledger: the nonce state is on disk, not in memory.
    let again = NonceStore::at(l.dir.path());
    let first = run_attested(
        &s,
        &Checker {
            key: &key,
            store: &again,
        },
        &text,
        1_001,
    );
    assert_eq!(first.code, exit::OK, "{}", first.err);
    let second = run_attested(
        &s,
        &Checker {
            key: &key,
            store: &again,
        },
        &text,
        1_002,
    );
    assert_eq!(second.code, exit::REFUSED);
    assert!(second.err.contains("already used"), "{}", second.err);
    assert!(!second.out.contains("RECORDED="), "{}", second.out);
    let st = s.borrow();
    for (repo, issue) in ROUND_ISSUES {
        assert_eq!(st.comment_count(repo, *issue), 1, "{repo}#{issue}: one receipt, not two");
        assert!(!st.is_held(repo, *issue));
    }
    assert_eq!(st.log.iter().filter(|l| l.starts_with("remove:")).count(), 3);
}

/// Prepare, then present `text_for(slate)` at `now`: refused with `want` on
/// stderr, and not one receipt or hold removal.
fn refusal_case(
    configured: &TrustedKey,
    text_for: impl Fn(&Slate) -> String,
    now: u64,
    want: &str,
) {
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let l = ledger();
    let p = run_prepare(&s, ROUND, Effect::Proceed, true, &l.store, 1_000);
    assert_eq!(p.code, exit::OK, "{}", p.err);
    let slate = prepared_slate(&p.out);
    let o = run_attested(
        &s,
        &Checker {
            key: configured,
            store: &l.store,
        },
        &text_for(&slate),
        now,
    );
    assert_eq!(o.code, exit::REFUSED, "{want}: {}", o.err);
    assert!(o.err.contains(want), "{want} not in: {}", o.err);
    assert!(o.err.contains("nothing was recorded"), "{}", o.err);
    assert!(!o.out.contains("ITEM="), "a refused attestation never reviews: {}", o.out);
    assert_nothing_touched(&s, ROUND_ISSUES);
}

#[test]
fn the_rejection_matrix_records_nothing_and_releases_nothing() {
    let (key, sk) = keypair(11);
    let (other_key, other_sk) = keypair(12);
    let ok = |s: &Slate| attested(&key, &sk, s, attest::RESPONSE_OPERATOR);
    let released = |s: &Slate| {
        let mut other = s.clone();
        other.release = false;
        attested(&key, &sk, &other, attest::RESPONSE_OPERATOR)
    };
    let never_issued = |s: &Slate| {
        let mut ghost = s.clone();
        ghost.nonce = "00".repeat(32);
        attested(&key, &sk, &ghost, attest::RESPONSE_OPERATOR)
    };
    let ttl = attest::TTL_SECS;

    refusal_case(&key, |_| String::from("not an attestation"), 1_001, "does not parse");
    refusal_case(&key, |s| ok(s).replace("option=keep", "option=drop"), 1_001, "altered");
    refusal_case(&key, |s| format!("{} trailing", ok(s)), 1_001, "altered");
    refusal_case(
        &key,
        |s| ok(s).replace("response=operator", "response=auto"),
        1_001,
        "auto-selection",
    );
    refusal_case(&key, ok, 1_000 + ttl, "expired");
    refusal_case(&key, never_issued, 1_001, "never issued");
    refusal_case(&key, released, 1_001, "different slate");
    refusal_case(
        &key,
        |s| attested(&key, &other_sk, s, attest::RESPONSE_OPERATOR),
        1_001,
        "does not verify",
    );
    refusal_case(&other_key, ok, 1_001, "does not verify");
    refusal_case(
        &key,
        |s| ok(s).replace("key=test-client", "key=impostor"),
        1_001,
        "names key `impostor`",
    );
}

#[test]
fn a_refused_attestation_leaves_its_nonce_for_a_valid_one() {
    let (key, sk) = keypair(13);
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let l = ledger();
    let p = run_prepare(&s, ROUND, Effect::Proceed, false, &l.store, 1_000);
    let slate = prepared_slate(&p.out);
    let checker = Checker {
        key: &key,
        store: &l.store,
    };
    let mut other = slate.clone();
    other.release = true;
    for refused in [
        attested(&key, &sk, &other, attest::RESPONSE_OPERATOR),
        attested(&key, &sk, &slate, "auto"),
        attested(&key, &sk, &slate, attest::RESPONSE_OPERATOR).replace("issue=26", "issue=25"),
        String::from("garbage"),
    ] {
        let o = run_attested(&s, &checker, &refused, 1_001);
        assert_eq!(o.code, exit::REFUSED, "{refused}: {}", o.err);
    }
    assert_nothing_touched(&s, ROUND_ISSUES);
    let o =
        run_attested(&s, &checker, &attested(&key, &sk, &slate, attest::RESPONSE_OPERATOR), 1_010);
    assert_eq!(o.code, exit::OK, "{}", o.err);
    assert!(o.out.contains("BATCH_RECORDED=3"), "{}", o.out);
    assert!(
        o.out.contains("RELEASE=false") && !o.out.contains("RELEASED="),
        "the slate's release choice is honoured: {}",
        o.out
    );
    assert!(s.borrow().log.iter().all(|l| !l.starts_with("remove:")));
}

#[test]
fn an_issue_edited_between_prepare_and_confirm_is_refused_for_that_item_only() {
    let (key, sk) = keypair(14);
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let l = ledger();
    let p = run_prepare(&s, ROUND, Effect::Proceed, true, &l.store, 1_000);
    let slate = prepared_slate(&p.out);
    s.borrow_mut()
        .views
        .get_mut(&("acme/beta".into(), 26))
        .unwrap()
        .body = body("w").replace("Remove it.", "Remove it and more.");
    let o = run_attested(
        &s,
        &Checker {
            key: &key,
            store: &l.store,
        },
        &attested(&key, &sk, &slate, attest::RESPONSE_OPERATOR),
        1_001,
    );
    assert_eq!(o.code, exit::REFUSED, "{}", o.err);
    assert!(
        o.err.contains("acme/beta#26") && o.err.contains("changed after the operator approved"),
        "{}",
        o.err
    );
    assert!(
        o.out.contains("BATCH_REVIEWED=2")
            && o.out.contains("BATCH_RECORDED=2")
            && o.out.contains("BATCH_FAILED=1"),
        "{}",
        o.out
    );
    let st = s.borrow();
    for (repo, issue, recorded) in [
        ("acme/alpha", 812, true),
        ("acme/beta", 26, false),
        ("acme/gamma", 101, true),
    ] {
        assert_eq!(st.comment_count(repo, issue), usize::from(recorded), "{repo}#{issue}");
        assert_eq!(st.is_held(repo, issue), !recorded, "{repo}#{issue}");
    }
    let block = retry_block(&o.out).expect("the refused item is retried");
    assert!(
        block.contains("resolve --prepare --from retry.txt --effect proceed --release"),
        "{block}"
    );
    assert!(block.contains("fresh attestation"), "{block}");
    assert_eq!(parse_items(&block).unwrap(), multi_items(&[("acme/beta", 26, "drop")]));
}

#[test]
fn a_dispatched_marker_closes_the_attested_gate_too() {
    assert_eq!(check_dispatched(None), Ok(()));
    for v in UNATTENDED_ENV {
        assert_eq!(check_dispatched(Some(v)), Err(Unattended::Dispatched(v)));
    }
}

#[test]
fn the_attended_explicit_waiver_is_closed_by_any_dispatched_marker() {
    assert!(attended_explicit_allowed(None));
    for v in UNATTENDED_ENV {
        assert!(!attended_explicit_allowed(Some(v)), "{v}");
    }
}

// --- #16032: `--attended-session`, recording the session's ruling ---

const ROUND_ID: &str = "20261126-r21";
const QUESTION_ID: &str = "r21-od1";

fn session() -> Session {
    Session::new(ROUND_ID, QUESTION_ID).unwrap()
}

fn run_session(
    s: &Rc<RefCell<MultiRepoState>>,
    specs: &[(&str, u64, &str)],
    effect: Effect,
    release: bool,
    session: &Session,
) -> Out {
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = resolve_session(
        &mut multi_forge(s),
        &policy(),
        &SessionRequest {
            items: multi_items(specs),
            effect,
            release,
        },
        session,
        &mut o,
        &mut e,
    );
    Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    }
}

/// Every receipt on `issues` carries the session's round and question, and
/// the gate's own verifier reads each one as the resolution it records.
fn assert_session_receipts(
    s: &Rc<RefCell<MultiRepoState>>,
    issues: &[(&str, u64)],
    session: &Session,
) {
    let st = s.borrow();
    for (repo, issue) in issues {
        let k = (repo.to_string(), *issue);
        assert_eq!(st.comment_count(repo, *issue), 1, "{repo}#{issue}: one receipt");
        let body = st.comments[&k][0]["body"].as_str().unwrap();
        let r = parse_marker(body).unwrap();
        assert_eq!(r.via, Some(session.via()), "{repo}#{issue}");
        assert!(
            body.contains(&format!("round `{ROUND_ID}`, question `{QUESTION_ID}`")),
            "{body}"
        );
        let view = &st.views[&k];
        let cur = current(repo, *issue, &view.title, &view.body).unwrap();
        let read = verify(&Evidence {
            current: Ok(cur),
            candidates: candidates(&policy(), &st.comments[&k]),
        });
        assert!(
            matches!(&read.status, Status::Resolved(v) if v.via == r.via && v.effect == r.effect),
            "{repo}#{issue}: {:?}",
            read.status
        );
        assert_eq!(
            read.status.approves(),
            r.effect == Effect::Proceed,
            "{repo}#{issue}: only a proceed resolution opens the gate"
        );
    }
}

#[test]
fn an_attended_session_records_a_batch_with_no_confirmation_and_releases() {
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let o = run_session(&s, ROUND, Effect::Proceed, true, &session());
    assert_eq!(o.code, exit::OK, "{}", o.err);
    for k in [
        "ITEM=1/3",
        "QUESTION=Reverse the documented cache design?",
        "BATCH_ITEMS=3",
        "BATCH_REVIEWED=3",
        "VIA=attended-session",
        format!("VIA_ROUND={ROUND_ID}").as_str(),
        format!("VIA_QUESTION={QUESTION_ID}").as_str(),
        "RECORDED=true",
        "VERIFIED=true",
        "RELEASED=true",
        "BATCH_RECORDED=3",
        "BATCH_FAILED=0",
    ] {
        assert!(o.out.contains(k), "{k} in {}", o.out);
    }
    assert!(!o.out.contains("DRY_RUN") && !o.out.contains("PREPARE"), "{}", o.out);
    assert!(retry_block(&o.out).is_none(), "{}", o.out);
    // The session's ids never reuse the review block's per-item `QUESTION=`.
    assert!(
        !o.out
            .lines()
            .any(|l| l.starts_with("ROUND=") || l.starts_with("QUESTION=r")),
        "{}",
        o.out
    );
    {
        let st = s.borrow();
        for (repo, issue) in ROUND_ISSUES {
            assert!(!st.is_held(repo, *issue), "{repo}#{issue} still held");
        }
        assert_eq!(st.log.iter().filter(|l| l.starts_with("post:")).count(), 3);
        assert_eq!(st.log.iter().filter(|l| l.starts_with("remove:")).count(), 3);
    }
    assert_session_receipts(&s, ROUND_ISSUES, &session());
}

#[test]
fn an_attended_session_records_a_single_item() {
    let s = MultiRepoState::with_issues(&ROUND_ISSUES[..1], operator());
    let o = run_session(&s, &ROUND[..1], Effect::Proceed, true, &session());
    assert_eq!(o.code, exit::OK, "{}", o.err);
    assert!(
        o.out.contains("VIA=attended-session") && o.out.contains("RELEASED=true"),
        "{}",
        o.out
    );
    assert!(!s.borrow().is_held(ROUND[0].0, ROUND[0].1));
    assert_session_receipts(&s, &ROUND_ISSUES[..1], &session());
}

#[test]
fn a_session_run_honours_the_effect_and_needs_release_to_release() {
    for (effect, release) in [(Effect::Defer, false), (Effect::Reject, false)] {
        let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
        let o = run_session(&s, ROUND, effect, release, &session());
        assert_eq!(o.code, exit::OK, "{}", o.err);
        assert!(o.out.contains("RELEASE=false") && !o.out.contains("RELEASED="), "{}", o.out);
        assert!(s.borrow().log.iter().all(|l| !l.starts_with("remove:")));
        assert_session_receipts(&s, ROUND_ISSUES, &session());
    }
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let o = run_session(&s, ROUND, Effect::Reject, true, &session());
    assert_eq!(o.code, exit::USAGE, "--release needs --effect proceed");
    assert!(s.borrow().log.is_empty(), "{:?}", s.borrow().log);
}

#[test]
fn a_session_retry_of_a_standing_resolution_records_nothing_new() {
    // The terminal path recorded `keep` on acme/alpha#812; the session
    // resolving the same choice again is `RECORDED=already`, not a second
    // receipt, and its hold still releases.
    let s = MultiRepoState::with_issues(&ROUND_ISSUES[..1], operator());
    let term = run_multi_batch(
        &s,
        &BatchRequest {
            items: multi_items(&ROUND[..1]),
            effect: Effect::Proceed,
            release: false,
            dry_run: false,
        },
        &mut yes,
    );
    assert_eq!(term.code, exit::OK, "{}", term.err);
    let o = run_session(&s, &ROUND[..1], Effect::Proceed, true, &session());
    assert_eq!(o.code, exit::OK, "{}", o.err);
    assert!(o.out.contains("RECORDED=already"), "{}", o.out);
    assert!(o.out.contains("RELEASED=true"), "{}", o.out);
    assert_eq!(s.borrow().comment_count(ROUND[0].0, ROUND[0].1), 1);
    assert_eq!(
        s.borrow()
            .log
            .iter()
            .filter(|l| l.starts_with("post:"))
            .count(),
        1
    );
}

/// A forge whose body for `drift` changes after its first read: a concurrent
/// edit between the review and the record.
struct DriftingFake {
    inner: MultiRepoFake,
    drift: &'static str,
    reads: Rc<RefCell<HashMap<String, usize>>>,
}

impl ResolveForge for DriftingFake {
    fn repo(&mut self) -> Result<String, String> {
        self.inner.repo()
    }
    fn view(&mut self, issue: u64) -> Result<IssueView, String> {
        let mut v = self.inner.view(issue)?;
        if self.inner.repo == self.drift {
            let mut reads = self.reads.borrow_mut();
            let seen = reads
                .entry(format!("{}#{issue}", self.inner.repo))
                .or_default();
            *seen += 1;
            if *seen > 1 {
                v.body = v.body.replace("Remove it.", "Remove it and more.");
            }
        }
        Ok(v)
    }
    fn comments(&mut self, issue: u64) -> Result<Vec<Value>, String> {
        self.inner.comments(issue)
    }
    fn body_history(&mut self, issue: u64) -> Result<Vec<BodyEdit>, String> {
        self.inner.body_history(issue)
    }
    fn collaborator_permission(&mut self, repo: &str, login: &str) -> Option<String> {
        self.inner.collaborator_permission(repo, login)
    }
    fn post_comment(&mut self, issue: u64, b: &str) -> Result<(), String> {
        self.inner.post_comment(issue, b)
    }
    fn remove_label(&mut self, issue: u64, l: &str) -> Result<(), String> {
        self.inner.remove_label(issue, l)
    }
}

#[test]
fn a_session_run_rereads_each_item_and_refuses_one_that_changed() {
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    let reads = Rc::new(RefCell::new(HashMap::new()));
    let mut forge_for = |item: &ResolveItem| -> Box<dyn ResolveForge> {
        Box::new(DriftingFake {
            inner: MultiRepoFake {
                repo: item.repo.clone(),
                state: s.clone(),
            },
            drift: "acme/beta",
            reads: reads.clone(),
        })
    };
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let code = resolve_session(
        &mut forge_for,
        &policy(),
        &SessionRequest {
            items: multi_items(ROUND),
            effect: Effect::Proceed,
            release: true,
        },
        &session(),
        &mut o,
        &mut e,
    );
    let o = Out {
        code,
        out: String::from_utf8(o).unwrap(),
        err: String::from_utf8(e).unwrap(),
    };
    assert_eq!(o.code, exit::REFUSED, "{}", o.err);
    assert!(o.err.contains("changed after you reviewed"), "{}", o.err);
    assert!(
        o.out.contains("BATCH_REVIEWED=3") && o.out.contains("BATCH_RECORDED=2"),
        "{}",
        o.out
    );
    assert!(o.out.contains("BATCH_FAILED=1"), "{}", o.out);
    let st = s.borrow();
    assert_eq!(st.comment_count("acme/beta", 26), 0, "the changed item records nothing");
    assert!(st.is_held("acme/beta", 26), "and keeps its hold");
    assert!(!st.is_held("acme/alpha", 812) && !st.is_held("acme/gamma", 101));
    drop(st);
    assert_session_receipts(&s, &[("acme/alpha", 812), ("acme/gamma", 101)], &session());
}

#[test]
fn a_session_retry_block_keeps_the_session_flags() {
    let s = MultiRepoState::with_issues(ROUND_ISSUES, operator());
    s.borrow_mut()
        .next_post_errors
        .insert(("acme/gamma".into(), 101), "HTTP 502 bad gateway".into());
    let o = run_session(&s, ROUND, Effect::Proceed, true, &session());
    assert_eq!(o.code, exit::FORGE, "{}", o.err);
    let block = retry_block(&o.out).expect("the failed item is retried");
    assert!(
        block.contains(&format!(
            "#   loom-daemon operator-decision resolve --from retry.txt --effect proceed --release \
             --attended-session --round {ROUND_ID} --question {QUESTION_ID}"
        )),
        "{block}"
    );
    assert_eq!(parse_items(&block).unwrap(), multi_items(&[("acme/gamma", 101, "keep")]));
    assert!(!block.contains("--prepare"), "a session retry prepares nothing: {block}");
}

#[test]
fn a_session_run_with_nothing_reviewed_records_nothing() {
    let s = MultiRepoState::with_issues(&[("acme/alpha", 812)], operator());
    let o = run_session(&s, &[("acme/alpha", 812, "ghost")], Effect::Proceed, true, &session());
    assert_eq!(o.code, exit::REFUSED);
    assert!(!o.out.contains("VIA="), "no session line when nothing was reviewed: {}", o.out);
    assert!(o.err.contains("ghost"), "{}", o.err);
    assert!(s.borrow().log.is_empty(), "{:?}", s.borrow().log);
}

#[test]
fn every_dispatched_marker_closes_the_session_gate() {
    // `run_resolve_session` gates on `require_not_dispatched`, which is this
    // leg over the process environment: each marker refuses the session.
    for v in UNATTENDED_ENV {
        assert_eq!(
            check_dispatched(Some(v)),
            Err(Unattended::Dispatched(v)),
            "{v} must refuse --attended-session"
        );
    }
}

#[test]
fn session_ids_are_trimmed_and_validated() {
    let s = Session::new(" 20261126-r21 ", "\tr21-od1\n").unwrap();
    assert_eq!((s.round.as_str(), s.question.as_str()), (ROUND_ID, QUESTION_ID));
    assert_eq!(
        s.via(),
        Via::AttendedSession {
            round: ROUND_ID.into(),
            question: QUESTION_ID.into()
        }
    );
    assert_eq!(
        s.flags(),
        format!(" --attended-session --round {ROUND_ID} --question {QUESTION_ID}")
    );
    for bad in ["", "  ", "r21 od1", "r21-->x", "a=b", "é"] {
        let err = Session::new(bad, "q").unwrap_err();
        assert!(err.contains("round") && err.contains("not a valid round id"), "{bad:?}: {err}");
        let err = Session::new("r", bad).unwrap_err();
        assert!(err.contains("not a valid question id"), "{bad:?}: {err}");
    }
}
