use super::*;
use crate::tokens_pool::health::TerminalClassification;
use crate::tokens_pool::seat::{CONTAINMENT_LABEL, RUNTIME_LABEL};
use crate::tokens_pool::session_lifecycle::{SESSION_POSTURE, SESSION_POSTURE_LABEL};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkerExit {
    Clean,
    NeverLaunched,
}

/// Strip this invocation's control frames, forwarding all other bytes. The
/// worker emits its final frame after reaping its children, so its normal
/// cleanup supersedes any earlier frame in a child's stderr.
pub(super) fn forward_stderr(
    mut input: impl Read,
    mut output: impl Write,
    mut capture: Option<File>,
    id: &str,
) -> std::io::Result<Option<WorkerExit>> {
    let clean = ack(id);
    let unrun = unlaunched_ack(id);
    let mut result = None;
    let mut pending = Vec::new();
    let mut bytes = [0; 4096];
    let mut forward = |data: &[u8]| -> std::io::Result<()> {
        output.write_all(data)?;
        output.flush()?;
        if let Some(file) = &mut capture {
            file.write_all(data)?;
        }
        Ok(())
    };
    loop {
        let count = input.read(&mut bytes)?;
        pending.extend_from_slice(&bytes[..count]);
        while let Some((at, outcome)) =
            pending
                .windows(clean.len())
                .enumerate()
                .find_map(|(at, w)| {
                    if w == clean {
                        Some((at, WorkerExit::Clean))
                    } else if w == unrun {
                        Some((at, WorkerExit::NeverLaunched))
                    } else {
                        None
                    }
                })
        {
            forward(&pending[..at])?;
            pending.drain(..at + clean.len());
            result = Some(outcome);
        }
        let flush = if count == 0 {
            pending.len()
        } else {
            pending.len().saturating_sub(clean.len() - 1)
        };
        forward(&pending[..flush])?;
        if flush > 0 && result == Some(WorkerExit::NeverLaunched) {
            result = None; // A refusal is authoritative only as the terminal frame.
        }
        pending.drain(..flush);
        if count == 0 {
            return Ok(result);
        }
    }
}

/// How a bounded docker probe ended.
#[derive(Debug, PartialEq)]
pub(super) enum Probed {
    /// Docker exited zero; its trimmed stdout.
    Answered(String),
    /// Docker exited non-zero (for `inspect`: no such container, or it could
    /// not be inspected).
    Failed,
    /// The probe was given up on: its deadline, a host signal, or the
    /// launcher going away. It says nothing about the container.
    Abandoned,
}

impl Probed {
    fn answer(&self) -> Option<&str> {
        match self {
            Self::Answered(text) => Some(text),
            Self::Failed | Self::Abandoned => None,
        }
    }
}

/// The docker CLI the preflight probes launch (#14885): the shared override →
/// `$PATH` → fallback resolution. Failure is reported as an io `NotFound`
/// error so the caller's existing not-found arm (exit 127) fires for a
/// missing docker and a broken explicit override alike.
pub(super) fn probe_program() -> Result<std::path::PathBuf> {
    crate::docker_bin::resolve().map_err(|error| {
        anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::NotFound, error.to_string()))
    })
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

fn probe(args: &[&str], parent: i32) -> Result<Probed> {
    let mut child = Command::new(probe_program()?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    // Drain stdout while waiting: a full `docker inspect` object can exceed
    // the pipe buffer, and a child blocked on a full pipe never exits, which
    // would read as the probe deadline (#10364).
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).map(|_| text)
    });
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            let text = reader
                .join()
                .map_err(|_| anyhow::anyhow!("docker probe reader panicked"))??;
            return Ok(if status.success() {
                Probed::Answered(text.trim().to_string())
            } else {
                Probed::Failed
            });
        }
        if started.elapsed() >= PROBE_TIMEOUT
            || SIGNAL.load(Ordering::Relaxed) != 0
            || unsafe { libc::getppid() } != parent
        {
            let trigger = if started.elapsed() >= PROBE_TIMEOUT {
                "probe-deadline"
            } else if SIGNAL.load(Ordering::Relaxed) != 0 {
                "host-signal"
            } else {
                "host-reparented"
            };
            eprintln!(
                "session-exec: probe abandoned (trigger={trigger}, docker {})",
                args.first().unwrap_or(&"")
            );
            child.kill()?;
            child.wait()?;
            return Ok(Probed::Abandoned);
        }
        std::thread::sleep(POLL);
    }
}

