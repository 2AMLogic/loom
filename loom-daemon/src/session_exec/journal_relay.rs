//! The pick journal across the session boundary (#17083).
//!
//! The daemon hands a launched step or role tick a pick journal
//! ([`crate::observability::pick_journal`]): the file its process tree
//! appends what it did to, which the step's end reads back
//! ([`crate::observability::step_verdict`]). A session container cannot
//! reach that file. A private-clone seat has no host path in it at all
//! (`private_workspace::transport::child_env` drops the variable), and no
//! session image mounts the host's temp directory, so a host-mode container
//! and a Claude or OpenCode seat were handed a path whose directory does not
//! exist inside. Every journal write made inside one was lost at the
//! boundary — a Judge's `forge verdict-labels --sha`, a Doctor's hand-back —
//! and the step ended as the line-only `judge_step_v1 / reviewed`: 0 of
//! 4,014 Codex Judge verdicts reached `judge_v1` in the week to 2026-12-06.
//!
//! The relay gives the container its own copy of the journal and drains it.
//! Before the exec, the copy's directory is created ([`Relay::prepare`]).
//! After the worker has exited, the copy is read back and appended to the
//! host's file, then removed ([`Relay::drain`]). The host transport
//! (`super::host::run_with_seat`) does both while it still holds the
//! dispatch lock, so the entries land before the process the daemon watches
//! exits and the step's end reads the journal. The container gains no host
//! path and no mount: it is the host that reads one file out of the
//! container's own temp directory.
//!
//! Only what the container cannot reach is relayed. A container that binds a
//! host directory read-write at the same path inside, covering the host's
//! file, is left exactly as it was: its writes already land.
//!
//! Both execs are bounded, and a failure changes no exit code — a journal
//! failure never changes what the caller prints or runs. Not covered: a
//! transport killed outright (SIGKILL, no grace) drains nothing, as before.
//!
//! The launch's trace journal crosses the same way (#18045): [`trace`].

use std::ffi::{OsStr, OsString};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::observability::pick_journal::{self, PICK_JOURNAL_ENV};

pub(crate) mod trace;

/// Where a session container keeps its copy of a journal, whatever the
/// host's own path is.
const CONTAINER_DIR: &str = "/tmp/loom-pick-journal";

/// `$0` of the read-back script; the copy's path is its `$1`.
const READ_BACK_ARG0: &str = "loom-pick-journal";

/// The launch waits this long for the copy's directory. The same bound as
/// the transport's other pre-exec probes.
const PREPARE_DEADLINE: Duration = Duration::from_secs(3);

/// Upper bound for collecting both journals after the worker exits.
pub(super) const DRAIN_DEADLINE: Duration = Duration::from_secs(10);

pub(crate) const DRAIN_FAILURE_PREFIX: &str = "session-exec: pick journal not relayed from ";

/// Kept free before the step deadline by trace collection, which is worth
/// less than the step's result (#18045).
const TRACE_RESERVE: Duration = Duration::from_secs(1);

/// Time left before the launch's step deadline, when it has one.
fn step_time_left() -> Option<Duration> {
    let value = std::env::var(crate::launch_env::STEP_DEADLINE_UTC_ENV).ok()?;
    let deadline = chrono::DateTime::parse_from_rfc3339(&value).ok()?;
    let left = deadline.signed_duration_since(chrono::Utc::now());
    Some(left.to_std().unwrap_or_default())
}

/// How long a trace exec may take: `limit`, cut to a `1/share` part of the
/// time beyond [`TRACE_RESERVE`]. Zero, so skipped, inside the reserve.
fn trace_budget(limit: Duration, share: u32) -> Duration {
    step_time_left().map_or(limit, |left| limit.min(left.saturating_sub(TRACE_RESERVE) / share))
}

/// Leave time for the launcher to return. In the last two seconds, keep
/// half the remaining budget available for a healthy journal relay.
fn relay_budget(limit: Duration) -> Duration {
    step_time_left().map_or(limit, |left| limit.min(left - (left / 2).min(Duration::from_secs(1))))
}

/// A filesystem operation may block inside the kernel. Wait only until the
/// relay cutoff. An unfinished operation ends with this adapter process, and
/// the flag lets it stop before taking a lock or writing again.
fn host_io<T: Send + 'static>(
    stopped: &dyn Fn() -> bool,
    operation: impl FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
) -> Option<T> {
    if stopped() {
        return None;
    }
    let abandoned = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&abandoned);
    let (done, result) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = done.send(operation(&|| flag.load(Ordering::Relaxed)));
        })
        .ok()?;
    loop {
        match result.recv_timeout(Duration::from_millis(10)) {
            Ok(value) => return Some(value),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if stopped() {
            abandoned.store(true, Ordering::Relaxed);
            return None;
        }
    }
}

/// Every journal one launch relays.
#[derive(Default)]
pub(super) struct Relays {
    pick: Option<Relay>,
    trace: Option<trace::TraceRelay>,
}

