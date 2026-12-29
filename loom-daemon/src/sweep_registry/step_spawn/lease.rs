//! A non-Builder step's role-keyed lease (#11906): the pre-claim, its
//! renewal while the step runs, and its reap when the step ends.
//!
//! All three run the daemon's own `lease pr` verbs, so the lease a step holds
//! is byte-for-byte the one its prompt's `lease pr claim` / `fence` /
//! `release` read: `<!-- loom:pr-lease role=<role> host=… sweep=<step id>
//! step=<step> -->`.
//!
//! - **Pre-claim**, before the spawn, with no `--watch-pid` (no session to
//!   watch yet): claim-then-verify-order, a yield on loss. The won lease is
//!   listed in the step's lease file (`pr_lease_reap`).
//! - **Renewal**, once the child exists: `lease pr attach --watch-pid
//!   <child>`, renew-only. It re-attaches to the step's own live lease and
//!   starts the detached renewer, which lives as long as the step's session,
//!   never the daemon (#6129). A lease already released or reaped stays
//!   gone: `attach` never posts one. The issue path's renewal ran
//!   only for issue sweeps (`dispatch.rs`), while `child_env_markers` told
//!   every step it was renewed; a Builder step now takes that path, every
//!   other step this one.
//! - **A deferred lease comment** (#17576): when the captain's grant let the
//!   step start while its write gate stood, there is no lease to attach to.
//!   The pre-claim ran the checks and wrote nothing (`--lease-deferred`),
//!   and once the child exists the daemon writes the comment itself
//!   ([`SweepRegistry::spawn_deferred_lease_writer`]): `lease pr claim
//!   --write-deferred --watch-pid <child>`, which asks the gate for the
//!   write's permit, posts nothing once the child has ended, and on landing
//!   starts the renewer as an ordinary claim would. Until it lands the
//!   step's claim is the captain's table alone.
//! - **A record-only claim** (#18065): the pre-claim runs the checks and
//!   writes nothing, as for a deferral, and nothing is written afterwards
//!   either: no renewer and no writer. The captain's row, which the
//!   heartbeat renews, is the claim.
//! - **Reap**, when the step ends: `lease pr reap` for every lease still
//!   listed, as the role runner does for a timed-out run (#11931), so a peer
//!   need not wait out the TTL. A Champion merge step's reap carries that
//!   step's own `CHAMPION-STEP` outcome, read from its log (#17033), so the
//!   lease a session leaves unreleased records what the step decided.

use super::*;
use crate::pr_lease_reap::{self, Reaper};

/// `lease pr claim` exits (`cli/pr_lease.rs`).
const EXIT_HELD: i32 = 0;
const EXIT_UNVERIFIED: i32 = 5;
const EXIT_PEER: i32 = 4;
const EXIT_BACKSTOP: i32 = 6;
const EXIT_ACTIVE: i32 = 7;

/// The deadline for one `lease pr claim`: bounded reads and one post, each
/// with its own `gh` deadline (as `pr_lease_reap::REAP_TIMEOUT`).
const CLAIM_TIMEOUT: Duration = pr_lease_reap::REAP_TIMEOUT;

/// #17576: how long a deferred lease comment's writer asks the gate in one
/// attempt, and the deadline of the attempt around it (the claim's own
/// bounded reads and post after the wait).
const DEFERRED_PERMIT_WAIT: Duration = crate::cli::pr_lease::DEFERRED_PERMIT_WAIT;
const DEFERRED_WRITE_TIMEOUT: Duration = crate::cli::pr_lease::DEFERRED_WRITE_TIMEOUT;

/// #17576: how long the writer of a deferred lease comment keeps asking the
/// gate while the step runs. A hold is at most 15 minutes (`MAX_HOLD`), a
/// re-armed one longer; past this the comment is left unwritten.
const DEFERRED_LEASE_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// #17576: the pause between two attempts a closed gate refused.
const DEFERRED_WRITE_RETRY: Duration = Duration::from_secs(15);

