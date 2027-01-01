//! `merge-pr.sh`'s merge-precondition gate — the last steps before the merge
//! call — as one callable Rust orchestrator (#8191 slice,
//! `docs/migration/merge-pr-orchestrator-port.md`).
//!
//! The shell ran five steps between the pre-merge guards and the merge loop,
//! each a `$(...)` capture with its own exit-code mapping. Every decision was
//! already a `merge-pr` verb; what stayed in bash was the sequencing, the
//! forge reads, two forge writes and the `--dry-run` rendering. Here [`run`]
//! sequences them in one process over a pluggable [`Host`], in the order the
//! script ran them:
//!
//! 1. **The precondition read** (#5579): the freshest uncached head SHA, so
//!    the merge's optimistic-concurrency precondition observes current state.
//!    A lookup failure falls back to the head the script already read rather
//!    than merging with no precondition at all.
//! 2. **The `--expected-head` pin** (#11859): under a pin the fresh read must
//!    equal the caller's SHA, and the caller's SHA is what the forge merge
//!    call is then gated on. A moved head is exit 8: nothing was merged or
//!    written.
//! 3. **The required-context conclusion gate** (#10688,
//!    `_check_required_checks`): no required context red, missing or pending
//!    on the plain path, where branch protection is the only other guard.
//!    Red refuses (exit 1); missing or pending holds (exit 5, "re-queue");
//!    `--allow-red-required` / `--allow-missing-required` override exactly the
//!    named contexts and post one audit comment. GitHub-only, like the forge
//!    read it is built on.
//! 4. **The deferred `--release-hold` write** (#14101,
//!    `_apply_champion_hold_release`): the decision was the review-signal
//!    guards' (`review_signal_guards`, which hands the audit body back); the
//!    audit comment and the `loom:blocked` removal happen only once the gate
//!    above has passed, so a gate that holds (exit 5) leaves the hold in
//!    place. A write that fails refuses the merge. On a merge-queue repository
//!    whose gate waits only for the unreported `loom/merge-authorization`,
//!    step 3 writes the release itself and holds (#18107, [`queue_release`]).
//! 5. **The parent re-pin** (#8010 item 3): when the merge-ordering guard
//!    pinned `refs/loom/parent/<branch>`, re-point it at the SHA actually
//!    being merged. Best-effort, local, and never under `--dry-run`.
//!
//! Under `--dry-run` the run ends with the merge summary and exit 0, writing
//! nothing; otherwise it hands the precondition SHA back and the shell goes
//! on to the merge loop (`merge_exec`).
//!
//! # Wire protocol (`loom-daemon merge-pr merge-precondition`)
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | every gate passed | any prior records, `PRECONDITION` and `LOOM-MERGE-PRECONDITION DONE` | `0` |
//! | `--dry-run` | any prior records, the summary records and `LOOM-MERGE-PRECONDITION DRY-RUN` | `0` |
//! | a gate refused | any prior records, then `LOOM-MERGE-PRECONDITION BLOCK` and the refusal verbatim | `1` |
//! | a required context is missing or pending | the hold's records, then `LOOM-MERGE-PRECONDITION HOLD` | `5` |
//! | the head moved under `--expected-head` | the mismatch's two records, then `LOOM-MERGE-PRECONDITION HEAD-MISMATCH` | `8` |
//!
//! | record | meaning for the wrapper |
//! |---|---|
//! | `WARNING\t<line>` | one `warning "$text"` call |
//! | `STDERR-WARNING\t<line>` | one `warning "$text" >&2` call |
//! | `INFO\t<line>` | one `info "$text"` call |
//! | `SUCCESS\t<line>` | one `success "$text"` call |
//! | `PLAIN\t<line>` | one bare `echo "$text"` (the `LOOM-EXPECTED-HEAD-MISMATCH` line) |
//! | `STDERR-ERROR\t<line>` | one `echo -e "${RED}Error: $text${NC}" >&2` call (the exit-8 line) |
//! | `PRECONDITION\t<line>` | `MERGE_PRECONDITION_SHA=<text>` |
//! | `BYPASS-COMMENT` | the daemon is posting this run's required-context override audit comment |
//! | `HOLD-RELEASE` | the daemon took the deferred hold release: its comment and label removal |
//!
//! A text with a newline in it is announced instead: `LEVEL-LINES\t<n>`
//! followed by `<n>` verbatim lines that are ONE call. A count, not a
//! delimiter: a line a count covers is never parsed, so no forge-controlled
//! check name or SHA can spell a record or a terminator. The wording the
//! shell used to own — the `Merge held:` line, the `Exiting 5` note, the
//! `[dry-run]` lines, the head-mismatch error — is emitted here as records,
//! so the wrapper replays output and decides nothing.
//!
//! # Rollout
//!
//! The shell probes `merge-pr --help` for the verb before dispatching and
//! falls back to the retained shell steps, unchanged, on a binary that
//! predates it. A dispatched run that ends without a terminator is said out
//! loud and takes the same steps — every read is repeatable — UNLESS the run
//! claimed a forge write (`BYPASS-COMMENT`, `HOLD-RELEASE`): each claim is
//! written and flushed before its write is sent, so a run that claimed one
//! and then stopped cannot say whether the write landed. That run stops
//! (exit 1) without a second write, because re-running the block would
//! either duplicate the audit comment or merge past a half-applied hold
//! release, and neither is something a guess may settle.

