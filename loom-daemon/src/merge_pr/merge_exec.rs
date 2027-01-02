//! `merge-pr.sh`'s synchronous merge-retry loop and post-merge verification,
//! as one callable Rust orchestrator (#8191 slice,
//! `docs/migration/merge-pr-orchestrator-port.md`).
//!
//! Previously `merge-pr.sh` sequenced `forge_merge_pr`, the race-condition
//! `.merged` recheck, `merge-pr classify-response`, the #5579/#5714
//! `head-mismatch` current-head recheck and exit-3 diagnostic, the #12063
//! slice 2 required-status-check exit-5 hold, `merge-pr merge-route` (HTTP 405
//! await + recheck, stale-base retry with exponential backoff, terminal
//! refusal), and the #3547 two-attempt post-merge verification in ~90 lines of
//! bash.
//!
//! Here [`execute`] runs the entire merge-and-verify loop in one process over
//! a pluggable [`Host`], calling [`super::response::classify`] and
//! [`super::merge_route::decide`] directly in-process:
//!
//! - `loom-daemon merge-pr merge-exec` binds [`SystemHost`], which shells to
//!   `lib/forge-helpers.sh` for `forge_merge_pr` (preserving both GitHub's
//!   #6752 permission-escalation ladder + #9548 write-scope vet and Gitea's
//!   `head_commit_id` POST) and `forge_get_pr_nocache` (preserving `gh-cached
//!   --no-cache` vs plain `gh`, #3547, and Gitea).
//! - Future in-process callers (the full Rust `merge-pr` driver and `loom-tools`
//!   session-mode work in #14463) can call [`execute`] directly with any
//!   [`Host`] implementation without spawning a subprocess.
//!
//! # Wire protocol (`loom-daemon merge-pr merge-exec`)
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | merged & verified | zero or more single-line `LEVEL\tmsg` records (`INFO`, `WARNING`, `SUCCESS`, `MERGED_AT`), then `LOOM-MERGE-EXEC DONE` | `0` |
//! | terminal refusal or verify failure | any prior `LEVEL\tmsg` records, then `LOOM-MERGE-EXEC FAIL\n` followed by verbatim failure bytes | `1` |
//! | head moved (#5579/#5714) | any prior `LEVEL\tmsg` records, then `LOOM-MERGE-EXEC HEAD-MOVED\|<stale>\|<current>\n` followed by verbatim `PR #<N>: <response>` bytes | `3` |
//! | required status check hold (#12063) | any prior `LEVEL\tmsg` records, then `LOOM-MERGE-EXEC HOLD\n` followed by verbatim hold warning | `5` |
//! | retry needs fresh merge tree checks (#18111) | `LOOM-MERGE-EXEC HOLD` and the re-run instruction | `5` |
//! | strict-base update (#17231) | same wire shape as the hold above; the payload is the recovery warning | `5` |
//! | helper error | prior records, then `LOOM-MERGE-EXEC HELPER-ERROR\|<code>\n` and the diagnostic | helper exit |
//!
//! Every pre-sentinel record is a fixed template we control (never echoing raw
//! forge response bytes), so the first `LOOM-MERGE-EXEC ` line is unforgeable
//! even when a forge error body contains the literal string
//! `LOOM-MERGE-EXEC DONE`. The shell probes the verb before dispatch. After
//! dispatch, an exit without a matching sentinel leaves the outcome unknown.
//!
//! # The strict-base arm (#17231)
//!
//! A required-check refusal on a head the forge reports BEHIND its base is a
//! strict base refusing an out-of-date branch, not a pending check:
//! [`super::response::classify_with_state`] names it
//! [`super::response::MergeResponseKind::StrictBaseStale`] and the loop
//! handles it in `strict_base::recover` with one
//! pinned branch update, a bounded re-read of the head, then the `HOLD`
//! sentinel and exit 5, so the new head's CI runs. The wording lives with the
//! recovery. A refused update triggers a fresh head read for exit 3 (moved)
//! or exit 1 (failure). Installed helpers without pinned-update support
//! keep the hold and report how to enable recovery.
//!
//! # Pattern fidelity (`[Rr]equired status check`)
//!
//! The retired shell tested `[[ "$MERGE_RESPONSE" =~ [Rr]equired\ status\ check ]]`:
//! - **Line-orientation**: the literal contains no newline, so per-line and
//!   whole-buffer scans agree.
//! - **Locale / ASCII-vs-Unicode**: pure ASCII (`b'R'` or `b'r'` followed by
//!   exact lowercase `b"equired status check"`), no Unicode folding.
//! - **Byte-orientation**: scans `&[u8]` directly so non-UTF-8 forge responses
//!   never fail decoding.
//! - **Precedence**: evaluated after `HeadMismatch` and before `merge-route`
//!   (`Await` / `Sync` / `Fail`), matching `merge-pr.sh` verbatim.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::Value;

