//! Tests for the ratification lane's two-session dispatch (#13189).

use super::*;
use crate::role_runner::ratification_dispatch::{
    build_prompt, central_rubric_pin, check_rubric, declared_rubric, dispatch, lane_contract,
    role_name, strip_prompt_echo, target_rubric_path, tree_access_guidance, Dispatched,
    InstructionSource, KeyOutcome, RubricFound, PUBLIC_SOURCES_ONLY,
};
use crate::role_runner::ratification_lane::{Key, Pin};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

const EE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MKT_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// The PR head `PR_REF` names, passed to `dispatch` on its own (#17448).
const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
const PR_REF: &str = "owner/repo#7@cccccccccccccccccccccccccccccccccccccccc";
const EE_RUBRIC: &str = "abababababababababababababababababababab";
const MKT_RUBRIC: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
const RUBRIC_NOTE: &str = "Use the central rubric.";

fn pin(path: &str, commit: &str) -> Pin {
    Pin {
        repo: "keys/instructions".into(),
        path: path.into(),
        commit: commit.into(),
    }
}

/// How [`Src`] keys a blob answer: the `(repo, path, commit)` a lookup names.
fn blob_id(repo: &str, path: &str, commit: &str) -> String {
    format!("{repo}:{path}@{commit}")
}

/// A blob present at `(repo, path, commit)`, for [`Src::blobs`].
fn blob(
    repo: &str,
    path: &str,
    commit: &str,
    sha: &str,
) -> (String, Result<Option<String>, String>) {
    (blob_id(repo, path, commit), Ok(Some(sha.to_string())))
}

struct Src {
    files: HashMap<String, Result<String, String>>,
    private: Option<bool>,
    /// Calls to `repo_is_private` (visibility is market-only work, #14797).
    visibility_reads: Cell<u32>,
    /// Blob answers by [`blob_id`] (#17448); a lookup not in the map is the
    /// tree's own `404`: the path is not there.
    blobs: HashMap<String, Result<Option<String>, String>>,
    /// Every `(repo, path, commit)` `blob_sha` was asked for, in order.
    blob_reads: RefCell<Vec<(String, String, String)>>,
}

impl Src {
    fn ok(private: Option<bool>) -> Self {
        let mut files = HashMap::new();
        files.insert("ee.md".into(), Ok("EE-INSTRUCTIONS".into()));
        files.insert("market.md".into(), Ok("MARKET-INSTRUCTIONS".into()));
        // The central rubric beside each pin, so a source with no target
        // rubric is the normal path.
        let blobs = HashMap::from([
            blob("keys/instructions", "rubric.md", EE_SHA, EE_RUBRIC),
            blob("keys/instructions", "rubric.md", MKT_SHA, MKT_RUBRIC),
        ]);
        Src {
            files,
            private,
            visibility_reads: Cell::new(0),
            blobs,
            blob_reads: RefCell::default(),
        }
    }

    /// A blob answer for `(repo, path, commit)` under review.
    fn set_blob(
        &mut self,
        repo: &str,
        path: &str,
        commit: &str,
        answer: Result<Option<String>, String>,
    ) {
        self.blobs.insert(blob_id(repo, path, commit), answer);
    }

    /// The target rubric of `key` at [`HEAD`] in `owner/repo`.
    fn set_target(&mut self, key: Key, answer: Result<Option<String>, String>) {
        self.set_blob("owner/repo", &target_rubric_path(key), HEAD, answer);
    }
}

impl InstructionSource for Src {
    fn fetch(&self, pin: &Pin) -> Result<String, String> {
        self.files
            .get(&pin.path)
            .cloned()
            .unwrap_or_else(|| Err("missing".into()))
    }
    fn repo_is_private(&self, _repo: &str) -> Option<bool> {
        self.visibility_reads.set(self.visibility_reads.get() + 1);
        self.private
    }
    fn blob_sha(&self, repo: &str, commit: &str, path: &str) -> Result<Option<String>, String> {
        self.blob_reads
            .borrow_mut()
            .push((repo.to_string(), path.to_string(), commit.to_string()));
        self.blobs
            .get(&blob_id(repo, path, commit))
            .cloned()
            .unwrap_or(Ok(None))
    }
}

#[derive(Default)]
struct Recorder {
    calls: Vec<(String, String)>,
}

impl RoleInvocationRunner for Recorder {
    fn invoke(&mut self, role: &str, prompt: &str) -> RoleTickOutcome {
        self.calls.push((role.to_string(), prompt.to_string()));
        RoleTickOutcome::Success
    }
}

fn run(src: &Src, ee: &Pin, mkt: &Pin) -> (Dispatched, Recorder) {
    let mut r = Recorder::default();
    let d = dispatch(Some(ee), Some(mkt), "owner/repo", HEAD, PR_REF, src, &mut r);
    (d, r)
}

