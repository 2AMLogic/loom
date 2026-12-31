//! W2 of the workspace resync (#10718): the loop bound, the claim, and the
//! resync itself in a throwaway worktree. See the parent module for the
//! whole pass.

use std::path::Path;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};

use super::landing_span::{self, LandingPath};
use super::memory::{FailureKind, Resynced};
use super::supersede;
use super::waiver::Waived;
use super::{
    evaluate, git, record_failure, record_failure_at, stamp, Alert, Candidate, Env, Memory, Scan,
    WState, WorkspaceReport,
};
use crate::fleet_store::resync_claim::{stale_after, Acquire, Claimant, ForgeUnreachable, Held};
use crate::forge_merge_queue::gh_lifecycle::Landed;
use crate::init::payload::{resync_workspace_with, Payload, ResyncOutcome, ResyncRefusal};
use crate::install_compat::{Version, INSTALL_METADATA_PATH};

// ============================================================================
// The loop bound
// ============================================================================

/// Whether the loop bound lets this host resync a repo now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Bound {
    /// Yes.
    Clear,
    /// This repo was already resynced to the running version and is stale
    /// again. Never resynced a second time at this version.
    Loop(String),
}

/// The loop bound for the default branch at `commit`, which the caller knows
/// to be stale. It holds whatever made the repo stale again: a host running
/// the same version with a different payload, a person or a tool undoing the
/// resync, or a defect in the diff.
///
/// * This process resynced the repo to the running version already: `Loop`.
/// * The branch's recent history carries a resync commit for the running
///   version, from any host: `Loop`.
///
/// So a repo gets at most one daemon resync commit per version fleet-wide,
/// of each kind (#17974). `floor_only` marks a floor repair that leaves the
/// version stamp in place: it loops on any resync at this version,
/// its own kind included, so a tool that keeps rewriting the stamp gets one
/// commit and one alert, not one per tick; a file resync after a floor-only
/// commit at this version is still made, since that commit installed no
/// file. That is the whole bound (#10987 removed a 15-minute wait between
/// any two resync commits): a resync to another version is not a loop, and
/// a host never installs a version older than the repo's. Local: it reads
/// history already in the clone.
pub(super) fn bound(
    env: &Env<'_>,
    root: &Path,
    commit: &str,
    memory: &Memory,
    floor_only: bool,
) -> Result<Bound> {
    let version = env.running.to_string();
    // What makes this attempt a loop: any resync at this version, or only
    // one that installed files.
    let counts = |earlier: bool| floor_only || !earlier;
    if let Some(Resynced {
        commit: earlier,
        floor,
        ..
    }) = memory.resynced.get(root).filter(|r| r.version == version)
    {
        if counts(*floor) {
            return Ok(Bound::Loop(format!(
                "this host already resynced it to v{version} in {} and it is stale again",
                short(earlier)
            )));
        }
    }
    let past = git::past_resyncs(root, commit)?;
    if let Some(p) = past
        .iter()
        .find(|p| p.version == version && counts(p.floor))
    {
        return Ok(Bound::Loop(format!(
            "{} already resynced it to v{version} in {} and it is stale again",
            p.host,
            short(&p.commit)
        )));
    }
    Ok(Bound::Clear)
}

/// Say that the loop bound refused `report`'s repo: in the report, in the
/// log, and (once per repo and version) as a `resync-loop` alert.
fn refuse_loop(
    env: &Env<'_>,
    report: &mut WorkspaceReport,
    detail: &str,
    memory: &mut Memory,
    alerts: &mut Vec<Alert>,
) {
    let version = env.running;
    report.reason = Some(format!("resync-loop: {detail}; not resynced again at v{version}"));
    if !memory
        .noted
        .insert(format!("loop:{}:{version}", report.root.display()))
    {
        return;
    }
    log::error!(
        "workspace_resync: {}: resync-loop: {detail}; this host will not resync it again at \
         v{version}",
        report.repo.as_deref().unwrap_or("unknown repo")
    );
    alerts.push(Alert {
        root: report.root.clone(),
        repo: report.repo.clone(),
        kind: "resync-loop",
        failures: 1,
        detail: detail.to_string(),
        next_attempt: (env.clock)(),
    });
}

