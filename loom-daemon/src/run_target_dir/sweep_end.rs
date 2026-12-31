//! Remove a daemon sweep's run dir when the sweep ends (issue #11031), and
//! its step scratch ([`crate::step_scratch`], issue #18035).
//!
//! A role-runner tick removes its own dir at run end ([`super::RunDirGuard`]).
//! A daemon sweep had nothing equivalent: `worker_spawn` derives the dir
//! (`<role>-<pid>-<ts>`) and then `exec()`s, so nothing in the spawn chain
//! survives to clean up, and the dir waited for the orphan sweep. On
//! loom-worker-1 (2026-10-09) that was about 50 GB of finished sweeps' dirs.
//!
//! The registry does see the end: the reaper's death path (a completed or
//! failed sweep) and `finish_cancel` (an operator cancel or a watchdog
//! auto-cancel, which runs before the watchdog's re-dispatch). Both call
//! [`reclaim_at_sweep_end`] with the sweep's pid and process group. The death
//! path calls it only once the dead leader's process group has drained
//! (#11076): until then the sweep is still live and its dir is in use.
//!
//! # Which dirs
//!
//! `exec()` keeps the pid along the whole spawn chain (`spawn-worker.sh` ->
//! `loom-daemon spawn-worker` -> the harness), so the pid the registry tracks
//! is the pid `provision` wrote into the marker. [`dirs_owned_by`] finds the
//! direct children of `<repo>/.loom/targets` whose marker names that pid.
//! Nothing has to be planned at dispatch or stored on the entry, and a dir
//! derived by an older binary is found the same way.
//!
//! # Gates (an unknown is a keep)
//!
//! The `.loom/targets` root is vetted exactly as the orphan sweep vets it
//! (a real directory chain inside the repo, never a symlink). Then, per dir:
//! the sweep's process group has no live member, the recorded owner is not
//! running ([`super::owner::running_owner`], which sees through pid reuse),
//! and no process holds anything open under the dir. A dir kept here is left
//! to [`crate::target_orphan_reclaim`], whose dead-owner tier collects it a
//! few minutes later.
//!
//! The removal runs on a detached thread, never under the registry lock: a
//! 26 GB tree takes seconds to unlink, and the group may need a moment to
//! drain after a cancel's SIGKILL.
//!
//! # Bytes on the step span
//!
//! The thread reports how much the dirs that passed every gate hold, once it
//! has measured them and before it unlinks them. A step's end takes that
//! report ([`take_step_bytes`]) for its `loom.sweep` close, waiting at most
//! [`SPAN_WAIT`]; a report that is not ready leaves the close without the
//! attributes, never with a zero.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Removal;

/// How long the reclaim thread waits for a sweep's process group to drain
/// before leaving the dir to the orphan sweep. Covers a cancel whose SIGKILL
/// has only just been sent. The reaper's death path has already waited for
/// the group (#11076), so there this returns at once unless that wait gave up.
pub const SWEEP_END_GROUP_GRACE: Duration = Duration::from_secs(120);

/// Every run dir directly under `<repo_root>/.loom/targets` whose owner marker
/// names `pid`. Empty when the root is missing or fails [`vet`]: a symlinked
/// `.loom/targets` holds somebody else's directories.
///
/// [`vet`]: crate::target_orphan_reclaim::vet_path_inside
#[must_use]
pub fn dirs_owned_by(repo_root: &Path, pid: u32) -> Vec<PathBuf> {
    let root = super::targets_root(repo_root);
    if pid == 0 || crate::target_orphan_reclaim::vet_path_inside(repo_root, &root).is_err() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| super::is_run_target_dir(path))
        .filter(|path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()))
        .filter(|path| {
            std::fs::symlink_metadata(path.join(super::OWNER_FILE)).is_ok_and(|m| m.is_file())
        })
        .filter(|path| super::owner_pid(path) == Some(pid))
        .collect()
}

/// The liveness inputs and the remover, injected so every gate is testable.
pub struct SweepEndProbes<'a> {
    /// Whether the sweep's process group still has a member.
    pub group_alive: &'a dyn Fn(u32) -> bool,
    /// Bare pid liveness for the recorded owner.
    pub owner_alive: &'a dyn Fn(u32) -> bool,
    /// The current start identity of a pid ([`super::owner::process_start_token`]).
    pub identity: &'a dyn Fn(u32) -> Option<String>,
    /// `Some(true)` held open, `Some(false)` free, `None` could not probe.
    pub open_handles: &'a dyn Fn(&Path) -> Option<bool>,
    pub remove: &'a dyn Fn(&Path) -> std::io::Result<()>,
}

