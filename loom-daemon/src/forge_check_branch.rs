//! `loom-daemon forge check-branch <issue>` — the #9447 branch-collision
//! hard-stop probe (issue #9453 Phase 4, requirement 2 of the original
//! design).
//!
//! # Why this exists
//!
//! On 2026-09-29, issue #9447's incident showed the failure this command
//! closes: a second worker pushed `feature/issue-9447` and opened PR #9450;
//! the first worker then detected the branch already existed on remote and
//! **fell back to a suffix branch** (`feature/issue-9447-install-merge`),
//! opening a second, competing PR (#9451) rather than stopping. Nothing in
//! the Builder flow checked whether the branch it was about to push already
//! existed — the suffix fallback was ad-hoc agent improvisation, not scripted
//! behavior. This subcommand is the missing probe: a cheap, pre-push question
//! ("does `feature/issue-N` already exist on `origin`?") that a caller wires
//! in immediately before its own first `git push -u origin feature/issue-N`
//! so the answer is always "no, because I have not pushed it yet" unless a
//! peer got there first — in which case the caller must hard-abort, never
//! rename-and-push.
//!
//! # One leg, shared with `forge check-claim`
//!
//! This is the same `git ls-remote --heads origin feature/issue-N` leg
//! [`crate::forge_check_claim`]'s aggregated probe already runs as its leg 4
//! (`BranchLeg` there) — exposed standalone so a caller that only needs the
//! branch answer (the pre-push fence, not a full pre-claim probe) can ask for
//! it without paying `check-claim`'s other three legs' forge reads. Zero
//! forge-API calls either way: `git ls-remote` is the git wire protocol, not
//! `gh`/GraphQL/REST, so this works identically on GitHub and Gitea and needs
//! no token beyond whatever `origin` is already configured with.
//!
//! # Exit-code contract (the whole public surface)
//!
//! | Exit | Meaning | stdout | What the caller must do |
//! |---|---|---|---|
//! | `0` | Verified: `feature/issue-N` exists on `origin` | the branch's last-commit timestamp (`%cI`) when locally reachable, else the tip SHA | **`BRANCH_COLLISION`.** Hard-abort before push. Never create a suffix branch. |
//! | [`EX_BRANCH_ABSENT`] (1) | Verified: no such branch on `origin` | empty | Safe to push. |
//! | [`EX_USAGE`] (2) | `--branch` names an unsafe ref operand (also clap's own usage-error code) | empty | Fix the invocation. Not an absence. |
//! | [`EX_CLOSED_PR_HEAD`] (6) | Only with `--closed-pr-head`: the branch exists and its tip is a dead PR's preserved head — of a PR **closed without merging** (#10027), or of a **merged** PR whose head is proven an ancestor of the default branch (#16198) — no open PR heads it, and the issue has no open linked PR | that PR's number | Not a competing PR. Closed head: the caller decides whether to push a *different* branch. Merged head: an ordinary fast-forward push to the branch is allowed. |
//! | [`EX_PROBE_FAILED`] (5) | No verdict — `git ls-remote` itself failed (no network, no `origin` remote, no repo, a transport error) | empty | **Fail closed.** Not a verified absence; check by hand before pushing. |
//!
//! `0` is "found" rather than "all clear", mirroring `forge check-open-pr` and
//! `forge check-claim`'s convention: it makes the *unsafe* state the one a
//! bare `if` fires on, and every non-zero code that is not exactly `1` means
//! **the question was not answered**, which a caller must treat as "the
//! branch might already exist" — never as permission to push.
//!
//! # Asking about the branch the caller will actually push (#10027)
//!
//! `--branch <name>` probes `<name>` instead of the default
//! `feature/issue-N`, so a caller about to push a topic branch asks the
//! collision question about *that* branch. The name passes
//! [`crate::refname::check_refname`] first (it lands in a `git` argv); a
//! refused name exits [`EX_USAGE`] (2), never `1`, so it can never read as a
//! verified absence.
//!
//! # A closed PR's preserved head is not a competing PR (#10027)
//!
//! The harm a collision guards against (#9447) is a second, *competing* PR.
//! A branch whose only PR was closed without merging — deliberately kept on
//! `origin` because it holds the only copy of something — cannot produce
//! one, yet a bare existence check reports it as `0` forever. Opt-in
//! `--closed-pr-head` adds one forge read on an `Exists` answer: when the tip
//! is exactly the head of a PR **closed without merging** and **no open PR**
//! heads the branch, **and** issue N has no open linked PR on any branch (the
//! same union `forge check-open-pr` asks), it exits [`EX_CLOSED_PR_HEAD`] (6)
//! with that PR's number on stdout. It reuses `worktree.sh`'s closed-unmerged decision table
//! ([`crate::worktree_cli::closed_pr_branch::decide`]) rather than a second
//! copy. Every inability to prove that shape — forge unreachable, no PR at
//! all (a racing claimant's fresh push), an open PR, a tip moved past the
//! closed head — keeps the `0` collision answer, so the flag only ever turns
//! a collision into a non-collision on positive evidence. Without the flag
//! the command makes zero forge-API calls, exactly as before.
//!
//! # A merged PR's retained head is not a competing PR either (#16198)
//!
//! A Builder can come back to an open issue after its first PR merged — a
//! partial increment, a reopened issue. When the repository retains the merged
//! `feature/issue-N` (auto-delete-head-branches off), that branch still exists
//! on `origin` with the merged PR's head as its tip, and the collision above
//! fired again on the Builder's next ordinary push although the commit was
//! already an ancestor of the default branch and no PR was open
//! (klayout-tools#7986). The closed-unmerged exemption cannot cover it: in
//! [`crate::worktree_cli::closed_pr_branch::decide`] a merged PR is `Proceed`,
//! never `Refuse`.
//!
//! So `--closed-pr-head` also asks, on the same forge answer, whether the tip
//! is exactly the head of a **merged** PR with **no open PR** heading the
//! branch ([`merged_pr_head`]). A merged head alone is not enough: a squash or
//! rebase merge leaves the PR head *off* the default branch, and a push over
//! that tip would still need a force. The tip must additionally be proven an
//! ancestor of `origin/<default branch>` by `git merge-base --is-ancestor`
//! (`on_default_branch`) — a read spent only after a merged head matched —
//! and the issue-keyed open-linked-PR leg must verify `NoneOpen`, exactly as
//! for a closed head. Only then does the command exit [`EX_CLOSED_PR_HEAD`]
//! (6) with the merged PR's number on stdout and a `MERGED_PR_HEAD:` diagnostic
//! that, unlike the closed head's, allows an ordinary fast-forward push.
//!
//! Every inability to prove that shape keeps the `0` collision: a tip moved
//! past the merged head, a tip not on the default branch, a commit or default
//! branch not locally reachable (this command never fetches), a default branch
//! that does not resolve, an open PR on the branch, an open linked PR on the
//! issue, or a forge that could not be asked. A tip that heads both a
//! closed-unmerged and a merged PR keeps the #10027 closed-head answer,
//! unchanged.
//!
//! # No commit-date fetch
//!
//! The stdout timestamp on a `0` verdict is **best-effort**: it comes from a
//! second, purely local `git log -1 --format=%cI <sha>` against whatever
//! objects this worktree already has (typically populated by an earlier
//! `git fetch origin` in the same Builder run, e.g. the pre-push rebase
//! step). It never performs a `git fetch` of its own — that would turn a
//! zero-network-round-trip existence check into a variable-cost one, and the
//! exit-code contract above does not depend on it: when the commit is not
//! locally reachable, stdout falls back to the tip SHA `ls-remote` already
//! returned, and the verdict is unchanged.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

