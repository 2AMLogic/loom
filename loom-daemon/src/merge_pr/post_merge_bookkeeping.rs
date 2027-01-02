//! `merge-pr.sh`'s post-merge issue bookkeeping, as one orchestrator (#8191,
//! slice 2 of `docs/migration/merge-pr-orchestrator-port.md`).
//!
//! Three passes ran after a confirmed merge, each a shell loop around Rust
//! predicates that were already ported (`partial-reset`, `partial-comment`,
//! `closed-building`, `merge-pr-refs`): `_reset_partial_increment_labels`
//! (#3667/#4569), `_close_branch_derived_issue` (#12615) and
//! `_strip_closed_issue_building_labels` (#6199/#11517). Every loop was also a
//! place a fault could read as an answer — a `$(...)` capture, a first-token
//! compare, a hand-written "the verb did not run" warning. Here the predicates
//! are called in-process, in the order the shell called them, and the shell
//! keeps only a wrapper that replays the output.
//!
//! # One step per invocation
//!
//! `--step partial-reset | branch-close | strip` selects ONE pass. The shell
//! still calls them in the retired order (reset, branch close, strip), because
//! the order is load-bearing: a #4569 reopen must precede the strip pass reading
//! the issue, and the branch close must precede the strip so the strip sees the
//! issue it just closed. Splitting by step also keeps the `LOOM-NEED` protocol
//! replay-safe (see below), since a pass's reads never follow its own writes.
//!
//! # What stays in the shell, and why
//!
//! * **Close targets** (`forge_pr_close_targets`) serve Gitea as well as GitHub
//!   and are shared with other callers, so they are asked for with one
//!   `LOOM-NEED close-targets` line (exit [`NEED_EXIT`], nothing done), the
//!   same protocol as `post-merge-cleanup`. The fact is PR-level, never
//!   affected by this pass's writes, and is demanded before the first write.
//! * **The forge writes** — reopen, label swap, label removal and comment — go
//!   through `forge_gh_{reopen_issue,swap_label,remove_label,comment}_rl_safe`
//!   in `lib/forge-helpers.sh`. Those carry the write-scope vet (#9548), the
//!   permission-window ladder (#6074) and the GraphQL-exhaustion REST fallback
//!   (#4856). They are CALLED, not re-implemented: [`SystemHost::helper`]
//!   sources the library into a child `bash` and runs the one function. A
//!   second copy of that ladder in Rust would be a second place for it to
//!   drift; moving it is a separate slice with its own differential.
//!
//! # Output
//!
//! `LEVEL<TAB>message` per line (`INFO`, `WARNING`, `SUCCESS`), replayed
//! through the script's logging, ended by [`DONE`]. Exit 0 without the
//! terminator is a stale or muted binary, never "ran and had nothing to say".
//!
//! # Fail direction
//!
//! Every pass is best-effort and never fails the merge, exactly as before. A
//! read that fails yields the same answer it always did (`{}` for an issue, no
//! commit messages), and a pass that cannot establish its facts changes
//! nothing.
//!
//! # The observation replay (#15145)
//!
//! The same `run` is also driven asynchronously by the merge-observation
//! pass, with `Inputs::merged_at` set. That caller — and only it — arms the
//! branch close's reopened-after-merge gate: a human may already have acted
//! on the merge (the close comment itself invites a reopen), so an
//! observation replay must not close what they reopened, and an unreadable
//! timeline returns [`Outcome::Defer`] (nothing done, retry later) rather
//! than guessing. The synchronous shell protocol above is unchanged: it
//! supplies no `merged_at`, so it never gates and never defers.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::bytes::Regex;
use serde_json::Value;

use super::closed_building::{self, Plan};
use super::partial_comment::{
    now_timestamp, partial_merged_comment, partial_merged_held_comment, premature_close_comment,
};
use super::partial_reset::{self, hold_from_json, IssueView, PreMerge, Step};
use super::refs::{declares_refs, has_real_close, partial_increment_refs};
use crate::claim_reconciliation::gh_call;
use crate::claim_reconciliation::pass_loop::merge_observation::reopened_after_merge;
use crate::gh_invocation::{AccessIntent, GhInvocation};

