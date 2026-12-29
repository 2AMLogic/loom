//! The workspace half of fleet-sync: keep each registered repo's installed
//! Loom at the version this daemon is RUNNING (#10718, tracker #10698
//! Phase 4, workspace states W0-W2).
//!
//! # What a pass does
//!
//! For every registered workspace it reads the install metadata from the
//! default branch (never the working tree) and classifies:
//!
//! | State | Meaning | This pass |
//! |---|---|---|
//! | W0 | nothing is owed: the installed files equal this daemon's payload and the recorded floor covers it | nothing |
//! | W1 | compatible, and a write is owed: the files differ, or only `requires_daemon` is below the payload's | try the claim |
//! | W3 | too old for this daemon or the floor, files differ | as W1, first |
//! | W4 | the files need a newer daemon, or record a version that cannot be ordered | report only |
//! | repo-ahead | installed by a newer daemon, and still compatible with this one | report only |
//!
//! An empty payload diff is W0 whatever the version stamp says: a resync
//! that changes no file never rewrites `loom_version`, so a stamp that is
//! old over matching files must not be waited for. The one field it does
//! write over matching files is `requires_daemon` (#17974): files that equal
//! the payload need exactly the payload's floor, and a recorded one below it
//! let a daemon between the two clear the dispatch gate. That repair is a
//! `W1` metadata-only commit ([`crate::init::payload`]), after which the
//! workspace is W0 for good; it is never a hold on this host, whose files
//! they already are.
//!
//! W3 and W4 hold new dispatch into the workspace, and W4 makes this host a
//! roll candidate ([`crate::workspace_hold`], #10719). A W3 repo that is
//! behind only the floor and whose `requires_daemon` this daemon meets is not
//! held (#11052); it is still resynced first. A repo that is only
//! repo-ahead is neither held nor a reason to roll: this host keeps working
//! it and never resyncs it downward. The one repo-ahead case that is held (and
//! still no reason to roll) is a resync to a newer release that was
//! interrupted on the default branch: its files are a mix of two releases.
//!
//! W2 is the resync itself, under the per-repo claim
//! ([`crate::fleet_store::resync_claim`]): a throwaway detached worktree off
//! `origin/<default>`, the payload applied there, one commit, a push that is
//! never forced. At most one W2 per pass.
//!
//! # What a pass costs
//!
//! Every pass checks every workspace's default-branch head (#10987), so a
//! change made by anyone (a person, a fresh install, a newer host) is
//! classified on the next tick. The verdict for a workspace is cached per
//! (default-branch commit, running version), in [`Memory`].
//!
//! * A host that may not write (`fleet.autoApply` off, or not in H0, which
//!   includes `paused`) makes **no network call at all**. It classifies from
//!   the clone's own `origin/<default>` ref and reports that.
//! * Otherwise the pass asks the forge for every head at once: one GraphQL
//!   query per owner ([`heads`]). A workspace whose head is the cached commit
//!   costs nothing more: no git child at all, so no fetch.
//! * `git fetch` runs only when the head is not the cached commit and is not
//!   already the clone's `origin/<default>`.
//! * When that query fails, or does not cover a repo, the repo's remote is
//!   asked with `git ls-remote` instead, [`heads::PROBE_PARALLEL`] at a time,
//!   inside [`PASS_BUDGET`].
//! * While the rate-limit breaker is open nothing is asked at all: the pass
//!   reports from the cache and says so.
//!
//! The running version only changes with a restart, which empties the cache,
//! so startup and a version change both evaluate every workspace.
//!
//! # A pass is bounded
//!
//! * It runs on its own task, one at a time ([`host`]), so it can never
//!   delay the fleet-store sync, the floor or `paused`/`stopped` enforcement.
//! * Classification stops once [`PASS_BUDGET`] is spent. The workspaces it
//!   did not reach keep their last verdict, and the next pass starts with
//!   them.
//! * No resync starts after [`PASS_DEADLINE`].
//! * Every git child has a timeout of at most a minute ([`git`]), and the
//!   head query one of fifteen seconds.
//! * Three remotes in a row that do not answer end the pass's network use.
//! * A pass that is still running several ticks later is an alert, and one
//!   that never ends gives the slot up ([`host`]).
//!
//! # One repo's failure is not the host's
//!
//! A remote that does not answer counts toward the host's one `network`
//! alert and, when no remote answers at all, a hold off the network. A repo
//! the forge or the remote *refuses* (it was deleted or renamed, or the
//! credential may not read it) is that repo's failure: it backs off and
//! alerts on its own as `repo-access`, and never counts as an outage.
//!
//! # Only from H0, only an official release build
//!
//! [`host_gate`] decides whether this host may claim or write at all. It is
//! read at the start of the pass, again immediately before the claim, and
//! again immediately before the push. A binary that is not a verified
//! official release build never passes it ([`crate::release_provenance`]).
//!
//! # A repo cannot be resynced in a loop
//!
//! Whatever the cause, a repo gets at most one daemon resync commit per
//! running version, of each kind: one that writes files, and one that only
//! raises `requires_daemon` (#17974). The record is the default branch
//! itself: resync commits carry `Loom-Resync-Version`, and a floor-only one
//! `Loom-Resync-Floor` as well. A workspace that is stale again at a version
//! it was already resynced to is refused and alerted once as `resync-loop`
//! (see `w2::bound`). The floor repair loops on either kind (a tool that
//! keeps rewriting the stamp gets one commit, not one per tick), while a
//! file resync is still allowed after a floor-only commit at that version.
//! There is no wait between two resyncs to different versions (#10987): a
//! host never installs a version older than the one a repo has, so each
//! version can land at most once.
//!
//! # When it runs
//!
//! On the fleet-sync timer and once at startup (as soon as the startup pass
//! has finished and the drain state exists). It writes only when
//! `fleet.autoApply` is on, like every other timer write. Nothing here
//! schedules anything, and nothing waits for a roll window.

mod git;
pub mod heads;
mod hold;
mod host;
pub mod landing_span;
mod loom_ui;
mod memory;
mod provenance;
mod supersede;
mod w2;
pub mod waiver;
pub mod waiver_gh;

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use super::Mode;
use crate::fleet_store::resync_claim::ClaimForge;
use crate::forge_merge_queue::gh_lifecycle::Landed;
use crate::init::payload::linked_roots::LinkedInstall;
use crate::init::payload::{gate_metadata, materialize_with, Payload, ResyncRefusal, PENDING_KEY};
use crate::install_compat::{Compat, DaemonCompat, InstallMeta, Version, SUPPORTS_INSTALLED};