use super::merge_route::{self, Route};
use super::response;
use super::strict_base;
use crate::fleet_dispatch::write_budget::Class;
use crate::fleet_dispatch::write_permit::{self, Answer, Settled};

pub use super::response::is_required_status_check_response;

/// Sentinel line ending a confirmed merge (`exit 0`).
pub const SENTINEL_DONE: &str = "LOOM-MERGE-EXEC DONE";

/// Sentinel line introducing a verbatim terminal failure payload (`exit 1`).
pub const SENTINEL_FAIL: &str = "LOOM-MERGE-EXEC FAIL";

/// Sentinel prefix introducing a head-moved diagnostic (`exit 3`):
/// `LOOM-MERGE-EXEC HEAD-MOVED|<stale_sha>|<current_sha>`.
pub const SENTINEL_HEAD_MOVED_PREFIX: &str = "LOOM-MERGE-EXEC HEAD-MOVED|";

/// Sentinel line introducing a required-status-check hold warning (`exit 5`),
/// or the strict-base update's hold warning (also `exit 5`, #17231).
pub const SENTINEL_HOLD: &str = "LOOM-MERGE-EXEC HOLD";

/// Exit code for a moved PR head (#5579).
pub const EXIT_HEAD_MOVED: i32 = 3;

/// Exit code for a required-status-check hold (#12063 slice 2), and for the
/// strict-base update that follows one on a strict base (#17231): nothing
/// merged, re-queue for the new head's checks.
pub const EXIT_REQUIRED_CHECK_HOLD: i32 = 5;

/// Default retry budget (`MAX_MERGE_RETRIES=3`).
pub const DEFAULT_MAX_RETRIES: i64 = 3;

/// Default initial stale-base retry delay in seconds (`MERGE_RETRY_DELAY=5`).
pub const DEFAULT_INITIAL_DELAY_SECS: i64 = 5;

/// Default post-merge verification retry delay in seconds (`sleep 2`, #3547).
pub const DEFAULT_VERIFY_RETRY_DELAY_SECS: i64 = 2;

/// One single-line replayable output record: `(LEVEL, text)`.
pub type Record = (String, String);

/// Result of one `forge_merge_pr` call (`2>&1`, trailing `\n` stripped as in
/// bash command substitution `$(...)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCallResult {
    pub success: bool,
    pub response: Vec<u8>,
}

/// Inputs to [`execute`].
#[derive(Debug, Clone)]
pub struct Inputs {
    pub repo: String,
    pub pr_number: String,
    pub precondition_sha: String,
    /// Base ref and commit used by the protected-file gate.
    pub checked_base: Option<(String, String)>,
    /// A retry requires a fresh pass through the configured merge tree checks.
    pub tree_checks_declared: bool,
    pub merge_method: String,
    pub max_retries: i64,
    pub initial_delay_secs: i64,
    /// Optional override for `Route::Await`'s `sleep` duration (default `None`
    /// uses `merge_route::AWAIT_SECS` = 5s).
    pub await_delay_secs: Option<i64>,
    pub verify_retry_delay_secs: i64,
}