/// The `lease pr` argv (after the binary) for a step's lease: the pre-claim
/// (`claim`, no `watch_pid`), or the renewal start (`attach --watch-pid`,
/// renew-only: it never posts a lease). Pure.
#[must_use]
pub(crate) fn claim_args(
    root: &Path,
    item: u32,
    role: StepRole,
    sweep_id: &str,
    watch_pid: Option<u32>,
    runtime: Option<&str>,
) -> Vec<String> {
    let verb = if watch_pid.is_some() {
        "attach"
    } else {
        "claim"
    };
    let mut args = vec![
        "lease".to_string(),
        "pr".to_string(),
        verb.to_string(),
        item.to_string(),
        "--role".to_string(),
        role.role_name().to_string(),
        "--step".to_string(),
        role.as_str().to_string(),
        "--sweep-id".to_string(),
        sweep_id.to_string(),
    ];
    if let Some(pid) = watch_pid {
        args.extend(["--watch-pid".to_string(), pid.to_string()]);
    }
    // #16709: a Judge step's lease records the runtime the daemon admitted,
    // the dispatch record `forge verdict-proof` binds each counted approval
    // to. The session never writes this flag.
    if let Some(runtime) = runtime.filter(|_| role == StepRole::Judge) {
        args.extend(["--runtime".to_string(), runtime.to_string()]);
    }
    args.extend([
        "--workspace".to_string(),
        root.to_string_lossy().into_owned(),
    ]);
    args
}

/// The pre-claim's argv ([`claim_args`], no watched pid) for a step whose
/// lease comment is deferred (#17576): every check, nothing written. Pure.
#[must_use]
pub(crate) fn pre_claim_args(
    root: &Path,
    item: u32,
    role: StepRole,
    sweep_id: &str,
    runtime: Option<&str>,
    lease_deferred: bool,
) -> Vec<String> {
    let mut args = claim_args(root, item, role, sweep_id, None, runtime);
    if lease_deferred {
        args.push("--lease-deferred".to_string());
    }
    args
}

/// The argv of a deferred step's lease writer (#17576): the ordinary claim,
/// watching the child it is written for, asking the captain's gate before
/// the post. Pure.
#[must_use]
pub(crate) fn deferred_write_args(
    root: &Path,
    item: u32,
    role: StepRole,
    sweep_id: &str,
    pid: u32,
    runtime: Option<&str>,
) -> Vec<String> {
    let mut args = claim_args(root, item, role, sweep_id, None, runtime);
    args.extend([
        "--watch-pid".to_string(),
        pid.to_string(),
        "--write-deferred".to_string(),
    ]);
    args
}

/// The longest stderr tail a claim's span carries, in bytes.
const STDERR_TAIL_MAX: usize = 256;
/// The most of each output stream [`run_bounded`] keeps, in bytes.
const OUTPUT_MAX: usize = 65_536;

/// How one bounded command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimRun {
    Exited(i32),
    /// Past its deadline, killed.
    TimedOut,
    /// The binary could not be started.
    SpawnFailed,
    /// Ended by a signal (no exit code).
    Signaled,
}

impl ClaimRun {
    /// The closed `loom.dispatch.claim_outcome` token.
    fn token(&self) -> &'static str {
        match self {
            Self::Exited(_) => "exited",
            Self::TimedOut => "timed_out",
            Self::SpawnFailed => "spawn_failed",
            Self::Signaled => "signaled",
        }
    }

    /// The exit code, when the command exited.
    fn code(&self) -> Option<i32> {
        match self {
            Self::Exited(code) => Some(*code),
            _ => None,
        }
    }
}

/// What a pre-claim's run left behind, for the `loom.dispatch.step` span:
/// why a `claim_unverified` was (or why a won claim took as long as it did).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimFacts {
    /// `exited`, `timed_out`, `spawn_failed`, `signaled` or `no_binary`.
    pub outcome: &'static str,
    pub exit_code: Option<i32>,
    pub claim_ms: u64,
    /// The last line of the claim's stderr, sanitised and bounded.
    pub stderr_tail: Option<String>,
    /// What a refused Builder claim's rollback did (#12822): `none`,
    /// `lease_yielded`, `label_restored`, `both` or `failed`. `None` when no
    /// rollback ran (a role-keyed claim, which reaps its own leases).
    pub rollback: Option<&'static str>,
}