use heads::{Asked, HeadAsk, Heads};
pub use host::{host_gate, HostGateInputs, NotCurrent, ABANDON_AFTER, STUCK_AFTER_TICKS};
pub(super) use host::{
    latest, mark_boot, mark_verified, registered_roots, rejudge_checkouts, spawn_pass,
};
/// The hand-off to the checkout step, for its tests (#10869).
#[cfg(test)]
pub(super) use host::{spawn_with, Ended};
use memory::FailureKind;
pub use memory::{Memory, OUTAGE_HOLD_CAP};
use w2::{attempt, sweep_owed};

/// Event-bus topic a resync failure that needs a person is published on.
pub const ALERT_TOPIC: &str = "fleet_sync.workspace_resync";

/// Ceiling of the per-repo backoff.
pub const BACKOFF_CAP: Duration = Duration::from_secs(6 * 60 * 60);

/// Consecutive failures (other than a protection rule) before an alert.
pub const ALERT_AFTER: u32 = 3;

/// How long one pass may spend asking remotes for their heads. Workspaces
/// it did not reach are first in the next pass.
pub const PASS_BUDGET: Duration = Duration::from_secs(45);

/// How long after it started a pass may still begin a resync. A pass that
/// has run this long leaves its stale workspaces to the next one.
pub const PASS_DEADLINE: Duration = Duration::from_secs(120);

/// Remotes in a row that do not answer before a pass stops asking.
pub const UNREACHABLE_IN_A_ROW: u32 = 3;

// ============================================================================
// What a pass reports
// ============================================================================

/// A workspace's state this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WState {
    /// Current: nothing is owed.
    W0,
    /// Stale: compatible, and a write is owed. The installed files differ,
    /// or only `requires_daemon` is below the payload's (#17974), in which
    /// case [`WorkspaceReport::floor`] is set.
    W1,
    /// Resyncing. Lives only inside a pass, so a snapshot never shows it.
    W2,
    /// Too old for this daemon or the floor.
    W3,
    /// Needs a newer daemon than this one, or records a version that cannot
    /// be ordered against it (so it may).
    W4,
    /// Installed by a newer daemon whose files still work with this one.
    #[serde(rename = "repo-ahead")]
    RepoAhead,
    /// Not a workspace this pass manages (see the reason).
    #[serde(rename = "skipped")]
    Skipped,
    /// Could not be classified this pass (see the reason).
    #[serde(rename = "unknown")]
    Unknown,
}

impl WState {
    /// The label `loom-daemon status` prints.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::W0 => "W0",
            Self::W1 => "W1",
            Self::W2 => "W2",
            Self::W3 => "W3",
            Self::W4 => "W4",
            Self::RepoAhead => "repo-ahead",
            Self::Skipped => "skipped",
            Self::Unknown => "unknown",
        }
    }

    /// The repo is ahead of this daemon, so this host never resyncs it.
    /// Only [`Self::W4`] holds dispatch and asks for a roll (#10719).
    #[must_use]
    pub fn repo_ahead(self) -> bool {
        matches!(self, Self::W4 | Self::RepoAhead)
    }
}

/// One workspace, as the last pass found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceReport {
    /// The registered root.
    pub root: PathBuf,
    /// `OWNER/REPO`, when the origin is a GitHub remote.
    pub repo: Option<String>,
    /// Its state.
    pub state: WState,
    /// The default branch's recorded `loom_version`.
    pub installed: Option<String>,
    /// The default branch's recorded `requires_daemon`.
    pub requires_daemon: Option<String>,
    /// Why it is in that state, or what this pass did about it.
    pub reason: Option<String>,
    /// The dispatch hold standing on it, if any (#10719).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<crate::workspace_hold::WorkspaceHold>,
    /// What the gate refused on the default branch, for the dispatch hold.
    /// Kept apart from `reason`, which a failure replaces with its backoff,
    /// and carried through a backoff with `requires_daemon`. Not part of the
    /// snapshot.
    #[serde(skip)]
    pub refusal: Option<ResyncRefusal>,
    /// The `requires_daemon` a `W1` workspace's resync would raise, when
    /// that is all it owes (#17974): its files equal the payload. `None` for
    /// every other state. Not part of the snapshot.
    #[serde(skip)]
    pub floor: Option<Version>,
}

impl WorkspaceReport {
    /// Keep dispatch's view of the stamp tied to the same read as the gate.
    fn gate(&mut self, raw: &str, daemon: &DaemonCompat) -> Result<Compat, ResyncRefusal> {
        let meta = InstallMeta::parse(raw).unwrap_or_default();
        self.installed = meta.loom_version;
        self.requires_daemon = meta.requires_daemon;
        gate_metadata(raw, daemon)
    }

    fn refuse(&mut self, refusal: ResyncRefusal) {
        (self.state, self.reason) = refused(&refusal);
        self.refusal = Some(refusal);
        self.floor = None;
    }
}

/// A failure that needs a person: published on [`ALERT_TOPIC`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    /// The registered root.
    pub root: PathBuf,
    /// `OWNER/REPO`, when known.
    pub repo: Option<String>,
    /// For one repo: `branch-protection`, `failure`, `resync-loop`, or
    /// `repo-access` (the forge or the remote refuses this repo). For the
    /// host, with an empty `root`: `network` (one, however many remotes are
    /// down), `head-query` (the batched head query keeps failing) or
    /// `pass-stuck` (a pass is still running several ticks later).
    pub kind: &'static str,
    /// Consecutive failures so far.
    pub failures: u32,
    /// What failed (for a protection failure, the rule the remote named).
    pub detail: String,
    /// When the repo is tried again.
    pub next_attempt: DateTime<Utc>,
}