/// What the one pre-exec `docker inspect` says about a dispatch (#10364).
#[derive(Debug, PartialEq)]
pub(super) enum Preflight {
    /// Docker said the container cannot take a dispatch: it does not exist,
    /// or its inspect is not a running container. Refuse as `SESSION_DOWN`.
    NotRunning,
    /// Docker did not say anything (the probe was abandoned). Refuse, as
    /// before, but name no cause: the container may well be running (#10455).
    Unknown,
    /// Docker said the container is running and listed its mounts, and none
    /// covers the workdir. Refuse as `SESSION_MOUNT_STALE`. Carries the
    /// inspect object, for the operator's recreate command.
    MountStale(serde_json::Value),
    /// Running and the workdir is mounted.
    Ready(serde_json::Value),
}

/// Read both pre-exec answers from one `docker inspect --type container`.
///
/// Whether the container is running fails closed, exactly as the
/// `{{.State.Running}}` template probe this replaces did: anything but an
/// answered, parsed object that `session_state::container_running` accepts
/// refuses. The mount check then reads that same object, so it costs no
/// docker call and can only refuse on what docker actually answered: an
/// abandoned or failed inspect never reaches it, so it never becomes
/// `SESSION_MOUNT_STALE`.
pub(super) fn preflight(inspect: &Probed, workdir: &str) -> Preflight {
    use crate::tokens_pool::session_state::{container_running, workdir_unmounted};
    let text = match inspect {
        Probed::Abandoned => return Preflight::Unknown,
        Probed::Failed => return Preflight::NotRunning,
        Probed::Answered(text) => text,
    };
    let state = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| value.get(0).cloned());
    match state {
        Some(state) if !container_running(&state) => Preflight::NotRunning,
        Some(state) if workdir_unmounted(&state, workdir) => Preflight::MountStale(state),
        Some(state) => Preflight::Ready(state),
        None => Preflight::NotRunning,
    }
}

/// The daemon's read-only admission probe uses the same inspect and preflight
/// as the supervised launcher, without the standalone CLI's signal handling.
pub(super) fn inspect_ready(container: &str, workdir: &str) -> Result<Value> {
    let mut command = Command::new(probe_program()?);
    command
        .args(["inspect", "--type", "container", container])
        .stdin(Stdio::null());
    let answer = match crate::proc_exec::run_bounded(command, PROBE_TIMEOUT)? {
        crate::proc_exec::Completion::Exited(output) if output.status.success() => {
            Probed::Answered(String::from_utf8(output.stdout)?)
        }
        _ => bail!("could not inspect seat {container}"),
    };
    match preflight(&answer, workdir) {
        Preflight::Ready(state) => Ok(state),
        _ => bail!("seat {container} cannot run in {workdir}"),
    }
}

/// What the operator is told when a dispatch is refused for a stale mount:
/// the cause and the recreate command, on one line. The machine-readable
/// cause is the `refusal::announce` line printed with it.
pub(super) fn mount_stale_line(
    container: &str,
    workdir: &str,
    state: &serde_json::Value,
) -> String {
    let account = container.trim_start_matches("loom-codex-session-");
    let workspace = crate::tokens_pool::session_state::workspace_label(state)
        .map_or_else(|| "<checkout parent>".to_string(), |w| w.display().to_string());
    format!(
        "session-exec: {workdir} is not mounted in {container}, which was created before this \
         repository was registered (#10364); when the daemon's session reconciler is enabled it \
         recreates the container once idle, otherwise run: loom-daemon accounts session stop \
         {account} && loom-daemon accounts session start {account} --mount-workspace \
         {workspace}"
    )
}

