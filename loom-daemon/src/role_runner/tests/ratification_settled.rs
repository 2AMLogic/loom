//! Tests for what the ratification lane keeps about a PR between ticks
//! (#15864): an unchanged PR costs no forge read, and nothing that was not
//! positively read is ever kept.

use crate::champion_hold::ratification::{self, ChangedFile, Comment};
use crate::role_runner::ratification_attempts::{lock, LaneMemory, DECISION_REFRESH_HOURS};
use crate::role_runner::ratification_dispatch::InstructionSource;
use crate::role_runner::ratification_lane::{
    run_lane_stats_with, tick_span, CommentSink, Config, FileListError, Key, KeyPost, LanePass,
    LaneState, OpenPr, Pin, PrSource, TickOutcome, KEY_DECISION, KEY_DECISION_REASON,
};
use crate::role_runner::ratification_settled::{
    verdict_until, PrAt, Recall, SettledMemo, COMPLETE_MINUTES, VERDICT_HOURS,
};
use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};
use crate::telemetry::trace::{SpanName, SpanRecord};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

const REPO: &str = "o/r";
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const DECLARES: &str = "Ratified only on operator merge.";

fn t0() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn mins(n: i64) -> DateTime<Utc> {
    t0() + TimeDelta::minutes(n)
}

fn cfg_with(extra: &serde_json::Value) -> Config {
    let mut doc = json!({"ratificationLane": {
        "enabled": true,
        "ee": {"repo": "k/i", "path": "ee.md", "commit": "a".repeat(40)},
        "market": {"repo": "k/i", "path": "market.md", "commit": "b".repeat(40)}
    }});
    if let Some(champion) = extra.get("champion") {
        doc["champion"] = champion.clone();
    }
    Config::from_effective(&doc)
}

fn cfg() -> Config {
    cfg_with(&json!({}))
}

/// A PR of [`REPO`] at a head and a base, as the memo is asked about it.
fn at<'a>(pr: u64, head: &'a str, base: Option<&'a str>) -> PrAt<'a> {
    PrAt {
        repo: REPO,
        pr,
        head_sha: head,
        base_ref: base,
    }
}

fn file(name: &str, content: &str) -> ChangedFile {
    ChangedFile {
        filename: name.into(),
        previous_filename: None,
        status: "modified".into(),
        head_content: Some(content.into()),
    }
}

/// A ratification request: the hold scans it and it declares.
fn request() -> Vec<ChangedFile> {
    vec![
        file("src/lib.rs", "fn main() {}"),
        file("ratification/requests/a.md", DECLARES),
    ]
}

/// Ordinary code: nothing the hold scans.
fn code() -> Vec<ChangedFile> {
    vec![file("src/lib.rs", "fn main() {}")]
}

fn marker(key: &str, head: &str) -> Comment {
    Comment::new("loom[bot]", &format!("<!-- ratify:key={key} sha={head} -->"))
}

fn both_keys(head: &str) -> Vec<Comment> {
    vec![marker("ee", head), marker("market", head)]
}

/// The listing's `updated_at` of a PR nothing happened to since the start.
const UNTOUCHED: &str = "2026-11-28T09:00:00Z";

/// A forge that counts every read it serves. Markers the lane posts become
/// trusted comments, as on the real forge. Each open PR is listed at a head
/// and a base (`None`: the listing showed no base ref, #15877), and at the
/// `updated_at` of its last touch.
#[derive(Default)]
struct Forge {
    prs: RefCell<Vec<(u64, String, Option<String>)>>,
    files: RefCell<HashMap<u64, Result<Vec<ChangedFile>, FileListError>>>,
    comments: RefCell<HashMap<u64, Result<Vec<Comment>, String>>>,
    file_reads: RefCell<Vec<u64>>,
    comment_reads: RefCell<Vec<u64>>,
    /// `pr` -> `updated_at`; a PR never touched lists at [`UNTOUCHED`].
    updated_at: RefCell<HashMap<u64, String>>,
}

impl Forge {
    /// Open `pr` at `head`, targeting `main`, with this change list and
    /// comment history.
    fn open(&self, pr: u64, head: &str, files: Vec<ChangedFile>, comments: Vec<Comment>) {
        self.open_at_base(pr, head, Some("main"), files, comments);
    }

    /// [`Forge::open`] at an explicit base.
    fn open_at_base(
        &self,
        pr: u64,
        head: &str,
        base: Option<&str>,
        files: Vec<ChangedFile>,
        comments: Vec<Comment>,
    ) {
        self.prs.borrow_mut().retain(|(n, _, _)| *n != pr);
        self.prs
            .borrow_mut()
            .push((pr, head.to_string(), base.map(str::to_string)));
        self.files.borrow_mut().insert(pr, Ok(files));
        self.comments.borrow_mut().insert(pr, Ok(comments));
    }

    /// The PR is retargeted to `base` without a push.
    fn retarget(&self, pr: u64, base: Option<&str>) {
        for row in self
            .prs
            .borrow_mut()
            .iter_mut()
            .filter(|(n, _, _)| *n == pr)
        {
            row.2 = base.map(str::to_string);
        }
    }

    fn close(&self, pr: u64) {
        self.prs.borrow_mut().retain(|(n, _, _)| *n != pr);
    }

    /// Something happened on the PR's thread, as the listing reports it.
    fn touch(&self, pr: u64, at: &str) {
        self.updated_at.borrow_mut().insert(pr, at.to_string());
    }

    /// `pr`'s `updated_at`, for a touch that must differ from the last.
    fn touch_at(&self, tick: i64) -> String {
        mins(5 * tick).to_rfc3339()
    }

