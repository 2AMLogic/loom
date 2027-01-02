//! The trace journal across the session boundary (#18045).
//!
//! In-container writers find their journal through `LOOM_TRACEPARENT` and
//! `LOOM_TRACE_CONTEXT_FILE`: forge outputs (`loom.output.*`), guard and
//! shadow-guard verdicts, cargo-target denials, forge-call and build-gate
//! spans. Without them each is a silent no-op, so no role attempt that ran in
//! a session container said what it produced. This relays that journal as the
//! pick journal is relayed, with one difference: the copy is seeded before the
//! exec and merged, not appended, after it
//! ([`crate::telemetry::trace::journal::relay`]).
//!
//! Each launch gets a directory of its own, so two runs of one execution in
//! one container never share a copy.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{
    effective, exec, host_io, plain_name, reaches_host_file, relay_budget, repoint, trace_budget,
    Answer, PREPARE_DEADLINE,
};
use crate::telemetry::trace::journal::relay::Seed;
use crate::telemetry::trace::journal::{Journal, MAX_JOURNAL_BYTES};
use crate::telemetry::trace::store::{CONTEXT_FILE_ENV, TRACEPARENT_ENV};
use crate::telemetry::trace::TraceContext;

/// Where a session container keeps its copies, whatever the host's path is.
const CONTAINER_DIR: &str = "/tmp/loom-trace-journal";

/// Opens the stderr line naming a failed drain. It follows the worker's
/// reply, so the outcome reader skips it as a launcher trailer.
pub(crate) const DRAIN_FAILURE_PREFIX: &str = "session-exec: trace journal not relayed from ";

/// `$0` of the two relay scripts.
const ARG0: &str = "loom-trace-journal";

/// Limit the time spent reading the host journal before launching the worker.
const HOST_SEED_WAIT: Duration = Duration::from_millis(250);

/// How long abandoned copies are told from live ones: see [`SEED_SCRIPT`].
/// The argument of `find -mmin`, far above [`super::DRAIN_DEADLINE`].
const IDLE_MINUTES: &str = "+1";

/// `$1` the launch's directory, `$2` the journal's name, `$3` its first lines.
///
/// Seeds the copy, then reclaims what earlier launches left behind: a failed
/// or skipped read-back keeps its directory, and a long-lived seat's `/tmp`
/// is shared with every later worker. It runs before the exec, so off the
/// worker's return path. A directory some process still names in its
/// environment belongs to a running launch. One that none names may be a
/// launch about to start or about to be read back, so it is only marked
/// idle, and removed by a later pass that finds the mark old.
const SEED_SCRIPT: &str = r#"umask 077
[ ! -L "${1%/*}" ] && mkdir -p -- "${1%/*}" && mkdir -- "$1" && mkdir -- "$1/.loom-relay" &&
  printf %s "$3" > "$1/$2" || exit 1
for dir in "${1%/*}"/*; do
  id=${dir##*/}
  case "$id" in *[!0-9a-f]*) continue ;; esac
  [ "${#id}" -eq 32 ] && [ "$dir" != "$1" ] && [ ! -L "$dir" ] &&
    [ -d "$dir/.loom-relay" ] && [ ! -L "$dir/.loom-relay" ] &&
    [ -f "$dir/$2" ] && [ ! -L "$dir/$2" ] || continue
  idle=$dir/.loom-relay/idle
  if grep -qsaF -- "$dir/" /proc/[0-9]*/environ; then
    rmdir -- "$idle"
  elif [ ! -e "$idle" ]; then
    mkdir -- "$idle"
  elif [ -d "$idle" ] && [ ! -L "$idle" ] && [ -n "$(find "$idle" -maxdepth 0 -mmin "$4")" ]; then
    rmdir -- "$idle" && rm -- "$dir/$2" && rmdir -- "$dir/.loom-relay" "$dir"
  fi
done 2>/dev/null
exit 0"#;

/// Read only the regular journal from a directory the relay marked at seed
/// time. Both ordinary and abandoned cleanup remove directories only if empty.
const READ_BACK_SCRIPT: &str = r#"dir=${1%/*}
[ ! -L "${dir%/*}" ] && [ ! -L "$dir" ] && [ ! -L "$dir/.loom-relay" ] && [ ! -L "$1" ] || exit 1
[ -f "$1" ] || exit 0
[ -d "$dir/.loom-relay" ] && head -c "$2" -- "$1" && rm -- "$1" || exit 1
rmdir -- "$dir/.loom-relay/idle" 2>/dev/null
rmdir -- "$dir/.loom-relay" "$dir" 2>/dev/null
exit 0"#;

/// One launch's trace journal: the host's context file, the container's copy
/// of it, and what that copy starts from.
pub(crate) struct TraceRelay {
    host: PathBuf,
    in_container: PathBuf,
    seed: Arc<Seed>,
}

impl TraceRelay {
    /// Point the exec `args` describes at a container copy of the trace
    /// context file its launch names. `None`, with `args` untouched, when the
    /// launch is untraced or the container can safely write the host's file.
    pub(super) fn bind(
        args: &mut super::super::HostArgs,
        state: &Value,
        redispatches_worker: bool,
    ) -> Option<Self> {
        Self::bind_with(
            args,
            state,
            redispatches_worker,
            std::env::var_os(CONTEXT_FILE_ENV).as_deref(),
            std::env::var_os(TRACEPARENT_ENV).as_deref(),
        )
    }

