//! The ratification reviewer lane's dispatch layer (#13189, step 2 of 3 of
//! #13186).
//!
//! Launches the independent key reviews (EE and market) for one candidate
//! PR. Verdict posting is step 3; candidate selection is
//! [`super::ratification_lane`]. The forge is injected ([`InstructionSource`])
//! so every rule is unit-testable offline.
//!
//! # Partial-key dispatch (#14797)
//!
//! [`dispatch`] takes the pins of **only the keys still missing** a marker
//! for the captured head; a `None` pin is not attempted at all: no
//! instruction read, no visibility read, no session, no post. The
//! EE-then-Market order of a first pass is kept.
//!
//! # Independence
//!
//! Each session's prompt is built only from (a) that key's pinned instructions,
//! (b) the PR reference, (c) Loom's own note on where the session runs and how
//! to read the PR's tree without moving the workspace's primary checkout
//! ([`tree_access_guidance`], #16371), (d) Loom's note naming the pinned
//! central rubric and any mismatch or lookup failure
//! ([`RubricCheck::note`], #17448), (e) for a public target repo's market
//! session, the public-sources line, and (f) last, Loom's own output contract
//! for that key
//! ([`lane_contract`], #15315), generated from the parser's vocabulary. Nothing
//! else crosses: no shared file, env var or prior-output argument, and a
//! session never sees the other's outcome. All selected sessions run before
//! any marker is posted (step 3 is a separate pass), so a newly posted result
//! is never context for the other key.
//!
//! # Each session's telemetry (#15911)
//!
//! A key session is a role-runner invocation: it opens its own
//! `loom.role_attempt` root and a `loom.runtime.run` span. The lane is no
//! tick, so nothing closed it, and every session reached the store with no
//! usage record of either kind. `close_session` closes each one right after
//! its invocation, before the next key reuses the runner: the
//! `role_tick.outcome` record and the usage or `usage_missing` span on the
//! session's own trace.
//!
//! # Stale target rubric (#17448)
//!
//! The pinned instructions say "see `rubric.md`", a path relative to
//! themselves — but the session runs in the *target* repo's checkout, where
//! `ratification/<key>-key/rubric.md` is a retired reviewer tree's older
//! rubric. A reviewer that followed the reference where it stands would grade
//! by the stale one. So before a key's session is launched,
//! [`check_rubric`] compares the Git blob at that target path in the exact
//! head under review with the blob of the pinned central rubric: the file the
//! instructions declare ([`declared_rubric`]), or when they declare none, the
//! `rubric.md` beside them, both at the instruction pin's commit
//! ([`central_rubric_pin`]). Every prompt names the central source at its
//! pinned commit as the sole grading input. A differing blob or failed
//! lookup adds a warning to the log and details to the prompt. A matching
//! rubric or a verified missing path needs no warning. The session runs in
//! each case while cleanup (2AMLogic/2am#9747) is pending. The class the
//! check found travels on [`Dispatched`] to that key's `ratification_lane.key`
//! span (#17499), so the store can say which it was without a host read.
//!
//! # Echoed prompt
//!
//! A runtime that writes the prompt it was given to its log (Codex prints its
//! `user` block on stderr, which the role log captures) would otherwise put
//! the template's own heading and `<…>` verdict line into the captured output.
//! Every verbatim occurrence of the prompt is cut out of the output before it
//! is parsed ([`strip_prompt_echo`]); text before or after it is kept, so an
//! echo landing on either side of the review never hides it.
//!
//! # Fail closed
//!
//! A pin whose `commit` is not a full 40-hex SHA, any fetch failure (error,
//! empty body, commit that does not resolve to the pinned SHA) yields
//! [`KeyOutcome::FailedClosed`] for that key only; the session is never
//! launched with partial or default instructions. An unreadable repo
//! visibility is treated as public, and is only read at all when a market
//! session runs (it decides nothing else).
//!
//! # Read class (#15928)
//!
//! Every forge read here — `ratification.raw`, `ratification.pin_commit` and
//! `ratification.repo_private`, all through [`read_gh`] — is a
//! [`ReadClass::Hygiene`] read. The lane is a background reviewer, so the
//! router sheds its reads at the headroom reserve
//! (`forge.readPool.routing.shedPct`) before the last of a reader's budget is
//! spent, and that budget stays for the `Gate` reads a verdict or a merge
//! rests on. A shed is a failure like any other unread read: a shed pin or
//! instruction fetch is [`AttemptFailure::Pin`] (no session launched, not
//! counted against the attempt cap), a shed head content leaves its file
//! unread, a shed visibility is `None`, treated as public, and a shed rubric
//! blob read is a [`RubricFound::Failed`] check (noted, never withheld).

use super::ratification_lane::{Key, Pin};
use super::{RoleInvocationRunner, RoleTickOutcome};
use crate::forge_identity::ReadClass;
use pulldown_cmark::{Event, Parser, Tag};
use std::path::Path;

/// Appended to the market prompt when the target repo is public.
pub const PUBLIC_SOURCES_ONLY: &str = "This repository is public. Use public sources only: do not \
use, cite or disclose any non-public information.";

/// The forge, injected.
pub trait InstructionSource {
    /// The file at `pin.path` in `pin.repo` at exactly `pin.commit`.
    fn fetch(&self, pin: &Pin) -> Result<String, String>;
    /// Whether `repo` is private; `None` when it could not be read.
    fn repo_is_private(&self, repo: &str) -> Option<bool>;
    /// The Git blob SHA of `path` in `repo`'s tree at exactly `commit`
    /// (#17448): `Ok(Some(sha))` when the tree carries it, `Ok(None)` when
    /// it does not, and `Err` when the lookup itself failed — a shed or
    /// refused read, an answer that is not a blob SHA — which says nothing
    /// either way about the tree. The default is that failure: a source
    /// which cannot look blobs up has not answered.
    fn blob_sha(&self, _repo: &str, _commit: &str, _path: &str) -> Result<Option<String>, String> {
        Err("this instruction source does not look up blobs".to_string())
    }
}

/// The result for one key.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyOutcome {
    /// Invocation result; a successful one can supply a verdict.
    Ran(RoleTickOutcome),
    /// The session was not launched; the reason is recorded.
    FailedClosed(String),
}

/// How a key's attempt failed, as the lane's attempt accounting reads it
/// (#15315). Captured per key before the next key reuses the runner, beside
/// the evidence [`KeyOutcome`] is classified from; telemetry classification
/// is unchanged by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptFailure {
    /// The pinned instructions could not be read: no session was launched.
    Pin,
    /// The runner, or the launcher child, refused the session before its CLI
    /// ran ([`KeyOutcome::FailedClosed`] after an invocation).
    PreLaunch,
    /// A planned version roll stopped the launched session
    /// ([`crate::observability::lifecycle::ROLL_INTERRUPTED`]).
    Rolled,
    /// The role timeout fired while the host was saturated
    /// ([`RoleTickOutcome::LoadSkipped`]): the host's load, not the PR.
    HostLoad,
    /// The session ran and did not succeed; its `loom.failure_class` when the
    /// runner recorded one.
    Launched(Option<String>),
}