use crate::forge_merge_queue::mode::MergeMode;
use crate::merge_pr::queue_release;
use std::io::{self, Write};

use super::checks_failure::required::{self, Inputs as GateInputs, Verdict};

/// Terminator of a run whose every gate passed (`exit 0`).
pub const DONE: &str = "LOOM-MERGE-PRECONDITION DONE";

/// Terminator of a `--dry-run` run (`exit 0`), after the merge summary.
pub const DRY_RUN: &str = "LOOM-MERGE-PRECONDITION DRY-RUN";

/// Terminator introducing a refusal (`exit 1`), followed by the message.
pub const BLOCK: &str = "LOOM-MERGE-PRECONDITION BLOCK";

/// Terminator of a run held by an unconcluded required context (`exit 5`).
pub const HOLD: &str = "LOOM-MERGE-PRECONDITION HOLD";

/// Terminator of a run refused by the `--expected-head` pin (`exit 8`).
pub const HEAD_MISMATCH: &str = "LOOM-MERGE-PRECONDITION HEAD-MISMATCH";

/// Exit code of a refused merge, the shell's `error`.
pub const EXIT_BLOCKED: i32 = 1;

/// Exit code of a held merge (#10688): not merged this pass; re-queue.
pub const EXIT_HOLD: i32 = 5;

/// Exit code of a head that moved under `--expected-head` (#11859).
pub const EXIT_HEAD_MISMATCH: i32 = 8;

/// Exit code the shell used before "Exiting 5"; kept verbatim in its note.
pub const EXITING_5: &str = "Exiting 5: not merged this pass (#10688). Re-attempt on a later pass.";

/// What the shell printed, with `--release-hold`, after the exit-5 note.
pub const RELEASE_HOLD_KEPT: &str = "--release-hold: the Champion hold on PR #{pr} was NOT released \
(loom:blocked left in place, no audit comment). The hold stands, so nothing merges on its own: clear \
it with a 'clear the hold — <why>' comment or apply loom:auto-merge-ok, then re-run --release-hold \
once the required context reports.";

/// The label `--release-hold` removes (#13517).
pub const BLOCKED_LABEL: &str = "loom:blocked";

/// Everything the five steps read from `merge-pr.sh`'s globals.
#[derive(Debug, Clone)]
pub struct Inputs {
    /// `$REPO_NWO`.
    pub repo: String,
    /// `$PR_NUMBER`, for the operator-facing text.
    pub pr: String,
    /// `$PR_HEAD_SHA`, the head the script's first (possibly cached) read saw.
    pub head_sha: String,
    /// `$EXPECTED_HEAD_SHA` (`--expected-head`); empty means unpinned.
    pub expected_head_sha: String,
    /// The PR's `.base.ref`, or the shell's default-branch fallback.
    pub base_ref: String,
    /// The base commit from the script's first PR read, for queue releases.
    pub base_sha: String,
    /// `$FORGE_TYPE` (`github` or `gitea`); the gate is GitHub-only.
    pub forge_type: String,
    /// `--dry-run`: report would-be outcomes, write nothing.
    pub dry_run: bool,
    /// `--allow-red-required <context>`, repeatable.
    pub allow_red_required: Vec<String>,
    /// `--allow-missing-required <context>`, repeatable.
    pub allow_missing_required: Vec<String>,
    /// `--release-hold` was passed; names the unreleased hold in the exit-5 note.
    pub release_hold: bool,
    /// A decided `--release-hold` the review-signal guards handed back
    /// (`_HOLD_RELEASE_PENDING`): the operator's login, and the audit body.
    pub hold_release: Option<(String, String)>,
    /// `$PR_BRANCH`, for the parent re-pin and the `--dry-run` summary.
    pub branch: String,
    /// `$STACKED_CHILDREN_PIN_WRITTEN`: the merge-ordering guard pinned a parent ref.
    pub pin_written: bool,
    /// `$REPO_MERGE_METHOD`, for the `--dry-run` summary.
    pub merge_method: String,
    /// `$CLEANUP_WORKTREE`.
    pub cleanup_worktree: bool,
}

