//! One Champion or Guide pass per fleet for an unchanged queue (#18026): the
//! role runner's side of the captain's pass ledger
//! ([`crate::fleet_dispatch::role_pass`]).
//!
//! Every host runs its own interval loops. Before one starts a pass it
//! fingerprints the queue rows that open the role's gate and asks the captain.
//! It skips the pass when a successful one already saw that fingerprint, or is
//! looking at it now ([`RoleTickOutcome::QueueUnchanged`]).
//!
//! **Fail open.** Fleet dispatch off, this host in fallback, a queue listing
//! that fails, or any call without a usable answer (an older captain answers
//! `404`; a refusal must name its reason): the pass runs, as on a single host. These calls never feed the
//! claim fallback hysteresis, so a captain without the route cannot slow
//! dispatch.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::concurrent_dispatch::{
    gate_gh_bin, queue_listing_has_work, queue_row_matches_kind, work_queue_labels,
    QUEUE_GATE_CALLER,
};
use super::{RoleInvocationRunner, RoleTickOutcome};
use crate::fleet_dispatch::client::{self, CallFacts};
use crate::fleet_dispatch::fallback::Mode;
use crate::fleet_dispatch::proto::{
    AckResponse, RolePassDoneRequest, RolePassRequest, RolePassResponse, ROLE_PASS_DONE_PATH,
    ROLE_PASS_IN_FLIGHT, ROLE_PASS_PATH, ROLE_PASS_UNCHANGED,
};
use crate::fleet_dispatch::worker;
use crate::forge_listing::RestIssue;

/// Guide's event trigger also watches this backlog (#10816), which is not one
/// of its gate queues: its issue numbers are part of Guide's fingerprint.
const GUIDE_BACKLOG_LABEL: &str = "loom:curated";

/// Whether `role`'s pass is made once per fleet. Judge and Doctor act on
/// items, which the assignment table already arbitrates.
#[must_use]
pub fn is_fleet_pass_role(role: &str) -> bool {
    matches!(role, "champion" | "guide")
}

/// Why the fleet made this host's pass unnecessary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassSkip {
    /// A successful pass already saw this queue.
    Completed,
    /// Another host is making a pass of this queue.
    InFlight,
}

impl PassSkip {
    /// The skip's telemetry and tick-ring detail.
    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Completed => "queue-unchanged",
            Self::InFlight => "queue-pass-in-flight",
        }
    }
}

/// The arbiter's answer for one pass.
pub enum PassClaim {
    /// Make the pass; report it through the ticket, when there is one.
    Run(Option<PassTicket>),
    /// Do not make it.
    Skip(PassSkip),
}

/// A granted pass. [`Self::finish`] reports how it ended; a ticket dropped
/// without it (a panic) reports a failure.
pub struct PassTicket {
    url: String,
    done: RolePassDoneRequest,
}

impl PassTicket {
    /// Report the pass: only a successful one stands for its queue.
    pub fn finish(mut self, ok: bool) {
        self.done.ok = ok;
    }
}

impl Drop for PassTicket {
    fn drop(&mut self) {
        let started = Instant::now();
        let answer =
            client::post_blocking::<_, AckResponse>(&self.url, ROLE_PASS_DONE_PATH, &self.done);
        let mut facts = call_facts(ROLE_PASS_DONE_PATH, &self.done.repo, started.elapsed());
        match answer {
            Ok(ack) => {
                facts.status = Some(200);
                facts.result = client::RESULT_OK;
                facts.server_epoch = Some(ack.server_epoch);
            }
            Err(e) => {
                facts.status = e.status();
                facts.result = client::RESULT_ERROR;
                facts.reason = Some(e.token().to_string());
                log::info!(
                    "role_runner: the captain did not take the end of the {} pass of {} ({e}); \
                     its in-flight entry expires (#18026)",
                    self.done.role,
                    self.done.repo
                );
            }
        }
        client::record(&facts);
    }
}