    /// The `(file-list, comment-history)` reads served since the last call.
    fn take_reads(&self) -> (Vec<u64>, Vec<u64>) {
        (
            std::mem::take(&mut *self.file_reads.borrow_mut()),
            std::mem::take(&mut *self.comment_reads.borrow_mut()),
        )
    }
}

impl PrSource for Forge {
    fn open_prs(&self) -> Vec<OpenPr> {
        self.prs
            .borrow()
            .iter()
            .map(|(number, head, base)| OpenPr {
                number: *number,
                author: Some("alice".into()),
                head_sha: head.clone(),
                base_ref: base.clone(),
                updated_at: Some(
                    self.updated_at
                        .borrow()
                        .get(number)
                        .cloned()
                        .unwrap_or_else(|| UNTOUCHED.into()),
                ),
            })
            .collect()
    }
    fn files(
        &self,
        at: PrAt<'_>,
        _hold: &ratification::Config,
    ) -> Result<Vec<ChangedFile>, FileListError> {
        self.file_reads.borrow_mut().push(at.pr);
        self.files
            .borrow()
            .get(&at.pr)
            .cloned()
            .unwrap_or_else(|| Ok(Vec::new()))
    }
    fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
        self.comment_reads.borrow_mut().push(pr);
        self.comments
            .borrow()
            .get(&pr)
            .cloned()
            .unwrap_or_else(|| Ok(Vec::new()))
    }
    // Posted markers carry `block=<nwo>#<pr>`; the source must name its repo
    // for read-back to match them.
    fn nwo(&self) -> Option<&str> {
        Some(REPO)
    }
}

impl CommentSink for Forge {
    fn post(&self, pr: u64, body: &str) -> Result<(), String> {
        if let Some(Ok(comments)) = self.comments.borrow_mut().get_mut(&pr) {
            comments.push(Comment::new("loom[bot]", body));
        }
        Ok(())
    }
}

struct Instr;

impl InstructionSource for Instr {
    fn fetch(&self, _pin: &Pin) -> Result<String, String> {
        Ok("INSTR".into())
    }
    fn repo_is_private(&self, _repo: &str) -> Option<bool> {
        Some(true)
    }
}

/// A runner whose sessions write a valid review, or nothing usable.
struct Runner {
    reviews: bool,
    calls: Vec<String>,
}

impl Runner {
    fn reviewing() -> Self {
        Self {
            reviews: true,
            calls: Vec::new(),
        }
    }
    fn silent() -> Self {
        Self {
            reviews: false,
            calls: Vec::new(),
        }
    }
}

impl RoleInvocationRunner for Runner {
    fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
        self.calls.push(role.to_string());
        RoleTickOutcome::Success
    }
    fn last_output(&self) -> Option<String> {
        if !self.reviews {
            return Some("I stopped without writing a verdict.".into());
        }
        Some(match self.calls.last().map(String::as_str) {
            Some("ratification-market") => {
                "## Market-key review: sg13g2 comparator\n\n**Overall verdict:** competitive, priced below alternates.\n"
            }
            _ => "## EE-key review: sg13g2 comparator\n\n**Overall verdict:** approve, small and sane.\n",
        }
        .into())
    }
}

/// One host's lane memory, and passes over it at a chosen time.
#[derive(Default)]
struct Bench {
    memory: Mutex<LaneMemory>,
}

impl Bench {
    fn pass_as(
        &self,
        cfg: &Config,
        lane_session: Option<&str>,
        forge: &Forge,
        runner: &mut Runner,
        now: DateTime<Utc>,
    ) -> LanePass {
        run_lane_stats_with(
            cfg,
            lane_session,
            REPO,
            forge,
            &Instr,
            forge,
            runner,
            &LaneState {
                memory: &self.memory,
                ledger: None,
                clock: &move || now,
            },
        )
    }

    fn pass(&self, forge: &Forge, runner: &mut Runner, now: DateTime<Utc>) -> LanePass {
        self.pass_as(&cfg(), None, forge, runner, now)
    }

    fn kept(&self) -> usize {
        lock(&self.memory).settled.len()
    }
}

#[test]
fn a_second_tick_over_unchanged_prs_reads_nothing_per_pr() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    forge.open(2, &"2".repeat(40), request(), both_keys(&"2".repeat(40)));
    forge.open(3, &"3".repeat(40), code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();

    // Every thread is read once (#17493): a Clear PR's too, since an
    // operator's request can select it. That is the one read a PR that never
    // changes costs.
    let first = bench.pass(&forge, &mut r, mins(0));
    assert_eq!(forge.take_reads(), (vec![1, 2, 3], vec![1, 2, 3]));
    assert_eq!((first.read, first.settled, first.unreadable), (3, 0, 0));

    for tick in 1..=3 {
        let pass = bench.pass(&forge, &mut r, mins(5 * tick));
        assert_eq!(
            forge.take_reads(),
            (vec![], vec![]),
            "tick {tick} read a PR that had not changed"
        );
        assert_eq!((pass.read, pass.settled), (0, 3));
        assert!(pass.results.is_empty());
    }
    assert!(r.calls.is_empty(), "no session for a complete or a clear PR");
}

