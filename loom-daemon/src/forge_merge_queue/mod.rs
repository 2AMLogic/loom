//! Merge-queue controls — opt-in via `champion.mergeMode` (#10255, Phase A of epic #9978).
//!
//! What lands here, and nothing more:
//!
//! - [`mode`] — the one per-repo setting, `champion.mergeMode`
//!   (`direct` | `queue`, default `direct`, unknown values rejected).
//! - [`ops`] — typed, idempotent enqueue / dequeue / status against the
//!   [`ops::QueueApi`] seam, with the approved-head precondition.
//! - [`github`] — the GitHub [`ops::QueueApi`] (GraphQL via the counted `gh`
//!   facade).
//! - [`preflight`] — capability preflight with distinct failure kinds.
//! - [`authz`] — the fail-closed authorization protocol (#10256, Phase B1);
//!   [`group_authz`] extends it to whole merge groups, concludes last, and
//!   re-fails passed groups on revocation (#10256, Phase B4; not wired yet).
//! - [`lifecycle`] (+ [`forge`], [`grants`], [`removal`], [`events`],
//!   [`gh_lifecycle`], [`lifecycle_cli`]) — the guard-preserving handoff,
//!   drop/merge reconciliation, revocation before Loom-owned transitions and
//!   deduplicated telemetry (#10256, Phase B2). Called by `merge-pr.sh`, the
//!   daemon's claim-reconciliation pass and the verdict-invalidation paths,
//!   all of which return before any forge call in `direct` mode.
//! - [`group_schedule`] — the daemon's own interval for authorizing live merge
//!   groups, independent of claim reconciliation (#17666).
//! - [`handle`] — `loom-daemon forge merge-queue …`, for operators and tests.
//!
//! # Opt-in by `champion.mergeMode`
//!
//! [`QUEUE_EXECUTION_ENABLED`] is a compile-time `true` (Phase C pilot,
//! #12323). Execution is still opt-in: under `direct` (the default) every
//! mutating entry point refuses with `NOT_QUEUE_MODE` before any forge call,
//! so only a repo that sets `champion.mergeMode=queue` reaches the queue API. The daemon tick
//! and the stale-verdict paths call the lifecycle (no-ops in direct mode).
//! Champion's merge step (batch and targeted `--pr`) calls `forge merge-queue
//! step` before `merge-pr.sh` (#10256 Phase B3); `merge-pr.sh` itself does not
//! invoke the handoff. The
//! read-only `status`, `forecast`, `preflight`, and `mode` verbs are always
//! available. [`forecast`] replays the queue locally with `git merge-tree`
//! (#16047).
//!
//! # CLI exit codes
//!
//! | Exit | Meaning |
//! |---|---|
//! | `0` | success (including idempotent no-ops; preflight: capable) |
//! | `1` | the operation was answered and failed (preflight: not capable) |
//! | `2` | invalid `champion.mergeMode` / usage |
//! | `3` | could not determine (rate limit, unreadable config, transport) |
//! | `4` | refused before any forge call (`NOT_QUEUE_MODE` / `EXECUTION_DORMANT`) |

pub mod authz;
pub mod clear_gate;
mod closed_issue_claims;
pub mod events;
pub mod forecast;
pub mod forge;
pub mod gh_lifecycle;
pub mod github;
pub mod grants;
pub mod group_authz;
pub mod group_github;
pub mod group_run;
pub mod group_schedule;
pub mod lifecycle;
pub mod lifecycle_cli;
pub mod mode;
pub mod ops;
pub mod preflight;
pub mod removal;
pub mod status_command;
pub mod status_route;

use std::path::PathBuf;

use crate::forge_cmd::{detect_forge, gh_bin, repo_nwo, ForgeType};
use clap::Subcommand;
use mode::{resolve_merge_mode, MergeMode, MergeModeError, ResolvedMergeMode};
use ops::{DequeueOutcome, EnqueueOutcome, QueueError};
use preflight::CapabilityError;

/// Execution gate. Flipped for the Phase C live pilot (#12323, #10257); the
/// per-repo opt-in is `champion.mergeMode=queue`, which defaults to `direct`.
pub const QUEUE_EXECUTION_ENABLED: bool = true;

const PREFIX: &str = "merge-queue:";