/// Preserve the write order of a caller's combined log across Docker's two
/// channels. Separate output streams and the Codex stderr sidecar still need
/// independent delivery.
fn combined_log() -> bool {
    use rustix::fs::{fstat, FileType};
    let (Ok(out), Ok(err)) = (fstat(std::io::stdout()), fstat(std::io::stderr())) else {
        return false;
    };
    matches!(FileType::from_raw_mode(out.st_mode), FileType::RegularFile | FileType::Fifo)
        && out.st_ino != 0
        && out.st_dev == err.st_dev
        && out.st_ino == err.st_ino
}

/// The supervised `docker exec` for `args`. `env` entries become `--env`
/// arguments; `child_env` values are set on this `docker` child only, never in
/// argv, for the bare `--env NAME` entries that copy them (#13916).
pub(crate) fn exec_command(args: &HostArgs, id: &str) -> Command {
    // Shared lookup (#14885); a resolution failure keeps an unlaunchable
    // name carrying the reason, so the spawn below fails rather than
    // falling back to a PATH docker an invalid override forbids.
    let mut command = Command::new(crate::docker_bin::scoped_or_fail_open(None));
    command.args(["exec", "-i", "--workdir", &args.workdir]);
    for env in &args.env {
        command.args(["--env", env]);
    }
    if args.stderr_file.is_none() && args.codex_stdout_id.is_none() && combined_log() {
        command.args(["--env", &format!("{COMBINED_LOG}=1")]);
    }
    command.envs(args.child_env.iter().map(|(k, v)| (k, v)));
    command
        .args([
            &args.container,
            "loom-daemon",
            "session-exec",
            "worker",
            "--id",
            id,
            "--",
        ])
        .args(&args.command);
    command
}

pub fn run(args: HostArgs) -> Result<i32> {
    let codex = CodexAdmission::new(&args.command);
    run_with_admission(args, codex)
}

pub(crate) fn run_with_admission(args: HostArgs, codex: CodexAdmission) -> Result<i32> {
    run_supervised(args, None, codex)
}

/// A per-seat launch (Claude #14371, OpenCode #14370): what the supervisor
/// verifies about the inspected container before the exec, and the runtime it
/// names in refusals. One transport serves every seat kind; a kind supplies
/// only its own binding.
pub(super) trait Seat {
    /// The runtime, for refusal messages (`claude`, `opencode`).
    fn runtime(&self) -> &'static str;
    /// Whether this seat re-enters the native worker dispatcher.
    fn redispatches_worker(&self) -> bool {
        false
    }
    /// Bind both the launch record and the exec to the inspected instance,
    /// after verifying the container is this kind of seat and mounts the
    /// seat's registered state. A container recreated under the same name
    /// cannot receive this launch.
    fn bind_launch(&self, args: &mut HostArgs, state: &Value) -> Result<()>;
}