#[test]
fn one_pr_yields_two_sessions_with_disjoint_context() {
    let src = Src::ok(Some(true));
    let (d, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert_eq!(r.calls.len(), 2);
    assert_eq!(r.calls[0].0, role_name(Key::Ee));
    assert_eq!(r.calls[1].0, role_name(Key::Market));
    assert_ne!(r.calls[0].0, r.calls[1].0);
    // Only the PR reference is shared; neither prompt carries the other's text.
    assert!(r.calls[0].1.contains("EE-INSTRUCTIONS") && r.calls[0].1.contains(PR_REF));
    assert!(r.calls[1].1.contains("MARKET-INSTRUCTIONS") && r.calls[1].1.contains(PR_REF));
    assert!(!r.calls[0].1.contains("MARKET-INSTRUCTIONS"));
    assert!(!r.calls[1].1.contains("EE-INSTRUCTIONS"));
    assert_eq!(d.get(Key::Ee), Some(&KeyOutcome::Ran(RoleTickOutcome::Success)));
    assert_eq!(d.get(Key::Market), Some(&KeyOutcome::Ran(RoleTickOutcome::Success)));
}

#[test]
fn branch_or_short_ref_pin_fails_only_that_session_closed() {
    let src = Src::ok(Some(true));
    for bad in ["main", "abc1234", ""] {
        let (d, r) = run(&src, &pin("ee.md", bad), &pin("market.md", MKT_SHA));
        assert!(matches!(d.ee, Some(KeyOutcome::FailedClosed(_))), "{bad:?}");
        assert!(matches!(d.market, Some(KeyOutcome::Ran(_))));
        assert_eq!(r.calls.len(), 1);
        assert_eq!(r.calls[0].0, role_name(Key::Market));
    }
}

#[test]
fn failed_or_empty_fetch_fails_closed_without_launching() {
    let mut src = Src::ok(Some(true));
    src.files.insert("market.md".into(), Err("HTTP 404".into()));
    let (d, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert!(matches!(d.market, Some(KeyOutcome::FailedClosed(_))));
    assert!(matches!(d.ee, Some(KeyOutcome::Ran(_))));
    assert_eq!(r.calls.len(), 1);

    src.files.insert("ee.md".into(), Ok("  \n".into()));
    src.files.insert("market.md".into(), Err("boom".into()));
    let (d, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert!(matches!(d.ee, Some(KeyOutcome::FailedClosed(_))));
    assert!(matches!(d.market, Some(KeyOutcome::FailedClosed(_))));
    assert!(r.calls.is_empty());
}

#[test]
fn public_or_unknown_visibility_constrains_market_only() {
    for private in [Some(false), None] {
        let src = Src::ok(private);
        let (_, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
        assert!(r.calls[1].1.contains(PUBLIC_SOURCES_ONLY), "{private:?}");
        assert!(!r.calls[0].1.contains(PUBLIC_SOURCES_ONLY));
    }
    let src = Src::ok(Some(true));
    let (_, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert!(!r.calls[1].1.contains(PUBLIC_SOURCES_ONLY));
}

// ---- #14797: only the selected key pins are dispatched -----------------------

#[test]
fn a_complete_key_pin_is_not_attempted_at_all() {
    let src = Src::ok(Some(true));
    let mut r = Recorder::default();
    // Market already complete for this head: only EE is dispatched.
    let d = dispatch(Some(&pin("ee.md", EE_SHA)), None, "owner/repo", HEAD, PR_REF, &src, &mut r);
    assert_eq!(r.calls.len(), 1);
    assert_eq!(r.calls[0].0, role_name(Key::Ee));
    assert_eq!(d.get(Key::Ee), Some(&KeyOutcome::Ran(RoleTickOutcome::Success)));
    assert_eq!(d.market, None, "market was not attempted");
    assert!(d.market_output.is_none());
    // Visibility is market-only work: a market-less pass never reads it.
    assert_eq!(src.visibility_reads.get(), 0);

    // The other direction: only market dispatched.
    let mut r = Recorder::default();
    let d =
        dispatch(None, Some(&pin("market.md", MKT_SHA)), "owner/repo", HEAD, PR_REF, &src, &mut r);
    assert_eq!(r.calls.len(), 1);
    assert_eq!(r.calls[0].0, role_name(Key::Market));
    assert_eq!(d.ee, None);
    assert_eq!(src.visibility_reads.get(), 1, "a market session reads visibility once");

    // Nothing selected: no fetch, no session, no visibility read.
    let mut r = Recorder::default();
    let d = dispatch(None, None, "owner/repo", HEAD, PR_REF, &src, &mut r);
    assert!(r.calls.is_empty());
    assert_eq!((d.ee, d.market), (None, None));
    assert_eq!(src.visibility_reads.get(), 1);
}

#[test]
fn a_withheld_pin_failure_for_one_key_leaves_the_other_dispatched() {
    // A complete key plus a failed pin for the other: only the failed key is
    // recorded, as fail-closed, and nothing else runs.
    let mut src = Src::ok(Some(true));
    src.files.insert("ee.md".into(), Err("HTTP 404".into()));
    let mut r = Recorder::default();
    let d = dispatch(Some(&pin("ee.md", EE_SHA)), None, "owner/repo", HEAD, PR_REF, &src, &mut r);
    assert!(matches!(d.ee, Some(KeyOutcome::FailedClosed(_))));
    assert_eq!(d.market, None);
    assert!(r.calls.is_empty());
}

/// #15928: the lane's plain reads are `Hygiene` reads. With every reader at
/// its headroom reserve the router sheds them — no request — and each fails
/// closed: a shed pin resolution, instruction fetch or head content is an
/// `Err` carrying the shed marker, a shed visibility is `None` (the market
/// prompt then reads as public), and `dispatch` over a shed pin fails the key
/// closed as `AttemptFailure::Pin` without launching a session.
#[test]
fn a_shed_plain_read_fails_closed_and_a_shed_pin_launches_nothing() {
    use crate::forge_identity::{ExhaustCause, ReadClass, RouteDecision};
    use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
    use crate::gh_invocation::test_routing::{install, seen, TestRouting};
    use crate::role_runner::ratification_dispatch::{
        read_raw, AttemptFailure, GhInstructionSource,
    };
    let root = tempfile::tempdir().unwrap();
    let _routing = install(TestRouting {
        decision: RouteDecision::Exhausted {
            until: std::time::SystemTime::now() + std::time::Duration::from_secs(900),
            cause: ExhaustCause::Budget,
        },
        env: DeriveEnv::default(),
        checkout: CwdAnswer::Sole("owner/repo".into()),
    });
    let src = GhInstructionSource { root: root.path() };

    let err = src.fetch(&pin("ee.md", EE_SHA)).unwrap_err();
    assert!(err.contains("could not resolve keys/instructions@"), "{err}");
    assert!(err.contains("loom-shed"), "{err}");
    let err = read_raw(
        root.path(),
        crate::forge_identity::ReadClass::Hygiene,
        "repos/keys/instructions/contents/ee.md?ref=x",
    )
    .unwrap_err();
    assert!(err.contains("loom-shed"), "{err}");
    // #17448: a shed rubric-blob read is a failed lookup, never "not there".
    let err = src
        .blob_sha("owner/repo", HEAD, "ratification/ee-key/rubric.md")
        .unwrap_err();
    assert!(err.contains("loom-shed"), "{err}");
    assert_eq!(src.repo_is_private("owner/repo"), None, "a shed visibility is not a guess");
    let asked: Vec<_> = seen()
        .into_iter()
        .map(|s| (s.op, s.class, s.shed))
        .collect();
    assert_eq!(
        asked,
        [
            ("ratification.pin_commit", ReadClass::Hygiene, true),
            ("ratification.raw", ReadClass::Hygiene, true),
            ("ratification.raw", ReadClass::Hygiene, true),
            ("ratification.repo_private", ReadClass::Hygiene, true),
        ]
    );

    let mut r = Recorder::default();
    let d = dispatch(
        Some(&pin("ee.md", EE_SHA)),
        Some(&pin("market.md", MKT_SHA)),
        "owner/repo",
        HEAD,
        PR_REF,
        &src,
        &mut r,
    );
    assert!(matches!(d.ee, Some(KeyOutcome::FailedClosed(_))));
    assert!(matches!(d.market, Some(KeyOutcome::FailedClosed(_))));
    assert_eq!(d.failure(Key::Ee), Some(&AttemptFailure::Pin));
    assert_eq!(d.failure(Key::Market), Some(&AttemptFailure::Pin));
    assert!(r.calls.is_empty(), "no session is launched on a shed pin");
}

/// Issue #13749: the production runner rejects a role name that
/// `resolve_and_admit` does not know, which the `Recorder` stub never
/// exercised. This runner applies the real admission to each role name the
/// lane dispatches.
struct AdmittingRunner {
    root: std::path::PathBuf,
    admitted: Vec<String>,
    rejected: Vec<String>,
}

impl RoleInvocationRunner for AdmittingRunner {
    fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
        match crate::runtime_admission::resolve_and_admit(&self.root, role, None) {
            Ok(_) => {
                self.admitted.push(role.to_string());
                RoleTickOutcome::Success
            }
            Err(e) => {
                self.rejected.push(role.to_string());
                RoleTickOutcome::RuntimeRejected(e)
            }
        }
    }
}

#[test]
fn lane_sessions_pass_real_runtime_admission() {
    let _env = crate::runtime_selection_test_support::ClearedRuntimeSelectionEnv::new();
    let d = tempfile::tempdir().unwrap();
    for sub in ["defaults/roles", "defaults/runtimes", "defaults/scripts"] {
        std::fs::create_dir_all(d.path().join(sub)).unwrap();
    }
    std::fs::write(d.path().join("defaults/roles/judge.json"), "{}").unwrap();
    std::fs::write(
        d.path().join("defaults/runtimes/claude.json"),
        r#"{"runtime":"claude","capabilities":{"mcp":"yes"}}"#,
    )
    .unwrap();
    let adapter = d.path().join("defaults/scripts/spawn-claude.sh");
    std::fs::write(&adapter, "#!/bin/sh\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let src = Src::ok(Some(true));
    let mut r = AdmittingRunner {
        root: d.path().to_path_buf(),
        admitted: vec![],
        rejected: vec![],
    };
    let out = dispatch(
        Some(&pin("ee.md", EE_SHA)),
        Some(&pin("market.md", MKT_SHA)),
        "owner/repo",
        HEAD,
        PR_REF,
        &src,
        &mut r,
    );
    assert!(r.rejected.is_empty(), "rejected: {:?}", r.rejected);
    assert_eq!(r.admitted, vec![role_name(Key::Ee), role_name(Key::Market)]);
    assert_eq!(out.get(Key::Ee), Some(&KeyOutcome::Ran(RoleTickOutcome::Success)));
    assert_eq!(out.get(Key::Market), Some(&KeyOutcome::Ran(RoleTickOutcome::Success)));
}

// ---- #15315: Loom's output contract and the echoed prompt ---------------------

use super::ratification_markers::{EE_TEMPLATE, MARKET_TEMPLATE};
use crate::role_runner::ratification_lane::{parse_review, ReviewError};

const KEYS: [Key; 2] = [Key::Ee, Key::Market];

fn other(key: Key) -> Key {
    match key {
        Key::Ee => Key::Market,
        Key::Market => Key::Ee,
    }
}

#[test]
fn prompt_contract_is_last_and_names_exactly_the_allowed_tokens() {
    for key in KEYS {
        let contract = lane_contract(key);
        for token in key.allowed_tokens() {
            assert!(contract.contains(token), "{key:?} contract lacks {token}");
        }
        for token in other(key).allowed_tokens() {
            assert!(!contract.contains(token), "{key:?} contract names {token}");
        }
        for public in [false, true] {
            let prompt = build_prompt(key, "INSTR", PR_REF, public, RUBRIC_NOTE);
            assert!(prompt.trim_end().ends_with(contract.as_str()), "{key:?}/{public}");
            if public {
                let at = prompt.find(PUBLIC_SOURCES_ONLY).unwrap();
                assert!(at < prompt.find(&contract).unwrap(), "contract after public line");
            }
        }
    }
    // The real dispatch sends it last, after the public line on a public market repo.
    let src = Src::ok(Some(false));
    let (_, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert!(r.calls[0].1.trim_end().ends_with(&lane_contract(Key::Ee)));
    assert!(r.calls[1]
        .1
        .trim_end()
        .ends_with(&lane_contract(Key::Market)));
    assert!(r.calls[1].1.contains(PUBLIC_SOURCES_ONLY));
}

#[test]
fn lane_contract_never_carries_a_heading_or_a_verdict_line() {
    for key in KEYS {
        let contract = lane_contract(key);
        // Critique A4: the heading is a substring search target, so the
        // contract must not contain either key's heading literal at all.
        for k in KEYS {
            assert!(!contract.contains(k.review_heading()), "{key:?} has {k:?}'s heading");
        }
        assert!(!contract.contains(&other(key).review_heading()[3..]), "{key:?}");
        // Even placed inside a review block, it supplies no verdict line.
        let block = format!("{} fixture\n{contract}\n", key.review_heading());
        let e = parse_review(key, &block).unwrap_err().to_string();
        assert!(e.contains("no **Overall verdict:** line"), "{key:?}: {e}");
    }
}

/// #17857: the market contract offers `not-applicable` only together with its
/// conditions and the row list's format, and the ee contract does not offer
/// the word at all. Like the rest of the contract (critique A4), that part
/// supplies no row list of its own: no line of it is the label or a table
/// row, so beside a `not-applicable` verdict line it is still invalid.
#[test]
fn not_applicable_is_offered_to_the_market_key_with_its_conditions_only() {
    let market = lane_contract(Key::Market);
    assert!(market.contains(Key::NOT_APPLICABLE), "{market}");
    for needle in [
        "no row is yours to score",
        "only when every row the PR adds or changes is out of scope",
        "when a row is doubtful score that row as usual",
        "a line reading Out-of-scope rows",
        "directly under it a Markdown table",
        "Row and Why it is out of scope",
        "then a separator row",
        "the reason a buyer or device cannot observe it in the second",
        "never an angle-bracket placeholder",
        "is invalid, and Loom posts nothing for it",
    ] {
        assert!(market.contains(needle), "the contract lacks {needle:?}: {market}");
    }
    assert!(market.is_ascii(), "{market}");
    let ee = lane_contract(Key::Ee);
    assert!(!ee.contains(Key::NOT_APPLICABLE), "{ee}");
    assert!(!ee.contains("Out-of-scope rows"), "{ee}");
    for line in market.lines() {
        assert!(!line.trim_start().starts_with('|'), "{line}");
        let block = format!(
            "{} fixture\n{line}\n**Overall verdict:** not-applicable, why.\n",
            Key::Market.review_heading()
        );
        let e = parse_review(Key::Market, &block).unwrap_err().to_string();
        assert!(e.contains("Out-of-scope rows"), "{line}: {e}");
    }
}

/// #16371: a lane session starts in the workspace's primary checkout, so the
/// prompt must say how to read the PR's tree without moving it. Pinned: the
/// note names the isolated review worktree and the read-only shapes, forbids
/// the three branch-switching commands and the commit there, sits after the PR
/// line and before the output contract (which stays last), and, like the
/// contract (critique A4), carries no review heading, verdict label or verdict
/// token of either key.
#[test]
fn tree_access_guidance_names_the_isolated_read_and_forbids_the_switch() {
    let note = tree_access_guidance();
    for needle in [
        "primary checkout",
        "./.loom/scripts/pr-worktree.sh",
        "git fetch origin pull/<N>/head",
        "git show <sha>:<path>",
        "git diff origin/main...<sha>",
        "`git checkout <branch>`",
        "`git switch`",
        "`pr checkout`",
        "`git commit`",
    ] {
        assert!(note.contains(needle), "note lacks {needle}: {note}");
    }
    for key in KEYS {
        for k in KEYS {
            assert!(!note.contains(k.review_heading()), "{key:?} has {k:?}'s heading");
        }
        assert!(!note.contains(&other(key).review_heading()[3..]), "{key:?}");
        for token in key.allowed_tokens() {
            assert!(!note.contains(token), "{key:?} note names verdict word {token}");
        }
    }
    assert!(!note.contains("**Overall verdict:**"));
    assert!(note.is_ascii(), "the prompt text stays ASCII like the contract");
    for key in KEYS {
        for public in [false, true] {
            let prompt = build_prompt(key, "INSTR", PR_REF, public, RUBRIC_NOTE);
            let note_at = prompt.find(&note).unwrap();
            assert!(
                prompt.find(&format!("PR: {PR_REF}")).unwrap() < note_at,
                "{key:?}: note before PR line"
            );
            if public {
                assert!(
                    note_at < prompt.find(PUBLIC_SOURCES_ONLY).unwrap(),
                    "{key:?}: note after public line"
                );
            }
            let contract_at = prompt.find(&lane_contract(key)).unwrap();
            assert!(note_at < contract_at, "{key:?}: note after the contract");
            assert!(prompt.trim_end().ends_with(&lane_contract(key)), "{key:?}/{public}");
        }
    }
    // The real dispatch carries it, both keys, exactly once.
    let src = Src::ok(Some(false));
    let (_, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    for call in &r.calls {
        assert_eq!(call.1.matches(note.as_str()).count(), 1, "{}", call.0);
    }
}

#[test]
fn prompt_echo_never_parses_as_a_verdict() {
    for (key, template) in [(Key::Ee, EE_TEMPLATE), (Key::Market, MARKET_TEMPLATE)] {
        let before = format!("{}\n\nPR: {PR_REF}\n", template.trim_end());
        for public in [false, true] {
            let after = build_prompt(key, template, PR_REF, public, RUBRIC_NOTE);
            for prompt in [&before, &after] {
                assert!(
                    matches!(parse_review(key, prompt), Err(ReviewError::Placeholder(_))),
                    "{key:?}: {:?}",
                    parse_review(key, prompt)
                );
            }
        }
    }
}

#[test]
fn strip_prompt_echo_cuts_every_verbatim_echo_and_keeps_both_sides() {
    let prompt = build_prompt(Key::Ee, EE_TEMPLATE, PR_REF, false, RUBRIC_NOTE);
    let review = "## EE-key review: comparator\n**Overall verdict:** approve, fine.\n";
    for out in [
        format!("user\n{prompt}\n{review}"),
        format!("{review}user\n{prompt}"),
        format!("user\n{prompt}\n{review}user\n{prompt}"),
    ] {
        let cut = strip_prompt_echo(&out, &prompt);
        assert!(!cut.contains("<approve|request-changes>"), "{cut}");
        assert!(cut.contains(review.trim_end()), "{cut}");
        assert_eq!(parse_review(Key::Ee, &cut).unwrap().token, "approve");
    }
    // No echo: unchanged.
    assert_eq!(strip_prompt_echo(review, &prompt), review);
    assert_eq!(strip_prompt_echo(review, "  \n"), review);
}

#[test]
fn roll_interrupted_key_is_flagged_rolled() {
    use crate::observability::lifecycle::{RoleFailure, ROLL_INTERRUPTED};

    struct RolledEe {
        last_ee: bool,
    }
    impl RoleInvocationRunner for RolledEe {
        fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
            self.last_ee = role == role_name(Key::Ee);
            if self.last_ee {
                RoleTickOutcome::Failure("stopped by the version roll".into())
            } else {
                RoleTickOutcome::Failure("exit 1".into())
            }
        }
        fn unlaunched_failure(&self) -> Option<RoleFailure> {
            self.last_ee
                .then(|| RoleFailure::new(ROLL_INTERRUPTED, None, "fixture roll"))
        }
    }

    let src = Src::ok(Some(true));
    let mut r = RolledEe { last_ee: false };
    let d = dispatch(
        Some(&pin("ee.md", EE_SHA)),
        Some(&pin("market.md", MKT_SHA)),
        "owner/repo",
        HEAD,
        PR_REF,
        &src,
        &mut r,
    );
    assert!(d.rolled(Key::Ee));
    assert!(!d.rolled(Key::Market));
    // Telemetry classification is unchanged: both still ran and failed.
    assert!(matches!(d.ee, Some(KeyOutcome::Ran(RoleTickOutcome::Failure(_)))));
    assert_eq!(
        d.failure(Key::Market),
        Some(&crate::role_runner::ratification_dispatch::AttemptFailure::Launched(None))
    );
}

// ---- #15893: the plain reads carry their HTTP evidence -----------------------

/// The status block a core read answers with under `--include`, as `printf`
/// prints it: a `200` with the free rate-limit headers.
const INCLUDED_200: &str = r"HTTP/2.0 200 OK\r\nX-Ratelimit-Resource: core\r\nX-Ratelimit-Limit: 15000\r\nX-Ratelimit-Remaining: 4446\r\nX-Ratelimit-Used: 10554\r\nX-Ratelimit-Reset: 1899999999\r\n\r\n";
const RESET: i64 = 1_899_999_999;

/// A `gh` that answers like the real one for the lane's plain reads: the
/// status block only when `--include` was asked for, then the body each read
/// expects. Returns the program and the log every argv it saw was appended to.
fn write_plain_gh(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    std::fs::write(dir.join("instructions.md"), "Review the key.").unwrap();
    let log = dir.join("gh.log");
    let script = format!(
        r#"printf '%s\n' "$*" >> '{log}'
case "$*" in *--include*) printf '{block}' ;; esac
case "$*" in
  *'Accept: application/vnd.github.raw'*) cat '{instructions}' ;;
  *'/commits/'*) printf '%s\n' '{sha}' ;;
  *'--jq .private') printf 'false\n' ;;
  *) echo "unexpected: $*" 1>&2; exit 64 ;;
esac"#,
        log = log.display(),
        block = INCLUDED_200,
        instructions = dir.join("instructions.md").display(),
        sha = EE_SHA,
    );
    (crate::gh_invocation::test_support::stub(dir, "gh-plain", &script), log)
}

/// Run `body` against `program` under a healthy reader, with this thread's
/// sink at a fresh dir: the raw sink lines it booked.
fn sink_lines_under(
    program: std::path::PathBuf,
    reader: &std::path::Path,
    body: impl FnOnce(),
) -> Vec<serde_json::Value> {
    use crate::forge_identity::{Placement, RouteDecision};
    use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
    use crate::gh_invocation::test_routing::{install_with_program, TestRouting};
    let _routing = install_with_program(
        TestRouting {
            decision: RouteDecision::Reader {
                dir: reader.to_path_buf(),
                app_id: "fixture-reader".into(),
                placement: Placement::Home,
            },
            env: DeriveEnv::default(),
            checkout: CwdAnswer::Unresolved,
        },
        program,
    );
    let sink = tempfile::tempdir().unwrap();
    crate::forge_call_stats::set_test_sink_dir(Some(sink.path().to_path_buf()));
    body();
    crate::forge_call_stats::set_test_sink_dir(None);
    let mut lines = Vec::new();
    for entry in std::fs::read_dir(sink.path()).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("calls-") {
            let text = std::fs::read_to_string(entry.path()).unwrap();
            lines.extend(text.lines().map(|l| serde_json::from_str(l).unwrap()));
        }
    }
    lines
}