/// Every gate on one dir of an ended sweep: why it is kept, or `None` when it
/// may be removed.
fn kept_because(dir: &Path, pgid: Option<u32>, probes: &SweepEndProbes<'_>) -> Option<String> {
    if let Some(pgid) = pgid.filter(|&g| (probes.group_alive)(g)) {
        return Some(format!("process group {pgid} still has a live member"));
    }
    if let Some(pid) = super::owner::running_owner_with(dir, probes.owner_alive, probes.identity) {
        return Some(format!("owner pid {pid} is still running"));
    }
    match (probes.open_handles)(dir) {
        Some(false) => None,
        Some(true) => Some("a process holds something open under it".to_string()),
        None => Some("the open-handle probe could not run".to_string()),
    }
}

fn remove_with(dir: &Path, probes: &SweepEndProbes<'_>) -> Removal {
    match (probes.remove)(dir) {
        Ok(()) => Removal::Removed,
        Err(e) => Removal::Failed(e.to_string()),
    }
}

/// Run every gate on one dir of an ended sweep and remove it when all pass.
pub fn reclaim_with(dir: &Path, pgid: Option<u32>, probes: &SweepEndProbes<'_>) -> Removal {
    match kept_because(dir, pgid, probes) {
        Some(why) => Removal::Kept(why),
        None => remove_with(dir, probes),
    }
}

/// Which of a step's outputs a dir is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirKind {
    /// A run's `CARGO_TARGET_DIR` under `.loom/targets`.
    RunTarget,
    /// A step's scratch dir ([`crate::step_scratch`]).
    Scratch,
    /// Regenerable Cargo profile folders inside `<worktree>/target`.
    WorktreeTarget,
}

impl DirKind {
    const fn category(self) -> &'static str {
        match self {
            Self::RunTarget => "sweep_end_run_dir",
            Self::Scratch => "sweep_end_step_scratch",
            Self::WorktreeTarget => "sweep_end_worktree_target",
        }
    }
}

/// What a sweep-end pass is removing, per kind. A kind with no dir to remove
/// is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reclaimed {
    pub run_target_bytes: Option<u64>,
    pub scratch_bytes: Option<u64>,
}

/// Measure every dir that passes the gates, report the totals, then remove
/// them, in the order given.
pub fn reclaim_all(
    label: &str,
    dirs: &[(DirKind, PathBuf)],
    pgid: Option<u32>,
    probes: &SweepEndProbes<'_>,
    report: &Sender<Reclaimed>,
) {
    use crate::step_scratch::worktree_target::{
        execute_plan, plan_strip, StripOutcome, StripPlan, StripProbes,
    };

    enum PendingAction<'a> {
        WholeDir(DirKind, &'a Path, u64),
        WorktreeStrip(StripPlan, PathBuf),
    }

    let mut planned = Reclaimed::default();
    let mut actions = Vec::new();
    let euid = crate::target_orphan_reclaim::current_euid();
    let wt_in_use = |target: &Path| {
        if !crate::worktree_ops::safety::find_processes_executing_within(target).is_empty() {
            return Some(true);
        }
        (probes.open_handles)(target)
    };
    let strip_probes = StripProbes {
        euid,
        in_use: &wt_in_use,
    };

    for (kind, dir) in dirs {
        if *kind == DirKind::WorktreeTarget {
            let target_dir = dir.join("target");
            if let Some(pgid) = pgid.filter(|&g| (probes.group_alive)(g)) {
                log_outcome(
                    label,
                    *kind,
                    &target_dir,
                    0,
                    &Removal::Kept(format!("process group {pgid} still has a live member")),
                );
                continue;
            }
            match plan_strip(dir, &strip_probes) {
                Ok(None) => {}
                Ok(Some(plan)) => {
                    planned.run_target_bytes =
                        Some(planned.run_target_bytes.unwrap_or(0) + plan.bytes);
                    actions.push(PendingAction::WorktreeStrip(plan, target_dir));
                }
                Err(why) => log_outcome(label, *kind, &target_dir, 0, &Removal::Kept(why)),
            }
            continue;
        }
        let size = crate::fs_util::tree_size_bytes(dir);
        if let Some(why) = kept_because(dir, pgid, probes) {
            log_outcome(label, *kind, dir, size, &Removal::Kept(why));
            continue;
        }
        let total = match kind {
            DirKind::RunTarget | DirKind::WorktreeTarget => &mut planned.run_target_bytes,
            DirKind::Scratch => &mut planned.scratch_bytes,
        };
        *total = Some(total.unwrap_or(0) + size);
        actions.push(PendingAction::WholeDir(*kind, dir, size));
    }
    // Nobody waits for a sweep that is not a step.
    let _ = report.send(planned);
    for action in actions {
        match action {
            PendingAction::WholeDir(kind, dir, size) => {
                let outcome = remove_with(dir, probes);
                if kind == DirKind::Scratch && outcome == Removal::Removed {
                    crate::step_scratch::unlink(dir);
                }
                log_outcome(label, kind, dir, size, &outcome);
            }
            PendingAction::WorktreeStrip(plan, target_dir) => match execute_plan(&plan, euid) {
                StripOutcome::Stripped { bytes, .. } => {
                    log_outcome(
                        label,
                        DirKind::WorktreeTarget,
                        &target_dir,
                        bytes,
                        &Removal::Removed,
                    );
                }
                StripOutcome::Failed { freed_bytes, error } => {
                    log_outcome(
                        label,
                        DirKind::WorktreeTarget,
                        &target_dir,
                        freed_bytes,
                        &Removal::Failed(error),
                    );
                }
                StripOutcome::Absent | StripOutcome::Kept(_) => {}
            },
        }
    }
}

