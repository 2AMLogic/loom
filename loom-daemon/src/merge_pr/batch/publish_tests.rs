//! The batch lifecycle through its entry point ([`run`]), against a local bare
//! remote and an in-memory forge (#17954, ADR-0029).
//!
//! The candidate branch is a real ref in a real bare repository, created and
//! deleted by the same conditional pushes production uses ([`Remote`]). PRs,
//! labels and comments live in a shared in-memory [`World`]. Every worker has
//! its own clone and its own handle, so two workers share nothing but the
//! remote and the forge, as two hosts would.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex};

use chrono::{DateTime, Duration, Utc};

use super::*;
use crate::merge_pr::batch::eligibility::{ChangedFile, CheckFacts, Comment, FileFacts, PullFacts};
use crate::merge_pr::batch::remote::Remote;
use crate::merge_pr::batch::{candidate_branch, Bounds};
use crate::merge_pr::checks_failure::required::Status;
use crate::test_git_helpers::{commit_file, configure, git_out, run as git};

const BRANCH: &str = "loom/batch/main";
const SEQUENCED: &str = "loom:sequenced";
const APPROVED: &str = "loom:pr";

// --- The forge ------------------------------------------------------------

#[derive(Debug, Clone)]
struct Pr {
    head_ref: String,
    base_ref: String,
    open: bool,
    merged: bool,
    /// The head when the PR stopped following its branch.
    frozen_head: Option<String>,
    labels: Vec<String>,
    body: String,
    /// `(body, trusted)`, oldest first.
    comments: Vec<(String, bool)>,
    trusted_author: bool,
    created_at: DateTime<Utc>,
    closed_at: Option<DateTime<Utc>>,
    file: String,
    queued: bool,
    unreadable: bool,
    /// What the live criteria evaluators answer, all of them alike.
    live: Option<bool>,
    /// Another Champion step holds the PR's merge claim.
    claimed: bool,
}

impl Pr {
    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }

    fn trusted(&self) -> Vec<String> {
        self.comments
            .iter()
            .filter(|(_, trusted)| *trusted)
            .map(|(body, _)| body.clone())
            .collect()
    }
}

type Hook = Box<dyn FnOnce(&mut World) + Send>;

/// A failure to inject at the `nth` call of `point` (`0`: every call).
struct Fault {
    point: String,
    nth: usize,
    /// The operation happens and only its answer is lost.
    lost: bool,
}

#[derive(Default)]
struct World {
    prs: BTreeMap<u32, Pr>,
    calls: HashMap<String, usize>,
    faults: Vec<Fault>,
    hooks: Vec<(String, usize, Hook)>,
    /// Every forge write, in order.
    writes: Vec<String>,
    now: Option<DateTime<Utc>>,
    untrusted_candidates: bool,
}

impl World {
    fn now(&self) -> DateTime<Utc> {
        self.now.unwrap_or_else(Utc::now)
    }

    fn next_number(&self) -> u32 {
        self.prs.keys().max().map_or(100, |n| n.max(&99) + 1)
    }
}

/// One host: its own clone, and a handle on the shared forge.
struct Worker {
    root: PathBuf,
    origin: PathBuf,
    world: Arc<Mutex<World>>,
    /// Both contenders wait here just before they push the claim.
    gate: Option<Arc<Barrier>>,
}

impl Worker {
    fn remote(&self) -> Remote<'_> {
        Remote {
            git_bin: "git",
            root: &self.root,
            name: "origin",
        }
    }

    /// Count a call, run its hooks, and apply any fault. `Ok(true)`: do the
    /// operation, then lose its answer.
    fn enter(&self, point: &str) -> Result<bool, String> {
        let mut world = self.world.lock().unwrap();
        let n = {
            let count = world.calls.entry(point.to_string()).or_insert(0);
            *count += 1;
            *count
        };
        while let Some(i) = world
            .hooks
            .iter()
            .position(|(p, nth, _)| p == point && *nth == n)
        {
            let (_, _, hook) = world.hooks.remove(i);
            hook(&mut world);
        }
        let hit = world
            .faults
            .iter()
            .position(|f| f.point == point && (f.nth == 0 || f.nth == n));
        match hit {
            None => Ok(false),
            Some(i) if world.faults[i].lost => Ok(true),
            Some(_) => Err(format!("{point}: the forge did not answer")),
        }
    }

    fn lost(point: &str) -> String {
        format!("{point}: the answer was lost")
    }

    fn head_of(&self, pr: &Pr) -> Option<String> {
        if let Some(frozen) = &pr.frozen_head {
            return Some(frozen.clone());
        }
        let out = git_out(
            &self.origin,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{}", pr.head_ref),
            ],
        );
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl Forge for Worker {
    fn default_tip(&self) -> Result<String, String> {
        self.enter("default_tip")?;
        self.remote()
            .head("main")?
            .ok_or_else(|| "no main".to_string())
    }

    fn candidate_ref(&self) -> Result<Option<String>, String> {
        self.enter("candidate_ref")?;
        self.remote().head(BRANCH)
    }

    fn create_candidate_ref(&self, sha: &str) -> Result<Claim, String> {
        self.enter("create_ref")?;
        if let Some(gate) = &self.gate {
            gate.wait();
        }
        let created = self.remote().create(BRANCH, sha);
        if created == Ok(Claim::Created) {
            self.world
                .lock()
                .unwrap()
                .writes
                .push(format!("create-ref {sha}"));
        }
        created
    }

    fn delete_candidate_ref(&self, observed: &str) -> Result<bool, String> {
        self.enter("delete_ref")?;
        let deleted = self.remote().delete(BRANCH, observed);
        if deleted == Ok(true) {
            self.world
                .lock()
                .unwrap()
                .writes
                .push(format!("delete-ref {observed}"));
        }
        deleted
    }

    fn candidates(&self) -> Result<Vec<Candidate>, String> {
        self.enter("candidates")?;
        let world = self.world.lock().unwrap();
        Ok(world
            .prs
            .iter()
            .rev()
            .filter(|(_, pr)| pr.head_ref == BRANCH)
            .map(|(number, pr)| Candidate {
                number: *number,
                state: match (pr.merged, pr.open) {
                    (true, _) => CandidateState::Merged,
                    (false, true) => CandidateState::Open,
                    (false, false) => CandidateState::Closed,
                },
                head: self.head_of(pr).unwrap_or_default(),
                trusted: pr.trusted_author,
                same_repository: true,
                base_ref: pr.base_ref.clone(),
                labels: pr.labels.clone(),
                body: pr.body.clone(),
                created_at: Some(pr.created_at),
                closed_at: pr.closed_at,
            })
            .collect())
    }

    fn open_candidate(&self, title: &str, body: &str) -> Result<u32, String> {
        let lost = self.enter("open_candidate")?;
        let mut world = self.world.lock().unwrap();
        if world
            .prs
            .values()
            .any(|pr| pr.open && pr.head_ref == BRANCH)
        {
            return Err("a pull request already exists for this head".to_string());
        }
        let number = world.next_number();
        let created_at = world.now();
        let trusted_author = !world.untrusted_candidates;
        world.prs.insert(
            number,
            Pr {
                head_ref: BRANCH.to_string(),
                base_ref: "main".to_string(),
                open: true,
                merged: false,
                frozen_head: None,
                labels: vec![ledger::REVIEW_REQUESTED.to_string()],
                body: body.to_string(),
                comments: Vec::new(),
                trusted_author,
                created_at,
                closed_at: None,
                file: String::new(),
                queued: false,
                unreadable: false,
                live: Some(true),
                claimed: false,
            },
        );
        world.writes.push(format!("open #{number} {title}"));
        if lost {
            Err(Self::lost("open_candidate"))
        } else {
            Ok(number)
        }
    }

    fn close_candidate(&self, pr: u32) -> Result<(), String> {
        self.enter("close_candidate")?;
        let mut world = self.world.lock().unwrap();
        let closed_at = world.now();
        let head = world.prs.get(&pr).and_then(|p| self.head_of(p));
        let target = world.prs.get_mut(&pr).ok_or("no such PR")?;
        target.open = false;
        target.closed_at = Some(closed_at);
        target.frozen_head = head;
        world.writes.push(format!("close #{pr}"));
        Ok(())
    }

    fn facts(&self, pr: u32) -> PrFacts {
        let unread = PrFacts {
            number: pr,
            pull: None,
            comments: None,
            files: None,
            checks: None,
            criteria: None,
            merge_claimed: None,
        };
        if self.enter(&format!("facts:{pr}")).is_err() {
            return unread;
        }
        let world = self.world.lock().unwrap();
        let Some(state) = world.prs.get(&pr).filter(|p| !p.unreadable) else {
            return unread;
        };
        let Some(head) = self.head_of(state) else {
            return unread;
        };
        PrFacts {
            number: pr,
            merge_claimed: Some(state.claimed),
            pull: Some(PullFacts {
                open: state.open,
                draft: false,
                head: head.clone(),
                head_ref: state.head_ref.clone(),
                base_ref: state.base_ref.clone(),
                same_repository: true,
                queued: Some(state.queued),
                stacked: Some(false),
                labels: state.labels.clone(),
                body: state.body.clone(),
            }),
            comments: Some(
                state
                    .comments
                    .iter()
                    .map(|(body, trusted)| Comment {
                        body: body.clone(),
                        trusted: *trusted,
                    })
                    .collect(),
            ),
            files: Some(FileFacts {
                head: head.clone(),
                changed_files: Some(1),
                files: vec![ChangedFile {
                    path: state.file.clone(),
                    previous_path: None,
                }],
            }),
            checks: Some(CheckFacts {
                head: head.clone(),
                required: vec!["ci".to_string()],
                runs: Vec::new(),
                statuses: vec![Status {
                    context: "ci".to_string(),
                    state: "success".to_string(),
                    created_at: None,
                }],
            }),
            // The two judgements are never the forge's to answer.
            criteria: Some(Criteria {
                head,
                mergeable: state.live,
                recency: state.live,
                protected_files: state.live,
                ratification: state.live,
                release_hold: state.live,
                merge_risk: None,
                critical_files: None,
            }),
        }
    }

    fn with_merge_claim(
        &self,
        member: &Member,
        reserve: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let pr = member.number;
        self.enter(&format!("claim:{pr}"))?;
        {
            let mut world = self.world.lock().unwrap();
            let state = world.prs.get_mut(&pr).unwrap();
            if state.claimed || state.has(SEQUENCED) || !state.open || state.queued {
                return Err(format!("cannot claim #{pr}"));
            }
            state.claimed = true;
        }
        let result = reserve();
        self.world.lock().unwrap().prs.get_mut(&pr).unwrap().claimed = false;
        result
    }

    fn fetch(&self, prs: &[u32]) -> Result<(), String> {
        self.enter("fetch")?;
        let mut refs = vec!["refs/heads/main".to_string()];
        refs.extend(prs.iter().map(|n| format!("refs/heads/pr-{n}")));
        let fetched = self.remote().fetch(&refs);
        let _ = self.remote().fetch(&[format!("refs/heads/{BRANCH}")]);
        fetched
    }

    fn trusted_comments(&self, pr: u32) -> Result<Vec<String>, String> {
        self.enter(&format!("comments:{pr}"))?;
        let world = self.world.lock().unwrap();
        world
            .prs
            .get(&pr)
            .map(Pr::trusted)
            .ok_or_else(|| "no such PR".to_string())
    }

    fn comment(&self, pr: u32, body: &str) -> Result<(), String> {
        let point = format!("comment:{pr}");
        let lost = self.enter(&point)?;
        let mut world = self.world.lock().unwrap();
        world
            .prs
            .get_mut(&pr)
            .ok_or("no such PR")?
            .comments
            .push((body.to_string(), true));
        world.writes.push(format!("comment #{pr}"));
        if lost {
            return Err(Self::lost(&point));
        }
        Ok(())
    }

    fn edit_labels(&self, pr: u32, add: &[&str], remove: &[&str]) -> Result<(), String> {
        let point = format!("labels:{pr}");
        let lost = self.enter(&point)?;
        let mut world = self.world.lock().unwrap();
        let target = world.prs.get_mut(&pr).ok_or("no such PR")?;
        target.labels.retain(|l| !remove.contains(&l.as_str()));
        for label in add {
            if !target.has(label) {
                target.labels.push((*label).to_string());
            }
        }
        world
            .writes
            .push(format!("labels #{pr} +{add:?} -{remove:?}"));
        if lost {
            return Err(Self::lost(&point));
        }
        Ok(())
    }

    fn route_base_conflict(&self, pr: u32, head: &str, base: &str) -> Result<(), String> {
        self.enter(&format!("route:{pr}"))?;
        // The production route: comment first, then the relabel.
        let body = crate::claim_reconciliation::review_conflict::batch_conflict_comment_body(
            pr, head, base,
        );
        self.comment(pr, &body)?;
        self.edit_labels(pr, &["loom:changes-requested", "loom:merge-conflict"], &[APPROVED])
    }

    fn offers(&self) -> Result<Vec<(u32, String)>, String> {
        self.enter("offers")?;
        let world = self.world.lock().unwrap();
        Ok(world
            .prs
            .iter()
            .filter(|(_, pr)| pr.open && pr.has(APPROVED) && !pr.has(SEQUENCED))
            .filter_map(|(n, pr)| Some((*n, self.head_of(pr)?, pr)))
            .filter(|(_, head, pr)| ledger::offered_at(&pr.trusted(), head))
            .map(|(n, head, _)| (n, head))
            .collect())
    }
}