/// One replayable output record, or a write claim; see the protocol table in
/// the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// One `warning "$text"` call.
    Warning(String),
    /// One `warning "$text" >&2` call.
    StderrWarning(String),
    /// One `info "$text"` call.
    Info(String),
    /// One `success "$text"` call.
    Success(String),
    /// One bare `echo "$text"`.
    Plain(String),
    /// One `echo -e "${RED}Error: $text${NC}" >&2` call.
    StderrError(String),
    /// `MERGE_PRECONDITION_SHA`, the SHA the merge call is gated on.
    Precondition(String),
    /// The daemon posts this run's required-context override audit comment.
    BypassComment,
    /// The daemon writes the deferred hold release: audit comment, then the label removal.
    HoldRelease,
}

impl Record {
    /// The wire tag of a text record, before any `-LINES` suffix.
    fn tag(&self) -> &'static str {
        match self {
            Self::Warning(_) => "WARNING",
            Self::StderrWarning(_) => "STDERR-WARNING",
            Self::Info(_) => "INFO",
            Self::Success(_) => "SUCCESS",
            Self::Plain(_) => "PLAIN",
            Self::StderrError(_) => "STDERR-ERROR",
            Self::Precondition(_) => "PRECONDITION",
            Self::BypassComment => "BYPASS-COMMENT",
            Self::HoldRelease => "HOLD-RELEASE",
        }
    }

    /// `true` for a record the wrapper must treat as a claimed forge write.
    #[must_use]
    pub fn is_write_claim(&self) -> bool {
        matches!(self, Self::BypassComment | Self::HoldRelease)
    }

    /// Write one complete record. A text of more than one line is announced
    /// by count, so none of its lines is ever parsed.
    pub fn write_wire(&self, out: &mut impl Write) -> io::Result<()> {
        let tag = self.tag();
        let text = match self {
            Self::Warning(t)
            | Self::StderrWarning(t)
            | Self::Info(t)
            | Self::Success(t)
            | Self::Plain(t)
            | Self::StderrError(t)
            | Self::Precondition(t) => Some(t),
            Self::BypassComment | Self::HoldRelease => None,
        };
        match text {
            None => writeln!(out, "{tag}"),
            Some(t) if t.contains('\n') => {
                writeln!(out, "{tag}-LINES\t{}\n{t}", t.split('\n').count())
            }
            Some(t) => writeln!(out, "{tag}\t{t}"),
        }
    }
}

/// Terminal outcome of [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every gate passed; the shell continues to the merge loop.
    Proceed,
    /// A gate refused the merge; the shell calls `error` with the message.
    Blocked(String),
    /// A required context is missing or pending; the shell exits 5.
    Hold,
    /// The head moved under `--expected-head`; the shell exits 8.
    HeadMismatch,
    /// `--dry-run`: the summary was printed; the shell exits 0.
    DryRun,
}

impl Outcome {
    /// Exit code matching `merge-pr.sh`'s exit-code contract.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Proceed | Self::DryRun => 0,
            Self::Blocked(_) => EXIT_BLOCKED,
            Self::Hold => EXIT_HOLD,
            Self::HeadMismatch => EXIT_HEAD_MISMATCH,
        }
    }

    /// Write the terminator and, for a refusal, its message.
    pub fn write_wire(&self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Self::Proceed => writeln!(out, "{DONE}"),
            Self::DryRun => writeln!(out, "{DRY_RUN}"),
            Self::Blocked(message) => writeln!(out, "{BLOCK}\n{message}"),
            Self::Hold => writeln!(out, "{HOLD}"),
            Self::HeadMismatch => writeln!(out, "{HEAD_MISMATCH}"),
        }
    }
}