// ============================================================================
// W2
// ============================================================================

/// How a resync under the claim ended.
enum Done {
    /// One commit is on the default branch.
    Pushed {
        commit: String,
        floor: Option<Version>,
        floor_only: bool,
    },
    /// Nothing left to do at this commit: another host or a person did it.
    AlreadyCurrent(String),
    /// The re-read found a state this host never writes to.
    NoWrite(ResyncRefusal),
    /// Stopped before the push, on purpose. Not a failure.
    Aborted(String),
    /// The loop bound refused it once the claim was held.
    Loop(String),
    /// The branch moved on both tries. Next tick.
    Moved,
    /// A rule on the remote refused the push, and the pull-request route did
    /// not work either.
    Protected(String),
    /// A rule refused the push to the default branch, so the resync is
    /// waiting in a pull request (#12572): its number, URL and the rule.
    PrOpen(Option<u64>, String, String),
}

/// Releases the claim when dropped, so a panic or an early return inside the
/// resync does not leave it held for the stale window.
struct ClaimGuard<'a> {
    claimant: &'a Claimant<'a>,
    held: &'a Held,
    clock: &'a dyn Fn() -> DateTime<Utc>,
    nwo: &'a str,
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.claimant.release(self.held, (self.clock)()) {
            log::warn!(
                "workspace_resync: {}: could not release the claim ({e:#}); it expires on its own",
                self.nwo
            );
        }
    }
}