use crate::worktree_cli::closed_pr_branch;
use crate::worktree_ops::gh::OpenPrProbe;

/// Exit code for a **verified** "branch absent" — the only safe-to-push
/// answer. Deliberately the same value [`crate::forge_check_open_pr`]'s
/// verified absence and [`crate::forge_check_claim`]'s verified safe-to-claim
/// use, so a caller migrating between them keeps its `if` arms.
pub const EX_BRANCH_ABSENT: i32 = 1;

/// Exit code for "the probe could not produce a verdict" — fail CLOSED. Same
/// value and meaning as `crate::forge_check_open_pr::EX_PROBE_FAILED` /
/// `crate::forge_check_claim::EX_PROBE_FAILED`.
pub const EX_PROBE_FAILED: i32 = 5;

/// Exit code for an unusable `--branch` operand — the same value clap uses for
/// its own usage errors, so a caller handles "the question was malformed" in
/// one arm whether clap or [`crate::refname`] refused it.
pub const EX_USAGE: i32 = 2;

/// Exit code (only with `--closed-pr-head`) for "the branch exists, but it is
/// the preserved head of a dead PR — closed without merging (#10027), or
/// merged with its head proven on the default branch (#16198) — and no open
/// PR heads it". One code for both shapes on purpose: a caller (the pre-push
/// fence) only needs "not a competing PR", and the stdout PR number plus the
/// `CLOSED_PR_HEAD:` / `MERGED_PR_HEAD:` stderr diagnostic tell them apart.
/// Distinct from `0` so a caller that never passes the flag can never see it,
/// and from `3`/`4`/`5` so it collides with nothing else on the `forge`
/// surface.
pub const EX_CLOSED_PR_HEAD: i32 = 6;

/// The branch probed when no `--branch` is given: `feature/issue-<issue>`.
#[must_use]
pub fn default_branch(issue: u32) -> String {
    format!("feature/issue-{issue}")
}

/// The pure classification of one `git ls-remote --heads origin
/// feature/issue-N` result (before the best-effort commit-date lookup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LsRemote {
    /// A matching ref was reported; carries the tip SHA.
    Exists(String),
    /// `ls-remote` answered with no matching ref.
    Absent,
    /// The `ls-remote` invocation itself failed — NOT a verified absence.
    Failed,
}

/// One `forge check-branch` probe's full evidence: existence plus, when it
/// exists, the best-effort commit timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchProbe {
    /// The branch exists on `origin`. `committed_at` is `None` when the tip
    /// commit is not locally reachable without a fetch this probe never
    /// performs (see the module doc).
    Exists {
        sha: String,
        committed_at: Option<String>,
    },
    /// Verified: no matching ref on `origin`.
    Absent,
    /// The `git ls-remote` call itself failed — NOT a verified absence.
    ProbeFailed,
}

/// What the CLI prints and exits with for one probe verdict. Split out from
/// [`handle`] so the contract is unit-testable without a live `git` — the
/// same seam `crate::forge_check_open_pr::Verdict` /
/// `crate::forge_check_claim::Verdict` provide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Process exit status.
    pub code: i32,
    /// Machine-readable stdout (a timestamp, a SHA, or empty).
    pub stdout: String,
    /// Human-readable explanation, always non-empty.
    pub stderr: String,
}

/// Render a [`BranchProbe`] into its [`Verdict`].
///
/// The wording is load-bearing, not decoration, exactly as it is in
/// `forge_check_open_pr::verdict`: a `ProbeFailed` message must never read as
/// an absence, and an `Exists` message must never read as safe — the failure
/// mode this command exists to prevent is precisely a caller concluding "the
/// branch is free" from a question that was never answered, or worse,
/// falling back to a suffix branch on an *answered* collision.
#[must_use]
pub fn verdict(issue: u32, probe: BranchProbe) -> Verdict {
    verdict_for(&default_branch(issue), probe)
}

/// [`verdict`] for an explicit branch name (`--branch`, #10027).
#[must_use]
pub fn verdict_for(branch: &str, probe: BranchProbe) -> Verdict {
    match probe {
        BranchProbe::Exists { sha, committed_at } => {
            let stdout = committed_at.clone().unwrap_or_else(|| sha.clone());
            let date_clause = committed_at
                .as_ref()
                .map(|t| format!(", last commit at {t}"))
                .unwrap_or_default();
            Verdict {
                code: 0,
                stdout,
                stderr: format!(
                    "BRANCH_COLLISION: remote branch {branch} already exists on origin \
                     (tip {sha}{date_clause}) — a prior or racing claimant pushed it. \
                     Hard-abort before push. Never create a suffix branch past it (#9447); \
                     if it is this claim's own branch, adopt it via create-pr.sh's adopt-first \
                     path instead of pushing a new one."
                ),
            }
        }
        BranchProbe::Absent => Verdict {
            code: EX_BRANCH_ABSENT,
            stdout: String::new(),
            stderr: format!("remote branch {branch} does not exist on origin — safe to push."),
        },
        BranchProbe::ProbeFailed => Verdict {
            code: EX_PROBE_FAILED,
            stdout: String::new(),
            stderr: format!(
                "could not determine whether {branch} exists on origin (git ls-remote failed: \
                 no network, no origin remote, or a transport error). This is NOT a verified \
                 absence — treat the branch as possibly already existing and check by hand \
                 before pushing."
            ),
        },
    }
}

/// The `--closed-pr-head` verdict (#10027): the branch exists and its tip is
/// the head of closed-unmerged PR `pr_number`, with no open PR heading it.
#[must_use]
pub fn closed_pr_head_verdict(branch: &str, sha: &str, pr_number: &str) -> Verdict {
    Verdict {
        code: EX_CLOSED_PR_HEAD,
        stdout: pr_number.to_string(),
        stderr: format!(
            "CLOSED_PR_HEAD: remote branch {branch} exists on origin (tip {sha}) but is the \
             preserved head of PR #{pr_number}, CLOSED WITHOUT MERGING, and no open PR heads it \
             — it cannot produce a competing PR, so it is not a #9447 collision (#10027). Do not \
             push over it; push your work on a different branch."
        ),
    }
}