/// The lane's plain reads under the stub `gh`: the rows they booked, and
/// every argv `gh` saw.
fn plain_reads(body: impl FnOnce(&std::path::Path)) -> (Vec<serde_json::Value>, String) {
    let dir = tempfile::tempdir().unwrap();
    let (program, log) = write_plain_gh(dir.path());
    let reader = dir.path().join("reader");
    std::fs::create_dir(&reader).unwrap();
    let lines = sink_lines_under(program, &reader, || body(dir.path()));
    (lines, std::fs::read_to_string(&log).unwrap_or_default())
}

/// The one row booked under `caller`.
fn booked<'a>(lines: &'a [serde_json::Value], caller: &str) -> &'a serde_json::Value {
    lines
        .iter()
        .find(|l| l["c"] == caller)
        .unwrap_or_else(|| panic!("no {caller} row in {lines:?}"))
}

/// The row is `ok` under `operation` with the response's rate-limit headers:
/// its status was read, so `github-spend` books it charged, never `unmeasured`.
fn assert_measured(row: &serde_json::Value, operation: &str) {
    assert_eq!((row["o"].as_str(), row["op"].as_str()), (Some("ok"), Some(operation)), "{row}");
    assert_eq!(
        (row["rem"].as_u64(), row["usd"].as_u64(), row["rst"].as_i64()),
        (Some(4446), Some(10554), Some(RESET)),
        "no rate-limit headers on the row: {row}"
    );
}

