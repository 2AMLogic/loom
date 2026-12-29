//! Releasing the PR leases of a role run the daemon had to terminate
//! (#11931).
//!
//! ## The gap
//!
//! A Judge (or Doctor) that wins `loom-daemon lease pr claim` is expected to
//! end with `lease pr release`, and a Judge's release is what records a pass
//! that ended without a verdict for the no-verdict backstop
//! ([`crate::judge_backstop`], #11855). A run the role runner kills at its
//! timeout ceiling never gets there: its lease simply ages out at the TTL,
//! nothing records the pass, and the stale `loom:reviewing` it leaves behind
//! is reclaimed by the next host, which hits the same wall. One PR took five
//! Judge runs in two hours across three hosts that way.
//!
//! ## The record
//!
//! The daemon gives each role child a per-run file in [`LEASE_FILE_ENV`].
//! `lease pr claim` appends one [`Held`] line to it for every lease it wins,
//! naming the exact identity (PR, role, published host, sweep) the lease
//! comment carries; `lease pr release` drops the line again. When the run
//! ends by timeout, the daemon runs the hidden `lease pr reap` verb once per
//! line still there ([`Reaper::reap`]). `reap` is `release` on the dead
//! claimant's behalf: it stops its renewer, rewrites its lease marker to
//! `loom:pr-lease-released`, and for a Judge whose PR is still waiting for a
//! verdict it writes the same no-verdict record a release would, plus
//! `reaped=timeout` — and, since #15967, for a Doctor whose PR is unmoved at
//! its lease's head the same no-change record. The record is written
//! unconditionally on CI state: a pass that burned the whole ceiling is
//! exactly the pass the backstop exists to count, toward the windowed hold
//! and toward the per-head bound alike.
//!
//! The reap runs immediately after the termination, while the dead lease is
//! still live (renewed at most one renewal interval ago), so no peer can have
//! claimed the PR in between: the record is on the PR before any other host
//! can take it, and every host's next `lease pr claim`, `pr-queue --role
//! judge` and lane assignment reads it.
//!
//! The file is removed when the run ends, on every outcome. Everything here
//! is best-effort: a missing file, an unreadable line or a failed reap leaves
//! the lease to age out at the TTL, as before.
//!
//! A step's end reaps the lease the step engine pre-claimed for it the same
//! way (`sweep_registry::step_spawn::lease`). A Champion merge step may end
//! with its lease still listed although it wrote its `CHAMPION-STEP` line —
//! it can believe the pre-claimed lease is not its own, or die on its
//! release — and its reap then carries that line's outcome
//! ([`TypedOutcome`], #17033), so the record on the PR says what the step
//! decided instead of `outcome=none`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// The child's env var naming the file its won PR leases are listed in.
pub const LEASE_FILE_ENV: &str = "LOOM_ROLE_PR_LEASE_FILE";

/// Why a lease was reaped, as written to the record's `reaped=` field.
pub const REASON_TIMEOUT: &str = "timeout";

/// The reap reason of a step whose launch was rejected before the runtime did
/// any work (#14951): a typed `LOOM_LAUNCH_REJECTED` report, or an untyped
/// exit 78 (`EX_CONFIG`, a spawn script's preflight refusal such as missing
/// Codex hook trust or an empty token pool) that came back inside the
/// fast-fail window with no outcome line.
pub const REASON_LAUNCH_REJECTED: &str = "launch_rejected";

/// The reap reason of a step whose provider feedback said its seat was
/// exhausted (#13966, #14951): the run died on the provider, not on the PR.
pub const REASON_PROVIDER_EXHAUSTED: &str = "provider_exhausted";

/// The reap reason of a step whose launch ended on its provider's rate
/// limit (#16599): like an exhausted seat (#13966), the run died on the
/// provider, not on the PR — whether or not the model was reached first.
/// The ledger's own token, so the release and the reap never disagree.
pub const REASON_RATE_LIMITED: &str = crate::step_dispatch::outcome_ledger::RATE_LIMITED;

/// The reap reason of a step whose own terminal record said its seat's
/// sandbox refused every tool call (#14455, #16163): the session exited 0
/// having run nothing, so the PR was never reviewed. The ledger's own token,
/// so the release and the reap never disagree about one step.
pub const REASON_SANDBOX_UNAVAILABLE: &str =
    crate::step_dispatch::outcome_ledger::SANDBOX_UNAVAILABLE;

