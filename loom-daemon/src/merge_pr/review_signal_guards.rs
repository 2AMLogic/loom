//! `merge-pr.sh`'s review-signal guards — the ordered sequence between the
//! pre-merge policy guards and `merge.treeChecks` — as one callable Rust
//! orchestrator (#8191 slice, `docs/migration/merge-pr-orchestrator-port.md`).
//!
//! The shell ran three steps here. Each decision was already a `merge-pr`
//! verb; what stayed in bash was the sequencing between them, the forge reads
//! and one forge write each needed, the `--dry-run` rendering, and the
//! exit-code mapping written around each `$(...)` capture. Here [`run`]
//! sequences all three in one process over a pluggable [`Host`], deciding
//! in-process, in the order the script ran them:
//!
//! 1. **`loom:pr` review-signal guard** (#7419, `_check_loom_pr_label`): the
//!    current head must carry `loom:pr`. Absent with `--allow-unapproved` is
//!    an override — a warning, plus an audit comment on a real merge, at most
//!    once per run (#8896). Absent without it refuses. When the label is
//!    present, the advisory `champion:hold-state` staleness warning (#7419
//!    AC 3) reads the trusted PR comments and names a recorded head that is
//!    not the head about to merge.
//! 2. **`--release-hold`** (#13517, `_release_champion_hold`): an operator's
//!    structured release of Champion's human-merge hold. The decision half
//!    only — the audit comment and the `loom:blocked` removal are written by
//!    the script after the required-context gate passes (#14101), so a gate
//!    that holds (exit 5) leaves the hold in place. A release strips
//!    `loom:blocked` from the label set the next guard reads; a refusal
//!    does not.
//! 3. **Verdict-label contradiction guard** (#8112,
//!    `_check_verdict_label_contradiction`): `loom:pr` beside a contradicting
//!    label refuses, with no override. A contradiction that is only
//!    `loom:sequenced` is a hold (exit 7, #11330): the predecessor landing
//!    clears it, so the caller re-queues.
//!
//! The three share one verb because of step 2: `--release-hold` rewrites the
//! label set step 3 reads, so the decision and the strip and the read must
//! happen in one place, in that order.
//!
//! # Wire protocol (`loom-daemon merge-pr review-signal-guards`)
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | every guard passed, was overridden, or only reported under `--dry-run` | zero or more records, then `LOOM-REVIEW-SIGNAL-GUARDS DONE` | `0` |
//! | a guard refused | any prior records, then `LOOM-REVIEW-SIGNAL-GUARDS BLOCK` and the refusal verbatim | `1` |
//! | held by a sequencing order | any prior records, then `LOOM-REVIEW-SIGNAL-GUARDS SEQUENCED-HOLD` | `7` |
//!
//! | record | meaning for the wrapper |
//! |---|---|
//! | `WARNING\t<line>` | one `warning "$text"` call |
//! | `WARNING-LINES\t<n>` followed by `<n>` verbatim lines | ONE `warning` call over the joined text |
//! | `PLAIN\t<line>` | one bare `echo "$text"` (the `LOOM-SEQUENCED-HOLD` line) |
//! | `STDERR-WARNING-LINES\t<n>` followed by `<n>` verbatim lines | ONE `warning "$text" >&2` call |
//! | `OVERRIDE-COMMENT` | `_LOOM_PR_OVERRIDE_COMMENTED=true`: the daemon owns this run's audit comment |
//! | `HOLD-RELEASE-LINES\t<n>\t<operator>` followed by `<n>` verbatim lines | the deferred release: `_HOLD_RELEASE_PENDING=true`, `_HOLD_RELEASE_OP=<operator>`, `_HOLD_RELEASE_COMMENT=<text>` |
//! | `LABELS-LINES\t<n>` followed by `<n>` verbatim lines | `PR_LABELS=<text>`, the label set after the release's strip |
//!
//! Like `pre_merge_guards`, a count announces every multi-line payload, so a
//! line a count covers is never parsed and no forge-controlled label or
//! comment can spell a record or a terminator. The wording the shell used to
//! own — the `[dry-run]` lines, the `Exiting 7` note, the stale-check
//! override note — is emitted here as records, so the wrapper replays output
//! and decides nothing.
//!
//! # Rollout
//!
//! The shell probes `merge-pr --help` for the verb before dispatching and
//! falls back to the retained per-guard functions, unchanged, on a binary
//! that predates it. A dispatched run that ends without a terminator is said
//! out loud and takes the same functions — every read is repeatable, and the
//! one write (the override comment) is claimed by `OVERRIDE-COMMENT` BEFORE
//! it is sent, so the fallback never posts a second: at most one audit
//! comment per run, from either side. A crash between the claim and the post
//! can lose the note, never duplicate it; the warning above it is still the
//! log record, which is the fail-open direction this comment always had.

