//! The fleet-dispatch wire contract (Phase 1 of #12447), shared by the captain
//! server (#12449) and the worker client (#12450).
//!
//! HTTP/1.1 JSON over the tailnet. Every endpoint is `POST` with a JSON body,
//! and **every response carries `server_epoch`**, which changes on each
//! server start, so a worker can tell its table entries were rebuilt.
//!
//! | Endpoint | Request | Response |
//! |---|---|---|
//! | [`HEARTBEAT_PATH`] | [`HeartbeatRequest`] | [`HeartbeatResponse`] |
//! | [`CLAIM_PATH`] | [`ClaimRequest`] | [`ClaimResponse`] |
//! | [`REFUSE_PATH`] | [`RefuseRequest`] | [`AckResponse`] |
//! | [`RELEASE_PATH`] | [`ReleaseRequest`] | [`AckResponse`] |
//! | [`NEXT_PATH`] | [`NextRequest`] | [`NextResponse`] |
//! | [`PARK_ENDED_PATH`] | [`ParkEndedRequest`] | [`AckResponse`] |
//! | [`FILING_LOCK_PATH`] | [`FilingLockRequest`] | [`FilingLockResponse`] |
//! | [`FILING_UNLOCK_PATH`] | [`FilingUnlockRequest`] | [`AckResponse`] |
//! | [`TOKENS_REFRESH_PATH`] | [`TokensRefreshRequest`] | [`TokensRefreshResponse`] |
//! | [`KEY_MARKS_PATH`] | [`KeyMarksRequest`] | [`KeyMarksResponse`] |
//! | [`KEY_MARKS_READ_PATH`] | [`KeyMarksReadRequest`] | [`KeyMarksReadResponse`] |
//! | [`WRITE_PERMIT_PATH`] | [`WritePermitRequest`] | [`WritePermitResponse`] |
//! | [`ROLE_PASS_PATH`] | [`RolePassRequest`] | [`RolePassResponse`] |
//! | [`ROLE_PASS_DONE_PATH`] | [`RolePassDoneRequest`] | [`AckResponse`] |
//! | [`HELD_PATH`] | [`HeldRequest`] | [`HeldResponse`] |
//!
//! A `claim` refusal is an **answer** (HTTP 200, `granted: false`), never a
//! failure. Non-200 statuses carry an [`ErrorResponse`]: `400` malformed,
//! `403` caller not in the roster or `host_id` not the caller's, `404`/`405`
//! wrong route, `411`/`413` body length, `503` identity backend unavailable.
//!
//! A `refuse` whose token is `content_creation_blocked` (#17575) also arms
//! the captain's fleet-wide hold on content-creating writes
//! ([`super::write_hold`]): every host's claim is then refused
//! [`RefusalReason::WriteHeld`] until the hold ends and one probe write
//! lands.
//!
//! A content-creating write that stays direct asks the captain for a permit
//! first (#17578): `/v1/write-permit` names its writer identity and its
//! class, and the captain answers `granted: true`, or `granted: false` with
//! `write_held` (the hold stands) or `write_queued` (the identity's budget
//! has no permit free) and `retry_after_s`. A claim takes its lease
//! comment's permit through the same gate, so a claim can be refused
//! [`RefusalReason::WriteQueued`] the same way.
//!
//! A claim that can start without its lease comment (#17576, the operator's
//! `defer-write` ruling: a merge, a review or a fix — [`defers_lease`]) asks
//! with `defer_lease`, and when that gate would refuse it the captain grants
//! it anyway with `lease_deferred`: no permit spent, no write made. The
//! worker writes the comment afterwards, through the gate a direct write
//! passes. `next` offers such steps the same way while the gate stands.
//!
//! Readers are tolerant: unknown fields are ignored, so a later phase can add
//! fields without breaking an older peer. `step` travels as the step wire
//! name ([`crate::step_role::StepRole::as_str`]) in a plain string so a live
//! entry from a newer worker cannot poison a whole heartbeat.
//!
//! The heartbeat, the work request and the claim each also carry the
//! captain's [`BurstState`](BurstState) (`burst`, #17558) while a burst is
//! running, and omit it otherwise: a crew daemon's overlay follows the latest
//! answer, so it never depends on there having been a claim for a target.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use crate::step_dispatch::input_fingerprint::InputFingerprint;

/// `POST` path of the heartbeat.
pub const HEARTBEAT_PATH: &str = "/v1/heartbeat";
/// `POST` path of a claim.
pub const CLAIM_PATH: &str = "/v1/claim";
/// `POST` path of a refuse.
pub const REFUSE_PATH: &str = "/v1/refuse";
/// `POST` path of a release.
pub const RELEASE_PATH: &str = "/v1/release";

/// `POST` path of a work request (#12817).
pub const NEXT_PATH: &str = "/v1/next";

/// `POST` path of a park-ended notice (#13919).
pub const PARK_ENDED_PATH: &str = "/v1/park_ended";

/// `POST` path of an issue-filing lock request (#13918).
pub const FILING_LOCK_PATH: &str = "/v1/filing-lock";

/// `POST` path of an issue-filing unlock (#13918).
pub const FILING_UNLOCK_PATH: &str = "/v1/filing-unlock";

/// `POST` path of an on-demand token-pool probe (#13943, part 3 of #13893):
/// `loom-daemon tokens refresh --fleet`.
pub const TOKENS_REFRESH_PATH: &str = "/v1/tokens-refresh";

/// `POST` path of a scoped API-key observation report (#16596, part of
/// #16563): a host publishes what it saw of a pooled key.
pub const KEY_MARKS_PATH: &str = "/v1/key-marks";

/// `POST` path of an on-demand read of the fleet's API-key observations
/// (#16596): what every host reported, for a host about to choose a key.
pub const KEY_MARKS_READ_PATH: &str = "/v1/key-marks-read";

/// `POST` path of a content-creating write's permit request (#17578).
pub const WRITE_PERMIT_PATH: &str = "/v1/write-permit";

/// `POST` path a host asks before a fleet-wide role pass (#18026).
pub const ROLE_PASS_PATH: &str = "/v1/role-pass";

/// `POST` path a host reports that pass's end on (#18026).
pub const ROLE_PASS_DONE_PATH: &str = "/v1/role-pass-done";

/// `POST` path of a read of the captain's record for one item (#18047).
pub const HELD_PATH: &str = "/v1/held";

/// Every path.
pub const PATHS: [&str; 15] = [
    HEARTBEAT_PATH,
    CLAIM_PATH,
    REFUSE_PATH,
    RELEASE_PATH,
    NEXT_PATH,
    PARK_ENDED_PATH,
    FILING_LOCK_PATH,
    FILING_UNLOCK_PATH,
    TOKENS_REFRESH_PATH,
    KEY_MARKS_PATH,
    KEY_MARKS_READ_PATH,
    WRITE_PERMIT_PATH,
    ROLE_PASS_PATH,
    ROLE_PASS_DONE_PATH,
    HELD_PATH,
];

/// A reader's question to the captain (#18047): who does its record hold
/// for `(repo, item)`? The first reader of the assignment table in place of
/// a lease comment. It changes nothing: no row is granted, renewed or
/// ended, and it is not gated on the start-up grace window, since a reader
/// must get an answer — [`HeldResponse::grace`] says the answer may be
/// incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldRequest {
    pub host_id: String,
    pub repo: String,
    pub item: u64,
}

/// The state of the row the captain holds for an item ([`HeldResponse`]):
/// the table's own row states, by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeldState {
    /// Granted to a host, not yet seen in its live set.
    Granted,
    /// In its host's live set, renewed by its heartbeats.
    Live,
    /// Someone outside fleet mode won the forge order; held for the forge
    /// lease TTL, for no host.
    Held,
    /// Released by its host for a relaunch once its refused key is free.
    Relaunch,
}

/// What the captain's record says about `(repo, item)` (#18047). `held` is
/// true whenever a row stands, whatever its state: for a reader deciding
/// whether somebody works the item, every row says yes. The fields name the
/// row when there is one; `grace` is true while the captain is still
/// rebuilding its table after a start, so a `held` of `false` may only
/// mean "not heard yet".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldResponse {
    pub server_epoch: String,
    #[serde(default)]
    pub held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<HeldState>,
    #[serde(default)]
    pub grace: bool,
    /// #18065: the row is the whole claim: no lease comment backs it, so a
    /// claimant that reads only the forge cannot see it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record_only: bool,
    /// #18065: no row stands, and the last record-only row on the item ended
    /// this many seconds ago, however it ended. It is to a claim with no
    /// comment what a released or expired lease record is to one with: a
    /// claim label applied before that end is a leftover. Absent after a
    /// captain restart, and once a later grant of the item replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_only_ended_s: Option<u64>,
}

impl HeldResponse {
    /// The answer for no row, under `epoch`, with the grace flag `grace`.
    #[must_use]
    pub fn free(epoch: impl Into<String>, grace: bool) -> Self {
        Self {
            server_epoch: epoch.into(),
            held: false,
            host: None,
            step: None,
            assignment_id: None,
            state: None,
            grace,
            record_only: false,
            record_only_ended_s: None,
        }
    }
}