/// Try the claim for `candidate` and, if won, resync. Returns whether this
/// pass is done with W2 (so the remaining candidates wait a tick).
pub(super) fn attempt(
    env: &Env<'_>,
    candidate: &Candidate,
    report: &mut WorkspaceReport,
    memory: &mut Memory,
    scan: &mut Scan,
) -> bool {
    let root = report.root.clone();
    // Loom writes only to repositories it manages and can write (#9548). A
    // refusal is this host's standing, not a failure: another host may hold
    // a credential that can, so there is no backoff and no alert.
    if let Err(why) = (env.may_write)(&root, &candidate.nwo) {
        report.reason = Some(format!("not written from this host: {why}"));
        return false;
    }
    // The loop bound, before any claim: a refusal costs no forge request.
    match bound(env, &root, &candidate.commit, memory, candidate.floor.is_some()) {
        Ok(Bound::Clear) => {}
        Ok(Bound::Loop(detail)) => {
            refuse_loop(env, report, &detail, memory, &mut scan.alerts);
            return false;
        }
        Err(e) => {
            let detail = format!("{e:#}");
            record_failure(env, report, FailureKind::Other, &detail, memory, &mut scan.alerts);
            return false;
        }
    }
    // The disk floor, before any claim (#10995): the first thing done under
    // the claim is a fetch, and below the floor that fetch is skipped. So no
    // claim is taken for it and no forge request spent. Not a failure: no
    // backoff, no alert, and the next candidate (perhaps on another volume)
    // still gets its turn.
    if let Some(low) = crate::fetch_headroom::skip_reason(&root) {
        skip_low_disk(report, &low);
        return false;
    }
    // The gate again, immediately before the claim: classification may have
    // taken a while, and a pause or a roll may have started since.
    if let Err(why) = (env.gate)() {
        report.reason = Some(format!("{} before the claim", why.host_note()));
        return true;
    }
    let forge = (env.forge)(&root, &candidate.nwo);
    let version = env.running.to_string();
    let claimant = Claimant {
        read: forge.as_read(),
        write: forge.as_write(),
        repo: &candidate.nwo,
        host: env.host,
        version: &version,
        stale_after: stale_after(env.interval),
    };
    let acquired = git::tree_of(&root, &candidate.commit)
        .and_then(|tree| claimant.acquire(&tree, (env.clock)()));
    let held = match acquired {
        Ok(Acquire::Won(held)) => held,
        Ok(Acquire::HeldBy { host, since }) => {
            log::debug!("workspace_resync: {}: claim held by {host}", candidate.nwo);
            report.reason = Some(format!("claim held by {host} since {}", stamp(since)));
            return false;
        }
        Ok(Acquire::Lost(why)) => {
            log::debug!("workspace_resync: {}: {why}", candidate.nwo);
            report.reason = Some(format!("claim not taken this tick: {why}"));
            return false;
        }
        Err(e) => {
            fail_attempt(env, &candidate.nwo, report, &e.context("claim"), memory, scan);
            return true;
        }
    };
    let outcome = {
        let _claim = ClaimGuard {
            claimant: &claimant,
            held: &held,
            clock: env.clock,
            nwo: &candidate.nwo,
        };
        resync_under_claim(env, candidate, report, &claimant, &held, memory)
    };
    match outcome {
        Ok(Done::Pushed {
            commit,
            floor,
            floor_only,
        }) => {
            memory.backoff.remove(&root);
            if let Some(to) = floor {
                report.requires_daemon = Some(to.to_string());
            }
            if !floor_only {
                report.installed = Some(version.clone());
            }
            report.state = WState::W0;
            report.floor = None;
            report.reason = None;
            settle_current(env, &root, &candidate.branch, &commit, report, memory);
            memory.resynced.insert(
                root.clone(),
                Resynced {
                    version: version.clone(),
                    commit: commit.clone(),
                    floor: floor_only,
                },
            );
            let summary = match floor.filter(|_| floor_only) {
                Some(to) => format!("requires_daemon raised to {to}"),
                None => format!("resynced to v{version}"),
            };
            log::info!("workspace_resync: {}: {summary} ({commit})", candidate.nwo);
            report.reason = Some(format!("{summary} in {}", short(&commit)));
        }
        Ok(Done::AlreadyCurrent(commit)) => {
            memory.backoff.remove(&root);
            report.state = WState::W0;
            report.floor = None;
            report.reason = None;
            settle_current(env, &root, &candidate.branch, &commit, report, memory);
            if supersede::close_superseded(&claimant, env.running, None) {
                let owed = (candidate.nwo.clone(), commit);
                memory.unswept.insert(root.clone(), owed);
            }
            report.reason = Some("already current once the claim was held; no commit".to_string());
        }
        Ok(Done::NoWrite(refusal)) => {
            // W2's fetch read the repo (#11295).
            memory.clear_refused(&root);
            report.refuse(refusal);
        }
        Ok(Done::Aborted(why)) => {
            memory.clear_refused(&root);
            log::info!("workspace_resync: {}: resync abandoned: {why}", candidate.nwo);
            report.reason = Some(why);
        }
        Ok(Done::Loop(detail)) => refuse_loop(env, report, &detail, memory, &mut scan.alerts),
        Ok(Done::Moved) => {
            report.reason = Some("the default branch moved twice; retrying next tick".to_string());
        }
        Ok(Done::Protected(rule)) => {
            let detail = format!("push refused by a branch rule: {rule}");
            record_failure(env, report, FailureKind::Protected, &detail, memory, &mut scan.alerts);
        }
        Ok(Done::PrOpen(number, url, rule)) => {
            // Still `Protected`: the repo is not current until the PR merges,
            // so the alert stays raised and the 6 h backoff paces the next
            // look. W0 clears both.
            let pr = number.map_or(url.clone(), |n| format!("#{n} {url}"));
            let installed = report.installed.as_deref().unwrap_or("unknown");
            let detail = format!(
                "push refused by a branch rule: {rule}; resync pull request open: {pr} \
                 (installed v{installed}, target v{})",
                env.running
            );
            record_failure_at(
                env,
                report,
                FailureKind::Protected,
                &detail,
                memory,
                &mut scan.alerts,
                log::Level::Warn,
            );
            memory.mark_pr_open(&report.root);
            // Held: owed once the PR merges and no later attempt is made.
            if supersede::close_superseded(&claimant, env.running, number) {
                let owed = (candidate.nwo.clone(), candidate.commit.clone());
                memory.unswept.insert(root.clone(), owed);
            }
        }
        Err(e) => fail_attempt(env, &candidate.nwo, report, &e, memory, scan),
    }
    true
}