/// #17492: a pass keeps a decision for every PR it looked at. The settled
/// memory answers a PR whose keys are both marked with the same empty file
/// list as a PR that declares nothing, and the decision still tells them
/// apart. The `ratification_lane.select` span goes out when the recorded
/// decision changes and again at a refresh — never once per PR per tick.
#[test]
fn decisions_name_every_pr_and_a_settled_complete_is_not_a_settled_clear() {
    use crate::observability::ops::capture::capture;

    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    forge.open(2, &"2".repeat(40), request(), both_keys(&"2".repeat(40)));
    forge.open(3, &"3".repeat(40), request(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    let tokens = |pass: &LanePass| -> Vec<(u64, &'static str, Option<&'static str>)> {
        pass.decisions
            .iter()
            .map(|d| (d.pr, d.token(), d.reason()))
            .collect()
    };
    let select_spans = |spans: &[SpanRecord]| -> Vec<(u64, String, Option<String>)> {
        spans
            .iter()
            .filter(|s| s.name == SpanName::RatificationLaneSelect)
            .map(|s| {
                (
                    s.attributes["loom.pr_number"].parse().unwrap(),
                    s.attributes[KEY_DECISION].clone(),
                    s.attributes.get(KEY_DECISION_REASON).cloned(),
                )
            })
            .collect()
    };

    // Every PR read, every decision recorded once.
    let (first, emitted) = capture(|| bench.pass(&forge, &mut r, mins(0)));
    assert_eq!(first.settled, 0, "nothing was settled yet");
    assert_eq!(
        tokens(&first),
        [
            (1, "clear", None),
            (2, "complete", Some("marked")),
            (3, "eligible", None)
        ]
    );
    assert_eq!(
        select_spans(&emitted.spans),
        [
            (1, "clear".into(), None),
            (2, "complete".into(), Some("marked".into())),
            (3, "eligible".into(), None)
        ],
        "{:?}",
        emitted.spans
    );

    // The next tick answers PRs 1 and 2 from memory and says so — a settled
    // Complete is `complete`, never `clear`. PR 3's own posted keys settle
    // only once they are read back, which is this tick's one read.
    let (second, emitted) = capture(|| bench.pass(&forge, &mut r, mins(5)));
    assert_eq!((second.read, second.settled), (1, 2));
    assert_eq!(
        tokens(&second),
        [
            (1, "clear", Some("settled")),
            (2, "complete", Some("settled")),
            (3, "complete", Some("marked")),
        ]
    );
    assert_eq!(
        select_spans(&emitted.spans),
        [
            (1, "clear".into(), Some("settled".into())),
            (2, "complete".into(), Some("settled".into())),
            (3, "complete".into(), Some("marked".into()))
        ],
        "each change from the read answer is recorded once"
    );

    // The tick after that reads nothing per PR; PR 3's answer is now from
    // memory too, and that one change is the only record.
    let (third, emitted) = capture(|| bench.pass(&forge, &mut r, mins(10)));
    assert_eq!((third.read, third.settled), (0, 3));
    assert_eq!(
        tokens(&third),
        [
            (1, "clear", Some("settled")),
            (2, "complete", Some("settled")),
            (3, "complete", Some("settled"))
        ]
    );
    assert_eq!(select_spans(&emitted.spans), [(3, "complete".into(), Some("settled".into()))]);
    // An unchanged decision is not recorded again.
    let (same, emitted) = capture(|| bench.pass(&forge, &mut r, mins(15)));
    assert_eq!(tokens(&same), tokens(&third));
    assert!(select_spans(&emitted.spans).is_empty(), "{:?}", emitted.spans);

    // A new head is a new decision, recorded at once; its keys posted and
    // read back, then answered from memory — each a change, each recorded.
    forge.open(3, &"4".repeat(40), request(), vec![]);
    let (moved, emitted) = capture(|| bench.pass(&forge, &mut r, mins(20)));
    assert_eq!(tokens(&moved)[2], (3, "eligible", None));
    assert_eq!(select_spans(&emitted.spans), [(3, "eligible".into(), None)]);
    let (read_back, emitted) = capture(|| bench.pass(&forge, &mut r, mins(25)));
    assert_eq!(tokens(&read_back)[2], (3, "complete", Some("marked")));
    assert_eq!(select_spans(&emitted.spans), [(3, "complete".into(), Some("marked".into()))]);
    let (quiet, emitted) = capture(|| bench.pass(&forge, &mut r, mins(30)));
    assert_eq!(tokens(&quiet)[2], (3, "complete", Some("settled")));
    assert_eq!(select_spans(&emitted.spans), [(3, "complete".into(), Some("settled".into()))]);

    // After the refresh interval every decision is recorded again, and
    // until then none is.
    let (unchanged, emitted) = capture(|| bench.pass(&forge, &mut r, mins(35)));
    assert_eq!(tokens(&unchanged), tokens(&quiet));
    assert!(select_spans(&emitted.spans).is_empty());
    let refresh = mins(35 + 60 * DECISION_REFRESH_HOURS);
    let (refreshed, emitted) = capture(|| bench.pass(&forge, &mut r, refresh));
    assert_eq!(tokens(&refreshed)[0], (1, "clear", Some("settled")));
    assert_eq!(
        select_spans(&emitted.spans),
        [
            (1, "clear".into(), Some("settled".into())),
            (2, "complete".into(), Some("marked".into())),
            (3, "complete".into(), Some("marked".into()))
        ],
        "{:?}",
        emitted.spans
    );
}

#[test]
fn a_failed_file_list_read_is_not_kept_and_is_retried() {
    let forge = Forge::default();
    forge.open(1, HEAD, request(), vec![]);
    forge.files.borrow_mut().insert(1, Err("HTTP 502".into()));
    let bench = Bench::default();
    let mut r = Runner::silent();

    for tick in 0..3 {
        let pass = bench.pass(&forge, &mut r, mins(5 * tick));
        assert_eq!(pass.unreadable, 1, "counted, not read as no files");
        assert_eq!((pass.read, pass.settled), (1, 0));
        assert_eq!(forge.take_reads(), (vec![1], vec![]), "read again on tick {tick}");
        assert_eq!(bench.kept(), 0, "an unread list settles nothing");
    }
    assert!(r.calls.is_empty());

    // The read recovers: the PR is the ratification PR it always was.
    forge.files.borrow_mut().insert(1, Ok(request()));
    let pass = bench.pass(&forge, &mut r, mins(15));
    assert_eq!(pass.results.len(), 1, "selected once the list is readable");
    assert_eq!(pass.unreadable, 0);
}

#[test]
fn an_unreadable_candidate_file_is_not_kept_and_is_retried() {
    let forge = Forge::default();
    let mut unread = file("spec/a.md", "");
    unread.head_content = None;
    forge.open(1, HEAD, vec![unread], vec![]);
    let bench = Bench::default();
    let mut r = Runner::silent();

    for tick in 0..2 {
        let pass = bench.pass(&forge, &mut r, mins(5 * tick));
        assert_eq!(pass.unreadable, 1);
        assert_eq!(forge.take_reads(), (vec![1], vec![]));
        assert_eq!(bench.kept(), 0, "`Unreadable` is not a verdict");
    }

    // Read at last, it does not declare: clear, and kept.
    forge
        .files
        .borrow_mut()
        .insert(1, Ok(vec![file("spec/a.md", "A plain spec.")]));
    bench.pass(&forge, &mut r, mins(10));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));
    bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
}