fn call_facts(endpoint: &'static str, repo: &str, latency: Duration) -> CallFacts {
    CallFacts {
        endpoint,
        repo: Some(repo.to_string()),
        latency,
        ..CallFacts::default()
    }
}

/// Ask the captain at `url` for the pass. Any failure runs it (module docs).
#[must_use]
pub fn begin_at(url: &str, request: RolePassRequest) -> PassClaim {
    let started = Instant::now();
    let answer = client::post_blocking::<_, RolePassResponse>(url, ROLE_PASS_PATH, &request);
    let mut facts = call_facts(ROLE_PASS_PATH, &request.repo, started.elapsed());
    let claim = match answer {
        Ok(answer) => {
            facts.status = Some(200);
            facts.server_epoch = Some(answer.server_epoch);
            facts.reason.clone_from(&answer.reason);
            facts.held_by.clone_from(&answer.held_by);
            facts.retry_after_s = answer.retry_after_s;
            let skip = match answer.reason.as_deref() {
                Some(ROLE_PASS_IN_FLIGHT) => Some(PassSkip::InFlight),
                Some(ROLE_PASS_UNCHANGED) => Some(PassSkip::Completed),
                _ => None,
            };
            if answer.granted {
                facts.result = client::RESULT_GRANTED;
                PassClaim::Run(Some(PassTicket {
                    url: url.to_string(),
                    done: RolePassDoneRequest {
                        host_id: request.host_id,
                        repo: request.repo,
                        role: request.role,
                        fingerprint: request.fingerprint,
                        ok: false,
                    },
                }))
            } else if let Some(skip) = skip {
                facts.result = client::RESULT_REFUSED;
                log::debug!(
                    "role_runner: {} pass of {} skipped — {} on {} (#18026)",
                    request.role,
                    request.repo,
                    skip.detail(),
                    answer.held_by.as_deref().unwrap_or("another host")
                );
                PassClaim::Skip(skip)
            } else {
                facts.result = client::RESULT_ERROR;
                log::debug!(
                    "role_runner: the captain refused the {} pass of {} with no known reason; \
                     running it (fail open, #18026)",
                    request.role,
                    request.repo
                );
                PassClaim::Run(None)
            }
        }
        Err(e) => {
            facts.status = e.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(e.token().to_string());
            log::debug!(
                "role_runner: the captain did not answer for the {} pass of {} ({e}); running it \
                 (fail open, #18026)",
                request.role,
                request.repo
            );
            PassClaim::Run(None)
        }
    };
    client::record(&facts);
    claim
}

/// A digest of the rows that open `role`'s gate: each one's number,
/// `updated_at` (which a new head, comment or label moves) and labels, plus
/// the numbers of `backlog`. Rows that open no gate are left out, so a
/// mergeable PR entering `loom:pr` (a step's work) does not rerun the pass.
#[must_use]
pub fn queue_fingerprint(
    role: &str,
    listings: &[(&str, Vec<RestIssue>)],
    backlog: &[u32],
) -> String {
    let mut rows: BTreeMap<u32, String> = BTreeMap::new();
    for (label, list) in listings {
        for row in list {
            if !queue_row_matches_kind(label, row)
                || !queue_listing_has_work(role, label, std::slice::from_ref(row))
            {
                continue;
            }
            let mut labels = row.labels.clone();
            labels.sort_unstable();
            // Hosts may read one instant in two spellings.
            let updated = row.updated_at.as_deref().unwrap_or("");
            let updated = chrono::DateTime::parse_from_rfc3339(updated)
                .map_or_else(|_| updated.to_string(), |t| t.timestamp().to_string());
            rows.insert(row.number, format!("{updated}\t{}", labels.join(",")));
        }
    }
    let mut hasher = Sha256::new();
    for (number, row) in &rows {
        hasher.update(format!("{number}\t{row}\n"));
    }
    let mut backlog = backlog.to_vec();
    backlog.sort_unstable();
    backlog.dedup();
    hasher.update(format!("backlog {backlog:?}"));
    hex::encode(hasher.finalize())
}