/// What one workspace pass found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacePass {
    /// The version this daemon runs and would install.
    pub running: String,
    /// Why this host only reported, when it did: it is not in H0, or it is
    /// not a verified official release build. A host-level fact, said once.
    pub host: Option<String>,
    /// Every registered workspace.
    pub workspaces: Vec<WorkspaceReport>,
    /// Failures to publish. Not part of the snapshot.
    #[serde(skip)]
    pub alerts: Vec<Alert>,
    /// Forge requests the head check made (one per owner). Not part of the
    /// snapshot.
    #[serde(skip)]
    pub head_queries: u32,
    /// `git ls-remote` calls this pass made. Not part of the snapshot.
    #[serde(skip)]
    pub probes: u32,
    /// `git fetch` calls this pass made while classifying. Not part of the
    /// snapshot.
    #[serde(skip)]
    pub fetches: u32,
    /// This pass's own decision to use the network: `fleet.autoApply` on, the
    /// host in H0 ([`host_gate`], so also not paused) and no outage hold. The
    /// checkout step that follows it (#10869) takes this as its own, so the
    /// two halves never disagree. Not part of the snapshot.
    #[serde(skip)]
    pub online: bool,
    /// Roots whose remote did not answer, or refused, and that this host is
    /// backing off: nothing on this host asks them again before the backoff
    /// ends. Not part of the snapshot.
    #[serde(skip)]
    pub backing_off: Vec<PathBuf>,
}

impl WorkspacePass {
    /// Nothing to show: no pass has run. A snapshot in this state omits the
    /// field, so a host without the feature writes the snapshot it always did.
    #[must_use]
    pub fn is_unset(&self) -> bool {
        self.workspaces.is_empty() && self.host.is_none()
    }

    /// The workspace lines of the `Fleet store:` block.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.lines_at(None)
    }

    /// [`Self::lines`], read at `now` on a host whose passes run every
    /// `interval`. A hold whose verdict is older than a few intervals says
    /// so: passes have stopped, or the held copy has been unreadable since.
    #[must_use]
    pub fn lines_at(&self, read: Option<(DateTime<Utc>, Duration)>) -> Vec<String> {
        let stale = |h: &crate::workspace_hold::WorkspaceHold| {
            read.and_then(|(now, interval)| h.stale_note(now, interval.saturating_mul(3)))
                .map_or_else(String::new, |note| format!("; {note}"))
        };
        let mut lines = Vec::new();
        if let Some(why) = &self.host {
            lines.push(format!("  workspaces: {why}; reporting only"));
        }
        for w in &self.workspaces {
            let name = w
                .repo
                .clone()
                .unwrap_or_else(|| w.root.display().to_string());
            let installed = w
                .installed
                .as_deref()
                .map_or_else(String::new, |v| format!(", installed {v}"));
            let reason = w
                .reason
                .as_deref()
                .map_or_else(String::new, |r| format!(" ({r})"));
            let hold = w
                .hold
                .as_ref()
                .map_or_else(String::new, |h| format!("; {}: {}{}", h.note(), h.detail, stale(h)));
            lines
                .push(format!("  workspace {name}: {}{reason}{installed}{hold}", w.state.as_str()));
        }
        lines
    }
}

// ============================================================================
// The pass
// ============================================================================

/// The running release's payload, unpacked the first time a pass needs it.
/// A pass over unchanged repos never does.
pub struct LazyPayload {
    make: Box<dyn Fn() -> Result<Payload>>,
    cell: OnceCell<std::result::Result<Payload, String>>,
}

impl LazyPayload {
    /// A payload built by `make` on first use.
    #[must_use]
    pub fn new(make: impl Fn() -> Result<Payload> + 'static) -> Self {
        Self {
            make: Box::new(make),
            cell: OnceCell::new(),
        }
    }

    fn get(&self) -> Result<&Payload> {
        self.cell
            .get_or_init(|| (self.make)().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(|e| anyhow!("the resync payload is unavailable: {e}"))
    }
}

/// Everything a pass reads from outside itself. Production builds it in
/// [`host`]; tests inject each piece.
pub struct Env<'a> {
    /// This host's id.
    pub host: &'a str,
    /// The RUNNING daemon version: what a resync installs.
    pub running: Version,
    /// The fleet floor in force, if any.
    pub floor: Option<Version>,
    /// The fleet-sync cadence: the unit of the backoff and the stale window.
    pub interval: Duration,
    /// The running release's payload.
    pub payload: &'a LazyPayload,
    /// `OWNER/REPO` of a workspace's origin; `None` when it is not GitHub.
    pub nwo: &'a dyn Fn(&Path) -> Option<String>,
    /// May this host write to a workspace's repo at all (#9548: a managed
    /// repo, and a credential with WRITE)? `Err` carries why not.
    pub may_write: &'a dyn Fn(&Path, &str) -> std::result::Result<(), String>,
    /// The forge for a workspace's repo, under that repo's credentials.
    pub forge: &'a dyn Fn(&Path, &str) -> Box<dyn ClaimForge + 'a>,
    /// The host gate, read live each time it is called.
    pub gate: &'a dyn Fn() -> std::result::Result<(), NotCurrent>,
    /// The clock.
    pub clock: &'a dyn Fn() -> DateTime<Utc>,
    /// Has this pass used its [`PASS_BUDGET`]? Read before each workspace.
    pub spent: &'a dyn Fn() -> bool,
    /// Is this pass past its [`PASS_DEADLINE`]? Read before each resync.
    pub overdue: &'a dyn Fn() -> bool,
    /// The default-branch head of every repo asked about, in as few forge
    /// requests as that takes ([`heads::live`]). Called at most once per
    /// pass, and never by a host that may not write.
    pub heads: &'a dyn Fn(&[HeadAsk]) -> Heads,
    /// Hand the resync pull request `(root, OWNER/REPO, number)` to the
    /// merge queue (#13268). The daemon owns this, so no installed hook or
    /// prompt that is itself stale can stop its own replacement.
    pub land: &'a dyn Fn(&Path, &str, u32) -> Landed,
    /// Land the resync pull request `(root, OWNER/REPO, number)` on the
    /// waiver proof, without a Judge (#13487). `Waived::Landed` means it is
    /// merged (or queued); anything else leaves the ordinary lane.
    pub waive: &'a dyn Fn(&Path, &str, u32) -> waiver::Waived,
}

/// A stale workspace this pass may resync.
struct Candidate {
    index: usize,
    nwo: String,
    branch: String,
    commit: String,
    /// Set when the resync would only raise `requires_daemon` to this
    /// (#17974): the loop bound and the commit differ for it.
    floor: Option<Version>,
}