impl Inputs {
    /// Production defaults matching `merge-pr.sh`.
    #[must_use]
    pub fn new(
        repo: impl Into<String>,
        pr_number: impl Into<String>,
        precondition_sha: impl Into<String>,
        merge_method: impl Into<String>,
    ) -> Self {
        Self {
            repo: repo.into(),
            pr_number: pr_number.into(),
            precondition_sha: precondition_sha.into(),
            checked_base: None,
            tree_checks_declared: false,
            merge_method: merge_method.into(),
            max_retries: DEFAULT_MAX_RETRIES,
            initial_delay_secs: DEFAULT_INITIAL_DELAY_SECS,
            await_delay_secs: None,
            verify_retry_delay_secs: DEFAULT_VERIFY_RETRY_DELAY_SECS,
        }
    }
}

/// Terminal outcome of [`execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Exit 0: PR merged and verified via uncached PR read.
    Merged {
        /// `.merged_at // empty` from the verifying PR read (single-line).
        merged_at: String,
    },
    /// Exit 1: terminal merge refusal or post-merge verification failure.
    Failed { message: Vec<u8> },
    /// Exit 3: PR head moved past `precondition_sha` (#5579/#5714).
    HeadMoved {
        stale_sha: String,
        current_sha: String,
        /// `PR #<N>: <response>` (verbatim bytes).
        message: Vec<u8>,
    },
    /// Exit 5: re-evaluate base-dependent checks against the live comparison.
    ComparisonChanged { warning: Vec<u8> },
    /// Exit 5: forge refused due to a required status check (#12063 slice 2).
    HeldRequiredCheck { warning: Vec<u8> },
    /// Exit 5 (#17231): a strict base refused a BEHIND head and the forge
    /// accepted ONE update of the branch. Nothing merged; the head has (or is
    /// about to have) moved to the update's merge commit, so the caller
    /// re-queues and the new head's CI runs.
    StrictBaseUpdated { warning: Vec<u8> },
    /// Exit 5 (#17578): the captain's content-creation budget said to wait
    /// for the merge's permit. Nothing was written; re-queue for a later
    /// pass, like a required-check hold.
    WriteDeferred { warning: Vec<u8> },
    /// The shell would have stopped on a helper error under `set -e`.
    HelperError(HelperError),
}

/// Status and stderr of a failed merge-state read or diagnostic formatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperError {
    pub code: i32,
    pub message: Vec<u8>,
}

/// Records emitted before the terminal outcome plus the outcome itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionResult {
    pub records: Vec<Record>,
    pub outcome: Outcome,
}

impl ExecutionResult {
    /// Exit code matching `merge-pr.sh`'s exit-code contract.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self.outcome {
            Outcome::Merged { .. } => 0,
            Outcome::Failed { .. } => 1,
            Outcome::HelperError(ref err) => err.code,
            Outcome::HeadMoved { .. } => EXIT_HEAD_MOVED,
            Outcome::HeldRequiredCheck { .. }
            | Outcome::StrictBaseUpdated { .. }
            | Outcome::ComparisonChanged { .. }
            | Outcome::WriteDeferred { .. } => EXIT_REQUIRED_CHECK_HOLD,
        }
    }

    /// Render the wire protocol consumed by `merge-pr.sh`'s
    /// `_execute_merge_and_verify` wrapper.
    #[must_use]
    pub fn render_wire(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (level, text) in &self.records {
            out.extend_from_slice(level.as_bytes());
            out.push(b'\t');
            out.extend_from_slice(text.as_bytes());
            out.push(b'\n');
        }
        match &self.outcome {
            Outcome::Merged { .. } => {
                out.extend_from_slice(SENTINEL_DONE.as_bytes());
                out.push(b'\n');
            }
            Outcome::Failed { message } => {
                out.extend_from_slice(SENTINEL_FAIL.as_bytes());
                out.push(b'\n');
                out.extend_from_slice(message);
                out.push(b'\n');
            }
            Outcome::HeadMoved {
                stale_sha,
                current_sha,
                message,
            } => {
                let stale = sanitize_single_line(stale_sha).replace('|', "");
                let curr = sanitize_single_line(current_sha).replace('|', "");
                out.extend_from_slice(
                    format!("{SENTINEL_HEAD_MOVED_PREFIX}{stale}|{curr}\n").as_bytes(),
                );
                out.extend_from_slice(message);
                out.push(b'\n');
            }
            Outcome::HeldRequiredCheck { warning }
            | Outcome::StrictBaseUpdated { warning }
            | Outcome::ComparisonChanged { warning }
            | Outcome::WriteDeferred { warning } => {
                out.extend_from_slice(SENTINEL_HOLD.as_bytes());
                out.push(b'\n');
                out.extend_from_slice(warning);
                out.push(b'\n');
            }
            Outcome::HelperError(err) => {
                out.extend_from_slice(
                    format!("LOOM-MERGE-EXEC HELPER-ERROR|{}\n", err.code).as_bytes(),
                );
                out.extend_from_slice(&err.message);
            }
        }
        out
    }
}