impl Relays {
    /// Point the worker at container copies for the journals it must relay.
    pub(super) fn bind(
        args: &mut super::HostArgs,
        state: &Value,
        redispatches_worker: bool,
    ) -> Self {
        Self {
            pick: Relay::bind(args, state),
            trace: trace::TraceRelay::bind(args, state, redispatches_worker),
        }
    }

    pub(super) fn prepare(&self, container: &str, cancelled: &dyn Fn() -> bool) {
        if let Some(relay) = &self.pick {
            relay.prepare(container, cancelled);
        }
        if let Some(relay) = &self.trace {
            relay.prepare(container, cancelled);
        }
    }

    pub(super) fn drain(&self, container: &str, cancelled: &dyn Fn() -> bool) {
        let cutoff = Instant::now() + relay_budget(DRAIN_DEADLINE);
        let remaining = || cutoff.saturating_duration_since(Instant::now());
        let stopped = || cancelled() || remaining().is_zero();
        if let Some(relay) = &self.pick {
            relay.drain(container, remaining(), &stopped);
        }
        if let Some(relay) = &self.trace {
            let cutoff = cutoff.min(Instant::now() + trace_budget(DRAIN_DEADLINE, 1));
            let remaining = || cutoff.saturating_duration_since(Instant::now());
            let stopped = || cancelled() || remaining().is_zero();
            relay.drain(container, remaining(), &stopped);
        }
    }
}

/// One launch's pick journal: the host's file, and the copy its container
/// writes.
pub(super) struct Relay {
    host: PathBuf,
    in_container: PathBuf,
}

impl Relay {
    /// Point the exec `args` describes at the container's copy of the
    /// journal its launch names. `None`, with `args` untouched, when the
    /// launch names none, names one that cannot be copied, or the container
    /// can already write the host's file itself.
    pub(super) fn bind(args: &mut super::HostArgs, state: &Value) -> Option<Self> {
        Self::bind_with(args, state, std::env::var_os(PICK_JOURNAL_ENV).as_deref())
    }

    /// [`Self::bind`] with the process's own value given explicitly: what a
    /// by-name entry copies, and the file the private-clone env builder
    /// derived its entry from.
    fn bind_with(args: &mut super::HostArgs, state: &Value, own: Option<&OsStr>) -> Option<Self> {
        let value = PathBuf::from(effective(&args.env, PICK_JOURNAL_ENV, own)?);
        let in_container = container_copy(&value)?;
        let own = own.map(PathBuf::from);
        // An entry already naming the copy is the private-clone env
        // builder's, derived from the journal this process was launched
        // with: that is the host's file.
        let host = if value.parent() == Some(Path::new(CONTAINER_DIR))
            && own
                .as_ref()
                .is_some_and(|own| own.file_name() == value.file_name())
        {
            own?
        } else {
            value
        };
        if reaches_host_file(state, &host) {
            return None;
        }
        repoint(args, PICK_JOURNAL_ENV, &in_container.display().to_string());
        Some(Self { host, in_container })
    }

    /// Create the copy's directory in `container`, so the run's first
    /// journal write finds it. Best-effort: a failure is named on stderr and
    /// the launch goes on.
    pub(super) fn prepare(&self, container: &str, cancelled: &dyn Fn() -> bool) {
        let argv = prepare_argv(container);
        if let Answer::Failed { why, .. } = exec(&argv, PREPARE_DEADLINE, cancelled) {
            eprintln!(
                "session-exec: pick journal directory not created in {container} ({why}); \
                 journal writes inside this run are lost"
            );
        }
    }

    /// Append what the run journaled in `container` to the host's file, then
    /// drop the copy. Best-effort: the complete lines that were read are
    /// relayed whatever else happened, and a failure is named on stderr.
    pub(super) fn drain(&self, container: &str, timeout: Duration, cancelled: &dyn Fn() -> bool) {
        let argv = read_back_argv(container, &self.in_container);
        let (stdout, failed) = match exec(&argv, timeout, cancelled) {
            Answer::Done(stdout) => (stdout, None),
            Answer::Failed { why, stdout } => (stdout, Some(why)),
        };
        let host = self.host.clone();
        let written = host_io(cancelled, move |_| {
            pick_journal::append_relayed(&host, &stdout);
        });
        let pending = written
            .is_none()
            .then(|| "host journal write not finished".to_owned());
        if let Some(why) = failed.or(pending) {
            eprintln!("{DRAIN_FAILURE_PREFIX}{container} ({why})");
        }
    }
}

/// The value of an explicit `<key>=<value>` entry.
fn entry_value<'a>(entry: &'a str, key: &str) -> Option<&'a str> {
    entry
        .strip_prefix(key)
        .and_then(|rest| rest.strip_prefix('='))
}

/// The value `key` has inside the exec `env` describes: docker resolves a
/// duplicated name to its last entry, and a bare one copies `own`.
fn effective(env: &[String], key: &str, own: Option<&OsStr>) -> Option<OsString> {
    let mut value = None;
    for entry in env {
        if entry == key {
            value = own.map(OsStr::to_os_string);
        } else if let Some(given) = entry_value(entry, key) {
            value = Some(given.into());
        }
    }
    value
}