/// The reap reason of a Judge step whose own outcome line was `failed` /
/// `probe_failed` (#17488): every Judge contract runs its gates — the
/// issue read, the protected second review's eligibility probe — before
/// `lease pr claim`, so a failed probe means the session never took the
/// claim and reviewed nothing. One stalled protected PR took fourteen such
/// dispatches in five days on a runtime whose session ran an older daemon
/// than its prompt required; each was reaped as `exited`, the word a pass
/// that ran earns.
pub const REASON_PROBE_FAILED: &str = crate::step_dispatch::outcome_ledger::PROBE_FAILED;

/// The daemon could not start the process after pre-claiming its lease.
pub const REASON_SPAWN_FAILED: &str = "spawn_failed";

/// The Judge's fresh admission probe found that no review was eligible.
pub const REASON_ALREADY_JUDGED: &str = "already_judged";

/// The Judge lost the lease claim to a peer before reviewing.
pub const REASON_CLAIMED: &str = "claimed";

/// Refusals at the Judge's kind, state and lease gates, before the review.
pub(crate) fn pre_review_refusal(reason: &str) -> Option<&'static str> {
    match reason {
        REASON_CLAIMED => Some(REASON_CLAIMED),
        "closed" => Some("closed"),
        "frozen" => Some("frozen"),
        "target_is_issue" => Some("target_is_issue"),
        _ => None,
    }
}

/// Whether a reap `reason` says the run was stopped by its launch, provider,
/// sandbox or admission gate. Such a pass reviewed nothing the PR is
/// answerable for, so a Judge's reap writes no no-verdict
/// record for it (#14951, #16163, #16599, #17488); the backstop bounds
/// re-runs of a Judge that *ran* and ended without a verdict (`exited`,
/// `timeout`), not a runtime fault that is unrelated to the PR.
#[must_use]
pub fn reason_never_reviewed(reason: &str) -> bool {
    matches!(
        reason,
        REASON_LAUNCH_REJECTED
            | REASON_PROVIDER_EXHAUSTED
            | REASON_RATE_LIMITED
            | REASON_SANDBOX_UNAVAILABLE
            | REASON_PROBE_FAILED
            | REASON_SPAWN_FAILED
            | REASON_ALREADY_JUDGED
            | crate::session_exec::refusal::SEAT_BUSY_REASON
    ) || pre_review_refusal(reason).is_some()
}

/// The deadline for one `lease pr reap` child: a bounded lease read (three
/// attempts), one PR read and one PATCH, each with its own `gh` deadline.
pub const REAP_TIMEOUT: Duration = Duration::from_secs(150);

/// One PR lease a role run won: the identity its lease comment names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub pr: u64,
    /// `judge`, `doctor`, or a step's `curator` / `champion` (#11906).
    pub role: String,
    /// The published host id the lease marker carries.
    pub host: String,
    pub sweep: String,
}

/// A dead Champion merge step's own typed outcome, which the daemon read from
/// the step's log (#17033): the outcome word of its last `CHAMPION-STEP`
/// line (#12616) and, for a stop, the gate that line named (#12715). A reap
/// that carries it records that outcome on the lease it releases — the
/// session wrote the line and ended without releasing — where a reap used to
/// record `outcome=none` whatever the step had said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedOutcome {
    /// The PR named by the outcome line.
    pub pr: u64,
    /// The dispatch whose log section supplied the line.
    pub sweep: String,
    /// The outcome word as the line wrote it (`skipped`, `held`, …).
    pub word: String,
    /// The bounded `reason=` gate of a `skipped` / `requeued` stop.
    pub gate: Option<String>,
}

impl Held {
    /// `<pr> <role> <host> <sweep>`.
    #[must_use]
    pub fn line(&self) -> String {
        format!("{} {} {} {}", self.pr, self.role, self.host, self.sweep)
    }