/// Wait (up to `grace`) for `pgid` to drain. `true` once it has.
fn wait_for_group(pgid: Option<u32>, grace: Duration) -> bool {
    let Some(pgid) = pgid else { return true };
    let deadline = Instant::now() + grace;
    loop {
        if !super::process_group_alive(pgid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// A started sweep-end pass.
#[derive(Debug)]
pub struct SweepReclaim {
    handle: std::thread::JoinHandle<()>,
    report: Receiver<Reclaimed>,
}

impl SweepReclaim {
    /// Wait for the removals to finish.
    ///
    /// # Errors
    ///
    /// When the reclaim thread panicked.
    pub fn join(self) -> std::thread::Result<()> {
        self.handle.join()
    }

    /// What the pass is removing, waiting at most `wait`.
    #[must_use]
    pub fn reclaimed_within(&self, wait: Duration) -> Option<Reclaimed> {
        self.report.recv_timeout(wait).ok()
    }
}

/// Remove `dirs` on a detached thread. `None` (and no thread) with no dirs.
fn spawn_reclaim(
    label: &str,
    dirs: Vec<(DirKind, PathBuf)>,
    pgid: Option<u32>,
) -> Option<SweepReclaim> {
    if dirs.is_empty() {
        return None;
    }
    let owned_label = label.to_string();
    let (sender, report) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("run-dir-sweep-end".to_string())
        .spawn(move || {
            wait_for_group(pgid, SWEEP_END_GROUP_GRACE);
            let probes = SweepEndProbes {
                group_alive: &super::process_group_alive,
                owner_alive: &crate::live_claim::pid_is_live_process,
                identity: &super::owner::process_start_token,
                open_handles: &crate::target_orphan_reclaim::production_open_handles,
                remove: &super::owner::remove_marker_last,
            };
            reclaim_all(&owned_label, &dirs, pgid, &probes, &sender);
        });
    match spawned {
        Ok(handle) => Some(SweepReclaim { handle, report }),
        Err(e) => {
            log::warn!(
                "run_target_dir: could not start the sweep-end reclaim for {label}: {e}; the \
                 orphan sweep will collect its dirs"
            );
            None
        }
    }
}

/// The step scratch of the sweep whose leader was `pid`, unless the workspace
/// keeps step output ([`crate::step_scratch::REMOVAL_KEY`]).
fn scratch_owned_by(repo_root: &Path, pid: u32) -> Vec<(DirKind, PathBuf)> {
    let dirs = crate::step_scratch::dirs_owned_by(repo_root, pid);
    if dirs.is_empty() || !crate::step_scratch::removal_enabled(repo_root) {
        return Vec::new();
    }
    dirs.into_iter()
        .map(|dir| (DirKind::Scratch, dir))
        .collect()
}

fn keep_build_artifacts(repo_root: &Path) -> bool {
    let effective = crate::config_resolver::resolve_effective_config(repo_root);
    crate::config_resolver::get_path(
        &effective,
        crate::worktree_ops::clean::KEEP_BUILD_ARTIFACTS_KEY,
    )
    .and_then(serde_json::Value::as_bool)
    .unwrap_or(false)
}

/// Candidate worktrees for `sweep_id` whose `target/` holds regenerable Cargo
/// profile folders, unless step-end removal is off or `clean.keepBuildArtifacts`
/// is `true`.
fn worktree_targets_for_sweep(repo_root: &Path, sweep_id: &str) -> Vec<(DirKind, PathBuf)> {
    if !crate::step_scratch::removal_enabled(repo_root) || keep_build_artifacts(repo_root) {
        return Vec::new();
    }
    crate::step_scratch::worktree_target::candidate_worktrees_for_sweep(repo_root, sweep_id)
        .into_iter()
        .map(|wt| (DirKind::WorktreeTarget, wt))
        .collect()
}

/// Remove the step scratch and run dir(s) of the sweep `sweep_id` that just
/// ended, on a detached thread. Returns `None` (and spawns nothing) when the
/// sweep left neither. Scratch goes first: it is small, and its removal then
/// does not wait for a large target tree.
pub fn reclaim_at_sweep_end(
    repo_root: &Path,
    sweep_id: &str,
    pid: u32,
    pgid: Option<u32>,
) -> Option<SweepReclaim> {
    let mut dirs = scratch_owned_by(repo_root, pid);
    dirs.extend(
        dirs_owned_by(repo_root, pid)
            .into_iter()
            .map(|dir| (DirKind::RunTarget, dir)),
    );
    dirs.extend(worktree_targets_for_sweep(repo_root, sweep_id));
    spawn_reclaim(sweep_id, dirs, pgid)
}

/// [`reclaim_at_sweep_end`] for the scratch alone: a role tick, whose run dir
/// [`super::RunDirGuard`] already removes. Runs when the guard drops.
#[derive(Debug)]
pub struct ScratchAtEnd {
    repo_root: PathBuf,
    label: String,
    pid: u32,
}

impl ScratchAtEnd {
    /// For the child `pid`, which leads its own process group.
    #[must_use]
    pub fn new(repo_root: &Path, label: &str, pid: u32) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            label: label.to_string(),
            pid,
        }
    }
}

impl Drop for ScratchAtEnd {
    fn drop(&mut self) {
        let mut dirs = scratch_owned_by(&self.repo_root, self.pid);
        dirs.extend(worktree_targets_for_sweep(&self.repo_root, &self.label));
        let _ = spawn_reclaim(&self.label, dirs, Some(self.pid));
    }
}

/// How long a step's close waits for the report of what is being reclaimed.
/// Its group has drained by then, so this covers the measuring walk. The close
/// runs under the registry lock, so the wait is short and bounded.
pub const SPAN_WAIT: Duration = Duration::from_secs(2);

type Pending = Mutex<HashMap<(PathBuf, String), SweepReclaim>>;

fn pending() -> &'static Pending {
    static PENDING: OnceLock<Pending> = OnceLock::new();
    PENDING.get_or_init(Pending::default)
}