/// Last stdout line of a finished run.
pub const DONE: &str = "LOOM-POST-MERGE-BOOKKEEPING DONE";

/// Exit status meaning "I need a fact; see the `LOOM-NEED` line".
pub const NEED_EXIT: i32 = 3;

/// Which retired shell pass to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Pass {
    /// `_reset_partial_increment_labels`.
    PartialReset,
    /// `_close_branch_derived_issue`.
    BranchClose,
    /// `_strip_closed_issue_building_labels`.
    Strip,
}

/// One replayable output record: `(LEVEL, message)`.
pub type Record = (String, String);

/// What the pass knows without asking the forge.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    pub repo: String,
    pub pr_number: String,
    pub pr_branch: String,
    /// The merged PR's body (`.body // ""`).
    pub pr_body: String,
    /// `$PARTIAL_CONFLICT_ISSUES`, space separated.
    pub conflicted: String,
    /// `$PARTIAL_OPEN_BEFORE_MERGE`, space separated.
    pub open_before_merge: String,
    /// The merge's `mergedAt` (RFC 3339), set only by the asynchronous
    /// observation replay (`merge_observation`): it arms the branch close's
    /// reopened-after-merge gate (#15145). `None` — the synchronous shell
    /// caller, which runs before any human can have reacted to the merge —
    /// never gates and never reads a timeline.
    pub merged_at: Option<String>,
}

/// Facts the shell supplies once asked.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// `forge_pr_close_targets`' output; `Some("")` is an answer.
    pub close_targets: Option<String>,
    /// The caller's close-target lookup failed: not the same as no targets.
    pub close_targets_unreadable: bool,
}

/// The only fact a pass can ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    CloseTargets,
}

impl Need {
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Need::CloseTargets => "close-targets",
        }
    }
}

/// How a pass ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Need(Need),
    Done(Vec<Record>),
    /// The pass did nothing it must not skip, and a later run should try
    /// again: the observation-driven branch close's reopen timeline was
    /// unreadable (#15145), or the close itself was deferred by the
    /// captain's write budget (#17578 — nothing was sent). The observation
    /// caller leaves the pass unmarked and retries it on a later tick.
    Defer(Vec<Record>),
}

/// What [`Host::close_issue`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// `gh` exited 0: the issue is closed and the comment posted.
    Closed,
    /// `gh` ran and failed, or may have reached GitHub: not retried, so a
    /// comment that did post is never posted twice.
    Failed,
    /// Not run (#17578): the captain's write budget said to wait, so no
    /// request was sent — neither the comment nor the close. Retryable.
    Deferred,
}

/// Everything the pass does to the outside world.
pub trait Host {
    /// `gh api repos/<nwo>/issues/<n> || echo '{}'`, uncached, as the shell
    /// captured it (trailing newlines stripped).
    fn read_issue(&self, repo: &str, issue: &str) -> String;
    /// Every commit message of the PR, concatenated (`_pr_commit_messages`);
    /// `None` when the read failed.
    fn commit_messages(&self, repo: &str, pr: &str) -> Option<String>;
    /// `pr` / `open` / `closed` / empty for the branch-derived close's state read.
    fn issue_kind(&self, repo: &str, issue: &str) -> String;
    /// Run one `lib/forge-helpers.sh` function; true on exit 0.
    fn helper(&self, func: &str, args: &[&str]) -> bool;
    /// `gh issue close <n> --repo <nwo> --reason completed --comment <body>`.
    fn close_issue(&self, repo: &str, issue: &str, comment: &str) -> Close;
    /// The issue's timeline JSON (`repos/<nwo>/issues/<n>/timeline`, label
    /// and reopen events); `None` when unreadable. Consulted only by the
    /// observation-driven branch close (its caller sets `Inputs::merged_at`)
    /// — the synchronous shell path never reads it (#15145).
    fn label_events(&self, repo: &str, issue: &str) -> Option<String>;
    /// The sign-off timestamp the audit comments carry.
    fn timestamp(&self) -> String;
}