    /// Parse one [`line`](Self::line). Anything else (a role `lease pr` does
    /// not key, a missing or extra field) is `None`.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let mut tokens = line.split_whitespace();
        let pr = tokens.next()?.parse().ok()?;
        let role = tokens.next()?;
        if !matches!(role, "judge" | "doctor" | "curator" | "champion") {
            return None;
        }
        let host = tokens.next()?;
        let sweep = tokens.next()?;
        if tokens.next().is_some() {
            return None;
        }
        Some(Self {
            pr,
            role: role.to_string(),
            host: host.to_string(),
            sweep: sweep.to_string(),
        })
    }

    /// Whether every field is a single non-empty token (a line round-trips).
    fn writable(&self) -> bool {
        [&self.role, &self.host, &self.sweep]
            .iter()
            .all(|f| !f.is_empty() && !f.contains(char::is_whitespace))
    }

    /// The `lease pr reap` argv (after the binary) for this lease. `typed`
    /// adds the dead Champion step's own outcome (#17033) as `--outcome
    /// <word> [--gate <token>]`: the release records it, where a reap
    /// without it records `outcome=none`.
    #[must_use]
    pub fn reap_args(
        &self,
        root: &Path,
        reason: &str,
        typed: Option<&TypedOutcome>,
    ) -> Vec<String> {
        let mut args = vec![
            "lease".into(),
            "pr".into(),
            "reap".into(),
            self.pr.to_string(),
            "--role".into(),
            self.role.clone(),
            "--host".into(),
            self.host.clone(),
            "--sweep-id".into(),
            self.sweep.clone(),
            "--reason".into(),
            reason.into(),
        ];
        if let Some(typed) = typed.filter(|outcome| {
            self.role == "champion" && self.pr == outcome.pr && self.sweep == outcome.sweep
        }) {
            args.extend(["--outcome".into(), typed.word.clone()]);
            if let Some(gate) = &typed.gate {
                args.extend(["--gate".into(), gate.clone()]);
            }
        }
        args.extend(["--workspace".into(), root.to_string_lossy().into_owned()]);
        args
    }
}

/// Every [`Held`] line in `text`, in order, duplicates dropped.
#[must_use]
pub fn parse_file(text: &str) -> Vec<Held> {
    let mut out: Vec<Held> = Vec::new();
    for held in text.lines().filter_map(Held::parse) {
        if !out.contains(&held) {
            out.push(held);
        }
    }
    out
}

/// Where run `item` of `root` lists its won PR leases.
#[must_use]
pub fn path_for(root: &Path, item: &str) -> PathBuf {
    let name: String = item
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    root.join(".loom/state/pr-lease-held")
        .join(format!("{name}.leases"))
}

/// The lease file the launching role run named in [`LEASE_FILE_ENV`], if
/// any (an attended session, or a sweep child, has none).
#[must_use]
pub fn file_from_env() -> Option<PathBuf> {
    std::env::var_os(LEASE_FILE_ENV)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// #17576: the record that step `item` of `root` started on the captain's
/// grant with its lease comment **deferred** — the captain's write gate stood,
/// so the daemon writes the comment once the gate admits it, instead of
/// before the step starts. Beside the step's lease file, under the same
/// name, so the session (which inherits that file's path) reads it. It names
/// the PR and role the deferral is for; a claim for anything else ignores
/// it. Removed when the comment lands, when the session releases, and when
/// the step ends.
#[must_use]
pub fn deferred_path_for(root: &Path, item: &str) -> PathBuf {
    path_for(root, item).with_extension(DEFERRED_SUFFIX)
}

/// The deferred-record's file suffix.
const DEFERRED_SUFFIX: &str = "deferred";

/// The deferred-record's one line: `pr=<PR> role=<role>`.
#[must_use]
pub fn deferred_line(pr: u64, role: &str) -> String {
    format!("pr={pr} role={role}")
}

/// The `(PR, role)` a deferred-record names; `None` for anything else. Pure.
#[must_use]
pub fn parse_deferred(text: &str) -> Option<(u64, &str)> {
    let mut fields = text.trim().split(' ');
    let pr = fields.next()?.strip_prefix("pr=")?.parse().ok()?;
    let role = fields.next()?.strip_prefix("role=")?;
    (fields.next().is_none() && !role.is_empty()).then_some((pr, role))
}

/// Record that step `item`'s lease comment on `pr` (as `role`) is deferred.
pub fn mark_deferred(root: &Path, item: &str, pr: u64, role: &str) -> std::io::Result<()> {
    let path = deferred_path_for(root, item);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, deferred_line(pr, role) + "\n")
}

/// Forget step `item`'s deferred record, whatever became of the comment.
pub fn clear_deferred(root: &Path, item: &str) {
    let _ = std::fs::remove_file(deferred_path_for(root, item));
}

/// [`clear_deferred`] through the lease file a `lease pr` verb inherited
/// ([`file_from_env`]): a deferred step's own record.
pub fn clear_deferred_at(lease_file: &Path) {
    let _ = std::fs::remove_file(lease_file.with_extension(DEFERRED_SUFFIX));
}

