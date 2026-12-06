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
//! ([`tree_access_guidance`], #16371), (d) for a public target repo's market
//! session, the public-sources line, and (e) last, Loom's own output contract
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
//! usage record of either kind. [`close_session`] closes each one right after
//! its invocation, before the next key reuses the runner: the
//! `role_tick.outcome` record and the usage or `usage_missing` span on the
//! session's own trace.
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
//! unread, and a shed visibility is `None`, treated as public.

use super::ratification_lane::{Key, Pin};
use super::{RoleInvocationRunner, RoleTickOutcome};
use crate::forge_identity::ReadClass;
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
}

impl Dispatched {
    #[must_use]
    pub fn get(&self, key: Key) -> Option<&KeyOutcome> {
        match key {
            Key::Ee => self.ee.as_ref(),
            Key::Market => self.market.as_ref(),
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

/// One key session's prompt: the pinned instructions, the PR reference, Loom's
/// note on where the session runs ([`tree_access_guidance`]), the
/// public-sources line when `public_only`, and **last** Loom's own output
/// contract for `key` ([`lane_contract`]), so it is the final thing read.
#[must_use]
pub fn build_prompt(key: Key, instructions: &str, pr_ref: &str, public_only: bool) -> String {
    let mut p = format!("{}\n\nPR: {pr_ref}\n", instructions.trim_end());
    p.push('\n');
    p.push_str(&tree_access_guidance());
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
#[must_use]
pub fn lane_contract(key: Key) -> String {
    let name = match key {
        Key::Ee => "EE-key",
        Key::Market => "Market-key",
    };
    let tokens = key.allowed_tokens().join(", ");
    format!(
        "Lane output contract (from Loom; where it differs from the instruction file, it \
wins). You are running inside Loom's ratification lane. Do not post a comment and do not \
run scripts/ratify-key.sh: Loom posts your final message. Your final message must be the \
completed review, beginning with the {name} review heading the instructions give, followed \
by the real block name. The angle-bracket parts of the template are placeholders to \
replace, never to copy. On the bold Overall verdict line write exactly one of these words, \
bare: {tokens}. No angle brackets, no `|` list, no bold or backticks around the word, no \
full stop after it; follow it with a comma and one sentence. If you cannot reach a verdict, \
leave that line out and say why."
    )
}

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
/// instruction repo's, decides the market constraint); `pr_ref` is the only
/// text the two prompts share. All selected sessions run before the caller
/// posts any marker, so one key's result is never context for the other.
/// Each session's telemetry is closed as it ends ([`close_session`], #15911),
/// before the next key reuses the runner.
pub fn dispatch(
    ee: Option<&Pin>,
    market: Option<&Pin>,
    target_repo: &str,
    pr_ref: &str,
    src: &dyn InstructionSource,
    runner: &mut dyn RoleInvocationRunner,
) -> Dispatched {
    type KeyRun = (KeyOutcome, Option<String>, Option<AttemptFailure>);
    let mut run_key = |key: Key, pin: &Pin| -> KeyRun {
        match fetch_pinned(src, pin) {
            Err(reason) => (KeyOutcome::FailedClosed(reason), None, Some(AttemptFailure::Pin)),
            Ok(text) => {
                // Visibility decides the market constraint only, so it is
                // read only when a market session actually runs (#14797).
                let public_only =
                    key == Key::Market && src.repo_is_private(target_repo) != Some(true);
                let prompt = build_prompt(key, &text, pr_ref, public_only);
                let started_at = chrono::Utc::now();
                let outcome = runner.invoke(role_name(key), &prompt);
                // Read the evidence now: the next key reuses the same runner.
                let raw = runner.last_output();
                // #15911: and close the session's telemetry now, for the same reason.
                close_session(runner, key, started_at, &outcome);
                let (result, failure) = if failed_before_launch(&outcome, runner, raw.as_deref()) {
                    (
                        KeyOutcome::FailedClosed(format!("session did not succeed: {outcome:?}")),
                        Some(AttemptFailure::PreLaunch),
                    )
                } else {
                    let failure = launched_failure(&outcome, runner);
                    (KeyOutcome::Ran(outcome), failure)
                };
                let output = raw.map(|out| strip_prompt_echo(&out, &prompt));
                (result, output, failure)
            }
        }
    };
    let (ee, ee_output, ee_failure) = ee.map_or((None, None, None), |pin| {
        let (o, out, failure) = run_key(Key::Ee, pin);
        (Some(o), out, failure)
    });
    let (market, market_output, market_failure) = market.map_or((None, None, None), |pin| {
        let (o, out, failure) = run_key(Key::Market, pin);
        (Some(o), out, failure)
    });
    Dispatched {
        ee,
        market,
        ee_output,
        market_output,
        ee_failure,
        market_failure,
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
        | RoleTickOutcome::QueueEmpty => true,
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

/// A forge read through the reader credential path (#12555), as the PR list
/// and file reads in the lane already are: `Ok(stdout)` or the failure detail.
/// Routed as [`ReadClass::Hygiene`] (#15928): every caller is the background
/// lane, so a read whose readers are at their headroom reserve is shed — no
/// request — and comes back `Err`, which each caller already fails closed on.
fn read_gh(op: &'static str, root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
    let out = crate::claim_reconciliation::gh_call::read(op, &gh, root)
        .read_class(ReadClass::Hygiene)
        .args(args.iter().copied())
        .run();
    match &out {
        crate::cmd_out::CmdOutcome::Ran(o) if o.status.success() => Ok(o.stdout.clone()),
        _ => Err(gh_failure_detail(&out)),
    }
}

/// [`read_gh`] for the lane's head-content read (`ratification.raw`).
pub(super) fn read_raw(root: &Path, endpoint: &str) -> Result<String, String> {
    read_gh(
        "ratification.raw",
        root,
        &["api", "-H", "Accept: application/vnd.github.raw", endpoint],
    )
    .map(|b| String::from_utf8_lossy(&b).into_owned())
}

impl InstructionSource for GhInstructionSource<'_> {
    fn fetch(&self, pin: &Pin) -> Result<String, String> {
        let repo = &pin.repo;
        // The pin must resolve to itself: a ref that expands to another commit
        // is a mismatch, not a fetch.
        let commit = read_gh(
            "ratification.pin_commit",
            self.root,
            &[
                "api",
                &format!("repos/{repo}/commits/{}", pin.commit),
                "--jq",
                ".sha",
            ],
        )
        .map_err(|e| format!("could not resolve {repo}@{}: {e}", pin.commit))?;
        let resolved = String::from_utf8_lossy(&commit).trim().to_ascii_lowercase();
        if resolved != pin.commit.to_ascii_lowercase() {
            return Err(format!("{repo}@{} resolved to {resolved}", pin.commit));
        }
        let path = format!("repos/{repo}/contents/{}?ref={}", pin.path, pin.commit);
        read_raw(self.root, &path).map_err(|e| format!("fetch of {repo}:{} failed: {e}", pin.path))
    }

    fn repo_is_private(&self, repo: &str) -> Option<bool> {
        let out = read_gh(
            "ratification.repo_private",
            self.root,
            &["api", &format!("repos/{repo}"), "--jq", ".private"],
        )
        .ok()?;
        match String::from_utf8_lossy(&out).trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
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
            journal.finish(&root, ended, SpanStatus::Ok, ok).unwrap();
            self.traces.push((
                role.to_owned(),
                RoleTrace {
                    context: saved.context,
                    execution: execution.clone(),
                    started_at,
                    failure: None,
                    judge: None,
                },
            ));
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

        let records = crate::sweep_outcomes::read_all_role_tick_outcomes(
            &crate::sweep_outcomes::default_role_tick_telemetry_path(&root),
        );
        let mut roles: Vec<&str> = records.iter().map(|record| record.role.as_str()).collect();
        roles.sort_unstable();
        assert_eq!(roles, ["ratification-ee", "ratification-market"]);
    }
}