/// The `refuse` reason that holds the item for the forge lease TTL: someone
/// outside fleet mode won the forge order. Every other reason drops the row.
pub const REFUSE_CLAIM_LOST: &str = "claim_lost";

/// The `refuse` reasons the captain counts by name (spec §5.4): the worker's
/// existing refusal tokens. Any other token is counted as `other`, so a
/// worker cannot grow the refusals metric's label set.
pub const REFUSE_REASONS: &[&str] = &[
    REFUSE_CLAIM_LOST,
    "already_closed",
    "already_landed",
    "claimed",
    "head_moved",
    "peer_active",
    "backstop_hold",
    "claim_unverified",
    crate::step_dispatch::doctor_grant::REASON_UNVERIFIED,
    crate::step_dispatch::doctor_grant::REASON_CONSUMED,
    crate::step_dispatch::doctor_grant::REASON_STALE,
    crate::step_dispatch::doctor_grant::REASON_GONE,
    crate::step_dispatch::doctor_grant::REASON_ROUTING,
    "writer_rate_limited",
    // #17575: GitHub refused the lease comment as content creation; the
    // captain holds every host's claim on it.
    crate::writer_limit::CONTENT_BLOCK_OUTCOME,
    "roll_paused",
    "spawn_failed",
    "label_flip_failed",
    "workspace_commands_missing",
    crate::sweep_registry::step_spawn::UNRESOLVED,
    "install_incompatible",
    "token_selection_failed",
    "no_token_pool",
    "pool_exhausted",
    "runtime_rejected",
    "runtime_excluded",
    "model_runtime_mismatch",
    "admission_refused",
    // `step_spawn::give_back` substitutes this for the step's own reason when
    // the local draw could not reserve a seat (#14512).
    crate::session_exec::refusal::SEAT_BUSY_REASON,
    // A Judge step refused at spawn for CI still running at its head
    // (#15972): a wait, like `backstop_hold`, not a fault.
    crate::sweep_registry::step_spawn::CI_PENDING_REASON,
    // A Champion merge step refused at spawn because the only sessions left
    // for it cannot reach the status broker its target requires (#16588): a
    // placement miss, like an exhausted seat, not a fault of the item.
    crate::forge_merge_queue::status_route::BROKER_UNAVAILABLE_REASON,
    // The same miss for a protected merge, whose revert watch only a host
    // checkout can register (#16710).
    crate::main_ci_watch::placement::HOST_CHECKOUT_REQUIRED_REASON,
    // A Builder draw escalated to Codex that no Codex seat could serve
    // (#16802): a wait for headroom, not a fault of the item.
    crate::step_dispatch::glm_escalation::WAIT_REASON,
];

#[cfg(test)]
mod refuse_reason_tests {
    use super::REFUSE_REASONS;
    use std::collections::BTreeSet;

    /// Every `StepRefusal::new("<token>", …)` literal in `src`.
    fn tokens(src: &str) -> impl Iterator<Item = String> + '_ {
        src.split("StepRefusal::new(").skip(1).filter_map(|rest| {
            let rest = rest.trim_start().strip_prefix('"')?;
            Some(rest.split('"').next()?.to_string())
        })
    }

    /// The worker client sends `StepRefusal::reason` on `/v1/refuse`
    /// (`step_spawn::give_back`), so every literal it is built with must be
    /// counted by name, not as `other`.
    #[test]
    fn every_client_refusal_token_is_a_refuse_reason() {
        let sources = [
            include_str!("../sweep_registry/step_spawn.rs"),
            include_str!("../sweep_registry/step_spawn/lease.rs"),
            include_str!("../sweep_registry/step_spawn/unlocked.rs"),
        ];
        let emitted: BTreeSet<String> = sources.iter().flat_map(|s| tokens(s)).collect();
        assert!(emitted.len() >= 10, "the scan found too few tokens: {emitted:?}");
        // `give_back` also substitutes a shared constant for the literal, which
        // the scan above cannot see (#14512).
        assert!(
            sources[0].contains("crate::session_exec::refusal::SEAT_BUSY_REASON"),
            "give_back no longer substitutes SEAT_BUSY_REASON; update this guard"
        );
        let mut emitted = emitted;
        emitted.insert(crate::session_exec::refusal::SEAT_BUSY_REASON.to_string());
        let counted: BTreeSet<String> = REFUSE_REASONS.iter().map(|r| (*r).to_string()).collect();
        let missing: Vec<_> = emitted.difference(&counted).collect();
        assert!(
            missing.is_empty(),
            "client refusal tokens missing from REFUSE_REASONS: {missing:?}"
        );
    }
}

/// One step the host runs, granted or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStep {
    /// `owner/name`.
    pub repo: String,
    /// The issue or PR number the step acts on.
    pub item: u64,
    /// The step wire name (`builder`, `judge`, `champion_merge`, …).
    pub step: String,
    /// Present only for a step the captain granted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<String>,
    /// When the step started on the worker (its registry entry's
    /// `started_at`, #12873). Additive: an older worker omits it and reads
    /// as `None`; an older captain ignores it. The captain's
    /// `loom.fleet_dispatch.oldest_live_age_sec` reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// #18065: the step runs on the captain's record alone, with no lease
    /// comment. Read from the step's own record on disk, so a restarted
    /// daemon still says it and a restarted captain rebuilds the row as
    /// one. Absent from an older worker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record_only: bool,
}

/// The captain's burst state, riding each of its answers (#17558): which
/// interval is running, its absolute deadline and the store's overlay. See
/// [`crate::fleet_burst::overlay`] for what a crew daemon does with it.
pub type BurstState = crate::fleet_burst::overlay::BurstState;

/// `POST /v1/heartbeat`: the host's live set, free slots and runnable roles.
/// Sent every 30 s; the server rebuilds its table from these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub host_id: String,
    /// Every step the host runs, including ones the captain never granted.
    pub live: Vec<LiveStep>,
    /// The worker's own count of free slots.
    pub free_slots: u32,
    /// Roles the host can run now (pool, brake and back-off already applied).
    pub roles_ok: Vec<String>,
    /// This worker's live Codex account-wide holds, reported upward so the
    /// captain can republish them fleet-wide (#15091): a host that learned an
    /// exhaustion tells the fleet, so a freshly seated host stops paying the
    /// failed-dispatch cost the fleet already paid. Absent on an old worker
    /// and ignored by an old captain — both mixed-version sides keep today's
    /// behaviour. No credential material; exactly the account-wide fields
    /// `account-health.json` already holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_holds: Option<Vec<crate::tokens_pool::health::CodexAccountHold>>,
    /// Plan-headroom observations this worker holds (#16472), so a release
    /// learned here (the session watch's live seat reading, or a manual
    /// `accounts check --live --ranking`) reaches the captain's workspaces
    /// and every other worker the way an exhaustion does. Evidence keyed by
    /// account and the original observation time; the receiver clears a
    /// plan-exhaustion hold only for a strictly newer measurement. Absent on
    /// an old worker (an old captain ignores it); holds ride unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_releases: Option<Vec<crate::tokens_pool::health::CodexQuotaRelease>>,
}

/// The heartbeat's answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub server_epoch: String,
    /// `true` while the server is in its start-up grace window and refuses
    /// claims with [`RefusalReason::Grace`].
    pub grace: bool,
    /// The captain's token-pool probe snapshot (#13942, part 2 of #13893):
    /// every account's `{status, util_5h, limit_reset}` at one probe instant,
    /// so fleet workers converge on the captain's evidence within one
    /// heartbeat. Absent on an old captain (or one with no readable
    /// `.ranking`) and ignored by an old worker — both mixed-version sides
    /// keep today's behaviour. No token material, exactly the fields
    /// `.ranking` already holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_probe: Option<crate::tokens_pool::fleet_probe::TokenProbeSnapshot>,
    /// The fleet's Codex account-wide holds (#15091): the captain's own plus
    /// every worker's latest report, later deadlines winning, expired pruned.
    /// A worker merges them into its `account-health.json` under a
    /// never-narrows rule, so a hold learned on any host blocks the account
    /// fleet-wide within one heartbeat. Absent on an old captain (or when no
    /// hold is live) and ignored by an old worker. No credential material.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_holds: Option<Vec<crate::tokens_pool::health::CodexAccountHold>>,
    /// The fleet's plan-headroom observations (#16472): the captain's own plus
    /// every worker's, newest per account, with the original observation
    /// time preserved. A worker applies them before merging `codex_holds`;
    /// holds the evidence supersedes are omitted. Absent on an old captain
    /// and ignored by an old worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_releases: Option<Vec<crate::tokens_pool::health::CodexQuotaRelease>>,
    /// The captain's burst state (#17558): the overlay a crew daemon lays over
    /// its per-repo fleet tier while the interval runs, until `until`. `None`
    /// with no burst running, and on a captain from before #17558; a worker
    /// from before it ignores the field. An answer that carries `None` ends
    /// any overlay the worker had in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst: Option<BurstState>,
}

