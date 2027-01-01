//! `merge-pr.sh`'s pre-merge policy guards — the ordered sequence between the
//! `--expected-head` pin and the `loom:pr` review-signal guard — as one
//! callable Rust orchestrator (#8191 slice,
//! `docs/migration/merge-pr-orchestrator-port.md`).
//!
//! The shell ran three gates here, each a `$(...)` capture of its own
//! `merge-pr` verb with the record replay, the `--dry-run` rendering and the
//! exit-1 mapping written in bash around it. Here [`run`] sequences all three
//! in one process over a pluggable [`Host`], deciding in-process, in the order
//! the script ran them:
//!
//! 1. **Merge-ordering guard** (#3747 item 2 / #7982,
//!    `_check_no_open_stacked_children`): discover open child PRs still
//!    targeting the parent branch, then pin the parent tip to
//!    `refs/loom/parent/<branch>` so the post-merge reconcile can resolve it
//!    after the forge deletes the branch. `--allow-stacked-children` bypasses
//!    the pin with a warning; `--dry-run` reports it and writes nothing. Only
//!    a tip that could not be pinned blocks.
//! 2. **Version policy guard** (#7827/#8284,
//!    `_check_defaults_version_bump_collision`): a feature PR must not
//!    hand-edit a version-bearing value. A confirmed edit blocks; every
//!    guard-internal fault (ancestry unknown, checker exit 2) skips with a
//!    warning, as it always has — CI's `defaults-version-bump-check` job is
//!    the policy's primary enforcement.
//! 3. **Workflow-scope guard** (#10539, `_check_workflow_scope`): a PR that
//!    touches `.github/workflows/` under a token lacking the `workflow` scope
//!    would end in a raw 403; refuse it up front, naming the fix.
//!
//! The `loom:pr` review-signal guard (#7419), `--release-hold`, the
//! verdict-label contradiction (#8112), `merge.treeChecks`, the merge-time
//! head pin and the required-context gate follow in the script and are later
//! slices: `--release-hold` rewrites the label set the contradiction guard
//! reads, so those move together.
//!
//! # Why the three share one verb
//!
//! Their ORDER is a safety property the retained suites used to pin by
//! scanning the script's source for which call appeared first. In one verb
//! the order is the sequence in [`run`], pinned by the recorded host calls in
//! this module's tests and by the differential against the frozen shell
//! (`tests/merge_pr_pre_merge_guards_differential.rs`).
//!
//! # Wire protocol (`loom-daemon merge-pr pre-merge-guards`)
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | every guard passed, was bypassed, or only reported under `--dry-run` | zero or more records, then `LOOM-PRE-MERGE-GUARDS DONE` | `0` |
//! | a guard refused | any prior records, then `LOOM-PRE-MERGE-GUARDS BLOCK` and the refusal verbatim | `1` |
//!
//! | record | meaning for the wrapper |
//! |---|---|
//! | `WARNING\t<line>` | one `warning "$text"` call |
//! | `WARNING-LINES\t<n>` followed by `<n>` verbatim lines | ONE `warning` call over the joined text |
//! | `PIN-WRITTEN` | `STACKED_CHILDREN_PIN_WRITTEN=true` |
//!
//! The two warning shapes are distinct on purpose. The merge-ordering guard's
//! messages end in an indented command block the shell printed from a single
//! `warning "$msg"` call, so one color frame wraps the block; the version
//! policy guard's never did, and printed one `warning` per line. Replaying
//! either in the other's shape would change the operator-visible bytes. The
//! count-prefixed form keeps every record single-line and its payload
//! verbatim, so no forge- or checker-controlled text can forge a record or a
//! sentinel: a sentinel is recognized only before the first `WARNING-LINES`,
//! and the lines a count announces are never parsed.
//!
//! # Rollout
//!
//! The shell probes `merge-pr --help` for the verb before dispatch and falls
//! back to the retained per-guard functions on a binary that predates it, the
//! way `merge-exec` does. Every gate here already failed open on a guard
//! fault, so the verb raises no version floor. The same fallback covers a
//! dispatched run that ends without a terminator: all three guards are
//! read-only or idempotent (the pin names the same SHA), so the shell
//! re-running them settles what the interrupted run left unknown, where a
//! merge request would not be replayable.

use std::path::{Path, PathBuf};

use super::stacked_children::{
    blocked_message, decide, invalid_ref_message, is_stackable_parent_branch, pinned_message,
    Child, Inputs as StackedInputs, Outcome as PinOutcome, PinRefusal,
};
use super::version_policy::{self, Inputs as PolicyInputs, Report, Verdict as PolicyVerdict};

/// Terminator of a run whose every guard passed (`exit 0`).
pub const DONE: &str = "LOOM-PRE-MERGE-GUARDS DONE";