// --- The fixture ----------------------------------------------------------

struct Fixture {
    tmp: tempfile::TempDir,
    origin: PathBuf,
    /// The clone PR authors push from.
    author: PathBuf,
    world: Arc<Mutex<World>>,
}

fn approval(head: &str) -> String {
    format!("<!-- loom:verdict-sha sha={head} verdict=approved -->")
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let author = tmp.path().join("author");
        git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "--initial-branch=main",
                origin.to_str().unwrap(),
            ],
        );
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                author.to_str().unwrap(),
            ],
        );
        configure(&author);
        git(&author, &["checkout", "-q", "-B", "main"]);
        std::fs::write(author.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        commit_file(&author, "base.txt", "base\n", "base");
        git(&author, &["push", "-q", "origin", "main"]);
        Self {
            tmp,
            origin,
            author,
            world: Arc::new(Mutex::new(World::default())),
        }
    }

    fn worker(&self, name: &str) -> Worker {
        let root = self.tmp.path().join(name);
        git(
            self.tmp.path(),
            &[
                "clone",
                "-q",
                self.origin.to_str().unwrap(),
                root.to_str().unwrap(),
            ],
        );
        configure(&root);
        Worker {
            root,
            origin: self.origin.clone(),
            world: Arc::clone(&self.world),
            gate: None,
        }
    }

    fn world<T>(&self, f: impl FnOnce(&mut World) -> T) -> T {
        f(&mut self.world.lock().unwrap())
    }

    fn main(&self) -> String {
        git(&self.origin, &["rev-parse", "refs/heads/main"])
    }

    fn candidate_ref(&self) -> Option<String> {
        let out = git_out(
            &self.origin,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{BRANCH}"),
            ],
        );
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Commit `body` to `file` on `branch` (created from the remote's `main`
    /// when new) and push it.
    fn push(&self, branch: &str, file: &str, body: &str) -> String {
        git(&self.author, &["fetch", "-q", "origin"]);
        let exists = git_out(
            &self.author,
            &[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .status
        .success();
        let from = if exists {
            format!("origin/{branch}")
        } else {
            "origin/main".to_string()
        };
        git(&self.author, &["checkout", "-q", "-B", "work", &from]);
        let head = commit_file(&self.author, file, body, &format!("{branch}: {file}"));
        git(&self.author, &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")]);
        head
    }

    /// An approved, green PR `number` changing `file`. Returns its head.
    fn pr(&self, number: u32, file: &str, body: &str) -> String {
        let head = self.push(&format!("pr-{number}"), file, body);
        self.world(|w| {
            let created_at = w.now();
            w.prs.insert(
                number,
                Pr {
                    head_ref: format!("pr-{number}"),
                    base_ref: "main".to_string(),
                    open: true,
                    merged: false,
                    frozen_head: None,
                    labels: vec![APPROVED.to_string()],
                    body: String::new(),
                    comments: vec![(approval(&head), true)],
                    trusted_author: true,
                    created_at,
                    closed_at: None,
                    file: file.to_string(),
                    queued: false,
                    unreadable: false,
                    live: Some(true),
                    claimed: false,
                },
            );
        });
        head
    }

    /// Three independent approved PRs, #1 to #3, as `(number, head)`.
    fn three(&self) -> Vec<(u32, String)> {
        (1..=3)
            .map(|n| (n, self.pr(n, &format!("f{n}.txt"), &format!("change {n}\n"))))
            .collect()
    }

    fn fail(&self, point: &str, nth: usize) {
        self.world(|w| {
            w.faults.push(Fault {
                point: point.to_string(),
                nth,
                lost: false,
            });
        });
    }

    fn lose(&self, point: &str, nth: usize) {
        self.world(|w| {
            w.faults.push(Fault {
                point: point.to_string(),
                nth,
                lost: true,
            });
        });
    }

    fn heal(&self) {
        self.world(|w| w.faults.clear());
    }

    fn hook(&self, point: &str, nth: usize, hook: impl FnOnce(&mut World) + Send + 'static) {
        self.world(|w| w.hooks.push((point.to_string(), nth, Box::new(hook))));
    }

    fn labels(&self, pr: u32) -> Vec<String> {
        self.world(|w| w.prs[&pr].labels.clone())
    }

    fn has(&self, pr: u32, label: &str) -> bool {
        self.labels(pr).iter().any(|l| l == label)
    }

    fn add_label(&self, pr: u32, label: &str) {
        self.world(|w| w.prs.get_mut(&pr).unwrap().labels.push(label.to_string()));
    }

    fn trusted(&self, pr: u32) -> Vec<String> {
        self.world(|w| w.prs[&pr].trusted())
    }

    fn membership(&self, pr: u32) -> Option<ledger::Membership> {
        ledger::live_membership(&self.labels(pr), &self.trusted(pr))
    }

    /// The candidate PRs, newest first, as `(number, open, merged)`.
    fn candidate_prs(&self) -> Vec<(u32, bool, bool)> {
        self.world(|w| {
            w.prs
                .iter()
                .rev()
                .filter(|(_, pr)| pr.head_ref == BRANCH)
                .map(|(n, pr)| (*n, pr.open, pr.merged))
                .collect()
        })
    }

    fn writes(&self) -> Vec<String> {
        self.world(|w| w.writes.clone())
    }
}

fn on(min_members: usize) -> Settings {
    Settings {
        enabled: true,
        configured: true,
        bounds: Bounds {
            min_members,
            ..Bounds::default()
        },
        ..Settings::default()
    }
}

struct Step<'a> {
    settings: Result<Settings, String>,
    route: Result<Route, String>,
    passed: &'a [(u32, String)],
    now: DateTime<Utc>,
    identity: &'a str,
}

impl<'a> Step<'a> {
    fn new(passed: &'a [(u32, String)]) -> Self {
        Self {
            settings: Ok(on(3)),
            route: Ok(Route::Direct),
            passed,
            now: Utc::now(),
            identity: "Loom Test",
        }
    }

    fn min(mut self, min_members: usize) -> Self {
        self.settings = Ok(on(min_members));
        self
    }

    fn settings(mut self, settings: Result<Settings, String>) -> Self {
        self.settings = settings;
        self
    }

    fn route(mut self, route: Result<Route, String>) -> Self {
        self.route = route;
        self
    }

    fn after(mut self, elapsed: Duration) -> Self {
        self.now += elapsed;
        self
    }

    fn by(mut self, identity: &'a str) -> Self {
        self.identity = identity;
        self
    }

    fn run(self, worker: &Worker) -> Report {
        // The forge's clock is the step's clock.
        worker.world.lock().unwrap().now = Some(self.now);
        run(
            worker,
            &Pass {
                git_bin: "git",
                root: &worker.root,
                default_branch: "main",
                identity: Identity {
                    name: self.identity.to_string(),
                    email: "loom@example.com".to_string(),
                },
                settings: self.settings,
                route: self.route,
                passed: self.passed,
                now: self.now,
            },
        )
    }
}

/// Publish #1 to #3 as one batch. Returns the passed pins and the candidate.
fn published(fx: &Fixture, worker: &Worker) -> (Vec<(u32, String)>, u32) {
    let passed = fx.three();
    match Step::new(&passed).run(worker) {
        Report::Published { candidate, .. } => (passed, candidate),
        other => panic!("not published: {other:?}"),
    }
}

fn record_of(fx: &Fixture, candidate: u32) -> BatchRecord {
    ledger::parse_record(&fx.world(|w| w.prs[&candidate].body.clone())).expect("a record")
}

#[track_caller]
fn aborted(report: &Report, cause: &str) {
    assert!(
        matches!(report, Report::Aborted { cause: c, pending: None, .. } if *c == cause),
        "expected a finished abort for {cause}: {report:?}"
    );
}

/// Nothing of the batch is left: no branch, no open candidate, no reservation.
#[track_caller]
fn nothing_in_flight(fx: &Fixture, members: &[u32]) {
    assert_eq!(fx.candidate_ref(), None);
    assert!(fx.candidate_prs().iter().all(|(_, open, _)| !open));
    for member in members {
        assert!(!fx.has(*member, SEQUENCED), "#{member} is still reserved");
        assert_eq!(fx.membership(*member), None);
    }
}

/// A below-minimum pass remembers the accepted pins for later passes.
/// No other PR, label, reservation or ref should have been touched.
#[track_caller]
fn only_offers(fx: &Fixture, accepted: &[(u32, String)]) {
    let expected: Vec<_> = accepted
        .iter()
        .map(|(n, _)| format!("comment #{n}"))
        .collect();
    assert_eq!(fx.writes(), expected);
    for (number, head) in accepted {
        assert_eq!(fx.trusted(*number).last(), Some(&ledger::offer_comment(head)));
        assert_eq!(fx.labels(*number), [APPROVED]);
    }
    assert!(fx.candidate_prs().is_empty());
    assert_eq!(fx.candidate_ref(), None);
}

// --- Configuration --------------------------------------------------------

#[test]
fn off_by_default_reads_and_writes_nothing() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let passed = fx.three();
    let report = Step::new(&passed)
        .settings(Ok(Settings::default()))
        .run(&worker);
    assert_eq!(report, Report::Disabled);
    assert!(fx.world(|w| w.calls.is_empty()), "the forge was read");
    assert_eq!(fx.candidate_ref(), None);
}

#[test]
fn refused_batching_creates_nothing_and_leaves_ordinary_merging_alone() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let passed = fx.three();
    let invalid = Step::new(&passed)
        .settings(Err("unknown key `champion.mergeBatch.maxMember`".to_string()))
        .run(&worker);
    assert!(
        matches!(&invalid, Report::Refused(why) if why.contains("maxMember")),
        "{invalid:?}"
    );
    let why = "`champion.mergeMode` is `queue` but the default branch has no `merge_queue` rule";
    let refused = Step::new(&passed).route(Err(why.to_string())).run(&worker);
    assert_eq!(refused, Report::Refused(why.to_string()));
    // Turned off by the override or by the key: no batch is built either.
    let off = Settings {
        enabled: false,
        ..on(3)
    };
    assert_eq!(Step::new(&passed).settings(Ok(off)).run(&worker), Report::Disabled);

    assert_eq!(fx.candidate_ref(), None);
    assert!(fx.candidate_prs().is_empty());
    assert!(fx.writes().is_empty(), "{:?}", fx.writes());
    // Every PR is still an ordinary approved PR the direct path would take.
    for (number, _) in &passed {
        let labels = fx.labels(*number).join("\n");
        assert_eq!(crate::merge_pr::labels::contradiction(&labels), None);
    }
}