/// Why a pass left a stale workspace not resynced (#14848): every such
/// workspace records its disposition in `report.reason`. Abnormal stops
/// ([`Self::Offline`], [`Self::Breaker`], [`Self::Deadline`]) warn per
/// workspace; routine per-pass pacing ([`Self::Budget`], [`Self::AttemptSlot`])
/// logs per workspace at DEBUG with one per-pass INFO summary (#17383). A
/// workspace skipped for an active backoff alone is DEBUG too, with no summary
/// (#17451): its diagnostic was logged, and alerted, when it failed. The
/// classification half owns [`Self::Budget`]; the rest are the write half's
/// early stops.
#[derive(Debug, Clone, Copy)]
enum Wait {
    /// The classification budget was spent before this workspace was
    /// reached: it keeps its last verdict and is first next pass.
    Budget,
    /// Remote checks stopped during classification, or an outage hold
    /// already prevented them when the pass began.
    Offline,
    /// The forge rate-limit breaker is open: no head was asked, so nothing
    /// went unanswered.
    Breaker,
    /// The pass was past its deadline by the time the write half reached it.
    Deadline,
    /// The pass's one attempt went to an earlier stale workspace.
    AttemptSlot,
}

impl Wait {
    /// The disposition text recorded on `report.reason` and logged for this
    /// deferral.
    fn note(self) -> &'static str {
        match self {
            Self::Budget => {
                "not checked this pass: the classification budget was spent before it; it \
                 keeps its last verdict and is first next pass"
            }
            Self::Offline => {
                "not attempted this pass: remote checks are suspended after unanswered probes"
            }
            Self::Breaker => {
                "not attempted this pass: the forge rate-limit breaker is open, so no remote \
                 check was made"
            }
            Self::Deadline => "not attempted this pass: the pass was past its deadline",
            Self::AttemptSlot => {
                "not attempted this pass: the pass's one attempt went to an earlier stale \
                 workspace"
            }
        }
    }
}

/// What one pass has done on the network so far, and what it will publish.
#[derive(Default)]
struct Scan {
    /// May this pass ask remotes and the forge at all?
    online: bool,
    /// May this pass write into a checkout? Only a write-mode pass that is
    /// not gated (autoApply on, not paused, rolling or a non-release build).
    may_write: bool,
    /// The rate-limit breaker is open: this pass asked nothing.
    breaker_open: bool,
    head_queries: u32,
    /// Why the head query got no usable answer, when it did not.
    head_failure: Option<String>,
    probes: u32,
    fetches: u32,
    reached: u32,
    unreachable: u32,
    in_a_row: u32,
    first_error: Option<String>,
    alerts: Vec<Alert>,
}

impl Scan {
    /// The remote (or the forge, about this repo) answered: with a head, or
    /// with a refusal. Either way the network is there.
    fn answered(&mut self, root: &Path, memory: &mut Memory) {
        self.reached += 1;
        self.in_a_row = 0;
        memory.down.remove(root);
    }

    fn no_answer(&mut self, root: &Path, name: &str, detail: &str, memory: &mut Memory) {
        self.unreachable += 1;
        self.in_a_row += 1;
        self.first_error
            .get_or_insert_with(|| format!("{name}: {detail}"));
        memory.down.insert(root.to_path_buf());
        if self.in_a_row >= UNREACHABLE_IN_A_ROW && self.online {
            log::warn!(
                "workspace_resync: {UNREACHABLE_IN_A_ROW} remotes in a row did not answer; not \
                 asking any more this pass"
            );
            self.online = false;
        }
    }
}

