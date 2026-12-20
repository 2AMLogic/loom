use super::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use super::super::docker_cli;
use crate::session_reconcile::skew::DaemonVersion;

/// Budget for the long `exec`s (`setup`, `prepare`): a clone or fetch inside
/// the session legitimately outlasts a reconcile-sized call.
pub(super) const EXEC_TIMEOUT: Duration = docker_cli::DOCKER_RUN_TIMEOUT;

/// Capture without forwarding Docker stderr: exec/auth errors may contain
/// credential material. All callers report the operation, never its payload.
///
/// Bounded by [`docker_cli::timeout_for`], so a wedged engine fails the call
/// with the typed [`docker_cli::DockerTimedOut`] instead of holding the lease
/// (and the reconciler thread) forever.
pub(super) fn command(args: &[&str]) -> Result<String> {
    command_with(args, docker_cli::timeout_for(args))
}

/// [`command`] with an explicit budget, for calls longer than their
/// subcommand's default (`exec` of `setup`/`prepare`).
pub(super) fn command_with(args: &[&str], timeout: Duration) -> Result<String> {
    command_env(args, &[], timeout)
}

/// Clamp every maintenance-specific Docker call to one monotonic deadline.
fn time_left(deadline: Instant, cap: Duration, subcommand: &str) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .map(|left| left.min(cap))
        .ok_or_else(|| {
            docker_cli::DockerTimedOut {
                subcommand: subcommand.into(),
                secs: 0,
            }
            .into()
        })
}

fn command_before(args: &[&str], deadline: Option<Instant>) -> Result<String> {
    match deadline {
        Some(deadline) => {
            command_with(args, time_left(deadline, docker_cli::timeout_for(args), args[0])?)
        }
        None => command(args),
    }
}

/// [`command_with`] with variables set on the `docker` client process only
/// (#13916): a forge token resolved for one exec, named in `args` as a bare
/// `--env NAME` so its value never appears in argv.
pub(super) fn command_env(
    args: &[&str],
    env: &[(String, String)],
    timeout: Duration,
) -> Result<String> {
    let (success, stdout) = command_status_env(args, env, timeout)?;
    if !success {
        bail!(
            "Docker {} failed; inspect the session with Docker locally",
            args.first().unwrap_or(&"operation"),
        );
    }
    Ok(stdout)
}

/// Batch volume inspect can report found volumes on stdout after an ordinary
/// nonzero exit. Only the sampler reconciles those per-volume results.
pub(super) fn inspect_volume_batch(
    volumes: &[String],
    format: &str,
    timeout: Duration,
) -> Result<(bool, String)> {
    let mut args = vec!["volume", "inspect", "--format", format];
    args.extend(volumes.iter().map(String::as_str));
    command_status_env(&args, &[], timeout)
}

fn command_status_env(
    args: &[&str],
    env: &[(String, String)],
    timeout: Duration,
) -> Result<(bool, String)> {
    // Every Docker call of this module goes through here, so a fake installed
    // on this thread (`fake`, tests only) stands in for the whole engine.
    #[cfg(test)]
    if let Some(result) = fake::dispatch(args, env, timeout) {
        return result;
    }
    // Shared lookup (#14885); a resolution failure fails the call with the
    // same "Docker unavailable" context a failed spawn produced.
    let program = crate::docker_bin::resolve_str()
        .map_err(|error| anyhow::Error::new(error).context("Docker unavailable"))?;
    let (success, stdout, _stderr) = docker_cli::run_bounded_env(&program, args, env, timeout)
        .map_err(|error| match error.downcast::<docker_cli::DockerTimedOut>() {
            Ok(timed_out) => anyhow::Error::new(timed_out),
            Err(error) => error.context("Docker unavailable"),
        })?;
    Ok((success, stdout))
}

pub(super) fn desktop() -> Result<bool> {
    Ok(cfg!(target_os = "macos")
        && command(&["info", "--format", "{{.OperatingSystem}}"])?.trim() == "Docker Desktop")
}

pub(super) fn engine() -> Result<String> {
    let id = command(&["info", "--format", "{{.ID}}"])?;
    if id.trim().is_empty() {
        bail!("Docker engine identity is unavailable");
    }
    Ok(id.trim().to_owned())
}

pub(super) fn inspect(name: &str) -> Result<Option<Value>> {
    // Listing gives an authoritative missing result; transport errors never
    // masquerade as absence (which would incorrectly reclaim a stale lease).
    let names = command(&["container", "ls", "-a", "--format", "{{.Names}}"])?;
    if !names.lines().any(|line| line == name) {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&command(&["inspect", name])?)?;
    Ok(Some(value[0].clone()))
}

pub(super) fn inspect_id(id: &str) -> Result<Option<Value>> {
    inspect_id_before(id, None)
}

fn is_full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn inspect_id_before(id: &str, deadline: Option<Instant>) -> Result<Option<Value>> {
    if !is_full_id(id) {
        bail!("lease has an invalid container identity; preserve it for operator recovery");
    }
    let ids = command_before(&["container", "ls", "-aq", "--no-trunc"], deadline)?;
    if !ids.lines().any(|candidate| candidate == id) {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&command_before(&["inspect", id], deadline)?)?;
    Ok(Some(value[0].clone()))
}

pub(super) fn validate(config: &Config, state: &Value) -> Result<()> {
    validate_replacing(config, state, None)
}

pub(super) fn validate_replacing(
    config: &Config,
    state: &Value,
    retained: Option<&str>,
) -> Result<()> {
    validate_settings(config, state)?;
    validate_volume(config)?;
    validate_ownership(config, retained)
}

fn validate_ownership(config: &Config, retained: Option<&str>) -> Result<()> {
    let mut sources = vec![
        config.volume.clone(),
        config.profile.to_string_lossy().into_owned(),
    ];
    if config.docker_desktop && cfg!(target_os = "macos") {
        sources.push(format!("/host_mnt{}", config.profile.display()));
    }
    for source in sources {
        let peers = command(&[
            "ps",
            "-a",
            "--filter",
            &format!("volume={source}"),
            "--format",
            "{{.Names}}",
        ])?;
        for peer in peers.lines().filter(|peer| *peer != config.container) {
            // Only the roll that holds this account's lease may share attachments
            // with the exact container it stopped. No other peer is permissible.
            if let Some(id) = retained {
                if inspect(peer)?.is_some_and(|s| s["Id"] == id && s["State"]["Running"] == false) {
                    continue;
                }
            }
            bail!("private workspace or account profile is attached to another container; refuse shared ownership");
        }
    }

    Ok(())
}

pub(super) fn validate_settings(config: &Config, state: &Value) -> Result<()> {
    let hc = &state["HostConfig"];
    let labels = &state["Config"]["Labels"];
    if labels["loom.workspace-mode"] != MODE
        || labels["loom.account"] != config.account
        || labels["loom.repository"] != config.repository
        || labels["loom.workspace"] != REPO
    {
        bail!("session workspace/account/repository identity differs; stop the idle old session before migrating (never reuse or reset it)");
    }
    if hc["Privileged"] != false
        || hc["ReadonlyRootfs"] != true
        || hc["PidMode"] == "host"
        || hc["IpcMode"] == "host"
        || hc["NetworkMode"] == "host"
        || hc["CapAdd"].as_array().is_some_and(|a| !a.is_empty())
        || hc["Devices"].as_array().is_some_and(|a| !a.is_empty())
        || hc["DeviceRequests"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        || !hc["CapDrop"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "ALL"))
        || !hc["SecurityOpt"].as_array().is_some_and(|a| {
            a.iter()
                .any(|v| v == "no-new-privileges" || v == "no-new-privileges:true")
        })
        || state["Config"]["User"] != "1000:1000"
        || state["Config"]["Entrypoint"] != json!(["/usr/bin/tini"])
        || state["Config"]["Cmd"] != json!(["--", "/bin/sleep", "infinity"])
    {
        bail!("private session containment settings differ; refuse reuse and recreate the idle container");
    }
    let mounts = state["Mounts"]
        .as_array()
        .context("missing actual mount inventory")?;
    // Workspace volume + profile bind + one read-only bind per profile control
    // file (+ the optional forge configuration). Because every destination is
    // required to be distinct AND to match one of those exact roles, an exact
    // count is also a proof that none of them is MISSING — which is what makes
    // this the host-side half of the control-file protection (issue #8839).
    let expected = 2
        + bundle::PROFILE_CONTROLS.len()
        + usize::from(config.gh_config.is_some())
        + usize::from(config.gh_gateway.is_some())
        + config.extra_mounts.len()
        // One read-only bind per origin object mirror the container was
        // created with (#14680): each is verified below against its exact
        // host source and in-container destination, so an extra, writable,
        // or wrong-repository mirror bind cannot pass.
        + authorized_mirror_binds(config)?.len();
    if mounts.len() != expected {
        bail!("private session has unexpected mounts; no host workspace, peer volume or runtime socket may be mounted, and every account profile control file must be bound read-only");
    }
    let mut seen = std::collections::HashSet::new();
    for mount in mounts {
        let destination = mount["Destination"]
            .as_str()
            .context("invalid mount destination")?;
        if !seen.insert(destination) {
            bail!("duplicate private session mount");
        }
        let valid = match destination {
            ROOT => {
                mount["Type"] == "volume" && mount["Name"] == config.volume && mount["RW"] == true
            }
            PROFILE => {
                mount["Type"] == "bind"
                    && bind_source_matches(config, mount, &config.profile)
                    && mount["RW"] == true
            }
            GH_CONFIG => config.gh_config.as_ref().is_some_and(|path| {
                mount["Type"] == "bind"
                    && bind_source_matches(config, mount, path)
                    && mount["RW"] == false
            }),
            GH_GATEWAY => config.gh_gateway.as_ref().is_some_and(|path| {
                mount["Type"] == "bind"
                    && bind_source_matches(config, mount, path)
                    && mount["RW"] == false
            }),
            // The hook registration, Codex's trust state and Loom's readiness
            // receipt, each bound READ-ONLY over its own canonical path. The
            // mount point is what makes them unremovable and unrenameable from
            // inside the session while `auth.json` beside them stays writable.
            other => {
                bundle::PROFILE_CONTROLS.iter().any(|name| {
                    other == bundle::control_destination(name)
                        && mount["Type"] == "bind"
                        && bind_source_matches(config, mount, &config.profile.join(name))
                        && mount["RW"] == false
                })
                // The recorded `accounts.session.extraMounts` (#14451): data
                // only, so each must be a read-only bind of exactly its
                // recorded host path. One that is not recorded, or recorded
                // and missing, breaks the exact count above.
                || config.extra_mounts.iter().any(|extra| {
                    Path::new(other) == extra.container
                        && mount["Type"] == "bind"
                        && bind_source_matches(config, mount, &extra.host)
                        && mount["RW"] == false
                })
                // A read-only origin object mirror bind (#14680): only this
                // repository's own mirror, only at its own `MIRRORS/<slug>`
                // destination, only from the host mirror root — anything else
                // under `/mirrors` fails here and breaks the count above.
                || mirror_bind_valid(config, mount, other)
            }
        };
        if !valid {
            bail!("private session mount does not match its account-owned configuration");
        }
    }

    Ok(())
}