use super::hold_release::{self, Decision, Freshness, Lineage};
use super::hold_state;
use super::labels;
use super::loom_pr_guard::{self, Verdict};

/// Terminator of a run whose every guard passed (`exit 0`).
pub const DONE: &str = "LOOM-REVIEW-SIGNAL-GUARDS DONE";

/// Terminator introducing a refusal (`exit 1`), followed by the message.
pub const BLOCK: &str = "LOOM-REVIEW-SIGNAL-GUARDS BLOCK";

/// Terminator of a run held by a sequencing order (`exit 7`); no payload.
pub const SEQUENCED_HOLD: &str = "LOOM-REVIEW-SIGNAL-GUARDS SEQUENCED-HOLD";

/// Exit code of a refused merge, the shell's `error`.
pub const EXIT_BLOCKED: i32 = 1;

/// Exit code of a sequencing hold (#11330).
pub const EXIT_SEQUENCED_HOLD: i32 = 7;

/// The forge whose comment listings carry no `author_association`.
pub const GITEA: &str = "gitea";

/// What the shell printed after a sequencing hold's refusal.
pub const EXITING_7: &str = "Exiting 7: held by a sequencing order (#11330); nothing was \
written. Re-queue — never a failure comment.";

/// Everything the three guards read from `merge-pr.sh`'s globals.
#[derive(Debug, Clone)]
pub struct Inputs {
    /// `$REPO_NWO`; also the `LOOM_SEQUENCED_HOLD_REPO` the shell passed, so
    /// empty keeps a sequencing-only contradiction at exit 1.
    pub repo: String,
    /// `$PR_NUMBER`, for the operator-facing text.
    pub pr: String,
    /// `$PR_HEAD_SHA`, the head the labels were read against.
    pub head_sha: String,
    /// `$PR_LABELS`, newline-separated.
    pub labels: String,
    /// The PR's `.base.ref`, or the shell's default-branch fallback.
    pub base_ref: String,
    /// `$FORGE_TYPE` (`github` or `gitea`).
    pub forge_type: String,
    /// `--dry-run`: report would-be outcomes, write nothing.
    pub dry_run: bool,
    /// `--allow-unapproved`: override a missing `loom:pr`.
    pub allow_unapproved: bool,
    /// `--release-hold`: run the hold-release decision.
    pub release_hold: bool,
    /// `--allow-stale-checks`: skip the release's stale-check guard.
    pub allow_stale_checks: bool,
    /// `_LOOM_PR_OVERRIDE_COMMENTED`: this run already posted its override
    /// comment, so the orchestrator must not post another.
    pub override_commented: bool,
}

/// One replayable output record; see the protocol table in the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// One `warning "$text"` call. The text carries no newline.
    Warning(String),
    /// ONE `warning "$text"` call over a multi-line text.
    WarningLines(String),
    /// One bare `echo "$text"`.
    Plain(String),
    /// ONE `warning "$text" >&2` call over a multi-line text.
    StderrWarningLines(String),
    /// The daemon takes this run's `--allow-unapproved` audit comment.
    OverrideComment,
    /// The deferred hold release the shell applies once the required-context
    /// gate passes (#14101): the operator, and the audit-comment body.
    HoldRelease { operator: String, body: String },
    /// The label set after `--release-hold` stripped `loom:blocked`.
    Labels(String),
}