/// Run one workspace pass over `roots`. Never fails: every failure lands in a
/// report, the backoff and (at the thresholds) an alert.
pub fn run(env: &Env<'_>, roots: &[PathBuf], mode: Mode, memory: &mut Memory) -> WorkspacePass {
    let gate = (env.gate)();
    let started = (env.clock)();
    let mut pass = WorkspacePass {
        running: env.running.to_string(),
        host: gate.err().map(|why| why.host_note()),
        ..WorkspacePass::default()
    };
    if let Err(why) = gate {
        if why.is_about_the_build() && memory.noted.insert(format!("release:{why}")) {
            log::warn!(
                "workspace_resync: {why}, so this host does not resync any workspace (reported \
                 once)"
            );
        }
    }
    // The network is for a host that may write. One that may not (autoApply
    // off, paused, rolling, not a release build) reports from what its clones
    // already hold and asks nobody.
    let online = mode == Mode::Write && gate.is_ok() && memory.outage_hold(started).is_none();
    pass.online = online;
    let mut scan = Scan {
        online,
        may_write: mode == Mode::Write && gate.is_ok(),
        ..Scan::default()
    };
    let count = roots.len();
    let names: Vec<Option<String>> = roots.iter().map(|root| (env.nwo)(root)).collect();
    // Every head, asked once (#10987). A host that is offline asks nothing.
    let mut asked = if scan.online {
        heads::check(env, roots, &names, memory, &mut scan)
    } else {
        std::collections::HashMap::new()
    };
    if scan.breaker_open {
        pass.host.get_or_insert_with(|| {
            "the forge rate-limit breaker is open, so no default-branch head was checked this \
             tick"
                .to_string()
        });
    }
    let first = if count == 0 { 0 } else { memory.cursor % count };
    let mut reports: Vec<Option<WorkspaceReport>> = vec![None; count];
    // Why each workspace was left for a later pass, when it was (#14848).
    let mut wait: Vec<Option<Wait>> = vec![None; count];
    // Which workspaces classification skipped for an active backoff alone
    // (#17451): nothing was tried for them this pass.
    let mut backing_off = vec![false; count];
    let mut candidates = Vec::new();
    let mut resume = None;
    for step in 0..count {
        let index = (first + step) % count;
        let Some(root) = roots.get(index) else {
            continue;
        };
        if resume.is_none() && (env.spent)() {
            resume = Some(index);
        }
        let nwo = names.get(index).cloned().flatten();
        let (report, found, in_backoff) = if resume.is_some() {
            wait[index] = Some(Wait::Budget);
            (carried(root, nwo, memory), None, false)
        } else {
            let head = asked.remove(root).unwrap_or(Asked::No);
            classify(env, root, nwo, head, gate, memory, &mut scan)
        };
        backing_off[index] = in_backoff;
        let floor = report.floor;
        if let Some((nwo, branch, commit)) = found {
            candidates.push(Candidate {
                index,
                nwo,
                branch,
                commit,
                floor,
            });
        }
        if let Some(slot) = reports.get_mut(index) {
            *slot = Some(report);
        }
    }
    if let Some(index) = resume {
        memory.cursor = index;
        log::info!(
            "workspace_resync: the pass's {}s budget was spent; {} workspace(s) keep their last \
             verdict and are first next pass",
            PASS_BUDGET.as_secs(),
            (first + count - index) % count
        );
    }
    pass.workspaces = reports.into_iter().flatten().collect();
    if mode == Mode::Write && gate.is_ok() {
        if scan.online {
            sweep_owed(env, &pass.workspaces, memory);
        }
        // W3 first: dispatch into it is (or will be) held until it is resynced.
        candidates.sort_by_key(|c| {
            pass.workspaces
                .get(c.index)
                .is_none_or(|w| w.state != WState::W3)
        });
        // Where the loop stopped, and why the candidates after it wait: they
        // were never offered the attempt (#14848).
        let mut stopped = candidates.len();
        let mut stopped_why = None;
        for (pos, candidate) in candidates.iter().enumerate() {
            let Some(report) = pass.workspaces.get_mut(candidate.index) else {
                continue;
            };
            if !scan.online {
                stopped = pos;
                stopped_why = Some(if scan.breaker_open {
                    Wait::Breaker
                } else {
                    Wait::Offline
                });
                break;
            }
            if (env.overdue)() {
                log::info!(
                    "workspace_resync: the pass is past its {}s deadline; no resync is started \
                     and the stale workspaces wait for the next pass",
                    PASS_DEADLINE.as_secs()
                );
                stopped = pos;
                stopped_why = Some(Wait::Deadline);
                break;
            }
            if attempt(env, candidate, report, memory, &mut scan) {
                // This candidate had the pass's attempt; the ones after it
                // are the ones deferred.
                stopped = pos + 1;
                stopped_why = Some(Wait::AttemptSlot);
                break;
            }
        }
        if let Some(why) = stopped_why {
            for candidate in &candidates[stopped..] {
                wait[candidate.index] = Some(why);
            }
        }
    }
    if mode == Mode::Write {
        // Every stale workspace names its disposition, including those
        // classified from local clones while the host gate refused writes.
        let host_refusal = gate.err().map(NotCurrent::host_note);
        let mut deferred_slot = 0usize;
        let mut deferred_budget = 0usize;
        for (index, report) in pass.workspaces.iter_mut().enumerate() {
            if !matches!(report.state, WState::W1 | WState::W3) {
                continue;
            }
            let name = report
                .repo
                .clone()
                .unwrap_or_else(|| report.root.display().to_string());
            let had_reason = report.reason.is_some();
            for note in [wait[index].map(Wait::note), host_refusal.as_deref()]
                .into_iter()
                .flatten()
            {
                report.reason = Some(match report.reason.take() {
                    Some(reason) => format!("{note}; {reason}"),
                    None => note.to_string(),
                });
            }
            let why = report.reason.as_deref().unwrap_or("no reason recorded");
            // A skip for an active backoff alone repeats a diagnostic that was
            // logged, and alerted, when the failure happened (#17451). A host
            // refusal, or anything this pass recorded afresh, is still WARN.
            let routine = host_refusal.is_none() && (backing_off[index] || !had_reason);
            let level = match (routine, wait[index]) {
                (true, Some(Wait::AttemptSlot)) => {
                    deferred_slot += 1;
                    log::Level::Debug
                }
                (true, Some(Wait::Budget)) => {
                    deferred_budget += 1;
                    log::Level::Debug
                }
                (true, None) if backing_off[index] => log::Level::Debug,
                _ => log::Level::Warn,
            };
            log::log!(
                level,
                "workspace_resync: {name}: {}, not resynced this pass: {why}",
                report.state.as_str()
            );
        }
        let deferred_total = deferred_slot + deferred_budget;
        if deferred_total > 0 {
            let detail = match (deferred_slot, deferred_budget) {
                (s, 0) => format!("{s} attempt-slot"),
                (0, b) => format!("{b} classification-budget"),
                (s, b) => format!("{s} attempt-slot, {b} classification-budget"),
            };
            log::info!(
                "workspace_resync: {deferred_total} stale workspace(s) deferred to a later pass \
                 ({detail})"
            );
        }
    }
    let outage = memory.note_network(
        scan.reached,
        scan.unreachable,
        scan.first_error.as_deref(),
        env.interval,
        (env.clock)(),
    );
    if let Some(alert) = outage {
        log::error!("workspace_resync: {}", alert.detail);
        scan.alerts.push(alert);
    }
    if scan.head_queries > 0 {
        // A query that failed while no remote answered either is the outage
        // above, not a second thing to report.
        let failure = scan
            .head_failure
            .as_deref()
            .filter(|_| scan.reached > 0 || scan.unreachable == 0);
        let failing = scan.head_failure.is_some();
        match memory.note_head_query(failure, failing, env.interval, (env.clock)()) {
            (true, _) => log::warn!(
                "workspace_resync: the batched head query failed ({}); each remote is asked \
                 with git ls-remote instead",
                failure.unwrap_or("no detail")
            ),
            (false, Some(alert)) => {
                log::error!("workspace_resync: {}", alert.detail);
                scan.alerts.push(alert);
            }
            (false, None) => {}
        }
    }
    log::debug!(
        "workspace_resync: pass over {count} workspace(s): {} head query, {} ls-remote, {} fetch",
        scan.head_queries,
        scan.probes,
        scan.fetches
    );
    pass.head_queries = scan.head_queries;
    pass.probes = scan.probes;
    pass.fetches = scan.fetches;
    pass.alerts = scan.alerts;
    pass.backing_off = memory.remotes_backed_off(roots, (env.clock)());
    pass
}

fn report_for(root: &Path) -> WorkspaceReport {
    WorkspaceReport {
        root: root.to_path_buf(),
        repo: None,
        state: WState::Unknown,
        installed: None,
        requires_daemon: None,
        reason: None,
        hold: None,
        refusal: None,
        floor: None,
    }
}