/// Retry the cleanup a hold left owed on a workspace that is now current,
/// under the claim like the first try (#18046).
pub(super) fn sweep_owed(env: &Env<'_>, workspaces: &[WorkspaceReport], memory: &mut Memory) {
    for report in workspaces.iter().filter(|w| w.state == WState::W0) {
        let root = &report.root;
        let Some((nwo, commit)) = memory.unswept.get(root).cloned() else {
            continue;
        };
        if (env.may_write)(root, &nwo).is_err() || (env.gate)().is_err() {
            continue;
        }
        let forge = (env.forge)(root, &nwo);
        let version = env.running.to_string();
        let claimant = Claimant {
            read: forge.as_read(),
            write: forge.as_write(),
            repo: &nwo,
            host: env.host,
            version: &version,
            stale_after: stale_after(env.interval),
        };
        let acquired =
            git::tree_of(root, &commit).and_then(|tree| claimant.acquire(&tree, (env.clock)()));
        let Ok(Acquire::Won(held)) = acquired else {
            continue;
        };
        let _claim = ClaimGuard {
            claimant: &claimant,
            held: &held,
            clock: env.clock,
            nwo: &nwo,
        };
        if !supersede::close_superseded(&claimant, env.running, None) {
            memory.unswept.remove(root);
        }
    }
}

/// Remember that `root` is current at `commit`, so the next tick asks nobody.
fn settle_current(
    env: &Env<'_>,
    root: &Path,
    branch: &str,
    commit: &str,
    report: &WorkspaceReport,
    memory: &mut Memory,
) {
    let version = env.running.to_string();
    memory.settle(root, branch, commit, &version, report);
}

/// Report a resync that was not tried because the checkout's volume is below
/// the disk floor (#10995). It says nothing about the remote or the repo, so
/// it is not counted anywhere: the state stays what classification found.
fn skip_low_disk(report: &mut WorkspaceReport, low: &str) {
    log::info!("workspace_resync: {}: low-disk: {low}", report.root.display());
    report.reason = Some(format!("low-disk: {low}"));
}

/// Count a failed attempt: an unreachable remote or forge for the host (one
/// alert for the outage), anything else against the repo. A fetch skipped
/// below the disk floor is not a failure and is counted against neither.
fn fail_attempt(
    env: &Env<'_>,
    nwo: &str,
    report: &mut WorkspaceReport,
    error: &anyhow::Error,
    memory: &mut Memory,
    scan: &mut Scan,
) {
    // The disk fell below the floor after the check in `attempt` (#10995).
    // The claim, if one was held, is already released by its guard.
    if let Some(low) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<git::LowDisk>())
    {
        skip_low_disk(report, &low.0);
        return;
    }
    let detail = format!("{error:#}");
    let unreachable = error.chain().any(|cause| {
        cause.downcast_ref::<git::Unreachable>().is_some()
            || cause.downcast_ref::<ForgeUnreachable>().is_some()
    });
    let refused = error
        .chain()
        .any(|cause| cause.downcast_ref::<git::Refused>().is_some());
    let kind = if unreachable {
        scan.no_answer(&report.root, nwo, &detail, memory);
        FailureKind::Unreachable
    } else if refused {
        FailureKind::Refused
    } else {
        FailureKind::Other
    };
    record_failure(env, report, kind, &detail, memory, &mut scan.alerts);
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

/// W2, with the claim held: re-read, apply in a throwaway worktree, commit,
/// push. A moved branch is retried once.
fn resync_under_claim(
    env: &Env<'_>,
    candidate: &Candidate,
    report: &mut WorkspaceReport,
    claimant: &Claimant<'_>,
    held: &Held,
    memory: &Memory,
) -> Result<Done> {
    for _ in 0..2 {
        // Everything is read again now that the claim is ours: another host
        // or a person may have resynced it, or a newer host moved it ahead.
        let commit = git::fetch(&report.root, &candidate.branch)?;
        if git::metadata_at(&report.root, &commit)?.is_none() {
            bail!("the install metadata is gone from origin/{}", candidate.branch);
        }
        // Classified afresh, not only gated: a write that is deferred (a
        // protected branch, an abort) reports and caches this state, and the
        // branch may have changed to one that holds dispatch.
        let root = report.root.clone();
        report.floor = None;
        report.refusal = None;
        report.reason = None;
        evaluate(env, &root, &candidate.branch, &commit, Ok(()), report)?;
        if let Some(refusal) = report.refusal.clone() {
            return Ok(Done::NoWrite(refusal));
        }
        let root = &report.root;
        let payload = env.payload.get()?;
        git::clean_stale_worktrees(root);
        // Removed when it goes out of scope, on every path out of the block.
        let worktree = git::add_worktree(root, &commit)?;
        let step = Step {
            env,
            candidate,
            root,
            worktree: worktree.path(),
            commit: &commit,
            claimant,
            held,
            memory,
        };
        match step.run(payload)? {
            Done::Moved => {}
            other => return Ok(other),
        }
    }
    Ok(Done::Moved)
}