/// Terminator introducing a refusal (`exit 1`), followed by the message.
pub const BLOCK: &str = "LOOM-PRE-MERGE-GUARDS BLOCK";

/// Exit code of a refused merge, the shell's `error`.
pub const EXIT_BLOCKED: i32 = 1;

/// `$FORGE_TYPE` of the only forge with Loom-style stacked children and
/// `workflow` token scopes; the other two guards skip elsewhere.
pub const GITHUB: &str = "github";

/// Everything the three guards read from `merge-pr.sh`'s globals.
#[derive(Debug, Clone)]
pub struct Inputs {
    /// `$REPO_NWO`, for the live child query and the changed-file read.
    pub repo: String,
    /// `$PR_NUMBER`, for the operator-facing text.
    pub pr: String,
    /// `$PR_BRANCH`, the parent branch children target.
    pub branch: String,
    /// `$PR_HEAD_SHA`, the tip to pin.
    pub head_sha: String,
    /// `$REPO_ROOT`, the checkout the pin and the version-policy diff use.
    pub repo_root: PathBuf,
    /// `$DEFAULT_BRANCH_NAME`; empty skips the version policy guard.
    pub default_branch: String,
    /// `$FORGE_TYPE` (`github` or `gitea`).
    pub forge_type: String,
    /// `--dry-run`: report would-be outcomes, write no ref.
    pub dry_run: bool,
    /// `--allow-stacked-children`: warn and proceed without pinning.
    pub allow_stacked_children: bool,
}

/// One replayable output record; see the protocol table in the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// One `warning "$text"` call. The text carries no newline.
    Warning(String),
    /// ONE `warning "$text"` call over a multi-line text.
    WarningLines(String),
    /// The parent tip was pinned: `STACKED_CHILDREN_PIN_WRITTEN=true`.
    PinWritten,
}

/// Terminal outcome of [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every guard passed, was bypassed, or only reported under `--dry-run`.
    Proceed,
    /// A guard refused the merge; the shell calls `error` with the message.
    Blocked(String),
}

/// The records emitted before the terminal outcome, and the outcome itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub records: Vec<Record>,
    pub outcome: Outcome,
}

impl RunResult {
    /// Exit code matching `merge-pr.sh`'s exit-code contract.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self.outcome {
            Outcome::Proceed => 0,
            Outcome::Blocked(_) => EXIT_BLOCKED,
        }
    }

    /// Render the wire protocol consumed by `merge-pr.sh`'s
    /// `_run_pre_merge_guards` wrapper.
    #[must_use]
    pub fn render_wire(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for record in &self.records {
            match record {
                Record::Warning(text) => {
                    out.extend_from_slice(b"WARNING\t");
                    out.extend_from_slice(text.as_bytes());
                    out.push(b'\n');
                }
                Record::WarningLines(text) => {
                    out.extend_from_slice(
                        format!("WARNING-LINES\t{}\n", text.split('\n').count()).as_bytes(),
                    );
                    out.extend_from_slice(text.as_bytes());
                    out.push(b'\n');
                }
                Record::PinWritten => out.extend_from_slice(b"PIN-WRITTEN\n"),
            }
        }
        match &self.outcome {
            Outcome::Proceed => out.extend_from_slice(format!("{DONE}\n").as_bytes()),
            Outcome::Blocked(message) => {
                out.extend_from_slice(format!("{BLOCK}\n").as_bytes());
                out.extend_from_slice(message.as_bytes());
                out.push(b'\n');
            }
        }
        out
    }
}

/// External effects the three guards need. A refusal from a guard is the
/// guard's own answer ([`Blocked`](Outcome::Blocked)); a host that cannot
/// answer is the host's business, and each guard's fail-open direction is
/// preserved by the live host answering "nothing found".
pub trait Host {
    /// The open child PRs targeting `branch`, from a live forge query.
    fn open_children(&self, repo: &str, branch: &str) -> Vec<Child>;

    /// Pin `branch`'s tip to `head_sha` under `refs/loom/parent/`.
    fn pin_parent_tip(
        &self,
        repo_root: &Path,
        branch: &str,
        head_sha: &str,
    ) -> Result<(), PinRefusal>;