/// Per-key results for one PR. `None` means the key was **not attempted**
/// this pass: its pin was already complete (a trusted current-head marker
/// exists, #14797), so no instruction was read, no session launched and
/// nothing will be posted or withheld for it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Dispatched {
    pub ee: Option<KeyOutcome>,
    pub market: Option<KeyOutcome>,
    /// The EE session's output, when it ran and the runner exposes it
    /// (#13502), with any verbatim echo of its prompt cut out (#15315).
    pub ee_output: Option<String>,
    pub market_output: Option<String>,
    /// Why the EE attempt failed, when it did (#15315).
    pub ee_failure: Option<AttemptFailure>,
    pub market_failure: Option<AttemptFailure>,
    /// What each key's rubric check found (#17448), for a key whose pinned
    /// instructions were read and whose rubric was compared (#17499): the
    /// class the key's `ratification_lane.key` span carries. `None` for a
    /// key not attempted, or one whose instruction fetch failed closed
    /// before the check ran — no class is invented for it.
    pub ee_rubric: Option<RubricFound>,
    pub market_rubric: Option<RubricFound>,
    /// Where each key's session can be found on this host (#18088), for a key
    /// whose session was invoked.
    pub ee_session: Option<SessionRef>,
    pub market_session: Option<SessionRef>,
}

/// The identifiers that locate one session's retained output (#18088), and
/// how long it ran (#18106). All are the daemon's own; none carries anything
/// the session wrote.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionRef {
    /// The session's `loom.role_attempt` `loom.sweep_id`.
    pub execution: Option<String>,
    /// The timestamp in the header that opens the session's section of
    /// `.loom/logs/role-ratification-<key>.log`.
    pub log_anchor: Option<String>,
    /// The invocation's wall time in milliseconds, when the session ran.
    pub wall_ms: Option<u64>,
}

impl Dispatched {
    #[must_use]
    pub fn get(&self, key: Key) -> Option<&KeyOutcome> {
        match key {
            Key::Ee => self.ee.as_ref(),
            Key::Market => self.market.as_ref(),
        }
    }

    /// What `key`'s rubric check found, when it ran.
    #[must_use]
    pub fn rubric(&self, key: Key) -> Option<&RubricFound> {
        match key {
            Key::Ee => self.ee_rubric.as_ref(),
            Key::Market => self.market_rubric.as_ref(),
        }
    }

    /// Where `key`'s session can be found, when one was invoked.
    #[must_use]
    pub fn session(&self, key: Key) -> Option<&SessionRef> {
        match key {
            Key::Ee => self.ee_session.as_ref(),
            Key::Market => self.market_session.as_ref(),
        }
    }

    /// Why `key`'s attempt failed, when it was attempted and failed.
    #[must_use]
    pub fn failure(&self, key: Key) -> Option<&AttemptFailure> {
        match key {
            Key::Ee => self.ee_failure.as_ref(),
            Key::Market => self.market_failure.as_ref(),
        }
    }

    /// Whether a version roll stopped `key`'s launched session (#15315):
    /// still counted as `invocation_failed`, never as a review attempt.
    #[must_use]
    pub fn rolled(&self, key: Key) -> bool {
        self.failure(key) == Some(&AttemptFailure::Rolled)
    }
}

impl Dispatched {
    /// The session output captured for `key`, if any.
    #[must_use]
    pub fn output(&self, key: Key) -> Option<&str> {
        match key {
            Key::Ee => self.ee_output.as_deref(),
            Key::Market => self.market_output.as_deref(),
        }
    }
}

/// The role name a key's session is invoked as.
#[must_use]
pub fn role_name(key: Key) -> &'static str {
    match key {
        Key::Ee => "ratification-ee",
        Key::Market => "ratification-market",
    }
}

fn is_full_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn fetch_pinned(src: &dyn InstructionSource, pin: &Pin) -> Result<String, String> {
    if !is_full_sha(&pin.commit) {
        return Err(format!("pin commit {:?} is not a full 40-hex SHA", pin.commit));
    }
    let body = src.fetch(pin)?;
    if body.trim().is_empty() {
        return Err("instruction file is empty".to_string());
    }
    Ok(body)
}

/// What comparing the PR tree's rubric with the pinned central one found
/// for one key (#17448).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RubricFound {
    /// The PR's head carries no rubric at [`target_rubric_path`]: no tree
    /// there, or a pointer-only one. Nothing to compare.
    Absent,
    /// The PR's tree carries the pinned central rubric, blob for blob.
    Match,
    /// The PR's tree carries a stale rubric: `target_blob` at the head is
    /// not the central `central_blob`.
    Mismatch {
        target_blob: String,
        central_blob: String,
    },
    /// The comparison could not be made — a read failed, or the pinned
    /// central rubric is not in the pin's tree — and `reason` says which.
    /// Never read as absence.
    Failed(String),
}

impl RubricFound {
    /// The class as the `ratification_lane.key` span's
    /// `loom.ratification.rubric` carries it (#17499). The `Failed` reason
    /// stays off the span.
    #[must_use]
    pub fn wire(&self) -> &'static str {
        match self {
            RubricFound::Absent => "absent",
            RubricFound::Match => "match",
            RubricFound::Mismatch { .. } => "mismatch",
            RubricFound::Failed(_) => "failed",
        }
    }
}

/// The rubric comparison for one key (#17448): what [`check_rubric`] found,
/// and the two places it looked, so its warning and its prompt note name
/// both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RubricCheck {
    /// What was found.
    pub found: RubricFound,
    /// The rubric path in the repo under review, at the exact head under
    /// review.
    pub target: Pin,
    /// The pinned central rubric it was compared with.
    pub central: Pin,
}

impl RubricCheck {
    /// The daemon warning for a stale target rubric or an unverified
    /// comparison, naming both sources.
    #[must_use]
    pub fn warning(&self) -> Option<String> {
        match &self.found {
            RubricFound::Absent | RubricFound::Match => None,
            RubricFound::Mismatch {
                target_blob,
                central_blob,
            } => Some(format!(
                "stale target rubric: {} is blob {target_blob}, not the pinned central rubric {} \
                 (blob {central_blob}); the pinned central rubric is the only grading input",
                site(&self.target),
                site(&self.central)
            )),
            RubricFound::Failed(reason) => Some(format!(
                "rubric not checked: {reason} (target {}, pinned central rubric {}); the pinned \
                 central rubric is the only grading input",
                site(&self.target),
                site(&self.central)
            )),
        }
    }

