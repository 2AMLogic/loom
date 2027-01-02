//! Fleet dispatch, Phase 1 (#12447): the captain is the claim arbiter.
//!
//! A worker in fleet mode asks the captain before its forge pre-claim
//! ("may I claim this item I drew?"). A refusal is a free pass with zero
//! forge calls; a grant runs today's lease path unchanged, and the forge
//! lease stays the only ownership record. The design is
//! `docs/design/fleet-captain-dispatch.md`.
//!
//! - [`proto`]: the wire contract, shared by the server and the client.
//! - [`client`]: the worker's HTTP client and its `loom.fleet_dispatch.call`
//!   span (#12450).
//! - [`backoff`]: when a worker asks the captain for work: capacity-driven,
//!   with capped jittered backoff on empty answers, pure (#12817).
//! - [`fallback`]: the worker's fail-open hysteresis, pure (#12450).
//! - [`filing_slot`]: the captain's fleet-wide issue-filing slot, pure
//!   (#13918); [`filing`]: the worker's side of it.
//! - [`no_verdict`]: the captain's durable ledger of Judge passes that ended
//!   without a verdict, which the per-head bound counts (#18047);
//!   [`no_verdict_client`]: the worker's side of it.
//! - [`write_hold`]: the captain's fleet-wide hold on content-creating
//!   writes after a GitHub content-creation block, pure (#17575): the
//!   first host refused reports it, every host's claim waits until it
//!   lifts, and one probe write ends it.
//! - [`write_budget`]: the captain's content-creation budget per writer
//!   identity, pure on an injected monotonic clock (#17578): the token
//!   bucket that bounds the fleet's content writes at the store's rate —
//!   sized above a replay workload for an ordinary hour, or off (#17602) —
//!   proposals waiting before verdicts.
//! - [`write_gate`]: the one gate a content-creating permit passes: the
//!   hold, then the budget (#17578).
//! - [`write_permit`]: the worker's side of it: a direct content-creating
//!   write asks the captain for its permit.
//! - [`key_marks`]: the captain's exchange of scoped API-key observations,
//!   pure on an injected wall clock (#16596): where a host publishes a
//!   shared key's exhaustion or rate limit and its recovery, and where the
//!   next host reads them before choosing a key.
//! - [`role_pass`]: the captain's ledger of fleet-wide role passes, so an
//!   unchanged queue gets one Champion or Guide pass, not one per host, pure
//!   (#18026); [`crate::role_runner::fleet_pass`]: the worker's side of it.
//! - [`worker`]: the worker's claim, refuse, release and heartbeat, behind
//!   the per-host `fleetDispatch.enabled` flag (#12450).
//! - [`table`]: the soft assignment table and its policy, pure, on an
//!   injected monotonic clock.
//! - [`identity`]: remote address → tailnet node (LocalAPI `whois`).
//! - [`request`]: the worker's capacity-driven request loop (#12817).
//! - [`roster`]: tailnet node → fleet `host_id`, and each host's cap, from the
//!   fleet store's `fleet.json`.
//! - [`queue`]: the fleet queue, classified from the mirror's worklist, with
//!   refresh and tombstones, pure (#12816).
//! - [`server`]: `loom-daemon fleet-dispatch serve`.
//! - [`telemetry`]: the `loom.fleet_dispatch.call` span and the captain's
//!   counters.

pub mod backoff;
pub mod client;
pub mod fallback;
pub mod filing;
pub mod filing_slot;
pub mod identity;
pub mod key_marks;
pub mod no_verdict;
pub mod no_verdict_client;
pub mod proto;
pub mod queue;
pub mod request;
pub mod role_pass;
pub mod roster;
pub mod server;
pub mod table;
pub mod telemetry;
#[cfg(test)]
pub(crate) mod test_server;
pub mod tokens_refresh;
pub mod worker;
pub mod write_budget;
pub mod write_gate;
pub mod write_hold;
pub mod write_permit;

/// A fresh server epoch: changes on every start, so a worker can tell its
/// table entries were rebuilt.
#[must_use]
pub fn new_epoch() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