/// What a pre-claim's exit says. Pure.
pub(crate) fn claim_verdict(run: &ClaimRun) -> std::result::Result<(), StepRefusal> {
    match run {
        ClaimRun::Exited(EXIT_HELD) => Ok(()),
        ClaimRun::Exited(EXIT_PEER) => {
            Err(StepRefusal::new("claim_lost", "a peer holds the live lease"))
        }
        ClaimRun::Exited(EXIT_BACKSTOP) => {
            Err(StepRefusal::new("backstop_hold", "the Judge no-verdict backstop holds this PR"))
        }
        // #12105: another actor (a live lease of another kind, or a recent
        // push by another login) is working the PR; a Doctor stands down.
        ClaimRun::Exited(EXIT_ACTIVE) => Err(StepRefusal::new(
            "peer_active",
            "another actor is active on this PR (a live lease or a recent push)",
        )),
        ClaimRun::Exited(code) => {
            Err(StepRefusal::new("claim_unverified", format!("`lease pr claim` exited {code}")))
        }
        ClaimRun::TimedOut => {
            Err(StepRefusal::new("claim_unverified", "`lease pr claim` timed out"))
        }
        ClaimRun::SpawnFailed => {
            Err(StepRefusal::new("claim_unverified", "`lease pr claim` could not start"))
        }
        ClaimRun::Signaled => {
            Err(StepRefusal::new("claim_unverified", "`lease pr claim` ended by a signal"))
        }
    }
}

/// The last non-empty line of `raw`, control characters stripped, cut to
/// [`STDERR_TAIL_MAX`] bytes on a char boundary. Pure.
fn stderr_tail(raw: &str) -> Option<String> {
    let line = raw.lines().rev().find(|l| !l.trim().is_empty())?;
    let clean: String = line.trim().chars().filter(|c| !c.is_control()).collect();
    let mut end = clean.len().min(STDERR_TAIL_MAX);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    let tail = clean[..end].to_string();
    (!tail.is_empty()).then_some(tail)
}

/// Run `cmd` to completion within `limit`; how it ended, how long it took,
/// and the tail of its stderr plus its (bounded) stdout. The stdout is the
/// claim child's typed channel (`writer_limit::parse_handoff`): vendor output
/// never reaches it. Past `limit` the child's whole process group is killed,
/// so the `gh` it forked does not outlive it.
fn run_bounded(
    cmd: Command,
    limit: Duration,
) -> (ClaimRun, Duration, Option<String>, Option<String>) {
    use crate::proc_exec::{Completion, ExecError};
    let start = Instant::now();
    // #14100: a `lease pr` child is the daemon's own binary; attribute its pid.
    let result = crate::self_spawn_log::run_bounded_tracked("step_lease", cmd, limit);
    let elapsed = start.elapsed();
    let capped =
        |raw: &[u8]| String::from_utf8_lossy(&raw[..raw.len().min(OUTPUT_MAX)]).into_owned();
    let (run, stderr, stdout) = match result {
        Ok(Completion::Exited(out)) => (
            out.status
                .code()
                .map_or(ClaimRun::Signaled, ClaimRun::Exited),
            Some(capped(&out.stderr)),
            Some(capped(&out.stdout)),
        ),
        Ok(Completion::TimedOut { stdout, stderr }) => {
            (ClaimRun::TimedOut, Some(capped(&stderr)), Some(capped(&stdout)))
        }
        Err(ExecError::Spawn(_)) => (ClaimRun::SpawnFailed, None, None),
        // Started, but its result could not be collected. The closed token set
        // has no such outcome; as before (a failed `try_wait` took the
        // deadline's arm) it is the unverified `timed_out`, never a spawn failure.
        Err(ExecError::Collect(_)) => (ClaimRun::TimedOut, None, None),
    };
    let tail = stderr.and_then(|raw| stderr_tail(&raw));
    (run, elapsed, tail, stdout)
}

impl SweepRegistry {
    /// A `loom-daemon lease pr …` command for this workspace, its won leases
    /// listed in `sweep_id`'s lease file. `None` without a daemon binary.
    fn lease_command(&self, sweep_id: &str, args: &[String], pipe_stderr: bool) -> Option<Command> {
        let bin = match crate::daemon_bin_resolve::resolve_daemon_bin() {
            Ok(bin) => bin,
            Err(e) => {
                log::warn!("sweep_registry: no loom-daemon binary for a step lease ({e})");
                return None;
            }
        };
        Some(lease_command_with(
            &bin,
            &self.config.workspace_root,
            sweep_id,
            args,
            pipe_stderr,
            self.config.gh_bin.as_deref(),
        ))
    }