    /// The pinned central rubric and the rule for using it in every session.
    /// A comparison that found a mismatch or failed adds diagnostic detail.
    #[must_use]
    pub fn note(&self) -> String {
        let detail = match &self.found {
            RubricFound::Absent | RubricFound::Match => String::new(),
            RubricFound::Mismatch {
                target_blob,
                central_blob,
            } => format!(
                " Stale rubric in the PR's tree: `{}` at `{}` has blob `{target_blob}`. \
                 The central rubric has blob `{central_blob}`.",
                self.target.path, self.target.commit
            ),
            RubricFound::Failed(reason) => format!(
                " Rubric not verified. Loom could not confirm what the PR's tree carries \
                 at `{}` at `{}`: {reason}.",
                self.target.path, self.target.commit
            ),
        };
        format!(
            "Rubric source from Loom. The pinned central rubric is `{}:{}` at commit `{}`. \
             Grade against the pinned central rubric only, read from that source at that commit. \
             Do not read, cite or apply any rubric file in the PR's tree or in this checkout.{detail}",
            self.central.repo, self.central.path, self.central.commit
        )
    }
}

/// `owner/repo:path@commit`, as a warning and a note name a source.
fn site(pin: &Pin) -> String {
    format!("{}:{}@{}", pin.repo, pin.path, pin.commit)
}

/// Where a target repo's retired reviewer tree keeps `key`'s rubric
/// (#17448), the path compared with the pinned central rubric.
#[must_use]
pub fn target_rubric_path(key: Key) -> String {
    format!("ratification/{}-key/rubric.md", key.wire())
}

/// The rubric file `instructions` declare (#17448), as a path relative to
/// the instruction file's own directory. Use the first relative Markdown
/// link whose file name is `rubric.md`.
#[must_use]
pub fn declared_rubric(instructions: &str) -> Option<String> {
    Parser::new(instructions).find_map(|event| {
        let Event::Start(Tag::Link { dest_url, .. }) = event else {
            return None;
        };
        let path = dest_url.split(['?', '#']).next()?;
        let first_segment = path.split('/').next()?;
        (!first_segment.is_empty()
            && !first_segment.contains(':')
            && path.rsplit('/').next() == Some("rubric.md"))
        .then(|| path.to_string())
    })
}