    /// The version-policy checker's report.
    fn version_policy(&self, inputs: &PolicyInputs<'_>) -> Report;

    /// The workflow-scope refusal for `pr`, or `None` when the guard proceeds.
    fn workflow_scope_block(&self, repo: &str, pr: &str) -> Option<String>;
}

fn warning(text: &str) -> Record {
    if text.contains('\n') {
        Record::WarningLines(text.to_string())
    } else {
        Record::Warning(text.to_string())
    }
}

/// Run the three guards in the shell's order, stopping at the first refusal.
#[must_use]
pub fn run(inputs: &Inputs, host: &dyn Host) -> RunResult {
    let mut records = Vec::new();
    let refused = batch_candidate(inputs, &mut records)
        .and_then(|()| stacked_children(inputs, host, &mut records))
        .and_then(|()| version_policy(inputs, host, &mut records))
        .and_then(|()| workflow_scope(inputs, host, &mut records));
    RunResult {
        records,
        outcome: refused.map_or_else(Outcome::Blocked, |()| Outcome::Proceed),
    }
}

/// The refusal for a merge-batch candidate (#17954, ADR-0029 §§1 and 7).
#[must_use]
pub fn batch_candidate_message(pr: &str, branch: &str) -> String {
    format!(
        "Merge blocked: PR #{pr} is a merge-batch candidate (head branch `{branch}`). A \
         candidate never merges as an ordinary PR, approved and green or not: it lands only \
         through the batch landing gate, which re-checks every member immediately before the \
         merge (ADR-0029). There is no override flag."
    )
}

/// A merge-batch candidate is not an ordinary PR (#17954). The answer comes
/// from the head branch alone, so it is the same after any restart and costs
/// no forge call. It runs first: no later guard may write for a candidate.
fn batch_candidate(inputs: &Inputs, records: &mut Vec<Record>) -> Result<(), String> {
    if !super::batch::is_candidate_branch(&inputs.branch) {
        return Ok(());
    }
    let message = batch_candidate_message(&inputs.pr, &inputs.branch);
    if inputs.dry_run {
        records.push(Record::Warning(format!("[dry-run] Would BLOCK: {message}")));
        return Ok(());
    }
    Err(message)
}

fn stacked_children(
    inputs: &Inputs,
    host: &dyn Host,
    records: &mut Vec<Record>,
) -> Result<(), String> {
    // Only GitHub has Loom-style stacked children; the branch-shape gate
    // comes first so a non-issue parent branch costs no forge call, as before.
    if inputs.forge_type != GITHUB {
        return Ok(());
    }
    let children = if is_stackable_parent_branch(&inputs.branch) {
        host.open_children(&inputs.repo, &inputs.branch)
    } else {
        Vec::new()
    };
    let guard = StackedInputs {
        pr_number: &inputs.pr,
        branch: &inputs.branch,
        head_sha: &inputs.head_sha,
        children: &children,
        allow_stacked_children: inputs.allow_stacked_children,
        dry_run: inputs.dry_run,
    };
    match decide(&guard) {
        PinOutcome::Skip => {}
        PinOutcome::Bypass(msg) | PinOutcome::DryRun(msg) => records.push(warning(&msg)),
        PinOutcome::NeedsPin => {
            match host.pin_parent_tip(&inputs.repo_root, &inputs.branch, &inputs.head_sha) {
                Ok(()) => {
                    records.push(Record::PinWritten);
                    records.push(warning(&pinned_message(&guard)));
                }
                // #9106/#9479: an unsafe ref operand gets its own text, and
                // like every refusal here it takes the BLOCK channel even
                // under --dry-run — the name was never handed to git, so
                // there is no outcome to preview.
                Err(PinRefusal::InvalidRef(e)) => return Err(invalid_ref_message(&inputs.pr, &e)),
                Err(_) => return Err(blocked_message(&guard)),
            }
        }
    }
    Ok(())
}

fn version_policy(
    inputs: &Inputs,
    host: &dyn Host,
    records: &mut Vec<Record>,
) -> Result<(), String> {
    let report = host.version_policy(&PolicyInputs {
        repo_root: &inputs.repo_root,
        default_branch: &inputs.default_branch,
        branch: &inputs.branch,
        head_sha: &inputs.head_sha,
        pr_number: &inputs.pr,
        dry_run: inputs.dry_run,
    });
    // One `warning` per line, exactly as the shell replayed the verb's
    // `WARNING` records.
    for w in &report.warnings {
        for line in w.split('\n') {
            records.push(Record::Warning(line.to_string()));
        }
    }
    match report.verdict {
        PolicyVerdict::Pass => Ok(()),
        PolicyVerdict::Block(msg) => Err(msg),
        PolicyVerdict::InvalidRef(e) => Err(version_policy::invalid_ref_message(&inputs.pr, &e)),
    }
}

fn workflow_scope(
    inputs: &Inputs,
    host: &dyn Host,
    records: &mut Vec<Record>,
) -> Result<(), String> {
    if inputs.forge_type != GITHUB {
        return Ok(());
    }
    let Some(message) = host.workflow_scope_block(&inputs.repo, &inputs.pr) else {
        return Ok(());
    };
    if inputs.dry_run {
        records.push(warning(&format!("[dry-run] Would BLOCK: {message}")));
        return Ok(());
    }
    Err(message)
}

#[cfg(test)]
mod tests;