#[test]
fn a_partial_file_read_is_retried_at_the_same_head_on_the_next_tick() {
    let forge = Forge::default();
    let mut files = request();
    let mut other = file("spec/other.md", "");
    other.head_content = None;
    files.push(other);
    forge.open(7, HEAD, files.clone(), vec![]);
    let bench = Bench::default();
    let mut runner = Runner::reviewing();

    let first = bench.pass(&forge, &mut runner, mins(0));
    assert_eq!(first.decisions[0].reason(), Some("content"));
    assert_eq!(forge.take_reads(), (vec![7], vec![]));
    assert!(runner.calls.is_empty());

    files.last_mut().unwrap().head_content = Some("A plain spec.".into());
    forge.files.borrow_mut().insert(7, Ok(files));
    let next = bench.pass(&forge, &mut runner, mins(5));
    assert_eq!(forge.take_reads().0, [7]);
    assert_eq!(next.decisions[0].token(), "eligible");
    assert_eq!(runner.calls, ["ratification-ee", "ratification-market"]);
}

#[test]
fn a_new_head_is_read_again() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    bench.pass(&forge, &mut r, mins(0));
    bench.pass(&forge, &mut r, mins(5));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));

    // A push turns the PR into a ratification request.
    let pushed = "c".repeat(40);
    forge.open(1, &pushed, request(), vec![]);
    let pass = bench.pass(&forge, &mut r, mins(10));
    // The comment history once for selection, once right before the
    // dispatch and once more right before each of the two markers is
    // posted (#16859).
    assert_eq!(forge.take_reads(), (vec![1], vec![1, 1, 1, 1]));
    assert_eq!(pass.results.len(), 1, "the new head is selected");
    assert_eq!(bench.kept(), 1, "the old head's verdict is dropped");

    // Head SHAs compare without case, like the markers do.
    forge.prs.borrow_mut()[0].1 = pushed.to_uppercase();
    bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads().0, Vec::<u64>::new());
}

/// #15877: a retargeted base changes `base..head` without a push, so the
/// kept verdict must not answer for it.
#[test]
fn a_retargeted_base_is_read_again_at_the_same_head() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    bench.pass(&forge, &mut r, mins(0));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));
    bench.pass(&forge, &mut r, mins(5));
    assert_eq!(forge.take_reads(), (vec![], vec![]), "fixed head and base: reused");

    // Retargeted to `dev` without a push: the PR is read again, and on this
    // base it is a ratification request.
    forge.retarget(1, Some("dev"));
    forge.files.borrow_mut().insert(
        1,
        Ok(vec![
            file("src/dev-only.rs", "fn main() {}"),
            file("ratification/requests/a.md", DECLARES),
        ]),
    );
    let pass = bench.pass(&forge, &mut r, mins(10));
    assert_eq!(
        forge.take_reads(),
        (vec![1], vec![1, 1, 1, 1]),
        "the same head, another base; the comments again before the dispatch and each post"
    );
    assert_eq!(pass.results.len(), 1, "selected on the base it now targets");
    assert_eq!(bench.kept(), 1, "the `main` verdict is dropped once it is no longer listed");

    // Back to `main`, still at the same head: nothing is kept for `main`
    // any more, so it is read again rather than answered from a verdict
    // that predates the round trip.
    forge.retarget(1, Some("main"));
    forge.files.borrow_mut().insert(1, Ok(code()));
    let pass = bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![1], vec![]));
    assert_eq!((pass.read, pass.settled), (1, 0));
    assert!(pass.results.is_empty());
    bench.pass(&forge, &mut r, mins(20));
    assert_eq!(forge.take_reads(), (vec![], vec![]), "and settled again");
}

/// #15877: a PR the listing shows without a base ref is still reviewed — its
/// head is known — but never from memory: a fresh read every tick, nothing
/// kept, never Complete.
#[test]
fn a_pr_without_a_base_is_read_fresh_every_tick_and_keeps_nothing() {
    let forge = Forge::default();
    // Both keys marked: with a base this PR would be Complete and unread.
    forge.open_at_base(1, HEAD, None, request(), both_keys(HEAD));
    let bench = Bench::default();
    let mut r = Runner::reviewing();

    for tick in 0..3 {
        let pass = bench.pass(&forge, &mut r, mins(5 * tick));
        assert_eq!(
            forge.take_reads(),
            (vec![1], vec![1]),
            "tick {tick}: read fresh, file list and comments"
        );
        assert_eq!((pass.read, pass.settled, pass.unreadable), (1, 0, 0));
        assert!(pass.results.is_empty(), "both keys marked: not selected");
        assert_eq!(bench.kept(), 0, "tick {tick}: nothing to key a verdict on");
    }
    assert!(r.calls.is_empty());

    // An empty base string is the same as none.
    forge.retarget(1, Some(""));
    let pass = bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));
    assert_eq!((pass.read, pass.settled), (1, 0));
    assert_eq!(bench.kept(), 0);

    // Listed at a base at last: settled from the next read on.
    forge.retarget(1, Some("main"));
    bench.pass(&forge, &mut r, mins(20));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));
    assert_eq!(bench.kept(), 1);
    let pass = bench.pass(&forge, &mut r, mins(25));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!(pass.settled, 1);
}