/// `target`, a path relative to `dir`, joined with its `.` and `..`
/// components resolved; a `..` past the root is dropped, never escapes it.
fn join_relative(dir: &str, target: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in dir.split('/').chain(target.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The pinned central rubric of the instructions at `pin` (#17448): the
/// file they declare ([`declared_rubric`]) beside them — or, when they
/// declare none, the `rubric.md` beside them, the layout the target path
/// mirrors — in the pin's repo at the pin's commit. The lane logs and notes
/// that source either way, so an undeclared rubric is still read from the
/// pin, never from the target tree.
#[must_use]
pub fn central_rubric_pin(instructions: &str, pin: &Pin) -> Pin {
    let dir = pin.path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let declared = declared_rubric(instructions).unwrap_or_else(|| "rubric.md".to_string());
    Pin {
        repo: pin.repo.clone(),
        path: join_relative(dir, &declared),
        commit: pin.commit.clone(),
    }
}

/// Compare the rubric at [`target_rubric_path`] in `target_repo` at the
/// exact `head_sha` under review with the pinned central rubric of the
/// instructions at `pin` (#17448), before anything is graded. The central
/// blob is read first: without it there is nothing to compare against, so
/// the target tree is not read at all and the check is
/// [`RubricFound::Failed`].
pub fn check_rubric(
    key: Key,
    instructions: &str,
    pin: &Pin,
    target_repo: &str,
    head_sha: &str,
    src: &dyn InstructionSource,
) -> RubricCheck {
    let central = central_rubric_pin(instructions, pin);
    let target = Pin {
        repo: target_repo.to_string(),
        path: target_rubric_path(key),
        commit: head_sha.to_string(),
    };
    let found = match src.blob_sha(&central.repo, &central.commit, &central.path) {
        Ok(Some(central_blob)) => match src.blob_sha(&target.repo, &target.commit, &target.path) {
            Ok(None) => RubricFound::Absent,
            Ok(Some(target_blob)) if target_blob == central_blob => RubricFound::Match,
            Ok(Some(target_blob)) => RubricFound::Mismatch {
                target_blob,
                central_blob,
            },
            Err(reason) => RubricFound::Failed(reason),
        },
        Ok(None) => RubricFound::Failed(format!("{} is not in the pin's tree", site(&central))),
        Err(reason) => RubricFound::Failed(reason),
    };
    RubricCheck {
        found,
        target,
        central,
    }
}

/// One key session's prompt: the pinned instructions, the PR reference, Loom's
/// checkout guidance ([`tree_access_guidance`]), the pinned central rubric
/// ([`RubricCheck::note`]), the public-sources line when `public_only`, and
/// **last** Loom's output contract for `key` ([`lane_contract`]).
#[must_use]
pub fn build_prompt(
    key: Key,
    instructions: &str,
    pr_ref: &str,
    public_only: bool,
    rubric_note: &str,
) -> String {
    let mut p = format!("{}\n\nPR: {pr_ref}\n", instructions.trim_end());
    p.push('\n');
    p.push_str(&tree_access_guidance());
    p.push('\n');
    p.push_str(rubric_note);
    p.push('\n');
    if public_only {
        p.push('\n');
        p.push_str(PUBLIC_SOURCES_ONLY);
        p.push('\n');
    }
    p.push('\n');
    p.push_str(&lane_contract(key));
    p.push('\n');
    p
}

/// Loom's note on the checkout a lane session runs in (#16371). The role
/// runner starts the session in the workspace's PRIMARY checkout with
/// `LOOM_WORKSPACE`, `LOOM_ROLE` and `LOOM_RUNTIME` exported — and nothing
/// that tells the primary-checkout mutation guard (`guard-destructive-generic.sh`,
/// `guards.primaryCheckoutMutation`) the session is an agent step, until that
/// guard learned to read `LOOM_WORKSPACE`. A reviewer that reached for the PR
/// the obvious way (`git fetch origin pull/N/head:prN && git checkout prN`)
/// was allowed to, and the checkout stayed parked on the PR branch: three
/// checkouts on two fleet hosts for 17–22 h, each holding that repo's sync.
///
/// So the prompt says where the session runs, how to read the tree without
/// moving it, and which commands never run there. The instruction file is
/// pinned and may predate this; where it describes a checkout of its own, this
/// note wins like the output contract does.
///
/// Deliberately carries no review heading, no verdict label and no verdict
/// token of either key — the same critique-A4 rule [`lane_contract`] keeps —
/// and says nothing about the verdict at all.
#[must_use]
pub fn tree_access_guidance() -> String {
    "Where you run (from Loom; where the instruction file differs, this wins). \
     This session starts in the workspace's primary checkout. Never move it: no \
     `git checkout <branch>`, `git switch` or the `gh` CLI's `pr checkout` there, and no \
     `git commit` there; Loom's guard denies those in an agent session, and a \
     primary checkout left on a PR branch holds the whole workspace's sync. To \
     read the PR's tree, run `./.loom/scripts/pr-worktree.sh <PR number>` for an \
     isolated review worktree, or read in place: `git fetch origin pull/<N>/head`, \
     then `git show <sha>:<path>` and `git diff origin/main...<sha>` at the head \
     the PR line names. Read-only git (`git log`, `git show`, `git diff`) is fine \
     where you are. Leave the primary checkout on its default branch."
        .to_string()
}

/// Loom's output contract for `key`'s lane session (#15315). The pinned
/// instructions tell the reviewer to post with `scripts/ratify-key.sh` and
/// show a template whose `<…>` parts are easy to copy; inside the lane Loom
/// posts the final message, and only a filled review with a bare token parses.
///
/// Generated from [`Key::allowed_tokens`], so the vocabulary cannot drift from
/// the parser. It names the heading in prose and **never** contains
/// [`Key::review_heading`] or a verdict-label line (critique A4): an echoed
/// prompt must not be able to supply a review block or a verdict of its own.
/// Nor does the market contract carry the row list's label on a line of its
/// own or any table row: placed inside a review block, it supplies no
/// `not-applicable` list either ([`NOT_APPLICABLE_CONTRACT`]).
#[must_use]
pub fn lane_contract(key: Key) -> String {
    let name = match key {
        Key::Ee => "EE-key",
        Key::Market => "Market-key",
    };
    let tokens = key.allowed_tokens().join(", ");
    let mut contract = format!(
        "Lane output contract (from Loom; where it differs from the instruction file, it \
wins). You are running inside Loom's ratification lane. Do not post a comment and do not \
run scripts/ratify-key.sh: Loom posts your final message. Your final message must be the \
completed review, beginning with the {name} review heading the instructions give, followed \
by the real block name. The angle-bracket parts of the template are placeholders to \
replace, never to copy. On the bold Overall verdict line write exactly one of these words, \
bare: {tokens}. No angle brackets, no `|` list, no bold or backticks around the word, no \
full stop after it; follow it with a comma and one sentence. If you cannot reach a verdict, \
leave that line out and say why."
    );
    if key == Key::Market {
        contract.push(' ');
        contract.push_str(NOT_APPLICABLE_CONTRACT);
    }
    contract
}

/// Loom's conditions on the market key's `not-applicable` (#17857), the last
/// words of that key's contract and of no other key's: when the word may be
/// used, and the row list the lane checks for it
/// ([`super::ratification_lane::parse_review`]). The pinned instructions
/// predate the word; where they differ, the contract wins, so a reviewer is
/// offered the word only together with its conditions.
const NOT_APPLICABLE_CONTRACT: &str = "The word not-applicable is for a PR that changes nothing a \
    buyer or a connected device could observe, so that no row is yours to score: use it only when \
    every row the PR adds or changes is out of scope, and when a row is doubtful score that row as \
    usual with one of the other words instead. A not-applicable review must also list those rows in \
    its own body: a line reading Out-of-scope rows (a heading or a bold label, with or without a \
    colon), and directly under it a Markdown table whose header row has two cells, Row and Why it \
    is out of scope, then a separator row, then one row for every row the PR adds or changes, with \
    the row in the first cell and the reason a buyer or device cannot observe it in the second. \
    Every cell filled; never an angle-bracket placeholder. A not-applicable review with no such \
    table, with no row under its separator, or with a row whose reason cell is empty is invalid, \
    and Loom posts nothing for it.";

/// `output` with every verbatim occurrence of `prompt` (trailing whitespace
/// ignored) cut out, each replaced by a line break (#15315). Text on either
/// side is kept, so a review written before or after an echoed prompt still
/// parses, and the template inside the echo never does. An output that does
/// not contain the prompt is returned unchanged.
#[must_use]
pub fn strip_prompt_echo(output: &str, prompt: &str) -> String {
    let needle = prompt.trim_end();
    if needle.is_empty() || !output.contains(needle) {
        return output.to_string();
    }
    output.replace(needle, "\n")
}

/// Launch the selected key sessions for one candidate PR (#14797): a `None`
/// pin is a key already complete for the captured head and is not attempted
/// — no instruction read, no visibility read, no session. When both pins are
/// present the first-pass order is kept (EE, then market).
///
/// `target_repo` is the repo the PR lives in (its visibility, not the
/// instruction repo's, decides the market constraint) and `head_sha` the
/// exact head under review, the commit its rubric is read at (#17448);
/// `pr_ref` is the only text the two prompts share. Before a session is
/// launched, its key's rubric is compared ([`check_rubric`]). The prompt
/// names the central pin and describes any mismatch or lookup failure,
/// which is also logged. All selected sessions run before the
/// caller posts any marker, so one key's result is never context for the
/// other.
/// Each session's telemetry is closed as it ends (`close_session`, #15911),
/// before the next key reuses the runner.
pub fn dispatch(
    ee: Option<&Pin>,
    market: Option<&Pin>,
    target_repo: &str,
    head_sha: &str,
    pr_ref: &str,
    src: &dyn InstructionSource,
    runner: &mut dyn RoleInvocationRunner,
) -> Dispatched {
    let target = ReviewTarget {
        repo: target_repo,
        head: head_sha,
        pr_ref,
        src,
    };
    let mut result = Dispatched::default();
    for (key, pin) in [(Key::Ee, ee), (Key::Market, market)] {
        if let Some(pin) = pin {
            let Ok(()) = target
                .run_key(key, pin, runner, &mut result, || Ok::<_, std::convert::Infallible>(()));
        }
    }
    result
}

/// Inputs shared by the independent key sessions. Admission runs after all
/// instruction, rubric and visibility reads, immediately before invocation.
pub(super) struct ReviewTarget<'a> {
    pub repo: &'a str,
    pub head: &'a str,
    pub pr_ref: &'a str,
    pub src: &'a dyn InstructionSource,
}

impl ReviewTarget<'_> {
    pub fn run_key<E>(
        &self,
        key: Key,
        pin: &Pin,
        runner: &mut dyn RoleInvocationRunner,
        result: &mut Dispatched,
        admit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        let mut session = None;
        let (outcome, output, failure, rubric_found) = match fetch_pinned(self.src, pin) {
            Err(reason) => {
                (KeyOutcome::FailedClosed(reason), None, Some(AttemptFailure::Pin), None)
            }
            Ok(text) => {
                let rubric = check_rubric(key, &text, pin, self.repo, self.head, self.src);
                if let Some(warning) = rubric.warning() {
                    log::warn!("ratification_dispatch: {} {}: {warning}", self.pr_ref, key.wire());
                }
                // Visibility decides the market constraint only, so it is
                // read only when a market session actually runs (#14797).
                let public_only =
                    key == Key::Market && self.src.repo_is_private(self.repo) != Some(true);
                let prompt = build_prompt(key, &text, self.pr_ref, public_only, &rubric.note());
                let started_at = chrono::Utc::now();
                // #18036: the reads above take time, so ask again. Nothing is
                // reserved yet and no outcome is recorded.
                if crate::disk_floor::is_held() {
                    return Ok(());
                }
                admit()?;
                // #15911: this lane runs the session's close pass itself, so
                // the invocation journals the usage it is owed before its root
                // closes, and a stop before `close_session` still gets a word.
                crate::observability::lifecycle::usage_owed::note();
                let clock = std::time::Instant::now();
                let outcome = runner.invoke(role_name(key), &prompt);
                let wall_ms = u64::try_from(clock.elapsed().as_millis()).unwrap_or(u64::MAX);
                crate::observability::lifecycle::usage_owed::take();
                // Read the evidence now: the next key reuses the same runner.
                let raw = runner.last_output();
                let refused_before_launch = failed_before_launch(&outcome, runner, raw.as_deref());
                session = Some(SessionRef {
                    execution: runner.trace_context().map(|t| t.execution),
                    log_anchor: runner.log_anchor(),
                    wall_ms: (!refused_before_launch).then_some(wall_ms),
                });
                // #15911: and close the session's telemetry now, for the same reason.
                close_session(runner, key, started_at, &outcome);
                let (result, failure) = if refused_before_launch {
                    (
                        KeyOutcome::FailedClosed(format!("session did not succeed: {outcome:?}")),
                        Some(AttemptFailure::PreLaunch),
                    )
                } else {
                    let failure = launched_failure(&outcome, runner);
                    (KeyOutcome::Ran(outcome), failure)
                };
                let output = raw.map(|out| strip_prompt_echo(&out, &prompt));
                (result, output, failure, Some(rubric.found))
            }
        };
        let (o, raw, f, rubric) = match key {
            Key::Ee => (
                &mut result.ee,
                &mut result.ee_output,
                &mut result.ee_failure,
                &mut result.ee_rubric,
            ),
            Key::Market => (
                &mut result.market,
                &mut result.market_output,
                &mut result.market_failure,
                &mut result.market_rubric,
            ),
        };
        *o = Some(outcome);
        *raw = output;
        *f = failure;
        *rubric = rubric_found;
        match key {
            Key::Ee => result.ee_session = session,
            Key::Market => result.market_session = session,
        }
        Ok(())
    }
}

/// Close one key session's telemetry (#15911): the `role_tick.outcome` record
/// and the usage or `usage_missing` span on the session's own trace, as the
/// role runner closes a tick's. Read off the runner now, before the next key
/// replaces its launch and trace. A runner that names no workspace has
/// nowhere to journal; a session that launched then says so in the log, since
/// its run span would otherwise carry no usage record of either kind.
fn close_session(
    runner: &dyn RoleInvocationRunner,
    key: Key,
    started_at: chrono::DateTime<chrono::Utc>,
    outcome: &RoleTickOutcome,
) {
    let Some(root) = runner.workspace_root() else {
        if runner.trace_context().is_some() {
            log::warn!(
                "ratification_lane: {} session usage not recorded: the runner names no workspace \
                 (#15911)",
                role_name(key)
            );
        }
        return;
    };
    crate::role_tick_telemetry::emit_for_follow_up_session(
        root,
        role_name(key),
        started_at,
        outcome,
        runner.resolved_launch(),
        runner.trace_context(),
        runner.unlaunched_failure(),
    );
}

/// The `loom.failure_class` values [`super::launch`]'s classifier gives a
/// launched child that died **before its CLI ran** (#15315): the wrapper's
/// auth pre-flight, a `session-exec` refusal, and the sweep pre-flight
/// classifier's labels. Bare `exit-78` is deliberately absent:
/// `claude-wrapper` can exit 78 after its CLI started.
pub const LAUNCH_REFUSAL_CLASSES: &[&str] = &[
    "preflight-no-cli-start",
    "preflight-token-selection-failed",
    "preflight-auth-failed",
    "preflight-mcp-failed",
    "session-down",
    "session-mount-stale",
    "hooks-untrusted",
];

/// Whether a session's captured output is the launcher's own refusal: it
/// carries the launcher's `# LOOM_LAUNCH_REJECTED ` marker
/// ([`crate::worker_spawn::LAUNCH_REJECTED_MARKER`], written the moment a
/// preflight rejection reaches the launcher's exit) and no CLI-start marker
/// at all — positive evidence that the CLI never ran (critique A3).
#[must_use]
pub fn launch_rejected_before_cli(output: &str) -> bool {
    use crate::sweep_registry::crash_signals::{CLAUDE_CLI_START_MARKER, CLI_START_MARKER};
    output.contains(crate::worker_spawn::LAUNCH_REJECTED_MARKER)
        && !output.contains(CLI_START_MARKER)
        && !output.contains(CLAUDE_CLI_START_MARKER)
}

/// Whether the invocation was refused before the session's CLI ran, so the
/// key fails closed as `pre_launch_failed` and is never charged to the PR.
///
/// A [`RoleTickOutcome::Failure`] qualifies only on positive evidence: a
/// pre-launch site the runner noted ([`pre_launch::ALL`]), a launched
/// child's failure class in [`LAUNCH_REFUSAL_CLASSES`] (the trace's own
/// class, which the production runner reports for a child the launcher
/// refused with exit 78, #15315), or the launcher's rejection marker in the
/// session's own output with no CLI start ([`launch_rejected_before_cli`]).
/// A launched version-roll stop (its trace carries no failure) and an
/// unclassified failure stay `invocation_failed`.
///
/// [`pre_launch::ALL`]: crate::observability::lifecycle::pre_launch::ALL
fn failed_before_launch(
    outcome: &RoleTickOutcome,
    runner: &dyn RoleInvocationRunner,
    output: Option<&str>,
) -> bool {
    use crate::observability::lifecycle::pre_launch;
    match outcome {
        RoleTickOutcome::RuntimeRejected(_)
        | RoleTickOutcome::NoTokenPool
        | RoleTickOutcome::PoolExhausted { .. }
        | RoleTickOutcome::ModelRuntimeMismatch(_)
        | RoleTickOutcome::QueueEmpty
        | RoleTickOutcome::QueueUnchanged(_) => true,
        // The runner also uses this channel for a launched version-roll stop
        // and for an unclassified failure without a launch span. Neither is
        // positive evidence that the invocation was refused before launch.
        RoleTickOutcome::Failure(_) => {
            runner.unlaunched_failure().is_some_and(|failure| {
                pre_launch::ALL
                    .iter()
                    .any(|site| site.class == failure.class())
            }) || runner
                .trace_context()
                .and_then(|t| t.failure)
                .is_some_and(|f| LAUNCH_REFUSAL_CLASSES.contains(&f.class()))
                || output.is_some_and(launch_rejected_before_cli)
        }
        RoleTickOutcome::Success | RoleTickOutcome::LoadSkipped { .. } => false,
    }
}

/// How a session that ran (was not refused before launch) failed, if it did.
fn launched_failure(
    outcome: &RoleTickOutcome,
    runner: &dyn RoleInvocationRunner,
) -> Option<AttemptFailure> {
    use crate::observability::lifecycle::ROLL_INTERRUPTED;
    match outcome {
        RoleTickOutcome::Success => None,
        RoleTickOutcome::Failure(_) => {
            let unlaunched = runner.unlaunched_failure();
            if unlaunched
                .as_ref()
                .is_some_and(|f| f.class() == ROLL_INTERRUPTED)
            {
                return Some(AttemptFailure::Rolled);
            }
            let class = runner
                .trace_context()
                .and_then(|t| t.failure)
                .or(unlaunched)
                .map(|f| f.class().to_string());
            Some(AttemptFailure::Launched(class))
        }
        RoleTickOutcome::LoadSkipped { .. } => Some(AttemptFailure::HostLoad),
        _ => Some(AttemptFailure::Launched(None)),
    }
}

/// The real forge: contents API at the pinned SHA.
pub struct GhInstructionSource<'a> {
    pub root: &'a Path,
}