/// #15893: the head-content read goes out as `gh api --include`, so the
/// facade books it with its status and rate-limit headers — never the bare
/// `ok` that `github-spend` reports as `unmeasured` — and the caller still
/// gets the body alone.
#[cfg(unix)]
#[test]
fn the_head_content_read_is_booked_with_its_http_evidence() {
    use crate::role_runner::ratification_dispatch::read_raw;
    let endpoint = "repos/keys/instructions/contents/ee.md?ref=x";
    let (lines, argv) = plain_reads(|root| {
        assert_eq!(
            read_raw(root, crate::forge_identity::ReadClass::Hygiene, endpoint).unwrap(),
            "Review the key."
        );
    });
    assert_measured(booked(&lines, "ratification.raw"), "git.read-objects");
    assert_eq!(
        argv,
        format!("api --include -H Accept: application/vnd.github.raw {endpoint}\n")
    );
}

/// #15893: a pin's commit resolution is sent with `--include` and booked with
/// its HTTP evidence; the pin still resolves to itself and reads its file.
#[cfg(unix)]
#[test]
fn a_pins_commit_resolution_is_booked_with_its_http_evidence() {
    use crate::role_runner::ratification_dispatch::GhInstructionSource;
    let (lines, argv) = plain_reads(|root| {
        let src = GhInstructionSource { root };
        assert_eq!(src.fetch(&pin("ee.md", EE_SHA)).unwrap(), "Review the key.");
    });
    assert_measured(booked(&lines, "ratification.pin_commit"), "git.read-objects");
    assert_measured(booked(&lines, "ratification.raw"), "git.read-objects");
    assert_eq!(
        argv,
        format!(
            "api --include repos/keys/instructions/commits/{EE_SHA} --jq .sha\n\
             api --include -H Accept: application/vnd.github.raw \
             repos/keys/instructions/contents/ee.md?ref={EE_SHA}\n"
        )
    );
}