/// External effects the five steps need. A refusal is the gate's own answer
/// ([`Outcome::Blocked`]); a host that cannot answer keeps each read's fail
/// direction: an unreadable PR read leaves the already-known head in place,
/// and an unreadable required-context read refuses the merge.
pub trait Host {
    /// `forge_get_pr_nocache <repo> <pr> 2>/dev/null || echo '{}'`: the PR
    /// document as the uncached helper returned it.
    fn get_pr_nocache(&self, repo: &str, pr: &str) -> String;

    /// The required-context gate's live inputs, or why the forge could not be
    /// read. The notices the lookup printed on stderr are the host's own.
    fn required_checks(
        &self,
        repo: &str,
        base_ref: &str,
        head_sha: &str,
    ) -> Result<GateInputs, String>;

    /// One diagnostic line on stderr (the #15371 status-disagreement notes,
    /// and an audit comment that did not land).
    fn note(&self, text: &str);

    /// Post the required-context override audit comment (#10688, #17273).
    fn post_bypass_comment(&self, repo: &str, pr: &str, body: &str) -> Result<(), String>;

    /// `forge_gh_comment_rl_safe <repo> <pr> <body> 1`; `false` when it did not land.
    fn post_hold_release_comment(&self, repo: &str, pr: &str, body: &str) -> bool;

    /// `forge_gh_remove_label_rl_safe <repo> <pr> loom:blocked`; `false` when it did not land.
    fn remove_label(&self, repo: &str, pr: &str, label: &str) -> bool;

    /// `champion.mergeMode` for the caller's workspace (#18107).
    fn merge_mode(&self) -> Result<MergeMode, String>;

    /// The contexts the merge queue on `base_ref` requires (#18107); `Err`
    /// when no queue is proven there.
    fn queue_required_checks(
        &self,
        repo: &str,
        base_ref: &str,
    ) -> Result<queue_release::QueueChecks, String>;

    /// Latest trusted acknowledgement that the shared label was removed.
    fn blocked_release_at(
        &self,
        repo: &str,
        number: u64,
        comment_count: usize,
    ) -> Option<chrono::DateTime<chrono::Utc>>;

    /// An unreadable dependency still holds the shared blocked label.
    fn blocker_open(&self, repo: &str, blocker: &crate::park_record::BlockerRef) -> bool;

    /// `git -C <root> update-ref <ref> <sha> 2>/dev/null || true`.
    fn repin(&self, ref_name: &str, sha: &str);

    /// `git -C <root> show-ref --verify --quiet refs/heads/<branch>`.
    fn local_branch_exists(&self, branch: &str) -> bool;
}

/// `jq -r '.head.sha // empty'`, as the shell's `$(...)` received it: the
/// string with its trailing newlines gone; empty for a missing, `null` or
/// `false` SHA and for a document that does not parse. Any other JSON value
/// prints as `jq -r` prints it.
#[must_use]
pub fn fresh_head_sha(pr_json: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(pr_json) else {
        return String::new();
    };
    match value.pointer("/head/sha") {
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => {
            String::new()
        }
        Some(serde_json::Value::String(sha)) => sha.trim_end_matches('\n').to_string(),
        Some(other) => other.to_string(),
    }
}

/// `_check_expected_head`'s two lines, or `None` when the pin is satisfied.
#[must_use]
pub fn head_mismatch(pr: &str, expected: &str, actual: &str) -> Option<(String, String)> {
    if expected.is_empty() || actual == expected {
        return None;
    }
    let shown = if actual.is_empty() { "unknown" } else { actual };
    let unreadable = if actual.is_empty() {
        "unreadable"
    } else {
        actual
    };
    Some((
        format!("LOOM-EXPECTED-HEAD-MISMATCH pr={pr} expected={expected} actual={shown}"),
        format!(
            "Merge refused: PR #{pr} head is {unreadable}, not the --expected-head {expected} the \
caller evaluated (#11859). Nothing was merged or written; re-evaluate the current head."
        ),
    ))
}