/// The recorded mirror binds, after proving each names a repository of THIS
/// account: a bind for another repository's objects is exactly the
/// unauthorized read the mirror rule exists to prevent.
fn authorized_mirror_binds(config: &Config) -> Result<&[String]> {
    let slugs: Vec<String> = std::iter::once(&config.repository)
        .chain(config.repositories.iter().map(|r| &r.repository))
        .filter_map(|url| identify(url).ok().map(|id| id.slug))
        .collect();
    for bound in &config.mirror_binds {
        if !slugs.contains(bound) {
            bail!("origin object mirror bind {bound} is not a repository of this account");
        }
    }
    Ok(&config.mirror_binds)
}

/// Whether `mount` is exactly the read-only bind of `bound`'s mirror: a bind
/// from the host mirror root, at `MIRRORS/<slug>/objects`, read-only.
fn mirror_bind_valid(config: &Config, mount: &Value, destination: &str) -> bool {
    let Some(slug) = destination
        .strip_prefix(MIRRORS)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.strip_suffix("/objects"))
    else {
        return false;
    };
    if !config.mirror_binds.iter().any(|bound| bound == slug) {
        return false;
    }
    let Ok(root) = mirror::mirror_root() else {
        return false;
    };
    mount["Type"] == "bind"
        && bind_source_matches(config, mount, &mirror::objects_dir(&root, slug))
        && mount["RW"] == false
}

/// The read-only control-file binds a private session is created with. One
/// source of truth with `validate_settings` above, so a session can never be
/// created in a shape its own validation would accept while unprotected.
fn control_mounts(config: &Config) -> Vec<String> {
    bundle::PROFILE_CONTROLS
        .iter()
        .map(|name| {
            format!(
                "type=bind,src={},dst={},readonly",
                config.profile.join(name).display(),
                bundle::control_destination(name)
            )
        })
        .collect()
}

/// Whether a live session is provably idle, alone. Every other caller wants
/// the refusal's own clause too, so it goes through [`idle_refusal`].
pub(super) fn idle(state: Option<&Value>) -> Result<bool> {
    Ok(idle_refusal(state)?.is_none())
}

/// Why a live session is NOT provably idle, or `None` when it is. The clause
/// is one line of safe fields only — for a blocking container exec, its id
/// and its classified state, with an explicit unknown when inspection could
/// not answer — and it rides the stale-lease refusal on both the admission
/// path and `roles draw --explain` verbatim (#14943).
pub(super) fn idle_refusal(state: Option<&Value>) -> Result<Option<String>> {
    idle_refusal_before(state, None)
}

fn idle_refusal_before(state: Option<&Value>, deadline: Option<Instant>) -> Result<Option<String>> {
    let Some(state) = state else { return Ok(None) };
    if state["State"]["Running"] == false {
        return Ok(None);
    }
    if state["State"]["Paused"] == true {
        return Ok(Some("session container is paused".into()));
    }
    if state["State"]["Running"] != true {
        return Ok(Some("session container running state is unverified".into()));
    }
    // A name can move after inspect. Prove the process list of the exact
    // container whose state and exec records were inspected.
    let Some(container_id) = state["Id"].as_str().filter(|id| is_full_id(id)) else {
        return Ok(Some("session container identity is unverified".into()));
    };
    // Docker never garbage-collects an exec record that was created but never
    // started, so a non-empty `ExecIDs` is NOT by itself a busy proof: each
    // record is inspected, and only a live, pending or unresolvable one
    // holds the seat (#14943). All leased exec creators (the snapshot
    // monitor, transport) hold the same account flock this proof runs under,
    // so an ignorable record has no live creator left; an unleased hand exec
    // that starts after this check is the same race `docker top` already has
    // against it, and its process still fails the baseline check below.
    if let Some(ids) = state["ExecIDs"].as_array() {
        for id in ids.iter().filter_map(Value::as_str) {
            if let Some(refusal) = exec_record(id, container_id, deadline).refusal(id) {
                return Ok(Some(refusal));
            }
        }
    }
    let output = command_before(&["top", container_id, "-o", "pid,args"], deadline)?;
    let processes: Vec<_> = output
        .lines()
        .skip(1)
        .map(str::trim)
        .map(|line| {
            line.split_once(char::is_whitespace)
                .map_or("", |(_, command)| command.trim())
        })
        .collect();
    // Private sessions deliberately have no tmux/baseline interactive shell.
    // Every extra process, including a detached child, is busy/ambiguous.
    Ok((processes.len() != 2
        || !processes.contains(&"/usr/bin/tini -- /bin/sleep infinity")
        || !processes.contains(&"/bin/sleep infinity"))
    .then(|| "session process list is not the idle baseline".to_owned()))
}

/// The Docker Engine API version the exec probe pins: old enough for every
/// engine this daemon runs against, and `/exec/{id}/json` has reported
/// `Running`, `ExitCode`, `Pid` and `ContainerID` since long before it.
const EXEC_API_VERSION: &str = "1.43";
/// Wall budget for one exec-inspect request: a read-only call against a
/// local daemon, bounded so a wedged engine cannot hold the account lease.
const EXEC_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// An exec-inspect body is a few hundred bytes; anything larger is not a
/// body this probe can trust.
const EXEC_PROBE_BODY_LIMIT: usize = 64 * 1024;

/// What one Docker exec record proves about session busyness.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExecRecord {
    /// `Running: true` — a live exec worker.
    Running,
    /// Started and finished (`ExitCode` set). Docker prunes finished records
    /// from `ExecIDs` on its own; this covers the prune race.
    Exited,
    /// Created but never started (`ExitCode` null, `Pid` 0) — the record a
    /// snapshot exec leaves behind when its creating client died between
    /// create and start and the start never came (#14943).
    NeverStarted,
    /// Not running and not exited, with a pid attached: neither idle-proof
    /// nor dead, so it holds the seat.
    Pending,
    /// Inspect answered for a different container than the one being proven.
    Foreign,
    /// Inspect could not answer or did not classify: an explicit unknown,
    /// carrying the sanitized category for the refusal text.
    Unknown(&'static str),
}

impl ExecRecord {
    /// The blocking record's clause for [`idle_refusal`], or `None` when the
    /// record is ignorable. Safe fields only: the exec id and its classified
    /// state — never the exec's command, arguments or environment (#14943).
    fn refusal(&self, id: &str) -> Option<String> {
        match self {
            Self::Running => Some(format!("container exec {id} is running")),
            Self::Pending => {
                Some(format!("container exec {id} has not started and has not exited"))
            }
            Self::Foreign => Some(format!("container exec {id} belongs to another container")),
            Self::Unknown(why) => Some(format!("container exec {id} state unknown ({why})")),
            Self::Exited | Self::NeverStarted => None,
        }
    }
}

/// Classify one exec record of `container_id` from the engine that reports
/// it. Anything the probe cannot resolve classifies as unknown and keeps the
/// session busy — a stranded seat is recoverable by hand, a guessed-at idle
/// proof is not.
fn exec_record(id: &str, container_id: &str, deadline: Option<Instant>) -> ExecRecord {
    if !is_full_id(id) {
        return ExecRecord::Unknown("exec id is malformed");
    }
    match exec_inspect_body(id, deadline) {
        Ok(body) if body.len() <= EXEC_PROBE_BODY_LIMIT => classify_exec(&body, container_id),
        Ok(_) => ExecRecord::Unknown("exec inspect response was oversized"),
        Err(error) => {
            if error.downcast_ref::<NoExecProbeTransport>().is_some() {
                ExecRecord::Unknown("engine endpoint has no exec probe transport")
            } else {
                ExecRecord::Unknown("exec inspect failed")
            }
        }
    }
}

/// Marker: the configured engine endpoint uses a scheme this probe cannot
/// open (ssh, TLS) — distinct from a transport that tried and failed.
#[derive(Debug)]
struct NoExecProbeTransport;

impl std::fmt::Display for NoExecProbeTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("engine endpoint has no exec probe transport")
    }
}

impl std::error::Error for NoExecProbeTransport {}

/// The exec record's JSON body straight from the Engine API. Tests intercept
/// the pseudo-argv `exec-inspect <id>` at the shared fake seam, so no test
/// touches a real engine (#12772).
fn exec_inspect_body(id: &str, deadline: Option<Instant>) -> Result<String> {
    let timeout = match deadline {
        Some(deadline) => time_left(deadline, EXEC_PROBE_TIMEOUT, "exec-inspect")?,
        None => EXEC_PROBE_TIMEOUT,
    };
    #[cfg(test)]
    if let Some(result) = fake::dispatch(&["exec-inspect", id], &[], timeout) {
        return result.map(|(_, body)| body);
    }
    let probe = |id: &str| {
        let endpoint = engine_endpoint().ok_or_else(|| anyhow::anyhow!(NoExecProbeTransport))?;
        engine_api_get(&endpoint, &format!("/v{EXEC_API_VERSION}/exec/{id}/json"))
            .map_err(|error| error.context("engine exec inspect failed"))
    };
    if deadline.is_none() {
        return probe(id);
    }
    // The Unix and TCP sockets both have their own read and write timeouts
    // in engine_api_get. Endpoint resolution and those I/O budgets can still
    // outlast an admission's deadline. Bound the caller's wait and retain
    // the permit until the read-only worker exits, so probes cannot pile up.
    static PROBES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
    let permit = PROBES.try_acquire().context("exec inspect workers busy")?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let id = id.to_owned();
    std::thread::Builder::new()
        .name("seat-exec-inspect".into())
        .spawn(move || {
            let _permit = permit;
            let _ = tx.send(probe(&id));
        })?;
    rx.recv_timeout(timeout)
        .context("exec inspect deadline elapsed")?
}

/// Classify an `/exec/{id}/json` body against the container being proven.
fn classify_exec(body: &str, container_id: &str) -> ExecRecord {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return ExecRecord::Unknown("exec state unrecognized");
    };
    let classified = match (value["Running"].as_bool(), value["ExitCode"].as_i64()) {
        (Some(true), _) => ExecRecord::Running,
        (_, Some(_)) => ExecRecord::Exited,
        (Some(false), _) if value["Pid"] == json!(0) => ExecRecord::NeverStarted,
        (Some(false), _) => ExecRecord::Pending,
        _ => return ExecRecord::Unknown("exec state unrecognized"),
    };
    match value["ContainerID"].as_str() {
        Some(recorded) if recorded == container_id => classified,
        // A record answered for another container is not this proof's to
        // use; one that names no container at all did not classify.
        Some(_) => ExecRecord::Foreign,
        None => ExecRecord::Unknown("exec state unrecognized"),
    }
}