#[test]
fn a_changed_hold_config_is_read_again() {
    let forge = Forge::default();
    forge.open(1, HEAD, vec![file("chips/a.md", DECLARES)], vec![]);
    let bench = Bench::default();
    let mut r = Runner::silent();
    let plain = cfg();
    let widened = cfg_with(&json!({"champion": {"ratificationPaths": ["chips/**"]}}));
    assert_ne!(plain.hold, widened.hold);

    let pass = bench.pass_as(&plain, None, &forge, &mut r, mins(0));
    assert!(pass.results.is_empty(), "`chips/` is not scanned by default");
    bench.pass_as(&plain, None, &forge, &mut r, mins(5));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));

    // The repo adds `chips/**` to the detector: the kept `Clear` answered
    // another question, so the PR is read again and is now selected.
    let pass = bench.pass_as(&widened, None, &forge, &mut r, mins(10));
    assert_eq!(forge.take_reads(), (vec![1], vec![1, 1]));
    assert_eq!(pass.results.len(), 1);

    // And back: the verdict kept under the widened config does not answer
    // for the plain one. The thread did not move since its last read, so
    // the changed verdict costs the file list alone (#17493).
    let pass = bench.pass_as(&plain, None, &forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![1], vec![]));
    assert!(pass.results.is_empty());
}