#[test]
fn too_few_accepted_members_record_only_their_offers_once() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let passed = fx.three();
    // #2 lost its approval label after the pass judged it.
    fx.world(|w| w.prs.get_mut(&2).unwrap().labels.clear());
    let report = Step::new(&passed).run(&worker);
    assert_eq!(
        report,
        Report::NoBatch {
            accepted: vec![1, 3],
            conflicts: Vec::new()
        }
    );
    let two = [passed[0].clone(), passed[2].clone()];
    only_offers(&fx, &two);
    assert!(fx.labels(2).is_empty());
    // Replaying just the accepted pins writes no duplicate offers.
    assert!(matches!(Step::new(&two).run(&worker), Report::NoBatch { .. }));
    only_offers(&fx, &two);
}

#[test]
fn a_pr_the_pass_judged_at_another_head_is_not_a_member() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let mut passed = fx.three();
    // The pass judged #3 before this push; nobody vouches for the new head.
    let new_head = fx.push("pr-3", "f3.txt", "change 3 again\n");
    fx.world(|w| {
        w.prs
            .get_mut(&3)
            .unwrap()
            .comments
            .push((approval(&new_head), true))
    });
    assert!(matches!(
        Step::new(&passed).run(&worker),
        Report::NoBatch { accepted, .. } if accepted == vec![1, 2]
    ));
    passed[2].1 = new_head;
    assert!(matches!(Step::new(&passed).run(&worker), Report::Published { .. }));
}

// --- One recoverable publication ------------------------------------------

#[test]
fn publishes_one_reviewable_candidate_and_reserves_every_member() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let base = fx.main();
    let (passed, candidate) = published(&fx, &worker);

    // One same-repository PR onto the default branch, asking for review.
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
    let pr = fx.world(|w| w.prs[&candidate].clone());
    assert_eq!((pr.head_ref.as_str(), pr.base_ref.as_str()), (BRANCH, "main"));
    assert_eq!(pr.labels, vec![ledger::REVIEW_REQUESTED.to_string()]);
    assert_eq!(candidate_branch("main"), BRANCH);

    // The body records the batch, and the branch is exactly that record.
    let record = record_of(&fx, candidate);
    assert_eq!(record.base, base);
    assert_eq!(fx.candidate_ref().as_deref(), Some(record.candidate_head.as_str()));
    let pins: Vec<(u32, String)> = record
        .members
        .iter()
        .map(|m| (m.number, m.head.clone()))
        .collect();
    assert_eq!(pins, passed);
    assert_eq!(record.id, batch_id(&base, passed.iter().map(|(n, h)| (*n, h.as_str()))));
    for member in &record.members {
        for recorded in [&member.head, &member.merge_commit, &member.tree] {
            assert!(pr.body.contains(recorded.as_str()));
        }
        assert!(pr.body.contains(&format!("#{}", member.number)));
    }
    // No issue-closing keyword anywhere in the body.
    let closing =
        regex::Regex::new(r"(?i)\b(close[sd]?|fix(e[sd])?|resolve[sd]?)\b[\s:]*#?\d").unwrap();
    assert!(!closing.is_match(&pr.body), "{}", pr.body);

    // Every member is a live member of this batch, by durable state alone.
    for (number, head) in &passed {
        assert!(fx.has(*number, SEQUENCED) && fx.has(*number, APPROVED));
        assert_eq!(
            fx.membership(*number),
            Some(ledger::Membership {
                batch: record.id.clone(),
                candidate_pr: candidate,
                candidate_head: record.candidate_head.clone(),
                member_head: head.clone(),
            })
        );
    }
    // A later step finds it standing and writes nothing more.
    let before = fx.writes().len();
    let again = Step::new(&[]).run(&fx.worker("b"));
    assert_eq!(
        again,
        Report::InFlight {
            candidate,
            id: record.id,
            reserved: 0
        }
    );
    assert_eq!(fx.writes().len(), before);
}