/// Decide whether an existing branch at `sha` is a closed-unmerged PR's
/// preserved head, from an already-gathered forge answer. Pure: delegates to
/// `worktree.sh`'s closed-unmerged decision table so the two call sites share
/// one definition of "closed PR head". `Some(pr_number)` only on positive
/// evidence; every other shape (forge unavailable, open PR, no closed PR, tip
/// moved past the closed head) is `None`, i.e. still a collision.
#[must_use]
pub fn closed_pr_head(sha: &str, probe: &closed_pr_branch::Probe) -> Option<String> {
    match closed_pr_branch::decide(Some(sha), probe) {
        closed_pr_branch::Decision::Refuse(pr) if !pr.number.is_empty() => Some(pr.number),
        _ => None,
    }
}

/// Decide whether an existing branch at `sha` is a merged PR's retained head,
/// from an already-gathered forge answer. Pure, like [`closed_pr_head`].
/// `Some(pr_number)` only when the tip is exactly the head of a PR the forge
/// reports merged (`mergedAt` set) and no open PR heads the branch; every
/// other shape (forge unavailable, no merged PR, a tip moved past the merged
/// head, any open PR) is `None`, i.e. still a collision.
///
/// Ancestry is deliberately NOT this function's question. The tip being on the
/// default branch is proven separately (`on_default_branch`) because only a
/// match here justifies spending that `git` read (#16198).
#[must_use]
pub fn merged_pr_head(sha: &str, probe: &closed_pr_branch::Probe) -> Option<String> {
    let closed_pr_branch::Probe::Answered(prs) = probe else {
        return None;
    };
    if sha.is_empty() || prs.iter().any(closed_pr_branch::Pr::is_open) {
        return None;
    }
    prs.iter()
        .find(|p| p.merged && p.head_sha == sha)
        .map(|p| p.number.clone())
        .filter(|number| !number.is_empty())
}

/// Positive evidence that an existing branch's tip is a dead PR's preserved
/// head — the shapes `--closed-pr-head` exempts from a collision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreservedHead {
    /// The tip is exactly the head of PR `pr`, closed without merging, and no
    /// open PR heads the branch (#10027).
    Closed {
        /// The closed PR's number.
        pr: String,
    },
    /// The tip is exactly the head of PR `pr`, merged, and no open PR heads
    /// the branch (#16198). `on_default_branch` carries the ancestry answer:
    /// `Some(true)` is the only value that exempts the branch.
    Merged {
        /// The merged PR's number.
        pr: String,
        /// Whether the tip is an ancestor of `origin/<default branch>`
        /// (`on_default_branch`); `None` when that could not be answered.
        on_default_branch: Option<bool>,
    },
}

/// One existing tip against one forge answer, in precedence order: the
/// closed-unmerged head first (#10027, exactly as before this existed), then a
/// merged head (#16198). Pure. `ancestry` — the caller's `git merge-base`
/// read — is invoked at most once, and only after a merged head matched, so no
/// other shape spends it. `None` when neither shape is proven.
#[must_use]
pub fn preserved_head(
    sha: &str,
    probe: &closed_pr_branch::Probe,
    ancestry: impl FnOnce() -> Option<bool>,
) -> Option<PreservedHead> {
    if let Some(pr) = closed_pr_head(sha, probe) {
        return Some(PreservedHead::Closed { pr });
    }
    merged_pr_head(sha, probe).map(|pr| PreservedHead::Merged {
        pr,
        on_default_branch: ancestry(),
    })
}

/// The merged-head verdict (#16198): the branch exists and its tip is the
/// retained head of merged PR `pr_number`, proven an ancestor of the default
/// branch, with no open PR heading it. Same exit code as
/// [`closed_pr_head_verdict`] — the pre-push fence only needs "not a competing
/// PR", so its `6` arm needs no second code — with wording of its own: this
/// tip is dead history already on the default branch, so unlike a closed
/// head's, an ordinary fast-forward push over it is allowed.
#[must_use]
pub fn merged_pr_head_verdict(branch: &str, sha: &str, pr_number: &str) -> Verdict {
    Verdict {
        code: EX_CLOSED_PR_HEAD,
        stdout: pr_number.to_string(),
        stderr: format!(
            "MERGED_PR_HEAD: remote branch {branch} exists on origin (tip {sha}) but is the \
             retained head of PR #{pr_number}, MERGED, an ancestor of the default branch, and no \
             open PR heads it — it cannot produce a competing PR, so it is not a #9447 collision \
             (#16198). An ordinary fast-forward push to {branch} is allowed; never force-push \
             over it."
        ),
    }
}