fn rec(level: &str, text: impl Into<String>) -> Record {
    (level.to_string(), text.into())
}

fn member(set: &str, n: &str) -> bool {
    set.split_whitespace().any(|x| x == n)
}

/// Run one pass.
pub fn run(pass: Pass, inputs: &Inputs, facts: &Facts, host: &dyn Host) -> Outcome {
    match pass {
        Pass::PartialReset => partial_reset_pass(inputs, facts, host),
        Pass::BranchClose => branch_close_pass(inputs, facts, host),
        Pass::Strip => strip_pass(inputs, facts, host),
    }
}

// ---------------------------------------------------------------------------
// _reset_partial_increment_labels / _reset_one_partial_issue
// ---------------------------------------------------------------------------

/// The branch issue `body` declares with `Refs #N` alone (#18055). It is a
/// partial increment only if nothing really closes it ([`has_real_close`]).
pub(crate) fn branch_refs_declaration(body: &str, branch: &str) -> Option<u64> {
    let n: u64 = branch_issue(branch)?.parse().ok()?;
    (declares_refs(body, n) && !partial_increment_refs(body).contains(&n)).then_some(n)
}

fn partial_reset_pass(inputs: &Inputs, facts: &Facts, host: &dyn Host) -> Outcome {
    let mut out = Vec::new();
    if inputs.pr_body.is_empty() {
        return Outcome::Done(out);
    }
    let mut issues = partial_increment_refs(&inputs.pr_body);
    // Decided before the first write, so the `LOOM-NEED` replay stays safe.
    if let Some(n) = branch_refs_declaration(&inputs.pr_body, &inputs.pr_branch) {
        let targets = facts.close_targets.as_deref();
        if targets.is_none() && !facts.close_targets_unreadable {
            return Outcome::Need(Need::CloseTargets);
        }
        let (repo, pr) = (&inputs.repo, &inputs.pr_number);
        match targets.zip(host.commit_messages(repo, pr)) {
            Some((targets, commits)) => {
                if !has_real_close(repo, n, &inputs.pr_body, &commits, targets) {
                    issues.push(n);
                }
            }
            // Unknown whether something closes it: keep the claim (#18055).
            None => out.push(rec(
                "WARNING",
                format!(
                    "Issue #{n}: could not read PR #{pr}'s closing links or commits — leaving its claim as is. If nothing closed it: gh issue edit {n} --repo {repo} --remove-label loom:building --add-label loom:issue"
                ),
            )),
        }
    }
    for n in issues {
        reset_one(&n.to_string(), inputs, host, &mut out);
    }
    Outcome::Done(out)
}

fn post_comment(
    host: &dyn Host,
    repo: &str,
    issue: &str,
    body: &str,
    post_warn: &str,
    out: &mut Vec<Record>,
) {
    if !host.helper("forge_gh_comment_rl_safe", &[repo, issue, body]) {
        out.push(rec("WARNING", post_warn));
    }
}

fn reset_one(issue: &str, inputs: &Inputs, host: &dyn Host, out: &mut Vec<Record>) {
    let (repo, pr) = (inputs.repo.as_str(), inputs.pr_number.as_str());
    let issue_json = host.read_issue(repo, issue);
    let view = IssueView::from_json(&issue_json);
    let pre = PreMerge {
        conflicted: member(&inputs.conflicted, issue),
        open_before_merge: member(&inputs.open_before_merge, issue),
    };
    let steps = partial_reset::plan(issue, pr, repo, &view, pre);
    apply_partial_steps(issue, pr, repo, &issue_json, &steps, host, out);
}

