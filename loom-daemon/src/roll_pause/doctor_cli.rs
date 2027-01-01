//! The launcher observes the actual CLI's wait status. Its invocation ID
//! pairs the two observations even if the adapter retries in the same sweep.
use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;

use serde::{Deserialize, Serialize};
use tokio::signal::unix::{signal, SignalKind};

/// Set only by a daemon dispatching a granted Doctor. The child CLI never
/// inherits it, so a nested worker cannot replace the dispatch's record.
pub const OBSERVER_ENV: &str = "LOOM_DOCTOR_CLI_OBSERVER";
const FILE: &str = "doctor-cli.json";

/// PR steps can have a live dispatch without an issue lock or resume handle.
/// The launcher's pause directory is keyed by the dispatch ID itself.
pub(crate) fn state_dir(
    root: &Path,
    id: &str,
    step: Option<crate::step_role::StepRole>,
) -> Option<std::path::PathBuf> {
    (step == Some(crate::step_role::StepRole::Doctor) && super::valid_item_id(id))
        .then(|| super::item_dir(&super::default_pause_root(root), id))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Invocation {
    pub id: uuid::Uuid,
    pub observer: u32,
    pub child: u32,
    pub status: Option<i32>,
}

impl Invocation {
    pub fn read(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()
    }

    fn save(&self, dir: &Path) {
        if let Err(e) = serde_json::to_vec(self)
            .map_err(std::io::Error::other)
            .and_then(|bytes| super::write_atomic(&dir.join(FILE), &bytes))
        {
            log::warn!("could not record Doctor CLI state: {e}");
        }
    }

    pub fn stopped_by_term(&self, dir: &Path, sent_term_while_frozen: bool) -> bool {
        Self::read(dir)
            .filter(|finished| finished.id == self.id)
            .and_then(|finished| finished.status)
            .map(ExitStatus::from_raw)
            .is_some_and(|status| {
                status.signal() == Some(libc::SIGTERM)
                    || (sent_term_while_frozen && status.code() == Some(128 + libc::SIGTERM))
            })
    }
}

/// Run inside the launch's normal scope and sandbox. Stay long enough on
/// TERM to record the child's real exit. A hard kill can lose the report,
/// in which case the grant stays spent.
pub async fn observe(
    dir: &Path,
    program: OsString,
    args: Vec<OsString>,
) -> std::io::Result<ExitStatus> {
    let mut term = signal(SignalKind::terminate())?;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .env_remove(OBSERVER_ENV)
        .spawn()?;
    let pid = child.id().expect("newly spawned child");
    let mut invocation = Invocation {
        id: uuid::Uuid::new_v4(),
        observer: std::process::id(),
        child: pid,
        status: None,
    };
    invocation.save(dir);
    let status = tokio::select! {
        status = child.wait() => status?,
        _ = term.recv() => {
            // A group TERM also reaches the CLI directly. Forward a TERM
            // addressed just to this wrapper while we still own the child.
            crate::sweep_registry::reaper::send_signal(pid, libc::SIGTERM);
            child.wait().await?
        }
    };
    invocation.status = Some(status.into_raw());
    invocation.save(dir);
    Ok(status)
}