/// Two independent workers race for the claim. Nothing tells either about the
/// other: the lifecycle takes no merge-concurrency setting and no peer count.
#[test]
fn two_contending_workers_publish_exactly_one_candidate() {
    let fx = Fixture::new();
    let passed = fx.three();
    let gate = Arc::new(Barrier::new(2));
    let mut workers = vec![fx.worker("a"), fx.worker("b")];
    for worker in &mut workers {
        worker.gate = Some(Arc::clone(&gate));
    }
    let reports: Vec<Report> = std::thread::scope(|scope| {
        let handles: Vec<_> = workers
            .iter()
            .zip(["Worker A", "Worker B"])
            .map(|(worker, who)| {
                let passed = &passed;
                scope.spawn(move || Step::new(passed).by(who).run(worker))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let published: Vec<&Report> = reports
        .iter()
        .filter(|r| matches!(r, Report::Published { .. }))
        .collect();
    assert_eq!(published.len(), 1, "{reports:?}");
    assert!(reports.contains(&Report::Taken), "{reports:?}");
    let Report::Published { candidate, id, .. } = published[0] else {
        unreachable!()
    };
    // One branch, one PR, one owner of every reservation.
    assert_eq!(fx.candidate_prs(), vec![(*candidate, true, false)]);
    let record = record_of(&fx, *candidate);
    assert_eq!(fx.candidate_ref(), Some(record.candidate_head));
    for (number, _) in &passed {
        assert_eq!(fx.membership(*number).map(|m| m.batch), Some(id.clone()));
        let reservations = fx
            .trusted(*number)
            .iter()
            .filter(|b| b.contains("loom:sequence "))
            .count();
        assert_eq!(reservations, 1, "#{number} was reserved twice");
    }
}

#[test]
fn an_attempt_interrupted_after_the_push_is_finished_by_another_worker() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("open_candidate", 1);
    let first = Step::new(&passed).run(&fx.worker("a"));
    assert!(matches!(first, Report::Waiting(_)), "{first:?}");
    let pushed = fx.candidate_ref().expect("the branch was pushed");
    assert!(fx.candidate_prs().is_empty());

    // A worker that cannot vouch for the members does not adopt the branch.
    let stranger = Step::new(&[]).run(&fx.worker("b"));
    assert!(matches!(stranger, Report::Waiting(_)), "{stranger:?}");
    assert!(fx.candidate_prs().is_empty());

    // One whose own pass judged the same heads finishes the very same attempt.
    let worker = fx.worker("c");
    let recovery = || {
        Step::new(&passed)
            .by("Worker C")
            .after(Duration::minutes(RECOVER_AFTER_MINUTES + 1))
    };
    // Not while its publisher may still be about to open the PR.
    let early = Step::new(&passed).by("Worker C").run(&worker);
    assert!(matches!(early, Report::Waiting(_)), "{early:?}");
    assert!(fx.candidate_prs().is_empty());
    let second = recovery().run(&worker);
    let Report::Published {
        candidate,
        recovered: true,
        ..
    } = second
    else {
        panic!("not recovered: {second:?}");
    };
    assert_eq!(fx.candidate_ref(), Some(pushed.clone()));
    assert_eq!(record_of(&fx, candidate).candidate_head, pushed);
    assert!(passed.iter().all(|(n, _)| fx.membership(*n).is_some()));
}

#[test]
fn a_lost_answer_after_opening_the_pr_adopts_that_pr() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.lose("open_candidate", 1);
    let report = Step::new(&passed).run(&fx.worker("a"));
    assert!(matches!(report, Report::Published { .. }), "{report:?}");
    assert_eq!(fx.candidate_prs().len(), 1);
    assert!(passed.iter().all(|(n, _)| fx.membership(*n).is_some()));
}

#[test]
fn a_partial_reservation_is_completed_by_the_next_step() {
    let fx = Fixture::new();
    let passed = fx.three();
    // The publisher reserves #1 and is cut off before #2's marker.
    fx.fail("comment:2", 1);
    let first = Step::new(&passed).run(&fx.worker("a"));
    assert!(matches!(&first, Report::Waiting(why) if why.contains("#2")), "{first:?}");
    assert!(fx.membership(1).is_some() && fx.membership(2).is_none());
    assert!(!fx.has(2, SEQUENCED) && fx.membership(3).is_none());

    // Another host, with no pass of its own, reads the record and continues.
    let candidate = fx.candidate_prs()[0].0;
    let second = Step::new(&[]).run(&fx.worker("b"));
    assert_eq!(
        second,
        Report::InFlight {
            candidate,
            id: record_of(&fx, candidate).id,
            reserved: 2
        }
    );
    assert!(passed.iter().all(|(n, _)| fx.membership(*n).is_some()));
}

#[test]
fn a_lost_reservation_answer_is_settled_in_the_same_step() {
    for point in ["comment:1", "labels:2"] {
        let fx = Fixture::new();
        let passed = fx.three();
        fx.lose(point, 1);
        let report = Step::new(&passed).run(&fx.worker("a"));
        assert!(matches!(report, Report::Published { .. }), "{point}: {report:?}");
        assert!(passed.iter().all(|(n, _)| fx.membership(*n).is_some()), "{point}");
    }
}

#[test]
fn a_marker_whose_label_never_landed_holds_nothing_and_is_withdrawn() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("labels:1", 0);
    assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
    assert!(!fx.has(1, SEQUENCED) && fx.membership(1).is_none());
    fx.heal();
    aborted(&Step::new(&[]).run(&fx.worker("b")), "reservation-lost");
    nothing_in_flight(&fx, &[1, 2, 3]);
}

/// Another owner's hold lands between the read and the reservation, and the
/// reservation then fails. The hold is not this batch's to take off.
#[test]
fn a_failed_reservation_leaves_another_plans_hold_in_place() {
    let other = |head: &str| {
        crate::merge_pr::sequence::marker_text(&sequence::SequenceMarker {
            after: 42,
            pred_head: "b".repeat(40),
            follower_head: head.to_string(),
            plan: "after-42".to_string(),
            source: None,
        })
    };
    for fails in [true, false] {
        let fx = Fixture::new();
        let passed = fx.three();
        let marker = other(&passed[0].1);
        fx.hook("comment:1", 1, move |w| {
            let pr = w.prs.get_mut(&1).unwrap();
            pr.labels.push(SEQUENCED.to_string());
            pr.comments.push((marker, true));
        });
        if fails {
            fx.fail("comment:1", 1);
            let report = Step::new(&passed).run(&fx.worker("a"));
            assert!(matches!(&report, Report::Waiting(why) if why.contains("#1")), "{report:?}");
            let live = sequence::parse_live(&fx.trusted(1)).expect("the other plan");
            assert_eq!(live.plan, "after-42");
        } else {
            // A human's bare label instead: no marker says whose it is.
            fx.world(|w| w.hooks.clear());
            fx.hook("comment:1", 1, |w| {
                w.prs
                    .get_mut(&1)
                    .unwrap()
                    .labels
                    .push(SEQUENCED.to_string());
            });
            fx.fail("comment:1", 1);
            assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
        }
        assert!(fx.has(1, SEQUENCED), "another owner's hold was removed");
    }
}

#[test]
fn a_label_nobody_can_account_for_ends_the_attempt_and_is_left_in_place() {
    // Publication stops before #1's marker, and then somebody holds #1 with a
    // bare label. The batch writes its marker first, so this is not its own.
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("comment:1", 1);
    assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
    fx.add_label(1, SEQUENCED);
    let candidate = fx.candidate_prs()[0].0;

    aborted(&Step::new(&[]).run(&fx.worker("b")), "member-changed");
    assert!(fx.has(1, SEQUENCED), "a hold that may be a human's was removed");
    assert!(fx.has(1, APPROVED));
    nothing_in_flight(&fx, &[2, 3]);
    let said = fx.trusted(candidate).join("\n");
    assert!(said.contains("#1 carries `loom:sequenced` with no marker"), "{said}");
}

// --- Findings of the #18130 review ----------------------------------------

#[test]
fn a_member_another_merge_step_has_claimed_is_never_reserved() {
    // Claimed before selection: left out.
    let fx = Fixture::new();
    let mut passed = fx.three();
    passed.push((4, fx.pr(4, "f4.txt", "four\n")));
    fx.world(|w| w.prs.get_mut(&2).unwrap().claimed = true);
    let Report::Published { members, .. } = Step::new(&passed).run(&fx.worker("a")) else {
        panic!("not published");
    };
    assert_eq!(members, vec![1, 3, 4]);

    // A claim between selection and the first write prevents both writes.
    let fx = Fixture::new();
    let passed = fx.three();
    fx.hook("claim:2", 1, |w| w.prs.get_mut(&2).unwrap().claimed = true);
    let worker = fx.worker("a");
    assert!(matches!(Step::new(&passed).run(&worker), Report::Waiting(_)));
    assert_eq!(fx.trusted(2).len(), 1);
    assert!(!fx.has(2, SEQUENCED));
    assert!(fx.world(|w| w.prs[&2].claimed));
    aborted(&Step::new(&[]).run(&worker), "member-changed");
    nothing_in_flight(&fx, &[1, 2, 3]);

    // Both writes are inside the lease. An individual claim confirmed later
    // withdraws the member even after publication (ADR-0029 §6).
    let fx = Fixture::new();
    let worker = fx.worker("a");
    for point in ["comment:2", "labels:2"] {
        fx.hook(point, 1, |w| assert!(w.prs[&2].claimed));
    }
    published(&fx, &worker);
    assert!(!fx.world(|w| w.prs[&2].claimed));
    fx.world(|w| w.prs.get_mut(&2).unwrap().claimed = true);
    aborted(&Step::new(&[]).run(&worker), "member-changed");
    nothing_in_flight(&fx, &[1, 2, 3]);
}

#[test]
fn an_unanswered_criterion_reserves_nothing_and_a_vouching_pass_does_not_fill_it() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.world(|w| w.prs.get_mut(&2).unwrap().live = None);
    let report = Step::new(&passed).run(&fx.worker("a"));
    assert!(
        matches!(&report, Report::NoBatch { accepted, .. } if accepted == &[1, 3]),
        "{report:?}"
    );
    assert_eq!(fx.candidate_ref(), None);

    // On resume: published as far as the PR, then an answer goes missing.
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("comment:1", 1);
    assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
    fx.world(|w| w.prs.get_mut(&2).unwrap().live = None);
    let resumed = Step::new(&[]).run(&fx.worker("b"));
    assert!(matches!(resumed, Report::Waiting(_)), "{resumed:?}");
    assert!((1..=3).all(|n| !fx.has(n, SEQUENCED)));
}

#[test]
fn an_identical_second_push_does_not_own_the_slot() {
    let fx = Fixture::new();
    let (a, b) = (fx.worker("a"), fx.worker("b"));
    let sha = fx.main();
    assert_eq!(a.remote().create(BRANCH, &sha), Ok(Claim::Created));
    assert_eq!(b.remote().create(BRANCH, &sha), Ok(Claim::Held));
}

#[test]
fn a_candidate_published_between_the_two_reads_is_not_aborted() {
    let fx = Fixture::new();
    let (_, candidate) = published(&fx, &fx.worker("a"));
    // B read no branch, and A's push and PR landed before B listed the
    // candidates: put the branch back only once B has read it as absent.
    let head = fx.candidate_ref().unwrap();
    git(&fx.origin, &["update-ref", "-d", &format!("refs/heads/{BRANCH}")]);
    fx.world(|w| {
        w.prs.get_mut(&candidate).unwrap().frozen_head = Some(head.clone());
        w.calls.clear();
    });
    let origin = fx.origin.clone();
    let restored = head.clone();
    fx.hook("candidates", 1, move |_| {
        git(&origin, &["update-ref", &format!("refs/heads/{BRANCH}"), &restored]);
    });
    let report = Step::new(&[]).run(&fx.worker("b"));
    assert!(matches!(report, Report::Waiting(_)), "{report:?}");
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
    assert_eq!(fx.candidate_ref(), Some(head));
}