/// Apply one planned partial-reset sequence — the reopen (#4569), the label
/// swap and the two audit comments, in the retired shell's order.
///
/// Split out of [`reset_one`] so the merge-observation pass
/// (`claim_reconciliation::pass_loop::merge_observation`, #14902) can plan
/// with its own reconstructed pre-merge facts and still reuse this loop
/// verbatim: one copy of the ordering that is load-bearing.
pub(crate) fn apply_partial_steps(
    issue: &str,
    pr: &str,
    repo: &str,
    issue_json: &str,
    steps: &[Step],
    host: &dyn Host,
    out: &mut Vec<Record>,
) {
    let at = host.timestamp();
    let mut reopened = false;
    for step in steps {
        match step {
            Step::Info(m) => out.extend(m.split('\n').map(|l| rec("INFO", l))),
            Step::Warning(m) => out.extend(m.split('\n').map(|l| rec("WARNING", l))),
            Step::Reopen => {
                if host.helper("forge_gh_reopen_issue_rl_safe", &[repo, issue]) {
                    out.push(rec(
                        "SUCCESS",
                        format!("Issue #{issue} reopened (premature auto-close reverted)"),
                    ));
                    reopened = true;
                    post_comment(
                        host,
                        repo,
                        issue,
                        &premature_close_comment(issue, pr, &at),
                        &format!(
                            "Could not post premature-close comment on issue #{issue} (reopen still applied)"
                        ),
                        out,
                    );
                } else {
                    out.push(rec(
                        "WARNING",
                        format!(
                            "Could not reopen issue #{issue} after its premature auto-close — reopen manually: gh issue reopen {issue} --repo {repo}"
                        ),
                    ));
                    return;
                }
            }
            Step::Swap(held) => {
                let add = held.clone().unwrap_or_else(|| "loom:issue".to_string());
                if host.helper("forge_gh_swap_label_rl_safe", &[repo, issue, "loom:building", &add])
                {
                    out.push(rec(
                        "SUCCESS",
                        format!(
                            "Issue #{issue}: loom:building -> {add} (partial increment; issue remains open)"
                        ),
                    ));
                    let body = if held.is_some() {
                        let reason = hold_from_json(issue_json).unwrap_or_default();
                        partial_merged_held_comment(pr, reopened, &reason, &at)
                    } else {
                        partial_merged_comment(pr, reopened, &at)
                    };
                    post_comment(
                        host,
                        repo,
                        issue,
                        &body,
                        &format!(
                            "Could not post partial-increment comment on issue #{issue} (label swap still applied)"
                        ),
                        out,
                    );
                } else {
                    out.push(rec(
                        "WARNING",
                        format!(
                            "Could not reset labels on issue #{issue} (partial increment) — may need manual 'gh issue edit'"
                        ),
                    ));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// _close_branch_derived_issue (#12615)
// ---------------------------------------------------------------------------

/// `feature/issue-<N>` exactly (the shell's `^feature/issue-([0-9]+)$`).
fn branch_issue(branch: &str) -> Option<&str> {
    crate::worktree_ops::naming::issue_digits_from_branch(branch)
}

/// The retired `grep -Eqi "\b(close[sd]?|fix(e[sd])?|resolve[sd]?)\b[[:space:]]+#N\b"`
/// over the body and the commit messages. grep is line-oriented, so the
/// whitespace between keyword and `#N` never spans a newline; ASCII-only
/// boundaries and case folding are what `grep -E` gave under `LC_ALL=C`; a
/// bytes regex is what lets `(?-u)` match non-UTF-8-safe classes at all.
fn has_closing_keyword(text: &str, issue: &str) -> bool {
    let pat = format!(
        r"(?i-u)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\b[^\S\n]+#{}\b",
        regex::escape(issue)
    );
    Regex::new(&pat).is_ok_and(|re| re.is_match(text.as_bytes()))
}

fn branch_close_pass(inputs: &Inputs, facts: &Facts, host: &dyn Host) -> Outcome {
    let Some(issue) = branch_issue(&inputs.pr_branch) else {
        return Outcome::Done(Vec::new());
    };
    let done = |recs: Vec<Record>| Outcome::Done(recs);
    // A partial-increment declaration for this issue: never close it. A `Refs`
    // line counts too (#18055); where something really closes the issue, there
    // is nothing left for this pass to close either.
    if partial_increment_refs(&inputs.pr_body)
        .iter()
        .any(|n| n.to_string() == issue)
        || branch_refs_declaration(&inputs.pr_body, &inputs.pr_branch).is_some()
    {
        return done(Vec::new());
    }
    let Some(targets) = facts.close_targets.as_deref() else {
        return Outcome::Need(Need::CloseTargets);
    };
    if targets.lines().any(|l| l == issue) {
        return done(Vec::new());
    }
    let msgs = host
        .commit_messages(&inputs.repo, &inputs.pr_number)
        .unwrap_or_default();
    if has_closing_keyword(&format!("{}\n{}\n", inputs.pr_body, msgs), issue) {
        return done(Vec::new());
    }
    if host.issue_kind(&inputs.repo, issue) != "open" {
        return done(Vec::new());
    }
    // The reopened-after-merge gate (#15145), observation replay only: the
    // synchronous shell caller sets no `merged_at`, so its close is exactly
    // what it was. A deliberate reopen after the merge must survive the
    // replay — this pass's own close comment invites one — and an
    // unreadable timeline skips the close rather than guess, the same fail
    // direction `claim_predates_merge` has.
    if let Some(merged_at) = inputs.merged_at.as_deref().filter(|s| !s.is_empty()) {
        match reopened_after_merge(
            &host.label_events(&inputs.repo, issue).unwrap_or_default(),
            merged_at,
        ) {
            Some(false) => {}
            Some(true) => {
                return done(vec![rec(
                    "INFO",
                    format!(
                        "Issue #{issue}: reopened after PR #{} merged — not closing it again (a \
                         deliberate reopen is not this pass's to undo, #15145)",
                        inputs.pr_number
                    ),
                )]);
            }
            None => {
                return Outcome::Defer(vec![rec(
                    "WARNING",
                    format!(
                        "Issue #{issue}: could not verify it was not reopened after PR #{}'s \
                         merge — not closing it this pass (#15145)",
                        inputs.pr_number
                    ),
                )]);
            }
        }
    }
    let (pr, branch, repo) = (&inputs.pr_number, &inputs.pr_branch, &inputs.repo);
    let comment = format!(
        "Closing: PR #{pr} merged from `{branch}` without a closing keyword or a `Part of #{issue}` / `Refs #{issue}` partial-increment reference, so this issue's work is delivered (#12615). If more work remains, reopen it and have the follow-up PR declare `Part of #{issue}`."
    );
    let rec_ = match host.close_issue(repo, issue, &comment) {
        Close::Closed => rec(
            "SUCCESS",
            format!(
                "Issue #{issue}: closed (merged from {branch} with no closing keyword, #12615)"
            ),
        ),
        Close::Failed => rec(
            "WARNING",
            format!(
                "Could not close issue #{issue} after merging {branch} -- may need manual: gh issue close {issue} --repo {repo}"
            ),
        ),
        // #17578: nothing was sent. Left unmarked, a later pass re-reads the
        // issue's state (closed by then: done) and closes it once.
        Close::Deferred => {
            return Outcome::Defer(vec![rec(
                "WARNING",
                format!(
                    "Issue #{issue}: close after merging {branch} deferred by the fleet write \
                     budget -- nothing was sent; a later pass retries it, or close it manually: \
                     gh issue close {issue} --repo {repo} (#17578)"
                ),
            )]);
        }
    };
    done(vec![rec_])
}

// ---------------------------------------------------------------------------
// _strip_closed_issue_building_labels (#6199, #11517)
// ---------------------------------------------------------------------------

fn strip_pass(inputs: &Inputs, facts: &Facts, host: &dyn Host) -> Outcome {
    let Some(targets) = facts.close_targets.as_deref() else {
        return Outcome::Need(Need::CloseTargets);
    };
    let mut out = Vec::new();
    for issue in targets.lines().filter(|l| !l.is_empty()) {
        let view = IssueView::from_json(&host.read_issue(&inputs.repo, issue));
        let labels: &[&str] = match closed_building::plan(&view) {
            Plan::Strip => &["loom:building"],
            Plan::StripReady => &["loom:issue"],
            Plan::StripBoth => &["loom:building", "loom:issue"],
            Plan::Skip(_) => continue,
        };
        for label in labels {
            if host.helper("forge_gh_remove_label_rl_safe", &[&inputs.repo, issue, label]) {
                out.push(rec(
                    "SUCCESS",
                    format!(
                        "Issue #{issue}: removed stale {label} label (closed by this merge, #6199/#11517)"
                    ),
                ));
            } else {
                out.push(rec(
                    "WARNING",
                    format!(
                        "Could not remove {label} from closed issue #{issue} — may need manual: gh issue edit {issue} --repo {} --remove-label {label}",
                        inputs.repo
                    ),
                ));
            }
        }
    }
    Outcome::Done(out)
}

// ---------------------------------------------------------------------------
// The real host
// ---------------------------------------------------------------------------

/// The telemetry operation names a [`SystemHost`] books its forge calls
/// under. One host serves both callers of these passes (#15641) — the
/// `merge-pr post-merge-bookkeeping` verb and the daemon's merge-observation
/// pass — and each keeps the names its `forge_call_stats` rows always had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookkeepingOps {
    issue_read: &'static str,
    commits: &'static str,
    issue_kind: &'static str,
    timeline: &'static str,
    issue_close: &'static str,
}

impl BookkeepingOps {
    /// `merge-pr post-merge-bookkeeping`, the shell verb.
    pub const POST_MERGE: Self = Self {
        issue_read: "post_merge.issue_read",
        commits: "post_merge.commits",
        issue_kind: "post_merge.issue_kind",
        timeline: "post_merge.timeline",
        issue_close: "post_merge.issue_close",
    };
    /// The daemon's merge-observation pass (#14902).
    pub const MERGED_OBS: Self = Self {
        issue_read: "merged_obs.issue_read",
        commits: "merged_obs.commits",
        issue_kind: "merged_obs.issue_kind",
        timeline: "merged_obs.timeline",
        issue_close: "merged_obs.issue_close",
    };
}

/// The live forge and the shell helper library.
///
/// Both callers of these passes use this one host (#15641), each bound to
/// its own invocation context by its constructor — the way the worktree
/// cleanup shares `post_merge_cleanup::SystemHost` (#14904).
pub struct SystemHost {
    /// Path to `lib/forge-helpers.sh`.
    forge_helpers: PathBuf,
    ops: BookkeepingOps,
    /// The `gh` program the facade runs.
    gh_bin: PathBuf,
    /// The working directory of the forge calls.
    gh_cwd: PathBuf,
    /// Whether a read names its repository ([`GhInvocation::reader_repo`]).
    reader_repo: bool,
    /// The working directory of the helper calls; `None` inherits the
    /// caller's.
    helper_cwd: Option<PathBuf>,
}

impl SystemHost {
    /// The `merge-pr post-merge-bookkeeping` verb: `gh` as the facade
    /// resolves it, run from the caller's working directory.
    ///
    /// That directory is not a checkout of `repo`, so a read names it
    /// (`reader_repo`) or the facade cannot route it to a reader and sheds
    /// it.
    pub fn for_merge_pr(forge_helpers: String) -> Self {
        Self {
            forge_helpers: PathBuf::from(forge_helpers),
            ops: BookkeepingOps::POST_MERGE,
            gh_bin: PathBuf::from(crate::gh_invocation::gh_bin()),
            gh_cwd: PathBuf::from("."),
            reader_repo: true,
            helper_cwd: None,
        }
    }

    /// The daemon's merge-observation pass: its `gh_bin` and the workspace
    /// `root`, the checkout whose route serves the reads. The helper runs
    /// from `root` and sources the `forge-helpers.sh` installed under it.
    pub fn for_merge_observation(gh_bin: &Path, root: &Path) -> Self {
        Self {
            forge_helpers: root.join(".loom/scripts/lib/forge-helpers.sh"),
            ops: BookkeepingOps::MERGED_OBS,
            gh_bin: gh_bin.to_path_buf(),
            gh_cwd: root.to_path_buf(),
            reader_repo: false,
            helper_cwd: Some(root.to_path_buf()),
        }
    }

    /// Run `gh <args…>` through the facade (#10089), booked under `op`.
    fn gh_inv(
        &self,
        op: &'static str,
        intent: AccessIntent,
        repo: &str,
        args: &[&str],
    ) -> GhInvocation {
        let inv = gh_call::inv(op, intent, &self.gh_bin, &self.gh_cwd).args(args);
        if intent == AccessIntent::Read && self.reader_repo {
            inv.reader_repo(repo)
        } else {
            inv
        }
    }

    fn gh_stdout(&self, op: &'static str, repo: &str, args: &[&str]) -> Option<String> {
        gh_call::ok_stdout(self.gh_inv(op, AccessIntent::Read, repo, args))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}

impl Host for SystemHost {
    fn read_issue(&self, repo: &str, issue: &str) -> String {
        let path = format!("repos/{repo}/issues/{issue}");
        let o = gh_call::output(self.gh_inv(
            self.ops.issue_read,
            AccessIntent::Read,
            repo,
            &["api", &path],
        ));
        // `$(gh api … 2>/dev/null || echo '{}')`: on failure the (possibly
        // error-body) stdout is followed by `{}`.
        let mut s = match &o {
            Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
            Err(_) => String::new(),
        };
        if !matches!(&o, Ok(o) if o.status.success()) {
            s.push_str("{}\n");
        }
        s.trim_end_matches('\n').to_string()
    }

    fn commit_messages(&self, repo: &str, pr: &str) -> Option<String> {
        let path = format!("repos/{repo}/pulls/{pr}/commits");
        let raw = self.gh_stdout(self.ops.commits, repo, &["api", &path, "--paginate"])?;
        // `--paginate` concatenates one JSON array per page.
        let mut msgs = Vec::new();
        for doc in serde_json::Deserializer::from_str(&raw).into_iter::<Value>() {
            let Ok(Value::Array(items)) = doc else {
                return None;
            };
            for c in items {
                if let Some(m) = c.pointer("/commit/message").and_then(Value::as_str) {
                    msgs.push(m.to_string());
                }
            }
        }
        Some(msgs.join("\n"))
    }

    fn issue_kind(&self, repo: &str, issue: &str) -> String {
        let path = format!("repos/{repo}/issues/{issue}");
        let Some(raw) = self.gh_stdout(self.ops.issue_kind, repo, &["api", &path]) else {
            return String::new();
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.get("pull_request").is_some() => "pr".to_string(),
            Ok(v) => v
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            Err(_) => String::new(),
        }
    }

    fn label_events(&self, repo: &str, issue: &str) -> Option<String> {
        let path = format!("repos/{repo}/issues/{issue}/timeline?per_page=100");
        let args = ["api", path.as_str(), "--paginate"];
        self.gh_stdout(self.ops.timeline, repo, &args)
    }

    fn helper(&self, func: &str, args: &[&str]) -> bool {
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(r#"source "$1" || exit 127; shift; "$@""#)
            .arg("_")
            .arg(&self.forge_helpers)
            .arg(func)
            .args(args);
        if let Some(cwd) = &self.helper_cwd {
            cmd.current_dir(cwd);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn close_issue(&self, repo: &str, issue: &str, comment: &str) -> Close {
        let result = gh_call::output(self.gh_inv(
            self.ops.issue_close,
            AccessIntent::Write,
            repo,
            &[
                "issue",
                "close",
                issue,
                "--repo",
                repo,
                "--reason",
                "completed",
                "--comment",
                comment,
            ],
        ));
        match result {
            Ok(o) if o.status.success() => Close::Closed,
            // The facade's `Unavailable::WriteDeferred`: no request was sent.
            Err(e) if crate::fleet_dispatch::write_permit::Settled::is_deferral(&e.to_string()) => {
                Close::Deferred
            }
            _ => Close::Failed,
        }
    }

    fn timestamp(&self) -> String {
        now_timestamp()
    }
}

/// Print a finished run in the wrapper's line protocol.
pub fn print_records(records: &[Record]) {
    let mut out = std::io::stdout().lock();
    for (level, text) in records {
        for line in text.split('\n') {
            let _ = writeln!(out, "{level}\t{line}");
        }
    }
    let _ = writeln!(out, "{DONE}");
    let _ = out.flush();
}

#[cfg(test)]
pub(in crate::merge_pr) mod tests;