#[test]
fn a_kept_verdict_expires_and_is_read_again() {
    let forge = Forge::default();
    forge.open(5, HEAD, code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    bench.pass(&forge, &mut r, t0());
    assert_eq!(forge.take_reads(), (vec![5], vec![5]));

    let until = verdict_until(5, t0());
    assert!(until >= t0() + TimeDelta::hours(VERDICT_HOURS));
    bench.pass(&forge, &mut r, until - TimeDelta::seconds(1));
    assert_eq!(forge.take_reads(), (vec![], vec![]), "still kept just before it expires");

    // Expired: read again (a retargeted base would be seen here), and kept
    // again from that read.
    let pass = bench.pass(&forge, &mut r, until);
    assert_eq!(forge.take_reads(), (vec![5], vec![]));
    assert_eq!((pass.read, pass.settled), (1, 0), "the thread did not move: files only");
    bench.pass(&forge, &mut r, until + TimeDelta::minutes(5));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
}

#[test]
fn verdicts_settled_together_do_not_expire_together() {
    let untils: HashSet<_> = (1..=40).map(|pr| verdict_until(pr, t0())).collect();
    assert_eq!(untils.len(), 40, "one expiry per PR number in a run of forty");
    assert!(untils
        .iter()
        .all(|u| *u >= t0() + TimeDelta::hours(VERDICT_HOURS)));
}

#[test]
fn a_hold_with_a_missing_key_is_read_every_tick() {
    let forge = Forge::default();
    forge.open(1, HEAD, request(), vec![marker("ee", HEAD)]);
    let bench = Bench::default();
    // The market session never writes a verdict, so the key stays missing.
    let mut r = Runner::silent();

    let first = bench.pass(&forge, &mut r, mins(0));
    assert_eq!(forge.take_reads(), (vec![1], vec![1, 1]));
    assert_eq!(first.results.len(), 1);

    for tick in 1..=4 {
        let pass = bench.pass(&forge, &mut r, mins(5 * tick));
        assert_eq!(
            forge.take_reads(),
            (vec![], vec![1, 1]),
            "tick {tick}: the comment history is read at selection and again \
             before the dispatch, the file list is not"
        );
        assert_eq!((pass.read, pass.settled), (1, 0), "never settled");
        assert_eq!(
            pass.results.len() + pass.held,
            1,
            "still a candidate on tick {tick}: dispatched, capped or deferred"
        );
    }
    assert!(r.calls.iter().all(|role| role == "ratification-market"));
}

#[test]
fn posted_keys_settle_only_once_they_are_read_back() {
    let forge = Forge::default();
    forge.open(1, HEAD, request(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();

    let pass = bench.pass(&forge, &mut r, mins(0));
    assert_eq!(pass.results.len(), 1);
    assert_eq!(r.calls, ["ratification-ee", "ratification-market"]);
    // Selection's read, one right before the dispatch, then one right
    // before each marker is posted (#16859).
    assert_eq!(forge.take_reads(), (vec![1], vec![1, 1, 1, 1]));

    // The pass that posted the markers kept nothing about them: the next
    // one reads the history and finds both keys.
    let pass = bench.pass(&forge, &mut r, mins(5));
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert_eq!((pass.read, pass.settled, pass.results.len()), (1, 0, 0));

    let pass = bench.pass(&forge, &mut r, mins(10));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!((pass.read, pass.settled), (0, 1));
    assert_eq!(r.calls.len(), 2, "no further session");
}

#[test]
fn a_complete_pr_is_checked_again_after_an_hour() {
    let forge = Forge::default();
    forge.open(1, HEAD, request(), both_keys(HEAD));
    let bench = Bench::default();
    let mut r = Runner::silent();
    bench.pass(&forge, &mut r, mins(0));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));
    bench.pass(&forge, &mut r, mins(COMPLETE_MINUTES - 1));
    assert_eq!(forge.take_reads(), (vec![], vec![]));

    // A marker is deleted on the forge. Within the hour the comment history
    // is read again (the file list is not) and the key is missing again.
    forge
        .comments
        .borrow_mut()
        .insert(1, Ok(vec![marker("ee", HEAD)]));
    let pass = bench.pass(&forge, &mut r, mins(COMPLETE_MINUTES));
    assert_eq!(forge.take_reads(), (vec![], vec![1, 1]));
    assert_eq!(pass.results.len(), 1, "the missing key is dispatched");
    assert_eq!(r.calls, ["ratification-market"]);
}

#[test]
fn a_touched_complete_head_rechecks_markers_against_its_declaring_files() {
    let forge = Forge::default();
    forge.open(1, HEAD, request(), both_keys(HEAD));
    let bench = Bench::default();
    let mut runner = Runner::silent();
    bench.pass(&forge, &mut runner, mins(0));
    forge.take_reads();

    forge
        .comments
        .borrow_mut()
        .insert(1, Ok(vec![marker("ee", HEAD)]));
    forge.touch(1, &forge.touch_at(1));
    for tick in 1..=2 {
        let pass = bench.pass(&forge, &mut runner, mins(5 * tick));
        assert_eq!(forge.take_reads(), (vec![], vec![1, 1]));
        assert_eq!(pass.decisions[0].token(), "eligible");
        assert_eq!(runner.calls.last().unwrap(), "ratification-market");
    }
}

#[test]
fn an_unreadable_comment_history_is_never_complete() {
    let forge = Forge::default();
    forge.open(1, HEAD, request(), vec![]);
    forge
        .comments
        .borrow_mut()
        .insert(1, Err("HTTP 502".into()));
    let bench = Bench::default();
    let mut r = Runner::reviewing();

    for tick in 0..3 {
        let pass = bench.pass(&forge, &mut r, mins(5 * tick));
        assert_eq!(pass.unreadable, 1);
        assert_eq!(forge.take_reads().1, vec![1], "read again on tick {tick}");
    }
    assert!(r.calls.is_empty(), "an unreadable history authorizes no session");
}

#[test]
fn the_session_that_built_a_pr_is_refused_on_every_tick() {
    let forge = Forge::default();
    let mut history = both_keys(HEAD);
    history.push(Comment::new(
        "loom[bot]",
        "<!-- loom:pr-lease-released role=builder host=h sweep=step-builder-9-1 -->",
    ));
    forge.open(1, HEAD, request(), history);
    let bench = Bench::default();
    let mut r = Runner::reviewing();

    for tick in 0..3 {
        let pass = bench.pass_as(&cfg(), Some("step-builder-9-1"), &forge, &mut r, mins(5 * tick));
        assert_eq!(pass.refused, 1, "refused on tick {tick}, as without the memory");
        assert_eq!(pass.settled, 0);
    }

    // Another session's pass finds both keys and settles the PR.
    let other = Bench::default();
    other.pass_as(&cfg(), Some("lane-2"), &forge, &mut r, mins(0));
    let pass = other.pass_as(&cfg(), Some("lane-2"), &forge, &mut r, mins(5));
    assert_eq!((pass.refused, pass.settled), (0, 1));
    assert!(r.calls.is_empty());
}

#[test]
fn verdicts_follow_the_open_pr_listing() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    forge.open(2, &"2".repeat(40), code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    bench.pass(&forge, &mut r, mins(0));
    assert_eq!(bench.kept(), 2);

    // Another repo's verdicts live in the same process memory.
    lock(&bench.memory).settled.settle(
        &PrAt {
            repo: "o/other",
            pr: 2,
            head_sha: HEAD,
            base_ref: Some("main"),
        },
        &ratification::Config::default(),
        &code(),
        mins(0),
    );
    assert_eq!(bench.kept(), 3);

    // An empty listing may be a failed read: nothing is forgotten.
    let listed = std::mem::take(&mut *forge.prs.borrow_mut());
    bench.pass(&forge, &mut r, mins(5));
    assert_eq!(bench.kept(), 3);

    // PR #2 merges: its verdict goes, the other repo's stays.
    *forge.prs.borrow_mut() = listed;
    forge.close(2);
    bench.pass(&forge, &mut r, mins(10));
    assert_eq!(bench.kept(), 2);
    let memory = lock(&bench.memory);
    let hold = ratification::Config::default();
    assert_eq!(
        memory
            .settled
            .recall(&at(1, HEAD, Some("main")), &hold, mins(10)),
        Recall::Clear
    );
    assert_eq!(
        memory
            .settled
            .recall(&at(2, &"2".repeat(40), Some("main")), &hold, mins(10)),
        Recall::Unknown
    );
    assert_eq!(
        memory.settled.recall(
            &PrAt {
                repo: "o/other",
                pr: 2,
                head_sha: HEAD,
                base_ref: Some("main")
            },
            &hold,
            mins(10)
        ),
        Recall::Clear
    );
}

#[test]
fn the_memo_keeps_only_a_verdict() {
    let hold = ratification::Config::default();
    let mut memo = SettledMemo::default();
    assert!(memo.is_empty());
    assert_eq!(memo.recall(&at(1, HEAD, Some("main")), &hold, t0()), Recall::Unknown);

    // Hold: the scanned files are kept, the rest of the list is not.
    assert!(memo.settle(&at(1, HEAD, Some("main")), &hold, &request(), t0()));
    let kept = vec![file("ratification/requests/a.md", DECLARES)];
    assert_eq!(memo.recall(&at(1, HEAD, Some("main")), &hold, t0()), Recall::Hold(kept.clone()));
    assert_eq!(
        ratification::scan(&kept, &hold),
        ratification::scan(&request(), &hold),
        "the kept files scan to the verdict the full list did"
    );

    // Both keys complete a Hold for an hour.
    memo.complete(&at(1, HEAD, Some("main")), t0());
    assert_eq!(
        memo.recall(&at(1, HEAD, Some("main")), &hold, mins(COMPLETE_MINUTES - 1)),
        Recall::Complete
    );
    assert_eq!(
        memo.recall(&at(1, HEAD, Some("main")), &hold, mins(COMPLETE_MINUTES)),
        Recall::Hold(kept)
    );

    // Both keys also complete a Clear PR. An unknown one keeps nothing.
    assert!(memo.settle(&at(2, HEAD, Some("main")), &hold, &code(), t0()));
    memo.complete(&at(2, HEAD, Some("main")), t0());
    memo.complete(&at(3, HEAD, Some("main")), t0());
    assert_eq!(memo.recall(&at(2, HEAD, Some("main")), &hold, t0()), Recall::Complete);
    assert_eq!(
        memo.recall(&at(2, HEAD, Some("main")), &hold, mins(COMPLETE_MINUTES)),
        Recall::RefreshThread
    );
    assert_eq!(memo.recall(&at(3, HEAD, Some("main")), &hold, t0()), Recall::Unknown);
    assert_eq!(memo.len(), 2);

    // An unreadable list is no verdict, and replaces one that was kept.
    let mut unread = file("spec/a.md", "");
    unread.head_content = None;
    assert!(!memo.settle(&at(2, HEAD, Some("main")), &hold, &[unread], t0()));
    assert_eq!(memo.recall(&at(2, HEAD, Some("main")), &hold, t0()), Recall::Unknown);

    // An expired verdict answers nothing and is pruned.
    let until = verdict_until(1, t0());
    assert_eq!(memo.recall(&at(1, HEAD, Some("main")), &hold, until), Recall::Unknown);
    memo.prune(REPO, until, None);
    assert!(memo.is_empty());
}

/// #15877: `pulls/{n}/files` is `base..head`, so the base ref is part of what
/// a verdict answers for.
#[test]
fn the_memo_keys_on_the_base_ref() {
    let hold = ratification::Config::default();
    let mut memo = SettledMemo::default();
    assert!(memo.settle(&at(1, HEAD, Some("main")), &hold, &code(), t0()));
    assert_eq!(memo.recall(&at(1, HEAD, Some("main")), &hold, t0()), Recall::Clear);

    // The same head at another base is another question.
    assert_eq!(memo.recall(&at(1, HEAD, Some("dev")), &hold, t0()), Recall::Unknown);
    assert_eq!(memo.len(), 1, "a lookup stores nothing");

    // A base is a branch name: it compares exactly, unlike the head SHA.
    assert_eq!(
        memo.recall(&at(1, &HEAD.to_uppercase(), Some("main")), &hold, t0()),
        Recall::Clear
    );
    assert_eq!(memo.recall(&at(1, HEAD, Some("Main")), &hold, t0()), Recall::Unknown);

    // Each base keeps its own verdict, and the pass's prune drops the one the
    // listing no longer shows.
    assert!(memo.settle(&at(1, HEAD, Some("dev")), &hold, &request(), t0()));
    assert_eq!(memo.len(), 2);
    let current = HashSet::from([(1, HEAD.to_string(), Some("dev".to_string()))]);
    memo.prune(REPO, t0(), Some(&current));
    assert_eq!(memo.len(), 1);
    assert_eq!(
        memo.recall(&at(1, HEAD, Some("dev")), &hold, t0()),
        Recall::Hold(vec![file("ratification/requests/a.md", DECLARES)])
    );
}

/// #15877: with no base to key on, nothing is looked up and nothing is kept.
#[test]
fn a_missing_base_keeps_nothing_and_answers_nothing() {
    let hold = ratification::Config::default();
    let mut memo = SettledMemo::default();
    for base in [None, Some(""), Some("   ")] {
        assert_eq!(memo.recall(&at(1, HEAD, base), &hold, t0()), Recall::Unknown);
        assert!(!memo.settle(&at(1, HEAD, base), &hold, &request(), t0()), "{base:?}");
        memo.complete(&at(1, HEAD, base), t0());
        assert!(memo.is_empty(), "{base:?}: a baseless PR settles nothing");
    }

    // It does not disturb a verdict kept under a real base, either.
    assert!(memo.settle(&at(1, HEAD, Some("main")), &hold, &code(), t0()));
    let mut unread = file("spec/a.md", "");
    unread.head_content = None;
    assert!(!memo.settle(&at(1, HEAD, None), &hold, &[unread], t0()));
    assert_eq!(memo.recall(&at(1, HEAD, Some("main")), &hold, t0()), Recall::Clear);
}

#[test]
fn the_tick_span_carries_settled_and_read() {
    let pass = LanePass {
        settled: 240,
        read: 6,
        ..LanePass::default()
    };
    let o = TickOutcome::from_pass(&pass);
    assert_eq!((o.reason, o.settled, o.read), ("nothing_to_do", 240, 6));
    let span = tick_span(std::path::Path::new("/r"), "step_dispatch", &o, t0()).bounded();
    assert_eq!(span.attributes["loom.ratification.settled"], "240");
    assert_eq!(span.attributes["loom.ratification.read"], "6");
    // Key outcomes keep their own slots after the two new header counts.
    let ran = TickOutcome::from_run(&[(7, vec![(Key::Market, KeyPost::Posted)])], 0);
    let span = tick_span(std::path::Path::new("/r"), "step_dispatch", &ran, t0()).bounded();
    assert_eq!(span.attributes["loom.ratification.market.posted"], "1");
    assert_eq!(span.attributes["loom.ratification.ee.posted"], "0");
    assert_eq!(span.attributes["loom.ratification.settled"], "0");
}

/// #17493: an operator's request can select a PR the predicate passed over,
/// so a Clear PR's thread is read once per touch of its `updated_at` — the
/// thread alone, never its file list — and not at all between touches.
#[test]
fn a_passed_over_pr_is_read_for_a_request_once_per_touch() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();

    let first = bench.pass(&forge, &mut r, mins(0));
    assert_eq!(forge.take_reads(), (vec![1], vec![1]));
    assert_eq!((first.read, first.settled), (1, 0));

    // Untouched: answered from memory, nothing read.
    let pass = bench.pass(&forge, &mut r, mins(5));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!((pass.read, pass.settled), (0, 1));

    // Touched: the thread alone is read, and the PR is a read, not a
    // settled answer.
    forge.touch(1, &forge.touch_at(2));
    let pass = bench.pass(&forge, &mut r, mins(10));
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert_eq!((pass.read, pass.settled), (1, 0));

    // Then untouched again: nothing, until the next touch.
    let pass = bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!((pass.read, pass.settled), (0, 1));
    forge.touch(1, &forge.touch_at(4));
    bench.pass(&forge, &mut r, mins(20));
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert!(r.calls.is_empty(), "no request, so no session");
}