/// `git merge-base --is-ancestor -- <sha> <base_ref>`: `Some(true)` /
/// `Some(false)` only on git's own definite answer (exit 0 / 1). `None` when
/// the question was not answered — a missing object, a `base_ref` that does
/// not resolve locally, any other exit, or a `git` that could not run — and a
/// `None` never loosens a verdict. The `--` keeps a tip that does not parse as
/// a revision from being read as an option.
fn is_ancestor_of(git_bin: &Path, root: &Path, sha: &str, base_ref: &str) -> Option<bool> {
    let mut cmd = Command::new(git_bin);
    cmd.arg("merge-base")
        .arg("--is-ancestor")
        .arg("--")
        .arg(sha)
        .arg(base_ref)
        .current_dir(root);
    let out = crate::proc_exec::output(&mut cmd).ok()?;
    match out.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Is `sha` an ancestor of `origin/<default branch>` (#16198)? The default
/// branch is resolved by `worktree_cli::default_branch::resolve` — the
/// ladder `worktree.sh` itself uses (`LOOM_DEFAULT_BRANCH`, then
/// `origin/HEAD`, …) — never hard-coded. `None` when the default branch does
/// not resolve or [`is_ancestor_of`] could not answer: this command never
/// fetches, so a tip or default branch that is not locally reachable is
/// "unanswerable", which stays a collision.
fn on_default_branch(git_bin: &Path, root: &Path, sha: &str) -> Option<bool> {
    let default = crate::worktree_cli::default_branch::resolve(root)?;
    is_ancestor_of(git_bin, root, sha, &format!("refs/remotes/origin/{default}"))
}

/// The `--closed-pr-head` verdict for a branch that EXISTS (#10027, #16198).
/// Pure.
///
/// Exits [`EX_CLOSED_PR_HEAD`] only when BOTH hold: `head` is a proven
/// preserved head ([`preserved_head`]) — closed-unmerged, or merged with its
/// tip an ancestor of the default branch — AND the issue-keyed open-linked-PR
/// probe (`forge check-open-pr`'s own union) verified `NoneOpen`. An open
/// linked PR on any other branch is a competing PR all the same, and an
/// unanswered probe fails closed — both stay the `0` collision, with the
/// reason appended. A merged head whose tip is not proven on the default
/// branch is a collision before the open-PR leg is even considered.
#[must_use]
pub fn existing_branch_verdict(
    issue: u32,
    branch: &str,
    probe: BranchProbe,
    head: Option<PreservedHead>,
    linked: Option<OpenPrProbe>,
) -> Verdict {
    let sha = match &probe {
        BranchProbe::Exists { sha, .. } => sha.clone(),
        _ => return verdict_for(branch, probe),
    };
    let Some(head) = head else {
        let mut v = verdict_for(branch, probe);
        v.stderr.push_str(
            " It is not a closed-unmerged or merged PR's preserved head (no such PR, an open PR \
             on it, a tip moved past the PR head, or the forge could not be asked).",
        );
        return v;
    };
    if let PreservedHead::Merged {
        pr,
        on_default_branch,
    } = &head
    {
        let unproven = match on_default_branch {
            Some(true) => None,
            Some(false) => Some("it is NOT an ancestor of origin/<default branch>"),
            None => Some(
                "the ancestry check could not be answered: the commit or origin/<default branch> \
                 is not locally reachable, or the default branch does not resolve",
            ),
        };
        if let Some(why) = unproven {
            let mut v = verdict_for(branch, probe);
            v.stderr.push_str(&format!(
                " It is the head of merged PR #{pr}, but {why} — a squash or rebase merge leaves \
                 the PR head off the default branch, and an unanswerable check never loosens the \
                 verdict (#16198)."
            ));
            return v;
        }
    }
    let (kind, pr) = match &head {
        PreservedHead::Closed { pr } => ("closed", pr),
        PreservedHead::Merged { pr, .. } => ("merged", pr),
    };
    let note = match linked {
        Some(OpenPrProbe::NoneOpen) => {
            return match &head {
                PreservedHead::Closed { pr } => closed_pr_head_verdict(branch, &sha, pr),
                PreservedHead::Merged { pr, .. } => merged_pr_head_verdict(branch, &sha, pr),
            };
        }
        Some(OpenPrProbe::Open(open)) => format!(
            " It heads {kind} PR #{pr}, but issue #{issue} already has open linked PR #{open} — \
             a competing PR."
        ),
        Some(OpenPrProbe::ProbeFailed) | None => format!(
            " It heads {kind} PR #{pr}, but whether issue #{issue} has an open linked PR could \
             not be verified — failing closed."
        ),
    };
    let mut v = verdict_for(branch, probe);
    v.stderr.push_str(&note);
    v
}

/// Classify one `git ls-remote --heads origin feature/issue-N` result. Pure.
#[must_use]
pub(crate) fn classify_ls_remote(success: bool, stdout: &str) -> LsRemote {
    if !success {
        return LsRemote::Failed;
    }
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return LsRemote::Absent;
    }
    // `git ls-remote` prints "<sha>\t<ref>" per line; the SHA is whatever
    // precedes the first run of whitespace on the first matching line.
    match trimmed
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
    {
        Some(sha) if !sha.is_empty() => LsRemote::Exists(sha.to_string()),
        _ => LsRemote::Absent,
    }
}

/// Best-effort commit-committer-date lookup (`git log -1 --format=%cI <sha>`)
/// against whatever objects are already locally reachable. Deliberately never
/// fetches — see the module doc's "No commit-date fetch" section. `None` on
/// any failure (missing object, non-zero exit, unparseable/empty output) is
/// not itself a probe failure; the caller already has a verified `Exists`
/// answer and simply falls back to the SHA on stdout.
fn read_commit_timestamp(git_bin: &Path, root: &Path, sha: &str) -> Option<String> {
    let mut cmd = Command::new(git_bin);
    cmd.arg("log")
        .arg("-1")
        .arg("--format=%cI")
        .arg(sha)
        .current_dir(root);
    let out = crate::proc_exec::output(&mut cmd).ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// The probe: `git ls-remote --heads origin <branch>`, then, only on a
/// verified `Exists`, the best-effort local commit-date lookup above.
/// `branch` must already have passed [`crate::refname::check_refname`].
pub(crate) fn probe_remote_branch(git_bin: &Path, root: &Path, branch: &str) -> BranchProbe {
    let mut cmd = Command::new(git_bin);
    cmd.arg("ls-remote")
        .arg("--heads")
        .arg("origin")
        .arg("--")
        // Fully qualified so the tail-matching pattern cannot also match a
        // `refs/heads/<prefix>/<branch>` ref — an exact-name question.
        .arg(format!("refs/heads/{branch}"))
        .current_dir(root);
    let out = match crate::proc_exec::output(&mut cmd) {
        Ok(out) => out,
        Err(_) => return BranchProbe::ProbeFailed,
    };
    match classify_ls_remote(out.status.success(), &String::from_utf8_lossy(&out.stdout)) {
        LsRemote::Failed => BranchProbe::ProbeFailed,
        LsRemote::Absent => BranchProbe::Absent,
        LsRemote::Exists(sha) => {
            let committed_at = read_commit_timestamp(git_bin, root, &sha);
            BranchProbe::Exists { sha, committed_at }
        }
    }
}

/// Parsed arguments of `loom-daemon forge check-branch` (#10027). Kept here,
/// not as inline fields on `ForgeCmd::CheckBranch`, so the flags this module
/// owns do not grow `forge_cmd.rs`.
pub struct CheckBranchArgs {
    /// Issue number whose branch is about to be pushed.
    pub issue: u32,
    /// `--branch NAME`; `None` probes the default `feature/issue-N`.
    pub branch: Option<String>,
    /// `--closed-pr-head`: opt into the closed-PR-head exemption (exit 6).
    pub closed_pr_head: bool,
}

/// Handle `loom-daemon forge check-branch <issue> [--branch NAME]
/// [--closed-pr-head]`. Never returns (exits the process with the code from
/// [`verdict_for`] / [`closed_pr_head_verdict`] / [`merged_pr_head_verdict`]).
///
/// Resolution is cwd-scoped, like `forge check-open-pr` / `forge
/// check-claim`: run it from inside the repository (a managed worktree
/// included) whose branch you are about to push. `LOOM_GIT_BIN`
/// overrides the `git` binary invoked (test seam), mirroring
/// `LOOM_GH_BIN`'s role for the `gh`-backed probes. An unresolvable cwd is
/// [`EX_PROBE_FAILED`] — never an `Err` the caller's generic error exit could
/// turn into a `1` that reads as a verified absence.
pub fn handle(args: CheckBranchArgs) -> Result<()> {
    let v = run(args);
    if !v.stdout.is_empty() {
        println!("{}", v.stdout);
    }
    eprintln!("{}", v.stderr);
    std::process::exit(v.code);
}

/// [`handle`]'s probe and verdict without the process exit, for the one
/// caller that runs this question in-process and maps the code itself: the
/// pre-push fence (`cli::lease_fence`, #17630), which used to shell out to
/// `forge check-branch --closed-pr-head` for exactly this answer.
pub(crate) fn run(args: CheckBranchArgs) -> Verdict {
    let CheckBranchArgs {
        issue,
        branch,
        closed_pr_head: closed_pr_head_check,
    } = args;
    let branch = branch.unwrap_or_else(|| default_branch(issue));
    if let Err(e) = crate::refname::check_refname(&branch) {
        return Verdict {
            code: EX_USAGE,
            stdout: String::new(),
            stderr: format!("loom-daemon forge check-branch: --branch {e}"),
        };
    }
    let Ok(root) = std::env::current_dir() else {
        return Verdict {
            code: EX_PROBE_FAILED,
            stdout: String::new(),
            stderr: format!(
                "loom-daemon forge check-branch: could not resolve the current directory; run it \
                 from inside the repository whose {branch} branch you are about to push. This is \
                 NOT a verified absence."
            ),
        };
    };
    let git_bin = PathBuf::from(std::env::var("LOOM_GIT_BIN").unwrap_or_else(|_| "git".into()));

    let probe = probe_remote_branch(&git_bin, &root, &branch);
    match &probe {
        BranchProbe::Exists { sha, .. } if closed_pr_head_check => {
            let prs = closed_pr_branch::forge_probe(&root, &branch);
            // The ancestry read is spent only on a proven merged head, and the
            // issue-keyed open-PR read only on a proven preserved head.
            let head = preserved_head(sha, &prs, || on_default_branch(&git_bin, &root, sha));
            let exempt = matches!(
                &head,
                Some(PreservedHead::Closed { .. })
                    | Some(PreservedHead::Merged {
                        on_default_branch: Some(true),
                        ..
                    })
            );
            let linked =
                exempt.then(|| crate::worktree_ops::gh::probe_open_linked_pr(&root, issue));
            existing_branch_verdict(issue, &branch, probe.clone(), head, linked)
        }
        _ => verdict_for(&branch, probe.clone()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // --- Pure verdict rendering ----------------------------------------------

    #[test]
    fn branch_exists_is_exit_zero_and_prints_the_timestamp_when_known() {
        let v = verdict(
            9447,
            BranchProbe::Exists {
                sha: "aef1c2d".to_string(),
                committed_at: Some("2026-09-29T03:48:22+00:00".to_string()),
            },
        );
        assert_eq!(v.code, 0);
        assert_eq!(v.stdout, "2026-09-29T03:48:22+00:00");
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
        assert!(v.stderr.contains("Hard-abort"), "{}", v.stderr);
        assert!(v.stderr.contains("Never create a suffix branch"), "{}", v.stderr);
    }

    #[test]
    fn branch_exists_falls_back_to_sha_when_timestamp_unknown() {
        let v = verdict(
            9447,
            BranchProbe::Exists {
                sha: "aef1c2d".to_string(),
                committed_at: None,
            },
        );
        assert_eq!(v.code, 0);
        assert_eq!(v.stdout, "aef1c2d");
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
    }

    #[test]
    fn verified_absence_is_exit_one_with_empty_stdout() {
        let v = verdict(42, BranchProbe::Absent);
        assert_eq!(v.code, EX_BRANCH_ABSENT);
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(v.stderr.contains("safe to push"), "{}", v.stderr);
    }

    #[test]
    fn probe_failure_fails_closed_and_is_distinguishable_from_absence() {
        let v = verdict(42, BranchProbe::ProbeFailed);
        assert_eq!(v.code, EX_PROBE_FAILED);
        assert_ne!(
            v.code, EX_BRANCH_ABSENT,
            "a probe failure must not share the verified-absence exit code"
        );
        assert!(v.stdout.is_empty(), "{:?}", v.stdout);
        assert!(
            !v.stderr.contains("safe to push"),
            "a failed probe must never read as an all-clear: {}",
            v.stderr
        );
        assert!(v.stderr.contains("NOT a verified absence"), "{}", v.stderr);
    }

    /// The three verdicts must occupy three distinct exit codes, and none may
    /// collide with the other `forge` surface codes a caller may also see.
    #[test]
    fn exit_codes_are_mutually_distinct() {
        let codes = [
            verdict(
                1,
                BranchProbe::Exists {
                    sha: "x".to_string(),
                    committed_at: None,
                },
            )
            .code,
            verdict(1, BranchProbe::Absent).code,
            verdict(1, BranchProbe::ProbeFailed).code,
            closed_pr_head_verdict("feature/issue-1", "x", "7").code,
            EX_USAGE,
        ];
        let mut sorted = codes.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 5, "{codes:?}");
        assert!(!codes.contains(&crate::forge_cmd::EX_FORGE_DECLINED), "{codes:?}");
        assert!(!codes.contains(&crate::forge_cmd::EX_FORGE_HEAD_MISMATCH), "{codes:?}");
        // A merged head shares the closed head's code on purpose (#16198): the
        // fence's `6` arm only needs "not a competing PR".
        assert_eq!(merged_pr_head_verdict("feature/issue-1", "x", "7").code, EX_CLOSED_PR_HEAD);
    }

    // --- classify_ls_remote (pure) --------------------------------------------

    #[test]
    fn classify_ls_remote_distinguishes_exists_absent_and_failed() {
        assert_eq!(
            classify_ls_remote(true, "aef1c2d\trefs/heads/feature/issue-42\n"),
            LsRemote::Exists("aef1c2d".to_string())
        );
        assert_eq!(classify_ls_remote(true, "\n"), LsRemote::Absent);
        assert_eq!(classify_ls_remote(true, ""), LsRemote::Absent);
        assert_eq!(classify_ls_remote(false, ""), LsRemote::Failed);
        // A non-zero exit with some stray stdout is still a failure, never a
        // verified `Exists` — success is load-bearing, not just non-empty
        // output.
        assert_eq!(
            classify_ls_remote(false, "aef1c2d\trefs/heads/feature/issue-42\n"),
            LsRemote::Failed
        );
    }

    // --- IO leg readers against a fake git (no network) -----------------------

    use tempfile::tempdir;

    fn write_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        crate::exec_test_support::write_executable(&path, format!("#!/usr/bin/env bash\n{body}"));
        path
    }

    #[test]
    fn probe_remote_branch_reports_absent_when_ls_remote_prints_nothing() {
        let dir = tempdir().unwrap();
        let git = write_exec(dir.path(), "git-absent.sh", "true");
        assert_eq!(probe_remote_branch(&git, dir.path(), "feature/issue-42"), BranchProbe::Absent);
    }

    #[test]
    fn probe_remote_branch_fails_closed_when_ls_remote_errors() {
        let dir = tempdir().unwrap();
        let git = write_exec(dir.path(), "git-fail.sh", "echo 'no network' >&2\nexit 128");
        assert_eq!(
            probe_remote_branch(&git, dir.path(), "feature/issue-42"),
            BranchProbe::ProbeFailed
        );
    }

    #[test]
    fn probe_remote_branch_fails_closed_when_the_binary_cannot_be_spawned() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert_eq!(
            probe_remote_branch(&missing, dir.path(), "feature/issue-42"),
            BranchProbe::ProbeFailed
        );
    }

    #[test]
    fn probe_remote_branch_reports_exists_with_timestamp_when_the_commit_is_locally_reachable() {
        let dir = tempdir().unwrap();
        let git = write_exec(
            dir.path(),
            "git-exists-with-log.sh",
            r#"case "$1" in
  ls-remote) echo "aef1c2d	refs/heads/feature/issue-42" ;;
  log) echo "2026-09-29T03:48:22+00:00" ;;
esac"#,
        );
        assert_eq!(
            probe_remote_branch(&git, dir.path(), "feature/issue-42"),
            BranchProbe::Exists {
                sha: "aef1c2d".to_string(),
                committed_at: Some("2026-09-29T03:48:22+00:00".to_string()),
            }
        );
    }

    #[test]
    fn probe_remote_branch_reports_exists_without_timestamp_when_the_commit_is_not_reachable() {
        let dir = tempdir().unwrap();
        let git = write_exec(
            dir.path(),
            "git-exists-no-log.sh",
            r#"case "$1" in
  ls-remote) echo "aef1c2d	refs/heads/feature/issue-42" ;;
  log) echo 'fatal: bad object aef1c2d' >&2; exit 128 ;;