/// The engine endpoint the `docker` CLI itself would use, with the CLI's own
/// precedence — `DOCKER_HOST` first, then the current context's endpoint,
/// then the platform default — so the probe speaks to the same engine that
/// supplied the container inventory. Schemes without an openable transport
/// here (ssh, TLS) answer `None`: the exec stays unverified and the seat is
/// preserved, never guessed at.
fn engine_endpoint() -> Option<EngineEndpoint> {
    if let Some(host) = std::env::var_os("DOCKER_HOST") {
        if !host.is_empty() {
            return parse_docker_host(&host.to_string_lossy());
        }
    }
    if let Ok(current) = command(&[
        "context",
        "inspect",
        "--format",
        "{{.Endpoints.docker.Host}}",
    ]) {
        let host = current.trim();
        if !host.is_empty() {
            return parse_docker_host(host);
        }
    }
    default_endpoint()
}

/// Where a raw engine probe can be opened.
#[derive(Debug, PartialEq, Eq)]
enum EngineEndpoint {
    Unix(PathBuf),
    Tcp(String),
}

/// Parse a `DOCKER_HOST`-shaped endpoint URI into an openable transport.
fn parse_docker_host(host: &str) -> Option<EngineEndpoint> {
    let (scheme, rest) = host.split_once("://")?;
    match scheme {
        "unix" => Some(EngineEndpoint::Unix(if rest.is_empty() {
            PathBuf::from(default_socket())
        } else {
            PathBuf::from(rest)
        })),
        "tcp" | "http"
            if std::env::var_os("DOCKER_TLS_VERIFY").is_none_or(|value| value.is_empty()) =>
        {
            (!rest.is_empty()).then(|| EngineEndpoint::Tcp(rest.to_owned()))
        }
        _ => None,
    }
}

/// A default-socket candidate: HOME-relative (resolved under `$HOME` when
/// it is set, skipped when it is not) or absolute (used verbatim).
#[derive(Debug, PartialEq, Eq)]
enum SocketCandidate {
    HomeRelative(&'static str),
    Absolute(&'static str),
}

/// The platform's default engine socket candidates, in probe order.
fn default_socket_candidates() -> &'static [SocketCandidate] {
    if cfg!(target_os = "macos") {
        &[
            // Docker Desktop's socket lives under the user's home.
            SocketCandidate::HomeRelative(".docker/run/docker.sock"),
            // Docker Desktop also keeps a symlink at the Unix path on macOS.
            SocketCandidate::Absolute("/var/run/docker.sock"),
        ]
    } else {
        &[SocketCandidate::Absolute("/var/run/docker.sock")]
    }
}

/// Map candidates plus a `$HOME` value to the paths probed, in order.
fn resolve_socket_candidates(candidates: &[SocketCandidate], home: Option<&Path>) -> Vec<PathBuf> {
    candidates
        .iter()
        .filter_map(|candidate| match candidate {
            SocketCandidate::HomeRelative(suffix) => home.map(|home| home.join(suffix)),
            SocketCandidate::Absolute(path) => Some(PathBuf::from(path)),
        })
        .collect()
}

/// The platform's default engine socket, in probe order.
fn default_endpoint() -> Option<EngineEndpoint> {
    let home = std::env::var_os("HOME");
    resolve_socket_candidates(default_socket_candidates(), home.as_deref().map(Path::new))
        .into_iter()
        .find(|path| std::fs::symlink_metadata(path).is_ok())
        .map(EngineEndpoint::Unix)
}

/// The first default socket path for this platform, without an existence
/// check (`unix://` with no path resolves to it).
fn default_socket() -> &'static str {
    // Docker Desktop keeps a symlink at the Unix path on macOS too.
    "/var/run/docker.sock"
}

/// One bounded read-only GET against the Docker Engine API, spoken directly
/// over the endpoint the `docker` CLI resolves. HTTP/1.1 with
/// `Connection: close` is the whole contract the daemon's JSON replies need.
fn engine_api_get(endpoint: &EngineEndpoint, path: &str) -> Result<String> {
    match endpoint {
        EngineEndpoint::Unix(socket) => {
            let mut stream = UnixStream::connect(socket)
                .with_context(|| format!("engine socket {} unreachable", socket.display()))?;
            stream.set_read_timeout(Some(EXEC_PROBE_TIMEOUT))?;
            stream.set_write_timeout(Some(EXEC_PROBE_TIMEOUT))?;
            engine_request(&mut stream, path)
        }
        EngineEndpoint::Tcp(host) => {
            let address = host
                .to_socket_addrs()
                .with_context(|| format!("engine endpoint {host} did not resolve"))?
                .next()
                .context("engine endpoint resolved to no address")?;
            let mut stream = TcpStream::connect_timeout(&address, EXEC_PROBE_TIMEOUT)
                .with_context(|| format!("engine endpoint {host} unreachable"))?;
            stream.set_read_timeout(Some(EXEC_PROBE_TIMEOUT))?;
            stream.set_write_timeout(Some(EXEC_PROBE_TIMEOUT))?;
            engine_request(&mut stream, path)
        }
    }
}

/// Write one GET and read the reply to the connection close, within the
/// probe's budgets.
fn engine_request(stream: &mut (impl Read + Write), path: &str) -> Result<String> {
    stream.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n").as_bytes(),
    )?;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if bytes.len() + read > EXEC_PROBE_BODY_LIMIT * 2 {
            bail!("engine response exceeds the probe's body budget");
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    parse_http_body(&bytes)
}

/// The body of an engine HTTP reply: 200 only, framed by `Content-Length`,
/// chunked encoding, or the connection close itself.
fn parse_http_body(response: &[u8]) -> Result<String> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .context("engine response has no header terminator")?;
    let head = std::str::from_utf8(&response[..header_end])
        .context("engine response header is not UTF-8")?;
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    if !status.starts_with("HTTP/1.0 200")
        && !status.starts_with("HTTP/1.1 200")
        && !status.starts_with("HTTP/2 200")
    {
        bail!("engine responded with {status}");
    }
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                chunked = true;
            }
            "content-length" => length = value.trim().parse::<usize>().ok(),
            _ => {}
        }
    }
    let body = &response[header_end + 4..];
    if chunked {
        return Ok(dechunk(body));
    }
    let body = match length {
        Some(length) => body
            .get(..length)
            .context("engine body shorter than declared")?,
        None => body,
    };
    Ok(String::from_utf8_lossy(body).into_owned())
}