/// Terminal outcome of [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every guard passed, was overridden, or only reported under `--dry-run`.
    Proceed,
    /// A guard refused the merge; the shell calls `error` with the message.
    Blocked(String),
    /// Held by a sequencing order (#11330); the shell exits 7.
    SequencedHold,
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
            Outcome::SequencedHold => EXIT_SEQUENCED_HOLD,
        }
    }

    /// Render the wire protocol consumed by `merge-pr.sh`'s
    /// `_run_review_signal_guards` wrapper.
    #[must_use]
    pub fn render_wire(&self) -> Vec<u8> {
        let mut out = Vec::new();
        fn line(out: &mut Vec<u8>, prefix: &[u8], text: &str) {
            out.extend_from_slice(prefix);
            out.extend_from_slice(text.as_bytes());
            out.push(b'\n');
        }
        /// `head<count><tail>`, then the text verbatim.
        fn announced(out: &mut Vec<u8>, head: &str, tail: &str, text: &str) {
            let count = text.split('\n').count();
            line(out, format!("{head}{count}{tail}").as_bytes(), "");
            out.extend_from_slice(text.as_bytes());
            out.push(b'\n');
        }
        for record in &self.records {
            match record {
                Record::Warning(text) => line(&mut out, b"WARNING\t", text),
                Record::WarningLines(text) => announced(&mut out, "WARNING-LINES\t", "", text),
                Record::Plain(text) => line(&mut out, b"PLAIN\t", text),
                Record::StderrWarningLines(text) => {
                    announced(&mut out, "STDERR-WARNING-LINES\t", "", text)
                }
                Record::OverrideComment => out.extend_from_slice(b"OVERRIDE-COMMENT\n"),
                Record::HoldRelease { operator, body } => {
                    announced(&mut out, "HOLD-RELEASE-LINES\t", &format!("\t{operator}"), body)
                }
                Record::Labels(text) => announced(&mut out, "LABELS-LINES\t", "", text),
            }
        }
        match &self.outcome {
            Outcome::Proceed => out.extend_from_slice(format!("{DONE}\n").as_bytes()),
            Outcome::Blocked(message) => {
                out.extend_from_slice(format!("{BLOCK}\n").as_bytes());
                out.extend_from_slice(message.as_bytes());
                out.push(b'\n');
            }
            Outcome::SequencedHold => {
                out.extend_from_slice(format!("{SEQUENCED_HOLD}\n").as_bytes());
            }
        }
        out
    }
}

/// External effects the three guards need. A refusal is the guard's own
/// answer ([`Outcome::Blocked`]); a host that cannot answer keeps each
/// read's fail direction: an unreadable comment listing is no comments, and
/// an unreadable operator login is the empty login the release decision
/// then refuses on.
pub trait Host {
    /// The PR's trusted-authored comment bodies (#9548), oldest first. On
    /// Gitea the listing carries no authorship, so the live host says so on
    /// stderr and answers nothing, as `_trusted_pr_comments` did.
    fn trusted_comments(&self, repo: &str, pr: &str) -> Vec<String>;

    /// The authenticated forge login (`gh api user`), empty when unreadable.
    fn operator_login(&self) -> String;

    /// The stale-check guard's inputs (#16144), or why they could not be read.
    fn hold_release_freshness(
        &self,
        repo: &str,
        base_ref: &str,
        head_sha: &str,
    ) -> Result<Freshness, String>;

    /// How `head_sha` relates to a head a trusted marker recorded (#16907);
    /// asked only about a recorded head that differs from the current one.
    fn hold_release_lineage(
        &self,
        repo: &str,
        pr: &str,
        recorded: &str,
        head_sha: &str,
        base_ref: &str,
    ) -> Lineage;

    /// Post the `--allow-unapproved` audit comment on the PR; `false` when it
    /// did not land.
    fn post_override_comment(&self, repo: &str, pr: &str, body: &str) -> bool;

    /// The predecessor named by the PR's live trusted `loom:sequence` marker
    /// (display only, on the exit-7 line).
    fn sequenced_after(&self, repo: &str, pr: &str) -> Option<u32>;

    /// The sign-off timestamp on the override comment.
    fn now_timestamp(&self) -> String;
}

/// `printf '%s\n' "$labels" | grep -vx 'loom:blocked' || true`: every line
/// except one that is exactly `loom:blocked`. Whole-line and untrimmed, as
/// `grep -x` was — a label merely containing it stays.
#[must_use]
pub fn without_blocked(labels: &str) -> String {
    labels
        .lines()
        .filter(|line| *line != "loom:blocked")
        .collect::<Vec<_>>()
        .join("\n")
}

/// One `warning` call: the single-line record when the text is one line, the
/// count-announced form when it is not.
fn warn(records: &mut Vec<Record>, text: String) {
    if text.contains('\n') {
        records.push(Record::WarningLines(text));
    } else {
        records.push(Record::Warning(text));
    }
}