/// Whether the lease file `lease_file`'s step has its lease comment deferred
/// for `(pr, role)`: a session's `lease pr` reads its own inherited lease
/// file's sibling. `false` without a lease file (no daemon-launched step).
#[must_use]
pub fn deferred_for(lease_file: Option<&Path>, pr: u64, role: &str) -> bool {
    lease_file.is_some_and(|file| {
        std::fs::read_to_string(file.with_extension(DEFERRED_SUFFIX))
            .ok()
            .is_some_and(|text| {
                parse_deferred(&text)
                    .is_some_and(|(marked_pr, marked_role)| marked_pr == pr && marked_role == role)
            })
    })
}

/// #18065: the record that step `item` of `root` runs on the captain's grant
/// alone: no lease comment exists for it, and none is to be written. Beside
/// the step's lease file, like the deferred record ([`deferred_path_for`]),
/// and naming the same way the item and role it is for. It outlives a daemon
/// restart, so the step's release, its heartbeat and its session all know
/// that the forge holds nothing for this claim. Removed when the step ends.
/// Such a step lists no lease in its lease file, so a reap has nothing to
/// do for it: the captain's row is released instead.
#[must_use]
pub fn record_only_path(root: &Path, item: &str) -> PathBuf {
    path_for(root, item).with_extension(RECORD_ONLY_SUFFIX)
}

/// The record-only file's suffix.
const RECORD_ONLY_SUFFIX: &str = "captain";

/// Record that step `item` claims `pr` (as `role`) on the captain's record
/// alone.
pub fn mark_record_only(root: &Path, item: &str, pr: u64, role: &str) -> std::io::Result<()> {
    let path = record_only_path(root, item);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, deferred_line(pr, role) + "\n")
}

/// Forget step `item`'s record-only file.
pub fn clear_record_only(root: &Path, item: &str) {
    let _ = std::fs::remove_file(record_only_path(root, item));
}

/// Whether the lease file `lease_file`'s step claims `(pr, role)` on the
/// captain's record alone, as a session's `lease pr` reads it.
#[must_use]
pub fn record_only_for(lease_file: Option<&Path>, pr: u64, role: &str) -> bool {
    lease_file.is_some_and(|file| {
        std::fs::read_to_string(file.with_extension(RECORD_ONLY_SUFFIX))
            .ok()
            .is_some_and(|text| parse_deferred(&text) == Some((pr, role)))
    })
}

/// `lease pr claim`, on a won claim: list `held` in the run's lease file.
/// Best-effort; never fails a claim.
pub fn record_in(path: &Path, held: &Held) {
    if !held.writable() {
        return;
    }
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if parse_file(&existing).contains(held) {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{}", held.line());
    }
}

/// `lease pr release`: the claimant released `held` itself, so the daemon
/// has nothing to reap for it. Best-effort.
pub fn forget_in(path: &Path, held: &Held) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let kept: Vec<String> = parse_file(&text)
        .into_iter()
        .filter(|h| h != held)
        .map(|h| h.line() + "\n")
        .collect();
    let _ = std::fs::write(path, kept.concat());
}

/// One role run's lease file: handed to the child at launch, reaped if the
/// run is terminated, removed when the run ends (on drop).
#[derive(Debug)]
pub struct Reaper {
    root: PathBuf,
    path: PathBuf,
}

impl Reaper {
    /// The lease file for run `item` of `root`. Any file left at that path by
    /// an earlier run is cleared, so a reap only ever sees this run's leases.
    #[must_use]
    pub fn plan(root: &Path, item: &str) -> Self {
        let path = path_for(root, item);
        let _ = std::fs::remove_file(&path);
        Self {
            root: root.to_path_buf(),
            path,
        }
    }

    /// The lease file run `item` of `root` already wrote, kept as it is: a
    /// step's leases are listed from its spawn on (#11906), and reaped when
    /// it ends. Removed on drop, like [`plan`](Self::plan)'s.
    #[must_use]
    pub fn existing(root: &Path, item: &str) -> Self {
        Self {
            root: root.to_path_buf(),
            path: path_for(root, item),
        }
    }

    /// Give the launching child its lease-file path.
    pub fn apply(&self, cmd: &mut Command) {
        cmd.env(LEASE_FILE_ENV, &self.path);
    }

    /// The file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The leases this run still holds by its own account.
    #[must_use]
    pub fn held(&self) -> Vec<Held> {
        parse_file(&std::fs::read_to_string(&self.path).unwrap_or_default())
    }