/// Longest stderr excerpt carried into a failure reason, in characters.
pub const MAX_GH_DETAIL_CHARS: usize = 200;

/// Why a `gh` call produced no usable answer: the exit status and a bounded
/// stderr excerpt when it ran, or the [`crate::cmd_out::Unavailable`] reason
/// when it did not (spawn failure, timeout, ...). Whitespace is collapsed and
/// token-shaped words are redacted so a credential echoed on stderr is never
/// logged.
#[must_use]
pub fn gh_failure_detail(out: &crate::cmd_out::CmdOutcome) -> String {
    use crate::cmd_out::CmdOutcome;
    match out {
        CmdOutcome::Unavailable(u) => u.to_string(),
        CmdOutcome::Ran(o) => {
            let status = o
                .status
                .code()
                .map_or_else(|| "killed by signal".to_string(), |c| format!("exit {c}"));
            let stderr = String::from_utf8_lossy(&o.stderr);
            let words: Vec<&str> = stderr
                .split_whitespace()
                .map(|w| {
                    let t = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                    if ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"]
                        .iter()
                        .any(|p| t.starts_with(p))
                    {
                        "[redacted]"
                    } else {
                        w
                    }
                })
                .collect();
            let text = words.join(" ");
            if text.is_empty() {
                return format!("{status}, no stderr");
            }
            let bounded: String = text.chars().take(MAX_GH_DETAIL_CHARS).collect();
            let ellipsis = if text.chars().count() > MAX_GH_DETAIL_CHARS {
                "..."
            } else {
                ""
            };
            format!("{status}: {bounded}{ellipsis}")
        }
    }
}