/// A gate's refusal: the shell's `error` (exit 1), or under `--dry-run` the
/// one warning that reports it and lets the run go on.
pub fn refusal_record(pr: &str, message: String, dry_run: bool) -> Result<Record, Outcome> {
    if dry_run {
        return Ok(Record::Warning(format!("[dry-run] Would BLOCK merge of PR #{pr}: {message}")));
    }
    Err(Outcome::Blocked(message))
}

/// Run the five steps in order. Each record must reach the caller before
/// `emit` returns, so a fallback can see a write claim even if the process
/// stops during the write that follows it. A reporting error stops the run.
///
/// # Errors
///
/// Only a failure to write a record or the terminator.
pub fn run(
    inputs: &Inputs,
    host: &dyn Host,
    mut emit: impl FnMut(Record) -> io::Result<()>,
) -> io::Result<Outcome> {
    let pr = inputs.pr.as_str();
    let dry_run = inputs.dry_run;

    // Also the "before" that the release writes compare against (#18107).
    let pr_json = host.get_pr_nocache(&inputs.repo, pr);
    let mut precondition = fresh_head_sha(&pr_json);
    if precondition.is_empty() {
        precondition = inputs.head_sha.clone();
    }
    if !inputs.expected_head_sha.is_empty() {
        if let Some((plain, stderr)) = head_mismatch(pr, &inputs.expected_head_sha, &precondition) {
            emit(Record::Plain(plain))?;
            emit(Record::StderrError(stderr))?;
            return Ok(Outcome::HeadMismatch);
        }
        precondition = inputs.expected_head_sha.clone();
    }

    if inputs.forge_type == "github" {
        if let (false, Some(release)) = (dry_run, &inputs.hold_release) {
            let at = queue_release::At {
                repo: &inputs.repo,
                pr,
                base_ref: &inputs.base_ref,
                base_sha: &inputs.base_sha,
                release_head: &inputs.head_sha,
                checked_head: &precondition,
            };
            match queue_release::decide_live(
                host,
                &at,
                &inputs.allow_red_required,
                &inputs.allow_missing_required,
            ) {
                queue_release::Decision::NotApplicable => {}
                queue_release::Decision::Blocked(why) => return Ok(Outcome::Blocked(why)),
                queue_release::Decision::Keep(why) => {
                    emit(Record::StderrWarning(queue_release::kept_message(pr, &why)))?;
                    return Ok(Outcome::Hold);
                }
                queue_release::Decision::Record => {
                    if let Some(failed) =
                        write_release(inputs, host, release, &precondition, &pr_json, &mut emit)?
                    {
                        return Ok(failed);
                    }
                    emit(Record::StderrWarning(queue_release::recorded_message(pr)))?;
                    return Ok(Outcome::Hold);
                }
            }
        }
        let (required, runs, statuses) = match host.required_checks(
            &inputs.repo,
            &inputs.base_ref,
            &precondition,
        ) {
            Ok(gate) => gate,
            Err(why) => {
                let message = format!(
                        "Merge blocked: PR #{pr}'s required-context conclusion gate (#10688) could not \
read the forge: {why}. An unreadable gate is not permission to merge; re-run once the forge API \
is healthy."
                    );
                match refusal_record(pr, message, dry_run) {
                    Err(outcome) => return Ok(outcome),
                    Ok(record) => emit(record)?,
                }
                return finish(inputs, host, &precondition, &pr_json, emit);
            }
        };
        for note in required::status_disagreements(pr, &precondition, &required, &runs) {
            host.note(&note);
        }
        match required::assess(
            &required,
            &runs,
            &statuses,
            &inputs.allow_red_required,
            &inputs.allow_missing_required,
        ) {
            Verdict::Clean => {}
            Verdict::Bypassed(bypassed) => {
                // The gate verb posted its audit comment before it answered,
                // so the summary the shell then printed came after the write.
                if !dry_run {
                    emit(Record::BypassComment)?;
                    let body = required::bypass_comment(pr, &precondition, &bypassed);
                    if let Err(e) = host.post_bypass_comment(&inputs.repo, pr, &body) {
                        host.note(&format!(
                            "Warning: could not post the {} audit comment on PR #{pr}: {e}",
                            required::bypass_flags(&bypassed)
                        ));
                    }
                }
                emit(Record::Warning(required::bypass_summary(pr, &bypassed)))?;
            }
            Verdict::Refuse { red, .. } => {
                match refusal_record(pr, required::refusal(pr, &precondition, &red), dry_run) {
                    Err(outcome) => return Ok(outcome),
                    Ok(record) => emit(record)?,
                }
            }
            Verdict::Hold { waiting, .. } => {
                let held = format!(
                    "Merge held: PR #{pr} — {}",
                    required::hold_reason(&precondition, &waiting)
                );
                if dry_run {
                    emit(Record::Warning(format!(
                        "[dry-run] Would HOLD merge of PR #{pr} (exit 5): {held}"
                    )))?;
                } else {
                    emit(Record::StderrWarning(held))?;
                    emit(Record::StderrWarning(EXITING_5.to_string()))?;
                    if inputs.release_hold {
                        emit(Record::StderrWarning(RELEASE_HOLD_KEPT.replace("{pr}", pr)))?;
                    }
                    return Ok(Outcome::Hold);
                }
            }
        }
    }

    finish(inputs, host, &precondition, &pr_json, emit)
}