/// A pinned branch update could not be performed.
pub enum UpdateBranchError {
    MissingPinnedHelper,
    Failed(Vec<u8>),
}

/// External side effects performed by [`execute`].
pub trait Host {
    /// Issue the forge merge request and enforce the tree-check requirement on credential retries.
    fn merge_pr(&self, inputs: &Inputs) -> MergeCallResult;

    /// Fresh uncached PR read (`forge_get_pr_nocache ... 2>/dev/null || echo '{}'`).
    fn get_pr_nocache(&self, repo: &str, pr_number: &str) -> String;

    /// Update the PR through its base repository. Authorize the head repository
    /// that owns the branch and pin the write to the gated SHA.
    fn update_branch(
        &self,
        repo: &str,
        pr_number: &str,
        head_repo: &str,
        expected_head_sha: &str,
    ) -> Result<(), UpdateBranchError>;

    /// Sleep for `secs` seconds.
    fn sleep_secs(&self, secs: u64);

    /// Ask the captain for the merge's content-creation permit (#17578):
    /// a merge is paced with the verdicts, the last to wait. `None` — the
    /// default, and every test host — asks nothing and paces nothing;
    /// [`SystemHost`] asks the fleet captain and answers the grant.
    fn write_permit(&self) -> Option<write_permit::Answer> {
        None
    }

    /// Answer a permit [`Host::write_permit`] granted once the merge attempt
    /// is over: it landed, or GitHub refused it as content creation (the
    /// fleet hold arms).
    fn settle_write_permit(&self, _permit: &write_permit::Permit, _settled: write_permit::Settled) {
    }
}

fn rec(level: &str, text: impl Into<String>) -> Record {
    (level.to_string(), text.into())
}

fn sanitize_single_line(s: &str) -> String {
    s.chars().filter(|&c| c != '\n' && c != '\r').collect()
}

impl From<io::Error> for HelperError {
    fn from(err: io::Error) -> Self {
        Self {
            code: 1,
            message: format!("Merge helper failed: {err}\n").into_bytes(),
        }
    }
}

// Feed the read-only text filter over stdin. A filter can reject malformed
// input before consuming it or fill its output pipe before finishing its read.
fn run_filter(cmd: &mut Command, input: &[u8]) -> Result<Vec<u8>, HelperError> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let output = std::thread::scope(|scope| -> io::Result<Output> {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        let written = writer.join().expect("stdin writer");
        if output.status.success() {
            written?;
        }
        Ok(output)
    })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(HelperError {
            code: output.status.code().unwrap_or(1),
            message: output.stderr,
        })
    }
}