/// Why a `gh api --include` that exited 0 is still no body: its output did not
/// open with a `2xx` status block, so there is nothing to hand a caller.
const NO_2XX_STATUS_BLOCK: &str = "exit 0 with no 2xx HTTP status block";

/// A forge read through the reader credential path (#12555), as the PR list
/// and file reads in the lane already are: `Ok(body)` or the failure detail.
/// Routed as [`ReadClass::Hygiene`] (#15928): every caller is the background
/// lane, so a read whose readers are at their headroom reserve is shed — no
/// request — and comes back `Err`, which each caller already fails closed on.
///
/// Sent as `gh api --include` (#15893): the facade reads a call's HTTP status
/// and rate-limit headers only from the status block that flag prints, and
/// `telemetry-query github-spend` books an `ok` row with no status as
/// `unmeasured`. The block is stripped here, so callers get the body alone; a
/// non-2xx answer, or an exit 0 with no `2xx` status block to split, is an
/// `Err`.
fn read_gh(
    op: &'static str,
    root: &Path,
    class: ReadClass,
    args: &[&str],
) -> Result<String, String> {
    let out = send_gh(op, root, class, args);
    match &out {
        crate::cmd_out::CmdOutcome::Ran(o) if o.status.success() => {
            let raw = String::from_utf8_lossy(&o.stdout);
            // A truncated answer (headers with no terminating blank line) must
            // not read as a valid empty file: the shared parser hands back an
            // empty body for it, so require the header/body separator here.
            if !raw.contains("\r\n\r\n") && !raw.contains("\n\n") {
                return Err(NO_2XX_STATUS_BLOCK.to_string());
            }
            crate::forge_listing::parse_http_response(&raw)
                .filter(|response| (200..=299).contains(&response.status))
                .map(|response| response.body)
                .ok_or_else(|| NO_2XX_STATUS_BLOCK.to_string())
        }
        _ => Err(gh_failure_detail(&out)),
    }
}

/// The raw outcome of one `gh api --include` read through the lane's reader
/// path, as [`read_gh`] and [`read_gh_status`] both send it.
fn send_gh(
    op: &'static str,
    root: &Path,
    class: ReadClass,
    args: &[&str],
) -> crate::cmd_out::CmdOutcome {
    let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
    crate::claim_reconciliation::gh_call::read(op, &gh, root)
        .read_class(class)
        .args(["api", "--include"])
        .args(args.iter().copied())
        .run()
}

/// [`read_gh`] that hands back the HTTP status with the body, whatever the
/// status (#17448). `gh api --include` prints the status block of a non-2xx
/// answer too. A 404 triggers a separate tree lookup. A shed, spawn failure
/// or truncated response without a complete status block returns `Err`.
fn read_gh_status(op: &'static str, root: &Path, args: &[&str]) -> Result<(u16, String), String> {
    let out = send_gh(op, root, ReadClass::Hygiene, args);
    let crate::cmd_out::CmdOutcome::Ran(o) = &out else {
        return Err(gh_failure_detail(&out));
    };
    let raw = String::from_utf8_lossy(&o.stdout);
    if !raw.contains("\r\n\r\n") && !raw.contains("\n\n") {
        return Err(gh_failure_detail(&out));
    }
    crate::forge_listing::parse_http_response(&raw)
        .map(|response| (response.status, response.body))
        .ok_or_else(|| gh_failure_detail(&out))
}

/// [`read_gh`] for the lane's head-content read (`ratification.raw`).
pub(super) fn read_raw(root: &Path, class: ReadClass, endpoint: &str) -> Result<String, String> {
    read_gh(
        "ratification.raw",
        root,
        class,
        &["-H", "Accept: application/vnd.github.raw", endpoint],
    )
}