    /// The pre-claim's `lease pr claim` command, built under the lock and
    /// run by [`run_step_claim`] with it released (#11909).
    pub(super) fn step_claim_command(
        &self,
        item: u32,
        role: StepRole,
        sweep_id: &str,
        runtime: Option<&str>,
        lease_deferred: bool,
    ) -> Option<Command> {
        let root = &self.config.workspace_root;
        let _ = std::fs::remove_file(pr_lease_reap::path_for(root, sweep_id));
        let args = pre_claim_args(root, item, role, sweep_id, runtime, lease_deferred);
        self.lease_command(sweep_id, &args, true)
    }

    /// Start the renewal of a just-spawned step's lease, on a detached
    /// thread (the claim's forge reads must not hold the registry lock). A
    /// Builder step's issue lease takes the issue sweep's renewal loop.
    pub(super) fn start_step_lease_renewal(
        &self,
        item: u32,
        role: StepRole,
        sweep_id: &str,
        pid: u32,
        log_path: &Path,
        runtime: Option<&str>,
    ) {
        if self.config.skip_label_flip {
            return;
        }
        if role == StepRole::Builder {
            drop(self.start_lease_renewal_loop(item, sweep_id, pid, log_path));
            return;
        }
        // #18065: a record-only step has no lease to attach to, and none is
        // to be written: the heartbeat renews the captain's row.
        if pr_lease_reap::record_only_path(&self.config.workspace_root, sweep_id).exists() {
            return;
        }
        // #17576: the deferral's record was written just before the spawn,
        // so a step that has one started without its lease comment.
        if pr_lease_reap::deferred_path_for(&self.config.workspace_root, sweep_id).exists() {
            self.spawn_deferred_lease_writer(item, role, sweep_id, pid, runtime);
            return;
        }
        let args =
            claim_args(&self.config.workspace_root, item, role, sweep_id, Some(pid), runtime);
        let Some(cmd) = self.lease_command(sweep_id, &args, false) else {
            return;
        };
        let id = sweep_id.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("step-lease-renew-{item}"))
            .spawn(move || match run_bounded(cmd, CLAIM_TIMEOUT).0 {
                ClaimRun::Exited(EXIT_HELD) => {}
                run => log::warn!(
                    "sweep_registry: {id}: lease renewal did not start ({run:?}); the lease \
                     ages out at the TTL"
                ),
            });
        if let Err(e) = spawned {
            log::warn!("sweep_registry: {sweep_id}: no lease-renewal thread ({e})");
        }
    }

    /// #17576: write a deferred step's lease comment once the captain's
    /// write gate admits it. The step already runs: the pre-claim ran every
    /// check and wrote nothing, so there is no lease to attach a renewer to.
    /// A detached thread runs `lease pr claim --write-deferred --watch-pid
    /// <child>` for the step until the comment lands (the claim then starts
    /// the renewer itself), the step ends, the claim's own checks refuse it,
    /// or [`DEFERRED_LEASE_DEADLINE`] passes — each attempt asking the gate
    /// for the write's permit and waiting as long as
    /// [`DEFERRED_PERMIT_WAIT`]. An attempt that outlives the step posts
    /// nothing. Past the deadline the comment is never written: the step ran
    /// on the captain's claim with no forge record of its lease, which is
    /// the audit trail's degradation during a hold, and is logged as such.
    fn spawn_deferred_lease_writer(
        &self,
        item: u32,
        role: StepRole,
        sweep_id: &str,
        pid: u32,
        runtime: Option<&str>,
    ) {
        let root = &self.config.workspace_root;
        let args = deferred_write_args(root, item, role, sweep_id, pid, runtime);
        let Ok(bin) = crate::daemon_bin_resolve::resolve_daemon_bin() else {
            log::warn!(
                "sweep_registry: {sweep_id}: no loom-daemon binary; the deferred lease comment \
                 on #{item} will not be written"
            );
            return;
        };
        // A `Command` is spent by one run, so every attempt is built anew.
        let build = {
            let (root, id, args, gh) =
                (root.clone(), sweep_id.to_string(), args, self.config.gh_bin.clone());
            move || {
                let mut cmd = lease_command_with(&bin, &root, &id, &args, true, gh.as_deref());
                cmd.env("LOOM_WRITE_PERMIT_WAIT_SECS", DEFERRED_PERMIT_WAIT.as_secs().to_string());
                cmd
            }
        };
        let id = sweep_id.to_string();
        let spawned = std::thread::Builder::new()
            .name(format!("step-lease-write-{item}"))
            .spawn(move || {
                let started = Instant::now();
                loop {
                    match run_bounded(build(), DEFERRED_WRITE_TIMEOUT).0 {
                        ClaimRun::Exited(EXIT_HELD) => {
                            log::info!(
                                "sweep_registry: {id}: deferred lease comment landed on #{item}"
                            );
                            return;
                        }
                        run => {
                            let again = matches!(
                                run,
                                ClaimRun::Exited(EXIT_UNVERIFIED)
                                    | ClaimRun::TimedOut
                                    | ClaimRun::Signaled
                            ) && crate::daemon_install_state::pid_alive(pid)
                                && started.elapsed() < DEFERRED_LEASE_DEADLINE;
                            if !again {
                                log::warn!(
                                    "sweep_registry: {id}: deferred lease comment on #{item} not \
                                     written ({run:?}); the step's claim is the captain's table \
                                     alone (#17576)"
                                );
                                return;
                            }
                            std::thread::sleep(DEFERRED_WRITE_RETRY);
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("sweep_registry: {sweep_id}: no lease-write thread ({e})");
        }
    }

    /// Reap every PR lease the step `sweep_id` still lists (#11931's reap),
    /// on a detached thread, recording `reason`. The lease file is removed
    /// afterwards. A no-op when the step listed none. `typed` is a Champion
    /// merge step's own `CHAMPION-STEP` outcome, read from its log (#17033):
    /// the reap records it on the lease the session left, instead of
    /// `outcome=none`.
    pub(crate) fn reap_step_leases(
        &self,
        sweep_id: &str,
        reason: &'static str,
        typed: Option<&crate::pr_lease_reap::TypedOutcome>,
    ) {
        let reaper = Reaper::existing(&self.config.workspace_root, sweep_id);
        if reaper.held().is_empty() {
            return;
        }
        let id = sweep_id.to_string();
        let typed = typed.cloned();
        let spawned = std::thread::Builder::new()
            .name("step-lease-reap".to_string())
            .spawn(move || {
                let reaped = reaper.reap_with_daemon(reason, typed.as_ref());
                log::info!("sweep_registry: {id}: reaped {reaped} lease(s) ({reason}, #11906)");
            });
        if let Err(e) = spawned {
            log::warn!("sweep_registry: {sweep_id}: no lease-reap thread ({e}); leases age out");
        }
    }
}

/// A `loom-daemon lease pr …` child of this daemon: its lease file named in
/// the environment, its stdout the typed handoff channel, its stderr piped
/// or dropped, the writer's `gh` and the config for `root` applied. The one
/// builder the pre-claim, the renewal and the deferred writer share.
fn lease_command_with(
    bin: &Path,
    root: &Path,
    sweep_id: &str,
    args: &[String],
    pipe_stderr: bool,
    gh: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(root)
        .env(pr_lease_reap::LEASE_FILE_ENV, pr_lease_reap::path_for(root, sweep_id))
        .stdin(Stdio::null())
        // The claim's stdout is its typed handoff channel (#13746); on a
        // won claim it stays the `host sweep` line, on a stand-down the
        // bounded writer facts. Piped for every verb; nobody reads the
        // renewal's.
        .stdout(Stdio::piped())
        .stderr(if pipe_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    if let Some(gh) = gh {
        cmd.env("LOOM_GH_BIN", gh);
    }
    crate::credential_preflight::apply_gh_config_for_root(&mut cmd, root);
    cmd
}

/// Run a pre-claim command ([`SweepRegistry::step_claim_command`]); no
/// registry state is read, so the caller holds no lock. The facts of the
/// run, won or refused (#12183). A confirmed writer rate limit the child
/// handed over (`writer_limit::parse_handoff` of its stdout, the one typed
/// channel vendor output cannot reach) is the distinct
/// `writer_rate_limited` refusal (#13746); a content-creation block handed
/// over the same way is `content_creation_blocked` (#17575); every other way
/// the claim fails stays `claim_unverified`.
pub(super) fn run_step_claim(cmd: Option<Command>) -> std::result::Result<ClaimFacts, StepRefusal> {
    let Some(cmd) = cmd else {
        let mut refusal = StepRefusal::new("claim_unverified", "no loom-daemon binary");
        refusal.claim = Some(Box::new(ClaimFacts {
            outcome: "no_binary",
            exit_code: None,
            claim_ms: 0,
            stderr_tail: None,
            rollback: None,
        }));
        return Err(refusal);
    };
    let (run, elapsed, tail, stdout) = run_bounded(cmd, CLAIM_TIMEOUT);
    let facts = ClaimFacts {
        outcome: run.token(),
        exit_code: run.code(),
        claim_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        stderr_tail: tail,
        rollback: None,
    };
    // The typed handoff only ever upgrades the child's own unverified
    // exit: an EXIT_HELD (or any other) run never reads one.
    let unverified = run.code() == Some(EXIT_UNVERIFIED);
    let writer_limited = unverified
        .then(|| {
            stdout
                .as_deref()
                .and_then(crate::writer_limit::parse_handoff)
        })
        .flatten();
    // #17575: the content-creation block hands over on its own line.
    let content_block = (unverified && writer_limited.is_none())
        .then(|| {
            stdout
                .as_deref()
                .and_then(crate::writer_limit::parse_content_block_handoff)
        })
        .flatten();
    match claim_verdict(&run) {
        Ok(()) => Ok(facts),
        Err(mut refusal) => {
            if let Some(limited) = writer_limited {
                let reset = limited
                    .reset_utc()
                    .map_or_else(|| "reset unconfirmed".to_string(), |at| at.to_string());
                refusal = StepRefusal::new(
                    crate::writer_limit::OUTCOME,
                    format!("the writer is rate-limited ({}): {}", limited.stage.as_str(), reset),
                );
                refusal.writer_limit = Some(Box::new(limited));
            } else if let Some(block) = content_block {
                refusal = StepRefusal::content_block(block);
            } else if let Some(tail) = &facts.stderr_tail {
                refusal.detail = format!("{} (stderr: {tail})", refusal.detail);
            }
            refusal.claim = Some(Box::new(facts));
            Err(refusal)
        }
    }
}

#[cfg(test)]
mod facts_tests {
    use super::*;

    #[test]
    fn the_stderr_tail_is_the_last_line_clean_and_bounded() {
        assert_eq!(stderr_tail("a\nboom: no gh\n\n").as_deref(), Some("boom: no gh"));
        assert_eq!(stderr_tail("x\u{1b}[31mred\u{7}").as_deref(), Some("x[31mred"));
        assert_eq!(stderr_tail("  \n"), None);
        let long = "é".repeat(300);
        let tail = stderr_tail(&long).unwrap();
        assert!(tail.len() <= STDERR_TAIL_MAX);
        assert!(tail.chars().all(|c| c == 'é'));
    }

    #[test]
    fn each_way_a_claim_can_end_has_its_outcome() {
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script])
                .stderr(Stdio::piped())
                .stdout(Stdio::piped());
            run_bounded(cmd, Duration::from_secs(5))
        };
        let (run, _, tail, stdout) = sh("echo cause >&2; exit 5");
        assert_eq!((run.token(), run.code()), ("exited", Some(5)));
        assert_eq!(tail.as_deref(), Some("cause"));
        assert_eq!(stdout.as_deref(), Some(""));
        let (run, _, _, _) = sh("kill -9 $$");
        assert_eq!((run.token(), run.code()), ("signaled", None));
        let (run, _, _, _) = run_bounded(Command::new("/nonexistent/loom-claim"), CLAIM_TIMEOUT);
        assert_eq!(run.token(), "spawn_failed");
        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 5"]);
        let (run, elapsed, _, _) = run_bounded(slow, Duration::from_millis(300));
        assert_eq!(run.token(), "timed_out");
        assert!(elapsed < Duration::from_secs(3));
    }

    /// The deadline takes the claim child's whole process group, so a `gh` it
    /// forked does not outlive it (#15580).
    #[cfg(unix)]
    #[test]
    fn a_timed_out_claim_takes_its_grandchild_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            &crate::exec_test_support::hung_with_grandchild(&pidfile),
        ])
        .stdin(Stdio::null());
        let (run, _, _, _) = run_bounded(cmd, Duration::from_millis(600));
        assert_eq!(run.token(), "timed_out");
        assert!(
            !crate::exec_test_support::grandchild_outlived(&pidfile),
            "the claim child's grandchild outlived the deadline"
        );
    }

    /// A confirmed writer rate limit the child handed over on stdout is the
    /// distinct refusal (#13746); vendor stderr shaped like a marker never
    /// is. The stub stands in for `lease pr claim` (both pipes set, as
    /// [`SweepRegistry::step_claim_command`] builds it).
    #[test]
    fn a_typed_handoff_upgrades_only_the_unverified_exit() {
        let handoff = crate::writer_limit::WriterLimited::classify(
            crate::writer_limit::WriterStage::LeasePost,
            None,
            "gh: API rate limit exceeded for installation ID 151241341 (HTTP 403)",
        )
        .unwrap();
        let claim = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script])
                .stderr(Stdio::piped())
                .stdout(Stdio::piped());
            run_step_claim(Some(cmd))
        };
        // Exit 5 + typed handoff: the writer refusal.
        let line = handoff.handoff_line();
        let e = claim(&format!("echo boom >&2; echo '{line}'; exit 5")).unwrap_err();
        assert_eq!(e.reason, crate::writer_limit::OUTCOME);
        assert!(e.writer_limit.is_some());
        assert_eq!(
            e.claim.as_ref().and_then(|c| c.stderr_tail.as_deref()),
            Some("boom"),
            "the stderr tail stays the diagnostic"
        );
        // Exit 5 with vendor stderr shaped like a marker: still unverified.
        let e = claim("echo 'loom-claim-writer-limited {\"stage\":\"comment_post\"}' >&2; exit 5")
            .unwrap_err();
        assert_eq!(e.reason, "claim_unverified");
        assert!(e.writer_limit.is_none());
        // A handoff on a won claim is ignored.
        let line = handoff.handoff_line();
        assert!(claim(&format!("echo '{line}'; exit 0")).is_ok());
        // Exit 4 (a peer) with a handoff is still a peer loss.
        let line = handoff.handoff_line();
        let e = claim(&format!("echo '{line}'; exit 4")).unwrap_err();
        assert_eq!(e.reason, "claim_lost");
    }

    /// #17575: a content-creation block handed over on stdout is its own
    /// refusal, so the spawn tells the captain; vendor stderr saying so is
    /// still unverified, and the primary handoff wins when both are present.
    #[test]
    fn a_content_block_handoff_is_its_own_refusal() {
        let block = crate::writer_limit::ContentBlock::classify(
            crate::writer_limit::WriterStage::LeasePost,
            "gh: You have exceeded a secondary rate limit and have been temporarily blocked from content creation (HTTP 403)",
        )
        .unwrap();
        let claim = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script])
                .stderr(Stdio::piped())
                .stdout(Stdio::piped());
            run_step_claim(Some(cmd))
        };
        let line = block.handoff_line();
        let e = claim(&format!("echo boom >&2; echo '{line}'; exit 5")).unwrap_err();
        assert_eq!(e.reason, crate::writer_limit::CONTENT_BLOCK_OUTCOME);
        assert_eq!(e.content_block.as_deref(), Some(&block));
        assert!(e.writer_limit.is_none());
        assert_eq!(e.claim.as_ref().and_then(|c| c.stderr_tail.as_deref()), Some("boom"));
        // Vendor stderr alone never names the block.
        let e = claim("echo 'temporarily blocked from content creation' >&2; exit 5").unwrap_err();
        assert_eq!(e.reason, "claim_unverified");
        assert!(e.content_block.is_none());
        // A handoff on a won claim is ignored.
        assert!(claim(&format!("echo '{line}'; exit 0")).is_ok());
    }
}