/// Make every entry naming `key` give `value` inside the container.
fn repoint(args: &mut super::HostArgs, key: &str, value: &str) {
    let mut by_name = false;
    for entry in &mut args.env {
        if entry == key {
            by_name = true;
        } else if entry_value(entry, key).is_some() {
            *entry = format!("{key}={value}");
        }
    }
    if by_name {
        // Set on the `docker` child alone (#13916): the bare entry copies it
        // from there, so no value rides on argv.
        args.child_env.retain(|(name, _)| name != key);
        args.child_env.push((key.to_owned(), value.to_owned()));
    }
}

/// The `LOOM_PICK_JOURNAL=` entry a private-clone exec carries for a launch
/// that names `host` on the host: the container's copy, never the host path.
/// `None` when `host` cannot be copied.
pub(crate) fn container_entry(host: &str) -> Option<String> {
    container_copy(Path::new(host)).map(|copy| format!("{PICK_JOURNAL_ENV}={}", copy.display()))
}

/// The container's copy of the journal a launch names as `host`: the same
/// file name under the container's own directory. `None` for a relative path
/// or a name that is not a plain file name — nothing is relayed then, and
/// the launch keeps the entry it gave.
fn container_copy(host: &Path) -> Option<PathBuf> {
    if !host.is_absolute() {
        return None;
    }
    let name = host.file_name()?.to_str()?;
    plain_name(name).then(|| Path::new(CONTAINER_DIR).join(name))
}

/// A file name that is one path component and printable: what the daemon's
/// own journal names are (`step-<sha256>-<sweep>.jsonl`, `<role>-<uuid>.jsonl`).
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether the container can write `host` itself: a read-write bind of a
/// host directory at the same path inside covers it.
fn reaches_host_file(state: &Value, host: &Path) -> bool {
    state["Mounts"].as_array().is_some_and(|mounts| {
        mounts.iter().any(|mount| {
            mount["Type"] == "bind"
                && mount["RW"] == true
                && mount["Source"]
                    .as_str()
                    .zip(mount["Destination"].as_str())
                    .is_some_and(|(source, destination)| {
                        Path::new(source) == Path::new(destination) && host.starts_with(destination)
                    })
        })
    })
}

/// `docker exec <container> /bin/mkdir -p <CONTAINER_DIR>`.
fn prepare_argv(container: &str) -> Vec<String> {
    vec![
        container.into(),
        "/bin/mkdir".into(),
        "-p".into(),
        CONTAINER_DIR.into(),
    ]
}

/// `docker exec <container> /bin/sh -c <read-back script> <ARG0> <copy>`.
/// The script prints the copy, bounded, and removes it once printed; a
/// missing copy is an exit 0 that prints nothing — the run journaled
/// nothing — so only a failed exec answers non-zero.
fn read_back_argv(container: &str, in_container: &Path) -> Vec<String> {
    let cap = pick_journal::MAX_JOURNAL_BYTES + 1;
    vec![
        container.into(),
        "/bin/sh".into(),
        "-c".into(),
        format!("if [ -f \"$1\" ]; then head -c {cap} -- \"$1\" && rm -f -- \"$1\"; fi"),
        READ_BACK_ARG0.into(),
        in_container.display().to_string(),
    ]
}

/// What one relay exec answered: its stdout when the exec exited zero, else
/// the reason it did not, with whatever stdout it still produced.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Done(Vec<u8>),
    Failed { why: String, stdout: Vec<u8> },
}

impl Answer {
    fn failed(why: impl Into<String>) -> Self {
        Self::Failed {
            why: why.into(),
            stdout: Vec::new(),
        }
    }
}

/// Run `docker exec <argv>` under the worker's cancellation and a deadline.
fn exec(argv: &[String], deadline: Duration, cancelled: &dyn Fn() -> bool) -> Answer {
    if deadline.is_zero() || cancelled() {
        return Answer::failed("execution cancelled before journal exec");
    }
    let Ok(program) = super::host::probe_program() else {
        return Answer::failed("docker CLI could not be resolved");
    };
    let mut command = Command::new(program);
    command.arg("exec").args(argv).stdin(Stdio::null());
    match crate::proc_exec::run_bounded_tight(command, deadline, cancelled) {
        Ok(crate::proc_exec::Completion::Exited(output)) => {
            if output.status.success() {
                return Answer::Done(output.stdout);
            }
            let code = output
                .status
                .code()
                .unwrap_or_else(|| 128 + output.status.signal().unwrap_or(1));
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = match stderr
                .trim()
                .rsplit('\n')
                .find(|line| !line.trim().is_empty())
            {
                Some(line) => format!(": {}", line.trim()),
                None => String::new(),
            };
            Answer::Failed {
                why: format!("docker exec exited {code}{detail}"),
                stdout: output.stdout,
            }
        }
        Ok(crate::proc_exec::Completion::TimedOut { .. }) => {
            Answer::failed(format!("no answer within {}s", deadline.as_secs()))
        }
        Err(error) => Answer::failed(error.to_string()),
    }
}

#[cfg(test)]
#[path = "journal_relay_tests.rs"]
mod tests;