#[test]
fn recovery_applies_the_bounds_in_force_now() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("open_candidate", 1);
    assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
    let mut lowered = on(3);
    lowered.bounds.max_diff_lines = 1;
    let report = Step::new(&passed)
        .settings(Ok(lowered))
        .after(Duration::minutes(RECOVER_AFTER_MINUTES + 1))
        .run(&fx.worker("b"));
    assert!(matches!(report, Report::Waiting(_)), "{report:?}");
    assert!(fx.candidate_prs().is_empty());
}

#[test]
fn a_rejected_set_is_not_batched_again_until_its_heads_change() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (mut passed, candidate) = published(&fx, &worker);
    fx.add_label(candidate, "loom:changes-requested");
    aborted(&Step::new(&[]).run(&worker), "candidate-rejected");
    // The label can be tidied away; the abort note is the durable record.
    fx.world(|w| w.prs.get_mut(&candidate).unwrap().labels.clear());
    let again = Step::new(&passed).run(&worker);
    assert!(matches!(again, Report::NoBatch { .. }), "{again:?}");
    assert!(passed
        .iter()
        .all(|(n, _)| fx.has(*n, APPROVED) && !fx.has(*n, SEQUENCED)));

    // New heads, newly approved, are a new question.
    for (n, head) in &mut passed {
        *head = fx.push(&format!("pr-{n}"), &format!("f{n}.txt"), "reworked\n");
        let verdict = approval(head);
        fx.world(|w| w.prs.get_mut(n).unwrap().comments.push((verdict, true)));
    }
    let fresh = Step::new(&passed).run(&worker);
    assert!(matches!(fresh, Report::Published { .. }), "{fresh:?}");
}

#[test]
fn single_pr_passes_and_the_daemons_own_step_fill_a_batch_together() {
    let fx = Fixture::new();
    let passed = fx.three();
    // Three dispatched Champion steps, one PR each, on different hosts.
    for (i, pin) in passed.iter().enumerate().take(2) {
        let report = Step::new(std::slice::from_ref(pin)).run(&fx.worker(&format!("h{i}")));
        assert!(matches!(report, Report::NoBatch { .. }), "{report:?}");
    }
    let last = Step::new(&passed[2..]).run(&fx.worker("h2"));
    assert!(matches!(last, Report::Published { .. }), "{last:?}");

    // An offer is for one head: a pushed PR needs a new judgement.
    let fx = Fixture::new();
    let passed = fx.three();
    for pin in &passed {
        let note = ledger::offer_comment(&pin.1);
        fx.world(|w| w.prs.get_mut(&pin.0).unwrap().comments.push((note, true)));
    }
    let head = fx.push("pr-3", "f3.txt", "pushed\n");
    fx.world(|w| {
        w.prs
            .get_mut(&3)
            .unwrap()
            .comments
            .push((approval(&head), true))
    });
    let daemon = Step::new(&[]).run(&fx.worker("d"));
    assert!(matches!(daemon, Report::NoBatch { .. }), "{daemon:?}");
}

#[test]
fn a_remote_that_is_another_repository_is_refused() {
    use crate::merge_pr::batch::remote::check_target;
    let fx = Fixture::new();
    let worker = fx.worker("a");
    git(
        &worker.root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/a.git",
        ],
    );
    let same = worker.remote().urls().unwrap();
    assert_eq!(check_target(&same, "github.com", "Acme/A"), Ok(()));
    assert!(check_target(&same, "github.com", "acme/b")
        .unwrap_err()
        .contains("acme/a"));
    assert!(check_target(&same, "other.example", "Acme/A").is_err());
    let mut hosts = same.clone();
    hosts.push("git@other.example:acme/a.git".into());
    assert!(check_target(&hosts, "github.com", "acme/a").is_err());
    // Fetch from one repository, push to another.
    git(
        &worker.root,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "git@github.com:acme/b.git",
        ],
    );
    let split = worker.remote().urls().unwrap();
    assert!(check_target(&split, "github.com", "acme/a").is_err());
    assert!(check_target(&split, "github.com", "acme/b").is_err());
    assert!(check_target(&[], "github.com", "acme/a").is_err());
}

#[test]
fn an_orphaned_branch_is_deleted_only_once_confirmed_thirty_minutes_old() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("open_candidate", 1);
    assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
    let orphan = fx.candidate_ref().unwrap();
    let cleaner = fx.worker("b");

    let young = Step::new(&[]).after(Duration::minutes(29)).run(&cleaner);
    assert!(matches!(young, Report::Waiting(_)), "{young:?}");
    assert_eq!(fx.candidate_ref(), Some(orphan.clone()));

    // Old enough, but the confirming read fails: it stays.
    fx.world(|w| w.calls.clear());
    fx.fail("candidates", 2);
    let unconfirmed = Step::new(&[]).after(Duration::minutes(31)).run(&cleaner);
    assert!(matches!(unconfirmed, Report::Waiting(_)), "{unconfirmed:?}");
    assert_eq!(fx.candidate_ref(), Some(orphan.clone()));
    fx.heal();
    fx.world(|w| w.calls.clear());

    let old = Step::new(&[]).after(Duration::minutes(31)).run(&cleaner);
    assert_eq!(old, Report::OrphanRemoved { head: orphan });
    assert_eq!(fx.candidate_ref(), None);
    // The slot is free again: a replacement can publish.
    assert!(matches!(
        Step::new(&passed)
            .after(Duration::minutes(32))
            .run(&cleaner),
        Report::Published {
            recovered: false,
            ..
        }
    ));
}

#[test]
fn a_stale_cleanup_leaves_a_changed_branch_alone() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.fail("open_candidate", 1);
    assert!(matches!(Step::new(&passed).run(&fx.worker("a")), Report::Waiting(_)));
    let orphan = fx.candidate_ref().unwrap();
    // Between this worker's last read and its delete, the branch is replaced.
    let (origin, replacement) = (fx.origin.clone(), fx.main());
    let moved = replacement.clone();
    fx.hook("delete_ref", 1, move |_| {
        git(&origin, &["update-ref", &format!("refs/heads/{BRANCH}"), &moved]);
    });
    let report = Step::new(&[])
        .after(Duration::minutes(45))
        .run(&fx.worker("b"));
    assert!(matches!(&report, Report::Waiting(why) if why.contains("moved")), "{report:?}");
    assert_ne!(orphan, replacement);
    assert_eq!(fx.candidate_ref(), Some(replacement));
}

#[test]
fn unreadable_state_changes_nothing() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    let before = (fx.writes(), fx.candidate_ref());
    for point in ["candidate_ref", "candidates", "default_tip", "fetch"] {
        fx.fail(point, 0);
        let report = Step::new(&passed).after(Duration::hours(1)).run(&worker);
        assert!(
            matches!(report, Report::Waiting(_) | Report::InFlight { .. }),
            "{point}: {report:?}"
        );
        fx.heal();
    }
    assert_eq!((fx.writes(), fx.candidate_ref()), before);
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);

    // With nothing in flight, an unreadable forge publishes nothing either.
    let fx = Fixture::new();
    let passed = fx.three();
    for point in ["candidate_ref", "candidates", "default_tip"] {
        fx.fail(point, 0);
        let report = Step::new(&passed).run(&fx.worker(point));
        assert!(matches!(report, Report::Waiting(_)), "{point}: {report:?}");
        fx.heal();
    }
    assert!(fx.writes().is_empty() && fx.candidate_ref().is_none());
}

#[test]
fn a_merged_candidate_keeps_the_slot_until_it_is_reconciled() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (_, candidate) = published(&fx, &worker);
    let record = record_of(&fx, candidate);
    // It landed (by the later landing gate), and the forge deleted the branch.
    fx.world(|w| {
        let pr = w.prs.get_mut(&candidate).unwrap();
        pr.open = false;
        pr.merged = true;
        pr.frozen_head = Some(record.candidate_head.clone());
    });
    git(&fx.origin, &["update-ref", "-d", &format!("refs/heads/{BRANCH}")]);

    let more: Vec<(u32, String)> = (4..=6)
        .map(|n| (n, fx.pr(n, &format!("f{n}.txt"), "more\n")))
        .collect();
    let waiting = Report::AwaitingReconciliation { candidate };
    assert_eq!(Step::new(&more).run(&worker), waiting);
    // Only a trusted note for this batch frees the slot.
    let note = format!("{} id={} -->", ledger::RECONCILED_PREFIX, record.id);
    fx.world(|w| {
        w.prs
            .get_mut(&candidate)
            .unwrap()
            .comments
            .push((note.clone(), false))
    });
    assert_eq!(Step::new(&more).run(&worker), waiting);
    let other = format!("{} id=batch-00000000 -->", ledger::RECONCILED_PREFIX);
    fx.world(|w| {
        w.prs
            .get_mut(&candidate)
            .unwrap()
            .comments
            .push((other, true))
    });
    assert_eq!(Step::new(&more).run(&worker), waiting);
    assert_eq!(fx.candidate_ref(), None);

    fx.world(|w| {
        w.prs
            .get_mut(&candidate)
            .unwrap()
            .comments
            .push((note, true))
    });
    assert!(matches!(Step::new(&more).run(&worker), Report::Published { .. }));
}

// --- Review and CI --------------------------------------------------------

#[test]
fn a_candidate_an_outsider_opened_is_not_read_as_a_batch() {
    let fx = Fixture::new();
    let passed = fx.three();
    fx.world(|w| w.untrusted_candidates = true);
    let report = Step::new(&passed).run(&fx.worker("a"));
    assert!(matches!(&report, Report::Waiting(why) if why.contains("trusted")), "{report:?}");
    // Its body is a perfect record, and still nobody is reserved on its word.
    let candidate = fx.candidate_prs()[0].0;
    assert!(ledger::parse_record(&fx.world(|w| w.prs[&candidate].body.clone())).is_some());
    let later = Step::new(&passed)
        .after(Duration::hours(30))
        .run(&fx.worker("b"));
    assert!(matches!(later, Report::Waiting(_)), "{later:?}");
    assert!(passed.iter().all(|(n, _)| !fx.has(*n, SEQUENCED)));
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
}