/// Read the usual single forge object in-process. For other input, let the
/// installed jq interpret its stream and preserve its exact error/status.
/// jq versions differ on the exit code for malformed JSON.
pub fn json_is_merged(raw: &str) -> Result<bool, HelperError> {
    if let Ok(Value::Object(obj)) = serde_json::from_str(raw) {
        return Ok(match obj.get("merged") {
            Some(Value::Bool(true)) => true,
            Some(Value::String(s)) => s.trim_end_matches('\n') == "true",
            _ => false,
        });
    }
    let output = run_filter(
        Command::new("jq").args(["-r", ".merged // false"]),
        format!("{raw}\n").as_bytes(),
    )?;
    Ok(output.strip_suffix(b"\n") == Some(b"true"))
}

/// `${response:0:300}` — the forge's refusal, quoted up to 300 characters.
///
/// Bash substrings count bytes in C and characters in a multibyte locale.
/// A C-locale cut can split a code point, so the wire payload stays bytes.
pub(crate) fn response_snippet(response: &[u8]) -> Result<Vec<u8>, HelperError> {
    if response.len() <= 300 || response.is_ascii() {
        return Ok(response[..response.len().min(300)].to_vec());
    }
    run_filter(
        Command::new("bash").args([
            "-c",
            r#"IFS= read -r -d '' response || :; printf '%s' "${response:0:300}""#,
        ]),
        response,
    )
}

fn hold_warning(pr: &str, response: &[u8]) -> Result<Vec<u8>, HelperError> {
    let mut warning =
        format!("Merge held: PR #{pr} has a required status check the forge has not accepted: ")
            .into_bytes();
    warning.extend(response_snippet(response)?);
    Ok(warning)
}

/// Matches `jq -r '.head.sha // empty'`.
#[must_use]
pub fn json_head_sha(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    match v.pointer("/head/sha") {
        Some(Value::String(s)) => sanitize_single_line(s),
        _ => String::new(),
    }
}

/// Matches `jq -r '.merged_at // empty'`.
#[must_use]
pub fn json_merged_at(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    match v.get("merged_at") {
        Some(Value::String(s)) => sanitize_single_line(s),
        _ => String::new(),
    }
}

pub(super) fn head_moved(inputs: &Inputs, current_sha: String, diagnostic: &[u8]) -> Outcome {
    let mut message = format!("PR #{}: ", inputs.pr_number).into_bytes();
    message.extend_from_slice(diagnostic);
    Outcome::HeadMoved {
        stale_sha: inputs.precondition_sha.clone(),
        current_sha,
        message,
    }
}

fn to_route_kind(kind: response::MergeResponseKind) -> merge_route::Kind {
    match kind {
        response::MergeResponseKind::MergeInProgress => merge_route::Kind::MergeInProgress,
        response::MergeResponseKind::HeadMismatch => merge_route::Kind::HeadMismatch,
        response::MergeResponseKind::BaseModified => merge_route::Kind::BaseModified,
        // The loop answers both of these before any route; should one ever
        // fall through, `Other` is the terminal refusal — never a retry.
        response::MergeResponseKind::StrictBaseStale | response::MergeResponseKind::Other => {
            merge_route::Kind::Other
        }
    }
}

/// Execute the merge-retry loop and two-attempt post-merge verification.
#[must_use]
pub fn execute(inputs: &Inputs, host: &dyn Host) -> ExecutionResult {
    let mut records = Vec::new();
    let outcome = merge_and_verify(inputs, host, &mut records).unwrap_or_else(Outcome::HelperError);
    ExecutionResult { records, outcome }
}