esac"#,
        );
        assert_eq!(
            probe_remote_branch(&git, dir.path(), "feature/issue-42"),
            BranchProbe::Exists {
                sha: "aef1c2d".to_string(),
                committed_at: None,
            }
        );
    }

    #[test]
    fn probe_remote_branch_waits_out_a_fixture_still_open_for_writing() {
        let dir = tempdir().unwrap();
        let git = write_exec(
            dir.path(),
            "git-busy.sh",
            r#"case "$1" in
  ls-remote) echo "aef1c2d	refs/heads/feature/issue-42" ;;
  log) echo "2026-09-29T03:48:22+00:00" ;;
esac"#,
        );
        let writer = std::fs::OpenOptions::new().write(true).open(&git).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(writer);
        });
        crate::exec_test_support::reset_refused_execs();

        let probe = probe_remote_branch(&git, dir.path(), "feature/issue-42");
        releaser.join().unwrap();

        assert_eq!(
            probe,
            BranchProbe::Exists {
                sha: "aef1c2d".to_string(),
                committed_at: Some("2026-09-29T03:48:22+00:00".to_string()),
            }
        );
        assert!(
            crate::exec_test_support::take_refused_execs() >= 1,
            "the exec was never refused, so no wait was exercised"
        );
    }

    #[test]
    fn read_commit_timestamp_waits_out_a_fixture_still_open_for_writing() {
        let dir = tempdir().unwrap();
        let git = write_exec(dir.path(), "git-busy-log.sh", "echo 2026-09-29T03:48:22+00:00");
        let writer = std::fs::OpenOptions::new().write(true).open(&git).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(writer);
        });
        crate::exec_test_support::reset_refused_execs();

        let timestamp = read_commit_timestamp(&git, dir.path(), "aef1c2d");
        releaser.join().unwrap();

        assert_eq!(timestamp.as_deref(), Some("2026-09-29T03:48:22+00:00"));
        assert!(
            crate::exec_test_support::take_refused_execs() >= 1,
            "the exec was never refused, so no wait was exercised"
        );
    }

    // --- the ancestry read behind a merged head (#16198) -----------------------

    #[test]
    fn is_ancestor_of_maps_only_gits_own_two_definite_answers() {
        let dir = tempdir().unwrap();
        let yes = write_exec(dir.path(), "git-ancestor.sh", "exit 0");
        assert_eq!(
            is_ancestor_of(&yes, dir.path(), "aef1c2d", "refs/remotes/origin/main"),
            Some(true)
        );
        let no = write_exec(dir.path(), "git-not-ancestor.sh", "exit 1");
        assert_eq!(
            is_ancestor_of(&no, dir.path(), "aef1c2d", "refs/remotes/origin/main"),
            Some(false)
        );
        // A missing object, an unresolvable base ref, any other git failure, a
        // git that cannot even be spawned: unanswerable — never "not an
        // ancestor" (which would be a definite answer) and never "is one".
        let err = write_exec(
            dir.path(),
            "git-err.sh",
            "echo 'fatal: Not a valid object name aef1c2d' >&2\nexit 128",
        );
        assert_eq!(is_ancestor_of(&err, dir.path(), "aef1c2d", "refs/remotes/origin/main"), None);
        let missing = dir.path().join("does-not-exist");
        assert_eq!(
            is_ancestor_of(&missing, dir.path(), "aef1c2d", "refs/remotes/origin/main"),
            None
        );
    }

    #[test]
    fn is_ancestor_of_waits_out_a_fixture_still_open_for_writing() {
        let dir = tempdir().unwrap();
        let git = write_exec(dir.path(), "git-busy-ancestor.sh", "exit 1");
        let writer = std::fs::OpenOptions::new().write(true).open(&git).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(writer);
        });
        crate::exec_test_support::reset_refused_execs();

        let answer = is_ancestor_of(&git, dir.path(), "aef1c2d", "refs/remotes/origin/main");
        releaser.join().unwrap();

        // A refused exec must not read as git's own definite "not an ancestor"
        // before the wait ends; after it, the real exit 1 is `Some(false)`.
        assert_eq!(answer, Some(false));
        assert!(
            crate::exec_test_support::take_refused_execs() >= 1,
            "the exec was never refused, so no wait was exercised"
        );
    }

    #[test]
    fn is_ancestor_of_asks_git_for_exactly_two_revisions_behind_a_double_dash() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("args.log");
        let git = write_exec(
            dir.path(),
            "git-log-args.sh",
            &format!("printf '%s\\n' \"$@\" > '{}'\n", log.display()),
        );
        is_ancestor_of(&git, dir.path(), "aef1c2d", "refs/remotes/origin/main");
        let args = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "merge-base",
                "--is-ancestor",
                "--",
                "aef1c2d",
                "refs/remotes/origin/main"
            ],
            "{args}"
        );
    }

    // --- --branch (#10027) -----------------------------------------------------

    #[test]
    fn default_branch_is_feature_issue_n() {
        assert_eq!(default_branch(10027), "feature/issue-10027");
        assert_eq!(
            verdict(42, BranchProbe::Absent),
            verdict_for("feature/issue-42", BranchProbe::Absent)
        );
    }

    #[test]
    fn verdict_for_names_the_requested_branch_not_the_default() {
        let v = verdict_for(
            "topic/mining-log",
            BranchProbe::Exists {
                sha: "aef1c2d".to_string(),
                committed_at: None,
            },
        );
        assert_eq!(v.code, 0);
        assert!(v.stderr.contains("topic/mining-log"), "{}", v.stderr);
        assert!(!v.stderr.contains("feature/issue-"), "{}", v.stderr);
    }

    #[test]
    fn probe_remote_branch_asks_git_about_the_exact_requested_ref() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("args.log");
        let git = write_exec(
            dir.path(),
            "git-log-args.sh",
            &format!("printf '%s\\n' \"$@\" > '{}'\n", log.display()),
        );
        assert_eq!(probe_remote_branch(&git, dir.path(), "topic/x"), BranchProbe::Absent);
        let args = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            ["ls-remote", "--heads", "origin", "--", "refs/heads/topic/x"],
            "{args}"
        );
    }

    // --- --closed-pr-head (#10027) -----------------------------------------------

    fn pr(number: &str, state: &str, head: &str, merged: bool) -> closed_pr_branch::Pr {
        closed_pr_branch::Pr {
            number: number.to_string(),
            state: state.to_string(),
            head_sha: head.to_string(),
            url: String::new(),
            merged,
        }
    }

    #[test]
    fn a_closed_unmerged_prs_preserved_head_is_not_a_collision() {
        let probe = closed_pr_branch::Probe::Answered(vec![pr("721", "CLOSED", "aef1c2d", false)]);
        assert_eq!(closed_pr_head("aef1c2d", &probe), Some("721".to_string()));
        let v = closed_pr_head_verdict("feature/issue-42", "aef1c2d", "721");
        assert_eq!(v.code, EX_CLOSED_PR_HEAD);
        assert_eq!(v.stdout, "721");
        assert!(v.stderr.contains("CLOSED WITHOUT MERGING"), "{}", v.stderr);
        assert!(!v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
    }

    /// The #9447 shape: a racing claimant's fresh push has no PR yet. Absent
    /// positive closed-PR evidence, it stays a collision.
    #[test]
    fn a_racing_claimants_fresh_push_with_no_pr_is_still_a_collision() {
        let probe = closed_pr_branch::Probe::Answered(vec![]);
        assert_eq!(closed_pr_head("aef1c2d", &probe), None);
    }

    #[test]
    fn an_open_pr_on_the_branch_is_still_a_collision() {
        let probe = closed_pr_branch::Probe::Answered(vec![
            pr("721", "CLOSED", "aef1c2d", false),
            pr("900", "OPEN", "aef1c2d", false),
        ]);
        assert_eq!(closed_pr_head("aef1c2d", &probe), None);
    }

    #[test]
    fn a_tip_moved_past_the_closed_head_is_still_a_collision() {
        let probe = closed_pr_branch::Probe::Answered(vec![pr("721", "CLOSED", "old0000", false)]);
        assert_eq!(closed_pr_head("aef1c2d", &probe), None);
    }

    #[test]
    fn a_merged_prs_head_is_not_treated_as_closed_unmerged() {
        let probe = closed_pr_branch::Probe::Answered(vec![pr("721", "CLOSED", "aef1c2d", true)]);
        assert_eq!(closed_pr_head("aef1c2d", &probe), None);
    }

    #[test]
    fn an_unavailable_forge_keeps_the_collision_fail_closed() {
        assert_eq!(closed_pr_head("aef1c2d", &closed_pr_branch::Probe::Unavailable), None);
    }

    // --- a merged PR's retained head (#16198) ----------------------------------

    #[test]
    fn a_merged_prs_retained_head_matches() {
        let probe = closed_pr_branch::Probe::Answered(vec![pr("7900", "MERGED", "aef1c2d", true)]);
        assert_eq!(merged_pr_head("aef1c2d", &probe), Some("7900".to_string()));
    }

    /// The tip equals a merged head, but a later open PR heads the branch too:
    /// live work, so not a dead head.
    #[test]
    fn a_merged_head_with_an_open_pr_on_the_branch_is_not_a_match() {
        let probe = closed_pr_branch::Probe::Answered(vec![
            pr("7900", "MERGED", "aef1c2d", true),
            pr("8000", "OPEN", "aef1c2d", false),
        ]);
        assert_eq!(merged_pr_head("aef1c2d", &probe), None);
    }

    #[test]
    fn a_tip_moved_past_the_merged_head_is_not_a_match() {
        let probe = closed_pr_branch::Probe::Answered(vec![pr("7900", "MERGED", "old0000", true)]);
        assert_eq!(merged_pr_head("aef1c2d", &probe), None);
    }

    #[test]
    fn a_closed_unmerged_or_missing_pr_is_not_a_merged_match() {
        let closed = closed_pr_branch::Probe::Answered(vec![pr("721", "CLOSED", "aef1c2d", false)]);
        assert_eq!(merged_pr_head("aef1c2d", &closed), None);
        let none = closed_pr_branch::Probe::Answered(vec![]);
        assert_eq!(merged_pr_head("aef1c2d", &none), None);
    }

    #[test]
    fn an_unavailable_forge_is_not_a_merged_match() {
        assert_eq!(merged_pr_head("aef1c2d", &closed_pr_branch::Probe::Unavailable), None);
    }

    fn merged(pr: &str, on_default_branch: Option<bool>) -> PreservedHead {
        PreservedHead::Merged {
            pr: pr.to_string(),
            on_default_branch,
        }
    }

    fn closed(pr: &str) -> PreservedHead {
        PreservedHead::Closed { pr: pr.to_string() }
    }

    #[test]
    fn preserved_head_asks_ancestry_once_only_for_a_merged_head() {
        let merged_probe =
            closed_pr_branch::Probe::Answered(vec![pr("7900", "MERGED", "aef1c2d", true)]);
        let asked = std::cell::Cell::new(0u32);
        let head = preserved_head("aef1c2d", &merged_probe, || {
            asked.set(asked.get() + 1);
            Some(true)
        });
        assert_eq!(head, Some(merged("7900", Some(true))));
        assert_eq!(asked.get(), 1, "one ancestry read for a merged head");

        // Neither a closed-unmerged head nor no head at all spends the read.
        let closed_probe =
            closed_pr_branch::Probe::Answered(vec![pr("721", "CLOSED", "aef1c2d", false)]);
        asked.set(0);
        assert_eq!(
            preserved_head("aef1c2d", &closed_probe, || {
                asked.set(asked.get() + 1);
                Some(true)
            }),
            Some(closed("721"))
        );
        assert_eq!(
            preserved_head("aef1c2d", &closed_pr_branch::Probe::Answered(vec![]), || {
                asked.set(asked.get() + 1);
                Some(true)
            }),
            None
        );
        assert_eq!(asked.get(), 0, "no ancestry read without a merged head");
    }

    /// Two PRs at the same tip, one closed-unmerged and one merged: the
    /// pre-#16198 closed-head answer wins, byte for byte, and the ancestry
    /// read is never spent.
    #[test]
    fn a_closed_unmerged_head_outranks_a_merged_one_at_the_same_tip() {
        let probe = closed_pr_branch::Probe::Answered(vec![
            pr("7900", "MERGED", "aef1c2d", true),
            pr("721", "CLOSED", "aef1c2d", false),
        ]);
        assert_eq!(
            preserved_head("aef1c2d", &probe, || panic!("ancestry must not be asked")),
            Some(closed("721"))
        );
    }

    #[test]
    fn merged_pr_head_verdict_is_exit_six_with_its_own_diagnostic() {
        let v = merged_pr_head_verdict("feature/issue-42", "aef1c2d", "7900");
        assert_eq!(v.code, EX_CLOSED_PR_HEAD);
        assert_eq!(v.stdout, "7900");
        assert!(v.stderr.starts_with("MERGED_PR_HEAD:"), "{}", v.stderr);
        assert!(v.stderr.contains("PR #7900"), "{}", v.stderr);
        assert!(v.stderr.contains("MERGED,"), "{}", v.stderr);
        assert!(v.stderr.contains("fast-forward push"), "{}", v.stderr);
        assert!(!v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
        assert!(!v.stderr.contains("CLOSED WITHOUT MERGING"), "{}", v.stderr);
        assert!(!v.stderr.contains("different branch"), "{}", v.stderr);
    }

    // --- existing_branch_verdict: the issue-keyed open-PR leg (#10027, #16198) ---

    fn exists() -> BranchProbe {
        BranchProbe::Exists {
            sha: "aef1c2d".to_string(),
            committed_at: None,
        }
    }

    #[test]
    fn closed_head_with_no_open_linked_pr_is_exit_six() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            Some(closed("721")),
            Some(OpenPrProbe::NoneOpen),
        );
        assert_eq!(v.code, EX_CLOSED_PR_HEAD);
        assert_eq!(v.stdout, "721");
    }

    #[test]
    fn closed_head_but_an_open_linked_pr_elsewhere_is_still_a_collision() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            Some(closed("721")),
            Some(OpenPrProbe::Open(900)),
        );
        assert_eq!(v.code, 0);
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
        assert!(v.stderr.contains("open linked PR #900"), "{}", v.stderr);
    }

    #[test]
    fn closed_head_with_an_unanswered_open_pr_probe_fails_closed() {
        for linked in [Some(OpenPrProbe::ProbeFailed), None] {
            let v = existing_branch_verdict(
                42,
                "feature/issue-42",
                exists(),
                Some(closed("721")),
                linked,
            );
            assert_eq!(v.code, 0, "{}", v.stderr);
            assert!(v.stderr.contains("failing closed"), "{}", v.stderr);
        }
    }

    #[test]
    fn no_closed_head_evidence_is_a_collision_whatever_the_open_pr_leg_says() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            None,
            Some(OpenPrProbe::NoneOpen),
        );
        assert_eq!(v.code, 0);
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
    }

    #[test]
    fn merged_head_on_the_default_branch_with_no_open_linked_pr_is_exit_six() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            Some(merged("7900", Some(true))),
            Some(OpenPrProbe::NoneOpen),
        );
        assert_eq!(v.code, EX_CLOSED_PR_HEAD);
        assert_eq!(v.stdout, "7900");
        assert!(v.stderr.contains("MERGED_PR_HEAD:"), "{}", v.stderr);
    }

    #[test]
    fn merged_head_but_an_open_linked_pr_elsewhere_is_still_a_collision() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            Some(merged("7900", Some(true))),
            Some(OpenPrProbe::Open(900)),
        );
        assert_eq!(v.code, 0);
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
        assert!(v.stderr.contains("It heads merged PR #7900"), "{}", v.stderr);
        assert!(v.stderr.contains("open linked PR #900"), "{}", v.stderr);
    }

    #[test]
    fn merged_head_with_an_unanswered_open_pr_probe_fails_closed() {
        for linked in [Some(OpenPrProbe::ProbeFailed), None] {
            let v = existing_branch_verdict(
                42,
                "feature/issue-42",
                exists(),
                Some(merged("7900", Some(true))),
                linked,
            );
            assert_eq!(v.code, 0, "{}", v.stderr);
            assert!(v.stderr.contains("failing closed"), "{}", v.stderr);
        }
    }

    /// The squash/rebase-merge shape: a merged PR whose head never landed on
    /// the default branch. Pushing over it would still need a force, so it
    /// stays a collision even with a verified `NoneOpen`.
    #[test]
    fn a_merged_head_off_the_default_branch_stays_a_collision() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            Some(merged("7900", Some(false))),
            Some(OpenPrProbe::NoneOpen),
        );
        assert_eq!(v.code, 0);
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
        assert!(v.stderr.contains("head of merged PR #7900"), "{}", v.stderr);
        assert!(v.stderr.contains("NOT an ancestor"), "{}", v.stderr);
        assert!(!v.stderr.contains("MERGED_PR_HEAD"), "{}", v.stderr);
    }

    #[test]
    fn an_unanswerable_ancestry_check_stays_a_collision() {
        let v = existing_branch_verdict(
            42,
            "feature/issue-42",
            exists(),
            Some(merged("7900", None)),
            Some(OpenPrProbe::NoneOpen),
        );
        assert_eq!(v.code, 0);
        assert!(v.stderr.contains("BRANCH_COLLISION"), "{}", v.stderr);
        assert!(v.stderr.contains("could not be answered"), "{}", v.stderr);
        assert!(!v.stderr.contains("MERGED_PR_HEAD"), "{}", v.stderr);
    }

    #[test]
    fn existing_branch_verdict_passes_absent_and_failed_through_unchanged() {
        assert_eq!(
            existing_branch_verdict(42, "b", BranchProbe::Absent, None, None),
            verdict_for("b", BranchProbe::Absent)
        );
        // Even a proven head — closed, or merged and on the default branch —
        // with a verified NoneOpen cannot turn a failed probe into an exemption.
        for head in [closed("1"), merged("7900", Some(true))] {
            assert_eq!(
                existing_branch_verdict(
                    42,
                    "b",
                    BranchProbe::ProbeFailed,
                    Some(head),
                    Some(OpenPrProbe::NoneOpen)
                ),
                verdict_for("b", BranchProbe::ProbeFailed)
            );
        }
    }
}