#[test]
fn a_record_copied_elsewhere_is_prose() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (_, candidate) = published(&fx, &worker);
    let body = fx.world(|w| w.prs[&candidate].body.clone());
    let marker = fx.trusted(1).pop().unwrap();
    // The same record in an ordinary PR's body, and a member's reservation
    // marker copied by an outsider onto another PR, claim nothing.
    fx.pr(7, "f7.txt", "seven\n");
    fx.world(|w| {
        let pr = w.prs.get_mut(&7).unwrap();
        pr.body = body;
        pr.labels.push(SEQUENCED.to_string());
        pr.comments.push((marker, false));
    });
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
    assert_eq!(fx.membership(7), None);
    assert!(matches!(Step::new(&[]).run(&worker), Report::InFlight { reserved: 0, .. }));
}

#[test]
fn a_record_that_does_not_match_the_branch_ends_the_attempt() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    let record = record_of(&fx, candidate);
    // The body now claims another head than the one on the branch.
    fx.world(|w| {
        let pr = w.prs.get_mut(&candidate).unwrap();
        pr.body = pr.body.replace(&record.candidate_head, &record.base);
    });
    let report = Step::new(&[]).run(&worker);
    assert!(
        matches!(&report, Report::Aborted { cause, .. } if *cause == "candidate-moved"
            || *cause == "member-changed"),
        "{report:?}"
    );
    assert!(fx.candidate_prs().iter().all(|(_, open, _)| !open));
    assert!(passed.iter().all(|(n, _)| fx.has(*n, APPROVED)));
}

#[test]
fn unavailable_evidence_waits_and_then_the_age_bound_applies() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    let before = fx.writes();
    fx.world(|w| w.prs.get_mut(&2).unwrap().unreadable = true);
    for hours in [1, 6, 11] {
        let report = Step::new(&[]).after(Duration::hours(hours)).run(&worker);
        assert!(matches!(&report, Report::Waiting(why) if why.contains("#2")), "{report:?}");
    }
    assert_eq!(fx.writes(), before);
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
    // Past `maxAgeHours` the attempt ends; #2's release waits for a readable #2.
    let old = Step::new(&[]).after(Duration::hours(13)).run(&worker);
    assert!(
        matches!(
            &old,
            Report::Aborted {
                cause: "age",
                pending: Some(_),
                ..
            }
        ),
        "{old:?}"
    );
    assert!(fx.candidate_ref().is_some() && fx.has(2, SEQUENCED));
    fx.world(|w| w.prs.get_mut(&2).unwrap().unreadable = false);
    aborted(&Step::new(&[]).after(Duration::hours(13)).run(&worker), "closed");
    nothing_in_flight(&fx, &[1, 2, 3]);
    assert!(passed.iter().all(|(n, _)| fx.has(*n, APPROVED)));
}

#[test]
fn a_replacement_is_a_new_pr_that_needs_its_own_review() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (mut passed, first) = published(&fx, &worker);
    let first_head = record_of(&fx, first).candidate_head;
    // The first candidate is approved, then a member is pushed.
    fx.world(|w| {
        let pr = w.prs.get_mut(&first).unwrap();
        pr.labels = vec![APPROVED.to_string()];
        pr.comments.push((approval(&first_head), true));
    });
    let new_head = fx.push("pr-2", "f2.txt", "change 2, again\n");
    aborted(&Step::new(&[]).run(&worker), "member-changed");
    fx.world(|w| {
        w.prs
            .get_mut(&2)
            .unwrap()
            .comments
            .push((approval(&new_head), true))
    });
    passed[1].1 = new_head;

    let Report::Published { candidate, .. } = Step::new(&passed).run(&worker) else {
        panic!("no replacement");
    };
    assert_ne!(candidate, first);
    let replacement = fx.world(|w| w.prs[&candidate].clone());
    assert_ne!(record_of(&fx, candidate).candidate_head, first_head);
    // Nothing of the first candidate's verdict came along.
    assert_eq!(replacement.labels, vec![ledger::REVIEW_REQUESTED.to_string()]);
    assert!(replacement.comments.is_empty());
}

#[test]
fn a_rejected_candidate_ends_the_attempt() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    fx.world(|w| {
        w.prs.get_mut(&candidate).unwrap().labels = vec!["loom:changes-requested".to_string()];
    });
    aborted(&Step::new(&[]).run(&worker), "candidate-rejected");
    nothing_in_flight(&fx, &[1, 2, 3]);
    // The members' own verdicts did not move.
    assert!(passed.iter().all(|(n, _)| fx.has(*n, APPROVED)));
}

// --- Ownership ------------------------------------------------------------

fn queue_decision(
    fx: &Fixture,
    pr: u32,
    approved_head: &str,
) -> crate::forge_merge_queue::authz::AuthzDecision {
    use crate::forge_merge_queue::authz::{evaluate, Fact};
    use crate::forge_merge_queue::forge::{facts_from, PrSnapshot};
    let state = fx.world(|w| w.prs[&pr].clone());
    let snapshot = PrSnapshot {
        number: pr,
        state: crate::forge_merge_queue::ops::PrState::Open,
        head_sha: approved_head.to_string(),
        head_ref: state.head_ref.clone(),
        labels: state.labels.clone(),
        merged_at: None,
    };
    let mut facts = facts_from(&snapshot, &state.trusted());
    facts.kept_set_held = Fact::Known(false);
    evaluate(&facts, approved_head)
}

#[test]
fn a_reserved_member_is_refused_by_the_direct_and_the_queue_path() {
    use crate::forge_merge_queue::authz::{AuthzDecision, DenyReason};
    let fx = Fixture::new();
    let worker = fx.worker("a");
    // An unrelated approved PR that is not offered to the batch.
    let bystander = fx.pr(9, "f9.txt", "nine\n");
    // A merge worker found #2 approved at this head before it was reserved.
    let discovered = fx.pr(2, "f2.txt", "change 2\n");
    assert_eq!(queue_decision(&fx, 2, &discovered), AuthzDecision::Authorized);
    let passed = vec![
        (1, fx.pr(1, "f1.txt", "change 1\n")),
        (2, discovered.clone()),
        (3, fx.pr(3, "f3.txt", "change 3\n")),
    ];
    assert!(matches!(Step::new(&passed).run(&worker), Report::Published { .. }));

    for (number, head) in &passed {
        // Direct: the verdict-contradiction guard reads the label.
        let labels = fx.labels(*number).join("\n");
        assert_eq!(crate::merge_pr::labels::contradiction(&labels), Some(SEQUENCED));
        // Queue: the same approved head is no longer authorized.
        assert_eq!(
            queue_decision(&fx, *number, head),
            AuthzDecision::Denied(vec![DenyReason::Sequenced])
        );
    }
    // The bystander is untouched and still mergeable by both paths.
    assert_eq!(crate::merge_pr::labels::contradiction(&fx.labels(9).join("\n")), None);
    assert_eq!(queue_decision(&fx, 9, &bystander), AuthzDecision::Authorized);
    assert_eq!(fx.membership(9), None);
}

#[test]
fn an_approved_green_candidate_is_refused_by_the_queue_handoff() {
    use crate::forge_merge_queue::authz::{AuthzDecision, DenyReason};
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (_, candidate) = published(&fx, &worker);
    let head = record_of(&fx, candidate).candidate_head;
    fx.world(|w| {
        let pr = w.prs.get_mut(&candidate).unwrap();
        pr.labels = vec![APPROVED.to_string()];
        pr.comments.push((approval(&head), true));
    });
    // Decided from the PR's head branch alone: any process, any time.
    for _ in 0..2 {
        assert_eq!(
            queue_decision(&fx, candidate, &head),
            AuthzDecision::Denied(vec![DenyReason::BatchCandidate])
        );
    }
    assert!(crate::merge_pr::batch::is_candidate_branch(BRANCH));
    assert!(!crate::merge_pr::batch::is_candidate_branch("loom/batch"));
    assert!(!crate::merge_pr::batch::is_candidate_branch("loom/batch/"));
    assert!(!crate::merge_pr::batch::is_candidate_branch("feature/loom/batch/main"));
}

#[test]
fn a_pr_claimed_or_queued_by_a_competing_path_is_not_adopted() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let mut passed = fx.three();
    passed.push((4, fx.pr(4, "f4.txt", "four\n")));
    passed.push((5, fx.pr(5, "f5.txt", "five\n")));
    // Before selection: #4 is queued and #5 is being treated.
    fx.world(|w| w.prs.get_mut(&4).unwrap().queued = true);
    fx.add_label(5, "loom:treating");
    let Report::Published {
        members, candidate, ..
    } = Step::new(&passed).run(&worker)
    else {
        panic!("not published");
    };
    assert_eq!(members, vec![1, 2, 3]);
    assert!(!fx.has(4, SEQUENCED) && !fx.has(5, SEQUENCED));

    // After publication: a merge worker that found #3 earlier queues it.
    fx.world(|w| w.prs.get_mut(&3).unwrap().queued = true);
    aborted(&Step::new(&[]).run(&worker), "member-changed");
    nothing_in_flight(&fx, &[1, 2, 3]);
    assert_eq!(fx.candidate_prs(), vec![(candidate, false, false)]);
}