/// #15893: the visibility read is sent with `--include` and booked with its
/// HTTP evidence; a public repo still reads `Some(false)`.
#[cfg(unix)]
#[test]
fn the_visibility_read_is_booked_with_its_http_evidence() {
    use crate::role_runner::ratification_dispatch::GhInstructionSource;
    let (lines, argv) = plain_reads(|root| {
        let src = GhInstructionSource { root };
        assert_eq!(src.repo_is_private("owner/repo"), Some(false));
    });
    assert_measured(booked(&lines, "ratification.repo_private"), "repo.view");
    assert_eq!(argv, "api --include repos/owner/repo --jq .private\n");
}

/// A zero exit is a body only when its output opens with a `2xx` status
/// block: without one there is nothing to split, and a non-2xx block is not a
/// read that succeeded. Both fail closed rather than hand a caller raw output.
#[cfg(unix)]
#[test]
fn a_zero_exit_without_a_2xx_status_block_fails_closed() {
    use crate::role_runner::ratification_dispatch::read_raw;
    let endpoint = "repos/keys/instructions/contents/ee.md?ref=x";
    for (name, script) in [
        ("gh-bare", "printf 'Review the key.'"),
        ("gh-304", r"printf 'HTTP/2.0 304 Not Modified\r\n\r\n'"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let program = crate::gh_invocation::test_support::stub(dir.path(), name, script);
        let reader = dir.path().join("reader");
        std::fs::create_dir(&reader).unwrap();
        sink_lines_under(program, &reader, || {
            let err = read_raw(dir.path(), crate::forge_identity::ReadClass::Hygiene, endpoint)
                .unwrap_err();
            assert!(err.contains("2xx HTTP status block"), "{name}: {err}");
        });
    }
}

/// A 2xx answer whose headers never reach the blank-line separator is a
/// truncated response, not an empty file; a complete empty-body answer is
/// still `Ok("")`.
#[cfg(unix)]
#[test]
fn a_truncated_response_is_an_error_but_an_empty_file_is_not() {
    use crate::role_runner::ratification_dispatch::read_raw;
    let endpoint = "repos/keys/instructions/contents/ee.md?ref=x";
    for (name, script, want_ok) in [
        (
            "gh-empty",
            r"printf 'HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 1\r\n\r\n'",
            true,
        ),
        ("gh-trunc", r"printf 'HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 1\r\n'", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let program = crate::gh_invocation::test_support::stub(dir.path(), name, script);
        let reader = dir.path().join("reader");
        std::fs::create_dir(&reader).unwrap();
        sink_lines_under(program, &reader, || {
            let got = read_raw(dir.path(), crate::forge_identity::ReadClass::Hygiene, endpoint);
            if want_ok {
                assert_eq!(got.as_deref(), Ok(""), "{name}");
            } else {
                assert!(got.is_err(), "{name}: expected Err, got {got:?}");
            }
        });
    }
}

// ---- #17448: a stale target-repo rubric is named, never graded by -----------

/// `key`'s fixture for the rubric comparison: its pin, the central rubric
/// beside it and the instruction text its session is given.
fn rubric_fixture(key: Key) -> (Pin, &'static str, &'static str) {
    match key {
        Key::Ee => (pin("ee.md", EE_SHA), EE_RUBRIC, "EE-INSTRUCTIONS"),
        Key::Market => (pin("market.md", MKT_SHA), MKT_RUBRIC, "MARKET-INSTRUCTIONS"),
    }
}

/// Dispatch only `key` against `src` and return the one prompt it got.
fn one_prompt(key: Key, src: &Src) -> String {
    let mut r = Recorder::default();
    let (pin, _, _) = rubric_fixture(key);
    dispatch(
        (key == Key::Ee).then_some(&pin),
        (key == Key::Market).then_some(&pin),
        "owner/repo",
        HEAD,
        PR_REF,
        src,
        &mut r,
    );
    assert_eq!(r.calls.len(), 1, "{key:?}: {:?}", r.calls);
    assert_eq!(r.calls[0].0, role_name(key));
    r.calls[0].1.clone()
}

/// The check `dispatch` ran for `key` against `src`.
fn rubric_check(key: Key, src: &Src) -> crate::role_runner::ratification_dispatch::RubricCheck {
    let (pin, _, text) = rubric_fixture(key);
    check_rubric(key, text, &pin, "owner/repo", HEAD, src)
}

/// The note carries no review heading, verdict label or verdict word of
/// either key (the critique-A4 rule the contract and the guidance keep) and
/// stays ASCII like them.
fn assert_prompt_safe(note: &str) {
    for key in KEYS {
        for k in KEYS {
            assert!(!note.contains(k.review_heading()), "{key:?} has {k:?}'s heading: {note}");
        }
        assert!(!note.contains(&other(key).review_heading()[3..]), "{key:?}: {note}");
        for token in key.allowed_tokens() {
            assert!(!note.contains(token), "{key:?} note names verdict word {token}: {note}");
        }
    }
    assert!(!note.contains("**Overall verdict:**"), "{note}");
    assert!(note.is_ascii(), "{note}");
}

/// A target repo's retired reviewer tree carries an older rubric. For each
/// key the session's prompt names the target path and its blob and the
/// pinned central source and blob, after the checkout guidance and before
/// the output contract (which stays last); the guidance is still there
/// exactly once; and the note, like the guidance, supplies no review block.
#[test]
fn a_stale_target_rubric_is_named_in_the_prompt() {
    const STALE: &str = "dddddddddddddddddddddddddddddddddddddddd";
    for key in KEYS {
        let (pin, central_blob, text) = rubric_fixture(key);
        let mut src = Src::ok(Some(true));
        src.set_target(key, Ok(Some(STALE.into())));
        let check = rubric_check(key, &src);
        assert_eq!(
            check.found,
            RubricFound::Mismatch {
                target_blob: STALE.into(),
                central_blob: central_blob.into(),
            },
            "{key:?}"
        );
        assert_eq!(
            check.target,
            Pin {
                repo: "owner/repo".into(),
                path: target_rubric_path(key),
                commit: HEAD.into(),
            }
        );
        let note = check.note();
        for needle in [
            "Stale rubric in the PR's tree",
            &format!("`{}` at `{HEAD}`", target_rubric_path(key)),
            &format!("blob `{STALE}`"),
            &format!("`keys/instructions:rubric.md` at commit `{}`", pin.commit),
            &format!("blob `{central_blob}`"),
            "Grade against the pinned central rubric only",
            "Do not read, cite or apply any rubric file in the PR's tree or in this checkout.",
        ] {
            assert!(note.contains(needle), "{key:?}: note lacks {needle}: {note}");
        }
        assert_prompt_safe(&note);
        // The log's line names both sides too.
        let warning = check.warning().unwrap();
        assert!(
            warning.contains(&format!(
                "owner/repo:{}@{HEAD} is blob {STALE}",
                target_rubric_path(key)
            )) && warning.contains(&format!(
                "keys/instructions:rubric.md@{} (blob {central_blob})",
                pin.commit
            )),
            "{warning}"
        );

        let prompt = one_prompt(key, &src);
        assert_eq!(prompt, build_prompt(key, text, PR_REF, false, &note), "{key:?}");
        let guidance_at = prompt.find(&tree_access_guidance()).unwrap();
        let note_at = prompt.find(&note).unwrap();
        let contract_at = prompt.find(&lane_contract(key)).unwrap();
        assert!(guidance_at < note_at && note_at < contract_at, "{key:?}: note misplaced");
        assert!(prompt.trim_end().ends_with(&lane_contract(key)), "{key:?}: contract not last");
        assert_eq!(prompt.matches(tree_access_guidance().as_str()).count(), 1, "{key:?}");
    }
}

/// On a public repo the note also sits before the public-sources line, which
/// still precedes the contract.
#[test]
fn a_stale_rubric_note_sits_before_the_public_line() {
    let mut src = Src::ok(Some(false));
    src.set_target(Key::Market, Ok(Some("dddddddddddddddddddddddddddddddddddddddd".into())));
    let note = rubric_check(Key::Market, &src).note();
    let prompt = one_prompt(Key::Market, &src);
    let note_at = prompt.find(&note).unwrap();
    assert!(note_at < prompt.find(PUBLIC_SOURCES_ONLY).unwrap(), "{prompt}");
    assert!(
        prompt.find(PUBLIC_SOURCES_ONLY).unwrap()
            < prompt.find(&lane_contract(Key::Market)).unwrap()
    );
    assert!(prompt.trim_end().ends_with(&lane_contract(Key::Market)));
}

/// A target rubric that is the pinned central one, blob for blob, is the
/// normal path: the prompt names the central pin without warning.
#[test]
fn a_matching_target_rubric_follows_the_normal_path() {
    for key in KEYS {
        let (pin, central_blob, _) = rubric_fixture(key);
        let mut src = Src::ok(Some(true));
        src.set_target(key, Ok(Some(central_blob.into())));
        let check = rubric_check(key, &src);
        assert_eq!(check.found, RubricFound::Match, "{key:?}");
        assert_eq!(check.warning(), None, "{key:?}");
        let prompt = one_prompt(key, &src);
        assert!(
            prompt.contains(&format!("`keys/instructions:rubric.md` at commit `{}`", pin.commit)),
            "{prompt}"
        );
        assert!(
            !prompt.contains("Stale rubric") && !prompt.contains("Rubric not verified"),
            "{prompt}"
        );
    }
}

/// #17499: each dispatched key's rubric result leaves `dispatch` beside its
/// outcome, for that key's `ratification_lane.key` span — the class, and on
/// a mismatch both blobs — with a wire token per class; a key whose pinned
/// instructions failed closed before the check, or that was not selected,
/// carries none, so no class is invented for it.
#[test]
fn each_dispatched_key_keeps_its_rubric_result_and_an_unchecked_one_none() {
    const STALE: &str = "dddddddddddddddddddddddddddddddddddddddd";
    assert_eq!(
        [
            RubricFound::Absent.wire(),
            RubricFound::Match.wire(),
            RubricFound::Mismatch {
                target_blob: String::new(),
                central_blob: String::new(),
            }
            .wire(),
            RubricFound::Failed(String::new()).wire(),
        ],
        ["absent", "match", "mismatch", "failed"]
    );

    let mut src = Src::ok(Some(true));
    src.set_target(Key::Ee, Ok(Some(STALE.into())));
    src.set_target(Key::Market, Err("fixture shed reason".into()));
    let (d, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert_eq!(r.calls.len(), 2, "a failed check withholds nothing");
    assert_eq!(
        d.rubric(Key::Ee),
        Some(&RubricFound::Mismatch {
            target_blob: STALE.into(),
            central_blob: EE_RUBRIC.into(),
        })
    );
    assert!(matches!(d.rubric(Key::Market), Some(RubricFound::Failed(_))));

    let mut src = Src::ok(Some(true));
    src.set_target(Key::Ee, Ok(Some(EE_RUBRIC.into())));
    let (d, _) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert_eq!(d.rubric(Key::Ee), Some(&RubricFound::Match));
    assert_eq!(d.rubric(Key::Market), Some(&RubricFound::Absent));

    let mut src = Src::ok(Some(true));
    src.files.insert("market.md".into(), Err("HTTP 404".into()));
    let (d, r) = run(&src, &pin("ee.md", EE_SHA), &pin("market.md", MKT_SHA));
    assert_eq!(r.calls.len(), 1);
    assert_eq!(d.rubric(Key::Ee), Some(&RubricFound::Absent));
    assert_eq!(d.rubric(Key::Market), None, "the check never ran for market");

    let src = Src::ok(Some(true));
    let mut r = Recorder::default();
    let d =
        dispatch(None, Some(&pin("market.md", MKT_SHA)), "owner/repo", HEAD, PR_REF, &src, &mut r);
    assert_eq!(r.calls.len(), 1);
    assert_eq!(d.rubric(Key::Ee), None, "not selected, not checked");
    assert_eq!(d.rubric(Key::Market), Some(&RubricFound::Absent));
}

/// No `ratification/<key>-key/` tree in the PR's head: nothing to compare,
/// the normal path — and the head was still looked at, for the rubric path
/// at the exact head under review.
#[test]
fn an_absent_tree_follows_the_normal_path() {
    for key in KEYS {
        let (pin, _, _) = rubric_fixture(key);
        let mut src = Src::ok(Some(true));
        // A cleanup PR removed the rubric at HEAD. The relative link in
        // the central instructions still needs an explicit source because
        // the primary checkout can have the retired tree.
        src.files
            .insert(pin.path.clone(), Ok("See [the rubric](rubric.md).".into()));
        let check = check_rubric(
            key,
            src.files[&pin.path].as_ref().unwrap(),
            &pin,
            "owner/repo",
            HEAD,
            &src,
        );
        assert_eq!(check.found, RubricFound::Absent, "{key:?}");
        assert_eq!(check.warning(), None, "{key:?}");
        let prompt = one_prompt(key, &src);
        assert!(
            prompt.contains(&format!("`keys/instructions:rubric.md` at commit `{}`", pin.commit)),
            "{prompt}"
        );
        assert!(prompt.contains("Grade against the pinned central rubric only"), "{prompt}");
        assert!(prompt.trim_end().ends_with(&lane_contract(key)), "{prompt}");
        assert!(
            src.blob_reads.borrow().contains(&(
                "owner/repo".into(),
                target_rubric_path(key),
                HEAD.into()
            )),
            "{key:?}: {:?}",
            src.blob_reads.borrow()
        );
    }
}

/// A pointer-only tree — `ratification/<key>-key/` is there, holding a
/// pointer to the central tree and no rubric — is the normal path too: only
/// the rubric path is read, and the pointer is not mistaken for a rubric.
#[test]
fn a_pointer_only_tree_follows_the_normal_path() {
    for key in KEYS {
        let (pin, _, _) = rubric_fixture(key);
        let mut src = Src::ok(Some(true));
        let pointer = format!("ratification/{}-key/README.md", key.wire());
        src.set_blob(
            "owner/repo",
            &pointer,
            HEAD,
            Ok(Some("9999999999999999999999999999999999999999".into())),
        );
        let check = rubric_check(key, &src);
        assert_eq!(check.found, RubricFound::Absent, "{key:?}");
        assert_eq!(check.warning(), None, "{key:?}");
        let prompt = one_prompt(key, &src);
        assert!(
            prompt.contains(&format!("`keys/instructions:rubric.md` at commit `{}`", pin.commit)),
            "{prompt}"
        );
        let reads = src.blob_reads.borrow();
        assert!(reads.iter().all(|(_, path, _)| path != &pointer), "{reads:?}");
        assert!(
            reads
                .iter()
                .any(|(_, path, commit)| path == &target_rubric_path(key) && commit == HEAD),
            "{reads:?}"
        );
    }
}

/// A lookup that fails is not absence: a shed or a refused read of the
/// target rubric leaves the check `Failed` with the reason, and the session
/// is told its tree's rubric was not verified — never silently run as if
/// the tree were clean. The session still runs.
#[test]
fn a_failed_target_lookup_is_not_read_as_absence() {
    for key in KEYS {
        let (pin, _, _) = rubric_fixture(key);
        for reason in [
            "loom-shed: reader budget low",
            "HTTP 403 reading owner/repo",
        ] {
            let mut src = Src::ok(Some(true));
            src.set_target(key, Err(reason.into()));
            let check = rubric_check(key, &src);
            assert_eq!(check.found, RubricFound::Failed(reason.into()), "{key:?}");
            assert_ne!(check.found, RubricFound::Absent, "{key:?}");
            let note = check.note();
            for needle in [
                "Rubric not verified",
                reason,
                &format!("at `{}` at `{HEAD}`", target_rubric_path(key)),
                &format!("`keys/instructions:rubric.md` at commit `{}`", pin.commit),
            ] {
                assert!(note.contains(needle), "{key:?}: note lacks {needle}: {note}");
            }
            assert_prompt_safe(&note);
            assert!(check.warning().unwrap().contains(reason), "{key:?}");
            let prompt = one_prompt(key, &src);
            assert!(prompt.contains(&note), "{key:?}");
            assert!(prompt.trim_end().ends_with(&lane_contract(key)), "{key:?}");
        }
    }
}

/// Without a central rubric there is nothing to compare against: a failed
/// or missing central read is `Failed` with the reason, and the target tree
/// is not read at all.
#[test]
fn a_failed_central_read_skips_the_target_read() {
    for (key, path, commit) in [
        (Key::Ee, "ee.md", EE_SHA),
        (Key::Market, "market.md", MKT_SHA),
    ] {
        let pin = pin(path, commit);
        let mut src = Src::ok(Some(true));
        src.set_target(key, Ok(Some("dddddddddddddddddddddddddddddddddddddddd".into())));
        let text = src.files[&pin.path].clone().unwrap();

        src.set_blob(
            "keys/instructions",
            "rubric.md",
            commit,
            Err("loom-shed: reader budget low".into()),
        );
        let check = check_rubric(key, &text, &pin, "owner/repo", HEAD, &src);
        assert_eq!(
            check.found,
            RubricFound::Failed("loom-shed: reader budget low".into()),
            "{key:?}"
        );
        assert_eq!(check.central.path, "rubric.md", "{key:?}");
        assert_eq!(
            *src.blob_reads.borrow(),
            [("keys/instructions".into(), "rubric.md".into(), commit.into())]
        );

        src.set_blob("keys/instructions", "rubric.md", commit, Ok(None));
        let check = check_rubric(key, &text, &pin, "owner/repo", HEAD, &src);
        assert_eq!(
            check.found,
            RubricFound::Failed(format!(
                "keys/instructions:rubric.md@{commit} is not in the pin's tree"
            )),
            "{key:?}"
        );
        assert!(check.note().contains("Rubric not verified"), "{key:?}");
    }
}

/// The central rubric is the file the pinned instructions declare: the
/// first Markdown link in them whose file name is `rubric.md`, pointing into
/// their own tree, read relative to the instruction file's directory. The
/// two shapes the pinned EE and market skill files use are covered, as is
/// what is not a declaration (another tree, an anchor, another file, a bare
/// mention, nothing).
#[test]
fn the_central_rubric_is_what_the_instructions_declare() {
    for text in [
        "## Verdict rubric\n\nSee [`rubric.md`](rubric.md) - the three-way verdict definitions, worked\nexamples.\n",
        "and sourcing rules) and [`rubric.md`](rubric.md) (the three-way verdict\nrow-by-row rubric).\n",
        "[the rubric](./sub/rubric.md \"three-way verdicts\")\n",
        "[earlier](design.md) then [`rubric.md`](rubric.md)\n",
    ] {
        assert!(declared_rubric(text).is_some(), "{text:?}");
    }
    assert_eq!(
        declared_rubric("[r](one/rubric.md) [r](two/rubric.md)").as_deref(),
        Some("one/rubric.md")
    );
    for text in [
        "[rubric](https://cdn.example/rubric.md)",
        "[rubric](//cdn.example/rubric.md)",
        "[rubric](/rubric.md)",
        "[rubric](#rubric.md)",
        "[design](design.md)",
        "see `rubric.md`'s \"EE-key / market-key jurisdiction boundary\"",
        "(`product/ratification/market-key/rubric.md`)",
        "no reference at all",
    ] {
        assert_eq!(declared_rubric(text), None, "{text:?}");
    }

    let at = |path: &str| Pin {
        repo: "o/keys".into(),
        path: path.into(),
        commit: EE_SHA.into(),
    };
    let central = central_rubric_pin(
        "See [`rubric.md`](rubric.md) - the three-way verdict definitions.",
        &at("ratification/ee-key/SKILL.md"),
    );
    assert_eq!(
        central,
        Pin {
            repo: "o/keys".into(),
            path: "ratification/ee-key/rubric.md".into(),
            commit: EE_SHA.into(),
        }
    );
    for (link, path, want) in [
        ("[r](rubric.md)", "i.md", "rubric.md"),
        ("[r](<shared/rubric.md>)", "keys/SKILL.md", "keys/shared/rubric.md"),
        ("[r](shared/rubric.md#criteria)", "keys/SKILL.md", "keys/shared/rubric.md"),
        (
            "`[old](retired/rubric.md)`\n\nUse [the rubric][r].\n\n[r]: shared/rubric.md",
            "keys/SKILL.md",
            "keys/shared/rubric.md",
        ),
        (
            "[r](./rubric.md)",
            "ratification/market-key/SKILL.md",
            "ratification/market-key/rubric.md",
        ),
        ("[r](sub/rubric.md)", "a/b/SKILL.md", "a/b/sub/rubric.md"),
        ("[r](../shared/rubric.md)", "a/b/SKILL.md", "a/shared/rubric.md"),
        // A `..` past the root is dropped; the link never leaves the tree.
        ("[r](../../../../rubric.md)", "a/b/SKILL.md", "rubric.md"),
    ] {
        assert_eq!(central_rubric_pin(link, &at(path)).path, want, "{link} in {path}");
    }
}

/// The real pins on 2026-12-15: the EE skill at `bb5dded4` in 2am and the
/// market skill at `fe3d1971` in product each link a sibling `rubric.md`,
/// so each central rubric is `ratification/<key>-key/rubric.md` at the pin's
/// commit — the same path the target tree is read at.
#[test]
fn the_pinned_skill_files_declare_their_sibling_rubric() {
    let ee = Pin {
        repo: "2AMLogic/2am".into(),
        path: "ratification/ee-key/SKILL.md".into(),
        commit: "bb5dded40df546c5f41ca2b7e0285cf3d4428d8d".into(),
    };
    let ee_text = "## Verdict rubric\n\nSee [`rubric.md`](rubric.md) - the three-way verdict definitions, worked\nexamples, and the EE-key/market-key jurisdiction boundary.\n";
    assert_eq!(central_rubric_pin(ee_text, &ee).path, target_rubric_path(Key::Ee));
    let market = Pin {
        repo: "2AMLogic/product".into(),
        path: "ratification/market-key/SKILL.md".into(),
        commit: "fe3d197126ec4f5c521e53cc9447559dcfb38505".into(),
    };
    let market_text = "See [`comp-table-format.md`](comp-table-format.md) (the exact table schema\nand sourcing rules) and [`rubric.md`](rubric.md) (the three-way verdict\nrules).\n";
    assert_eq!(central_rubric_pin(market_text, &market).path, target_rubric_path(Key::Market));
}

/// The issue does not say where the central rubric is declared, and a pin
/// may not declare one at all. Then the `rubric.md` beside the instructions,
/// at the pin's commit, is the central rubric — the layout the target path
/// `ratification/<key>-key/rubric.md` mirrors — so the session is still
/// pointed at the pin, and never at the target tree.
#[test]
fn an_undeclared_rubric_is_the_one_beside_the_instructions() {
    let text = "Grade each row. No link to anything.";
    for (path, want) in [
        ("i.md", "rubric.md"),
        ("ratification/ee-key/SKILL.md", "ratification/ee-key/rubric.md"),
        ("a/b/c.md", "a/b/rubric.md"),
    ] {
        assert_eq!(declared_rubric(text), None);
        let pin = pin(path, EE_SHA);
        assert_eq!(central_rubric_pin(text, &pin).path, want, "{path}");
    }
    // Through dispatch: an undeclared pin whose sibling rubric matches the
    // target's is the normal path; a differing one is named.
    let mut src = Src::ok(Some(true));
    let pin = pin("ratification/ee-key/SKILL.md", EE_SHA);
    src.files.insert(pin.path.clone(), Ok(text.into()));
    src.set_blob(
        "keys/instructions",
        "ratification/ee-key/rubric.md",
        EE_SHA,
        Ok(Some(EE_RUBRIC.into())),
    );
    src.set_target(Key::Ee, Ok(Some(EE_RUBRIC.into())));
    assert_eq!(
        check_rubric(Key::Ee, text, &pin, "owner/repo", HEAD, &src).found,
        RubricFound::Match
    );
    src.set_target(Key::Ee, Ok(Some("dddddddddddddddddddddddddddddddddddddddd".into())));
    let check = check_rubric(Key::Ee, text, &pin, "owner/repo", HEAD, &src);
    let note = check.note();
    assert!(
        note.contains("`keys/instructions:ratification/ee-key/rubric.md` at commit"),
        "{note}"
    );
    assert!(
        note.contains(&format!("`{}` at `{HEAD}`", target_rubric_path(Key::Ee))),
        "{note}"
    );
}

/// A `gh` that answers the lane's rubric-blob read like the real one: a
/// `200` with the blob SHA (upper-cased, as a git client may print it), a
/// `404` (status block on stdout, the error on stderr, exit 1) for a path
/// the tree does not carry, a `502` with no status block, and a `200` whose
/// body is not a blob SHA.
#[cfg(unix)]
fn write_blob_gh(dir: &std::path::Path) -> std::path::PathBuf {
    let script = format!(
        r#"case "$*" in
  *'repos/keys/instructions/commits/{pin}'*)
    printf '{block}%s\n' '{pin}'; exit 0 ;;
  *'Accept: application/vnd.github.raw repos/keys/instructions/contents/ee.md?ref={pin}'*)
    printf '{block}%s\n' 'See [rubric](rubric.md).'; exit 0 ;;
  *'repos/keys/instructions/contents/rubric.md?ref={pin}'*)
    printf '{block}%s\n' '{sha}'; exit 0 ;;
  *'repos/owner/repo/contents/ratification/ee-key/rubric.md?ref={head}'*)
    printf 'HTTP/2.0 404 Not Found\r\n\r\n{{"message":"No commit found for the ref {head}"}}'
    echo 'gh: No commit found for the ref {head} (HTTP 404)' 1>&2; exit 1 ;;
  *'repos/owner/repo/git/trees/{head}')
    printf 'HTTP/2.0 404 Not Found\r\n\r\n{{"message":"Not Found"}}'
    echo 'gh: Not Found (HTTP 404)' 1>&2; exit 1 ;;
  *'/contents/ratification/ee-key/rubric.md?ref='*)
    printf '{block}%s\n' '{sha}' ; exit 0 ;;
  *'/contents/ratification/ee-key/absent.md?ref='*)
    printf 'HTTP/2.0 404 Not Found\r\n\r\n{{"message":"Not Found"}}'
    echo 'gh: Not Found (HTTP 404)' 1>&2; exit 1 ;;
  *'repos/keys/instructions/git/trees/{pin}')
    printf '{block}%s' '{{"truncated":false,"tree":[{{"type":"tree","path":"ratification","sha":"{ratification}"}}]}}'; exit 0 ;;
  *'repos/keys/instructions/git/trees/{ratification}')
    printf '{block}%s' '{{"truncated":false,"tree":[{{"type":"tree","path":"ee-key","sha":"{key}"}}]}}'; exit 0 ;;
  *'repos/keys/instructions/git/trees/{key}')
    printf '{block}%s' '{{"truncated":false,"tree":[{{"type":"blob","path":"rubric.md","sha":"{sha}"}}]}}'; exit 0 ;;
  *'repos/keys/instructions/git/trees/{truncated}')
    printf '{block}%s' '{{"truncated":true,"tree":[]}}'; exit 0 ;;
  *'/contents/ratification/ee-key/down.md?ref='*)
    echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1 ;;
  *'/contents/ratification/ee-key/odd.md?ref='*)
    printf '{block}null' ; exit 0 ;;
  *) echo "unexpected: $*" 1>&2; exit 64 ;;