/// The verification every seat kind runs before its exec (Claude #14371,
/// OpenCode #14370), shared so a third kind adds only its binding (#16155).
/// The inspected container must be a managed seat of this kind — the
/// `runtime` and `containment` labels under the shared label keys, and the
/// hardened posture — and mount each entry of `state_mounts` (`(destination,
/// host directory, what a refusal calls it)`) read-write from its registered
/// host directory; every other mount's host source must pass
/// `check_mount_sources`. The resulting identity can address a read-only
/// probe or bind a launch to this inspected instance.
pub(super) fn verify_seat<'a>(
    container: &str,
    state: &'a Value,
    kind: &str,
    runtime: &str,
    containment: &'static str,
    state_mounts: &[(&str, &Path, &str)],
    check_mount_sources: impl FnOnce(&[&Path]) -> Result<()>,
) -> Result<VerifiedSeat<'a>> {
    let labels = &state["Config"]["Labels"];
    ensure!(
        labels[RUNTIME_LABEL] == runtime
            && labels[CONTAINMENT_LABEL] == containment
            && labels[SESSION_POSTURE_LABEL] == SESSION_POSTURE,
        "container {container} is not a managed {kind} seat"
    );
    let violations = posture::container_violations(state);
    ensure!(violations.is_empty(), "{kind} seat posture mismatch: {}", violations.join(", "));
    let mounts = state["Mounts"]
        .as_array()
        .with_context(|| format!("missing {kind} seat mounts"))?;
    let is_state_mount = |mount: &Value, destination: &str| {
        mount["Destination"] == destination && mount["Type"] == "bind" && mount["RW"] == true
    };
    for (destination, dir, missing) in state_mounts.iter().copied() {
        let registered = dir.canonicalize()?;
        ensure!(
            mounts.iter().any(|mount| {
                is_state_mount(mount, destination)
                    && mount["Source"].as_str().map(Path::new) == Some(registered.as_path())
            }),
            "{kind} seat does not mount its registered {missing}"
        );
    }
    // Every other mount — workspace roots, credential directories, extra
    // read-only mounts — must not expose the seat-state tree or a pool.
    let others: Vec<&Path> = mounts
        .iter()
        .filter(|mount| {
            !state_mounts
                .iter()
                .any(|(destination, _, _)| is_state_mount(mount, destination))
        })
        .filter_map(|mount| mount["Source"].as_str().map(Path::new))
        .collect();
    check_mount_sources(&others)?;
    let (Some(id), Some(digest), Some(image)) =
        (state["Id"].as_str(), state["Image"].as_str(), state["Config"]["Image"].as_str())
    else {
        bail!("{kind} seat inspect has no container or image identity");
    };
    ensure!(
        !id.is_empty() && digest.starts_with("sha256:") && !image.is_empty(),
        "incomplete {kind} seat launch identity"
    );
    Ok(VerifiedSeat {
        id,
        digest,
        image,
        containment,
        state,
    })
}

pub(super) struct VerifiedSeat<'a> {
    pub(super) id: &'a str,
    digest: &'a str,
    image: &'a str,
    containment: &'static str,
    state: &'a Value,
}

impl VerifiedSeat<'_> {
    pub(super) fn bind(self, args: &mut HostArgs) {
        if let Ok(dir) = std::env::var("GH_CONFIG_DIR") {
            if !dir.is_empty() && posture::mounted(self.state, &dir) {
                args.env.push("GH_CONFIG_DIR".into());
            }
        }
        let Self {
            id,
            digest,
            image,
            containment,
            ..
        } = self;
        eprintln!("# LOOM_DISPATCH_MODE mode=container image={image} cpus=none memory=none containment={containment} container_id={id} image_digest={digest}");
        args.container = id.to_owned();
    }
}

/// Launch context every seat forwards into its exec, BY NAME only — never a
/// value on argv (Claude #14371, OpenCode #14370): the Loom identifiers the
/// in-container copy needs, plus the forge and tracing variables. HOME, the
/// harness's own config directory, PATH, alternate provider keys and host
/// pool paths belong to the container and are deliberately absent; a seat
/// that needs a credential forwards its NAME separately, so docker reads the
/// value from this process's environment and nowhere else.
pub(super) fn seat_context_env() -> Vec<String> {
    let mut env = Vec::new();
    for (name, value) in std::env::vars_os() {
        let Some(name) = name.to_str() else { continue };
        if !value.is_empty()
            && (name.starts_with("OTEL_")
                || matches!(
                    name,
                    "TRACEPARENT"
                        // #18045: what the in-container journal writers need;
                        // the relay repoints an unreachable context file.
                        | "LOOM_TRACEPARENT"
                        | "LOOM_TRACE_CONTEXT_FILE"
                        | "GH_TOKEN"
                        | "GITHUB_TOKEN"
                        | "LOOM_ROLE"
                        | "LOOM_RUNTIME"
                        | "LOOM_TERMINAL_ID"
                        | "LOOM_SWEEP_ID"
                        | "LOOM_SWEEP_NICE"
                        | "LOOM_SWEEP_NICENESS"
                        | "LOOM_SWEEP_CPU_QUOTA"
                        | "LOOM_SWEEP_CPU_BUDGET_CORES"
                        | "LOOM_SWEEP_RESERVED_CORES"
                        | "LOOM_SWEEP_CLAIM_OWNED"
                        | "LOOM_SWEEP_LEASE_RENEW_DISPATCHED"
                        | "LOOM_LEASE_HOST_ID"
                        | "LOOM_LEASE_PUBLISH_HOSTNAME"
                        | "LOOM_HOST_ID"
                        | "LOOM_ACCOUNT_NAME"
                        | "LOOM_ACCOUNT_PROVIDER"
                        | "LOOM_ACCOUNT_UPSTREAM_ID"
                        | "LOOM_DAEMON_ITEM_ID"
                        | "LOOM_DOCTOR_CYCLE_GRANT_ID"
                        | "LOOM_WORKTREE_PATH"
                        | "LOOM_WORKTREE_ROOT"
                        | "LOOM_PROJECT_ROOT"
                        | "LOOM_ROLE_PR_LEASE_FILE"
                        | "LOOM_PICK_JOURNAL"
                        | "LOOM_CLAUDE_SESSION_ID"
                        | "LOOM_RESUME_SESSION_ID"
                        | "LOOM_RESUME_PROMPT"
                        | "LOOM_ROLL_PAUSE_DIR"
                        | "LOOM_MODEL"
                        | "LOOM_EFFORT"
                        | "LOOM_SERVICE_TIER"
                        | "LOOM_MERGE_QUEUE_BROKER_REQUIRED"
                        | "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS"
                        | "CLAUDE_CODE_PROMPT_CACHE_TTL"
                        | "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL"
                        | "LOOM_CLAUDE_EXCLUDE_DYNAMIC_SYSTEM_PROMPT"
                        | "CARGO_PROFILE_DEV_DEBUG"
                        | "CARGO_PROFILE_TEST_DEBUG"
                ))
        {
            env.push(name.to_owned());
        }
    }
    env
}