fn merge_and_verify(
    inputs: &Inputs,
    host: &dyn Host,
    records: &mut Vec<Record>,
) -> Result<Outcome, HelperError> {
    // #17578: the merge asks the captain for its permit before the first
    // forge write. Held, nothing is written and the caller re-queues (exit 5).
    let gate = host.write_permit();
    if let Some((reason, retry_after_s)) = gate.as_ref().and_then(Answer::wait) {
        return Ok(Outcome::WriteDeferred {
            warning: format!(
                "Merge held: PR #{} — the captain said to wait for the writer's content-creation \
                 permit ({reason}{}). Nothing was written.",
                inputs.pr_number,
                retry_after_s.map_or_else(String::new, |s| format!("; retry after {s}s"))
            )
            .into_bytes(),
        });
    }
    let mut blocked: Option<Option<u64>> = None;
    let outcome = merge_and_verify_loop(inputs, host, records, &mut blocked);
    if let (Some(permit), Ok(outcome)) = (gate.as_ref().and_then(Answer::permit), outcome.as_ref())
    {
        let settled = match (&outcome, blocked) {
            (Outcome::Merged { .. }, _) | (_, None) => Settled::Landed,
            (_, Some(retry_after_s)) => Settled::Blocked { retry_after_s },
        };
        host.settle_write_permit(permit, settled);
    }
    outcome
}

fn merge_and_verify_loop(
    inputs: &Inputs,
    host: &dyn Host,
    records: &mut Vec<Record>,
    blocked: &mut Option<Option<u64>>,
) -> Result<Outcome, HelperError> {
    let mut delay = inputs.initial_delay_secs;

    for attempt in 1..=inputs.max_retries {
        if let Some((base_ref, base_sha)) = &inputs.checked_base {
            let live = host.get_pr_nocache(&inputs.repo, &inputs.pr_number);
            let pr: Value = serde_json::from_str(&live).unwrap_or_default();
            if pr.pointer("/base/ref").and_then(Value::as_str) != Some(base_ref)
                || pr.pointer("/base/sha").and_then(Value::as_str) != Some(base_sha)
            {
                return Ok(Outcome::ComparisonChanged {
                    warning: format!("PR #{}'s checked base changed or could not be read. Recheck protected files next pass.", inputs.pr_number).into_bytes(),
                });
            }
        }
        let call = host.merge_pr(inputs);
        if call.success {
            break;
        }
        // #17575: GitHub's content-creation block on a granted merge is
        // reported to the captain (the fleet hold arms), with its Retry-After.
        if let Some(block) = crate::writer_limit::ContentBlock::classify(
            crate::writer_limit::WriterStage::LeasePost,
            &String::from_utf8_lossy(&call.response),
        ) {
            *blocked = Some(block.retry_after_s);
        }

        // Check if it merged despite error (race condition).
        let recheck_json = host.get_pr_nocache(&inputs.repo, &inputs.pr_number);
        if json_is_merged(&recheck_json)? {
            records.push(rec("WARNING", "Merge reported error but PR is merged (race condition)"));
            break;
        }

        // Classify in-process (ordered match: MergeInProgress > HeadMismatch > BaseModified > Other),
        // plus the live merge state from the read above for the one route that needs it (#17231).
        let pr: Value = serde_json::from_str(&recheck_json).unwrap_or_default();
        let kind =
            response::classify_with_state(&call.response, response::MergeState::from_pr(&pr));

        // Head-SHA mismatch (#5579/#5714): never retry; re-read current head SHA and exit 3.
        if kind == response::MergeResponseKind::HeadMismatch {
            let current_sha = json_head_sha(&host.get_pr_nocache(&inputs.repo, &inputs.pr_number));
            return Ok(head_moved(inputs, current_sha, &call.response));
        }

        if kind == response::MergeResponseKind::StrictBaseStale {
            return Ok(strict_base::recover(inputs, host, &pr, &call.response));
        }

        // Required status check hold (#12063 slice 2): exit 5, re-queue later.
        if is_required_status_check_response(&call.response) {
            return Ok(Outcome::HeldRequiredCheck {
                warning: hold_warning(&inputs.pr_number, &call.response)?,
            });
        }

        if inputs.tree_checks_declared && kind == response::MergeResponseKind::BaseModified {
            return Ok(tree_check_retry(inputs));
        }

        // Remaining routes: HTTP 405 await, stale-base retry with backoff, or terminal refusal.
        let route = merge_route::decide(&merge_route::Inputs {
            kind: to_route_kind(kind),
            pr: &inputs.pr_number,
            attempt,
            max: inputs.max_retries,
            delay,
            response: &call.response,
        });
        match route {
            Route::Await {
                sleep,
                before,
                merged,
                pending,
            } => {
                records.push(rec("INFO", before));
                let wait = inputs.await_delay_secs.unwrap_or(sleep);
                if wait > 0 {
                    host.sleep_secs(wait as u64);
                }
                let recheck_json = host.get_pr_nocache(&inputs.repo, &inputs.pr_number);
                if json_is_merged(&recheck_json)? {
                    records.push(rec("SUCCESS", merged));
                    break;
                }
                if inputs.tree_checks_declared {
                    return Ok(tree_check_retry(inputs));
                }
                records.push(rec("WARNING", pending));
            }
            Route::Sync {
                sleep,
                next_delay,
                before,
            } => {
                records.push(rec("INFO", before));
                if sleep > 0 {
                    host.sleep_secs(sleep as u64);
                }
                delay = next_delay;
            }
            Route::Fail { message } => {
                return Ok(Outcome::Failed { message });
            }
        }
    }

    // Verify merge (with one retry after 2s on transient API error, #3547).
    let mut verify_json = host.get_pr_nocache(&inputs.repo, &inputs.pr_number);
    if !json_is_merged(&verify_json)? {
        if inputs.verify_retry_delay_secs > 0 {
            host.sleep_secs(inputs.verify_retry_delay_secs as u64);
        }
        verify_json = host.get_pr_nocache(&inputs.repo, &inputs.pr_number);
        if !json_is_merged(&verify_json)? {
            return Ok(Outcome::Failed {
                message: format!(
                    "Merge API call returned but PR #{} is not merged",
                    inputs.pr_number
                )
                .into_bytes(),
            });
        }
    }

    let merged_at = json_merged_at(&verify_json);
    if !merged_at.is_empty() {
        records.push(rec("MERGED_AT", &merged_at));
    }
    records.push(rec("SUCCESS", format!("PR #{} merged successfully", inputs.pr_number)));
    Ok(Outcome::Merged { merged_at })
}