/// Read the Git blob SHA at `path` in the exact commit. The Contents API
/// uses 404 for missing files and for an unreadable ref. Resolve the path
/// through the Git Trees API in that case so absence requires a readable tree.
pub(super) fn read_blob_sha(
    root: &Path,
    repo: &str,
    commit: &str,
    path: &str,
) -> Result<Option<String>, String> {
    let endpoint = format!("repos/{repo}/contents/{path}?ref={commit}");
    let body = match read_gh_status("ratification.raw", root, &[&endpoint, "--jq", ".sha"]) {
        Ok((404, _)) => {
            return lookup_blob_in_tree(root, repo, commit, path)
                .map_err(|reason| format!("could not verify {repo}:{path}@{commit}: {reason}"));
        }
        Ok((status, _)) if !(200..=299).contains(&status) => {
            return Err(format!("HTTP {status} reading {}:{path}@{commit}", repo));
        }
        Ok((_, body)) => body,
        Err(reason) => return Err(format!("{repo}:{path}@{commit}: {reason}")),
    };
    let sha = body.trim().to_ascii_lowercase();
    if is_full_sha(&sha) {
        Ok(Some(sha))
    } else {
        Err(format!("{repo}:{path}@{commit} answered {:?}, not a blob SHA", body.trim()))
    }
}

/// Walk only the directories on the requested path, starting at the
/// reviewed commit. A partial tree cannot establish absence.
fn lookup_blob_in_tree(
    root: &Path,
    repo: &str,
    commit: &str,
    path: &str,
) -> Result<Option<String>, String> {
    #[derive(serde::Deserialize)]
    struct Tree {
        truncated: bool,
        tree: Vec<Entry>,
    }

    #[derive(serde::Deserialize)]
    struct Entry {
        path: String,
        sha: String,
        #[serde(rename = "type")]
        kind: String,
    }

    let mut treeish = commit.to_string();
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        let endpoint = format!("repos/{repo}/git/trees/{treeish}");
        let body = read_gh("ratification.raw", root, ReadClass::Hygiene, &[&endpoint])?;
        let tree: Tree = serde_json::from_str(&body)
            .map_err(|err| format!("invalid Git tree {treeish}: {err}"))?;
        if tree.truncated {
            return Err(format!("Git tree {treeish} was truncated"));
        }
        let Some(entry) = tree.tree.into_iter().find(|entry| entry.path == component) else {
            return Ok(None);
        };
        if !is_full_sha(&entry.sha) {
            return Err(format!("invalid object SHA in Git tree {treeish}"));
        }
        if components.peek().is_none() {
            return if entry.kind == "blob" {
                Ok(Some(entry.sha.to_ascii_lowercase()))
            } else {
                Err(format!("{component} in Git tree {treeish} is not a blob"))
            };
        }
        if entry.kind != "tree" {
            return Ok(None);
        }
        treeish = entry.sha;
    }
    Ok(None)
}