/// Whether `step`'s claim may start without its lease comment (#17576): a
/// merge (`champion_merge`), a review (`judge`) or a fix (`doctor`), the
/// three the operator's `defer-write` ruling of 2026-12-22 names. Not a
/// Builder's: its label flip is idempotent, so the lease comment's forge
/// order is its only cross-host mutex, and the step must not start without
/// it. Not Curator's or a promotion's either: the ruling names three.
#[must_use]
pub fn defers_lease(step: &str) -> bool {
    const JUDGE: &str = crate::step_role::StepRole::Judge.as_str();
    const DOCTOR: &str = crate::step_role::StepRole::Doctor.as_str();
    const MERGE: &str = crate::step_role::StepRole::ChampionMerge.as_str();
    matches!(step, JUDGE | DOCTOR | MERGE)
}

/// Whether `step`'s claim may run on the captain's record alone, with no
/// lease comment at all (#18065): a Curator's or a promotion's. Their lease
/// comments carry no review record, and few readers follow them. Every other
/// step keeps its comment. Disjoint from [`defers_lease`], which only delays
/// one.
#[must_use]
pub fn record_only_step(step: &str) -> bool {
    const CURATOR: &str = crate::step_role::StepRole::Curator.as_str();
    const PROMOTE: &str = crate::step_role::StepRole::ChampionPromote.as_str();
    matches!(step, CURATOR | PROMOTE)
}

/// `POST /v1/claim`: "may I claim this item I drew?"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub host_id: String,
    pub repo: String,
    pub item: u64,
    pub step: String,
    /// #17576: this worker starts the step on the grant alone when the write
    /// gate would refuse the claim, and writes the lease comment afterwards
    /// through [`WRITE_PERMIT_PATH`]. Sent only for a step [`defers_lease`]
    /// names. Absent from an older worker and from a step that must hold its
    /// lease comment before it starts; an older captain ignores it and gates
    /// the claim as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_lease: Option<bool>,
    /// The inputs the draw sees for the item now (#16722). Absent from an
    /// older worker, and for a step not compared by input; the captain then
    /// decides by time alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<InputFingerprint>,
    /// The step kind (a [`crate::work_finder::step_item::Step`] wire name,
    /// e.g. `champion_hold_reevaluate`): `step` carries only the launch role,
    /// which several kinds share (#16722).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// This worker's daemon version (`MAJOR.MINOR.PATCH`, #17966): a
    /// no-progress hold a worker caused ends for a daemon newer than the one
    /// whose release armed it. Absent from an older worker, and sent as
    /// nothing the captain can order (a dev build, say); the claim is then
    /// decided by time alone. An older captain ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,
    /// #18065: this worker runs the claim on the captain's record alone and
    /// creates no lease comment. Sent only for a step [`record_only_step`]
    /// names, with `fleetDispatch.recordOnlyClaims` on. The captain grants
    /// it that way only when asked, so an older worker, which never asks,
    /// keeps writing its comment; an older captain ignores the field and
    /// grants as before, which the worker reads from the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_only: Option<bool>,
}

/// Why a claim was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// Another live assignment holds the `(repo, item)`, or another host
    /// holds the repo's Champion merge step.
    Held,
    /// The server is in its start-up grace window.
    Grace,
    /// The host does not fit the item, or the step's role is not in its
    /// `roles_ok`.
    NotEligible,
    /// The host is at its cap.
    Cap,
    /// A no-progress hold on the `(repo, item, step)` (#12541), as opposed
    /// to [`Self::Held`], another host's live claim (#12551). A worker
    /// that predates it reads it as [`Self::Other`] and still refuses.
    Cooldown,
    /// The item's inputs are unchanged since the last run of the same kind
    /// that made no progress (#16722): the hold stands, and climbs a rung if
    /// it had ended. A worker that predates it reads it as [`Self::Other`]
    /// and still refuses.
    Unchanged,
    /// The fleet-wide hold on content-creating writes stands (#17575): a
    /// host saw GitHub's content-creation block, so every claim that would
    /// begin with a lease comment waits, whoever asks. `retry_after_s` is the
    /// hold's remaining time (or the short wait while the one probe write is
    /// in flight). A worker that predates it reads it as [`Self::Other`]
    /// and still refuses.
    WriteHeld,
    /// The writer identity's content-creation budget has no permit free
    /// (#17578): a claim begins with a lease comment, so it waits for one
    /// like any direct write. `retry_after_s` is when a permit will be. A
    /// worker that predates it reads it as [`Self::Other`] and still
    /// refuses.
    WriteQueued,
    /// A reason this build does not know (a newer server). Never sent by
    /// this server.
    #[serde(other)]
    Other,
}

impl RefusalReason {
    /// The wire token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Grace => "grace",
            Self::NotEligible => "not_eligible",
            Self::Cap => "cap",
            Self::Cooldown => "cooldown",
            Self::Unchanged => "unchanged",
            Self::WriteHeld => "write_held",
            Self::WriteQueued => "write_queued",
            Self::Other => "other",
        }
    }
}

/// The claim's answer: `{granted: true, assignment_id, ttl_s}` or
/// `{granted: false, reason, held_by?, retry_after_s}`, both with
/// `server_epoch`. One struct with optional halves, so a reader needs no
/// tagged-union support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimResponse {
    pub server_epoch: String,
    pub granted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<String>,
    /// Seconds the grant lives without a heartbeat renewing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RefusalReason>,
    /// The host holding the item, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_by: Option<String>,
    /// Seconds before asking about this item again is worthwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    /// The step kind recorded on the no-progress hold behind the refusal
    /// ([`ReleaseRequest::kind`]), so the worker can say which step armed it
    /// (#17408). Absent for any other answer, for a hold that recorded none,
    /// and from an older captain; an older worker ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_kind: Option<String>,
    /// The daemon that released a worker-caused hold, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_daemon_version: Option<String>,
    /// Count of earlier grants of this `(repo, item, step)`, set on a grant
    /// that follows one (#12875). Absent on a first grant and for older
    /// captains; older workers ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// The assignment this grant replaces (#12875).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_assignment_id: Option<String>,
    /// How that assignment ended: `released`, `expired` or `host_lost`
    /// (#12875).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_end: Option<String>,
    /// The captain's burst state (#17558), as on [`HeartbeatResponse::burst`]:
    /// every answer says, so a worker's overlay follows the latest one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst: Option<BurstState>,
    /// #17576: the grant deferred its lease comment. The write gate stood, so
    /// the claim spent no permit and made no write: the step starts on this
    /// grant, and the worker writes the comment afterwards through the gate.
    /// Absent on every other answer and from an older captain.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lease_deferred: bool,
    /// #18065: the grant is the whole claim: no lease comment is written for
    /// it, ever, and it spent no write permit. Set only when the request
    /// asked ([`ClaimRequest::record_only`]); absent from an older captain,
    /// whose grant the worker then backs with a lease comment as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record_only: bool,
}

impl ClaimResponse {
    /// A grant.
    #[must_use]
    pub fn granted(server_epoch: &str, assignment_id: String, ttl_s: u64) -> Self {
        Self {
            server_epoch: server_epoch.to_string(),
            granted: true,
            assignment_id: Some(assignment_id),
            ttl_s: Some(ttl_s),
            reason: None,
            held_by: None,
            retry_after_s: None,
            hold_kind: None,
            hold_daemon_version: None,
            attempt: None,
            prev_assignment_id: None,
            prev_end: None,
            burst: None,
            lease_deferred: false,
            record_only: false,
        }
    }

    /// This grant, standing as the whole claim (#18065).
    #[must_use]
    pub fn with_record_only(mut self, record_only: bool) -> Self {
        self.record_only = record_only;
        self
    }

    /// This grant, having deferred its lease comment (#17576).
    #[must_use]
    pub fn with_lease_deferred(mut self, lease_deferred: bool) -> Self {
        self.lease_deferred = lease_deferred;
        self
    }

    /// This answer, carrying the captain's burst state (#17558).
    #[must_use]
    pub fn with_burst(mut self, burst: Option<BurstState>) -> Self {
        self.burst = burst;
        self
    }

    /// This refusal, naming the step kind its hold recorded (#17408).
    #[must_use]
    pub fn with_hold_kind(mut self, kind: Option<String>) -> Self {
        self.hold_kind = kind;
        self
    }

    /// This refusal, naming the daemon version that armed its worker hold.
    #[must_use]
    pub fn with_hold_daemon_version(
        mut self,
        version: Option<crate::install_compat::Version>,
    ) -> Self {
        self.hold_daemon_version = version.map(|v| v.to_string());
        self
    }

    /// This grant, carrying the lineage of the assignment it replaces
    /// (#12875).
    #[must_use]
    pub fn with_lineage(mut self, lineage: Option<&super::table::Lineage>) -> Self {
        if let Some(l) = lineage {
            self.attempt = Some(l.attempt);
            self.prev_assignment_id = Some(l.prev_assignment_id.clone());
            self.prev_end = Some(l.prev_end.as_str().to_string());
        }
        self
    }

    /// A refusal.
    #[must_use]
    pub fn refused(
        server_epoch: &str,
        reason: RefusalReason,
        held_by: Option<String>,
        retry_after_s: u64,
    ) -> Self {
        Self {
            server_epoch: server_epoch.to_string(),
            granted: false,
            assignment_id: None,
            ttl_s: None,
            reason: Some(reason),
            held_by,
            retry_after_s: Some(retry_after_s),
            hold_kind: None,
            hold_daemon_version: None,
            attempt: None,
            prev_assignment_id: None,
            prev_end: None,
            burst: None,
            lease_deferred: false,
            record_only: false,
        }
    }
}

