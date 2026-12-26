//! The lease heartbeat of one renewal loop (#16969), in the exact path and
//! format `sweep-lease-fence.sh`'s `lease_outage_heartbeat` reads (no shared
//! library, ADR-0018): one small file per cycle under the renewer state dir
//! saying when the cycle ran and whether it renewed the lease.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::super::lease_renewer::{Key, Store};
use super::LoopPlan;

/// A signalled loop never reaches its own cleanup: prune its orphan once it
/// cannot be fresh for any loop on this cadence (and never younger than a
/// day, the longest default).
const ORPHAN_MINUTES: u64 = 24 * 60;

/// The heartbeat of the renewer for one `(issue, host, sweep)`.
pub(super) struct Heartbeat {
    dir: PathBuf,
    pub(super) path: Option<PathBuf>,
    warned: bool,
}

impl Heartbeat {
    /// The renewer's heartbeat for `plan`'s exact-match identity. "Newest
    /// wins" has no key, so it has no heartbeat either.
    pub(super) fn of(plan: &LoopPlan) -> Self {
        let dir = heartbeat_dir();
        let path = (!plan.host.is_empty() && !plan.sweep_id.is_empty())
            .then(|| path_in(&dir, plan.issue, &plan.host, &plan.sweep_id));
        Self {
            dir,
            path: path.flatten(),
            warned: false,
        }
    }

    /// Remove heartbeats no live loop can still be writing: a signalled
    /// loop's orphan, older than two intervals of any loop on this cadence.
    pub(super) fn prune(&self, interval: u64) {
        let minutes = ORPHAN_MINUTES.max((2 * interval).div_ceil(60));
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let cutoff = SystemTime::now() - Duration::from_secs(minutes * 60);
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.contains(".heartbeat") {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| at <= cutoff);
            if stale {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Refresh the heartbeat for the enclosing cycle. Best-effort in every
    /// direction: nothing here may fail a cycle or end the loop. An unwritable
    /// directory is reported once per loop, through `warn`.
    pub(super) fn write(
        &mut self,
        plan: &LoopPlan,
        renewal: &str,
        detail: &str,
        warn: impl FnOnce(&str),
    ) {
        let Some(path) = &self.path else {
            return;
        };
        if std::fs::create_dir_all(&self.dir).is_err() {
            if !self.warned {
                self.warned = true;
                warn(&format!(
                    "sweep-lease-renew: no lease heartbeat for issue #{}: cannot create {}; \
                     during a forge write outage the pre-push fence will keep aborting on the \
                     stale lease (#16969)",
                    plan.issue,
                    self.dir.display()
                ));
            }
            return;
        }
        let Ok(cycle_at) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
            return;
        };
        // Write-then-rename, so the fence never reads a half-written file.
        let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
        let content = format!(
            "issue={}\nhost={}\nsweep={}\ncycle_at={}\ninterval={}\nrenewal={}\ndetail={}\n",
            plan.issue,
            plan.host,
            plan.sweep_id,
            cycle_at.as_secs(),
            plan.interval,
            renewal,
            detail
        );
        let written = std::fs::write(&tmp, content)
            .and_then(|()| std::fs::rename(&tmp, path))
            .is_ok();
        if !written {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// A loop that left by its own exits is no longer evidence of a live
    /// owner.
    pub(super) fn forget(&self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn heartbeat_dir() -> PathBuf {
    Store::from_env().dir.join("heartbeat")
}

/// The heartbeat file of the renewer for `(issue, host, sweep)`:
/// `issue-<N>-<sha256("<host>|<sweep>")[:16]>.heartbeat`.
pub(super) fn path_in(dir: &Path, issue: u64, host: &str, sweep: &str) -> Option<PathBuf> {
    let hash = hex::encode(Sha256::digest(format!("{host}|{sweep}").as_bytes()));
    Some(dir.join(format!("issue-{issue}-{}.heartbeat", &hash[..16])))
}

/// Record the terminal receipt of the loop that owned `key`: the in-process
/// form of `lease renewer terminal-receipt` the detached loop now takes.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_receipt(
    store: &Store,
    key: &Key,
    token: &str,
    reason: &str,
    seen_owner: bool,
    last_success: Option<DateTime<Utc>>,
    renewal_failed: bool,
    cwd: &Path,
) {
    super::super::lease_renewer::terminal::record(
        store,
        key,
        token,
        reason,
        seen_owner,
        last_success,
        renewal_failed,
        cwd,
    );
}