impl InstructionSource for GhInstructionSource<'_> {
    fn fetch(&self, pin: &Pin) -> Result<String, String> {
        let repo = &pin.repo;
        // The pin must resolve to itself: a ref that expands to another commit
        // is a mismatch, not a fetch.
        let commit = read_gh(
            "ratification.pin_commit",
            self.root,
            ReadClass::Hygiene,
            &[
                &format!("repos/{repo}/commits/{}", pin.commit),
                "--jq",
                ".sha",
            ],
        )
        .map_err(|e| format!("could not resolve {repo}@{}: {e}", pin.commit))?;
        let resolved = commit.trim().to_ascii_lowercase();
        if resolved != pin.commit.to_ascii_lowercase() {
            return Err(format!("{repo}@{} resolved to {resolved}", pin.commit));
        }
        let path = format!("repos/{repo}/contents/{}?ref={}", pin.path, pin.commit);
        read_raw(self.root, ReadClass::Hygiene, &path)
            .map_err(|e| format!("fetch of {repo}:{} failed: {e}", pin.path))
    }

    fn repo_is_private(&self, repo: &str) -> Option<bool> {
        let out = read_gh(
            "ratification.repo_private",
            self.root,
            ReadClass::Hygiene,
            &[&format!("repos/{repo}"), "--jq", ".private"],
        )
        .ok()?;
        match out.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    fn blob_sha(&self, repo: &str, commit: &str, path: &str) -> Result<Option<String>, String> {
        read_blob_sha(self.root, repo, commit, path)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::observability::lifecycle::RoleTrace;
    use crate::role_tick_telemetry::{LaunchOutput, ResolvedLaunch};
    use crate::telemetry::trace::journal::Journal;
    use crate::telemetry::trace::store::TraceStore;
    use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes};
    use std::path::PathBuf;

    /// A runner whose every invocation is one traced session in `root`: a
    /// `loom.role_attempt` root with a `loom.runtime.run` child, both closed
    /// as the launcher and the tick would close them, and `output` as the
    /// session's own lines. Stands in for `ScriptRoleInvocationRunner`.
    struct Sessions {
        root: PathBuf,
        outputs: Vec<(String, String)>,
        traces: Vec<(String, RoleTrace)>,
        resolved: Option<ResolvedLaunch>,
        /// Per invocation, whether it journalled a usage debt before its root
        /// closed, as `role_invocation_classified` does when noted (#15911).
        owed: Vec<bool>,
    }

    impl RoleInvocationRunner for Sessions {
        fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
            let started_at = chrono::Utc::now();
            let execution = crate::observability::lifecycle::role_execution_id(role, started_at);
            let store = TraceStore::new(&self.root);
            let saved = store.load_or_create(&self.root, &execution).unwrap();
            let journal = Journal::for_context(&store.path(&self.root, &execution));
            let mut common = TraceAttributes::new();
            common.insert("loom.role".into(), role.to_owned());
            common.insert("loom.sweep_id".into(), execution.clone());
            let root = journal
                .start(
                    saved.context.clone(),
                    None,
                    SpanName::RoleAttempt,
                    started_at,
                    common.clone(),
                )
                .unwrap();
            common.insert("loom.runtime".into(), "opencode".into());
            let run = journal
                .start(
                    saved
                        .context
                        .child_at(SpanName::RuntimeRun.as_str(), started_at),
                    Some(&saved.context),
                    SpanName::RuntimeRun,
                    started_at,
                    common,
                )
                .unwrap();
            let ended = started_at + chrono::Duration::seconds(60);
            let ok = crate::observability::lifecycle::attributes(&[("loom.result", "success")]);
            journal
                .finish(&run, ended, SpanStatus::Ok, ok.clone())
                .unwrap();
            let trace = RoleTrace {
                context: saved.context,
                execution: execution.clone(),
                started_at,
                failure: None,
                judge: None,
            };
            let owed = crate::observability::lifecycle::usage_owed::take()
                && journal
                    .owe_usage(crate::role_tick_telemetry::usage::missing_span(
                        &trace,
                        role,
                        ended,
                        Some("opencode"),
                        crate::observability::runtime_usage::missing::UsageMissing::RunInterrupted,
                    ))
                    .unwrap();
            self.owed.push(owed);
            journal.finish(&root, ended, SpanStatus::Ok, ok).unwrap();
            self.traces.push((role.to_owned(), trace));
            let mut resolved = ResolvedLaunch::new("zai-org/GLM-5.3", "high");
            resolved.output = LaunchOutput::read(Some(self.output(role)));
            self.resolved = Some(resolved);
            RoleTickOutcome::Success
        }

        fn resolved_launch(&self) -> Option<ResolvedLaunch> {
            self.resolved.clone()
        }

        fn trace_context(&self) -> Option<RoleTrace> {
            self.traces.last().map(|(_, trace)| trace.clone())
        }

        fn last_output(&self) -> Option<String> {
            self.traces
                .last()
                .map(|(role, _)| self.output(role).to_owned())
        }

        fn workspace_root(&self) -> Option<&Path> {
            Some(self.root.as_path())
        }
    }

    impl Sessions {
        fn output(&self, role: &str) -> &str {
            self.outputs
                .iter()
                .find(|(r, _)| r == role)
                .map_or("", |(_, output)| output.as_str())
        }
    }

    struct Instructions;

    impl InstructionSource for Instructions {
        fn fetch(&self, _pin: &Pin) -> Result<String, String> {
            Ok("fixture instructions".into())
        }

        fn repo_is_private(&self, _repo: &str) -> Option<bool> {
            Some(true)
        }
    }

    /// #15911: each key session a dispatch launches meets the same success
    /// condition as any other spawned run, on its own trace — a
    /// `loom.runtime.usage` span when the session's store row has tokens, else
    /// a `loom.runtime.usage_missing` span naming why. The EE session names a
    /// session the store holds; the market session's legible stream names none.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(opencode_db_env, codex_home_env)]
    fn each_key_session_records_its_usage_on_its_own_trace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let db = dir.path().join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (
                     id TEXT, model TEXT, tokens_input INTEGER, tokens_output INTEGER,
                     tokens_reasoning INTEGER, tokens_cache_read INTEGER,
                     tokens_cache_write INTEGER, directory TEXT, time_created INTEGER
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('ses_ee', ?1, 500, 40, 0, 10, 2, '/w', ?2)",
                rusqlite::params![
                    serde_json::json!({"id": "zai-org/GLM-5.3", "providerID": "zai"}).to_string(),
                    chrono::Utc::now().timestamp_millis(),
                ],
            )
            .unwrap();
        }
        let _db = crate::tokens_pool::opencode_db_env::OpencodeDbEnv::set(&db);

        // Each session's own lines, as the runner reads them back off the
        // per-role log: the header, the resolved runtime, then the stream.
        let header = "==== loom-daemon role_runner: ratification ====\n";
        let stream = format!(
            "{header}{}opencode\n{}\n",
            crate::launch_record::RUNTIME_RESOLVED_MARKER,
            r#"{"type":"server_connected","version":"2.0.10"}"#,
        );
        let mut runner = Sessions {
            root: root.clone(),
            outputs: vec![
                (
                    "ratification-ee".into(),
                    format!("{stream}{}", r#"{"type":"message","sessionID":"ses_ee"}"#),
                ),
                ("ratification-market".into(), stream),
            ],
            traces: Vec::new(),
            resolved: None,
            owed: Vec::new(),
        };
        let pin = |repo: &str| Pin {
            repo: repo.to_string(),
            path: "docs/ratify.md".to_string(),
            commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
        };
        let (ee, market) = (pin("o/ee"), pin("o/mk"));
        let dispatched = dispatch(
            Some(&ee),
            Some(&market),
            "o/r",
            "0123456789abcdef0123456789abcdef01234567",
            "o/r#7@0123456789abcdef0123456789abcdef01234567",
            &Instructions,
            &mut runner,
        );
        assert!(matches!(dispatched.ee, Some(KeyOutcome::Ran(RoleTickOutcome::Success))));
        assert!(matches!(dispatched.market, Some(KeyOutcome::Ran(RoleTickOutcome::Success))));

        let store = TraceStore::new(&root);
        let spans_of = |role: &str| -> (crate::telemetry::trace::TraceContext, Vec<SpanRecord>) {
            let (_, trace) = runner.traces.iter().find(|(r, _)| r == role).unwrap();
            (
                trace.context.clone(),
                Journal::for_context(&store.path(&root, &trace.execution))
                    .completed()
                    .unwrap(),
            )
        };
        fn of_name(spans: &[SpanRecord], name: SpanName) -> Option<&SpanRecord> {
            spans.iter().find(|span| span.name == name)
        }

        let (ee_trace, ee_spans) = spans_of("ratification-ee");
        assert!(of_name(&ee_spans, SpanName::RuntimeRun).is_some(), "{ee_spans:?}");
        let ee_usage = of_name(&ee_spans, SpanName::RuntimeUsage)
            .unwrap_or_else(|| panic!("the EE session left no usage span: {ee_spans:?}"));
        assert_eq!(ee_usage.attributes["loom.tokens.input"], "500");
        assert_eq!(ee_usage.context.trace_id, ee_trace.trace_id);

        let (market_trace, market_spans) = spans_of("ratification-market");
        assert!(of_name(&market_spans, SpanName::RuntimeRun).is_some(), "{market_spans:?}");
        let market_missing =
            of_name(&market_spans, SpanName::RuntimeUsageMissing).unwrap_or_else(|| {
                panic!("the market session left no usage_missing span: {market_spans:?}")
            });
        assert_eq!(market_missing.attributes["loom.usage.missing_reason"], "no_model_session");
        assert_eq!(market_missing.context.trace_id, market_trace.trace_id);
        assert_ne!(ee_trace.trace_id, market_trace.trace_id, "each key closes on its own trace");
        // #15911: each session owed its usage before its root closed, and
        // its close paid the debt with the very span asserted above — the
        // usage span for EE, the usage_missing span for market — so neither
        // journal is held and neither run gets a second word.
        assert_eq!(runner.owed, [true, true], "each invocation was noted as owed");
        for role in ["ratification-ee", "ratification-market"] {
            let (_, trace) = runner.traces.iter().find(|(r, _)| r == role).unwrap();
            let journal = Journal::for_context(&store.path(&root, &trace.execution));
            assert!(journal.owed().unwrap().is_empty(), "{role}'s debt is paid");
            let missing = journal
                .completed()
                .unwrap()
                .into_iter()
                .filter(|span| span.name == SpanName::RuntimeUsageMissing)
                .count();
            assert_eq!(missing, usize::from(role == "ratification-market"), "{role}");
        }
        assert!(
            !crate::observability::lifecycle::usage_owed::take(),
            "the note does not outlive the dispatch"
        );

        let records = crate::sweep_outcomes::read_all_role_tick_outcomes(
            &crate::sweep_outcomes::default_role_tick_telemetry_path(&root),
        );
        let mut roles: Vec<&str> = records.iter().map(|record| record.role.as_str()).collect();
        roles.sort_unstable();
        assert_eq!(roles, ["ratification-ee", "ratification-market"]);
    }
}