/// One `forge merge-queue` verb (also its clap surface, #15626). `mode`,
/// `preflight` and `status` are read-only; `enqueue`/`dequeue` refuse (exit 4)
/// under `champion.mergeMode=direct` (the default). Exit codes: 0 ok, 1 failed
/// / not capable, 2 invalid config or usage, 3 could not determine, 4 refused
/// before any forge call.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum MergeQueueCmd {
    /// Print the resolved `champion.mergeMode` (env `LOOM_MERGE_MODE` >
    /// config > default `direct`), its source, and the execution gate.
    Mode,
    /// Capability preflight: is there an active `merge_queue` rule with
    /// required status checks on the branch? Never writes; never falls back.
    Preflight {
        /// Repository, `owner/repo`. Default: the repository of the CWD.
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
        /// Branch to check. Default: the repository's default branch.
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
    },
    /// Read a PR's head and merge-queue entry.
    Status {
        #[arg(value_name = "PR")]
        pr: u32,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// Rehearse the live merge queue (#16047): replay every queued head, in
    /// position order, onto the default branch with `git merge-tree` and
    /// report per entry `clean`, `conflict` (with paths), `unknown` (with a
    /// reason) or `stale`. Reads only: no forge mutation, no change to the
    /// working tree, index, `HEAD` or `FETCH_HEAD`; fetching the base may
    /// fast-forward `refs/remotes/origin/<branch>`, as any fetch would.
    /// Exit 0 once every entry answered, 3 when any is `stale` or `unknown`.
    Forecast {
        /// Repository, `owner/repo`. Default: the repository of the CWD.
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// Enqueue a PR pinned to the approved head (`expectedHeadOid`).
    /// Idempotent.
    Enqueue {
        #[arg(value_name = "PR")]
        pr: u32,
        /// The full 40-character head SHA the Judge approved.
        #[arg(long, value_name = "SHA")]
        approved_sha: String,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// Remove a PR from the merge queue. Idempotent.
    Dequeue {
        #[arg(value_name = "PR")]
        pr: u32,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// #10256: reconcile a PR with the queue (`merge-pr.sh` calls this with
    /// `--pr`), or every pending queued PR (no `--pr`). Confirms merges,
    /// comments and routes drops with GitHub's verified reason, revokes and
    /// dequeues a queued PR that lost its authorization. Prints
    /// `LOOM-MERGE-QUEUE-DIRECT` and exits 0 in direct mode without any forge
    /// call. Exit 7 = queued/dropped (not merged, nothing wrong), 3 = could
    /// not determine (do not merge).
    Reconcile {
        #[arg(long, value_name = "PR")]
        pr: Option<u32>,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
        /// Only report the mode; read and write nothing (dry runs).
        #[arg(long)]
        mode_only: bool,
    },
    /// #10256: authorize and enqueue an approved PR after every direct merge
    /// guard passed. Refuses (exit 4) in direct mode;
    /// refuses unless the ruleset requires `loom/merge-authorization`. Exit 7
    /// = handed off (NOT merged). Never falls back to a direct merge.
    Handoff {
        #[arg(value_name = "PR")]
        pr: u32,
        #[arg(long, value_name = "SHA")]
        approved_sha: String,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// #10256: the Champion's one call at the merge point: `reconcile`, then
    /// `handoff` only when reconcile says continue. Direct mode prints
    /// `LOOM-MERGE-QUEUE-DIRECT` and exits 0 (run `merge-pr.sh` as before);
    /// any other first line means do NOT run `merge-pr.sh`.
    Step {
        #[arg(value_name = "PR")]
        pr: u32,
        #[arg(long, value_name = "SHA")]
        approved_sha: String,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// #10256: revoke the queue authorization and dequeue BEFORE a Loom-owned
    /// transition (verdict invalidation, review claim, operator hold). Exit 0
    /// when the transition may proceed (and always in direct mode).
    Revoke {
        #[arg(value_name = "PR")]
        pr: u32,
        /// Short token recorded in the revoke marker, e.g. `stale-verdict`.
        #[arg(long, default_value = "transition")]
        reason: String,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// Evaluate `loom/merge-authorization` for a merge-group commit and
    /// publish through the daemon's trusted writer or its enrolled broker.
    /// Exit 0 means success, 1 failure, and 6 pending. Exit 3 means the
    /// status is unconfirmed. A first publication may still be missing,
    /// and an earlier success on the same SHA may still permit a merge.
    GroupCheck {
        #[arg(long, value_name = "SHA")]
        commit: String,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
    /// #10256: the required `loom/merge-authorization` check body for the PR
    /// head a merge group was built from. Exit 0 = success, 1 = failure
    /// (any unknown fact, outage or forge error fails).
    AuthorizeCheck {
        #[arg(value_name = "PR")]
        pr: u32,
        #[arg(long, value_name = "SHA")]
        pr_head: String,
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
}

impl MergeQueueCmd {
    /// Whether this verb can reach the forge, given the resolved
    /// `champion.mergeMode`, and so must pass `loom-tools`' mode gate (design
    /// §10.3, #14520). Mirrors [`run`]'s own
    /// short circuits, by effect:
    ///
    /// - an invalid mode is answered (exit 2) before anything else runs, for
    ///   every verb;
    /// - `reconcile --mode-only` reads and writes nothing in any mode;
    /// - in `direct` mode `reconcile` and `step` print their
    ///   `LOOM-MERGE-QUEUE-DIRECT` sentinel before the forge is identified;
    /// - `enqueue`, `dequeue`, `handoff` and `revoke` are vetted by
    ///   `write_target` (a credential probe against the target) *before* the
    ///   handler's direct-mode refusal, so they reach the forge in every mode;
    /// - `mode`, `preflight`, `status`, `forecast`, `group-check` and
    ///   `authorize-check` are mode-independent and always may.
    #[must_use]
    pub(crate) fn reaches_forge(&self, mode: &Result<ResolvedMergeMode, MergeModeError>) -> bool {
        let Ok(resolved) = mode else {
            return false;
        };
        match self {
            Self::Reconcile {
                mode_only: true, ..
            } => false,
            Self::Reconcile { .. } | Self::Step { .. } => resolved.mode == MergeMode::Queue,
            Self::Mode
            | Self::Preflight { .. }
            | Self::Status { .. }
            | Self::Forecast { .. }
            | Self::Enqueue { .. }
            | Self::Dequeue { .. }
            | Self::Handoff { .. }
            | Self::Revoke { .. }
            | Self::GroupCheck { .. }
            | Self::AuthorizeCheck { .. } => true,
        }
    }
}

/// Exit code for a [`QueueError`].
#[must_use]
pub fn queue_exit_code(e: &QueueError) -> i32 {
    match e {
        QueueError::NotQueueMode | QueueError::ExecutionDormant => 4,
        QueueError::InvalidSha { .. } => 2,
        QueueError::RateLimited { .. } | QueueError::Forge { .. } => 3,
        _ => 1,
    }
}

/// Exit code for a [`CapabilityError`].
#[must_use]
pub fn capability_exit_code(e: &CapabilityError) -> i32 {
    match e {
        CapabilityError::ConfigInaccessible { .. } | CapabilityError::RateLimited { .. } => 3,
        _ => 1,
    }
}

/// The process's output and exit code, computed without printing so the CLI
/// path is testable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
    pub code: i32,
}

impl Report {
    fn ok(line: String) -> Self {
        Self {
            stdout: vec![line],
            stderr: Vec::new(),
            code: 0,
        }
    }
    fn err(code: &str, msg: impl std::fmt::Display, exit: i32) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: vec![format!("{PREFIX} [{code}] {msg}")],
            code: exit,
        }
    }
    fn queue(e: &QueueError) -> Self {
        Self::err(e.code(), e, queue_exit_code(e))
    }
}

/// Where the CLI gets its environment from — real in production, injected
/// in tests.
pub struct Env {
    pub forge: ForgeType,
    pub gh: String,
    pub default_repo: Option<String>,
    pub mode: Result<ResolvedMergeMode, mode::MergeModeError>,
    pub execution_enabled: bool,
    /// Workspace root (comment trust policy, telemetry log).
    pub root: PathBuf,
}

impl Env {
    /// The live environment for the current working directory.
    #[must_use]
    pub fn current() -> Self {
        let gh = gh_bin();
        let root = crate::repo_root::find_repo_root_from_cwd()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            forge: detect_forge(None),
            default_repo: None,
            mode: resolve_merge_mode(&root),
            execution_enabled: QUEUE_EXECUTION_ENABLED,
            gh,
            root,
        }
    }

    fn nwo(&self, repo: Option<&String>) -> Option<String> {
        repo.cloned()
            .or_else(|| self.default_repo.clone())
            .or_else(|| repo_nwo(&self.gh))
    }
}

fn unresolved_repo() -> Report {
    Report::err(
        "CONFIG_INACCESSIBLE",
        "no forge repository could be resolved here; pass --repo OWNER/REPO",
        3,
    )
}

/// Run one verb against `env`.
#[must_use]
pub fn run(cmd: &MergeQueueCmd, env: &Env) -> Report {
    let mode = match &env.mode {
        Ok(m) => *m,
        Err(e) => return Report::err("INVALID_MERGE_MODE", e, 2),
    };
    // #10256: the lifecycle verbs answer `direct` before the forge is even
    // identified, so a Gitea or direct-mode `merge-pr.sh` is unaffected.
    if let Some(report) = lifecycle_cli::run(cmd, env, mode.mode) {
        return report;
    }
    // Mutations are refused before the forge is even identified, so direct
    // mode provably never reaches a queue API.
    if matches!(cmd, MergeQueueCmd::Enqueue { .. } | MergeQueueCmd::Dequeue { .. }) {
        if let Err(e) = ops::execution_gate(mode.mode, env.execution_enabled) {
            return Report::queue(&e);
        }
    }
    if env.forge == ForgeType::Gitea && *cmd != MergeQueueCmd::Mode {
        if let MergeQueueCmd::Preflight { .. } = cmd {
            let e = CapabilityError::UnsupportedForge {
                forge: "Gitea".to_string(),
            };
            return Report::err(e.code(), &e, capability_exit_code(&e));
        }
        return Report::queue(&QueueError::UnsupportedForge {
            forge: "Gitea".to_string(),
        });
    }
    match cmd {
        MergeQueueCmd::Mode => Report::ok(format!(
            "{PREFIX} mode={} source={} execution={}",
            mode.mode.as_str(),
            mode.source.as_str(),
            if env.execution_enabled {
                "enabled"
            } else {
                "dormant"
            }
        )),
        MergeQueueCmd::Preflight { repo, branch } => {
            let Some(nwo) = env.nwo(repo.as_ref()) else {
                return unresolved_repo();
            };
            match preflight::github_preflight(&env.gh, &nwo, branch.as_deref()) {
                Ok(c) => Report::ok(format!(
                    "{PREFIX} OK {nwo} '{}': merge_queue rule in ruleset(s) {:?}; required checks: {}",
                    c.branch,
                    c.queue_rulesets,
                    c.required_checks.join(", ")
                )),
                Err(e) => Report::err(e.code(), &e, capability_exit_code(&e)),
            }
        }
        MergeQueueCmd::Status { pr, repo } => with_api(env, repo.as_ref(), |api| {
            ops::status(api, *pr).map(|s| {
                let entry = s.entry.as_ref().map_or_else(
                    || "not-queued".to_string(),
                    |e| {
                        format!(
                            "queued state={} position={} queued_head={}",
                            e.state,
                            e.position
                                .map_or_else(|| "?".to_string(), |p| p.to_string()),
                            e.head_oid.as_deref().unwrap_or("?")
                        )
                    },
                );
                format!(
                    "{PREFIX} PR #{} {} head={} {entry}",
                    s.number,
                    s.state.as_str(),
                    s.head_oid
                )
            })
        }),
        MergeQueueCmd::Forecast { repo } => forecast::run(env, repo.as_ref()),
        MergeQueueCmd::Enqueue {
            pr,
            approved_sha,
            repo,
        } => with_api(env, repo.as_ref(), |api| {
            ops::guarded_enqueue(mode.mode, env.execution_enabled, api, *pr, approved_sha).map(
                |o| match o {
                    EnqueueOutcome::Enqueued { position } => {
                        format!("{PREFIX} PR #{pr} enqueued at {approved_sha} (position {position:?})")
                    }
                    EnqueueOutcome::AlreadyQueued { position } => format!(
                        "{PREFIX} PR #{pr} already queued at {approved_sha} (position {position:?}); nothing sent"
                    ),
                },
            )
        }),
        MergeQueueCmd::Dequeue { pr, repo } => with_api(env, repo.as_ref(), |api| {
            ops::guarded_dequeue(mode.mode, env.execution_enabled, api, *pr).map(|o| match o {
                DequeueOutcome::Dequeued => format!("{PREFIX} PR #{pr} dequeued"),
                DequeueOutcome::NotQueued => {
                    format!("{PREFIX} PR #{pr} was not queued; nothing sent")
                }
                DequeueOutcome::AlreadyMerged => {
                    format!("{PREFIX} PR #{pr} already merged; nothing to dequeue")
                }
            })
        }),
        // Answered by `lifecycle_cli::run` above.
        MergeQueueCmd::Reconcile { .. }
        | MergeQueueCmd::Handoff { .. }
        | MergeQueueCmd::Step { .. }
        | MergeQueueCmd::Revoke { .. }
        | MergeQueueCmd::GroupCheck { .. }
        | MergeQueueCmd::AuthorizeCheck { .. } => {
            Report::err("INTERNAL", "lifecycle verb was not dispatched", 1)
        }
    }
}

fn with_api(
    env: &Env,
    repo: Option<&String>,
    f: impl FnOnce(&dyn ops::QueueApi) -> Result<String, QueueError>,
) -> Report {
    let Some(nwo) = env.nwo(repo) else {
        return unresolved_repo();
    };
    match github::GhQueueApi::new(&env.gh, &nwo).and_then(|api| f(&api)) {
        Ok(line) => Report::ok(line),
        Err(e) => Report::queue(&e),
    }
}

/// `loom-daemon forge merge-queue …`: print the report and exit with its code.
pub fn handle(cmd: &MergeQueueCmd) -> ! {
    let report = run(cmd, &Env::current());
    for line in &report.stdout {
        println!("{line}");
    }
    for line in &report.stderr {
        eprintln!("{line}");
    }
    std::process::exit(report.code)
}

#[cfg(test)]
mod authz_tests;
#[cfg(test)]
mod group_authz_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod tests;