#[test]
fn a_member_taken_while_it_is_being_reserved_ends_the_attempt() {
    let fx = Fixture::new();
    let passed = fx.three();
    // #3 is pushed after the publisher read it and before its reservation
    // landed: the re-read that follows the reservations must see it.
    let (author, origin) = (fx.author.clone(), fx.origin.clone());
    fx.hook("labels:3", 1, move |_| {
        git(&author, &["fetch", "-q", "origin"]);
        git(&author, &["checkout", "-q", "-B", "work", "origin/pr-3"]);
        commit_file(&author, "f3.txt", "pushed late\n", "late push");
        git(
            &author,
            &[
                "push",
                "-q",
                origin.to_str().unwrap(),
                "HEAD:refs/heads/pr-3",
            ],
        );
    });
    let report = Step::new(&passed).run(&fx.worker("a"));
    aborted(&report, "member-changed");
    nothing_in_flight(&fx, &[1, 2, 3]);
}

#[test]
fn a_superseded_reservation_ends_the_attempt_and_the_newer_hold_survives() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    // A human orders #1 behind another PR: a newer marker than the batch's.
    let human = crate::merge_pr::sequence::marker_text(&sequence::SequenceMarker {
        after: 42,
        pred_head: "b".repeat(40),
        follower_head: passed[0].1.clone(),
        plan: "after-42".to_string(),
        source: None,
    });
    fx.world(|w| w.prs.get_mut(&1).unwrap().comments.push((human, true)));
    aborted(&Step::new(&[]).run(&worker), "reservation-lost");
    // The human's hold stands; the batch's other reservations are gone.
    assert!(fx.has(1, SEQUENCED));
    assert_eq!(fx.membership(1), None);
    nothing_in_flight(&fx, &[2, 3]);
    assert_eq!(fx.candidate_prs(), vec![(candidate, false, false)]);

    // A reservation a human removed by hand is lost, and is not put back.
    let fx = Fixture::new();
    let worker = fx.worker("a");
    published(&fx, &worker);
    fx.world(|w| w.prs.get_mut(&2).unwrap().labels.retain(|l| l != SEQUENCED));
    aborted(&Step::new(&[]).run(&worker), "reservation-lost");
    nothing_in_flight(&fx, &[1, 2, 3]);
}

// --- Abort and release ----------------------------------------------------

#[test]
fn a_pushed_member_aborts_and_the_abort_can_be_repeated() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    let id = record_of(&fx, candidate).id;
    fx.push("pr-2", "f2.txt", "a later push\n");

    let report = Step::new(&[]).run(&worker);
    aborted(&report, "member-changed");
    nothing_in_flight(&fx, &[1, 2, 3]);
    assert_eq!(fx.candidate_prs(), vec![(candidate, false, false)]);
    assert!(ledger::abort_recorded(&fx.trusted(candidate), &id));
    // Approvals and every other label are exactly as they were.
    for (number, _) in &passed {
        assert_eq!(fx.labels(*number), vec![APPROVED.to_string()]);
    }
    // Repeating it finds nothing left to do and writes nothing.
    let settled = fx.writes();
    assert!(matches!(Step::new(&[]).run(&fx.worker("b")), Report::NoBatch { .. }));
    assert_eq!(fx.writes(), settled);
}

#[test]
fn an_interrupted_abort_is_finished_without_touching_other_holds() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (passed, candidate) = published(&fx, &worker);
    // While in flight: a human holds #1, and #2 gets a newer approval.
    fx.add_label(1, "loom:operator");
    fx.world(|w| {
        w.prs
            .get_mut(&2)
            .unwrap()
            .comments
            .push((approval(&passed[1].1), true))
    });
    // The abort is cut off while releasing #3.
    fx.fail("labels:3", 0);
    let first = Step::new(&[]).run(&worker);
    assert!(
        matches!(
            &first,
            Report::Aborted {
                cause: "member-changed",
                pending: Some(_),
                ..
            }
        ),
        "{first:?}"
    );
    // The candidate is closed, the branch stays for the repeat, #3 is held.
    assert_eq!(fx.candidate_prs(), vec![(candidate, false, false)]);
    assert!(fx.candidate_ref().is_some() && fx.has(3, SEQUENCED));
    // Meanwhile another attempt's hold lands on #3's neighbour #2.
    let other = crate::merge_pr::sequence::marker_text(&sequence::SequenceMarker {
        after: 77,
        pred_head: "c".repeat(40),
        follower_head: passed[1].1.clone(),
        plan: "cons-1234abcd".to_string(),
        source: Some("pass".to_string()),
    });
    fx.world(|w| {
        let pr = w.prs.get_mut(&2).unwrap();
        pr.labels.push(SEQUENCED.to_string());
        pr.comments.push((other, true));
    });
    fx.heal();

    aborted(&Step::new(&[]).run(&fx.worker("b")), "closed");
    assert_eq!(fx.candidate_ref(), None);
    // Only this batch's own reservations went.
    assert!(!fx.has(3, SEQUENCED) && !fx.has(1, SEQUENCED));
    assert!(fx.has(1, "loom:operator") && fx.has(1, APPROVED));
    assert!(fx.has(2, SEQUENCED), "another attempt's hold was released");
    assert!(fx.has(2, APPROVED));
    let approvals = fx
        .trusted(2)
        .iter()
        .filter(|b| b.contains("verdict=approved"))
        .count();
    assert_eq!(approvals, 2);
}

#[test]
fn a_hold_or_a_withdrawn_approval_on_a_member_aborts() {
    for change in ["hold", "approval", "closed"] {
        let fx = Fixture::new();
        let worker = fx.worker("a");
        published(&fx, &worker);
        fx.world(|w| {
            let pr = w.prs.get_mut(&1).unwrap();
            match change {
                "hold" => pr.labels.push("loom:blocked".to_string()),
                "approval" => pr.labels.retain(|l| l != APPROVED),
                _ => pr.open = false,
            }
        });
        aborted(&Step::new(&[]).run(&worker), "member-changed");
        nothing_in_flight(&fx, &[1, 2, 3]);
        assert_eq!(fx.has(1, "loom:blocked"), change == "hold");
    }
}

#[test]
fn a_moved_candidate_head_aborts() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    published(&fx, &worker);
    let pushed = fx.push(BRANCH, "extra.txt", "a push to the candidate\n");
    assert_eq!(fx.candidate_ref(), Some(pushed));
    aborted(&Step::new(&[]).run(&worker), "candidate-moved");
    nothing_in_flight(&fx, &[1, 2, 3]);
}

#[test]
fn a_moved_base_aborts_on_the_direct_route_and_not_on_the_queue_route() {
    // Direct: the tip must be the recorded base.
    let fx = Fixture::new();
    let worker = fx.worker("a");
    published(&fx, &worker);
    fx.push("main", "elsewhere.txt", "another merge\n");
    aborted(&Step::new(&[]).run(&worker), "base-moved");
    nothing_in_flight(&fx, &[1, 2, 3]);

    // Queue: the recorded base only has to stay an ancestor of the tip.
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let passed = fx.three();
    let queue = || Step::new(&[]).route(Ok(Route::Queue));
    assert!(matches!(
        Step::new(&passed).route(Ok(Route::Queue)).run(&worker),
        Report::Published { .. }
    ));
    fx.push("main", "elsewhere.txt", "another merge\n");
    assert!(matches!(queue().run(&worker), Report::InFlight { .. }));
    // History rewritten under it: the base is no ancestor any more.
    git(&fx.author, &["checkout", "-q", "--orphan", "rewritten"]);
    commit_file(&fx.author, "base.txt", "rewritten\n", "rewritten history");
    git(&fx.author, &["push", "-q", "--force", "origin", "HEAD:refs/heads/main"]);
    aborted(&queue().run(&worker), "base-moved");
    nothing_in_flight(&fx, &[1, 2, 3]);
}

#[test]
fn disabling_batching_aborts_the_batch_in_flight() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    published(&fx, &worker);
    let off = Settings {
        enabled: false,
        ..on(3)
    };
    aborted(&Step::new(&[]).settings(Ok(off)).run(&worker), "disabled");
    nothing_in_flight(&fx, &[1, 2, 3]);
    // An invalid setting is not a ruling to disable: nothing is touched.
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (_, candidate) = published(&fx, &worker);
    let invalid = Step::new(&[])
        .settings(Err("bogus".to_string()))
        .run(&worker);
    assert!(matches!(invalid, Report::Refused(_)));
    // A route that is refused now is not a confirmed change either: it waits.
    let unrouted = Step::new(&[])
        .route(Err("rules unreadable".to_string()))
        .run(&worker);
    assert!(matches!(unrouted, Report::Waiting(_)), "{unrouted:?}");
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
}

#[test]
fn an_old_batch_aborts_and_repeated_aborts_pause_batching_once() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let passed = fx.three();
    let two_aborts = Settings {
        max_consecutive_aborts: 2,
        ..on(3)
    };
    let step = |hours: i64, passed| {
        Step::new(passed)
            .settings(Ok(two_aborts))
            .after(Duration::hours(hours))
    };
    // Two batches in a row age out (`maxAgeHours` is 12).
    assert!(matches!(step(0, &passed).run(&worker), Report::Published { .. }));
    assert!(matches!(step(11, &[]).run(&worker), Report::InFlight { .. }));
    aborted(&step(13, &[]).run(&worker), "age");
    // One abort does not pause.
    assert!(matches!(step(14, &passed).run(&worker), Report::Published { .. }));
    aborted(&step(28, &[]).run(&worker), "age");
    nothing_in_flight(&fx, &[1, 2, 3]);

    // Two do, for `maxAgeHours` from the last abort, and it is said once.
    let newest = fx.candidate_prs()[0].0;
    for hours in [29, 33, 39] {
        let report = step(hours, &passed).run(&worker);
        assert!(matches!(report, Report::Paused { .. }), "{hours}h: {report:?}");
    }
    let notices = fx
        .trusted(newest)
        .iter()
        .filter(|b| b.contains(ledger::PAUSED_PREFIX))
        .count();
    assert_eq!(notices, 1);
    assert_eq!(fx.candidate_ref(), None);
    // Nobody is held by the pause, and it ends by itself.
    assert!(passed
        .iter()
        .all(|(n, _)| fx.labels(*n) == vec![APPROVED.to_string()]));
    assert!(matches!(step(41, &passed).run(&worker), Report::Published { .. }));
}