/// The deferred release writes: the audit comment, then the label. `before` is
/// the PR as read ahead of both. `Some` is the refusal for a write that did not
/// land, or the hold for a PR that changed during the audit POST.
fn write_release(
    inputs: &Inputs,
    host: &dyn Host,
    (operator, body): &(String, String),
    checked_head: &str,
    before: &str,
    emit: &mut impl FnMut(Record) -> io::Result<()>,
) -> io::Result<Option<Outcome>> {
    let pr = inputs.pr.as_str();
    emit(Record::HoldRelease)?;
    if !host.post_hold_release_comment(&inputs.repo, pr, body) {
        return Ok(Some(Outcome::Blocked(format!(
            "--release-hold: could not post the audit comment on PR #{pr}; loom:blocked was NOT \
removed."
        ))));
    }
    if let Err(why) =
        queue_release::unchanged_after_audit(host, &inputs.repo, pr, checked_head, before)
    {
        emit(Record::StderrWarning(queue_release::audit_only_message(pr, &why)))?;
        return Ok(Some(Outcome::Hold));
    }
    if !host.remove_label(&inputs.repo, pr, BLOCKED_LABEL) {
        return Ok(Some(Outcome::Blocked(format!(
            "--release-hold: audit comment posted but could not remove loom:blocked from PR #{pr}; \
remove it and re-run."
        ))));
    }
    emit(Record::Success(format!("Released Champion hold on PR #{pr} as @{operator}")))?;
    Ok(None)
}

/// Steps 4 and 5, then the `--dry-run` summary or the hand-back.
///
/// # Errors
///
/// Only a failure to write a record or the terminator.
fn finish(
    inputs: &Inputs,
    host: &dyn Host,
    precondition: &str,
    before: &str,
    mut emit: impl FnMut(Record) -> io::Result<()>,
) -> io::Result<Outcome> {
    let pr = inputs.pr.as_str();
    if let (false, Some(release)) = (inputs.dry_run, inputs.hold_release.as_ref()) {
        if let Some(failed) = write_release(inputs, host, release, precondition, before, &mut emit)?
        {
            return Ok(failed);
        }
    }

    if !inputs.dry_run && inputs.pin_written && precondition != inputs.head_sha {
        host.repin(&format!("refs/loom/parent/{}", inputs.branch), precondition);
    }

    if inputs.dry_run {
        emit(Record::Info(format!(
            "[dry-run] Would merge PR #{pr} ({}) and delete remote branch '{}'",
            inputs.merge_method, inputs.branch
        )))?;
        if inputs.cleanup_worktree {
            emit(Record::Info("[dry-run] Would clean up local worktree".to_string()))?;
            if host.local_branch_exists(&inputs.branch) {
                emit(Record::Info(format!(
                    "[dry-run] Would delete local branch '{}'",
                    inputs.branch
                )))?;
            }
        } else {
            emit(Record::Info(format!(
                "[dry-run] --no-cleanup-worktree: would leave local worktree and local branch '{}' \
in place",
                inputs.branch
            )))?;
        }
        return Ok(Outcome::DryRun);
    }

    emit(Record::Precondition(precondition.to_string()))?;
    Ok(Outcome::Proceed)
}

#[cfg(test)]
mod tests;