esac"#,
        block = INCLUDED_200,
        pin = EE_SHA,
        head = HEAD,
        ratification = "1111111111111111111111111111111111111111",
        key = "2222222222222222222222222222222222222222",
        truncated = MKT_SHA,
        sha = EE_RUBRIC.to_uppercase(),
    );
    crate::gh_invocation::test_support::stub(dir, "gh-blob", &script)
}

/// #17448: the real source reads a blob SHA through the same reader path as
/// every lane read, booked like the head-content read, and keeps a `404`
/// (the path is not in the tree) apart from a read that failed.
#[cfg(unix)]
#[test]
fn the_real_source_reads_a_blob_sha_and_tells_a_missing_path_from_a_failed_read() {
    use crate::forge_call_stats::UNKNOWN_OPERATION;
    use crate::role_runner::ratification_dispatch::GhInstructionSource;
    let dir = tempfile::tempdir().unwrap();
    let program = write_blob_gh(dir.path());
    let reader = dir.path().join("reader");
    std::fs::create_dir(&reader).unwrap();
    let lines = sink_lines_under(program, &reader, || {
        let src = GhInstructionSource { root: dir.path() };
        assert_eq!(
            src.blob_sha("keys/instructions", EE_SHA, "ratification/ee-key/rubric.md")
                .unwrap(),
            Some(EE_RUBRIC.into()),
            "a blob SHA is read at the commit named, lower-cased for comparison"
        );
        assert_eq!(
            src.blob_sha("keys/instructions", EE_SHA, "ratification/ee-key/absent.md")
                .unwrap(),
            None,
            "the exact tree is readable and has no entry at the requested path"
        );
        let err = src
            .blob_sha("keys/instructions", MKT_SHA, "ratification/ee-key/absent.md")
            .unwrap_err();
        assert!(err.contains("was truncated"), "{err}");
        let err = src
            .blob_sha("keys/instructions", EE_SHA, "ratification/ee-key/down.md")
            .unwrap_err();
        assert!(err.contains("502"), "{err}");
        let err = src
            .blob_sha("keys/instructions", EE_SHA, "ratification/ee-key/odd.md")
            .unwrap_err();
        assert!(err.contains("not a blob SHA"), "{err}");
    });
    let raw: Vec<_> = lines
        .iter()
        .filter(|l| l["c"] == "ratification.raw")
        .collect();
    assert_eq!(raw.len(), 9, "only the 404s read Git trees: {lines:?}");
    assert_measured(raw[0], "git.read-objects");
    for row in &lines {
        assert_ne!(row["op"], UNKNOWN_OPERATION, "{row}");
    }
}