fn tree_check_retry(inputs: &Inputs) -> Outcome {
    Outcome::ComparisonChanged {
        warning: format!(
            "PR #{}: Re-run merge-pr.sh to check the current merge tree before retrying.",
            inputs.pr_number
        )
        .into_bytes(),
    }
}

/// Live host delegating forge I/O to `lib/forge-helpers.sh` so GitHub's #6752
/// permission ladder / #9548 write-scope vet, `gh-cached --no-cache` (#3547),
/// and Gitea stay in one implementation.
pub struct SystemHost {
    forge_helpers: PathBuf,
    forge_type: String,
    gh_cmd: String,
    repo_root: PathBuf,
}

impl SystemHost {
    #[must_use]
    pub fn new(
        forge_helpers: impl Into<PathBuf>,
        forge_type: impl Into<String>,
        gh_cmd: impl Into<String>,
        repo_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            forge_helpers: forge_helpers.into(),
            forge_type: forge_type.into(),
            gh_cmd: gh_cmd.into(),
            repo_root: repo_root.into(),
        }
    }

    fn helper_cmd(&self, script: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(script)
            .arg("_")
            .arg(&self.forge_helpers)
            .args(args)
            .env("LOOM_FORGE_TYPE", &self.forge_type)
            .current_dir(Path::new(&self.repo_root))
            .stdin(Stdio::null());
        cmd
    }
}

