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
use std::time::Duration;

use serde_json::Value;

use super::{
    effective, exec, plain_name, reaches_host_file, repoint, write_host, Answer, PREPARE_DEADLINE,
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
const SEED_SCRIPT: &str = r#"mkdir -p -- "$1" && printf %s "$3" > "$1/$2"
status=$?
for dir in "${1%/*}"/*/; do
  dir=${dir%/}
  [ -d "$dir" ] && [ "$dir" != "$1" ] || continue
  if grep -qsaF -- "$dir/" /proc/[0-9]*/environ; then rm -f -- "$dir/.idle"
  elif [ ! -e "$dir/.idle" ]; then : > "$dir/.idle"
  elif [ -n "$(find "$dir/.idle" -mmin "$4")" ]; then rm -rf -- "$dir"
  fi
done 2>/dev/null
exit "$status""#;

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
        let in_container = Path::new(CONTAINER_DIR)
            .join(uuid::Uuid::new_v4().simple().to_string())
            .join(&name);
        repoint(args, CONTEXT_FILE_ENV, &in_container.display().to_string());
        let seed = Journal::for_context(&host)
            .relay_seed(&caller)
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
    /// journal: a failure is named on stderr and the launch goes on.
    pub(super) fn prepare(&self, container: &str, cancelled: &dyn Fn() -> bool) {
        let argv = self.seed_argv(container);
        if let Answer::Failed { why, .. } = exec(&argv, PREPARE_DEADLINE, cancelled) {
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
        let skip = cancelled();
        let written = write_host(cancelled, move |abandoned| {
            Journal::for_context(&host).absorb_relayed(&seed, &stdout, &|| skip || abandoned())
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
            format!(
                "if [ -f \"$1\" ]; then head -c {cap} -- \"$1\" && \
                 rm -f -- \"$1\" \"${{1%/*}}/.idle\" && {{ rmdir -- \"${{1%/*}}\" 2>/dev/null || :; }}; fi"
            ),
            ARG0.into(),
            self.journal_copy().display().to_string(),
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