/// One try at W2 inside the throwaway worktree.
struct Step<'a, 'e> {
    env: &'a Env<'e>,
    candidate: &'a Candidate,
    root: &'a Path,
    worktree: &'a Path,
    commit: &'a str,
    claimant: &'a Claimant<'a>,
    held: &'a Held,
    memory: &'a Memory,
}

impl Step<'_, '_> {
    fn run(&self, payload: &Payload) -> Result<Done> {
        let (env, root, worktree) = (self.env, self.root, self.worktree);
        let version = env.running.to_string();
        let (written, floor, floor_only, metadata_alone) =
            match resync_workspace_with(payload, worktree)? {
                ResyncOutcome::Refused(refusal) => return Ok(Done::NoWrite(refusal)),
                ResyncOutcome::Unchanged => {
                    return Ok(Done::AlreadyCurrent(self.commit.to_string()))
                }
                ResyncOutcome::FloorRaised { to } => {
                    (vec![INSTALL_METADATA_PATH.to_string()], Some(to), true, true)
                }
                ResyncOutcome::StampRecovered { floor } => {
                    (vec![INSTALL_METADATA_PATH.to_string()], floor, false, true)
                }
                ResyncOutcome::Applied { written } => (written, None, false, false),
            };
        let message = match floor.filter(|_| floor_only) {
            Some(to) => git::floor_message(env.host, &version, &to.to_string()),
            None => git::resync_message(env.host, &version),
        };
        let Some(new) = git::commit(worktree, root, &written, &message, metadata_alone)? else {
            return Ok(Done::AlreadyCurrent(self.commit.to_string()));
        };
        // There is something to push. The loop bound again, on the head that
        // was just read: another host may have resynced this version while
        // the claim was being taken.
        if let Bound::Loop(detail) = bound(env, root, self.commit, self.memory, floor_only)? {
            return Ok(Done::Loop(detail));
        }
        // The gate (which carries `paused`, a roll and the floor) and the
        // fence, immediately before the push. A roll that started since the
        // claim sets the drain flag; a claim that was taken over is no longer
        // ours.
        if let Err(why) = (env.gate)() {
            return Ok(Done::Aborted(format!("{} before the push", why.host_note())));
        }
        if let Err(why) = self.claimant.fence(self.held, (env.clock)())? {
            return Ok(Done::Aborted(format!("{why}; not pushing")));
        }
        Ok(match git::push(worktree, root, &self.candidate.branch)? {
            // What was committed is the payload's floor as re-read under
            // the claim; the candidate's is only what classification
            // expected.
            git::Push::Accepted => Done::Pushed {
                commit: new,
                floor,
                floor_only,
            },
            git::Push::NonFastForward => Done::Moved,
            git::Push::Protected(rule) => {
                self.open_pull_request(&new, &message, floor_only, rule)?
            }
        })
    }