impl Host for SystemHost {
    fn merge_pr(&self, inputs: &Inputs) -> MergeCallResult {
        // Unset FORGE_TYPE before sourcing so forge_detect runs _load_gitea_config
        // when LOOM_FORGE_TYPE=gitea (forge_detect short-circuits if FORGE_TYPE is set).
        let script = r#"
unset FORGE_TYPE
source "$1" || exit 127
forge_detect || exit 127
if [[ "$2" == true && "$FORGE_TYPE" != gitea ]]; then
    # An older helper can retry the PUT without consulting the guard.
    if ! declare -F _forge_cmd_retry >/dev/null; then
        echo "Base branch was modified or could not be re-verified; the forge helper lacks a credential retry guard."
        exit 1
    fi
    # merge-pr.sh provides the guard with the settings and base it checked.
    # A direct executor call without that context must hold on a retry.
    LOOM_MERGE_RETRY_GUARD="${LOOM_MERGE_RETRY_GUARD:-false}"
fi
shift 2
forge_merge_pr "$@" 2>&1
"#;
        let args = [
            if inputs.tree_checks_declared {
                "true"
            } else {
                "false"
            },
            &inputs.repo,
            &inputs.pr_number,
            &inputs.precondition_sha,
            &inputs.merge_method,
        ];
        match self
            .helper_cmd(script, &args)
            .env(crate::gh_invocation::BOOKED_ENV, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) => {
                let mut response = out.stdout;
                if !out.stderr.is_empty() {
                    response.extend_from_slice(&out.stderr);
                }
                while response.last() == Some(&b'\n') {
                    response.pop();
                }
                MergeCallResult {
                    success: out.status.success(),
                    response,
                }
            }
            Err(e) => MergeCallResult {
                success: false,
                response: format!("failed to invoke forge_merge_pr helper: {e}").into_bytes(),
            },
        }
    }

    fn get_pr_nocache(&self, repo: &str, pr_number: &str) -> String {
        let script = r#"unset FORGE_TYPE; source "$1" || exit 127; forge_detect || exit 127; shift; forge_get_pr_nocache "$@" || echo '{}'"#;
        match self
            .helper_cmd(script, &[repo, pr_number, &self.gh_cmd])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
                .trim_end_matches('\n')
                .to_string(),
            _ => "{}".to_string(),
        }
    }

    fn update_branch(
        &self,
        repo: &str,
        pr_number: &str,
        head_repo: &str,
        expected_head_sha: &str,
    ) -> Result<(), UpdateBranchError> {
        // Reserve 125 for a missing function. A defined helper's failures
        // keep their diagnostics even if the helper itself exits 125.
        let script = r#"
unset FORGE_TYPE
source "$1" || exit 127
forge_detect || exit 127
shift
declare -F forge_update_branch_pinned >/dev/null || exit 125
forge_update_branch_pinned "$@" 2>&1 || exit 1
"#;
        match self
            .helper_cmd(script, &[repo, pr_number, head_repo, expected_head_sha])
            .env(crate::gh_invocation::BOOKED_ENV, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) if out.status.code() == Some(125) => {
                Err(UpdateBranchError::MissingPinnedHelper)
            }
            Ok(out) => {
                let mut diagnostic = out.stdout;
                if !out.stderr.is_empty() {
                    diagnostic.extend_from_slice(&out.stderr);
                }
                while diagnostic.last() == Some(&b'\n') {
                    diagnostic.pop();
                }
                Err(UpdateBranchError::Failed(diagnostic))
            }
            Err(e) => Err(UpdateBranchError::Failed(
                format!("failed to invoke forge_update_branch_pinned helper: {e}").into_bytes(),
            )),
        }
    }

    fn sleep_secs(&self, secs: u64) {
        if secs > 0 {
            std::thread::sleep(Duration::from_secs(secs));
        }
    }

    fn write_permit(&self) -> Option<Answer> {
        use crate::fleet_dispatch::write_budget::DEFAULT_WRITER;
        if !write_permit::asking_enabled() {
            return None;
        }
        Some(write_permit::acquire(
            &write_permit::ambient_root(),
            DEFAULT_WRITER,
            Class::Verdict,
            write_permit::wait_from_env(),
        ))
    }

    fn settle_write_permit(&self, permit: &write_permit::Permit, settled: Settled) {
        write_permit::settle(&Some(permit.clone()), settled);
    }
}

#[cfg(test)]
mod tests;