/// #17493: a request that lands on a PR the lane settled as Clear is seen on
/// the tick after the listing shows the touch; the lane runs the keys,
/// records the consumption first, and the spent request lifts nothing after.
#[test]
fn a_request_on_a_settled_pr_is_seen_on_the_next_tick_and_spent() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    let settled = bench.pass(&forge, &mut r, mins(0));
    assert_eq!((settled.read, settled.settled), (1, 0));
    assert!(r.calls.is_empty());
    forge.take_reads();

    // The operator's request lands; the listing's `updated_at` moves.
    let request = format!("<!-- loom:ratification-key-request head={HEAD} -->");
    forge
        .comments
        .borrow_mut()
        .insert(1, Ok(vec![Comment::by_operator(1, "alice", &request)]));
    forge.touch(1, &forge.touch_at(1));
    let pass = bench.pass(&forge, &mut r, mins(5));
    // Selection and the pre-dispatch check, plus a reservation election and
    // a marker check per key. The settled file list is reused.
    assert_eq!(forge.take_reads(), (vec![], vec![1; 6]));
    assert_eq!(r.calls, ["ratification-ee", "ratification-market"]);
    let rows = forge.comments.borrow();
    let comments = rows[&1].as_ref().unwrap();
    let reading = crate::role_runner::ratification_request::on_thread(comments, HEAD);
    assert_eq!(reading.consumed.len(), 2);
    assert!(reading.standing.is_empty() && reading.reserved.is_empty());
    assert!(comments[5].body.starts_with("<!-- RATIFY-KEY: ee"));
    assert!(comments[6].body.starts_with("<!-- RATIFY-KEY: market"));
    drop(rows);
    assert_eq!(pass.results.len(), 1);

    // Both keys are marked at the head: the PR is complete, and one touch
    // more reads the thread and finds the spent request lifts nothing.
    forge.touch(1, &forge.touch_at(2));
    let pass = bench.pass(&forge, &mut r, mins(10));
    assert!(pass.results.is_empty() && pass.held == 0);
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert_eq!(
        (pass.decisions[0].token(), pass.decisions[0].reason()),
        ("complete", Some("marked"))
    );

    // An unchanged code-only PR keeps the same outcome without another read.
    let pass = bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!(
        (pass.decisions[0].token(), pass.decisions[0].reason()),
        ("complete", Some("settled"))
    );

    // Completion expires even when the file verdict and thread timestamp
    // are unchanged. A lost marker is observed without re-reading the files.
    forge
        .comments
        .borrow_mut()
        .insert(1, Ok(vec![marker("ee", HEAD)]));
    let pass = bench.pass(&forge, &mut r, mins(10 + COMPLETE_MINUTES));
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert_eq!(pass.decisions[0].token(), "clear");
    let pass = bench.pass(&forge, &mut r, mins(15 + COMPLETE_MINUTES));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!(
        (pass.decisions[0].token(), pass.decisions[0].reason()),
        ("clear", Some("settled"))
    );
}