/// Decode a chunked engine reply body.
fn dechunk(body: &[u8]) -> String {
    let mut decoded = Vec::new();
    let mut cursor = 0;
    while let Some(line_end) = body[cursor.min(body.len())..]
        .iter()
        .position(|b| *b == b'\n')
        .map(|at| cursor + at)
    {
        let size_line = &body[cursor..line_end];
        let size_text = String::from_utf8_lossy(size_line);
        let size_text = size_text.trim().split(';').next().unwrap_or_default();
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        cursor = line_end + 1;
        if size == 0 {
            break;
        }
        let Some(chunk) = body.get(cursor..cursor + size) else {
            break;
        };
        decoded.extend_from_slice(chunk);
        cursor += size + 2;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub(super) fn volume_exists(volume: &str) -> Result<bool> {
    let volumes = command(&["volume", "ls", "--format", "{{.Name}}"])?;
    Ok(volumes.lines().any(|name| name == volume))
}

/// The recorded image must already be local: recovery never pulls or swaps one.
pub(super) fn image_present(image: &str) -> Result<()> {
    image_present_with(image, docker_cli::DOCKER_CALL_TIMEOUT)
}

pub(super) fn image_present_with(image: &str, timeout: Duration) -> Result<()> {
    command_with(&["image", "inspect", "--format", "{{.Id}}", image], timeout)
        .map(drop)
        .with_context(|| format!("recorded session image {image} is not available locally"))
}

/// Make sure `image` is on hand before a seat is torn down to be recreated
/// from it (#14112): present locally, else pulled within the `pull` budget.
/// Unlike [`image_present`], which only ever checks (recovery never pulls),
/// this obtains the image a daemon roll has just published.
///
/// # Errors
/// Docker cannot be asked, or the pull fails.
pub(super) fn ensure_image(image: &str) -> Result<()> {
    match image_present(image) {
        Ok(()) => Ok(()),
        Err(error) if error.downcast_ref::<docker_cli::DockerTimedOut>().is_some() => Err(error),
        Err(error) => {
            log::debug!("session image {image} is not on hand ({error:#}); pulling it");
            command(&["pull", image])
                .with_context(|| format!("pulling session image {image} failed"))?;
            image_present(image)
        }
    }
}

pub(super) fn create(config: &Config, image: &str) -> Result<()> {
    create_replacing(config, image, None)
}

pub(crate) const REPLACES_LABEL: &str = "loom.roll-replaces";

pub(super) fn create_replacing(config: &Config, image: &str, retained: Option<&str>) -> Result<()> {
    let volumes = command(&["volume", "ls", "--format", "{{.Name}}"])?;
    if retained.is_some() || volumes.lines().any(|name| name == config.volume) {
        validate_volume(config)?;
    } else {
        command(&[
            "volume",
            "create",
            "--label",
            &format!("loom.account={}", config.account),
            "--label",
            &format!("loom.repository={}", config.repository),
            "--label",
            &format!("loom.profile={}", config.profile.display()),
            &config.volume,
        ])?;
        // Initialize only a freshly created empty volume. Never recursively
        // chown or erase a reused volume that may contain unfinished work.
        command(&[
            "run",
            "--rm",
            "--network",
            "none",
            "--user",
            "0",
            "--cap-drop",
            "ALL",
            "--cap-add",
            "CHOWN",
            "--security-opt",
            "no-new-privileges",
            "--mount",
            &format!("type=volume,src={},dst={ROOT}", config.volume),
            "--entrypoint",
            "/bin/chown",
            image,
            "1000:1000",
            ROOT,
        ])?;
    }
    validate_ownership(config, retained)?;
    // `--restart unless-stopped` (#14912): on a session-only host no daemon
    // runs the reconcile pass, so Docker's own policy is what returns the
    // seat after an engine restart or host reboot — the same policy the
    // host-mounted seat has carried since #10452. It never fights an
    // operator's stop: `stop` removes the container, and the `--rm` helper
    // runs above and below stay ephemeral with no policy.
    let mut args = vec![
        "run".to_owned(),
        "-d".into(),
        "--name".into(),
        config.container.clone(),
        "--restart".into(),
        "unless-stopped".into(),
        "--user".into(),
        "1000:1000".into(),
        "--read-only".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
    ];
    // The same cap every other session container carries (#16274): the
    // worker-containment rule, with `--memory-swap` equal so the cap is the
    // real ceiling. A private-clone seat lives for days, so an unbounded one
    // can take the host with it. The profile dir holds no repo config, so the
    // host-tier override (`LOOM_SWEEP_CONTAINER_MEMORY`, private defaults) and
    // the computed host share are what size it.
    if let Some(memory) = super::super::session_lifecycle::session_memory_limit(&config.profile) {
        args.extend([
            "--memory".into(),
            memory.clone(),
            "--memory-swap".into(),
            memory,
        ]);
    }
    args.extend([
        "--tmpfs".into(),
        "/tmp:rw,nosuid,nodev,size=512m".into(),
        "--mount".into(),
        format!("type=volume,src={},dst={ROOT}", config.volume),
        "--mount".into(),
        format!("type=bind,src={},dst={PROFILE}", config.profile.display()),
        "--label".into(),
        format!("loom.workspace-mode={MODE}"),
        "--label".into(),
        format!("loom.workspace={REPO}"),
        "--label".into(),
        format!("loom.account={}", config.account),
        "--label".into(),
        format!("loom.repository={}", config.repository),
    ]);
    // Read-only binds over the profile's own control files. They must already
    // exist on the host: `provision_controls` below is what guarantees that,
    // and it runs before this in a container that does NOT carry these binds
    // (writing them from inside a session is exactly what they prevent).
    for mount in control_mounts(config) {
        args.extend(["--mount".to_owned(), mount]);
    }
    for value in [
        format!("CODEX_HOME={PROFILE}"),
        "XDG_CACHE_HOME=/workspace/cache/xdg".into(),
        "CARGO_HOME=/workspace/cache/cargo".into(),
        "CARGO_TARGET_DIR=/workspace/cache/target".into(),
        "npm_config_cache=/workspace/cache/npm".into(),
        // `.loom/lease-renew/.lock` has been observed untracked in seat clones
        // (#14160); the writer is not traced (#14226). It is not this
        // container's `$HOME`, which is `/home/loom` here. Point the store at
        // the cache volume so Loom's own lock stays out of the work tree.
        "LOOM_LEASE_RENEW_STATE_DIR=/workspace/cache/lease-renew".into(),
        // The seat's 512 MB `/tmp` tmpfs filled with caches and large Python
        // environments that live across multi-day container lifetimes (#14929):
        // uv's cache alone was 395 MB after two days, and an EDA Python repo's
        // `UV_PROJECT_ENVIRONMENT` (`/tmp/loom-uv-venv`) reaches ~332 MiB (65%
        // of `/tmp`, forcing cross-filesystem copies instead of hardlinks and
        // leaving <180 MiB before PreToolUse `mktemp` fails with ENOSPC /
        // `masker-failed`). Pin every long-lived cache, the shared per-seat uv
        // venv (`/workspace/cache/uv-venv`, outside `/workspace/repo` and on
        // the same volume as `/workspace/cache/uv`), and Loom state dirs to the
        // persistent cache volume.
        "UV_CACHE_DIR=/workspace/cache/uv".into(),
        UV_PROJECT_ENV.into(),
        "GH_CACHE_DIR=/workspace/cache/gh".into(),
        "LOOM_LISTING_CACHE_DIR=/workspace/cache/forge-listing".into(),
        "LOOM_FORGE_CALL_STATS_DIR=/workspace/cache/forge-call-stats".into(),
        "LOOM_WRITE_SCOPE_CACHE_DIR=/workspace/cache/write-scope".into(),
        format!("LOOM_PRIVATE_REPOSITORY={}", config.repository),
    ] {
        args.extend(["--env".into(), value]);
    }
    if let Some(path) = &config.gh_config {
        args.extend([
            "--mount".into(),
            format!("type=bind,src={},dst={GH_CONFIG},readonly", path.display()),
            "--env".into(),
            format!("GH_CONFIG_DIR={GH_CONFIG}"),
        ]);
    }
    if let Some(path) = &config.gh_gateway {
        args.extend([
            "--mount".into(),
            format!("type=bind,src={},dst={GH_GATEWAY},readonly", path.display()),
            "--env".into(),
            format!("{}={GH_GATEWAY}", crate::forge_gateway::DIR_ENV),
        ]);
    }
    if let Some(id) = retained {
        args.extend(["--label".into(), format!("{REPLACES_LABEL}={id}")]);
    }
    // The configured extra mounts, always read-only (#14451). Their JSON is
    // labelled only when there are any, so an unconfigured create is
    // byte-identical to what it has always been.
    for extra in &config.extra_mounts {
        args.extend([
            "--mount".into(),
            format!(
                "type=bind,src={},dst={},readonly",
                extra.host.display(),
                extra.container.display()
            ),
        ]);
    }
    if !config.extra_mounts.is_empty() {
        args.extend([
            "--label".into(),
            format!(
                "{}={}",
                super::super::session_lifecycle::EXTRA_MOUNTS_LABEL,
                super::super::session_image::extra_mounts_label_json(&config.extra_mounts)
            ),
        ]);
    }
    // One read-only bind per origin object mirror the container is created
    // with (#14680). The host objects directory must already be populated:
    // Docker would silently create a missing bind source as an empty
    // root-owned directory, and a clone borrowing through an empty store
    // would lose every published object it shed to it.
    if !config.mirror_binds.is_empty() {
        let root = mirror::mirror_root()?;
        for slug in authorized_mirror_binds(config)? {
            let objects = mirror::objects_dir(&root, slug);
            if !objects.is_dir() {
                bail!(
                    "origin object mirror {slug} has no objects directory at {}; refusing to \
                     bind an empty one",
                    objects.display()
                );
            }
            args.extend([
                "--mount".into(),
                format!(
                    "type=bind,src={},dst={},readonly",
                    objects.display(),
                    mirror::in_container_objects(slug)
                ),
            ]);
        }
    }
    args.extend([
        "--entrypoint".into(),
        "/usr/bin/tini".into(),
        image.into(),
        "--".into(),
        "/bin/sleep".into(),
        "infinity".into(),
    ]);
    command(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    Ok(())
}

/// The sealed-bundle probe of [`super::super::session_image::verify_override_bundle`]
/// routed through [`command_with`], so it shares this module's engine seam (and its
/// test fake) rather than spawning its own `docker`.
struct ImageProbe(Duration);

impl super::super::session_image::BundleProbe for ImageProbe {
    fn run_image_script(&self, image: &str, script: &str) -> Result<String> {
        command_with(
            &[
                "run",
                "--rm",
                "--network",
                "none",
                "--read-only",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--entrypoint",
                "/bin/sh",
                image,
                "-c",
                script,
            ],
            self.0,
        )
    }
}

/// Prove the configured override `image` carries the sealed control bundle
/// this daemon enforces, before any container is created from it (#14451).
pub(super) fn verify_image(image: &str) -> Result<()> {
    verify_image_with(image, docker_cli::DOCKER_RUN_TIMEOUT)
}

pub(super) fn verify_image_with(image: &str, timeout: Duration) -> Result<()> {
    super::super::session_image::verify_override_bundle(image, &ImageProbe(timeout))
        .context("refusing to create a private session from the configured override image")
}

pub(super) fn setup(config: &Config) -> Result<()> {
    let output = command_with(
        &[
            "exec",
            &config.container,
            "loom-daemon",
            "private-workspace",
            "setup",
        ],
        EXEC_TIMEOUT,
    )?;
    report(&output)
}

/// Materialize the account profile's control files — the managed hook
/// registration, Codex's own trust-state file and Loom's readiness receipt —
/// with the image-owned, sealed provisioner, **before** the session container
/// exists.
///
/// This cannot happen inside the session: the session binds those three files
/// read-only, which is the entire protection, so a write there is `EROFS` by
/// design. It therefore runs in a throwaway container from the same image,
/// carrying the account profile and nothing else — no workspace volume, no
/// forge configuration, no network — so the only thing it can touch is the
/// profile Loom already owns. `auth.json` is never read, written or copied by
/// any of it.
pub(super) fn provision_controls(config: &Config, image: &str) -> Result<()> {
    let output = command(&[
        "run",
        "--rm",
        "--network",
        "none",
        "--user",
        "1000:1000",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=64m",
        "--mount",
        &format!("type=bind,src={},dst={PROFILE}", config.profile.display()),
        "--env",
        &format!("CODEX_HOME={PROFILE}"),
        "--entrypoint",
        "loom-daemon",
        image,
        "private-workspace",
        "provision-controls",
    ]).context("private control provisioning endpoint unavailable; use a session image that ships the versioned control bundle")?;
    report(&output)
}

fn report(output: &str) -> Result<()> {
    let report: worker_setup::SetupReport = serde_json::from_str(output)
        .context("private setup endpoint unavailable; update the session image")?;
    if report.protocol != PROTOCOL {
        bail!("private setup protocol mismatch; update the session image");
    }
    match report.status {
        worker_setup::SetupStatus::Ready => Ok(()),
        worker_setup::SetupStatus::ProfileInaccessible => bail!("private account profile is not readable and writable by session UID 1000; check external profile ownership and permissions (profile was preserved)"),
        worker_setup::SetupStatus::ControlMissing => bail!("private session image ships no {} control bundle, so the account profile's hook registration cannot be established from a sealed provisioner; guard code and effective policy would live in worker-writable paths", bundle::CONTROL_PROTOCOL),
        worker_setup::SetupStatus::Failed => bail!("private helper/configuration setup failed; inspect the owned account locally (configuration was preserved)"),
    }
}

/// Take the worker's own observation of the control boundary. Addressed by the
/// container's immutable ID, never by its mutable Docker name: the boundary is
/// bound to one container identity, and a rename between the identity check and
/// this probe must not let a different worker answer for it.
fn observe_control(id: &str) -> Result<bundle::Report> {
    let output = command(&["exec", id, "loom-daemon", "private-workspace", "control"])
        .context("private control endpoint unavailable; use a session image that ships the versioned control bundle")?;
    serde_json::from_str(&output)
        .context("private control endpoint is not the supported protocol; update the session image")
}

/// Whether the RUNNING container's own `loom-daemon` supports the
/// sealed-registration launch path (#15397). A private session container is
/// not recreated when the host daemon rolls (#14112), so its image may
/// predate sealed support; this asks the binary that would have to run it,
/// addressed by immutable ID like every other worker probe. Fails closed:
/// an exec that cannot run — including the unknown-subcommand refusal of an
/// older image — unparseable output, or anything but an explicit `true`
/// reads as unsupported, so the host never admits `Trust::Sealed` on the
/// container's behalf.
pub(super) fn supports_sealed_trust(id: &str) -> bool {
    let Ok(output) = command(&[
        "exec",
        id,
        "loom-daemon",
        "private-workspace",
        "capabilities",
    ]) else {
        return false;
    };
    serde_json::from_str::<Value>(&output)
        .ok()
        .and_then(|report| report["sealed_trust"].as_bool())
        .unwrap_or(false)
}

/// Verify the session's versioned control boundary and return the identity to
/// bind to the account lease. Every claim in the report is re-derived inside
/// the container from the image-owned bundle, and its view of the account
/// profile is cross-checked here against the host's own read of the canonical
/// profile — a container label or environment variable would prove nothing
/// about either.
pub(super) fn control(config: &Config, id: &str) -> Result<String> {
    bundle::accept(&observe_control(id)?, &config.profile)
}

/// Recheck a bound control identity immediately before mutable work, and hand
/// back the observation it was proven against. The report carries the one
/// boundary fact identity alone cannot be read back out of — whether this
/// clone has a managed registration at all (`Report::managed`) — which
/// containment admission (#8787) requires; it is part of the hashed identity,
/// so it cannot drift from what was bound.
pub(super) fn recheck_control(config: &Config, id: &str, bound: &str) -> Result<bundle::Report> {
    let report = observe_control(id)?;
    bundle::rebind(&report, &config.profile, bound)?;
    Ok(report)
}

pub(super) fn prepare(
    config: &Config,
    workspace: &Path,
    id: &str,
    branch: Option<&str>,
) -> Result<String> {
    prepare_target(config, workspace, &config.primary(), id, branch)
}

/// Free the image's legacy venv before preparation probes the seat's temp
/// space. The caller holds the account lease, has proved this seat idle and
/// has recorded its immutable ID. Use the image's standard tools so this can
/// run on seats whose baked daemon predates the migration.
pub(super) fn reclaim_legacy_uv_venv(state: &Value, id: &str) -> Result<()> {
    if !state["Config"]["Env"].as_array().is_some_and(|env| {
        env.iter()
            .any(|entry| entry == "UV_PROJECT_ENVIRONMENT=/tmp/loom-uv-venv")
    }) {
        return Ok(());
    }

    // The legacy path is independent of TMPDIR. Select only a real directory
    // immediately below /tmp, with no symlink traversal, and leave any
    // same-named directory under another temp base alone.
    command(&[
        "exec",
        id,
        "/usr/bin/find",
        "-P",
        "/tmp",
        "-maxdepth",
        "1",
        "-name",
        "loom-uv-venv",
        "-type",
        "d",
        "-exec",
        "/usr/bin/rm",
        "-rf",
        "--one-file-system",
        "--",
        "{}",
        "+",
    ])
    .context("could not reclaim the legacy private-session uv environment")?;
    Ok(())
}

/// Prepare one repository of the account: the primary, or a lazily cloned
/// additional one. Credentials stay scoped to THAT repository's forge via the
/// exec's own `LOOM_PRIVATE_REPOSITORY`, never widened on the container.
pub(super) fn prepare_target(
    config: &Config,
    workspace: &Path,
    target: &Target,
    id: &str,
    branch: Option<&str>,
) -> Result<String> {
    // Resolved per exec (#13916): an App installation token outlives no job.
    let auth = forge_auth::ExecAuth::resolve(workspace, &target.repository);
    // A relay Git route for this repository (#14935), resolved per exec the
    // same way: the Git-enabled profile's key is read, never cached in
    // state. A configured route that cannot be read refuses preparation —
    // the direct fetch it exists to replace must not run silently.
    let relay = git_relay::RelayRoute::resolve(workspace, &target.repository)?;
    if let Some(relay) = &relay {
        log::info!(
            "private session {}: preparing {} with Git reads relayed through {}",
            config.account,
            target.repository,
            relay.host()
        );
    }
    prepare_with(config, target, id, branch, &auth, relay.as_ref())
}

/// Drive one clone's `private-workspace recover` verb under the job's auth
/// context (#14030): the exec carries the same repository-scoped credential
/// env as preparation, so a publish pushes only through that clone's helper.
pub(super) fn recover_target(
    config: &Config,
    target: &Target,
    action: RecoverAction,
    issue: Option<u64>,
    branches: &[String],
    worktrees: &[PathBuf],
    auth: &forge_auth::ExecAuth,
) -> Result<RecoverOutcome> {
    let scope = format!("LOOM_PRIVATE_REPOSITORY={}", target.repository);
    let issue_flag = issue.map(|n| n.to_string());
    let mut args = vec!["exec", "--workdir", ROOT, "--env", &scope];
    for name in auth.names() {
        args.extend(["--env", name]);
    }
    args.extend([
        &config.container,
        "loom-daemon",
        "private-workspace",
        "recover",
        "--account",
        &config.account,
        "--repository",
        &target.repository,
        "--base",
        &target.base,
    ]);
    match action {
        RecoverAction::Publish => args.extend(["--publish"]),
        RecoverAction::Discard => args.push("--discard"),
        RecoverAction::ValidateWorktrees => args.extend(["--discard", "--validate-worktrees"]),
        RecoverAction::List => {}
    }
    if let Some(issue) = &issue_flag {
        args.extend(["--issue", issue]);
    }
    for branch in branches {
        args.extend(["--branch", branch]);
    }
    let worktree_flags = worktrees
        .iter()
        .map(|w| {
            w.to_str().map(str::to_owned).with_context(|| {
                format!(
                    "worktree {} is not valid UTF-8 and cannot be named unambiguously",
                    w.display()
                )
            })
        })
        .collect::<Result<Vec<String>>>()?;
    for worktree in &worktree_flags {
        args.extend(["--worktree", worktree]);
    }
    if let Some(slug) = &target.slug {
        args.extend(["--slug", slug]);
    }
    let output = command_env(&args, &auth.child_env(), EXEC_TIMEOUT).context(
        "private workspace endpoint failed; use a current session image supporting private-workspace protocol",
    )?;
    let result: Value = serde_json::from_str(&output)
        .context("private workspace endpoint unavailable; update the session image before reuse")?;
    if result["protocol"] != PROTOCOL {
        bail!("private workspace endpoint protocol mismatch; update session image");
    }
    if let Some(error) = result["error"].as_str() {
        bail!("private clone recovery refused: {error}");
    }
    serde_json::from_value(result["outcome"].clone())
        .context("private workspace recover returned an invalid report")
}

/// The clone-eviction flags the host drives the in-container
/// `private-workspace seat-reclaim` verb with, in the order their releases
/// introduced them: `--clone-max-age-secs` (#16005) and
/// `--clone-remove-after-secs` (#16145). An image older than a flag's release
/// rejects the whole invocation as an unknown argument — which reached the
/// host as a failed exec, so every seat on an older image was skipped for
/// good (#17166) — and the verb is then driven once more with the flags the
/// container's daemon knows.
pub(super) const CLONE_FLAG_SINCE: [(&str, &str); 2] = [
    ("--clone-max-age-secs", "0.20.62"),
    ("--clone-remove-after-secs", "0.20.67"),
];

/// The release whose image first shipped the in-container verb (#14678): the
/// oldest a session image can be and still take the seat pass.
pub(super) const SEAT_RECLAIM_SINCE: &str = "0.20.14";

/// How long the in-container `loom-daemon --version` probe may take.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The seat whose idle proof the drive owns and its shared deadline.
pub(super) struct SeatReclaimDrive<'a> {
    state: &'a Value,
    deadline: Instant,
    dir: &'a Path,
    admission_target: Option<&'a Target>,
}

impl<'a> SeatReclaimDrive<'a> {
    pub(super) fn walk(state: &'a Value, dir: &'a Path) -> Self {
        Self {
            state,
            deadline: Instant::now() + EXEC_TIMEOUT,
            dir,
            admission_target: None,
        }
    }

    pub(super) fn admission(
        state: &'a Value,
        deadline: Instant,
        target: &'a Target,
        dir: &'a Path,
    ) -> Self {
        Self {
            state,
            deadline,
            dir,
            admission_target: Some(target),
        }
    }
}

fn require_reclaim_idle(id: &str, deadline: Instant) -> Result<()> {
    let prove = || -> Result<()> {
        let value: Value =
            serde_json::from_str(&command_before(&["inspect", id], Some(deadline))?)?;
        let after = &value[0];
        anyhow::ensure!(
            after["Id"] == id && after["State"]["Running"] == true,
            "seat is no longer the inspected running container"
        );
        if let Some(reason) = idle_refusal_before(Some(after), Some(deadline))? {
            bail!("{reason}");
        }
        Ok(())
    };
    prove().context(AccountBusy(MAINTENANCE_BUSY))
}

const MAINTENANCE_BUSY: &str =
    "private account session idle state is unproven after maintenance; workspace was not claimed";

fn container_boot_clock(id: &str, deadline: Instant, with_boot_id: bool) -> Result<String> {
    let mut args = vec![
        "exec",
        id,
        "loom-daemon",
        "private-workspace",
        "seat-reclaim-clock",
    ];
    if with_boot_id {
        args.push("--with-boot-id");
    }
    command_before(&args, Some(deadline))
}

fn container_boot_sample(id: &str, deadline: Instant) -> Result<(uuid::Uuid, u64)> {
    let clock: super::seat_reclaim::MaintenanceClock =
        serde_json::from_str(&container_boot_clock(id, deadline, true)?)
            .context("invalid container boot clock")?;
    let boot_id =
        uuid::Uuid::parse_str(&clock.boot_id).context("invalid container boot identity")?;
    Ok((boot_id, clock.boot_ms))
}

const MAINTENANCE_LAUNCH: &str = "seat-maintenance-launch.json";

#[derive(serde::Deserialize, serde::Serialize)]
struct MaintenanceLaunch {
    container_id: String,
    #[serde(flatten)]
    authorization: ReclaimAuthorization,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
enum ReclaimAuthorization {
    BootDeadline {
        // Records from earlier hosts have no boot ID.
        boot_id: Option<String>,
        expires_boot_ms: u64,
    },
    Walk {
        walk_ticket: uuid::Uuid,
    },
}

// The periodic walk also supports images predating the deadline-aware verb.
// Both contenders remove the same empty directory on the container's tmpfs.
// Once revoked, even a Docker exec that has yet to start cannot consume it.
const CONSUME_WALK_TICKET: &str = r#"/bin/rmdir "$0" && exec "$@""#;

fn walk_ticket_path(ticket: uuid::Uuid) -> String {
    format!("/tmp/.loom-seat-reclaim-{ticket}")
}

impl MaintenanceLaunch {
    fn prove_settled(&self, deadline: Instant) -> Result<()> {
        let id = &self.container_id;
        match &self.authorization {
            ReclaimAuthorization::Walk { walk_ticket } => {
                command_before(
                    &[
                        "exec",
                        id,
                        "/usr/bin/rm",
                        "-df",
                        "--",
                        &walk_ticket_path(*walk_ticket),
                    ],
                    Some(deadline),
                )?;
            }
            ReclaimAuthorization::BootDeadline {
                boot_id,
                expires_boot_ms,
            } => {
                let expired = match boot_id {
                    Some(boot_id) => {
                        let recorded = uuid::Uuid::parse_str(boot_id)
                            .context("invalid maintenance launch boot identity")?;
                        let (current, boot_ms) = container_boot_sample(id, deadline)?;
                        current != recorded || boot_ms >= *expires_boot_ms
                    }
                    None => {
                        let boot_ms: u64 = container_boot_clock(id, deadline, false)?
                            .trim()
                            .parse()
                            .context("invalid container boot clock")?;
                        boot_ms >= *expires_boot_ms
                    }
                };
                anyhow::ensure!(expired, "maintenance launch authorization is still live");
            }
        }
        require_reclaim_idle(id, deadline)
    }
}

fn clear_maintenance_launch(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        log::warn!("could not clear settled seat maintenance launch: {error}");
    }
}

pub(super) const SETTLE_TIMEOUT: Duration = Duration::from_secs(1);

/// Reacquiring the account lease does not settle an earlier Docker request.
/// Keep its launch authorization on disk across connection and host failures.
/// Returns true when settlement also proved the current container idle.
pub(super) fn settle_previous_maintenance(
    dir: &Path,
    state: Option<&Value>,
    admission_deadline: Option<Instant>,
) -> Result<bool> {
    let path = dir.join(MAINTENANCE_LAUNCH);
    let limit = Instant::now() + SETTLE_TIMEOUT;
    let deadline = admission_deadline.map_or(limit, |deadline| deadline.min(limit));
    let settle = || -> Result<bool> {
        match path.symlink_metadata() {
            Ok(meta) => anyhow::ensure!(meta.is_file(), "invalid maintenance launch record"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let pending: MaintenanceLaunch = serde_json::from_slice(&std::fs::read(&path)?)?;
        let id = pending.container_id.as_str();
        let same_container = state.filter(|state| state["Id"] == id);
        if let Some(state) = same_container {
            anyhow::ensure!(
                state["State"]["Running"] == true,
                "prior maintenance container is stopped"
            );
            pending.prove_settled(deadline)?;
        } else {
            anyhow::ensure!(
                inspect_id_before(id, Some(deadline))?.is_none(),
                "prior maintenance container still exists"
            );
        }
        clear_maintenance_launch(&path);
        Ok(same_container.is_some())
    };
    settle().map_err(|error| {
        let reason = if error.is::<docker_cli::DockerTimedOut>() || Instant::now() >= deadline {
            "Docker timed out settling seat-maintenance-launch.json. Retry when the engine is responsive."
        } else {
            "private account session has an unsettled seat-maintenance-launch.json. Workspace claim deferred."
        };
        error.context(AccountBusy(reason))
    })
}

#[cfg(test)]
pub(super) fn fake_boot_millis() -> u64 {
    use std::sync::OnceLock;
    static BOOT: OnceLock<Instant> = OnceLock::new();
    1_000_000 + BOOT.get_or_init(Instant::now).elapsed().as_millis() as u64 / 10 * 10
}

#[cfg(test)]
pub(super) const TEST_BOOT_ID: &str = "00000000-0000-0000-0000-000000000001";

/// The clock is read before any mutating exec is submitted.
#[derive(Debug)]
pub(super) struct AdmissionClockUnavailable;

impl std::fmt::Display for AdmissionClockUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("admission maintenance clock unavailable")
    }
}

impl std::error::Error for AdmissionClockUnavailable {}

/// Drive the verb against the inspected container ID. Older versions can
/// still take a walk; admission sends one bounded request with no retry.
pub(super) fn seat_reclaim(
    config: &Config,
    max_age_secs: i64,
    clone_max_age_secs: i64,
    clone_remove_after_secs: i64,
    grace_secs: i64,
    auth: &forge_auth::ExecAuth,
    drive: SeatReclaimDrive<'_>,
) -> Result<super::seat_reclaim::SeatReclaimOutcome> {
    let id = drive.state["Id"]
        .as_str()
        .filter(|id| is_full_id(id))
        .context("container id unavailable")?;
    let remaining = drive.deadline.saturating_duration_since(Instant::now());
    let reserve = (remaining / 3).min(Duration::from_secs(2));
    let exec_deadline = drive.deadline - reserve;
    let clone_max_age = clone_max_age_secs.to_string();
    let clone_remove_after = clone_remove_after_secs.to_string();
    let windows = [clone_max_age.as_str(), clone_remove_after.as_str()];
    let max_age = max_age_secs.to_string();
    let grace = grace_secs.to_string();
    let scope = format!("LOOM_PRIVATE_REPOSITORY={}", config.repository);
    let exec = |windows: &[&str], prefix: &[&str], admission: &[&str]| -> Result<Option<String>> {
        let mut args = vec!["exec", "--workdir", ROOT, "--env", &scope];
        for name in auth.names() {
            args.extend(["--env", name]);
        }
        args.push(id);
        args.extend_from_slice(prefix);
        args.extend([
            "loom-daemon",
            "private-workspace",
            "seat-reclaim",
            "--account",
            &config.account,
            "--max-age-secs",
            &max_age,
        ]);
        for ((flag, _), value) in CLONE_FLAG_SINCE.iter().zip(windows) {
            args.extend([*flag, *value]);
        }
        args.extend(["--grace-secs", &grace]);
        args.extend_from_slice(admission);
        let timeout = time_left(exec_deadline, EXEC_TIMEOUT, "exec")?;
        let (success, output) = command_status_env(&args, &auth.child_env(), timeout).context(
            "private workspace endpoint failed; use a current session image supporting private-workspace protocol",
        )?;
        Ok(success.then_some(output))
    };
    let pending = drive.dir.join(MAINTENANCE_LAUNCH);
    if let Some(target) = drive.admission_target {
        let worker_deadline = exec_deadline - reserve / 2;
        let (boot_id, boot_ms) =
            container_boot_sample(id, worker_deadline).context(AdmissionClockUnavailable)?;
        let runtime = time_left(worker_deadline, EXEC_TIMEOUT, "exec")?;
        let cutoff = boot_ms.saturating_add(runtime.as_millis() as u64) / 10 * 10;
        let expiry = cutoff.to_string();
        let boot_id = boot_id.to_string();
        let path = Path::new(&target.path)
            .strip_prefix(ROOT)?
            .to_str()
            .context("invalid seat target path")?;
        let launch = MaintenanceLaunch {
            container_id: id.to_owned(),
            authorization: ReclaimAuthorization::BootDeadline {
                boot_id: Some(boot_id.clone()),
                expires_boot_ms: cutoff,
            },
        };
        super::save(&pending, &launch)
            .context("could not persist the bounded maintenance launch")?;
        let output = exec(
            &windows,
            &[],
            &[
                "--deadline-boot-ms",
                &expiry,
                "--deadline-boot-id",
                &boot_id,
                "--admission-target",
                path,
            ],
        );
        let failure = match output {
            Ok(Some(output)) => match seat_reclaim_report(&output) {
                Ok(outcome) => {
                    clear_maintenance_launch(&pending);
                    return Ok(outcome);
                }
                Err(error) if error.is::<docker_cli::DockerTimedOut>() => {
                    // An explicit abandonment is acknowledged only after the
                    // worker reaps all children. Still verify the seat is idle.
                    require_reclaim_idle(id, drive.deadline)?;
                    clear_maintenance_launch(&pending);
                    return Err(error);
                }
                Err(error) => error,
            },
            Ok(None) => seat_reclaim_rejected(None),
            Err(error) => error,
        };
        // An idle snapshot alone allows a created exec whose start is still
        // in flight. Confirm expiry on the launch's boot, or that it cannot
        // start on this boot. Then check for any process that already started.
        std::thread::sleep(worker_deadline.saturating_duration_since(Instant::now()));
        if let Err(proof) = launch.prove_settled(drive.deadline) {
            log::debug!("seat reclaim launch settlement failed: {proof:#}");
            return Err(failure.context(AccountBusy(MAINTENANCE_BUSY)));
        }
        clear_maintenance_launch(&pending);
        return Err(failure);
    }

    let walk_exec = |windows: &[&str]| -> Result<Option<super::seat_reclaim::SeatReclaimOutcome>> {
        let ticket = uuid::Uuid::new_v4();
        let path = walk_ticket_path(ticket);
        let launch = MaintenanceLaunch {
            container_id: id.to_owned(),
            authorization: ReclaimAuthorization::Walk {
                walk_ticket: ticket,
            },
        };
        super::save(&pending, &launch).context("could not persist the periodic reclaim launch")?;
        let result = (|| {
            command_before(
                &["exec", id, "/usr/bin/mkdir", "-m", "700", "--", &path],
                Some(exec_deadline),
            )?;
            // Pass the path and verb as argv. The shell stays visible to the
            // idle proof from before the atomic consumption until exec.
            exec(windows, &["/bin/sh", "-c", CONSUME_WALK_TICKET, &path], &[])?
                .map(|output| seat_reclaim_report(&output))
                .transpose()
        })();
        if !matches!(result, Ok(Some(_))) {
            launch
                .prove_settled(drive.deadline)
                .context(AccountBusy(MAINTENANCE_BUSY))?;
        }
        clear_maintenance_launch(&pending);
        result
    };
    match walk_exec(&windows)? {
        Some(outcome) => Ok(outcome),
        None => {
            let probed = in_container_version(id, exec_deadline)?;
            let Some(known) = probed.as_ref().and_then(seat_reclaim_fallback) else {
                return Err(seat_reclaim_rejected(probed.as_ref()));
            };
            require_reclaim_idle(id, drive.deadline)?;
            let outcome =
                walk_exec(&windows[..known])?.ok_or_else(|| seat_reclaim_rejected(probed.as_ref()));
            if let (Ok(_), Some(version)) = (&outcome, &probed) {
                let missing: Vec<&str> = CLONE_FLAG_SINCE[known..]
                    .iter()
                    .map(|(flag, _)| *flag)
                    .collect();
                log::info!(
                    "private session {}: drove `private-workspace seat-reclaim` without {} — \
                     in-container loom-daemon {version} predates them (#17166); scratch and merged \
                     worktrees are reclaimed, clone eviction waits for a session image update",
                    config.account,
                    missing.join(" and "),
                );
            }
            outcome
        }
    }
}

/// Read the verb's protocol envelope. The watchdog only reports abandonment
/// after all of its descendants are gone; the host also re-proves idleness.
fn seat_reclaim_report(output: &str) -> Result<super::seat_reclaim::SeatReclaimOutcome> {
    let result: Value = serde_json::from_str(output)
        .context("private workspace endpoint unavailable; update the session image before reuse")?;
    if result["protocol"] != PROTOCOL {
        bail!("private workspace endpoint protocol mismatch; update session image");
    }
    if result["abandoned"] == true {
        return Err(docker_cli::DockerTimedOut {
            subcommand: "exec".into(),
            secs: 0,
        }
        .into());
    }
    if let Some(error) = result["error"].as_str() {
        bail!("private clone seat reclaim refused: {error}");
    }
    serde_json::from_value(result["outcome"].clone())
        .context("private workspace seat-reclaim returned an invalid report")
}

/// The in-container daemon's version, bounded by the remaining drive budget.
/// An ordinary refusal gives no version; a timeout stays a typed timeout.
fn in_container_version(id: &str, deadline: Instant) -> Result<Option<DaemonVersion>> {
    let args = ["exec", "--workdir", ROOT, id, "loom-daemon", "--version"];
    let timeout = time_left(deadline, VERSION_PROBE_TIMEOUT, "exec")?;
    let (success, output) = command_status_env(&args, &[], timeout)?;
    Ok(success
        .then(|| DaemonVersion::from_version_output(&output))
        .flatten())
}

/// After a rejected exec, how many of [`CLONE_FLAG_SINCE`] to drive the verb
/// with once more (#17166): those the container's daemon `version` accepts.
/// `None` when the rejection is not about the flags: an image older than the
/// verb, or one that already accepts them all. Pure.
fn seat_reclaim_fallback(version: &DaemonVersion) -> Option<usize> {
    let verb = DaemonVersion::parse(SEAT_RECLAIM_SINCE)?;
    if version < &verb {
        return None;
    }
    let floors: Vec<DaemonVersion> = CLONE_FLAG_SINCE
        .iter()
        .map(|(_, since)| DaemonVersion::parse(since))
        .collect::<Option<_>>()?;
    let accepted = floors.iter().take_while(|floor| version >= *floor).count();
    (accepted < floors.len()).then_some(accepted)
}

/// The error of a `seat-reclaim` exec that exited non-zero — the same for
/// every rejection, since the reason is on stderr and never reaches the host
/// — naming the daemon the probe read inside the container (#17166).
fn seat_reclaim_rejected(version: Option<&DaemonVersion>) -> anyhow::Error {
    let version = version.map_or_else(|| "version unknown".to_owned(), ToString::to_string);
    anyhow::anyhow!(
        "Docker exec failed; inspect the session with Docker locally; in-container loom-daemon \
         {version}"
    )
    .context(
        "private workspace endpoint failed; use a current session image supporting \
         private-workspace protocol",
    )
}

/// #17166: which clone-eviction flags a rejected exec is retried with.
#[cfg(test)]
mod seat_reclaim_fallback_tests {
    use super::*;

    fn v(text: &str) -> DaemonVersion {
        DaemonVersion::parse(text).expect("a dotted release")
    }

    #[test]
    fn periodic_worker_requires_a_live_single_use_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = dir.path().join("ticket");
        let ran = dir.path().join("ran");
        let launch = || {
            std::process::Command::new("sh")
                .args(["-c", super::CONSUME_WALK_TICKET])
                .arg(&ticket)
                .arg("touch")
                .arg(&ran)
                .output()
                .unwrap()
                .status
                .success()
        };

        std::fs::create_dir(&ticket).unwrap();
        assert!(launch() && ran.is_file());
        std::fs::remove_file(&ran).unwrap();
        assert!(!launch() && !ran.exists(), "a delayed start needs its own live ticket");

        std::fs::create_dir(&ticket).unwrap();
        std::fs::remove_dir(&ticket).unwrap();
        assert!(!launch() && !ran.exists(), "revocation won the race to consume the ticket");
    }

    #[test]
    fn a_rejection_is_retried_with_exactly_the_flags_the_containers_daemon_accepts() {
        for (version, known) in [
            ("0.20.14", Some(0)),
            ("0.20.61", Some(0)),
            ("0.20.62", Some(1)),
            ("0.20.66", Some(1)),
            ("0.20.67", None),
            ("0.21.0", None),
            ("1.0.0", None),
        ] {
            assert_eq!(seat_reclaim_fallback(&v(version)), known, "{version}");
        }
    }

    #[test]
    fn an_image_older_than_the_verb_is_not_retried() {
        for version in ["0.20.13", "0.19.1313", "0.9.0"] {
            assert_eq!(seat_reclaim_fallback(&v(version)), None, "{version}");
        }
    }

    #[test]
    fn the_flag_floors_are_dotted_releases_that_postdate_the_verb_in_order() {
        let verb = v(SEAT_RECLAIM_SINCE);
        let floors: Vec<DaemonVersion> = CLONE_FLAG_SINCE
            .iter()
            .map(|(flag, since)| {
                let floor = v(since);
                assert!(floor > verb, "{flag} postdates the verb");
                floor
            })
            .collect();
        assert!(
            floors.windows(2).all(|pair| pair[0] < pair[1]),
            "in the order their releases introduced them: {floors:?}"
        );
    }
}

/// Drive the in-volume `private-workspace rebind` verb (#14357) under the
/// credential scope of the CANONICAL repository.
pub(super) fn rebind_target(
    config: &Config,
    from: &Registered,
    to: &RepoId,
    dry_run: bool,
    auth: &forge_auth::ExecAuth,
) -> Result<RebindOutcome> {
    let scope = format!("LOOM_PRIVATE_REPOSITORY={}", to.url);
    let mut args = vec!["exec", "--workdir", ROOT, "--env", &scope];
    for name in auth.names() {
        args.extend(["--env", name]);
    }
    args.extend([
        &config.container,
        "loom-daemon",
        "private-workspace",
        "rebind",
        "--account",
        &config.account,
        "--from",
        &from.repository,
        "--from-slug",
        &from.slug,
        "--to",
        &to.url,
        "--to-slug",
        &to.slug,
        "--base",
        &from.base,
    ]);
    if dry_run {
        args.push("--dry-run");
    }
    let output = command_env(&args, &auth.child_env(), EXEC_TIMEOUT).context(
        "private workspace endpoint failed; use a current session image supporting private-workspace protocol",
    )?;
    let result: Value = serde_json::from_str(&output)
        .context("private workspace endpoint unavailable; update the session image before reuse")?;
    if result["protocol"] != PROTOCOL {
        bail!("private workspace endpoint protocol mismatch; update session image");
    }
    if let Some(error) = result["error"].as_str() {
        bail!("private clone rebind refused: {error}");
    }
    serde_json::from_value(result["outcome"].clone())
        .context("private workspace rebind returned an invalid report")
}

pub(super) fn prepare_with(
    config: &Config,
    target: &Target,
    id: &str,
    branch: Option<&str>,
    auth: &forge_auth::ExecAuth,
    relay: Option<&git_relay::RelayRoute>,
) -> Result<String> {
    let scope = format!("LOOM_PRIVATE_REPOSITORY={}", target.repository);
    let mut args = vec!["exec", "--workdir", ROOT, "--env", &scope];
    // `--env NAME` copies the `docker` client's value directly: the host
    // process's own, or one this host resolved and set on that child alone
    // (#13916). Secrets never appear in argv, config files, remote URLs or
    // our captured output.
    for name in auth.names() {
        args.extend(["--env", name]);
    }
    // The relay route rides the same bare-name mechanism (#14935): its two
    // variables reach this exec alone, never the container's persisted
    // environment, and the key never reaches argv or a log.
    let mut child_env = auth.child_env();
    if let Some(relay) = relay {
        args.extend(["--env", git_relay::RELAY_URL_ENV]);
        args.extend(["--env", git_relay::RELAY_HEADER_ENV]);
        child_env.extend(relay.env());
    }
    args.extend([
        &config.container,
        "loom-daemon",
        "private-workspace",
        "prepare",
        "--account",
        &config.account,
        "--repository",
        &target.repository,
        "--base",
        &target.base,
        "--container-id",
        id,
    ]);
    if let Some(branch) = branch {
        args.extend(["--branch", branch]);
    }
    if let Some(slug) = &target.slug {
        args.extend(["--slug", slug]);
    }
    // The read-only origin mirror bind this clone borrows published objects
    // through (#14680): handed down from the container's recorded binds, so
    // the in-container verb never guesses a path.
    let bound_mirror = mirror::bound_objects(config, target);
    if let Some(objects) = bound_mirror.as_deref() {
        args.extend(["--mirror-objects", objects]);
    }
    let output = command_env(&args, &child_env, EXEC_TIMEOUT).context("private workspace endpoint failed; use a current session image supporting private-workspace protocol")?;
    prepare_result(&output, |path| {
        log::info!(
            "private session {}: reaped finished-PR worktree {path} in {}",
            config.account,
            target.repository
        );
    })
}

fn prepare_result(output: &str, mut report_reaped: impl FnMut(&str)) -> Result<String> {
    let result: Value = serde_json::from_str(output)
        .context("private workspace endpoint unavailable; update the session image before reuse")?;
    if result["protocol"] != PROTOCOL {
        bail!("private workspace endpoint protocol mismatch; update session image");
    }
    // Optional since the reap-reporting field: an older session image omits
    // it, and a non-array or non-string entry is skipped, never fatal.
    for path in result["reaped_worktrees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        report_reaped(path);
    }
    if let Some(error) = result["error"].as_str() {
        bail!("private workspace preparation refused: {error}");
    }
    result["revision"]
        .as_str()
        .map(str::to_owned)
        .context("private clone did not resolve a base revision")
}

#[cfg(test)]
mod prepare_tests {
    use super::*;

    #[test]
    fn prepare_refusal_reports_paths_before_returning_the_same_error() {
        for paths in [
            Some(vec!["/workspace/finished-a", "/workspace/finished-b"]),
            None,
        ] {
            let mut reply = serde_json::json!({"protocol": PROTOCOL, "error": "seat_dirty"});
            if let Some(paths) = &paths {
                reply["reaped_worktrees"] = serde_json::json!(paths);
            }
            let mut reported = Vec::new();
            let error = prepare_result(&reply.to_string(), |path| reported.push(path.to_owned()))
                .unwrap_err();
            assert_eq!(error.to_string(), "private workspace preparation refused: seat_dirty");
            assert_eq!(reported, paths.unwrap_or_default());
        }
    }
}

/// #15397: the sealed-trust capability probe fails closed on anything but an
/// explicit `true` from the RUNNING container's own binary — including the
/// nonzero exit an older image's clap produces for the unknown subcommand —
/// and addresses the container by its immutable ID.
#[cfg(test)]
mod capabilities_probe_tests {
    use super::*;

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn with_fake(
        handler: impl FnMut(&[&str]) -> anyhow::Result<String> + 'static,
    ) -> docker::fake::Guard {
        docker::fake::install(Box::new(handler))
    }

    #[test]
    fn the_probe_addresses_the_container_id_and_reads_sealed_trust() {
        let _fake = with_fake(|args| {
            assert_eq!(
                args,
                [
                    "exec",
                    ID,
                    "loom-daemon",
                    "private-workspace",
                    "capabilities"
                ],
                "the probe must address the immutable container id"
            );
            Ok("{\"sealed_trust\":true}".into())
        });
        assert!(supports_sealed_trust(ID));
    }

    #[test]
    fn the_probe_fails_closed_on_everything_but_true() {
        for body in [
            "{\"sealed_trust\":false}",
            "not json at all",
            "{\"sealed_trust\":null}",
            "{\"sealed_trust\":\"true\"}",
            "",
        ] {
            let _fake = with_fake(move |_| Ok(body.to_owned()));
            assert!(!supports_sealed_trust(ID), "{body}");
        }
        // A failed exec — the unknown-subcommand refusal of a pre-#15397
        // image included — reads as unsupported, never as an error.
        let _failed = with_fake(|_| bail!("fake Docker: unknown subcommand"));
        assert!(!supports_sealed_trust(ID));
        // No engine reachable at all: still unsupported, not an error.
        assert!(!supports_sealed_trust(ID));
    }
}

#[cfg(test)]
mod exec_probe_tests {
    use super::*;

    #[test]
    fn a_running_container_without_a_full_id_cannot_be_proven_idle() {
        let _fake = fake::install(Box::new(|_| {
            Ok("PID ARGS\n1 /usr/bin/tini -- /bin/sleep infinity\n2 /bin/sleep infinity\n".into())
        }));
        for id in [Value::Null, json!("a".repeat(12)), json!("z".repeat(64))] {
            let state = json!({"Id": id, "State": {"Running": true}});
            assert!(!idle(Some(&state)).unwrap(), "{state}");
        }
        assert!(fake::seen_env().is_empty(), "unverified identities must not reach Docker");
    }

    #[test]
    fn endpoint_uris_parse_to_openable_transports_only() {
        let _tls = crate::env_test_support::EnvGuard::clear(&["DOCKER_TLS_VERIFY"]);
        assert_eq!(
            parse_docker_host("unix:///var/run/docker.sock"),
            Some(EngineEndpoint::Unix(PathBuf::from("/var/run/docker.sock")))
        );
        assert_eq!(
            parse_docker_host("tcp://127.0.0.1:2375"),
            Some(EngineEndpoint::Tcp("127.0.0.1:2375".into()))
        );
        for unsupported in [
            "ssh://worker.example",
            "https://engine.example:2376",
            "npipe:////./pipe/docker_engine",
            "fd://",
            "garbage",
            "tcp://",
        ] {
            assert_eq!(parse_docker_host(unsupported), None, "{unsupported}");
        }
        // A TLS-verified endpoint is not probeable over plain HTTP either.
        let _tls_on = crate::env_test_support::EnvGuard::set("DOCKER_TLS_VERIFY", "1");
        assert_eq!(parse_docker_host("tcp://127.0.0.1:2375"), None);
    }

    #[test]
    fn default_socket_candidates_resolve_by_home_not_by_stripping() {
        let home = Some(Path::new("/home/probe"));
        // The macOS list: the Docker Desktop socket is HOME-relative, the
        // Unix path stays absolute — never `$HOME/.var/run/docker.sock`
        // (#14958).
        let macos = [
            SocketCandidate::HomeRelative(".docker/run/docker.sock"),
            SocketCandidate::Absolute("/var/run/docker.sock"),
        ];
        assert_eq!(
            resolve_socket_candidates(&macos, home),
            vec![
                PathBuf::from("/home/probe/.docker/run/docker.sock"),
                PathBuf::from("/var/run/docker.sock"),
            ]
        );
        // HOME unset: the HOME-relative candidate cannot resolve and is
        // skipped; the absolute one still probes.
        assert_eq!(
            resolve_socket_candidates(&macos, None),
            vec![PathBuf::from("/var/run/docker.sock")]
        );
        // The Linux list never depends on HOME.
        let linux = [SocketCandidate::Absolute("/var/run/docker.sock")];
        assert_eq!(
            resolve_socket_candidates(&linux, home),
            vec![PathBuf::from("/var/run/docker.sock")]
        );
        assert_eq!(
            resolve_socket_candidates(&linux, None),
            vec![PathBuf::from("/var/run/docker.sock")]
        );
        // The shipped platform list keeps the shape probed above.
        #[cfg(target_os = "macos")]
        assert_eq!(default_socket_candidates(), macos.as_slice());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(default_socket_candidates(), linux.as_slice());
    }

    #[test]
    fn http_bodies_parse_by_length_chunk_or_close() {
        let by_length =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 6\r\nConnection: close\r\n\r\n{\"a\":1";
        assert_eq!(parse_http_body(by_length).unwrap(), "{\"a\":1");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_http_body(chunked).unwrap(), "{\"a\":1}");
        let by_close = b"HTTP/1.0 200 OK\r\n\r\n{}";
        assert_eq!(parse_http_body(by_close).unwrap(), "{}");
        for refused in [
            &b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"[..],
            b"HTTP/1.1 500 Internal Server Error\r\n\r\n",
            b"not http at all",
        ] {
            assert!(parse_http_body(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn exec_bodies_classify_into_the_four_states_plus_unknown() {
        let container = "a".repeat(64);
        let id = "b".repeat(64);
        let record = |running: Value, exit: Value, pid: Value| {
            json!({"ID": id, "Running": running, "ExitCode": exit, "Pid": pid,
                   "ContainerID": container, "ProcessConfig": {"entrypoint": "loom-daemon",
                   "arguments": ["private-workspace", "snapshot"]}})
            .to_string()
        };
        // The incident's stranded record: created, never started (#14943).
        assert_eq!(
            classify_exec(&record(json!(false), json!(null), json!(0)), &container),
            ExecRecord::NeverStarted
        );
        assert_eq!(
            classify_exec(&record(json!(false), json!(0), json!(4242)), &container),
            ExecRecord::Exited
        );
        assert_eq!(
            classify_exec(&record(json!(true), json!(null), json!(99)), &container),
            ExecRecord::Running
        );
        // Not running, no exit, a pid attached: neither proof nor dead.
        assert_eq!(
            classify_exec(&record(json!(false), json!(null), json!(99)), &container),
            ExecRecord::Pending
        );
        // A record answered for another container is not this proof's to use.
        assert_eq!(
            classify_exec(&record(json!(true), json!(null), json!(1)), &"c".repeat(64)),
            ExecRecord::Foreign
        );
        for unrecognized in ["{\"Running\": \"yes\"}".to_owned(), "not json".to_owned()] {
            assert_eq!(
                classify_exec(&unrecognized, &container),
                ExecRecord::Unknown("exec state unrecognized"),
                "{unrecognized}"
            );
        }
        // Only the blocking states produce a refusal clause, and the clause
        // never carries the record's arguments (#14943).
        for (record, clause) in [
            (ExecRecord::Running, format!("container exec {id} is running")),
            (
                ExecRecord::Pending,
                format!("container exec {id} has not started and has not exited"),
            ),
            (ExecRecord::Foreign, format!("container exec {id} belongs to another container")),
            (
                ExecRecord::Unknown("exec inspect failed"),
                format!("container exec {id} state unknown (exec inspect failed)"),
            ),
        ] {
            assert_eq!(record.refusal(&id).as_deref(), Some(clause.as_str()));
        }
        assert_eq!(ExecRecord::Exited.refusal(&id), None);
        assert_eq!(ExecRecord::NeverStarted.refusal(&id), None);
    }
}

fn validate_volume(config: &Config) -> Result<()> {
    let existing: Value = serde_json::from_str(&command(&["volume", "inspect", &config.volume])?)?;
    validate_volume_settings(config, &existing[0])
}

pub(super) fn validate_volume_settings(config: &Config, volume: &Value) -> Result<()> {
    if volume["Driver"] != "local"
        || volume["Options"]
            .as_object()
            .is_some_and(|options| !options.is_empty())
        || (!volume["Options"].is_null() && !volume["Options"].is_object())
        || volume["Labels"]["loom.account"] != config.account
        || volume["Labels"]["loom.repository"] != config.repository
        || volume["Labels"]["loom.profile"] != config.profile.to_string_lossy().as_ref()
    {
        bail!("workspace volume must be an ordinary local Docker-managed volume owned by this account; driver/bind options and unknown ownership are refused");
    }
    Ok(())
}

fn bind_source_matches(config: &Config, mount: &Value, expected: &Path) -> bool {
    let expected = expected.to_string_lossy();
    // Desktop rewrites both effective and requested mount sources into its VM
    // namespace. The persisted engine identity was verified at resolution;
    // only that detected engine/platform gets this exact prefix equivalence.
    mount["Source"] == expected.as_ref()
        || (cfg!(target_os = "macos")
            && config.docker_desktop
            && mount["Source"] == format!("/host_mnt{expected}"))
}

/// Test seam: every Docker invocation of this module funnels through
/// [`command`], so a fake installed on the current thread stands in for the
/// whole engine (containers, volumes, images, execs) and no test touches a
/// real Docker (#12772).
#[cfg(test)]
pub(super) mod fake {
    use std::cell::RefCell;
    use std::time::Duration;

    pub(in super::super) type Handler = Box<dyn FnMut(&[&str]) -> anyhow::Result<String>>;
    type TimedHandler = Box<dyn FnMut(&[&str], Duration) -> anyhow::Result<(bool, String)>>;

    thread_local! {
        static HANDLER: RefCell<Option<TimedHandler>> = const { RefCell::new(None) };
        /// The child environment each faked call would have carried (#13916).
        static ENVS: RefCell<Vec<Vec<(String, String)>>> = const { RefCell::new(Vec::new()) };
    }

    /// Every faked call's `docker` child environment, in call order.
    pub(in super::super) fn seen_env() -> Vec<Vec<(String, String)>> {
        ENVS.with(|e| e.borrow().clone())
    }

    /// Route this thread's Docker calls to `handler` until the guard drops.
    pub(in super::super) fn install(mut handler: Handler) -> Guard {
        install_timed(Box::new(move |args, _| handler(args).map(|stdout| (true, stdout))))
    }

    pub(in super::super) fn install_timed(handler: TimedHandler) -> Guard {
        HANDLER.with(|h| *h.borrow_mut() = Some(handler));
        ENVS.with(|e| e.borrow_mut().clear());
        Guard
    }

    pub(in super::super) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            HANDLER.with(|h| *h.borrow_mut() = None);
            ENVS.with(|e| e.borrow_mut().clear());
        }
    }

    pub(super) fn dispatch(
        args: &[&str],
        env: &[(String, String)],
        timeout: Duration,
    ) -> Option<anyhow::Result<(bool, String)>> {
        HANDLER.with(|h| {
            h.borrow_mut().as_mut().map(|handler| {
                ENVS.with(|e| e.borrow_mut().push(env.to_vec()));
                handler(args, timeout)
            })
        })
    }
}