/// What a finished pass tells the dispatch hold (#10719): both copies of
/// every workspace in `pass`. Reads each checkout's install metadata; no
/// network.
pub fn observations(
    env: &Env<'_>,
    pass: &WorkspacePass,
    memory: &mut Memory,
) -> Vec<crate::workspace_hold::Observation> {
    hold::observe(env, &pass.workspaces, (env.gate)(), memory)
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The report for a workspace this pass did not get to: its last verdict.
/// No git, no network.
fn carried(root: &Path, nwo: Option<String>, memory: &Memory) -> WorkspaceReport {
    let mut report = report_for(root);
    report.repo = nwo;
    match memory.verdicts.get(root) {
        Some(verdict) => verdict.fill(&mut report),
        None => {
            report.reason = Some("not checked yet: the pass ran out of time".to_string());
        }
    }
    report
}

/// Record a failure against `report`'s repo and say so in the report.
fn record_failure(
    env: &Env<'_>,
    report: &mut WorkspaceReport,
    kind: FailureKind,
    detail: &str,
    memory: &mut Memory,
    alerts: &mut Vec<Alert>,
) {
    record_failure_at(env, report, kind, detail, memory, alerts, log::Level::Error);
}

/// [`record_failure`] with the level of the alert line chosen by the caller.
/// A refused push that still ended in an open resync PR is the expected first
/// step of a path that succeeded (#13465), so it logs at WARN; the alert and
/// backoff are identical.
fn record_failure_at(
    env: &Env<'_>,
    report: &mut WorkspaceReport,
    kind: FailureKind,
    detail: &str,
    memory: &mut Memory,
    alerts: &mut Vec<Alert>,
    level: log::Level,
) {
    let (until, alert) = memory.fail(report, kind, detail, env.interval, (env.clock)());
    report.reason = Some(format!("backoff until {}: {detail}", stamp(until)));
    if let Some(alert) = alert {
        log::log!(
            level,
            "workspace_resync: {} ({}): {} failure(s): {detail}; next attempt {}",
            report.repo.as_deref().unwrap_or("unknown repo"),
            report.root.display(),
            alert.failures,
            stamp(until)
        );
        alerts.push(alert);
    } else {
        log::warn!("workspace_resync: {}: {detail}", report.root.display());
    }
}

/// Classify one workspace. The second value is set for a stale workspace that
/// could be resynced: its repo, default branch and the commit that was read.
/// The third says classification skipped the workspace because an earlier
/// failure is still in backoff (#17451): nothing was tried for it this pass,
/// and the report carries that failure's detail.
fn classify(
    env: &Env<'_>,
    root: &Path,
    nwo: Option<String>,
    asked: Asked,
    gate: std::result::Result<(), NotCurrent>,
    memory: &mut Memory,
    scan: &mut Scan,
) -> (WorkspaceReport, Option<(String, String, String)>, bool) {
    let mut report = report_for(root);
    let skip = |mut report: WorkspaceReport, why: &str| {
        report.state = WState::Skipped;
        report.reason = Some(why.to_string());
        (report, None, false)
    };
    if crate::init::is_loom_source_repo(root) {
        // Self-heal the gitignored dogfood symlinks (#11681): a source-repo
        // checkout cloned without `loom-daemon init` would otherwise never get
        // them. Idempotent; refuses to clobber local-only files.
        // A pass that may not write (Check mode, or gated) leaves it to the
        // next Write pass.
        let lines = if scan.may_write {
            crate::init::link_dogfood_symlinks(root)
        } else {
            Vec::new()
        };
        if lines.iter().any(|l| !l.is_empty()) {
            log::info!(
                "workspace_resync: {}: dogfood symlinks: {}",
                root.display(),
                lines.join("; ")
            );
        }
        return skip(report, "the Loom source repo installs from its own tree");
    }
    let Some(nwo) = nwo else {
        if memory.noted.insert(format!("forge:{}", root.display())) {
            log::info!(
                "workspace_resync: {}: forge-unsupported (origin is not a GitHub remote); not \
                 resynced (reported once)",
                root.display()
            );
        }
        return skip(report, "forge-unsupported: origin is not a GitHub remote");
    };
    report.repo = Some(nwo.clone());
    // A resync that was killed leaves its worktree behind. One pass runs at a
    // time and one daemon per host, so none is in use now.
    git::clean_stale_worktrees(root);
    if let Some(b) = memory.backoff.get(root).cloned() {
        if b.next_attempt > (env.clock)() {
            // The open resync pull request may have merged since. The checkout
            // step keeps the clone's own ref current, so that ref shows it
            // without asking the remote; otherwise the Critical alert would
            // stand for the rest of the backoff, up to 6h after the merge.
            if b.pr_open {
                let mut seen = report.clone();
                let read = classify_head(env, root, gate, memory, scan, Asked::No, &mut seen);
                if read.is_ok() && !memory.backoff.contains_key(root) {
                    return (seen, None, false);
                }
            }
            // The whole finding the failure interrupted, not only its state:
            // the hold's demand and detail come from these (#10719).
            report.state = b.state;
            report.installed.clone_from(&b.installed);
            report.requires_daemon.clone_from(&b.requires_daemon);
            report.refusal.clone_from(&b.refusal);
            report.reason =
                Some(format!("backoff until {}: {}", stamp(b.next_attempt), b.last_error));
            return (report, None, true);
        }
    }
    // A pass that has stopped asking (three remotes in a row did not answer)
    // classifies the rest from what their clones hold.
    let asked = if scan.online { asked } else { Asked::No };
    let answered = matches!(asked, Asked::Forge { .. } | Asked::Remote(Ok(_)));
    match classify_head(env, root, gate, memory, scan, asked, &mut report) {
        Ok(found) => {
            // #11295: a repo the forge refused that answers again and needs
            // no resync is no longer refused, so its `repo-access` run ends.
            // One that goes on to W2 is judged by W2's own fetch: git may
            // still be refused where the forge's query is not.
            if answered && found.is_none() {
                memory.clear_refused(root);
            }
            (report, found.map(|(branch, commit)| (nwo, branch, commit)), false)
        }
        Err(e) => {
            if let Some(low) = e.downcast_ref::<git::LowDisk>() {
                // Below the disk floor the fetch was skipped (#10995). The
                // remote answered, so this is neither a network outage nor a
                // repo failure. It returns here, before the failure
                // accounting below: no `no_answer`, no `record_failure`, no
                // backoff, no alert. The workspace is reported from what the
                // clone holds, and the next pass retries as soon as the disk
                // has room.
                log::info!("workspace_resync: {}: low-disk: {}", root.display(), low.0);
                let mut offline = report_for(root);
                offline.repo = Some(nwo.clone());
                if classify_head(env, root, gate, memory, scan, Asked::No, &mut offline).is_ok() {
                    report = offline;
                }
                report.reason = Some(format!("low-disk: {}", low.0));
                return (report, None, false);
            }
            // Which kind of failure: the remote did not answer (the host's,
            // reported once for the pass), the remote or the forge refused
            // this repo (the repo's own), or anything else.
            let (kind, detail) = if let Some(down) = e.downcast_ref::<git::Unreachable>() {
                scan.no_answer(root, &nwo, &down.0, memory);
                (FailureKind::Unreachable, format!("remote did not answer: {}", down.0))
            } else if let Some(refused) = e.downcast_ref::<git::Refused>() {
                scan.answered(root, memory);
                (FailureKind::Refused, refused.0.clone())
            } else {
                (FailureKind::Other, format!("{e:#}"))
            };
            if kind != FailureKind::Other {
                // The workspace is still reported, from what the clone holds.
                let mut offline = report_for(root);
                offline.repo = Some(nwo.clone());
                if classify_head(env, root, gate, memory, scan, Asked::No, &mut offline).is_ok() {
                    report = offline;
                }
            }
            record_failure(env, &mut report, kind, &detail, memory, &mut scan.alerts);
            (report, None, false)
        }
    }
}

/// The part of [`classify`] that can fail: take the default branch's head
/// from what the head check learned (`asked`; [`Asked::No`] reads the clone's
/// own remote-tracking ref and asks nobody), and evaluate it unless it is the
/// commit already evaluated. Returns the branch and commit of a stale
/// workspace.
fn classify_head(
    env: &Env<'_>,
    root: &Path,
    gate: std::result::Result<(), NotCurrent>,
    memory: &mut Memory,
    scan: &mut Scan,
    asked: Asked,
    report: &mut WorkspaceReport,
) -> Result<Option<(String, String)>> {
    let version = env.running.to_string();
    if let Asked::Forge { branch, commit } = &asked {
        // The settled case: the forge names the branch and commit already
        // evaluated for this version. Nothing to run.
        let settled = memory
            .verdicts
            .get(root)
            .filter(|v| v.version == version && v.branch == *branch && v.commit == *commit)
            .cloned();
        if let Some(verdict) = settled {
            scan.answered(root, memory);
            // The checkout half (#10869) trusts this answer instead of asking.
            crate::fleet_sync::checkout_ff::note_remote_head(root, branch, commit);
            verdict.fill(report);
            return Ok(verdict.stale().then(|| (branch.clone(), commit.clone())));
        }
    }
    let branch = git::default_branch(root)
        .ok_or_else(|| anyhow!("no usable default branch ref (origin/HEAD or origin/main)"))?;
    let cached = memory
        .verdicts
        .get(root)
        .filter(|v| v.version == version && v.branch == branch)
        .cloned();
    let known = |commit: &str| cached.as_ref().filter(|v| v.commit == commit);
    let reuse = |verdict: &memory::Verdict, report: &mut WorkspaceReport| {
        verdict.fill(report);
        verdict
            .stale()
            .then(|| (branch.clone(), verdict.commit.clone()))
    };
    let head = match asked {
        Asked::No => None,
        Asked::Forge {
            branch: theirs,
            commit,
        } if theirs == branch => Some(commit),
        Asked::Forge { .. } => {
            // The forge's default branch is not the one this clone follows
            // (it was renamed since the clone was made). The pass works on
            // the clone's, so that is the branch the remote is asked about.
            scan.probes += 1;
            Some(git::remote_head(root, &branch)?)
        }
        Asked::Remote(found) => Some(found?),
    };
    let commit = if let Some(head) = head {
        scan.answered(root, memory);
        crate::fleet_sync::checkout_ff::note_remote_head(root, &branch, &head);
        if let Some(verdict) = known(&head) {
            return Ok(reuse(verdict, report));
        }
        if git::tracking_head(root, &branch).as_deref() == Some(head.as_str()) {
            // The clone already has this commit: nothing to fetch.
            head
        } else {
            scan.fetches += 1;
            git::fetch(root, &branch)?
        }
    } else {
        let Some(head) = git::tracking_head(root, &branch) else {
            // Nothing to read, and this pass asks no remote. Not a failure.
            report.reason = Some(format!("origin/{branch} has not been fetched in this clone"));
            return Ok(None);
        };
        if let Some(verdict) = known(&head) {
            return Ok(reuse(verdict, report));
        }
        head
    };
    if evaluate(env, root, &branch, &commit, gate, report)? {
        memory.settle(root, &branch, &commit, &version, report);
    }
    // Nothing is owed, so there is nothing left to back off from. That
    // includes a repo a newer host resynced past this daemon: counting it as
    // still failing kept its "stranded" alert open after the merge (#18014).
    if report.state == WState::W0
        || (memory.backoff.contains_key(root) && newer_install_complete(env, root, &commit)?)
    {
        memory.backoff.remove(root);
    }
    let stale = matches!(report.state, WState::W1 | WState::W3);
    Ok(stale.then_some((branch, commit)))
}

/// Whether `commit` holds a finished install of a release newer than this
/// daemon: whatever it reports then ([`WState::RepoAhead`] or [`WState::W4`]),
/// this host's own resync is no longer owed. `loom_version` is stamped last,
/// so a resync still marked pending has not finished.
fn newer_install_complete(env: &Env<'_>, root: &Path, commit: &str) -> Result<bool> {
    let Some(raw) = git::metadata_at(root, commit)? else {
        return Ok(false);
    };
    let Ok(meta) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(false);
    };
    Ok(meta.get(PENDING_KEY).is_none_or(serde_json::Value::is_null)
        && meta
            .get("loom_version")
            .and_then(serde_json::Value::as_str)
            .and_then(Version::parse)
            .is_some_and(|installed| installed > env.running))
}