#[test]
fn a_held_candidate_is_left_alone_whatever_its_age() {
    let fx = Fixture::new();
    let worker = fx.worker("a");
    let (_, candidate) = published(&fx, &worker);
    fx.add_label(candidate, "loom:operator");
    fx.push("pr-2", "f2.txt", "a later push\n");
    let before = fx.writes();
    let off = Settings {
        enabled: false,
        ..on(3)
    };
    for step in [
        Step::new(&[]),
        Step::new(&[]).after(Duration::hours(500)),
        Step::new(&[]).settings(Ok(off)),
    ] {
        assert_eq!(step.run(&worker), Report::CandidateHeld { candidate });
    }
    assert_eq!(fx.writes(), before);
    assert_eq!(fx.candidate_prs(), vec![(candidate, true, false)]);
    assert!(fx.candidate_ref().is_some() && fx.has(1, SEQUENCED));
}

// --- Conflict handoff -----------------------------------------------------

/// #1 changes a line of `shared.txt` that `main` then changes differently.
fn base_conflict(fx: &Fixture) -> (String, String) {
    let head = fx.pr(1, "shared.txt", "one\nTWO from the PR\nthree\n");
    let base = fx.push("main", "shared.txt", "one\ntwo from main\nthree\n");
    (head, base)
}

#[test]
fn a_base_conflict_goes_to_repair_even_when_too_few_members_remain() {
    let fx = Fixture::new();
    let (head, base) = base_conflict(&fx);
    let passed = vec![
        (1, head.clone()),
        (2, fx.pr(2, "f2.txt", "two\n")),
        (3, fx.pr(3, "f3.txt", "three\n")),
    ];
    let report = Step::new(&passed).run(&fx.worker("a"));
    assert_eq!(
        report,
        Report::NoBatch {
            accepted: vec![2, 3],
            conflicts: vec![1]
        }
    );
    assert_eq!(fx.candidate_ref(), None);
    // The approved-PR repair transition, with the PR, head and base it saw.
    let mut labels = fx.labels(1);
    labels.sort();
    assert_eq!(labels, vec!["loom:changes-requested", "loom:merge-conflict"]);
    let flag = fx.trusted(1).pop().unwrap();
    assert!(flag.contains(crate::claim_reconciliation::review_conflict::BASE_CONFLICT_MARKER));
    assert!(flag.contains(&format!("{head} verdict=changes-requested")));
    assert!(flag.contains("#1") && flag.contains(&base));
    assert!(crate::claim_reconciliation::review_conflict::flag_is_latest(&fx.trusted(1)));
    // The others are untouched.
    assert_eq!(fx.labels(2), vec![APPROVED.to_string()]);

    // With enough members left, the batch goes out without it.
    let fx = Fixture::new();
    let (head, _) = base_conflict(&fx);
    let passed = vec![
        (1, head),
        (2, fx.pr(2, "f2.txt", "two\n")),
        (3, fx.pr(3, "f3.txt", "three\n")),
    ];
    let report = Step::new(&passed).min(2).run(&fx.worker("a"));
    assert!(
        matches!(&report, Report::Published { members, conflicts, .. }
            if *members == vec![2, 3] && *conflicts == vec![1]),
        "{report:?}"
    );
    assert!(!fx.has(1, SEQUENCED) && fx.has(1, "loom:merge-conflict"));
}

#[test]
fn a_stale_head_keeps_its_approval() {
    let fx = Fixture::new();
    let (head, _) = base_conflict(&fx);
    let passed = vec![
        (1, head),
        (2, fx.pr(2, "f2.txt", "two\n")),
        (3, fx.pr(3, "f3.txt", "three\n")),
    ];
    // #1 is pushed between the conflict being computed and the hand-off.
    let (author, origin) = (fx.author.clone(), fx.origin.clone());
    fx.hook("facts:1", 2, move |_| {
        git(&author, &["fetch", "-q", "origin"]);
        git(&author, &["checkout", "-q", "-B", "work", "origin/pr-1"]);
        commit_file(&author, "shared.txt", "one\ntwo from main\nthree\n", "resolved");
        git(
            &author,
            &[
                "push",
                "-q",
                origin.to_str().unwrap(),
                "HEAD:refs/heads/pr-1",
            ],
        );
    });
    let report = Step::new(&passed).run(&fx.worker("a"));
    assert_eq!(
        report,
        Report::NoBatch {
            accepted: vec![2, 3],
            conflicts: Vec::new()
        }
    );
    assert_eq!(fx.labels(1), vec![APPROVED.to_string()]);
    assert_eq!(fx.trusted(1).len(), 1);
    only_offers(&fx, &passed[1..]);

    // The same when the approval was withdrawn in that window.
    let fx = Fixture::new();
    let (head, _) = base_conflict(&fx);
    let passed = vec![
        (1, head),
        (2, fx.pr(2, "f2.txt", "two\n")),
        (3, fx.pr(3, "f3.txt", "three\n")),
    ];
    fx.hook("facts:1", 2, |w| {
        w.prs.get_mut(&1).unwrap().labels = vec!["loom:review-requested".to_string()];
    });
    assert!(matches!(
        Step::new(&passed).run(&fx.worker("a")),
        Report::NoBatch { conflicts, .. } if conflicts.is_empty()
    ));
    assert_eq!(fx.labels(1), vec!["loom:review-requested".to_string()]);
    only_offers(&fx, &passed[1..]);
}

#[test]
fn a_conflict_between_members_changes_no_label() {
    let fx = Fixture::new();
    // #2 and #3 each merge cleanly into the base, and conflict with each other.
    let passed = vec![
        (1, fx.pr(1, "f1.txt", "one\n")),
        (2, fx.pr(2, "shared.txt", "one\nTWO by #2\nthree\n")),
        (3, fx.pr(3, "shared.txt", "one\nTWO by #3\nthree\n")),
        (4, fx.pr(4, "f4.txt", "four\n")),
    ];
    let report = Step::new(&passed).run(&fx.worker("a"));
    assert!(
        matches!(&report, Report::Published { members, conflicts, .. }
            if *members == vec![1, 2, 4] && conflicts.is_empty()),
        "{report:?}"
    );
    // #3 is left for a later batch: approved, unreserved, uncommented.
    assert_eq!(fx.labels(3), vec![APPROVED.to_string()]);
    assert_eq!(fx.trusted(3).len(), 1);
}

#[test]
fn unavailable_git_evidence_is_not_a_conflict() {
    let fx = Fixture::new();
    let (head, _) = base_conflict(&fx);
    let passed = vec![
        (1, head),
        (2, fx.pr(2, "f2.txt", "two\n")),
        (3, fx.pr(3, "f3.txt", "three\n")),
    ];
    // This worker cloned before the PRs existed and cannot fetch now.
    let worker = fx.worker("a");
    git(&worker.root, &["remote", "set-url", "origin", "/nonexistent/origin.git"]);
    let report = Step::new(&passed).run(&worker);
    assert!(matches!(report, Report::Waiting(_)), "{report:?}");
    // The PR heads are missing from a worker that has the base.
    let fx = Fixture::new();
    let worker = fx.worker("early");
    let (head, _) = base_conflict(&fx);
    let passed = vec![
        (1, head),
        (2, fx.pr(2, "f2.txt", "two\n")),
        (3, fx.pr(3, "f3.txt", "three\n")),
    ];
    git(&worker.root, &["fetch", "-q", "origin", "refs/heads/main"]);
    fx.fail("fetch", 0);
    let report = Step::new(&passed).run(&worker);
    assert_eq!(
        report,
        Report::NoBatch {
            accepted: Vec::new(),
            conflicts: Vec::new()
        }
    );
    for (number, _) in &passed {
        assert_eq!(fx.labels(*number), vec![APPROVED.to_string()]);
    }
    assert!(fx.writes().is_empty());
}

// --- The ledger -----------------------------------------------------------

#[test]
fn a_record_is_read_back_exactly_or_not_at_all() {
    let sha = |c: &str| c.repeat(40);
    let record = BatchRecord {
        id: "batch-0a1b2c3d".to_string(),
        base: sha("a"),
        candidate_head: sha("b"),
        members: vec![
            Member {
                number: 12,
                head: sha("c"),
                merge_commit: sha("d"),
                tree: sha("e"),
            },
            Member {
                number: 7,
                head: sha("f"),
                merge_commit: sha("b"),
                tree: sha("1"),
            },
        ],
    };
    let body = ledger::candidate_body(&record, "main");
    assert_eq!(ledger::parse_record(&body), Some(record.clone()));
    // Truncated, doubled, reordered into a code block or hand-edited: no record.
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(ledger::parse_record(&lines[..2].join("\n")), None);
    assert_eq!(ledger::parse_record(&format!("{body}\n{}", lines[0])), None);
    assert_eq!(ledger::parse_record(&body.replace(&sha("c"), "c0ffee")), None);
    assert_eq!(ledger::parse_record(&body.replace("batch-0a1b2c3d", "cons-0a1b2c3d")), None);
    assert_eq!(ledger::parse_record(&body.replace("<!-- ", "<!- ")), None);
    assert_eq!(ledger::parse_record("no record here"), None);
    assert!(ledger::is_batch_id("batch-0a1b2c3d") && !ledger::is_batch_id("batch-0a1b2c3"));
}

#[test]
fn one_report_is_one_line() {
    let report = Report::Refused("line one\nline two".to_string());
    assert_eq!(report.line(), format!("{SENTINEL} REFUSED line one line two"));
    assert_eq!(Report::Disabled.line(), format!("{SENTINEL} DISABLED"));
    let published = Report::Published {
        candidate: 101,
        id: "batch-0a1b2c3d".to_string(),
        members: vec![1, 2, 3],
        conflicts: Vec::new(),
        recovered: false,
    };
    assert_eq!(
        published.line(),
        format!(
            "{SENTINEL} PUBLISHED candidate=101 id=batch-0a1b2c3d members=1,2,3 conflicts=- \
             recovered=false"
        )
    );
}