    /// The default branch refuses a direct push (a merge queue, no bypass
    /// actor): push the same commit to `chore/loom-resync-v<version>`, or
    /// `…-floor` for a floor repair (never forced), and open a PR for it (#12572). Idempotent: an open PR from that
    /// branch is the answer, and nothing new is made. A branch the remote
    /// already retains proposes the resync only when it was built on the base
    /// this pass read ([`Self::check_retained_head`], #16139). A closed PR
    /// for the exact commit the branch would propose adjudicated it already,
    /// so no second one is opened for that commit (#16556). `Protected` when
    /// this route fails too.
    fn open_pull_request(
        &self,
        new: &str,
        message: &str,
        floor_only: bool,
        rule: String,
    ) -> Result<Done> {
        let failed = |why: String| Done::Protected(format!("{rule}; pull-request route: {why}"));
        let nwo = &self.candidate.nwo;
        match supersede::higher_open_resync(self.claimant, self.env.running) {
            Ok(Some((number, version))) => {
                return Ok(Done::Aborted(format!(
                    "newer resync PR #{number} (v{version}) is open"
                )));
            }
            Ok(None) => {}
            Err(e) => return Ok(Done::Aborted(format!("{e:#}"))),
        }
        let version = self.env.running.to_string();
        // A floor repair has its own branch: a squash merge can leave it
        // behind, never forced, and this version's file resync still needs one.
        let branch = if floor_only {
            git::floor_branch(&version)
        } else {
            git::resync_branch(&version)
        };
        let base = &self.candidate.branch;
        let owner = nwo.split('/').next().unwrap_or_default();
        let query = format!("head={owner}:{branch}&state=open&per_page=1");
        let existing = match supersede::list_pulls(self.claimant, &query) {
            Ok(pulls) => pulls,
            Err(e) => return Ok(Done::Aborted(format!("listing PRs for {branch}: {e:#}"))),
        };
        if let Some(pr) = existing.into_iter().next() {
            let number = Some(pr.number);
            let rule = self.land_pr(number, new, rule, false);
            let url = pr
                .html_url
                .unwrap_or_else(|| "(no URL in the reply)".to_string());
            return Ok(Done::PrOpen(number, url, rule));
        }
        // The commit the PR would propose: this pass's once the branch took
        // it; otherwise the head the remote retains.
        let proposed = match git::push(self.worktree, self.root, &branch) {
            Ok(git::Push::Accepted) => new.to_string(),
            // The remote kept its own head (never forced). Open the PR for it
            // only if it was built on the base this pass read.
            Ok(git::Push::NonFastForward) => match self.check_retained_head(&branch) {
                Ok(head) => head,
                Err(why) => return Ok(failed(why)),
            },
            Ok(git::Push::Protected(r)) => return Ok(failed(format!("pushing {branch}: {r}"))),
            Err(e) => return Ok(failed(format!("pushing {branch}: {e:#}"))),
        };
        // A closed PR for that exact commit, from this branch into this base,
        // already adjudicated it (#16556): another one is the same proposal
        // again. A history that cannot be read is no answer, so creation
        // waits for a pass that can read it.
        match supersede::closed_for_head(self.claimant, &branch, base, &proposed) {
            Ok(Some(number)) => {
                return Ok(failed(format!(
                    "PR #{number} proposed {} from {branch} and was closed; not opening another for \
                     that commit",
                    short(&proposed)
                )));
            }
            Ok(None) => {}
            Err(e) => return Ok(Done::Aborted(format!("{e:#}"))),
        }
        // Squash merges use the PR title and body. Preserve the proposed
        // commit's trailers so a floor repair leaves the file resync available.
        let message = if proposed == new {
            message.to_string()
        } else {
            match git::proposed_floor(self.root, &proposed)? {
                Some(floor) => git::floor_message(self.env.host, &version, &floor),
                None => git::resync_message(self.env.host, &version),
            }
        };
        let (title, body) = message.split_once("\n\n").unwrap_or((&message, ""));
        let created = self.claimant.write.write(
            "POST",
            &format!("repos/{nwo}/pulls"),
            &serde_json::json!({
                "title": title,
                "head": branch,
                "base": self.candidate.branch,
                "body": format!(
                    "The default branch refused a direct push ({rule}), so the \
                     resync is proposed here.\n\n{body}"
                ),
            }),
        );
        let pr: serde_json::Value = match created {
            Ok(reply) if (200..300).contains(&reply.status) => {
                serde_json::from_str(&reply.body).unwrap_or_default()
            }
            Ok(reply) => return Ok(failed(format!("opening the PR: HTTP {}", reply.status))),
            Err(e) => return Ok(failed(format!("opening the PR: {e:#}"))),
        };
        let number = pr_number(&pr);
        log::info!("workspace_resync: {nwo}: opened resync PR for {proposed}: {}", pr_url(&pr));
        let rule = self.land_pr(number, &proposed, rule, true);
        Ok(Done::PrOpen(number, pr_url(&pr), rule))
    }