/// Read `commit`'s install metadata, gate it and diff the payload against it,
/// into `report`. Returns whether the result is worth remembering.
fn evaluate(
    env: &Env<'_>,
    root: &Path,
    branch: &str,
    commit: &str,
    gate: std::result::Result<(), NotCurrent>,
    report: &mut WorkspaceReport,
) -> Result<bool> {
    let Some(raw) = git::metadata_at(root, commit)? else {
        report.state = WState::Skipped;
        report.reason = Some("Loom is not installed on the default branch".to_string());
        return Ok(true);
    };
    let gated = report.gate(&raw, &daemon(env));
    // A linked consumer (#16389, #16392). The pure gate read its marker; its
    // links are `commit`'s, which only this caller can see.
    let gated = match gated {
        Err(refusal @ ResyncRefusal::Linked { .. }) => {
            Err(linked_refusal(&refusal, root, commit, &raw)?)
        }
        other => other,
    };
    let compat = match gated {
        Ok(compat) => compat,
        Err(ResyncRefusal::UnreadableMetadata(e)) => {
            return Err(anyhow!("install metadata on origin/{branch} is unreadable: {e}"));
        }
        Err(refusal) => {
            report.refuse(refusal);
            return Ok(true);
        }
    };
    if gate == Err(NotCurrent::NotAReleaseBuild) {
        // Without a release payload there is nothing to diff against. The
        // reason is the host's, already said once on the pass.
        return Ok(false);
    }
    match owed(env, root, commit)? {
        None => {
            report.state = WState::W0;
            if compat != Compat::Compatible {
                // The version stamp is old or incomplete, the files are not,
                // and the floor covers the payload. No resync will ever
                // rewrite `loom_version`, so this is current, not owed.
                report.reason =
                    Some("files match the payload; the stamp is left as is".to_string());
            }
        }
        Some(Owed::Payload) => {
            report.state = if compat == Compat::InstalledTooOld {
                WState::W3
            } else {
                WState::W1
            };
        }
        Some(Owed::Floor(to)) => {
            // Metadata only (#17974): W1, never W3, whatever the stamp says
            // about the version, because the files are this payload's and
            // this daemon runs them. The hold is for daemons below `to`.
            report.state = WState::W1;
            report.floor = Some(to);
            let from = report.requires_daemon.as_deref().unwrap_or("unrecorded");
            report.reason = Some(format!(
                "files match the payload; requires_daemon {from} is below the payload's {to}"
            ));
        }
    }
    Ok(true)
}