/// [`queue_fingerprint`] of `root`'s queues, through the same ETag cache as
/// the gate, so an unchanged queue costs free `304`s. `None` when any listing
/// fails.
fn read_queue_fingerprint(root: &Path, role: &str) -> Option<String> {
    let gh = gate_gh_bin();
    let list = |label: &str| {
        crate::forge_listing::list_issues_cached_all_as(
            QUEUE_GATE_CALLER,
            &gh,
            Some(root),
            None,
            label,
            "open",
        )
        .map_err(|e| {
            log::debug!(
                "role_runner: {role} queue fingerprint for {} failed on {label} ({e})",
                root.display()
            );
        })
        .ok()
    };
    let mut listings = Vec::new();
    for label in work_queue_labels(role)? {
        listings.push((*label, list(label)?));
    }
    let backlog: Vec<u32> = if role == "guide" {
        list(GUIDE_BACKLOG_LABEL)?
            .iter()
            .filter(|r| !r.is_pull_request)
            .map(|r| r.number)
            .collect()
    } else {
        Vec::new()
    };
    Some(queue_fingerprint(role, &listings, &backlog))
}

/// Asks whether `(root, role)` should make its pass.
pub type PassArbiter = Arc<dyn Fn(&Path, &'static str) -> PassClaim + Send + Sync>;

/// Every pass runs: the single-host behaviour.
#[must_use]
pub fn no_arbiter() -> PassArbiter {
    Arc::new(|_, _| PassClaim::Run(None))
}

/// The arbiter of `host`, asking the captain `endpoint` names (`None`: run)
/// about the queue `fingerprint` reads (`None`: run).
#[must_use]
pub fn arbiter(
    host: String,
    endpoint: impl Fn(&Path) -> Option<String> + Send + Sync + 'static,
    fingerprint: impl Fn(&Path, &str) -> Option<String> + Send + Sync + 'static,
) -> PassArbiter {
    Arc::new(move |root, role| {
        if !is_fleet_pass_role(role) {
            return PassClaim::Run(None);
        }
        let Some(url) = endpoint(root) else {
            return PassClaim::Run(None);
        };
        let Some(fingerprint) = fingerprint(root, role) else {
            return PassClaim::Run(None);
        };
        begin_at(
            &url,
            RolePassRequest {
                host_id: host.clone(),
                repo: worker::repo_of(root),
                role: role.to_string(),
                fingerprint,
            },
        )
    })
}

/// The production arbiter: this host's captain, unless fleet dispatch is off
/// or in fallback.
#[must_use]
pub fn fleet_arbiter() -> PassArbiter {
    arbiter(
        crate::host_identity::host_identity(),
        |root| worker::host_endpoint(root).filter(|_| worker::mode() != Mode::Fallback),
        read_queue_fingerprint,
    )
}

/// The idle-edge run (#4364) behind `arbiter`: a skipped tick still runs
/// Champion's ratification discovery and writes its `role_tick.outcome`.
pub(super) fn idle_tick<R: RoleInvocationRunner + ?Sized>(
    arbiter: &PassArbiter,
    runner: &mut R,
    root: &Path,
    role: &'static str,
    prompt: &str,
    interval: Duration,
) -> RoleTickOutcome {
    match arbiter(root, role) {
        PassClaim::Run(ticket) => {
            let outcome = super::run_idle_invocation(runner, root, role, prompt, interval);
            if let Some(ticket) = ticket {
                ticket.finish(outcome.is_success());
            }
            outcome
        }
        PassClaim::Skip(skip) => {
            let started_at = super::begin_role_tick();
            if role == "champion" {
                super::ratification_lane::tick_for_root(root, runner);
            }
            let outcome = RoleTickOutcome::QueueUnchanged(skip);
            crate::role_tick_telemetry::emit_for_tick(root, role, started_at, &outcome, None);
            outcome
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "tests/fleet_pass.rs"]
pub(super) mod tests;