/// `POST /v1/refuse`: the worker's live pre-check or its forge claim refused
/// a granted item. `reason` is the existing refusal token
/// ([`REFUSE_CLAIM_LOST`], `already_closed`, `head_moved`, …).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefuseRequest {
    pub host_id: String,
    pub assignment_id: String,
    pub reason: String,
    /// A `content_creation_blocked` refusal's `Retry-After` seconds, when
    /// GitHub named one (#17575): the captain's hold lasts that long, else
    /// its configured default. Absent from an older worker and on every
    /// other reason; an older captain ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    /// The next local cooldown of a reserved relaunch that did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relaunch_in_s: Option<u64>,
}

/// `POST /v1/release`: the step ended. `outcome` is the step's outcome class
/// (`verdict` / `noop` / `refused` / `failed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseRequest {
    pub host_id: String,
    pub assignment_id: String,
    pub outcome: String,
    /// What the item looked like after a no-progress run (#16722): stored on
    /// the no-progress hold, so a later claim with equal inputs is refused
    /// `unchanged`. Absent from an older worker and on a progress or
    /// environment release; the hold is then time-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<InputFingerprint>,
    /// The step kind of the run ([`ClaimRequest::kind`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// #16601: seconds until the owning host can reclaim the worktree
    /// relaunch. The captain adds a bounded pickup window. Absent on every
    /// other release and on a rate limit with no key mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relaunch_in_s: Option<u64>,
    /// The bounded gate a Champion `requeued` / `skipped` stop named beside
    /// its outcome word (#17966; `step_verdict::champion::stop_reason`), which
    /// the outcome word alone does not carry: the captain reads that a
    /// `noop` release stopped on the worker (`facts_unread`,
    /// `pin_missing`, ...) rather than on the PR. Absent on every other
    /// release and from an older worker; an older captain ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// The releasing worker's daemon version
    /// ([`ClaimRequest::daemon_version`], #17966): stored on a worker-caused
    /// hold, so a claim from a newer daemon ends it. Absent from an older
    /// worker; an older captain ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,
}

/// Why a park ended (#14047). The captain's fast-fail streak and park order
/// end on either; its no-progress hold ends only on an operator's clear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParkEndCause {
    /// The quarantine's TTL ran out, or the ordered worker made no park. The
    /// no-progress ladder stands: it is the fleet's backoff for an item that
    /// keeps failing, and an automatic release must not defeat it. The
    /// default, so a worker that names no cause never lifts a hold.
    #[default]
    Expired,
    /// An operator ran `loom-daemon quarantine clear`: an explicit override
    /// that also lifts the item's no-progress hold, for every step.
    Cleared,
}

/// `POST /v1/park_ended`: the park of `(repo, item)` ended on this host (its
/// quarantine TTL ran out, or an operator cleared it), or the captain ordered
/// one and this host made none (#13919). The captain forgets the item's
/// fast-fail streak and stops refusing claims for it; an operator's clear
/// (`cause: cleared`) also lifts its no-progress hold (#14047). Names an
/// item, not an assignment: the park outlives the step whose release ordered
/// it. The answer's `known` says whether there was a streak or hold to
/// forget. An older captain answers `404`, which the worker treats like any
/// failed call; it also ignores `cause`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkEndedRequest {
    pub host_id: String,
    /// `owner/name`.
    pub repo: String,
    pub item: u64,
    /// Why the park ended; absent means [`ParkEndCause::Expired`].
    #[serde(default)]
    pub cause: ParkEndCause,
}

/// `POST /v1/filing-lock`: "may I run an issue-filing burst?" (#13918). The
/// captain hosts the one fleet-wide filing slot. `holder` is an id the caller
/// makes up (one per burst): asking again with the same `holder` refreshes the
/// grant's TTL, and only the same `holder` may release it. `label` says what
/// is being filed, for the captain's log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilingLockRequest {
    pub host_id: String,
    pub holder: String,
    #[serde(default)]
    pub label: String,
}

/// The answer to a filing-lock request: `{granted: true, ttl_s}` or
/// `{granted: false, held_by, retry_after_s}`. A refusal is an answer (HTTP
/// 200), never a failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilingLockResponse {
    pub server_epoch: String,
    pub granted: bool,
    /// Seconds the grant lives without a refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_s: Option<u64>,
    /// The host holding the slot, on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_by: Option<String>,
    /// Seconds before asking again is worthwhile, on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
}

/// `POST /v1/write-permit`: a content-creating write that stays direct
/// asks for its permit (#17578). `writer` is the identity GitHub will count
/// the write against (an `app-<id>`, a bot's login); `class` says which
/// kind of write, so a proposal waits before a claim, a verdict or a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritePermitRequest {
    pub host_id: String,
    pub writer: String,
    pub class: super::write_budget::Class,
}

/// The answer to a permit request: `{granted: true}` or `{granted: false,
/// reason, retry_after_s}`, with `server_epoch`. A refusal is an answer
/// (HTTP 200), never a failure. `reason` is [`RefusalReason::WriteHeld`] or
/// [`RefusalReason::WriteQueued`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritePermitResponse {
    pub server_epoch: String,
    pub granted: bool,
    /// [`RefusalReason::WriteHeld`] or [`RefusalReason::WriteQueued`], on a
    /// refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RefusalReason>,
    /// Seconds before asking again is worthwhile, on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    /// Set on every grant: the caller answers it with `/v1/refuse`
    /// (`content_creation_blocked`) when GitHub refused its write (which arms
    /// the hold, #17575), or `/v1/release` (`outcome: success`) when it
    /// landed, naming this as `assignment_id`. An unanswered probe lapses in
    /// 120 s like a probe claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permit_id: Option<String>,
}

/// `POST /v1/filing-unlock`: the burst ended (#13918). Holder-scoped: a no-op
/// unless `host_id` and `holder` are those of the grant. Answered with an
/// [`AckResponse`] whose `known` says whether the slot was freed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilingUnlockRequest {
    pub host_id: String,
    pub holder: String,
}

/// `POST /v1/role-pass`: "may I make `role`'s pass of this queue?" (#18026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolePassRequest {
    pub host_id: String,
    /// `owner/name`.
    pub repo: String,
    pub role: String,
    /// An opaque digest of the queue's rows; equal means unchanged.
    pub fingerprint: String,
}

/// The answer: `{granted: true}`, or `{granted: false, reason, held_by,
/// retry_after_s}`. A refusal is an answer (HTTP 200).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolePassResponse {
    pub server_epoch: String,
    pub granted: bool,
    /// [`ROLE_PASS_UNCHANGED`] or [`ROLE_PASS_IN_FLIGHT`], on a refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The host that made, or is making, the pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
}

/// The refusal: a successful pass already saw this queue.
pub const ROLE_PASS_UNCHANGED: &str = "unchanged";
/// The refusal: another host is making a pass of this queue.
pub const ROLE_PASS_IN_FLIGHT: &str = "in_flight";

/// `POST /v1/role-pass-done`: a granted pass ended; `ok` when it succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolePassDoneRequest {
    pub host_id: String,
    pub repo: String,
    pub role: String,
    pub fingerprint: String,
    pub ok: bool,
}

/// `POST /v1/tokens-refresh`: "run your token-pool probe now" (#13943, part
/// 3 of #13893). Sent by `loom-daemon tokens refresh --fleet` after an
/// operator buys account resets, so the fleet learns of them at the next
/// heartbeat instead of at the captain's next scheduled probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokensRefreshRequest {
    pub host_id: String,
}

/// The refresh answer: the probe the captain ran (or joined), not a mere
/// acceptance — `probed_at` is the probe instant the fleet's snapshots
/// carry after their next heartbeat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokensRefreshResponse {
    pub server_epoch: String,
    /// When the probe the captain ran measured the pool (its fresh
    /// `.ranking` mtime, the same freshness fact the heartbeat snapshot
    /// publishes). `None` when the probe succeeded but its result could not
    /// be read back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed_at: Option<DateTime<Utc>>,
    /// `true` when a probe was already running when this request arrived
    /// and this request joined it: no second probe was started.
    pub coalesced: bool,
    /// Why the probe failed, when it ran and failed. The request itself was
    /// served — a failed probe is the probe's outcome, not a protocol
    /// error, so it rides the answer instead of an HTTP error status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a host saw on a pooled API key (#16596, part of #16563). The two
/// failures are the automatic marks the pool's writers record locally
/// (`api_keys_pool::classify::Classification`); `recovered` is the explicit
/// success that clears them, which a scope missing from a report never is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyMarkKind {
    /// The provider-side allowance is used up, until `resets_at`.
    Exhausted,
    /// A transient rate or concurrency ceiling, until `resets_at`.
    RateLimited,
    /// A request on this exact scope succeeded: the key is usable again.
    Recovered,
}

impl KeyMarkKind {
    /// How strongly one observation of an identical `observed_at` and
    /// deadline asserts itself: the exchange's last tie-break, so two such
    /// observations are never decided by which arrived first. A recovery
    /// asserts least, an exhaustion most.
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Recovered => 0,
            Self::RateLimited => 1,
            Self::Exhausted => 2,
        }
    }
}