/// #17493: a PR the lane settled as Clear whose thread is touched but cannot
/// be read keeps nothing: the request check is made again next tick, and the
/// PR is not counted unreadable — the hold would not have held it.
#[test]
fn an_unread_touched_thread_is_tried_again_and_counts_nothing() {
    let forge = Forge::default();
    forge.open(1, HEAD, code(), vec![]);
    let bench = Bench::default();
    let mut r = Runner::reviewing();
    bench.pass(&forge, &mut r, mins(0));
    forge.take_reads();

    forge
        .comments
        .borrow_mut()
        .insert(1, Err("exit 1: HTTP 502".into()));
    forge.touch(1, &forge.touch_at(1));
    let pass = bench.pass(&forge, &mut r, mins(5));
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert_eq!((pass.unreadable, pass.read, pass.settled), (0, 1, 0));
    assert_eq!(TickOutcome::from_pass(&pass).reason, "nothing_to_do");

    // Nothing is remembered of the unread read: the next tick reads again.
    forge.comments.borrow_mut().insert(1, Ok(vec![]));
    let pass = bench.pass(&forge, &mut r, mins(10));
    assert_eq!(forge.take_reads(), (vec![], vec![1]));
    assert_eq!((pass.read, pass.settled), (1, 0));
    // And having read it, the untouched thread is left alone.
    let pass = bench.pass(&forge, &mut r, mins(15));
    assert_eq!(forge.take_reads(), (vec![], vec![]));
    assert_eq!((pass.read, pass.settled), (0, 1));
    assert!(r.calls.is_empty());
}