/// The git identity a seat forwards, split the way the transport consumes it.
#[derive(Default)]
pub(super) struct GitIdentity {
    /// The `--env NAME` entries (names only, never values).
    pub env: Vec<String>,
    /// The values, set on the `docker` client process only (#13916).
    pub child_env: Vec<(String, String)>,
}

/// The git author/committer identity a seat forwards: the host's values, or
/// git's own configured ones when unset. Names go on argv; values are set on
/// the `docker` client process only (#13916), so a value never reaches argv.
pub(super) fn git_identity_env() -> Result<GitIdentity> {
    let mut env = Vec::new();
    let mut child_env = Vec::new();
    for (key, names) in [
        ("user.name", ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"]),
        ("user.email", ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"]),
    ] {
        let configured = Command::new("git")
            .args(["config", "--get", key])
            .output()?;
        let fallback = String::from_utf8_lossy(&configured.stdout);
        for name in names {
            let value = std::env::var(name).unwrap_or_else(|_| fallback.trim().to_owned());
            if !value.is_empty() {
                env.push(name.into());
                child_env.push((name.into(), value));
            }
        }
    }
    Ok(GitIdentity { env, child_env })
}

/// Forward `LOOM_GH_GATEWAY_DIR` by name into a non-private-clone session
/// container (host-mode Codex, Claude seat, OpenCode seat) when the directory
/// is actually mounted in that container (#17271).
///
/// Private-clone containers own their own fixed container path
/// (`/run/loom/.loom/gh-config-gateway`) set at create time and are left
/// untouched. Existing live containers created before gateway mounting was
/// added are never hard-failed: when `LOOM_GH_GATEWAY_DIR` is set on the host
/// but absent from the container's mounts, this returns a non-fatal warning
/// naming the container so the operator knows to recreate it.
pub(super) fn forward_gateway_env(
    args: &mut HostArgs,
    state: &Value,
    gateway_dir: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if crate::tokens_pool::session_state::is_private_clone(state) {
        return None;
    }
    let dir = gateway_dir
        .and_then(|v| v.to_str())
        .filter(|v| !v.is_empty())?;
    let key = crate::forge_gateway::DIR_ENV;
    let already_set = args
        .env
        .iter()
        .any(|entry| entry == key || entry.split_once('=').is_some_and(|(k, _)| k == key));
    if already_set {
        return None;
    }
    if posture::mounted(state, dir) {
        args.env.push(key.into());
        None
    } else {
        Some(format!(
            "{key} ({dir}) is not mounted in {} — in-container gh/forge reads will bypass the \
             github-read gateway until the container is recreated (#17271)",
            args.container
        ))
    }
}

/// A return before the host creates the supervised exec proves that this
/// invocation could not have launched Codex. Emit one host-side result before
/// the worker receives a lease or can put agent output on the stream.
pub(crate) struct CodexAdmission {
    pending: bool,
}

impl CodexAdmission {
    pub(crate) fn new(command: &[String]) -> Self {
        Self {
            pending: command.first().is_some_and(|program| program == "codex"),
        }
    }

    fn admitted(&mut self) {
        if self.pending {
            self.pending = false;
            eprintln!("{}", super::CODEX_TRANSPORT_ADMITTED);
        }
    }
}

impl Drop for CodexAdmission {
    fn drop(&mut self) {
        if self.pending {
            eprintln!("{}", super::CODEX_TRANSPORT_REFUSED);
        }
    }
}

pub(super) fn run_with_seat(args: HostArgs, seat: Option<&dyn Seat>) -> Result<i32> {
    run_supervised(args, seat, CodexAdmission { pending: false })
}

fn run_supervised(
    mut args: HostArgs,
    seat: Option<&dyn Seat>,
    mut codex: CodexAdmission,
) -> Result<i32> {
    ensure!(
        args.codex_stdout_id
            .as_deref()
            .is_none_or(capture_reply::valid_capture_id),
        "invalid codex capture ID"
    );
    signals();
    let parent = unsafe { libc::getppid() };
    // A unique temporary marker revokes the captured shell's invocation without
    // signalling a numeric child PID which Bash might already have reaped.
    // Checking it before launch also closes the trap-before-spawn race.
    let cancel_file = args.stderr_file.as_ref().map(|path| {
        let mut name = path.as_os_str().to_owned();
        name.push(".cancel");
        std::path::PathBuf::from(name)
    });
    let shell_cancelled = || cancel_file.as_ref().is_some_and(|path| path.exists());
    let owner = owner::Owner::new(args.owner_pid.unwrap_or(parent))?;
    if parent <= 1 {
        bail!("session adapter is already orphaned");
    }
    if args.owner_pid.is_some_and(|pid| pid != parent) {
        // Captured mode has one adapter shell between us and the launcher.
        // Verify the live relationship AFTER acquiring the stable exit watch:
        // an owner which died/recycled during shell preflight cannot be adopted.
        let ancestry = Command::new("ps")
            .args(["-o", "ppid=", "-p", &parent.to_string()])
            .output()?;
        let actual_owner = std::str::from_utf8(&ancestry.stdout)
            .unwrap_or("")
            .trim()
            .parse::<i32>()
            .ok();
        if !ancestry.status.success() || actual_owner != args.owner_pid {
            bail!("session launcher died before supervision started");
        }
    }
    let cancelled = || {
        SIGNAL.load(Ordering::Relaxed) != 0
            || unsafe { libc::getppid() } != parent
            || !owner.alive()
            || shell_cancelled()
    };
    // Held (shared) from before the first inspect until this function
    // returns, i.e. past the worker exec: a teardown of the container takes
    // it exclusively and defers while any dispatch holds it, including in
    // the gaps `docker top` cannot see (#10364). `None` (lock unusable, or a
    // teardown still running after the wait): dispatch proceeds as before.
    let _dispatch_lock =
        crate::tokens_pool::session_dispatch_lock::shared_for_dispatch(&args.container);
    // One inspect answers both pre-exec questions: is the container running
    // (#10455), and does it mount this tick's working directory (#10364)? A
    // host-mode container mounts each registered repo separately, fixed at
    // creation, so a repo registered since is not inside it and `docker exec
    // --workdir` would die with `chdir to cwd … no such file or directory`.
    // A refusal names its cause for the daemon's terminal-record parser only
    // when docker said so; an abandoned probe (or one that could not be run)
    // refuses exactly as before, unnamed.
    let preflight = match probe(&["inspect", "--type", "container", &args.container], parent) {
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            eprintln!("session-exec: docker CLI could not be resolved: {error}");
            return Ok(127);
        }
        Ok(inspect) => preflight(&inspect, &args.workdir),
        Err(_) => Preflight::Unknown,
    };
    // #17083, #18045: the launch's pick and trace journals, when its container
    // cannot reach the host's files. The same inspect says which host
    // directories the container binds at their own paths.
    let relay = match preflight {
        Preflight::Ready(state) => {
            if let Some(seat) = seat {
                seat.bind_launch(&mut args, &state)?;
            }
            if let Some(warning) = forward_gateway_env(
                &mut args,
                &state,
                std::env::var_os(crate::forge_gateway::DIR_ENV).as_deref(),
            ) {
                eprintln!("session-exec: {warning}");
            }
            super::journal_relay::Relays::bind(
                &mut args,
                &state,
                seat.is_some_and(Seat::redispatches_worker),
            )
        }
        not_ready @ (Preflight::NotRunning | Preflight::Unknown) => {
            if not_ready == Preflight::NotRunning {
                refusal::announce(TerminalClassification::SessionDown);
            }
            if let Some(seat) = seat {
                bail!(
                    "{} seat {} unavailable; check accounts session status --provider {}",
                    seat.runtime(),
                    args.container,
                    seat.runtime()
                );
            }
            bail!("Session container '{}' is not running. Start it with: loom-daemon accounts session start {}", args.container, args.container.trim_start_matches("loom-codex-session-"))
        }
        Preflight::MountStale(state) => {
            refusal::announce(TerminalClassification::SessionMountStale);
            if let Some(seat) = seat {
                eprintln!(
                    "{} seat {} does not mount {}; recreate the seat with this workspace",
                    seat.runtime(),
                    args.container,
                    args.workdir
                );
                return Ok(refusal::REFUSAL_EXIT_CODE);
            }
            eprintln!("{}", mount_stale_line(&args.container, &args.workdir, &state));
            return Ok(refusal::REFUSAL_EXIT_CODE);
        }
    };
    if probe(
        &[
            "exec",
            &args.container,
            "loom-daemon",
            "session-exec",
            "protocol",
        ],
        parent,
    )?
    .answer()
        != Some(PROTOCOL)
    {
        bail!("session container '{}' requires loom-daemon session-exec protocol {PROTOCOL}; update/recreate the session image before dispatch (no unsupervised fallback)", args.container);
    }
    if cancelled() {
        let trigger = if SIGNAL.load(Ordering::Relaxed) != 0 {
            "host-signal"
        } else if unsafe { libc::getppid() } != parent {
            "host-reparented"
        } else if !owner.alive() {
            "owner-dead"
        } else {
            "shell-cancelled"
        };
        eprintln!("session-exec: refusing dispatch before start (trigger={trigger})");
        return Ok(143);
    }
    // #17083: before anything runs, the container's copies of the journals
    // are in place, so the run's first journal write finds them.
    relay.prepare(&args.container, &cancelled);
    let id = uuid::Uuid::new_v4().to_string();
    // Seat timing is only for Claude (#14371 AC7) and OpenCode (#14370 AC6).
    let timing = seat.is_some().then(seat_timing::SeatTiming::dispatch);
    let capture = args.stderr_file.as_ref().map(File::create).transpose()?;
    // Docker's client must survive the caller's process-group TERM so it can
    // deliver cancellation and collect the container cleanup acknowledgement.
    let refusal_nonce = if codex.pending {
        std::env::var(WORKER_REFUSAL_NONCE)
            .ok()
            .and_then(|s| s.parse::<uuid::Uuid>().ok())
    } else {
        None
    };
    if refusal_nonce.is_some() {
        args.env.push(format!("{WORKER_STARTUP_ACK}=1"));
    }
    let mut docker = exec_command(&args, &id);
    if args.codex_stdout_id.is_some() {
        docker.stdout(Stdio::piped());
    }
    let mut child = docker
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("start supervised Docker exec")?;
    let reply = child.stdout.take().map(capture_reply::SessionStdout::start);
    codex.admitted();
    let mut input = child.stdin.take().unwrap();
    unsafe {
        let fd = input.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    let stderr = child.stderr.take().unwrap();
    let reader_timing = timing.clone();
    let (reader_done, reader_result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = match &reader_timing {
            Some(timing) => forward_stderr(timing.watch(stderr), std::io::stderr(), capture, &id),
            None => forward_stderr(stderr, std::io::stderr(), capture, &id),
        };
        let _ = reader_done.send(result);
    });
    let mut last_beat = Instant::now() - Duration::from_secs(1);
    let mut stopping = None;
    loop {
        if let Some(status) = child.try_wait()? {
            let outcome = reader_result
                .recv_timeout(Duration::from_millis(250))
                .ok()
                .and_then(Result::ok)
                .flatten();
            if outcome.is_none() {
                relay.drain(&args.container, &cancelled, None);
                // Transport failure is NOT a cleanup acknowledgement. Allow
                // the last lease + TERM grace to expire before returning.
                std::thread::sleep(Duration::from_millis(LEASE_MS) + GRACE);
                bail!("container cleanup acknowledgement missing; lease recovery window elapsed; verify container health before redispatch");
            }
            if let (Some(WorkerExit::NeverLaunched), Some(nonce)) = (outcome, refusal_nonce) {
                eprintln!("{}", worker_refusal_report(nonce));
            }
            if let Some(timing) = &timing {
                timing.finish();
            }
            let code = status.code().unwrap_or(128 + status.signal().unwrap_or(1));
            // Finalize the worker's status and write the entire reply before
            // collection. Cancellation during read-back only abandons the
            // journal copies, and diagnostics follow the reply's closing fence.
            let delivered = match (reply, args.codex_stdout_id.as_deref()) {
                _ if stopping.is_some() || cancelled() => Ok(143),
                (Some(stdout), Some(id)) => stdout.finish(id, code, cancelled),
                _ => Ok(code),
            };
            // Step dispatch supplies its actual reaper deadline. Leave time
            // for this host and the launcher to return the acknowledged result.
            let drain_cutoff = std::env::var(crate::launch_env::STEP_DEADLINE_UTC_ENV)
                .ok()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(&value).ok())
                .map(|deadline| {
                    let remaining = deadline
                        .signed_duration_since(chrono::Utc::now())
                        .to_std()
                        .unwrap_or_default();
                    Instant::now()
                        + remaining
                            .saturating_sub(Duration::from_secs(1))
                            .min(super::journal_relay::DRAIN_DEADLINE)
                });
            relay.drain(&args.container, &cancelled, drain_cutoff);
            return delivered;
        }
        if stopping.is_none() && cancelled() {
            let trigger = if SIGNAL.load(Ordering::Relaxed) != 0 {
                "host-signal"
            } else if unsafe { libc::getppid() } != parent {
                "host-reparented"
            } else if !owner.alive() {
                "owner-dead"
            } else {
                "shell-cancelled"
            };
            eprintln!("session-exec: cancelling dispatch (trigger={trigger})");
            let _ = input.write_all(b"cancel\n");
            if let Some(stdout) = &reply {
                stdout.discard_on_cancel();
            }
            stopping = Some(Instant::now());
        }
        if stopping.is_none() && last_beat.elapsed() >= Duration::from_millis(250) {
            // One pre-formed line per beat (#9067): a single write of
            // <= PIPE_BUF bytes on an O_NONBLOCK pipe is all-or-EAGAIN, so a
            // full buffer can never emit a half-written lease line (the
            // fmt-per-piece writes in `writeln!` could split a number from
            // its newline under backpressure, and the reassembled garbage
            // parsed as a cancelled lease on the worker). A failed beat is
            // skipped and retried, not fatal: the worker's stall tolerance
            // rides out the backpressure, and real death is signalled by the
            // explicit cancel line above, EOF, or this side's own exit.
            let beat = format!("{}\n", now_ms() + LEASE_MS);
            if input.write_all(beat.as_bytes()).is_ok() {
                last_beat = Instant::now();
            }
        }
        if stopping.is_some_and(|start| start.elapsed() >= Duration::from_secs(4)) {
            child.kill()?;
            child.wait()?;
            bail!("container cleanup unconfirmed after cancellation; lease expired, inspect session health before redispatch");
        }
        std::thread::sleep(POLL);
    }
}