    /// Reap every lease still listed, running `bin lease pr reap …` for each
    /// with `prepare` applied to the command (the per-owner `gh` config, in
    /// production). Returns how many reaps exited 0. A child past
    /// [`REAP_TIMEOUT`] is killed. `typed`, a dead Champion merge step's own
    /// outcome (#17033), rides only the Champion lease for that PR and sweep.
    pub fn reap(
        &self,
        bin: &Path,
        reason: &str,
        typed: Option<&TypedOutcome>,
        prepare: impl Fn(&mut Command),
    ) -> usize {
        let mut ok = 0;
        for held in self.held() {
            let mut cmd = Command::new(bin);
            cmd.args(held.reap_args(&self.root, reason, typed))
                .current_dir(&self.root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            prepare(&mut cmd);
            if run_bounded(cmd, REAP_TIMEOUT) {
                ok += 1;
            } else {
                log::warn!(
                    "pr_lease_reap: could not reap the {} lease on PR #{} ({}); it ages out at \
                     the TTL",
                    held.role,
                    held.pr,
                    held.sweep
                );
            }
        }
        ok
    }

    /// [`reap`](Self::reap) through this daemon's own binary, with the
    /// per-owner `gh` config the role child had. A no-op when nothing is
    /// listed (no binary is resolved).
    pub fn reap_with_daemon(&self, reason: &str, typed: Option<&TypedOutcome>) -> usize {
        if self.held().is_empty() {
            return 0;
        }
        let bin = match daemon_bin() {
            Ok(bin) => bin,
            Err(e) => {
                log::warn!("pr_lease_reap: {e}; the run's PR leases age out at the TTL");
                return 0;
            }
        };
        let root = self.root.clone();
        self.reap(&bin, reason, typed, |cmd| {
            crate::credential_preflight::apply_gh_config_for_root(cmd, &root);
        })
    }
}

/// The binary [`Reaper::reap_with_daemon`] runs: this daemon's own
/// ([`crate::daemon_bin_resolve::resolve_daemon_bin`]), or the stand-in a
/// test installed (`daemon_bin_for_test`).
fn daemon_bin() -> Result<PathBuf, String> {
    #[cfg(test)]
    if let Some(bin) = test_daemon_bin() {
        return Ok(bin);
    }
    crate::daemon_bin_resolve::resolve_daemon_bin()
}

#[cfg(test)]
static TEST_DAEMON_BIN: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn test_daemon_bin() -> Option<PathBuf> {
    TEST_DAEMON_BIN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Run every [`Reaper::reap_with_daemon`] through `bin` until the returned
/// guard drops (tests). The real binary is the test harness, which has no
/// `lease pr` verb, so a test that means to read the reap's own argv — its
/// `--reason`, as `end_step` picks it — hands in a recording script instead.
#[cfg(test)]
pub(crate) fn daemon_bin_for_test(bin: PathBuf) -> TestDaemonBin {
    *TEST_DAEMON_BIN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bin);
    TestDaemonBin
}

/// The guard [`daemon_bin_for_test`] returns: restores the real resolution.
#[cfg(test)]
pub(crate) struct TestDaemonBin;

#[cfg(test)]
impl Drop for TestDaemonBin {
    fn drop(&mut self) {
        *TEST_DAEMON_BIN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Reap the paused step's exact recorded lease, independent of the ephemeral
/// lease file. The caller verifies the resulting marker on the forge.
pub(crate) fn reap_for_roll(root: &Path, held: &Held, gh: &Path) -> bool {
    let Ok(bin) = crate::daemon_bin_resolve::resolve_daemon_bin() else {
        return false;
    };
    let mut cmd = Command::new(bin);
    cmd.args(held.reap_args(root, "roll-requeue", None))
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("LOOM_GH_BIN", gh);
    crate::credential_preflight::apply_gh_config_for_root(&mut cmd, root);
    run_bounded(cmd, REAP_TIMEOUT)
}

/// Whether the reap child exited zero within `limit`. Past it, the child's
/// whole process group is killed, so the `gh` it forked does not outlive it.
fn run_bounded(cmd: Command, limit: Duration) -> bool {
    // #14100: the reap child is the daemon's own binary; attribute its pid.
    matches!(
        crate::self_spawn_log::run_bounded_tracked("pr_lease_reap", cmd, limit),
        Ok(done) if done.succeeded()
    )
}

#[cfg(test)]
#[path = "pr_lease_reap/tests.rs"]
mod tests;