/// What a resync owes a default branch whose gate passed. Ordered by what
/// the pass does about it: a payload resync, or only the floor (#17974).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owed {
    /// A file differs from the payload, or an earlier resync never reached
    /// its stamp.
    Payload,
    /// The files equal the payload and the recorded `requires_daemon` does
    /// not cover it. The resync raises that one field.
    Floor(Version),
}

/// Does this daemon's payload leave a default branch something to write? The
/// caller caches the answer per commit.
///
/// A file difference the repo's ignore rules exclude is none, as before. A
/// floor below the payload's is one over an otherwise clean diff: the
/// dispatch hold reads the recorded floor, so a daemon between the two was
/// let into files it cannot run (#17974).
fn owed(env: &Env<'_>, root: &Path, commit: &str) -> Result<Option<Owed>> {
    let payload = env.payload.get()?;
    let tree = tempfile::Builder::new()
        .prefix("loom-resync-tree-")
        .tempdir()?;
    git::export_surfaces(root, commit, tree.path())?;
    let diff = materialize_with(payload, tree.path())?;
    crate::init::payload::surfaces::log_skipped_once(root, &diff.skipped_surfaces);
    if diff.stamp_pending() {
        return Ok(Some(Owed::Payload));
    }
    let paths: Vec<String> = diff
        .added
        .iter()
        .chain(&diff.changed)
        .chain(&diff.removed)
        .cloned()
        .collect();
    let ignored = git::ignored(root, root, &paths);
    if paths.iter().any(|p| !ignored.contains(p)) {
        return Ok(Some(Owed::Payload));
    }
    Ok(diff.floor_pending().map(Owed::Floor))
}

fn daemon(env: &Env<'_>) -> DaemonCompat {
    DaemonCompat {
        running: env.running,
        supports_installed: Version::parse(SUPPORTS_INSTALLED).unwrap_or(env.running),
        floor: env.floor,
    }
}

/// [`ResyncRefusal::Linked`] with the default branch's links looked at: the
/// gate's refusal, with what `commit` records at each link
/// ([`LinkedInstall::drift`]) in place of the marker's own problems. Any
/// other refusal is passed through.
fn linked_refusal(
    gate: &ResyncRefusal,
    root: &Path,
    commit: &str,
    raw: &str,
) -> Result<ResyncRefusal> {
    let ResyncRefusal::Linked { layout, .. } = gate else {
        return Ok(gate.clone());
    };
    let Some(linked) = LinkedInstall::from_metadata(raw) else {
        return Ok(gate.clone());
    };
    let problems = linked.drift(&|rel| {
        git::link_seen(root, commit, rel).map_err(|e| std::io::Error::other(e.to_string()))
    });
    if !problems.is_empty() {
        log::warn!(
            "workspace_resync: {}: its linked install on {commit} is not intact, so it is not \
             resynced (a copy-mode resync would overwrite it): {}",
            root.display(),
            problems.join("; ")
        );
    }
    Ok(ResyncRefusal::Linked {
        layout: *layout,
        problems,
    })
}

/// The state and reason for a workspace the gate refuses.
fn refused(refusal: &ResyncRefusal) -> (WState, Option<String>) {
    match refusal {
        ResyncRefusal::NeedsNewerDaemon { requires, running } => {
            (WState::W4, Some(format!("requires daemon {requires} > running {running}")))
        }
        ResyncRefusal::RepoAheadOfDaemon { installed, running } => {
            (WState::RepoAhead, Some(format!("installed {installed} > running {running}")))
        }
        // Cannot be ordered, so it may need a newer daemon: W4 (#10719).
        ResyncRefusal::UnrecognizedVersion { .. } => (WState::W4, Some(refusal.to_string())),
        ResyncRefusal::PendingAheadOfDaemon { .. } => {
            (WState::RepoAhead, Some(refusal.to_string()))
        }
        // A linked consumer is never resynced (#16392): current while its
        // layout is intact, and left alone, saying what is wrong, when not.
        ResyncRefusal::Linked { problems, .. } if problems.is_empty() => {
            (WState::W0, Some(refusal.to_string()))
        }
        ResyncRefusal::Linked { .. } => (WState::Skipped, Some(refusal.to_string())),
        other => (WState::Unknown, Some(other.to_string())),
    }
}

#[cfg(test)]
#[path = "tests/workspace_resync.rs"]
mod tests;