#[cfg(unix)]
#[test]
fn a_missing_ref_reaches_the_unverified_rubric_warning() {
    use crate::role_runner::ratification_dispatch::GhInstructionSource;

    let dir = tempfile::tempdir().unwrap();
    let program = write_blob_gh(dir.path());
    let reader = dir.path().join("reader");
    std::fs::create_dir(&reader).unwrap();
    // Exercise both HTTP responses after the router has established that
    // this reader covers these endpoint families in the target repo.
    let now = std::time::SystemTime::now();
    for family in ["contents", "git"] {
        crate::forge_identity::served::note_reader_served(
            "fixture-reader",
            "owner/repo",
            family,
            now,
        );
    }
    sink_lines_under(program, &reader, || {
        let src = GhInstructionSource { root: dir.path() };
        let mut runner = Recorder::default();
        dispatch(Some(&pin("ee.md", EE_SHA)), None, "owner/repo", HEAD, PR_REF, &src, &mut runner);
        assert_eq!(runner.calls.len(), 1, "the diagnostic leaves the session running");
        let prompt = &runner.calls[0].1;
        assert!(prompt.contains("Rubric not verified"), "{prompt}");
        assert!(prompt.contains("HTTP 404"), "{prompt}");
        assert!(prompt.contains(HEAD), "{prompt}");
    });
}