/// One scoped observation of a pooled API key, as a roster host reports it
/// (#16596): the key, what was seen, when it was seen and — for a failure —
/// when it ends. Exactly the facts the next host needs to skip or retry the
/// key. Never a credential, a free-text reason or an upstream response body:
/// those stay in the reporter's local `api_keys_pool::bad_marks::BadMark`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyObservation {
    /// The pool provider (`zai`, `openai`, …): a slug.
    pub provider: String,
    /// The registered account's label — its file stem in the pool: a slug.
    pub account: String,
    /// The model class the observation is scoped to, normalized
    /// (`glm-5.3-flash`). Absent: account-wide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_class: Option<String>,
    pub kind: KeyMarkKind,
    /// Absolute Unix seconds after which the key is selectable again.
    /// Present on a failure, whatever route it takes to get here: a retry
    /// carries the same instant. Absent on a recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    /// When the reporter saw the provider's answer, Unix seconds. Orders the
    /// observations of one scope across the fleet by what they claim, not by
    /// when they arrive, so a delayed or repeated delivery keeps its place.
    pub observed_at: u64,
}

/// The most observations one report carries.
pub const MAX_OBSERVATIONS_PER_REPORT: usize = 64;

/// `POST /v1/key-marks`: `host` reports what it saw of pooled keys. Each
/// observation is applied to its own scope or dropped on its own; a report
/// is refused whole (`400`) when any observation is malformed, so a refused
/// write changes nothing. An empty `observations` is a valid no-op: dropping
/// a scope from a report is never evidence that it recovered — only an
/// explicit [`KeyMarkKind::Recovered`] observation is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMarksRequest {
    pub host_id: String,
    #[serde(default)]
    pub observations: Vec<KeyObservation>,
}

/// A report's answer. `accepted` counts the observations that became their
/// scope's latest record — readable by every other host from the moment this
/// answer is written — and `discarded` the rest: superseded by the scope's
/// record or a duplicate of it, lapsed, or outside the exchange's time
/// bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMarksResponse {
    pub server_epoch: String,
    pub accepted: u32,
    pub discarded: u32,
}

/// `POST /v1/key-marks-read`: the fleet's observations, on demand — read by
/// a host before it chooses a key, not waited for on a heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMarksReadRequest {
    pub host_id: String,
}

/// One observation as the captain holds it: what was reported, and by which
/// roster host — the verified caller, never a name the body carried. The
/// `observed_at` and `reported_by` are what a reporter needs to reconcile
/// its own local mark after a peer's recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedObservation {
    pub provider: String,
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_class: Option<String>,
    pub kind: KeyMarkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    pub observed_at: u64,
    /// The roster host that reported it.
    pub reported_by: String,
}

impl ReportedObservation {
    /// `observation`, reported by `host`.
    #[must_use]
    pub fn new(observation: KeyObservation, reported_by: String) -> Self {
        Self {
            provider: observation.provider,
            account: observation.account,
            model_class: observation.model_class,
            kind: observation.kind,
            resets_at: observation.resets_at,
            observed_at: observation.observed_at,
            reported_by,
        }
    }

    /// The observation without its reporter.
    #[must_use]
    pub fn observation(&self) -> KeyObservation {
        KeyObservation {
            provider: self.provider.clone(),
            account: self.account.clone(),
            model_class: self.model_class.clone(),
            kind: self.kind,
            resets_at: self.resets_at,
            observed_at: self.observed_at,
        }
    }
}

/// The read's answer: every live observation, sorted by scope. An empty
/// `observations` is an answer, not an error: nothing is marked. An older
/// captain answers `404` instead, which a client reads as
/// [`super::client::CallError::Status`], never as an empty fleet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyMarksReadResponse {
    pub server_epoch: String,
    #[serde(default)]
    pub observations: Vec<ReportedObservation>,
}

/// The longest `holder` the captain accepts.
pub const MAX_HOLDER_LEN: usize = 128;

/// `POST /v1/next`: "this host has `free_slots` free; what should it run?"
/// Sent when capacity becomes available, never on a fixed period (#12817).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextRequest {
    pub host_id: String,
    /// The worker's own free slots: the most assignments it is offered.
    pub free_slots: u32,
    /// Roles the host can run now.
    pub roles_ok: Vec<String>,
    /// #17576: as [`ClaimRequest::defer_lease`] — while the write gate
    /// stands, the captain offers only steps [`defers_lease`] names, each
    /// with its lease comment deferred ([`Assignment::lease_deferred`]), and
    /// answers empty to a worker that cannot start one without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_lease: Option<bool>,
    /// This worker's daemon version, as [`ClaimRequest::daemon_version`]
    /// (#17966): an offer is granted as a claim would be, so a hold a worker
    /// caused ends for a newer daemon here too. Absent from an older worker
    /// and ignored by an older captain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,
    /// #18065: as [`ClaimRequest::record_only`]: the captain offers this
    /// worker each step [`record_only_step`] names on its record alone
    /// ([`Assignment::record_only`]), through a standing write gate too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_only: Option<bool>,
}

/// One item the captain offers a host. A candidate, never a reason to skip
/// the worker's gates, live pre-check or forge pre-claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    pub assignment_id: String,
    /// `owner/name`.
    pub repo: String,
    pub item: u64,
    /// The step wire name.
    pub step: String,
    /// Seconds the grant lives without a heartbeat renewing it.
    pub ttl_s: u64,
    /// #17576: the offer deferred its lease comment, as
    /// [`ClaimResponse::lease_deferred`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lease_deferred: bool,
    /// #18065: the offer is the whole claim, as
    /// [`ClaimResponse::record_only`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub record_only: bool,
}

/// The answer to `next`. An empty `assignments` is an answer, not an error:
/// nothing fits this host now, and the worker draws nothing locally.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NextResponse {
    pub server_epoch: String,
    /// Seconds since the captain's queue last read the full worklist; absent
    /// before the first read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_age_s: Option<u64>,
    #[serde(default)]
    pub assignments: Vec<Assignment>,
    /// The captain's burst state (#17558), as on [`HeartbeatResponse::burst`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst: Option<BurstState>,
}

/// The answer to `refuse` and `release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckResponse {
    pub server_epoch: String,
    /// Whether the server had the assignment (for this host). `false` after a
    /// restart lost it, or for another host's id; never an error.
    #[serde(default)]
    pub known: bool,
    /// Set on a `release` answer only (#13919): this release was the item's
    /// third consecutive attributable fast failure across the fleet, so the
    /// releasing worker makes the park (forge write, ADR-0027 §8). Sent to
    /// exactly one worker per streak; absent otherwise, and ignored by an
    /// older worker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub park: bool,
}