/// Hold a step's pass until its close asks for the bytes.
pub fn keep_for_step(repo_root: &Path, sweep_id: &str, reclaim: SweepReclaim) {
    if let Ok(mut map) = pending().lock() {
        map.insert((repo_root.to_path_buf(), sweep_id.to_string()), reclaim);
    }
}

/// What the step-end pass of `sweep_id` is removing. `None` when there was no
/// pass, or its report did not arrive within [`SPAN_WAIT`].
#[must_use]
pub fn take_step_bytes(repo_root: &Path, sweep_id: &str) -> Option<Reclaimed> {
    let reclaim = pending()
        .lock()
        .ok()?
        .remove(&(repo_root.to_path_buf(), sweep_id.to_string()))?;
    reclaim.reclaimed_within(SPAN_WAIT)
}

fn log_outcome(sweep_id: &str, kind: DirKind, dir: &Path, size: u64, outcome: &Removal) {
    let human = crate::tmpfs_reclaim::human_size(size);
    match outcome {
        Removal::Removed => log::info!(
            "run_target_dir: category={} removed {} ({human}, {size} bytes) at the end of sweep \
             {sweep_id}",
            kind.category(),
            dir.display()
        ),
        Removal::Absent => {}
        Removal::Kept(why) => log::info!(
            "run_target_dir: kept {} at the end of sweep {sweep_id} ({why}); the orphan sweep \
             will collect it once its owner is gone",
            dir.display()
        ),
        Removal::Failed(why) => log::warn!(
            "run_target_dir: could not remove {} at the end of sweep {sweep_id}: {why}",
            dir.display()
        ),
    }
}