    /// [`Self::bind`] with the process's own values given explicitly.
    fn bind_with(
        args: &mut super::super::HostArgs,
        state: &Value,
        redispatches_worker: bool,
        own_file: Option<&OsStr>,
        own_parent: Option<&OsStr>,
    ) -> Option<Self> {
        let value = PathBuf::from(effective(&args.env, CONTEXT_FILE_ENV, own_file)?);
        let parent = effective(&args.env, TRACEPARENT_ENV, own_parent)?;
        let caller = TraceContext::parse(parent.to_str()?.trim()).ok()?;
        let name = file_name(&value)?.to_owned();
        // An entry already under the container's directory is the
        // private-clone env builder's: the host's file is the one this process
        // was launched with.
        let host = if value.starts_with(CONTAINER_DIR) {
            PathBuf::from(own_file?)
        } else {
            value
        };
        // A re-dispatched worker must not load the saved execution context in
        // the workspace and open a second role attempt. Give it a journal
        // outside the workspace even when the host's file is reachable. The
        // forge writers need only that journal and the host attempt's parent.
        if file_name(&host)? != name || (!redispatches_worker && reaches_host_file(state, &host)) {
            return None;
        }
        // A fixed basename lets each later launch recognize the journal it
        // can reclaim inside a relay-owned directory.
        let in_container = Path::new(CONTAINER_DIR)
            .join(uuid::Uuid::new_v4().simple().to_string())
            .join("trace.json");
        repoint(args, CONTEXT_FILE_ENV, &in_container.display().to_string());
        let journal = Journal::for_context(&host);
        let seed_parent = caller.clone();
        let cutoff = Instant::now() + relay_budget(HOST_SEED_WAIT);
        let seed = host_io(&|| Instant::now() >= cutoff, move |stopped| {
            journal.relay_seed(&seed_parent, stopped)
        })
        .unwrap_or_else(|| Err(anyhow::anyhow!("host journal read did not finish")))
        .unwrap_or_else(|error| {
            eprintln!(
                "session-exec: trace journal not read ({error:#}); forge outputs inside this \
                     run are not recorded"
            );
            Seed::empty(caller)
        });
        Some(Self {
            host,
            in_container,
            seed: Arc::new(seed),
        })
    }

    /// Write the seeded copy into `container`. Best-effort, as for the pick
    /// journal: a failure is named on stderr and the launch goes on. It takes
    /// at most half the spare time, leaving the rest to the worker.
    pub(super) fn prepare(&self, container: &str, cancelled: &dyn Fn() -> bool) {
        let argv = self.seed_argv(container);
        if let Answer::Failed { why, .. } =
            exec(&argv, trace_budget(PREPARE_DEADLINE, 2), cancelled)
        {
            eprintln!(
                "session-exec: trace journal not seeded in {container} ({why}); forge outputs \
                 inside this run are not recorded"
            );
        }
    }

    /// Merge what the run journaled in `container` into the host's journal,
    /// then drop the copy. Best-effort: whatever was read is relayed.
    pub(super) fn drain(&self, container: &str, timeout: Duration, cancelled: &dyn Fn() -> bool) {
        let argv = self.read_back_argv(container);
        let (stdout, mut failed) = match exec(&argv, timeout, cancelled) {
            Answer::Done(stdout) => (stdout, None),
            Answer::Failed { why, stdout } => (stdout, Some(why)),
        };
        let (host, seed) = (self.host.clone(), Arc::clone(&self.seed));
        let written = host_io(cancelled, move |stopped| {
            Journal::for_context(&host).absorb_relayed(&seed, &stdout, stopped)
        });
        match written {
            Some(Ok(_)) => {}
            Some(Err(error)) => failed = Some(format!("{error:#}")),
            None => failed = Some("host journal write not finished".to_owned()),
        }
        if let Some(why) = failed {
            eprintln!("{DRAIN_FAILURE_PREFIX}{container} ({why})");
        }
    }

    /// The copy's journal: what the in-container writers open
    /// ([`Journal::for_context`]).
    fn journal_copy(&self) -> PathBuf {
        Journal::for_context(&self.in_container)
            .path()
            .to_path_buf()
    }

    fn seed_argv(&self, container: &str) -> Vec<String> {
        let journal = self.journal_copy();
        let part = |part: Option<&Path>| part.map(|p| p.display().to_string()).unwrap_or_default();
        vec![
            container.into(),
            "/bin/sh".into(),
            "-c".into(),
            SEED_SCRIPT.into(),
            ARG0.into(),
            part(journal.parent()),
            part(journal.file_name().map(Path::new)),
            self.seed.lines().into(),
            IDLE_MINUTES.into(),
        ]
    }

    /// Print the copy, bounded, then remove it and its directory. A missing
    /// copy is an exit 0 that prints nothing.
    fn read_back_argv(&self, container: &str) -> Vec<String> {
        let cap = MAX_JOURNAL_BYTES + 1;
        vec![
            container.into(),
            "/bin/sh".into(),
            "-c".into(),
            READ_BACK_SCRIPT.into(),
            ARG0.into(),
            self.journal_copy().display().to_string(),
            cap.to_string(),
        ]
    }
}

/// The plain file name of an absolute context-file path.
fn file_name(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    (path.is_absolute() && plain_name(name)).then_some(name)
}

/// The `LOOM_TRACE_CONTEXT_FILE=` entry a private-clone exec carries for a
/// launch that names `host` on the host: a container path, never the host's.
pub(crate) fn container_entry(host: &str) -> Option<String> {
    let name = file_name(Path::new(host))?;
    Some(format!("{CONTEXT_FILE_ENV}={CONTAINER_DIR}/{name}"))
}

#[cfg(test)]
#[path = "trace_tests.rs"]
mod tests;