/// The body of every non-200 response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub server_epoch: String,
    pub error: String,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fleet_dispatch::write_budget::Class;
    use serde_json::json;

    #[test]
    fn heartbeat_round_trips_the_contract_shape() {
        let wire = json!({
            "host_id": "worker-a",
            "live": [
                {"repo": "acme/w", "item": 123, "step": "judge", "assignment_id": "a-1"},
                {"repo": "acme/w", "item": 7, "step": "builder"}
            ],
            "free_slots": 12,
            "roles_ok": ["builder", "judge"]
        });
        let req: HeartbeatRequest = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(req.live[0].assignment_id.as_deref(), Some("a-1"));
        assert_eq!(req.live[1].assignment_id, None);
        assert_eq!(serde_json::to_value(&req).unwrap(), wire);
    }

    /// #13942: the snapshot rides the heartbeat answer as an optional field.
    /// An old captain omits it (this build's writer with `None` does too), so
    /// an old worker sees exactly the body it always did.
    /// Release evidence is optional both ways (#16472): an old worker's
    /// request omits it, a new one's round-trips with the original
    /// observation time, and a request without it serializes as before.
    #[test]
    fn release_evidence_is_optional_and_keeps_its_observation_time() {
        let old: HeartbeatRequest = serde_json::from_value(
            json!({"host_id": "h", "live": [], "free_slots": 1, "roles_ok": []}),
        )
        .unwrap();
        assert_eq!(old.codex_releases, None);
        let new: HeartbeatRequest = serde_json::from_value(json!({
            "host_id": "h", "live": [], "free_slots": 1, "roles_ok": [],
            "codex_releases": [{"name": "agent-1", "observed_at": 1234}]
        }))
        .unwrap();
        assert_eq!(
            new.codex_releases,
            Some(vec![crate::tokens_pool::health::CodexQuotaRelease {
                name: "agent-1".into(),
                observed_at: 1234,
            }])
        );
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("codex_releases")
            .is_none());
        assert_eq!(
            serde_json::to_value(&new).unwrap()["codex_releases"][0]["observed_at"],
            json!(1234)
        );
    }

    #[test]
    fn a_heartbeat_answer_without_the_probe_field_is_the_old_contract() {
        let resp: HeartbeatResponse =
            serde_json::from_value(json!({"server_epoch": "e1", "grace": false})).unwrap();
        assert_eq!(resp.token_probe, None);
        let none = serde_json::to_value(&HeartbeatResponse {
            server_epoch: "e1".into(),
            grace: false,
            token_probe: None,
            codex_holds: None,
            codex_releases: None,
            burst: None,
        })
        .unwrap();
        assert_eq!(none, json!({"server_epoch": "e1", "grace": false}));
    }

    /// #13942: a worker of this build reads the captain's snapshot back
    /// byte-for-byte, and a *newer* captain's unknown fields do not break it.
    #[test]
    fn the_probe_snapshot_round_trips_and_survives_unknown_fields() {
        let snapshot = crate::tokens_pool::fleet_probe::TokenProbeSnapshot {
            probed_at: "2026-11-18T12:00:00Z".parse().unwrap(),
            accounts: vec![
                crate::tokens_pool::fleet_probe::TokenProbeAccount {
                    name: "agent-1".into(),
                    status: "available".into(),
                    util_5h: Some(0.42),
                    limit_reset: None,
                },
                crate::tokens_pool::fleet_probe::TokenProbeAccount {
                    name: "agent-2".into(),
                    status: "exhausted".into(),
                    util_5h: None,
                    limit_reset: Some("2026-11-20T03:00:00Z".into()),
                },
            ],
        };
        let wire = serde_json::to_value(&HeartbeatResponse {
            server_epoch: "e1".into(),
            grace: false,
            token_probe: Some(snapshot.clone()),
            codex_holds: None,
            codex_releases: None,
            burst: None,
        })
        .unwrap();
        assert_eq!(
            wire["token_probe"]["accounts"][1],
            json!({"name": "agent-2", "status": "exhausted", "limit_reset": "2026-11-20T03:00:00Z"}),
            "absent optional fields stay off the wire"
        );
        let richer = serde_json::from_value::<HeartbeatResponse>(serde_json::json!({
            "server_epoch": "e1",
            "grace": false,
            "token_probe": wire["token_probe"],
            "codex_holds": [
                {"name": "agent-9", "reason": "plan_exhausted", "cooldown_until": 1_800_000_000}
            ],
            "next_field": "unknown to this build"
        }))
        .unwrap();
        assert_eq!(richer.token_probe.as_ref(), Some(&snapshot));
        assert!(!richer.grace);
        // #15091: the fleet's holds ride the same optional-field contract.
        assert_eq!(
            richer.codex_holds.as_deref(),
            Some(
                &[crate::tokens_pool::health::CodexAccountHold {
                    name: "agent-9".into(),
                    reason: "plan_exhausted".into(),
                    cooldown_until: 1_800_000_000,
                    learned_at: None,
                }][..]
            )
        );
    }

    #[test]
    fn a_grant_and_a_refusal_serialise_only_their_own_half() {
        let grant = serde_json::to_value(ClaimResponse::granted("e1", "a-9".into(), 1200)).unwrap();
        assert_eq!(
            grant,
            json!({"server_epoch": "e1", "granted": true, "assignment_id": "a-9", "ttl_s": 1200})
        );
        let refusal = serde_json::to_value(ClaimResponse::refused(
            "e1",
            RefusalReason::Held,
            Some("worker-b".into()),
            60,
        ))
        .unwrap();
        assert_eq!(
            refusal,
            json!({"server_epoch": "e1", "granted": false, "reason": "held",
                   "held_by": "worker-b", "retry_after_s": 60})
        );
    }

    #[test]
    fn every_reason_serialises_to_its_token_and_an_unknown_one_reads_as_other() {
        for r in [
            RefusalReason::Held,
            RefusalReason::Grace,
            RefusalReason::NotEligible,
            RefusalReason::Cap,
            RefusalReason::Cooldown,
            RefusalReason::Unchanged,
            RefusalReason::WriteHeld,
            RefusalReason::WriteQueued,
        ] {
            assert_eq!(serde_json::to_value(r).unwrap(), json!(r.as_str()));
        }
        let r: RefusalReason = serde_json::from_value(json!("queue_full")).unwrap();
        assert_eq!(r, RefusalReason::Other);
    }

    /// #17576: `defer_lease` is additive both ways — an older worker's
    /// request omits it, an older captain ignores it — and a grant carries
    /// `lease_deferred` only when its lease comment was deferred.
    #[test]
    fn a_deferred_lease_rides_the_claim_and_the_offer_additively() {
        let old: ClaimRequest = serde_json::from_value(
            json!({"host_id": "h", "repo": "a/b", "item": 1, "step": "judge"}),
        )
        .unwrap();
        assert_eq!(old.defer_lease, None, "an older worker asks for no deferral");
        let new: ClaimRequest = serde_json::from_value(json!({
            "host_id": "h", "repo": "a/b", "item": 1, "step": "judge", "defer_lease": true
        }))
        .unwrap();
        assert_eq!(new.defer_lease, Some(true));
        assert_eq!(
            serde_json::to_value(&new).unwrap(),
            json!({"host_id": "h", "repo": "a/b", "item": 1, "step": "judge", "defer_lease": true})
        );
        let deferred = serde_json::to_value(
            ClaimResponse::granted("e1", "a-9".into(), 1200).with_lease_deferred(true),
        )
        .unwrap();
        assert_eq!(
            deferred,
            json!({"server_epoch": "e1", "granted": true, "assignment_id": "a-9", "ttl_s": 1200,
                   "lease_deferred": true})
        );
        let read: ClaimResponse = serde_json::from_value(deferred).unwrap();
        assert!(read.lease_deferred);
        let old: ClaimResponse = serde_json::from_value(
            json!({"server_epoch": "e1", "granted": true, "assignment_id": "a"}),
        )
        .unwrap();
        assert!(!old.lease_deferred, "an older captain deferred nothing");

        let next: NextRequest =
            serde_json::from_value(json!({"host_id": "h", "free_slots": 2, "roles_ok": []}))
                .unwrap();
        assert_eq!(next.defer_lease, None);
        let offer = Assignment {
            assignment_id: "a-1".into(),
            repo: "a/b".into(),
            item: 7,
            step: "doctor".into(),
            ttl_s: 1200,
            lease_deferred: true,
            record_only: false,
        };
        assert_eq!(serde_json::to_value(&offer).unwrap()["lease_deferred"], json!(true));
        let plain: Assignment = serde_json::from_value(json!({
            "assignment_id": "a-2", "repo": "a/b", "item": 8, "step": "judge", "ttl_s": 1200
        }))
        .unwrap();
        assert!(!plain.lease_deferred);
        let plain = Assignment {
            lease_deferred: false,
            ..offer
        };
        assert!(!serde_json::to_value(&plain)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("lease_deferred"));
    }

    /// #17576: a merge, a review and a fix start on the captain's claim; a
    /// Builder's label flip is idempotent, so its lease comment is its only
    /// mutex, and Curator's and a promotion's are not named by the ruling.
    #[test]
    fn only_a_merge_a_review_and_a_fix_defers_its_lease() {
        for step in ["judge", "doctor", "champion_merge"] {
            assert!(defers_lease(step), "{step}");
        }
        for step in ["builder", "curator", "champion_promote", "judge ", ""] {
            assert!(!defers_lease(step), "{step:?}");
        }
    }

    /// #17575: a content-creation block rides `/v1/refuse` as its own
    /// counted token, with the refusal's `Retry-After` when it named one.
    /// `retry_after_s` is additive both ways: an old worker's request omits
    /// it, a new one's round-trips, and an old captain reads either.
    #[test]
    fn a_content_block_refusal_is_counted_and_its_retry_after_is_optional() {
        assert!(REFUSE_REASONS.contains(&crate::writer_limit::CONTENT_BLOCK_OUTCOME));
        let old = json!({"host_id": "h", "assignment_id": "a-1", "reason": "claim_lost"});
        let req: RefuseRequest = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(req.retry_after_s, None);
        assert_eq!(serde_json::to_value(&req).unwrap(), old);
        let new = RefuseRequest {
            host_id: "h".into(),
            assignment_id: "a-1".into(),
            reason: crate::writer_limit::CONTENT_BLOCK_OUTCOME.into(),
            retry_after_s: Some(120),
            relaunch_in_s: None,
        };
        let wire = serde_json::to_value(&new).unwrap();
        assert_eq!(
            wire,
            json!({"host_id": "h", "assignment_id": "a-1",
                   "reason": "content_creation_blocked", "retry_after_s": 120})
        );
        assert_eq!(serde_json::from_value::<RefuseRequest>(wire.clone()).unwrap(), new);
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct OldCaptainRefuse {
            host_id: String,
            assignment_id: String,
            reason: String,
        }
        assert_eq!(
            serde_json::from_value::<OldCaptainRefuse>(wire)
                .unwrap()
                .reason,
            "content_creation_blocked"
        );
    }

    /// #12873: `LiveStep.started_at` is additive in both directions. An old
    /// worker's step (no field) reads as `None` and re-serialises without
    /// it; a new worker's step round-trips; an old captain (the pre-#12873
    /// shape, no `deny_unknown_fields`) reads a new worker's step.
    #[test]
    fn a_live_steps_started_at_is_optional_both_ways() {
        let old_worker = json!({"repo": "acme/w", "item": 7, "step": "builder"});
        let step: LiveStep = serde_json::from_value(old_worker.clone()).unwrap();
        assert_eq!(step.started_at, None);
        assert_eq!(serde_json::to_value(&step).unwrap(), old_worker);

        let new_worker = json!({"repo": "acme/w", "item": 7, "step": "builder",
                                "started_at": "2026-10-20T01:00:00Z", "future": 1});
        let step: LiveStep = serde_json::from_value(new_worker).unwrap();
        let at: DateTime<Utc> = "2026-10-20T01:00:00Z".parse().unwrap();
        assert_eq!(step.started_at, Some(at));
        let wire = serde_json::to_value(&step).unwrap();
        assert_eq!(wire["started_at"], "2026-10-20T01:00:00Z");
        assert_eq!(serde_json::from_value::<LiveStep>(wire.clone()).unwrap(), step);

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct OldCaptainLiveStep {
            repo: String,
            item: u64,
            step: String,
            #[serde(default)]
            assignment_id: Option<String>,
        }
        let old: OldCaptainLiveStep = serde_json::from_value(wire).unwrap();
        assert_eq!(old.item, 7);
    }

    #[test]
    fn next_round_trips_and_an_empty_answer_is_valid() {
        let req: NextRequest = serde_json::from_value(
            json!({"host_id": "w", "free_slots": 3, "roles_ok": ["builder"], "x": 1}),
        )
        .unwrap();
        assert_eq!(req.free_slots, 3);
        let empty: NextResponse = serde_json::from_value(json!({"server_epoch": "e"})).unwrap();
        assert!(empty.assignments.is_empty() && empty.queue_age_s.is_none());
        let resp = NextResponse {
            server_epoch: "e".into(),
            queue_age_s: Some(4),
            burst: None,
            assignments: vec![Assignment {
                assignment_id: "a-1".into(),
                repo: "a/b".into(),
                item: 7,
                step: "builder".into(),
                ttl_s: 1200,
                lease_deferred: false,
                record_only: false,
            }],
        };
        let wire = serde_json::to_value(&resp).unwrap();
        assert_eq!(serde_json::from_value::<NextResponse>(wire).unwrap(), resp);
    }

    /// #17558: the burst state rides the heartbeat, the work request and the
    /// claim, and is optional on each. An old captain's answer (no field)
    /// reads as no burst; this build's writer leaves `None` off the wire.
    #[test]
    fn the_burst_state_rides_every_answer_and_is_optional() {
        let state = BurstState {
            interval: "20261221T090000Z-1".into(),
            until: "2026-12-21T10:00:00Z".parse().unwrap(),
            overlay: json!({"autonomous": {"modelFallback": {"enabled": true}}}),
        };
        let heartbeat = HeartbeatResponse {
            server_epoch: "e1".into(),
            grace: false,
            token_probe: None,
            codex_holds: None,
            codex_releases: None,
            burst: Some(state.clone()),
        };
        let wire = serde_json::to_value(&heartbeat).unwrap();
        assert_eq!(wire["burst"]["interval"], json!("20261221T090000Z-1"));
        assert_eq!(wire["burst"]["until"], json!("2026-12-21T10:00:00Z"));
        assert_eq!(
            wire["burst"]["overlay"],
            json!({"autonomous": {"modelFallback": {"enabled": true}}})
        );
        assert_eq!(
            serde_json::from_value::<HeartbeatResponse>(wire.clone())
                .unwrap()
                .burst,
            Some(state.clone())
        );
        let next: NextResponse = serde_json::from_value(
            json!({"server_epoch": "e1", "assignments": [], "burst": wire["burst"]}),
        )
        .unwrap();
        assert_eq!(next.burst, Some(state.clone()));
        let grant: ClaimResponse = serde_json::from_value(json!({
            "server_epoch": "e1", "granted": true, "assignment_id": "a-1", "ttl_s": 1200,
            "burst": wire["burst"]
        }))
        .unwrap();
        assert_eq!(grant.burst, Some(state.clone()));

        let old: HeartbeatResponse =
            serde_json::from_value(json!({"server_epoch": "e1", "grace": false})).unwrap();
        assert_eq!(old.burst, None);
        let none =
            serde_json::to_value(ClaimResponse::granted("e1", "a-1".into(), 1200).with_burst(None))
                .unwrap();
        assert!(none.get("burst").is_none());
        assert_eq!(
            ClaimResponse::refused("e1", RefusalReason::Held, None, 30)
                .with_burst(Some(state.clone()))
                .burst,
            Some(state)
        );
    }

    #[test]
    fn filing_lock_round_trips_and_a_refusal_serialises_only_its_half() {
        let req: FilingLockRequest =
            serde_json::from_value(json!({"host_id": "h", "holder": "x-1", "extra": 1})).unwrap();
        assert_eq!(req.label, "", "label is optional");
        let grant = FilingLockResponse {
            server_epoch: "e".into(),
            granted: true,
            ttl_s: Some(60),
            held_by: None,
            retry_after_s: None,
        };
        assert_eq!(
            serde_json::to_value(&grant).unwrap(),
            json!({"server_epoch": "e", "granted": true, "ttl_s": 60})
        );
        let held: FilingLockResponse = serde_json::from_value(
            json!({"server_epoch": "e", "granted": false, "held_by": "b", "retry_after_s": 2}),
        )
        .unwrap();
        assert!(!held.granted && held.ttl_s.is_none());
        assert!(PATHS.contains(&FILING_LOCK_PATH) && PATHS.contains(&FILING_UNLOCK_PATH));
    }

    /// #17578: a permit request names its writer and class; a grant is bare
    /// unless it is the hold's probe, and a refusal is `write_held` or
    /// `write_queued` with `retry_after_s`.
    #[test]
    fn a_write_permit_round_trips_and_each_answer_serialises_only_its_half() {
        let req: WritePermitRequest = serde_json::from_value(json!({
            "host_id": "worker-a", "writer": "app-4486636", "class": "proposal", "extra": 1
        }))
        .unwrap();
        assert_eq!(req.class, Class::Proposal);
        let grant = WritePermitResponse {
            server_epoch: "e".into(),
            granted: true,
            reason: None,
            retry_after_s: None,
            permit_id: None,
        };
        assert_eq!(
            serde_json::to_value(&grant).unwrap(),
            json!({"server_epoch": "e", "granted": true})
        );
        let probe = WritePermitResponse {
            permit_id: Some("w-1".into()),
            ..grant.clone()
        };
        assert_eq!(
            serde_json::to_value(&probe).unwrap(),
            json!({"server_epoch": "e", "granted": true, "permit_id": "w-1"})
        );
        let queued = WritePermitResponse {
            granted: false,
            reason: Some(RefusalReason::WriteQueued),
            retry_after_s: Some(15),
            ..grant
        };
        assert_eq!(
            serde_json::to_value(&queued).unwrap(),
            json!({"server_epoch": "e", "granted": false, "reason": "write_queued", "retry_after_s": 15})
        );
        let held: WritePermitResponse = serde_json::from_value(json!({
            "server_epoch": "e", "granted": false, "reason": "write_held", "retry_after_s": 60
        }))
        .unwrap();
        assert_eq!(held.reason, Some(RefusalReason::WriteHeld));
        assert!(serde_json::from_value::<WritePermitRequest>(
            json!({"host_id": "worker-a", "writer": "app-1", "class": "letter"})
        )
        .is_err());
        assert!(PATHS.contains(&WRITE_PERMIT_PATH));
    }

    /// #17408: the hold's kind is additive both ways. An older captain's
    /// refusal reads as naming none, and a refusal that names none is byte
    /// for byte the older one; an older worker skips the field.
    #[test]
    fn the_refusals_hold_kind_is_optional_both_ways() {
        /// The pre-#17408 worker's view of a claim answer.
        #[derive(serde::Deserialize)]
        struct OldAnswer {
            granted: bool,
            retry_after_s: Option<u64>,
        }
        let old = json!({"server_epoch": "e", "granted": false, "reason": "cooldown",
                         "retry_after_s": 60});
        let read: ClaimResponse = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(read.hold_kind, None);
        let bare = ClaimResponse::refused("e", RefusalReason::Cooldown, None, 60);
        assert_eq!(serde_json::to_value(bare.clone().with_hold_kind(None)).unwrap(), old);
        let named =
            serde_json::to_value(bare.with_hold_kind(Some("champion_merge".into()))).unwrap();
        assert_eq!(named["hold_kind"], "champion_merge");
        let seen: OldAnswer = serde_json::from_value(named).unwrap();
        assert_eq!((seen.granted, seen.retry_after_s), (false, Some(60)));
    }

    /// #16722: the fingerprint and kind are additive both ways. An old
    /// worker's claim and release read as time-only; a new worker's
    /// round-trip; an old captain (the pre-#16722 shape) reads a new
    /// worker's request.
    #[test]
    fn fingerprint_and_kind_are_optional_both_ways() {
        let old_claim = json!({"host_id": "h", "repo": "a/b", "item": 1, "step": "judge"});
        let req: ClaimRequest = serde_json::from_value(old_claim.clone()).unwrap();
        assert_eq!((req.fingerprint.clone(), req.kind.clone()), (None, None));
        assert_eq!(serde_json::to_value(&req).unwrap(), old_claim);
        let old_release = json!({"host_id": "h", "assignment_id": "a-1", "outcome": "noop"});
        let rel: ReleaseRequest = serde_json::from_value(old_release.clone()).unwrap();
        assert_eq!((rel.fingerprint.clone(), rel.kind.clone()), (None, None));
        assert_eq!(serde_json::to_value(&rel).unwrap(), old_release);

        let fp = InputFingerprint {
            head: Some("abc".into()),
            labels: Some("l0:x".into()),
            ..InputFingerprint::default()
        };
        let new_claim = ClaimRequest {
            fingerprint: Some(fp.clone()),
            kind: Some("champion_hold_reevaluate".into()),
            ..req
        };
        let wire = serde_json::to_value(&new_claim).unwrap();
        assert_eq!(wire["kind"], "champion_hold_reevaluate");
        assert_eq!(wire["fingerprint"], json!({"head": "abc", "labels": "l0:x"}));
        assert_eq!(serde_json::from_value::<ClaimRequest>(wire.clone()).unwrap(), new_claim);
        let new_release = ReleaseRequest {
            fingerprint: Some(fp),
            kind: Some("judge".into()),
            ..rel
        };
        let rwire = serde_json::to_value(&new_release).unwrap();
        assert_eq!(serde_json::from_value::<ReleaseRequest>(rwire.clone()).unwrap(), new_release);

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct OldCaptainClaim {
            host_id: String,
            repo: String,
            item: u64,
            step: String,
        }
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct OldCaptainRelease {
            host_id: String,
            assignment_id: String,
            outcome: String,
        }
        assert_eq!(
            serde_json::from_value::<OldCaptainClaim>(wire)
                .unwrap()
                .item,
            1
        );
        assert_eq!(
            serde_json::from_value::<OldCaptainRelease>(rwire)
                .unwrap()
                .outcome,
            "noop"
        );
        // An old worker reads the new refusal as `other`, and still refuses.
        #[derive(Deserialize, PartialEq, Debug)]
        #[serde(rename_all = "snake_case")]
        enum OldReason {
            Held,
            Cooldown,
            #[serde(other)]
            Other,
        }
        let r: OldReason =
            serde_json::from_value(json!(RefusalReason::Unchanged.as_str())).unwrap();
        assert_eq!(r, OldReason::Other);
    }

    #[test]
    fn readers_ignore_unknown_fields() {
        let req: ClaimRequest = serde_json::from_value(json!({
            "host_id": "h", "repo": "a/b", "item": 1, "step": "builder", "seed": 4
        }))
        .unwrap();
        assert_eq!(req.item, 1);
        let ack: AckResponse = serde_json::from_value(json!({"server_epoch": "e"})).unwrap();
        assert!(!ack.known);
    }

    /// #16596: an observation carries exactly the facts the fleet needs —
    /// never the local mark's free-text reason — and an account-wide or a
    /// recovered one omits what it does not have.
    #[test]
    fn a_key_observation_round_trips_the_contract_shape() {
        let wire = json!({
            "provider": "zai",
            "account": "agent-7",
            "model_class": "glm-5.3-flash",
            "kind": "rate_limited",
            "resets_at": 1_800_000_000,
            "observed_at": 1_799_999_940
        });
        let obs: KeyObservation = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(obs.kind, KeyMarkKind::RateLimited);
        assert_eq!(serde_json::to_value(&obs).unwrap(), wire);

        let wide = json!({
            "provider": "zai",
            "account": "agent-7",
            "kind": "recovered",
            "observed_at": 1_800_000_100
        });
        let obs: KeyObservation = serde_json::from_value(wide.clone()).unwrap();
        assert_eq!((obs.model_class.as_deref(), obs.resets_at), (None, None));
        assert_eq!(serde_json::to_value(&obs).unwrap(), wide);
        assert!(!wire.to_string().contains("reason"), "the wire carries no free text");
    }

    #[test]
    fn every_key_mark_kind_serialises_to_its_token_and_an_unknown_one_is_refused() {
        for (kind, token) in [
            (KeyMarkKind::Exhausted, "exhausted"),
            (KeyMarkKind::RateLimited, "rate_limited"),
            (KeyMarkKind::Recovered, "recovered"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(token));
            assert_eq!(serde_json::from_value::<KeyMarkKind>(json!(token)).unwrap(), kind);
        }
        assert!(serde_json::from_value::<KeyMarkKind>(json!("quota_nuked")).is_err());
        assert!(KeyMarkKind::Recovered.rank() < KeyMarkKind::RateLimited.rank());
        assert!(KeyMarkKind::RateLimited.rank() < KeyMarkKind::Exhausted.rank());
    }

    #[test]
    fn a_report_and_its_answer_serialise_only_their_fields() {
        let req: KeyMarksRequest =
            serde_json::from_value(json!({"host_id": "worker-a", "observations": []})).unwrap();
        assert!(req.observations.is_empty());
        let bare: KeyMarksRequest = serde_json::from_value(json!({"host_id": "worker-a"})).unwrap();
        assert!(bare.observations.is_empty(), "observations is optional");
        let answer = KeyMarksResponse {
            server_epoch: "e1".into(),
            accepted: 2,
            discarded: 1,
        };
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            json!({"server_epoch": "e1", "accepted": 2, "discarded": 1})
        );
        let zero: KeyMarksResponse =
            serde_json::from_value(json!({"server_epoch": "e1", "accepted": 0, "discarded": 0}))
                .unwrap();
        assert_eq!((zero.accepted, zero.discarded), (0, 0));
    }

    /// A read names the verified reporter and carries the order a reporter
    /// needs to reconcile its local mark; zero observations is a well-formed
    /// answer, never a `404`.
    #[test]
    fn a_read_names_the_reporter_and_an_empty_fleet_is_an_answer() {
        let record = ReportedObservation::new(
            KeyObservation {
                provider: "zai".into(),
                account: "agent-7".into(),
                model_class: None,
                kind: KeyMarkKind::Exhausted,
                resets_at: Some(1_800_003_600),
                observed_at: 1_800_000_000,
            },
            "worker-b".into(),
        );
        let wire = serde_json::to_value(&record).unwrap();
        assert_eq!(
            wire,
            json!({
                "provider": "zai",
                "account": "agent-7",
                "kind": "exhausted",
                "resets_at": 1_800_003_600,
                "observed_at": 1_800_000_000,
                "reported_by": "worker-b"
            })
        );
        assert_eq!(serde_json::from_value::<ReportedObservation>(wire.clone()).unwrap(), record);
        let empty = KeyMarksReadResponse {
            server_epoch: "e1".into(),
            observations: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&empty).unwrap(),
            json!({"server_epoch": "e1", "observations": []})
        );
        let read: KeyMarksReadResponse =
            serde_json::from_value(json!({"server_epoch": "e1"})).unwrap();
        assert!(read.observations.is_empty());
        assert!(PATHS.contains(&KEY_MARKS_PATH) && PATHS.contains(&KEY_MARKS_READ_PATH));
    }

    /// #18047: a held read's answer names its row only when one stands; a
    /// free answer is two fields, and every missing field of either reads
    /// as absent, so a later captain can add one without breaking a reader.
    #[test]
    fn a_held_answer_names_its_row_only_when_one_stands() {
        assert!(PATHS.contains(&HELD_PATH));
        let row = HeldResponse {
            server_epoch: "e1".into(),
            held: true,
            host: Some("worker-a".into()),
            step: Some("champion_merge".into()),
            assignment_id: Some("a-1".into()),
            state: Some(HeldState::Live),
            grace: false,
            record_only: false,
            record_only_ended_s: None,
        };
        let wire = serde_json::to_value(&row).unwrap();
        assert_eq!(
            wire,
            json!({
                "server_epoch": "e1",
                "held": true,
                "host": "worker-a",
                "step": "champion_merge",
                "assignment_id": "a-1",
                "state": "live",
                "grace": false
            })
        );
        assert_eq!(serde_json::from_value::<HeldResponse>(wire).unwrap(), row);
        // A held row names no host: the field is left out, not nulled.
        let held = HeldResponse {
            host: None,
            state: Some(HeldState::Held),
            ..row.clone()
        };
        assert!(!serde_json::to_string(&held).unwrap().contains("\"host\""));
        for (state, name) in [
            (HeldState::Granted, "granted"),
            (HeldState::Live, "live"),
            (HeldState::Held, "held"),
            (HeldState::Relaunch, "relaunch"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
            assert_eq!(serde_json::from_value::<HeldState>(json!(name)).unwrap(), state);
        }
        // Free: no row fields at all, and the row states stay lowercase.
        let free = HeldResponse::free("e1", false);
        assert_eq!(
            serde_json::to_value(&free).unwrap(),
            json!({"server_epoch": "e1", "held": false, "grace": false})
        );
        let read: HeldResponse = serde_json::from_value(json!({"server_epoch": "e1"})).unwrap();
        assert_eq!(read, HeldResponse::free("e1", false));
        // A field a later build adds is ignored.
        let later: HeldResponse = serde_json::from_value(json!({
            "server_epoch": "e1", "held": true, "step": "judge", "state": "live",
            "grace": true, "expires_in_s": 900
        }))
        .unwrap();
        assert_eq!(later.host, None);
        assert_eq!(later.state, Some(HeldState::Live));
        let req = HeldRequest {
            host_id: "worker-a".into(),
            repo: "acme/w".into(),
            item: 7,
        };
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            json!({"host_id": "worker-a", "repo": "acme/w", "item": 7})
        );
    }
}