/// Run the three guards in the shell's order, stopping at the first refusal
/// or hold.
#[must_use]
pub fn run(inputs: &Inputs, host: &dyn Host) -> RunResult {
    let mut records = Vec::new();
    let mut labels = inputs.labels.clone();
    let pr = inputs.pr.as_str();

    match loom_pr_guard::assess(pr, &labels, &inputs.head_sha, inputs.allow_unapproved) {
        Verdict::Approved => {
            // `$(_trusted_pr_comments …)` strips every trailing newline
            // before the shell tests it for emptiness.
            let comments = host
                .trusted_comments(&inputs.repo, pr)
                .join("\n")
                .trim_end_matches('\n')
                .to_string();
            if !comments.is_empty() {
                if let Some(msg) = hold_state::assess(pr, &comments, &inputs.head_sha) {
                    records.push(Record::Warning(msg));
                }
            }
        }
        Verdict::Overridden(msg) => {
            records.push(Record::Warning(msg));
            if !inputs.dry_run && !inputs.override_commented {
                records.push(Record::OverrideComment);
                let body = loom_pr_guard::override_comment(
                    pr,
                    &inputs.head_sha,
                    &labels,
                    &host.now_timestamp(),
                );
                if !host.post_override_comment(&inputs.repo, pr, &body) {
                    records.push(Record::Warning(format!(
                        "Could not post loom:pr override audit comment on PR #{pr} (merge \
proceeds anyway; the warning above is still the log record)"
                    )));
                }
            }
        }
        Verdict::Blocked(msg) => {
            if inputs.dry_run {
                warn(&mut records, format!("[dry-run] Would BLOCK merge of PR #{pr}: {msg}"));
                return RunResult {
                    records,
                    outcome: Outcome::Proceed,
                };
            }
            return RunResult {
                records,
                outcome: Outcome::Blocked(msg),
            };
        }
    }

    if inputs.release_hold {
        let operator = host.operator_login();
        let listed = host.trusted_comments(&inputs.repo, pr).join("\n");
        // `printf '%s\n' "$cm" | … merge-pr release-hold`: the verb read the
        // stream with that one caller-added newline.
        let comments = format!("{listed}\n");
        let freshness =
            host.hold_release_freshness(&inputs.repo, &inputs.base_ref, &inputs.head_sha);
        let lineage = |recorded: &str| {
            host.hold_release_lineage(
                &inputs.repo,
                pr,
                recorded,
                &inputs.head_sha,
                &inputs.base_ref,
            )
        };
        match hold_release::evaluate(
            pr,
            &labels,
            &comments,
            &inputs.head_sha,
            &operator,
            freshness.as_ref().map_err(String::as_str),
            inputs.allow_stale_checks,
            &lineage,
        ) {
            Decision::Release(body) => {
                if inputs.allow_stale_checks {
                    records.push(Record::Warning(format!(
                        "--allow-stale-checks: PR #{pr} is being released WITHOUT the \
stale-check guard (#16144); the audit comment records the override."
                    )));
                }
                if inputs.dry_run {
                    records.push(Record::Warning(format!(
                        "[dry-run] Would release the Champion hold on PR #{pr} as @{operator} \
(comment + remove loom:blocked), then merge"
                    )));
                } else {
                    // `${out#*$'\n'}` of a `$(...)`: every trailing newline gone.
                    records.push(Record::HoldRelease {
                        operator,
                        body: body.trim_end_matches('\n').to_string(),
                    });
                }
                labels = without_blocked(&labels);
                records.push(Record::Labels(labels.clone()));
            }
            Decision::Refuse(msg) => {
                if inputs.dry_run {
                    warn(&mut records, format!("[dry-run] Would BLOCK merge of PR #{pr}: {msg}"));
                } else {
                    return RunResult {
                        records,
                        outcome: Outcome::Blocked(msg),
                    };
                }
            }
        }
    }

    if let Some(blocker) = labels::contradiction(&labels) {
        let hold = !inputs.repo.is_empty() && labels::sequenced_hold_only(&labels);
        let refusal = labels::message(pr, blocker, &labels, &inputs.head_sha);
        if hold {
            let after = host.sequenced_after(&inputs.repo, pr);
            let line = labels::sequenced_hold_line(pr, after);
            if inputs.dry_run {
                warn(
                    &mut records,
                    format!("[dry-run] Would HOLD merge of PR #{pr} (exit 7): {line}\n{refusal}"),
                );
                return RunResult {
                    records,
                    outcome: Outcome::Proceed,
                };
            }
            records.push(Record::Plain(line));
            records.push(Record::StderrWarningLines(refusal));
            records.push(Record::StderrWarningLines(EXITING_7.to_string()));
            return RunResult {
                records,
                outcome: Outcome::SequencedHold,
            };
        }
        if inputs.dry_run {
            warn(&mut records, format!("[dry-run] Would BLOCK merge of PR #{pr}: {refusal}"));
            return RunResult {
                records,
                outcome: Outcome::Proceed,
            };
        }
        return RunResult {
            records,
            outcome: Outcome::Blocked(refusal),
        };
    }

    RunResult {
        records,
        outcome: Outcome::Proceed,
    }
}

#[cfg(test)]
mod tests;