    /// After a non-fast-forward push to `branch`, which the remote retains as
    /// it is: the head it retains, `Ok` when that head contains the base this
    /// pass read, so the PR an earlier try left unopened may be opened for
    /// it. `Err` carries the note otherwise (#16139): a head from an earlier
    /// base proposes a resync that conflicts with the default branch, and a
    /// head that could not be read is not trusted.
    fn check_retained_head(&self, branch: &str) -> std::result::Result<String, String> {
        let head = git::fetch(self.root, branch).map_err(|e| format!("reading {branch}: {e:#}"))?;
        match git::is_ancestor(self.root, self.commit, &head) {
            Ok(true) => Ok(head),
            Ok(false) => Err(format!(
                "{branch} is at {} and does not contain the current base {}; not opening a \
                 pull request for it",
                short(&head),
                short(self.commit)
            )),
            Err(e) => Err(format!("reading {branch} at {}: {e:#}", short(&head))),
        }
    }

    /// Land the resync PR on the waiver proof (#13487), or leave it to the
    /// ordinary lane: `loom:review-requested` (only on a PR this pass opened,
    /// `label_lane`), then the merge-queue hand-off (#13268). The proof is
    /// the daemon's own; the host gate is read again first, so a pause or a
    /// roll that began since the push holds it.
    fn land_pr(&self, number: Option<u64>, head: &str, rule: String, label_lane: bool) -> String {
        let nwo = &self.candidate.nwo;
        let waived = match number.and_then(|n| u32::try_from(n).ok()) {
            None => Waived::Lane("no PR number in the reply".to_string()),
            Some(n) => match (self.env.gate)() {
                Err(why) => Waived::Held(format!("{} before landing", why.host_note())),
                Ok(()) => (self.env.waive)(self.root, nwo, n),
            },
        };
        log::info!(
            "workspace_resync: {nwo}: resync PR {number:?}: {}: {}",
            waived.word(),
            waived.reason()
        );
        let note = format!("{}: {}", waived.word(), waived.reason());
        landing_span::emit(
            nwo,
            number,
            head,
            LandingPath::Waiver,
            landing_span::waiver_outcome(&waived),
        );
        if matches!(waived, Waived::Landed(_)) {
            return format!("{rule}; {note}");
        }
        if let (Some(n), true) = (number, label_lane) {
            // The label Judge and then Champion work from. A failure leaves a
            // PR a person can label; it is not worth abandoning the route.
            let labelled = self.claimant.write.write(
                "POST",
                &format!("repos/{nwo}/issues/{n}/labels"),
                &serde_json::json!({"labels": ["loom:review-requested"]}),
            );
            if !labelled.is_ok_and(|r| (200..300).contains(&r.status)) {
                log::warn!("workspace_resync: {nwo}: could not label resync PR #{n}");
            }
        }
        format!("{}; {note}", self.land(number, head, rule))
    }

    /// Hand the open resync PR to the merge queue from the daemon (#13268),
    /// and say how that stands after `rule`. Never an error: a PR that cannot
    /// land yet (no Judge approval, a red check) is retried on the next pass,
    /// and the Champion's installed path stays as the other way in.
    fn land(&self, number: Option<u64>, head: &str, rule: String) -> String {
        let Some(n) = number.and_then(|n| u32::try_from(n).ok()) else {
            return rule;
        };
        let nwo = &self.candidate.nwo;
        let landed = (self.env.land)(self.root, nwo, n);
        log::info!("workspace_resync: {nwo}: resync PR #{n}: landing {landed:?}");
        landing_span::emit(
            nwo,
            number,
            head,
            LandingPath::QueueHandoff,
            landing_span::queue_outcome(&landed),
        );
        format!("{rule}; landing: {}", landed_note(&landed))
    }
}

fn landed_note(landed: &Landed) -> String {
    match landed {
        Landed::NotQueueMode(why) => format!("not handed to a merge queue ({why})"),
        Landed::Waiting(why) => format!("waiting ({why})"),
        Landed::Queued => "queued".to_string(),
        Landed::Merged => "merged".to_string(),
        Landed::Failed(why) => format!("failed ({why})"),
    }
}

fn pr_number(pr: &serde_json::Value) -> Option<u64> {
    pr.get("number").and_then(serde_json::Value::as_u64)
}

fn pr_url(pr: &serde_json::Value) -> String {
    pr.get("html_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("(no URL in the reply)")
        .to_string()
}
