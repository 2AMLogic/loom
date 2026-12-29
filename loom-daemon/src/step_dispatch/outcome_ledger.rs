//! The step-outcome ledger (#11900; design: #11894,
//! `docs/design/work-finder-step-dispatch.md` §5).
//!
//! A step ends in exactly one of #11868's four classes, `verdict | noop |
//! refused | failed`, with a reason token
//! (`defaults/docs/targeted-role-invocation.md`, "Outcome classes"). Champion
//! reports its own sets instead (`champion-targeted.md`: the `--pr` outcomes
//! and the promotion verdict set). This module reads both, folds them onto the
//! four classes, and decides what the engine does next with the `(item, step)`
//! the step ran on. The classes and tokens are #11868's; nothing here adds one.
//!
//! # Outcome → effect
//!
//! | Outcome | [`Effect`] |
//! |---|---|
//! | `verdict`, reason `closed` (landed), on an issue | [`Effect::Landed`]: reclassify; never a Builder step again |
//! | any other `verdict` | [`Effect::Advance`]: the next step comes from the labels |
//! | `noop`, reason `ci_pending`, `broker_unavailable`, `host_checkout_required` or `base_conflict` (#17691) ([`EXTERNAL_WAIT_NOOPS`]) | [`Effect::Cooldown`] for [`LedgerConfig::refusal_cooldown`]: a wait outside the item, or a Champion session misplaced where its status broker is unreachable (#16588) — never a repeat-cap run |
//! | any other `noop` | [`Effect::Cooldown`] for [`LedgerConfig::noop_cooldown`], per `(item, step)` |
//! | `refused`, reason `pool_gate` or `claimed` | [`Effect::Cooldown`] for [`LedgerConfig::refusal_cooldown`] |
//! | `refused`, reason `ci_pending` (a Judge step's spawn refused for CI still running at its head, #15972) or `broker_unavailable` or `host_checkout_required` (a Champion merge step's spawn refused for want of a host-checkout session, #16588, #16710) | [`Effect::Cooldown`] for [`LedgerConfig::refusal_cooldown`] |
//! | `refused`, reason `claim_lost` | [`Effect::Redraw`], counted ([`LedgerCounters::claim_lost`]); a **second** one in a row arms a cooldown (below) |
//! | `refused`, reason `provider_exhausted` ([`PROVIDER_EXHAUSTED`], #13966) | [`Effect::Uncharged`]: nothing, however many in a row |
//! | `refused`, reason `rate_limited` ([`RATE_LIMITED`], #16599) | [`Effect::Uncharged`]: the same, for a launch that ended on a provider rate limit; the pair then cools down until the refused key is selectable again, for its relaunch ([`super::rate_limit_retry`], #16601) |
//! | `failed`, reason `sandbox_unavailable` ([`SANDBOX_UNAVAILABLE`], #14455) | [`Effect::Uncharged`]: the seat's sandbox ran nothing, not the item's fault |
//! | `failed`, reason `memory_ceiling` ([`MEMORY_CEILING`], #16273), Builder step | [`Effect::FastFailLadder`]: the #11854 ladder however long it ran — the same work hits the same ceiling — and the park names the ceiling and the peak |
//! | `failed`, reason `memory_ceiling`, any other step | [`Effect::FastFailWindow`]: the ledger-local doubling window |
//! | any other `refused` (a state refusal) | [`Effect::Reclassify`]; a **second identical** one in a row arms a cooldown (below) |
//! | `failed` inside the fast-fail window, Builder step | [`Effect::FastFailLadder`]: the #11854/#11872 ladder |
//! | `failed` inside the fast-fail window, any other step | [`Effect::FastFailWindow`]: a ledger-local doubling window, never the issue quarantine |
//! | `failed` later | [`Effect::Failed`]: counted toward the repeat cap only |
//! | Champion `held` / `blocked` | [`Effect::ForgeLadder`]: 1 h → 7 d, on the forge ([`super::reeval_ladder`]); a PR's rung holds only at the head it was written at, and the local mirror of it goes with it (#16798) |
//!
//! Champion's other outcomes fold as: `merged`, `rejected`, `promoted`,
//! `revise`, `operator`, `closed`, and a `--pr` triage's `triaged`,
//! `triage-blocked`, `triage-operator` (#12499) → `verdict`; `requeued` and
//! `skipped` (a stop before Step 2, #12715) → `noop`;
//! `head-moved`, `not-eligible` → `refused` (a state refusal); `failed` →
//! `failed`.
//!
//! # Repeated state refusals
//!
//! A state refusal usually means the listing was stale, and the next listing
//! fixes it, so the first one only reclassifies. A lasting disagreement
//! between the classifier and the role's own gate (Champion `not-eligible`
//! on a merge-state or CI condition the label classifier cannot see) would
//! otherwise cost a slot and a spawn on every tick on every host. So a
//! second state refusal of the same `(item, step)` with the **same reason**,
//! with no other outcome in between, arms [`LedgerConfig::refusal_cooldown`]
//! (10 min), doubling per further identical refusal up to
//! [`MAX_SHORT_COOLDOWN`]. Unlike every other window this one is host-local,
//! not broadcast (#11909): a refusal is this host's own (its exhausted pool,
//! its claim race, its runtime or model pin) and says nothing about a peer's.
//! A verdict or any other outcome on the pair resets the streak.
//!
//! `claim_lost` rides the same streak guard (#11969): one lost claim is a
//! race and only redraws, but a pair whose claim is lost on every draw (a
//! peer or an attended session holding it for longer than a tick) would
//! otherwise spawn and lose on every tick. A second consecutive `claim_lost`
//! on the pair arms the same doubling refusal cooldown; it still redraws.
//!
//! So does a spawn-time admission refusal (#14032): `runtime_rejected`,
//! `model_runtime_mismatch`, `admission_refused` and (#17336)
//! `runtime_excluded` map to the ledger's
//! `admission` reason (`step_end::ledger_reason`) and fall through to this
//! effect — a launch the runtime will not take says the pair cannot run now,
//! so redrawing it on every tick only burns slots.
//!
//! [`PROVIDER_EXHAUSTED`] does **not** ride it (#13966), and neither does
//! [`RATE_LIMITED`] (#16599). The streak is
//! backpressure for a disagreement about the *item*; an exhausted api-key
//! seat says nothing about the item, and its backpressure already exists on
//! the seat (the exhausted mark held to the provider's reset, and the
//! spawn-time `pool_gate` refusal once every seat is marked). During a
//! multi-seat outage the same item is the likely discoverer of each next
//! seat's exhaustion, so a streak here would walk it 10 min → 24 h for an
//! outage that is not its fault. Both are [`Effect::Uncharged`]: no window,
//! no streak, no run, and no streak another outcome built is reset by them.
//!
//! # Fast failures of non-Builder issue steps
//!
//! Only a Builder step charges the issue fast-fail ladder. Its park restores
//! `loom:issue` on release when the issue ever carried it, which is right for
//! an issue Builder was building and wrong for one Curator or Champion
//! promotion was working (a revised-then-curated issue would come back ready
//! and skip promotion). So Curator and promote fast failures take the same
//! ledger-local window PR steps use, with no forge park (#11969).
//!
//! # The repeat cap
//!
//! Every non-verdict run of an `(item, step)` that actually worked the item is
//! remembered. When [`LedgerConfig::repeat_cap`] of them fall inside
//! [`LedgerConfig::repeat_window`] (3 in 24 h), the pair cools down until the
//! oldest of them leaves the window (the design's pilot-to-fleet gate). A
//! verdict on the item is a state change: it clears every step's history and
//! cooldown for that item.
//!
//! Not runs ([`counts_as_run`]): every `refused` outcome (`pool_gate`,
//! `claimed`, `claim_lost`, a state refusal: the step never worked the item)
//! and a `noop` that waited on something outside the item (`ci_pending`), so
//! a PR sitting in the CI queue does not lose its Judge for a day. Nor is a
//! Champion `held` / `blocked` ([`Effect::ForgeLadder`]): the forge ladder is
//! that outcome's brake, and since #12513 its first three rungs are 1 h each,
//! so three of them fit in 24 h and the cap would override the ladder. When
//! the forge write fails there is no ladder, and the registry counts the run
//! after all ([`OutcomeLedger::count_failed_ladder_write`], #12516).
//!
//! **Scope.** The run history is per host: it is not broadcast. The cap a
//! host arms *is* broadcast, but across N hosts an `(item, step)` can run up
//! to about `2N + 1` times in 24 h before any one host caps it. It enforces
//! the gate exactly on one host (the pilot); fleet-wide it is a bound per
//! host. It survives a restart or roll ([`OutcomeLedger::persisted`], below):
//! before #12251 a roll emptied it, and a fleet that rolls every few hours
//! never reached the cap at all.
//!
//! # The GLM Builder streak (#16802)
//!
//! Beside the per-`(item, step)` entries the ledger keeps, per issue, the
//! streak of Builder attempts that ran on the GLM route and failed
//! ([`OutcomeLedger::note_glm_failure`]; what counts is
//! [`glm_escalation::counts`]). From two failures the issue's next Builder
//! draw is pinned to Codex, never Claude
//! ([`OutcomeLedger::resolve_glm_escalation`]). A verdict on the issue clears
//! the streak with the item's other history; a new issue body or PR head
//! resets it ([`glm_escalation::Streak`]). A spawn-time refusal runs no
//! session and adds nothing. The streak is persisted with the pairs, so a
//! roll keeps it.
//!
//! # Durability
//!
//! Every window the ledger arms is at most [`MAX_SHORT_COOLDOWN`] (24 h, the
//! landed cooldown's own ceiling), and the registry mirrors each pair's runs and
//! window to a file in the
//! workspace's logs directory after every change and reloads it when it is
//! built (#12251): the restarted host keeps its own windows and its repeat-cap
//! history. Lapsed runs and windows are dropped on reload. The refusal and
//! fast-fail streaks and the counters stay in memory. The Champion ladder's
//! rungs past 24 h live on the forge only (the item's body), and after a
//! rollback those parks stay parked until a role or a human clears them.
//!
//! # The draw's query
//!
//! [`StepCooldowns`] is the pure answer to "is `(item, step)` cooling down at
//! time T?". The registry builds one per tick from this ledger; the cutover adds the forge ladder's due times
//! ([`super::reeval_ladder::due`], which reads a marker from the pre-#12513
//! ladder as due now); the draw reads it as part of `actionable`
//! (`item_draw::WeighContext::cooldowns`).

use crate::fleet_dispatch::table::{
    worker_caused_gate, DEFAULT_CI_WAIT, DEFAULT_NO_PROGRESS_LADDER,
};
use crate::install_compat::Version;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::step_dispatch::glm_escalation::{self, Escalation, Inputs, Streak};
use crate::step_role::StepRole;
use crate::work_finder::step_item::Step;

/// Ceiling on any window the ledger arms locally or broadcasts: the landed
/// cooldown's 24 h (`sweep_registry::dispatch::landed_cooldown`), so a short
/// cooldown never outlives a day on any host.
pub const MAX_SHORT_COOLDOWN: Duration = Duration::from_secs(24 * 3600);

/// Default `noop` cooldown: the issue-keyed no-op cooldown's default
/// (`noop_cooldown::DEFAULT_NOOP_COOLDOWN_SECS`), applied per `(item, step)`.
pub const DEFAULT_NOOP_COOLDOWN: Duration =
    Duration::from_secs(crate::sweep_registry::DEFAULT_NOOP_COOLDOWN_SECS);

/// Default cooldown after a `pool_gate` or `claimed` refusal: long enough that
/// the next tick does not redraw the step, short enough that a freed pool or a
/// released peer claim is picked up within minutes.
pub const DEFAULT_REFUSAL_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Default repeat cap: runs of one `(item, step)` without a state change.
pub const DEFAULT_REPEAT_CAP: usize = 3;

/// Default window the repeat cap counts over.
pub const DEFAULT_REPEAT_WINDOW: Duration = Duration::from_secs(24 * 3600);

/// The outcome line Judge, Builder and Curator end a targeted step with.
pub const OUTCOME_LINE_PREFIX: &str = "LOOM_STEP_OUTCOME";

/// The outcome line Champion ends every mode with.
pub const CHAMPION_LINE_PREFIX: &str = "CHAMPION-STEP";

/// The reason a step's outcome carries when nothing said one: a missing
/// outcome line on an unchanged item, or a verdict the forge does not show.
pub const UNCLASSIFIED: &str = "unclassified";

/// The reason of a step whose seat refused preparation over a dirty leftover
/// worktree (#14458). Synthesized from the step's log, like the spawn-time
/// refusals; the text names it so the failure is not `unclassified`.
pub const SEAT_DIRTY: &str = crate::tokens_pool::private_workspace::SEAT_DIRTY_REASON;

/// The reason of a step whose forge post-state could not be read.
pub const PROBE_FAILED: &str = "probe_failed";

/// The refusal reason of a step that died because its api-key seat was
/// exhausted (#13966): the provider refused the launch, the seat is marked
/// to its reset, and the draw falls through to the next runtime — so the
/// pair records a **refusal**, not a run: no fast-fail ladder, no repeat-cap
/// run, and no item cooldown however many land in a row
/// ([`Effect::Uncharged`], never the state-refusal streak). Not an
/// outcome-line token: the daemon synthesizes it, like the spawn-time
/// `pool_gate` refusals it mirrors.
pub const PROVIDER_EXHAUSTED: &str = "provider_exhausted";

/// The refusal reason of a step that died because its provider rate-limited
/// the launch (#16599): the harness retried the refusal and never recovered,
/// so the launch ended on it. The seat is marked for the rate limit's short
/// cooldown and the draw falls through, so the pair is charged exactly what
/// an exhausted seat charges it ([`PROVIDER_EXHAUSTED`]): a **refusal**, no
/// fast-fail ladder, no repeat-cap run, and no item cooldown however many
/// land in a row ([`Effect::Uncharged`]). A rate limit the harness *did*
/// recover from never reaches here — only the launch's last provider
/// statement counts. Daemon-synthesized, not an outcome-line token.
pub const RATE_LIMITED: &str = "rate_limited";

/// What a step session's own `refused` / `rate_limited` outcome line is
/// recorded as (#16599). The session's word is not exit-time provider
/// evidence, so it falls through [`effect_of`]'s `Refused` arm to the
/// ordinary state-refusal streak ([`Effect::Reclassify`]) instead of
/// [`RATE_LIMITED`]'s [`Effect::Uncharged`].
pub const REPORTED_RATE_LIMITED: &str = "reported_rate_limited";

/// The failure reason of a Codex step whose runtime sandbox refused every
/// tool call (`SANDBOX_UNAVAILABLE`, #14455): the session exited 0 having run
/// nothing. The class is `failed` (it is not a no-op and not a verdict), but
/// the cause is the seat's and the host's, never the item's, so it is
/// [`Effect::Uncharged`] and no run for the repeat cap, like
/// [`PROVIDER_EXHAUSTED`]. Daemon-synthesized from the step's terminal
/// record, not an outcome-line token.
pub const SANDBOX_UNAVAILABLE: &str = "sandbox_unavailable";

/// The failure reason of a step the kernel killed at its scope's `MemoryMax`
/// (#16273): a SIGKILL-shaped exit (137) whose scope OOM-killed a process or
/// touched its limit (`ram_peaks::ScopeMemory::hit_ceiling`). Deterministic —
/// the same work in the same scope hits the same ceiling — so it takes the
/// fast-fail brake however long it ran ([`Effect::FastFailLadder`] on a
/// Builder step, [`Effect::FastFailWindow`] on any other), and the park names
/// the ceiling and the peak. Daemon-synthesized from the scope's cgroup, not
/// an outcome-line token.
pub const MEMORY_CEILING: &str = "memory_ceiling";

/// `noop` reasons that waited on something outside the item, or stopped on a
/// session-placement miss; they are not runs for the repeat cap, and they
/// cool down for [`LedgerConfig::refusal_cooldown`] rather than the no-op
/// hour (#12042): CI that concludes in minutes should get its Judge back in
/// minutes. The draw normally keeps such a step out already (`gather`'s CI
/// hold); this is the backstop for a pending read the hold missed or that
/// started after it. `broker_unavailable` (#16588) is a Champion merge step
/// whose session could not reach the status broker its target requires: the
/// step's placement was wrong, not the item. `host_checkout_required`
/// (#16710) is the same miss for a protected merge's revert watch.
pub const EXTERNAL_WAIT_NOOPS: [&str; 4] = [
    "ci_pending",
    BROKER_UNAVAILABLE,
    HOST_CHECKOUT_REQUIRED,
    BASE_CONFLICT,
];

/// The reason of a Champion merge step that rejected its PR while the PR
/// conflicts with its base, or while GitHub has not said whether it does
/// (#17691). The PR waits for Doctor, not for another merge attempt. The step's
/// settle gives it (`super::conflict_rejection`); it is never an outcome-line
/// token.
pub const BASE_CONFLICT: &str = "base_conflict";

/// The reason of a Champion merge step whose execution context could not
/// resolve or probe the status broker its target requires (#16588): the
/// token `champion-targeted.md` has the step name, and the spawn names when
/// no host-checkout runtime could take the step. The captain holds nothing
/// for it and the repeat cap does not count it.
pub const BROKER_UNAVAILABLE: &str =
    crate::forge_merge_queue::status_route::BROKER_UNAVAILABLE_REASON;

/// The reason of a Champion merge step that met a protected merge in a
/// private seat, which cannot register the revert watch (#16710), or that no
/// host-checkout runtime could take. Handled exactly as [`BROKER_UNAVAILABLE`].
pub const HOST_CHECKOUT_REQUIRED: &str =
    crate::main_ci_watch::placement::HOST_CHECKOUT_REQUIRED_REASON;

/// The typed placement misses a Champion stop names with `reason=`: the
/// session was wrong for the step, so the item is charged nothing.
pub const PLACEMENT_MISSES: [&str; 2] = [BROKER_UNAVAILABLE, HOST_CHECKOUT_REQUIRED];

/// Base of a PR step's fast-fail window, doubled per consecutive fast
/// failure (the #4485 ladder's default base).
pub const PR_FAST_FAIL_BASE: Duration =
    Duration::from_secs(crate::sweep_registry::DEFAULT_DISPATCH_BACKOFF_BASE_SECS);

/// #11868's four outcome classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OutcomeClass {
    Verdict,
    Noop,
    Refused,
    Failed,
}

impl OutcomeClass {
    /// The wire name (`class=` on the outcome line).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verdict => "verdict",
            Self::Noop => "noop",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "verdict" => Some(Self::Verdict),
            "noop" => Some(Self::Noop),
            "refused" => Some(Self::Refused),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One step's outcome: a class and its reason token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    pub class: OutcomeClass,
    /// The reason token (`snake_case`), with `-` read as `_` on both line
    /// shapes: Champion's outcome word (`head-moved` → `head_moved`) and a
    /// `LOOM_STEP_OUTCOME` reason (`ci-pending` → `ci_pending`, #13500), so
    /// the [`EXTERNAL_WAIT_NOOPS`] match holds however the role spells it.
    pub reason: String,
    /// The pinned head on a Champion PR hold decision, when the session reported it.
    pub evaluated_head: Option<String>,
    /// Bounded gate from a Champion stop, separate from its outcome word.
    pub champion_gate: Option<String>,
}

impl StepOutcome {
    #[must_use]
    pub fn new(class: OutcomeClass, reason: &str) -> Self {
        Self {
            class,
            reason: reason.to_string(),
            evaluated_head: None,
            champion_gate: None,
        }
    }

    fn worker_caused(&self) -> bool {
        self.class == OutcomeClass::Noop
            && self
                .champion_gate
                .as_deref()
                .is_some_and(worker_caused_gate)
    }
}

/// Champion's outcome word folded onto the four classes (module doc). `on_pr`
/// is `--pr` mode; `None` for a word outside that mode's set.
#[must_use]
pub fn champion_outcome(on_pr: bool, outcome: &str) -> Option<StepOutcome> {
    use OutcomeClass::{Failed, Noop, Refused, Verdict};
    let class = match (on_pr, outcome) {
        (true, "merged" | "rejected" | "triaged" | "triage-blocked" | "triage-operator")
        | (false, "promoted" | "revise" | "operator" | "closed") => Verdict,
        (true, "held" | "requeued" | "skipped") | (false, "blocked") => Noop,
        (true, "head-moved") | (_, "not-eligible") => Refused,
        (true, "failed") => Failed,
        _ => return None,
    };
    Some(StepOutcome::new(class, &outcome.replace('-', "_")))
}

/// `key=value` fields of one outcome line. The value is
/// [`token_value`]`(`v`)`: framing characters a runtime wraps the line in end
/// the value instead of riding in it. Used for `LOOM_STEP_OUTCOME` lines
/// that can still carry raw runtime framing.
pub(crate) fn fields(rest: &str) -> BTreeMap<&str, &str> {
    rest.split_whitespace()
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k, token_value(v))))
        .collect()
}

/// One dispatch's own text in an append-mode per-item log (#14874). Each
/// dispatch's spawn writes a header line
/// ([`crate::sweep_registry::DISPATCH_HEADER_MARKER`]) naming its
/// `sweep_id`, then the launch's output; the next dispatch appends its own
/// header after it. An outcome read bounded by the next header reads only
/// the dispatch that produced it; unbounded, it takes a later dispatch's
/// result for the requested one, the defect this closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchSection<'a> {
    /// The requested dispatch's own section: from its header line to the
    /// next header or end of log.
    Section(&'a str),
    /// The log carries dispatch headers; none names this sweep. No evidence
    /// may be read — not another dispatch's outcome, not its refusal text.
    Absent,
    /// The log carries no dispatch header at all: launch-time text written
    /// before any dispatch (a seat-preparation refusal), which routing's
    /// headerless launch-refusal fallback reads whole.
    Headerless(&'a str),
}

/// Select `sweep_id`'s own section of an append-mode per-item log: the text
/// after its dispatch header, bounded by the next header or end of text. A
/// line is a header only where it **starts with**
/// [`crate::sweep_registry::DISPATCH_HEADER_MARKER`] — a transcript mention
/// of `sweep_id=` is transcript, not a header — and it names the sweep only
/// where the complete `sweep_id=` field equals `sweep_id`, so an id that is
/// a prefix of another's does not match. Pure.
#[must_use]
pub fn dispatch_section<'a>(text: &'a str, sweep_id: &str) -> DispatchSection<'a> {
    match dispatch_bounds(text.as_bytes(), sweep_id) {
        Ok(range) => DispatchSection::Section(&text[range]),
        Err(MissingSection::Absent) => DispatchSection::Absent,
        Err(MissingSection::Headerless) => DispatchSection::Headerless(text),
    }
}

enum MissingSection {
    Absent,
    Headerless,
}

/// Locate a dispatch before decoding its output. An unmatched log reports
/// whether it contained any dispatch headers.
fn dispatch_bounds(bytes: &[u8], sweep_id: &str) -> Result<std::ops::Range<usize>, MissingSection> {
    let marker = crate::sweep_registry::DISPATCH_HEADER_MARKER.as_bytes();
    let mut section = None;
    let mut missing = MissingSection::Headerless;
    let mut cursor = 0;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        let next = cursor + line.len();
        if line.starts_with(marker) {
            if let Some(start) = section {
                return Ok(start..cursor);
            }
            missing = MissingSection::Absent;
            if std::str::from_utf8(line).is_ok_and(|header| {
                header
                    .split_whitespace()
                    .any(|field| field.strip_prefix("sweep_id=") == Some(sweep_id))
            }) {
                section = Some(next);
            }
        }
        cursor = next;
    }
    section.map(|start| start..bytes.len()).ok_or(missing)
}

pub(crate) fn read_dispatch_region(path: &std::path::Path, sweep_id: &str) -> Option<String> {
    if sweep_id.is_empty() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let range = dispatch_bounds(&bytes, sweep_id).ok()?;
    Some(String::from_utf8_lossy(&bytes[range]).into_owned())
}

/// A framing-tolerant `key=value` value: the token's first run of value
/// characters (`A-Za-z0-9_-`, the union of every field's own shape). The
/// three observed framings of an outcome line (#14168) — bare, backticked,
/// inside a JSON text event — all leave the value's characters intact and
/// glue framing onto it (`` `verdict` ``, `verdict"}`, `pr_opened\n"}` as a
/// literal JSON escape); the run ends at the first character that cannot be
/// part of a value, whatever the wrapper added. Shared by both outcome-line
/// parsers (`step_spawn::capture` and this module) so they cannot diverge.
#[must_use]
pub fn token_value(token: &str) -> &str {
    fn is_value_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_' || c == '-'
    }
    let rest = token.trim_start_matches(|c| !is_value_char(c));
    match rest.find(|c| !is_value_char(c)) {
        Some(end) => &rest[..end],
        None => rest,
    }
}

/// The outcome a step session reported for `(target, step)`: the **last**
/// `LOOM_STEP_OUTCOME` (or, for a Champion step, `CHAMPION-STEP`) line in
/// `output` that names this role and target. A line for another role, mode or
/// target, an unknown class or Champion word, is not this step's. A
/// `LOOM_STEP_OUTCOME` line without `reason=` reads as [`UNCLASSIFIED`].
/// For `LOOM_STEP_OUTCOME`, the prefix may sit anywhere in the line to
/// support JSON text events (#14168). Champion instead reads the terminal
/// line of the assistant's reply and checks its mode and target.
///
/// Advisory only: [`classify`] decides with the forge post-state.
#[must_use]
pub fn parse_outcome_line(output: &str, step: StepRole, target: u32) -> Option<StepOutcome> {
    if step.role_name() == "champion" {
        return parse_champion_line(output, step, target).map(|(outcome, _)| outcome);
    }
    output.lines().rev().find_map(|line| {
        let line = line.trim();
        let at = line.find(OUTCOME_LINE_PREFIX)?;
        let f = fields(&line[at + OUTCOME_LINE_PREFIX.len()..]);
        if f.get("role") != Some(&step.role_name())
            || f.get("target")?.parse::<u32>().ok()? != target
        {
            return None;
        }
        let class = OutcomeClass::parse(f.get("class")?)?;
        Some(StepOutcome::new(
            class,
            &f.get("reason")
                .copied()
                .unwrap_or(UNCLASSIFIED)
                .replace('-', "_"),
        ))
    })
}

enum ReplyEvent<'a> {
    Text(&'a str),
    Boundary,
    Metadata,
}

impl<'a> From<Option<&'a str>> for ReplyEvent<'a> {
    fn from(text: Option<&'a str>) -> Self {
        text.map_or(Self::Boundary, Self::Text)
    }
}

/// Read the text of a Claude or Pi assistant message that ended its turn.
fn completed_message_text(message: &serde_json::Value) -> Option<&str> {
    use serde_json::Value;

    let stop = message["stop_reason"]
        .as_str()
        .or_else(|| message["stopReason"].as_str());
    let blocks = message["content"].as_array()?;
    if !matches!(stop, None | Some("end_turn" | "stop_sequence" | "stop"))
        || blocks
            .iter()
            .any(|block| matches!(block["type"].as_str(), Some("tool_use" | "toolCall")))
    {
        return None;
    }
    blocks
        .iter()
        .rev()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .find(|text| !text.trim().is_empty())
}

/// Select a decoder for logs written before the launcher recorded its mode.
fn legacy_event_runtime(event: &serde_json::Value) -> Option<&'static str> {
    if event["event"].is_string() {
        return Some("agy");
    }
    if event["role"].is_string() {
        return Some("kimi");
    }
    match event["type"].as_str()? {
        "thread.started" | "turn.started" | "turn.failed" | "item.started" | "item.updated"
        | "item.completed" => Some("codex"),
        "assistant" | "result" | "system" | "user" => Some("claude"),
        "message_start"
        | "message_end"
        | "tool_execution_start"
        | "tool_execution_end"
        | "agent_start"
        | "turn_start" => Some("pi"),
        "text" | "step_start" | "step-start" | "step_finish" | "step-finish" | "tool_use"
        | "tool-use" | "session" => Some("opencode"),
        _ => None,
    }
}

/// Terminal assistant output and events that rule out using an earlier reply.
fn reply_event<'a>(event: &'a serde_json::Value, runtime: Option<&str>) -> ReplyEvent<'a> {
    use crate::opencode_finish::event_string;
    use ReplyEvent::{Boundary, Metadata};

    let kind = event["type"].as_str();
    if kind == Some("error") {
        return Boundary;
    }
    match runtime.or_else(|| legacy_event_runtime(event)) {
        Some("agy") => match event["event"].as_str() {
            Some("result") if event["result"]["status"] == "SUCCESS" => {
                event["result"]["response"].as_str().into()
            }
            Some("result" | "init") => Boundary,
            _ => Metadata,
        },
        Some("kimi") => match event["role"].as_str() {
            Some("assistant")
                if event["tool_calls"]
                    .as_array()
                    .is_none_or(|calls| calls.is_empty()) =>
            {
                event["content"].as_str().into()
            }
            Some("assistant" | "tool" | "user") => Boundary,
            _ => Metadata,
        },
        Some("codex") => match kind {
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                let item = &event["item"];
                // Older Codex events have no phase. A phased message that
                // precedes a final answer cannot settle an interrupted turn.
                if item["phase"].is_null() || item["phase"] == "final_answer" {
                    item["text"].as_str().into()
                } else {
                    Boundary
                }
            }
            Some(
                "thread.started" | "turn.started" | "turn.failed" | "item.started" | "item.updated"
                | "item.completed",
            ) => Boundary,
            _ => Metadata,
        },
        Some("claude") => match kind {
            // Claude emits an assistant event when a text block closes,
            // while the turn can still be interrupted before its result.
            Some("assistant") if !event["message"]["stop_reason"].is_string() => Boundary,
            Some("assistant") => completed_message_text(&event["message"]).into(),
            Some("result")
                if event["is_error"] != true
                    && matches!(event["subtype"].as_str(), None | Some("success")) =>
            {
                // Single-result mode carries the only copy of the reply.
                match event["result"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                {
                    Some(text) => ReplyEvent::Text(text),
                    None => Metadata,
                }
            }
            Some("result" | "user") => Boundary,
            Some("system") if event["subtype"] == "init" => Boundary,
            _ => Metadata,
        },
        Some("pi") => match kind {
            Some("message_end") if event["message"]["role"] == "assistant" => {
                completed_message_text(&event["message"]).into()
            }
            Some(
                "message_start"
                | "message_end"
                | "tool_execution_start"
                | "tool_execution_end"
                | "agent_start"
                | "turn_start",
            ) => Boundary,
            _ => Metadata,
        },
        Some("opencode") => match kind {
            Some("text") => event_string(event, &["text"]).into(),
            Some("step_finish" | "step-finish")
                if matches!(event_string(event, &["reason"]), None | Some("stop")) =>
            {
                Metadata
            }
            Some(
                "step_start" | "step-start" | "step_finish" | "step-finish" | "tool_use"
                | "tool-use" | "session",
            ) => Boundary,
            _ => Metadata,
        },
        None if kind.is_none() => event["text"].as_str().into(),
        _ => Metadata,
    }
}

#[derive(Clone, Copy)]
enum ReplyFormat<'a> {
    /// Historical mixed logs and already extracted status markers.
    Legacy,
    Text,
    CodexText,
    Json {
        runtime: &'a str,
    },
}

fn last_reply_line(text: &str) -> Option<&str> {
    text.trim_end().lines().next_back().map(str::trim)
}

/// Claude's JSON mode emits one result object, or (with --verbose) one
/// array of events ending in that result. Decode the whole document so
/// whitespace inside it and supervisor diagnostics after it are harmless.
fn claude_json_reply(mut output: &str) -> Option<Cow<'_, str>> {
    // A retry starts a new invocation even when it produces no document.
    if let Some((_, retry)) = output.rsplit_once("\n# LOOM_CLI_START runtime=") {
        output = retry.split_once('\n')?.1;
    }
    loop {
        output = output.trim_start();
        if output.starts_with('{')
            || output
                .strip_prefix('[')
                .is_some_and(|rest| rest.trim_start().starts_with(['{', ']']))
        {
            break;
        }
        output = output.split_once('\n')?.1;
    }
    let document = serde_json::Deserializer::from_str(output)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    let result = match document.as_array() {
        Some(events) => events.last()?,
        None => &document,
    };
    if result["type"] != "result" {
        return None;
    }
    match reply_event(result, Some("claude")) {
        ReplyEvent::Text(text) => Some(Cow::Owned(last_reply_line(text)?.to_owned())),
        _ => None,
    }
}

fn captured_stdout_reply<'a>(
    runtime: &str,
    id: &str,
    single_line: bool,
    section: &'a str,
    suffix: &'a str,
) -> Option<&'a str> {
    // The adapter names this capture before any command can print another
    // dispatch's header. Look for the matching pair after that announcement,
    // even across apparent headers. A copied opening fence cannot close it.
    let prefix = match runtime {
        "codex" => "# LOOM_CODEX_STDOUT",
        "claude" => "# LOOM_CLAUDE_STDOUT",
        _ => return None,
    };
    let begin = format!("\n{prefix}_BEGIN {id}\n");
    let end = format!("\n{prefix}_END {id}\n");
    if let Some((_, after_begin)) = suffix.split_once(&begin) {
        let (reply, _) = after_begin.split_once(&end)?;
        // A streaming tap publishes one line. A failed or interrupted launch
        // cannot borrow its closing fence from a quotation in a later dispatch.
        if single_line && reply.contains('\n') {
            return None;
        }
        return last_reply_line(reply);
    }

    // The old pair used identical fences. Keep that read within the section
    // so a later dispatch cannot repeat an old, incomplete opening fence.
    if runtime != "codex" || single_line {
        return None;
    }
    let legacy = format!("\n{prefix} {id}\n");
    let (_, after_begin) = section.split_once(&legacy)?;
    last_reply_line(after_begin.split_once(&legacy)?.0)
}

/// Compatibility launches mix Codex stdout with stderr commentary. Read the
/// transcript only up to this dispatch's successful completion.
fn completed_codex_text<'a>(output: &'a str, id: Option<&str>) -> Option<&'a str> {
    if let Some(id) = id {
        return output
            .split_once(&format!("\n# LOOM_CODEX_TEXT_END {id}\n"))
            .map(|(reply, _)| reply);
    }

    // Historical explicit text launches had no ID. Require the adapter's
    // successful terminal record at the end, after the candidate reply.
    use crate::role_runner::ratification_lane::is_wrapper_line;
    use crate::sweep_registry::crash_signals::TERMINAL_RESULT_MARKER;
    let (reply, trailer) = output.split_at(output.rfind(TERMINAL_RESULT_MARKER)?);
    let mut lines = trailer.lines();
    let record = lines.next()?;
    (reply.ends_with('\n')
        && is_wrapper_line(record)
        && ["provider=codex", "category=SUCCESS", "exit_code=0"]
            .iter()
            .all(|field| record.split_ascii_whitespace().any(|f| f == *field))
        && lines.all(|line| line.trim().is_empty() || is_launcher_trailer(line)))
    .then_some(reply)
}

/// Select the reply using the launch's runtime and declared framing. Only
/// the dispatch-local capture announcement may authorize reading its fences
/// past a line that resembles a dispatch header.
fn champion_reply<'a>(section: &'a str, suffix: &'a str) -> Option<Cow<'a, str>> {
    let mut remaining = section;
    while let Some((line, rest)) = remaining.split_once('\n') {
        remaining = rest;
        let Some(launch) = line.strip_prefix("# LOOM_CLI_START runtime=") else {
            continue;
        };
        let mut fields = launch.split_whitespace();
        let runtime = fields.next()?;
        let framing = fields.find(|field| {
            field.starts_with("stdout_capture=") || field.starts_with("output_format=")
        });
        let format = match (runtime, framing) {
            ("claude", Some("output_format=json")) => return claude_json_reply(rest),
            ("codex" | "claude", Some(field)) if field.starts_with("stdout_capture=") => {
                let id = field.strip_prefix("stdout_capture=")?;
                if id.is_empty() {
                    return None;
                }
                return captured_stdout_reply(
                    runtime,
                    id,
                    launch
                        .split_whitespace()
                        .any(|field| field == "capture_lines=1"),
                    rest,
                    &suffix[section.len() - rest.len()..],
                )
                .map(Cow::Borrowed);
            }
            ("codex", Some("output_format=text")) => {
                let id = fields.find_map(|f| f.strip_prefix("completion_id="));
                return terminal_reply_line(
                    completed_codex_text(rest, id)?,
                    ReplyFormat::CodexText,
                );
            }
            // Older Freehand launches also printed the already-decoded summary.
            (_, Some("output_format=text")) | ("freehand", None) => ReplyFormat::Text,
            (_, Some("output_format=json" | "output_format=stream-json"))
            | ("agy" | "opencode" | "pi" | "kimi", None) => ReplyFormat::Json { runtime },
            (_, Some("output_format=unknown")) => return None,
            _ => ReplyFormat::Legacy,
        };
        return terminal_reply_line(rest, format);
    }
    terminal_reply_line(section, ReplyFormat::Legacy)
}

/// The last nonblank line of the reply. A later reply, failed turn or
/// unfinished tool call ends the search even if an earlier message had a
/// valid marker. JSON lines are decoded only in a structured or legacy log.
fn terminal_reply_line<'a>(output: &'a str, format: ReplyFormat<'_>) -> Option<Cow<'a, str>> {
    use crate::role_runner::ratification_lane::is_wrapper_line;

    let codex_transcript = matches!(format, ReplyFormat::Legacy | ReplyFormat::CodexText);
    let all: Vec<&str> = output.lines().map(str::trim).collect();
    // Older plain Codex adapters combined streams as they arrived. Stdout
    // could land between the stderr token header and its count.
    let token_count = codex_transcript
        .then(|| all.iter().rposition(|line| *line == "tokens used"))
        .flatten()
        .and_then(|header| {
            (header + 1..all.len()).find(|&i| {
                all[i].starts_with(|c: char| c.is_ascii_digit())
                    && all[i].bytes().all(|b| b.is_ascii_digit() || b == b',')
            })
        });
    for (idx, &line) in all.iter().enumerate().rev() {
        if line.is_empty() || Some(idx) == token_count {
            continue;
        }
        // A wrapper may have retried the CLI. A retry without a reply
        // must not inherit an outcome from its predecessor.
        if line.starts_with("# LOOM_CLI_START runtime=") {
            return None;
        }
        let candidate = match format {
            ReplyFormat::Json { .. } | ReplyFormat::Legacy if line.starts_with('{') => {
                let runtime = match format {
                    ReplyFormat::Json { runtime } => Some(runtime),
                    _ => None,
                };
                let event: serde_json::Value = serde_json::from_str(line).ok()?;
                match reply_event(&event, runtime) {
                    ReplyEvent::Metadata => continue,
                    ReplyEvent::Boundary => return None,
                    ReplyEvent::Text(text) => Cow::Owned(last_reply_line(text)?.to_owned()),
                }
            }
            // Transport diagnostics share the log with the CLI's JSON
            // stream, but only the events can supply a reply in this mode.
            ReplyFormat::Json { .. } => continue,
            _ if is_wrapper_line(line) || is_launcher_trailer(line) => continue,
            _ => Cow::Borrowed(line),
        };
        return (!codex_transcript || !plain_line_is_tool_output(&all[..idx])).then_some(candidate);
    }
    None
}

/// Launcher and transport diagnostics written after the runtime exits.
fn is_launcher_trailer(line: &str) -> bool {
    line.starts_with(crate::worker_spawn::egress_proxy::registry::USAGE_MARKER_PREFIX.trim_end())
        || line.starts_with(crate::session_exec::journal_relay::DRAIN_FAILURE_PREFIX)
        || (line.starts_with("model alias \"") && line.contains("\" resolved to \""))
}

/// Whether the nearest preceding marker of a legacy plain Codex transcript
/// marks this line as a shell command result.
fn plain_line_is_tool_output(before: &[&str]) -> bool {
    for line in before.iter().rev() {
        if matches!(*line, "codex" | "tokens used" | "user" | "thinking") {
            return false;
        }
        if *line == "exec" || is_exec_result_header(line) {
            return true;
        }
    }
    false
}

/// A Codex exec result header such as "succeeded in 12ms:" or "exited 1 in 0ms:".
fn is_exec_result_header(line: &str) -> bool {
    line.ends_with(':')
        && (line.starts_with("succeeded in ")
            || line
                .strip_prefix("exited ")
                .is_some_and(|rest| rest.contains(" in ")))
}

pub(crate) fn champion_dispatch_line<'a>(text: &'a str, sweep_id: &str) -> Option<Cow<'a, str>> {
    let bounds = dispatch_bounds(text.as_bytes(), sweep_id).ok()?;
    champion_reply(&text[bounds.clone()], &text[bounds.start..])
}

/// Keep the terminal status before staging so the log-tail limit cannot
/// discard it. The selection also retains a marker with malformed fields.
pub(crate) fn champion_dispatch_marker<'a>(text: &'a str, sweep_id: &str) -> Option<Cow<'a, str>> {
    let line = champion_dispatch_line(text, sweep_id)?;
    champion_marker_fields(&line)?;
    Some(line)
}

fn champion_marker_fields(line: &str) -> Option<&str> {
    let marker = match line.strip_prefix('`') {
        Some(inner) => inner.strip_suffix('`')?,
        None => line,
    };
    let rest = marker.strip_prefix(CHAMPION_LINE_PREFIX)?;
    rest.starts_with(char::is_whitespace).then_some(rest)
}

pub(crate) struct ChampionStatus {
    /// Empty when the terminal line identifies the step but omits its outcome.
    pub(crate) outcome: String,
    pub(crate) reason: Option<String>,
    head: Option<String>,
}

/// Select the terminal status before interpreting its outcome. The semantic
/// projector needs to distinguish an absent line from a missing outcome.
pub(crate) fn champion_status(output: &str, on_pr: bool, target: u32) -> Option<ChampionStatus> {
    let line = champion_reply(output, output)?;
    champion_status_line(&line, on_pr, target)
}

fn champion_status_line(line: &str, on_pr: bool, target: u32) -> Option<ChampionStatus> {
    // The reply has already been decoded and unwrapped. Match entire fields
    // so an invalid word such as `held/requeued` stays unknown.
    let f: BTreeMap<_, _> = champion_marker_fields(line)?
        .split_whitespace()
        .filter_map(|token| token.split_once('='))
        .collect();
    let want_mode = if on_pr { "pr" } else { "issue" };
    if f.get("mode") != Some(&want_mode) || f.get("item")?.parse::<u32>().ok()? != target {
        return None;
    }
    Some(ChampionStatus {
        outcome: f.get("outcome").copied().unwrap_or_default().to_owned(),
        reason: f.get("reason").map(|value| (*value).to_owned()),
        head: f
            .get("head")
            .copied()
            .filter(|sha| sha.len() == 40 && super::reeval_ladder::valid_sha(sha))
            .map(str::to_owned),
    })
}

/// A Champion step's terminal `CHAMPION-STEP` line for `(target, step)`, as
/// [`parse_outcome_line`] reads it, beside the raw `reason=` token the line
/// named, if any (#16720). The token is unvalidated free text: a reader that
/// records it bounds it first (`step_verdict::champion::stop_reason`).
#[must_use]
pub fn parse_champion_line(
    output: &str,
    step: StepRole,
    target: u32,
) -> Option<(StepOutcome, Option<String>)> {
    let reply = champion_reply(output, output)?;
    parse_champion_reply(&reply, step, target).map(|report| (report.outcome, report.reason))
}

pub(crate) struct ChampionReply {
    pub(crate) outcome: StepOutcome,
    /// The reported word, including when the outcome folds to a placement miss.
    pub(crate) word: String,
    pub(crate) reason: Option<String>,
}

/// Interpret one already decoded reply line. Its contents may themselves be
/// JSON quoted by the assistant, so this does not decode a second time.
pub(crate) fn parse_champion_reply(
    line: &str,
    step: StepRole,
    target: u32,
) -> Option<ChampionReply> {
    let status = champion_status_line(line, step.acts_on_pr(), target)?;
    let mut outcome = champion_outcome(step.acts_on_pr(), &status.outcome)?;
    if step.acts_on_pr() && outcome.reason == "held" {
        outcome.evaluated_head = status.head;
    }
    // #16588, #16710: preserve a typed placement miss for the ledger and captain.
    if is_no_write_stop(&outcome) {
        let named = status.reason.as_deref();
        if let Some(miss) = PLACEMENT_MISSES.into_iter().find(|m| named == Some(m)) {
            outcome = StepOutcome::new(OutcomeClass::Noop, miss);
        }
    }
    if matches!(outcome.reason.as_str(), "requeued" | "skipped") {
        outcome.champion_gate = Some(crate::observability::step_verdict::champion::stop_reason(
            status.reason.as_deref(),
        ));
    }
    Some(ChampionReply {
        outcome,
        word: status.outcome,
        reason: status.reason,
    })
}

/// The post-state a classifier reads after the session exits
/// (`targeted-role-invocation.md`, "How the daemon tells them apart"). The
/// caller computes it per role from one read of the item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PostState {
    /// The item moved the way a verdict of this role moves it (a new label,
    /// a park, a linked PR, ...).
    pub moved: bool,
    /// The item was closed during the step.
    pub closed: bool,
    /// The step's claim (label or lease) is still held after exit.
    pub claim_held: bool,
    /// A Builder step's own `.no-changes-needed` marker was in its worktree
    /// at exit, so its claim release released the claim on the marker's
    /// behalf (#15818): the session concluded a no-op the way `builder.md`
    /// prescribes and left the label to the engine.
    pub noop_marker: bool,
}

/// The step's outcome: the forge post-state decides, the outcome line only
/// chooses between classes the post-state allows.
///
/// - No post-state (`None`: the forge read failed) is `failed`, reason
///   `probe_failed`: the session's own line is never trusted alone. The one
///   exception is a Champion `requeued` / `skipped` (#12715): it wrote nothing
///   by contract, so there is no post-state to read, and the line stands as
///   the `noop` it is.
/// - A claim still held after exit is `failed`.
/// - A Champion `not-eligible` on an open item stays that state refusal,
///   moved or not: it wrote nothing, so the post-state's move is not its
///   own (#12541).
/// - A moved or closed item is a `verdict` (reason: the line's, else `closed`
///   for a closed item, else [`UNCLASSIFIED`]).
/// - An unchanged item takes the line's class, except that a `verdict` claim
///   the forge does not show is `failed`; no line at all is the Builder's
///   marker `noop` ([`PostState::noop_marker`], #15818), else `failed`
///   ([`UNCLASSIFIED`]).
/// - Outside this table: the PR a Builder step's claim release opened from
///   its pushed branch replaces the classification altogether
///   (`step_end::run_of`, #17036): [`PR_RECOVERED`] is a `verdict` the forge
///   need not be asked to confirm, and a recovery the adopt path refused
///   names the branch, [`PUSHED_NO_PR`], where the line said nothing.
#[must_use]
pub fn classify(line: Option<&StepOutcome>, post: Option<PostState>) -> StepOutcome {
    let failed_unclassified = StepOutcome::new(OutcomeClass::Failed, UNCLASSIFIED);
    let Some(post) = post else {
        return match line {
            Some(l) if is_no_write_stop(l) => l.clone(),
            _ => StepOutcome::new(OutcomeClass::Failed, PROBE_FAILED),
        };
    };
    if post.claim_held {
        return match line {
            Some(l) if l.class == OutcomeClass::Failed => l.clone(),
            _ => failed_unclassified,
        };
    }
    // #12541: Champion's `not-eligible` makes no writes by contract
    // (`champion-targeted.md`), so a "moved" post-state is the label the
    // stale listing missed, not this step's work. Read as a verdict it reset
    // the pair and armed nothing, and a PR already in review was redrawn for
    // Champion on every tick. It stays a state refusal.
    if !post.closed {
        if let Some(l) = line.filter(|l| is_no_write_refusal(l)) {
            return l.clone();
        }
    }
    if post.moved || post.closed {
        let mut verdict = line.cloned().unwrap_or(failed_unclassified);
        verdict.class = OutcomeClass::Verdict;
        if post.closed && verdict.reason == UNCLASSIFIED {
            verdict.reason = "closed".into();
        }
        return verdict;
    }
    // #15818: a Builder that concluded with the marker alone wrote no line
    // (`builder.md` → "Signaling 'No Changes Needed'"). The marker stands in
    // for the line it never wrote; a line the session did write is its own
    // word, kept as for any other step.
    match line {
        Some(l) if l.class != OutcomeClass::Verdict => l.clone(),
        None if post.noop_marker => StepOutcome::new(OutcomeClass::Noop, NO_CHANGES_NEEDED),
        _ => failed_unclassified,
    }
}

/// The reason of a Builder step whose `.no-changes-needed` marker its claim
/// release found (#15818): the doc's `noop` token for the marker.
pub const NO_CHANGES_NEEDED: &str = "no_changes_needed";

/// The reason of a refusal that, by its role's contract, wrote nothing:
/// Champion's `not-eligible` (folded to `not_eligible`).
pub const NO_WRITE_REFUSAL: &str = "not_eligible";

/// The verdict reason of a Builder step whose pushed branch the daemon put
/// in a PR at the step's end (#17036): the session left its work on
/// `feature/issue-N` and exited without opening the PR. Daemon-synthesized
/// from the claim release's recovery, not an outcome-line token.
pub const PR_RECOVERED: &str = "pr_recovered";

/// The failure reason of a Builder step that pushed its branch, opened no
/// PR, and got none from the daemon's recovery (#17036): the adopt path
/// refused, so the work stays on `feature/issue-N`. It replaces
/// [`UNCLASSIFIED`], which says nothing: the step's end looked at the branch
/// and knows what it holds. Daemon-synthesized, not an outcome-line token.
pub const PUSHED_NO_PR: &str = "pushed_no_pr";

/// Whether `line` is a refusal that wrote nothing ([`NO_WRITE_REFUSAL`]).
fn is_no_write_refusal(line: &StepOutcome) -> bool {
    line.class == OutcomeClass::Refused && line.reason == NO_WRITE_REFUSAL
}

/// Whether `line` is a Champion stop that, by contract, wrote nothing and is
/// neither a failure nor a verdict: `requeued` or `skipped` (#12715), or the
/// typed placement miss they name with `reason=` (#16588, #16710).
fn is_no_write_stop(line: &StepOutcome) -> bool {
    line.class == OutcomeClass::Noop
        && matches!(
            line.reason.as_str(),
            "requeued" | "skipped" | BROKER_UNAVAILABLE | HOST_CHECKOUT_REQUIRED
        )
}

/// What the engine does with an `(item, step)` after its step ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// A verdict moved the item: the next step comes from its labels.
    Advance,
    /// The item's issue was closed (landed): reclassify it, and never draw a
    /// Builder step on it again.
    Landed,
    /// A state refusal: the listing was stale; reclassify the item.
    Reclassify,
    /// The provider refused the launch ([`PROVIDER_EXHAUSTED`] /
    /// [`RATE_LIMITED`], #13966, #16599): the pair is charged nothing, on
    /// the first or the hundredth in a row. No window, no refusal streak, no
    /// repeat-cap run; and, since it says nothing about the item, it resets
    /// no streak another outcome built.
    Uncharged,
    /// A short `(item, step)` cooldown of this length.
    Cooldown(Duration),
    /// A fast failure on a Builder step: charge the #11854 fast-fail ladder.
    FastFailLadder,
    /// A fast failure on any other step (a PR step, Curator, Champion
    /// promotion): a ledger-local window doubling per
    /// consecutive fast failure from [`PR_FAST_FAIL_BASE`], capped at
    /// [`MAX_SHORT_COOLDOWN`]. Never the issue quarantine, whose park and
    /// release (`loom:issue` restored) are issue-only. The base and cap are
    /// fixed values, not the `dispatchBackoff` config: this is the ledger's
    /// own brake, so turning `dispatchBackoff` off does not turn it off.
    FastFailWindow,
    /// A slow failure: counted toward the repeat cap only (the watchdogs own
    /// slow deaths).
    Failed,
    /// Champion re-evaluation left the item held or blocked: advance the
    /// 1 h → 7 d ladder on the forge ([`super::reeval_ladder`]).
    ForgeLadder,
    /// The claim was lost to a peer: redraw, and count it. A second one in a
    /// row on the pair arms the refusal cooldown (module doc).
    Redraw,
}

/// The ledger's knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerConfig {
    pub noop_cooldown: Duration,
    pub refusal_cooldown: Duration,
    pub repeat_cap: usize,
    pub repeat_window: Duration,
    /// A `failed` step that ran less than this is a fast failure.
    pub fast_fail_window: Duration,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self {
            noop_cooldown: DEFAULT_NOOP_COOLDOWN,
            refusal_cooldown: DEFAULT_REFUSAL_COOLDOWN,
            repeat_cap: DEFAULT_REPEAT_CAP,
            repeat_window: DEFAULT_REPEAT_WINDOW,
            fast_fail_window: Duration::from_secs(
                u64::try_from(crate::sweep_registry::FAST_FAIL_WINDOW_SECS).unwrap_or(120),
            ),
        }
    }
}

/// The effect of `outcome` on a `step` that ran for `ran_for`. Pure.
#[must_use]
pub fn effect_of(
    step: StepRole,
    outcome: &StepOutcome,
    ran_for: Duration,
    cfg: &LedgerConfig,
) -> Effect {
    let reason = outcome.reason.as_str();
    if step.role_name() == "champion" && matches!(reason, "held" | "blocked") {
        return Effect::ForgeLadder;
    }
    if outcome.worker_caused() {
        let max = if reason == "requeued" {
            DEFAULT_CI_WAIT
        } else {
            DEFAULT_NO_PROGRESS_LADDER[0]
        };
        return Effect::Cooldown(cfg.noop_cooldown.min(max));
    }
    if outcome.class == OutcomeClass::Failed && reason == SANDBOX_UNAVAILABLE {
        return Effect::Uncharged;
    }
    match outcome.class {
        OutcomeClass::Verdict if reason == "closed" && !step.acts_on_pr() => Effect::Landed,
        OutcomeClass::Verdict => Effect::Advance,
        OutcomeClass::Noop if EXTERNAL_WAIT_NOOPS.contains(&reason) => {
            Effect::Cooldown(cfg.refusal_cooldown)
        }
        OutcomeClass::Noop => Effect::Cooldown(cfg.noop_cooldown),
        OutcomeClass::Refused => match reason {
            "pool_gate" | "claimed" => Effect::Cooldown(cfg.refusal_cooldown),
            // #15972: a Judge step refused at spawn for CI still running at
            // its head — the `ci_pending` no-op's wait, caught before the
            // session — takes that no-op's cooldown.
            "ci_pending" => Effect::Cooldown(cfg.refusal_cooldown),
            // #16588: a Champion merge step refused at spawn because no
            // host-checkout session could take it — the same short wait, so
            // the PR is asked once per cooldown and placed elsewhere.
            // #16710: likewise a protected merge that needs a host checkout.
            BROKER_UNAVAILABLE | HOST_CHECKOUT_REQUIRED => Effect::Cooldown(cfg.refusal_cooldown),
            "claim_lost" => Effect::Redraw,
            PROVIDER_EXHAUSTED | RATE_LIMITED => Effect::Uncharged,
            _ => Effect::Reclassify,
        },
        // #16273: a death at the memory ceiling is deterministic whatever its
        // run time, so it takes the fast-fail brake and never the repeat
        // cap's unbacked retries.
        OutcomeClass::Failed if reason == MEMORY_CEILING && step == StepRole::Builder => {
            Effect::FastFailLadder
        }
        OutcomeClass::Failed if reason == MEMORY_CEILING => Effect::FastFailWindow,
        OutcomeClass::Failed if ran_for < cfg.fast_fail_window && step == StepRole::Builder => {
            Effect::FastFailLadder
        }
        OutcomeClass::Failed if ran_for < cfg.fast_fail_window => Effect::FastFailWindow,
        OutcomeClass::Failed => Effect::Failed,
    }
}

/// Why an `(item, step)` is cooling down.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CooldownCause {
    Noop,
    Refused,
    FastFail,
    Landed,
    RepeatCap,
    /// The Champion re-evaluation ladder: a rung read from the item's body,
    /// or this host's mirror of the marker it wrote there. One gate, so one
    /// name for both (#17408).
    ForgeLadder,
    /// A forge ladder marker that could not be written (#12516): the rung's
    /// window, held here instead. Unlike [`Self::ForgeLadder`] it is restored
    /// after a restart, since the forge has nothing to read back.
    ForgeLadderFallback,
    /// A captain's `cooldown` refusal (#12704): its hold, so the next tick
    /// does not ask again before it ends.
    CaptainHold,
    /// The wait a rate-limited step's relaunch is held for (#16601): until
    /// the refused key's own deadline, so the pair is not relaunched on
    /// another key or runtime, and the relaunch that follows runs in the
    /// worktree the refused launch left.
    RateLimitRetry,
    /// Nothing recorded why the window was armed (#17408): a persisted
    /// window with no cause. Never written to the ledger file, where an
    /// absent cause already says it.
    #[serde(skip)]
    Unknown,
}

impl CooldownCause {
    /// The snake_case wire name (identical to the serde form), for the log
    /// line that names why a step was not drawn (#16798) and the
    /// `gate_source` of its `eta.dispatch_state` row (#17408).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Noop => "noop",
            Self::Refused => "refused",
            Self::FastFail => "fast_fail",
            Self::Landed => "landed",
            Self::RepeatCap => "repeat_cap",
            Self::ForgeLadder => "forge_ladder",
            Self::ForgeLadderFallback => "forge_ladder_fallback",
            Self::CaptainHold => "captain_hold",
            Self::RateLimitRetry => "rate_limit_retry",
            Self::Unknown => "unknown",
        }
    }
}

/// The window in force on an `(item, step)`: when it ends, and what armed it
/// (#17408). The three travel together, so the source named is always the
/// source of the end shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gate {
    pub until: DateTime<Utc>,
    pub source: CooldownCause,
    /// The step whose run armed a [`CooldownCause::CaptainHold`], when the
    /// captain said: Champion's merge and hold re-evaluation share one
    /// [`StepRole`], so the pair's key cannot tell them apart. `None` for
    /// every other source.
    pub arming_step: Option<Step>,
}

impl Gate {
    pub(super) fn new(until: DateTime<Utc>, source: CooldownCause) -> Self {
        Self {
            until,
            source,
            arming_step: None,
        }
    }
}

/// Counters the ledger keeps (for `pick.decision` and the gates).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerCounters {
    /// Outcomes recorded, by class.
    pub by_class: BTreeMap<OutcomeClass, u64>,
    /// `refused` / `claim_lost` redraws.
    pub claim_lost: u64,
    /// Times the repeat cap armed a cooldown.
    pub repeat_capped: u64,
}

/// A copy of a captain refusal, bound to the claim this worker made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CaptainHold {
    until: DateTime<Utc>,
    revision: Option<u64>,
    /// The step whose release armed the hold, when the captain named one
    /// (#17408).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "known_step"
    )]
    arming_step: Option<Step>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon_version: Option<Version>,
}

/// A local worker stop's own window. It stays independent of the item's
/// cooldown and the captain's cached answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct WorkerHold {
    until: DateTime<Utc>,
    daemon_version: Option<Version>,
}

fn supersedes(current: Option<Version>, stopped: Option<Version>) -> bool {
    current
        .zip(stopped)
        .is_some_and(|(current, stopped)| current > stopped)
}

/// A step this build does not know reads as none, so a file written by a
/// newer daemon keeps its hold.
fn known_step<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Step>, D::Error> {
    use serde::Deserialize;
    let step = Option::<serde_json::Value>::deserialize(de)?;
    Ok(step.and_then(|step| serde_json::from_value(step).ok()))
}

#[derive(Debug, Clone, Default)]
struct Entry {
    /// Non-verdict runs inside the repeat window, oldest first.
    runs: Vec<DateTime<Utc>>,
    /// The last successfully written ladder marker, capped locally at 24 hours.
    mirror: Option<super::reeval_ladder::Reeval>,
    captain: Option<CaptainHold>,
    worker_hold: Option<WorkerHold>,
    /// Independent cooldowns remain in force when the PR leaves the mirrored head.
    until: Option<(DateTime<Utc>, CooldownCause)>,
    /// Consecutive fast failures of a non-Builder step ([`Effect::FastFailWindow`]):
    /// any other outcome on the pair resets it.
    fast_fails: u32,
    /// The last state refusal's (or `claim_lost`'s) reason, how many
    /// identical ones in a row, and when the last one was recorded (module
    /// doc, "Repeated state refusals"). Any other outcome on the pair resets
    /// it.
    refusals: Option<(String, u32, DateTime<Utc>)>,
    /// #16601: the relaunch a rate-limited end left the pair waiting for
    /// (`super::rate_limit_retry`), while one is pending.
    relaunch: Option<super::rate_limit_retry::Relaunch>,
}

impl Entry {
    fn window(&self, head: Option<&str>) -> Option<Gate> {
        self.window_for_draw(head, None, None)
    }

    fn window_for_draw(
        &self,
        head: Option<&str>,
        observation: Option<super::reeval_ladder::HoldObservation>,
        revision: Option<u64>,
    ) -> Option<Gate> {
        let mirror = self
            .mirror
            .as_ref()
            .filter(|r| r.binds_for_draw(head, observation))
            .map(|r| Gate::new(r.next, CooldownCause::ForgeLadder));
        let captain = self
            .captain
            .filter(|c| revision.is_none() || revision == c.revision)
            .map(|c| Gate {
                arming_step: c.arming_step,
                ..Gate::new(c.until, CooldownCause::CaptainHold)
            });
        self.until
            .map(|(until, cause)| Gate::new(until, cause))
            .into_iter()
            .chain(mirror)
            .chain(captain)
            .chain(
                self.worker_hold
                    .map(|hold| Gate::new(hold.until, CooldownCause::Noop)),
            )
            .max_by_key(|gate| gate.until)
    }
}

/// Whether `outcome` is a run for the repeat cap (module doc).
#[must_use]
pub fn counts_as_run(outcome: &StepOutcome) -> bool {
    if outcome.class == OutcomeClass::Failed && outcome.reason == SANDBOX_UNAVAILABLE {
        return false;
    }
    match outcome.class {
        OutcomeClass::Refused => false,
        OutcomeClass::Noop => {
            !outcome.worker_caused() && !EXTERNAL_WAIT_NOOPS.contains(&outcome.reason.as_str())
        }
        OutcomeClass::Verdict | OutcomeClass::Failed => true,
    }
}

/// One `(item, step)` pair's durable part: its repeat-cap runs and its
/// window in force ([`OutcomeLedger::persisted`], #12251).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedPair {
    pub item: u32,
    pub step: StepRole,
    #[serde(default)]
    pub runs: Vec<DateTime<Utc>>,
    #[serde(default)]
    pub until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub cause: Option<CooldownCause>,
    /// Marks a [`CooldownCause::ForgeLadderFallback`] window (#12524). It is
    /// written as `cause: forge_ladder` plus this flag, so a daemon older than
    /// #12516, which cannot parse the `forge_ladder_fallback` cause and would
    /// discard the whole file, reads a plain ladder window instead. Restore
    /// still accepts the `forge_ladder_fallback` cause that #12519 wrote.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    /// Independent of local failures and the forge ladder mirror.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain: Option<CaptainHold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_hold: Option<WorkerHold>,
    /// #16802: the issue's streak of failed GLM-route Builder attempts, kept
    /// on its `(item, builder)` pair. A daemon older than #16802 ignores the
    /// field and restores an empty pair. Absent once the streak is reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glm_streak: Option<Streak>,
    /// A normal spawn refusal can set the window while a retry is pending.
    /// Older snapshots only stored a pending retry alongside its own window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spawn_refusal_window: bool,
    /// #16601: the relaunch a rate-limited end left the pair waiting for,
    /// with the window it waits in. A daemon older than #16601 ignores the
    /// field and restores the window as a plain refusal's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relaunch: Option<super::rate_limit_retry::Relaunch>,
}

/// What [`OutcomeLedger::record`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub effect: Effect,
    /// The `(item, step)`'s cooldown in force after the record, if any.
    pub cooling_until: Option<DateTime<Utc>>,
    /// The repeat cap armed (or extended) the cooldown.
    pub repeat_capped: bool,
    /// Steps of the item whose **local** cooldown a verdict lifted. The
    /// registry lifts every step's cooldown fleet-wide regardless.
    pub lifted: Vec<StepRole>,
}

fn add(at: DateTime<Utc>, d: Duration) -> DateTime<Utc> {
    at + chrono::Duration::from_std(d).unwrap_or_else(|_| chrono::Duration::zero())
}

/// The per-`(item, step)` outcome ledger of one workspace.
#[derive(Debug, Clone, Default)]
pub struct OutcomeLedger {
    cfg: LedgerConfig,
    entries: BTreeMap<(u32, StepRole), Entry>,
    counters: LedgerCounters,
    /// #16802: each issue's streak of failed GLM-route Builder attempts.
    glm_streaks: BTreeMap<u32, Streak>,
}

impl OutcomeLedger {
    #[must_use]
    pub fn new(cfg: LedgerConfig) -> Self {
        Self {
            cfg,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn config(&self) -> &LedgerConfig {
        &self.cfg
    }

    #[must_use]
    pub fn counters(&self) -> &LedgerCounters {
        &self.counters
    }

    /// #16802: the issue's streak of failed GLM-route Builder attempts.
    #[must_use]
    pub fn glm_streak(&self, item: u32) -> Option<&Streak> {
        self.glm_streaks.get(&item)
    }

    /// #16802: whether `item`'s streak of failed GLM-route Builder attempts
    /// reached [`glm_escalation::THRESHOLD`], so its next Builder draw asks
    /// the forge for the issue's inputs before deciding the Codex pin.
    #[must_use]
    pub fn glm_escalation_pending(&self, item: u32) -> bool {
        self.glm_streaks
            .get(&item)
            .is_some_and(|streak| streak.failures >= glm_escalation::THRESHOLD)
    }

    /// #16802: count a step that ran on `runtime` and ended `outcome` toward
    /// `item`'s streak of failed GLM-route Builder attempts. Only
    /// [`glm_escalation::counts`] counts: a step with no runtime (a spawn-time
    /// refusal), another role, another route, a `noop` and a state refusal all
    /// leave the streak as it is (a verdict resets it in [`Self::record`]).
    /// Inputs that moved since the last counted failure start the streak over
    /// at one.
    pub fn note_glm_failure(
        &mut self,
        item: u32,
        step: StepRole,
        runtime: Option<&str>,
        outcome: &StepOutcome,
        inputs: &Inputs,
    ) {
        if !glm_escalation::counts(step, runtime, outcome) {
            return;
        }
        let streak = self
            .glm_streaks
            .get(&item)
            .cloned()
            .unwrap_or_default()
            .after_failure(inputs);
        self.glm_streaks.insert(item, streak);
    }

    /// #16802: the Codex pin of `item`'s next Builder draw, whose issue inputs
    /// are `now`. `None` while the streak is under
    /// [`glm_escalation::THRESHOLD`]; the streak is reset when its inputs
    /// moved since the last counted failure — the work is no longer what
    /// failed, so GLM draws it again.
    pub fn resolve_glm_escalation(&mut self, item: u32, now: &Inputs) -> Option<Escalation> {
        let streak = self.glm_streaks.get(&item).cloned()?;
        if streak.earned(now) {
            return Some(streak.escalation());
        }
        if streak.inputs.changed(now) {
            self.glm_streaks.remove(&item);
        }
        None
    }

    /// Record `outcome` for `(item, step)`, which ran for `ran_for` and ended
    /// at `now`, and apply its local effect: a verdict clears the item's
    /// history, a cooldown is armed, a run is counted toward the repeat cap.
    /// The forge-side and ladder effects are the caller's (the registry).
    pub fn record(
        &mut self,
        item: u32,
        step: StepRole,
        outcome: &StepOutcome,
        ran_for: Duration,
        now: DateTime<Utc>,
    ) -> Recorded {
        *self.counters.by_class.entry(outcome.class).or_default() += 1;
        let effect = effect_of(step, outcome, ran_for, &self.cfg);
        let mut lifted = Vec::new();
        let mut repeat_capped = false;
        let counted = counts_as_run(outcome);
        match &effect {
            Effect::Advance | Effect::Landed => {
                // #16802: a verdict is a state change for the issue's GLM
                // Builder streak too.
                self.glm_streaks.remove(&item);
                let keys: Vec<_> = self
                    .entries
                    .range((item, StepRole::ALL[0])..)
                    .map(|(k, _)| *k)
                    .take_while(|(i, _)| *i == item)
                    .collect();
                for key in keys {
                    if let Some(e) = self.entries.remove(&key) {
                        if e.window(None).is_some_and(|g| g.until > now) {
                            lifted.push(key.1);
                        }
                    }
                }
                if effect == Effect::Landed {
                    self.arm(
                        item,
                        StepRole::Builder,
                        add(now, MAX_SHORT_COOLDOWN),
                        CooldownCause::Landed,
                        now,
                    );
                }
            }
            Effect::Redraw => {
                self.counters.claim_lost += 1;
                self.refusal_streak(item, step, &outcome.reason, now);
            }
            Effect::Cooldown(d) if outcome.worker_caused() => {
                if !d.is_zero() {
                    self.entries.entry((item, step)).or_default().worker_hold = Some(WorkerHold {
                        until: add(now, *d),
                        daemon_version: Version::parse(
                            crate::fleet_dispatch::worker::DAEMON_VERSION,
                        ),
                    });
                }
            }
            Effect::Cooldown(d) => {
                let cause = if outcome.class == OutcomeClass::Noop {
                    CooldownCause::Noop
                } else {
                    CooldownCause::Refused
                };
                self.arm(item, step, add(now, *d), cause, now);
            }
            Effect::FastFailWindow => {
                let entry = self.entries.entry((item, step)).or_default();
                entry.fast_fails = entry.fast_fails.saturating_add(1);
                let delay = crate::sweep_registry::backoff_delay(
                    entry.fast_fails,
                    PR_FAST_FAIL_BASE,
                    MAX_SHORT_COOLDOWN,
                );
                self.arm(item, step, add(now, delay), CooldownCause::FastFail, now);
            }
            Effect::Reclassify => {
                // Keep the admission streak when a private-seat preparation
                // refusal supplies the more specific diagnostic (#14521).
                let reason = if outcome.reason == SEAT_DIRTY {
                    "admission"
                } else {
                    &outcome.reason
                };
                self.refusal_streak(item, step, reason, now);
            }
            Effect::FastFailLadder | Effect::Failed | Effect::ForgeLadder | Effect::Uncharged => {}
        }
        // An exhausted seat is not an outcome of the pair (#13966): it leaves
        // the fast-fail and refusal streaks exactly as it found them.
        if effect == Effect::Uncharged {
            return Recorded {
                effect,
                cooling_until: self.cooling_until(item, step, now),
                repeat_capped,
                lifted,
            };
        }
        if let Some(entry) = self.entries.get_mut(&(item, step)) {
            if effect != Effect::FastFailWindow {
                entry.fast_fails = 0;
            }
            if !matches!(effect, Effect::Reclassify | Effect::Redraw) {
                entry.refusals = None;
            }
        }
        // The forge ladder is a Champion hold's brake (#12513): with rungs of
        // 1, 1, 1 h, three held verdicts fit in 24 h, and the cap would turn
        // the third rung into a day.
        if counted && !matches!(effect, Effect::Advance | Effect::Landed | Effect::ForgeLadder) {
            repeat_capped = self.count_run(item, step, now);
        }
        Recorded {
            effect,
            cooling_until: self.cooling_until(item, step, now),
            repeat_capped,
            lifted,
        }
    }

    /// A Champion hold whose forge ladder write failed (#12516): count the run
    /// toward the repeat cap, which [`Self::record`] skips for
    /// [`Effect::ForgeLadder`] because the forge ladder is that outcome's
    /// brake. With the write failing there is no forge ladder, and without
    /// the cap the item would be re-evaluated every first rung for as long as
    /// the write keeps failing. Returns whether the cap armed.
    pub fn count_failed_ladder_write(
        &mut self,
        item: u32,
        step: StepRole,
        now: DateTime<Utc>,
    ) -> bool {
        self.count_run(item, step, now)
    }

    /// Extend the pair's refusal streak by one `reason` refusal (a different
    /// reason starts a new streak); from the second identical one in a row,
    /// arm the refusal cooldown, doubling per further one, capped at
    /// [`MAX_SHORT_COOLDOWN`] (module doc, "Repeated state refusals").
    fn refusal_streak(&mut self, item: u32, step: StepRole, reason: &str, now: DateTime<Utc>) {
        let cooldown = self.cfg.refusal_cooldown;
        let entry = self.entries.entry((item, step)).or_default();
        let streak = match &entry.refusals {
            Some((last, n, _)) if last == reason => n.saturating_add(1),
            _ => 1,
        };
        entry.refusals = Some((reason.to_string(), streak, now));
        if streak >= 2 {
            let delay =
                crate::sweep_registry::backoff_delay(streak - 1, cooldown, MAX_SHORT_COOLDOWN);
            self.arm(item, step, add(now, delay), CooldownCause::Refused, now);
        }
    }

    /// Count one non-verdict run; arm the repeat-cap cooldown when the window
    /// holds `repeat_cap` of them. Returns whether it armed.
    fn count_run(&mut self, item: u32, step: StepRole, now: DateTime<Utc>) -> bool {
        let window = self.cfg.repeat_window;
        let cap = self.cfg.repeat_cap.max(1);
        let entry = self.entries.entry((item, step)).or_default();
        entry.runs.retain(|at| add(*at, window) > now);
        entry.runs.push(now);
        if entry.runs.len() < cap {
            return false;
        }
        let oldest = entry.runs[entry.runs.len() - cap];
        self.arm(item, step, add(oldest, window), CooldownCause::RepeatCap, now);
        self.counters.repeat_capped += 1;
        true
    }

    /// Mirror the marker that just replaced the previous forge rung. Its
    /// head and deadline travel together, independently of the other gates.
    pub fn mirror_ladder(
        &mut self,
        item: u32,
        rung: &super::reeval_ladder::Reeval,
        now: DateTime<Utc>,
    ) {
        let mut mirror = rung.clone();
        mirror.next = mirror.next.min(add(now, MAX_SHORT_COOLDOWN));
        self.entries.entry((item, rung.step)).or_default().mirror = Some(mirror);
    }

    /// A grant supersedes the worker's cached refusal, even if the inputs
    /// later return to the revision that received that refusal.
    pub(crate) fn clear_captain(&mut self, item: u32, step: StepRole) -> bool {
        self.entries
            .get_mut(&(item, step))
            .and_then(|e| e.captain.take())
            .is_some()
    }

    /// Replace a refusal for a different observation, and only extend one
    /// for the same observation. Other local cooldowns keep their deadlines.
    /// `arming_step` is the step the captain says armed its hold, if it did.
    pub fn arm_captain(
        &mut self,
        item: u32,
        step: StepRole,
        until: DateTime<Utc>,
        revision: Option<u64>,
        arming_step: Option<Step>,
        now: DateTime<Utc>,
    ) {
        self.cache_captain(item, step, until, revision, arming_step, None, now);
    }

    /// Cache a captain refusal, keeping its optional releasing daemon version
    /// so it can be discarded on a newer worker's restart.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cache_captain(
        &mut self,
        item: u32,
        step: StepRole,
        until: DateTime<Utc>,
        revision: Option<u64>,
        arming_step: Option<Step>,
        daemon_version: Option<Version>,
        now: DateTime<Utc>,
    ) {
        let until = until.min(add(now, MAX_SHORT_COOLDOWN));
        let entry = self.entries.entry((item, step)).or_default();
        if entry.captain.is_none_or(|c| {
            c.revision != revision || c.daemon_version != daemon_version || c.until < until
        }) {
            entry.captain = Some(CaptainHold {
                until,
                revision,
                arming_step,
                daemon_version,
            });
        }
    }

    /// Arm `(item, step)` until `until`, capped at `now + MAX_SHORT_COOLDOWN`.
    /// Extend-only: a later, shorter window never shortens one in force.
    /// Returns the window in force.
    pub fn arm(
        &mut self,
        item: u32,
        step: StepRole,
        until: DateTime<Utc>,
        cause: CooldownCause,
        now: DateTime<Utc>,
    ) -> DateTime<Utc> {
        let until = until.min(add(now, MAX_SHORT_COOLDOWN));
        if cause == CooldownCause::CaptainHold {
            self.arm_captain(item, step, until, None, None, now);
            return self.cooling_until(item, step, now).unwrap_or(until);
        }
        let entry = self.entries.entry((item, step)).or_default();
        if cause == CooldownCause::ForgeLadder {
            if entry.mirror.as_ref().is_none_or(|r| until > r.next) {
                entry.mirror = Some(super::reeval_ladder::Reeval {
                    step,
                    next: until,
                    rung: 0,
                    head: None,
                    observation: None,
                });
            }
        } else if entry.until.is_none_or(|(prev, _)| until > prev) {
            entry.until = Some((until, cause));
        }
        entry.window(None).map_or(until, |gate| gate.until)
    }

    /// #16601: arm the relaunch a rate-limited end leaves on `(item, step)`.
    /// The runtime the refused launch ran on is pinned for
    /// [`rate_limit_retry::SAME_RUNTIME_RELAUNCHES`] relaunches, a further
    /// rate limit on the pair moves the relaunch on (`Relaunch::refused_again`),
    /// and the pair cools down until the refused key is selectable again
    /// ([`CooldownCause::RateLimitRetry`]), so no draw relaunches it before.
    /// Returns the window in force.
    pub fn arm_rate_limit_retry(
        &mut self,
        item: u32,
        step: StepRole,
        runtime: Option<&str>,
        cooldown: &crate::sweep_registry::step_spawn::ended::RateLimitCooldown,
        now: DateTime<Utc>,
    ) -> DateTime<Utc> {
        use super::rate_limit_retry::Relaunch;
        let entry = self.entries.entry((item, step)).or_default();
        let relaunch = match &entry.relaunch {
            Some(prior) if !prior.expired(now) => prior.refused_again(runtime, cooldown),
            _ => Relaunch::first(runtime, cooldown, now),
        };
        let until = relaunch.until(now);
        entry.relaunch = Some(relaunch);
        self.arm(item, step, until, CooldownCause::RateLimitRetry, now)
    }

    /// #16601: the relaunch `(item, step)` waits for at `now`, when a
    /// rate-limited end left one that is still pending.
    #[must_use]
    pub fn relaunch(
        &self,
        item: u32,
        step: StepRole,
        now: DateTime<Utc>,
    ) -> Option<super::rate_limit_retry::Relaunch> {
        self.entries
            .get(&(item, step))?
            .relaunch
            .clone()
            .filter(|relaunch| !relaunch.expired(now))
    }

    /// #16601: end `(item, step)`'s pending relaunch without running it: the
    /// retry was abandoned, or another outcome ended the pair's wait. Whether
    /// one was pending. The window already in force stands.
    pub fn clear_relaunch(&mut self, item: u32, step: StepRole) -> bool {
        self.entries
            .get_mut(&(item, step))
            .and_then(|e| e.relaunch.take())
            .is_some()
    }

    /// #17691: end `(item, step)`'s local `noop` wait, once what it waited for
    /// is observed. Whether there was one. Other windows stand.
    pub(crate) fn clear_noop_wait(&mut self, item: u32, step: StepRole) -> bool {
        self.entries
            .get_mut(&(item, step))
            .and_then(|e| e.until.take_if(|(_, cause)| *cause == CooldownCause::Noop))
            .is_some()
    }

    /// When `(item, step)`'s local cooldown ends, if it is cooling at `at`.
    #[must_use]
    pub fn cooling_until(
        &self,
        item: u32,
        step: StepRole,
        at: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        self.entries
            .get(&(item, step))
            .and_then(|e| e.window(None))
            .map(|gate| gate.until)
            .filter(|u| *u > at)
    }

    /// The cause of `(item, step)`'s cooldown in force at `at`.
    #[must_use]
    pub fn cooling_cause(
        &self,
        item: u32,
        step: StepRole,
        at: DateTime<Utc>,
    ) -> Option<CooldownCause> {
        self.entries
            .get(&(item, step))
            .and_then(|e| e.window(None))
            .filter(|gate| gate.until > at)
            .map(|gate| gate.source)
    }

    /// Drop entries with no live cooldown and no run inside the window.
    pub fn prune(&mut self, now: DateTime<Utc>) {
        let window = self.cfg.repeat_window;
        self.entries.retain(|_, e| {
            e.runs.retain(|at| add(*at, window) > now);
            // A refusal streak outlives its own cooldown by one full window
            // (#11909): its cooldown can reach the 24 h cap, the same as the
            // window, so dropping it at `at + window` would restart the
            // doubling at 10 min just before the next draw.
            let streak_until = e.refusals.as_ref().map(|(_, _, at)| {
                let after = e.window(None).map_or(*at, |g| g.until.max(*at));
                add(after, window)
            });
            // #16601: a retry outlived by its lifetime ends here.
            e.relaunch = e.relaunch.take().filter(|r| !r.expired(now));
            !e.runs.is_empty()
                || e.window(None).is_some_and(|g| g.until > now)
                || streak_until.is_some_and(|keep| keep > now)
                || e.relaunch.is_some()
        });
    }

    /// The durable part of every pair with a run inside the window or a
    /// window in force at `now` (#12251), in key order — and, on an issue's
    /// Builder pair, its streak of failed GLM-route Builder attempts (#16802).
    #[must_use]
    pub fn persisted(&self, now: DateTime<Utc>) -> Vec<PersistedPair> {
        let window = self.cfg.repeat_window;
        let mut pairs: Vec<PersistedPair> = self
            .entries
            .iter()
            .filter_map(|(&(item, step), e)| {
                let runs: Vec<_> = e
                    .runs
                    .iter()
                    .copied()
                    .filter(|at| add(*at, window) > now)
                    .collect();
                // Only independent windows are restored. Persist one even when
                // a longer, transient forge mirror currently masks it.
                let live = e
                    .until
                    .filter(|(u, _)| *u > now)
                    .or_else(|| {
                        e.captain
                            .filter(|c| c.until > now)
                            .map(|c| (c.until, CooldownCause::CaptainHold))
                    })
                    .or_else(|| {
                        e.mirror
                            .as_ref()
                            .filter(|g| g.next > now)
                            .map(|g| (g.next, CooldownCause::ForgeLadder))
                    });
                // #16601: a pending relaunch is durable with its window, and
                // the window is written as a plain refusal's so a daemon
                // older than #16601 keeps the pair's other entries readable.
                let relaunch = e.relaunch.clone().filter(|r| !r.expired(now));
                let worker_hold = e.worker_hold.filter(|hold| hold.until > now);
                (!runs.is_empty() || live.is_some() || relaunch.is_some() || worker_hold.is_some())
                    .then(|| PersistedPair {
                        item,
                        step,
                        runs,
                        until: live.map(|(u, _)| u),
                        cause: live.and_then(|(_, c)| match c {
                            CooldownCause::ForgeLadderFallback => Some(CooldownCause::ForgeLadder),
                            CooldownCause::RateLimitRetry => Some(CooldownCause::Refused),
                            CooldownCause::Unknown => None,
                            c => Some(c),
                        }),
                        fallback: live
                            .is_some_and(|(_, c)| c == CooldownCause::ForgeLadderFallback),
                        captain: e.captain.filter(|c| c.until > now),
                        worker_hold,
                        glm_streak: None,
                        spawn_refusal_window: relaunch.is_some()
                            && live.is_some_and(|(_, cause)| cause == CooldownCause::Refused),
                        relaunch,
                    })
            })
            .collect();
        for (&item, streak) in &self.glm_streaks {
            match pairs
                .iter_mut()
                .find(|p| p.item == item && p.step == StepRole::Builder)
            {
                Some(pair) => pair.glm_streak = Some(streak.clone()),
                None => pairs.push(PersistedPair {
                    item,
                    step: StepRole::Builder,
                    runs: Vec::new(),
                    until: None,
                    cause: None,
                    fallback: false,
                    captain: None,
                    worker_hold: None,
                    glm_streak: Some(streak.clone()),
                    spawn_refusal_window: false,
                    relaunch: None,
                }),
            }
        }
        pairs.sort_by_key(|p| (p.item, p.step));
        pairs
    }

    /// Load `pairs` from [`Self::persisted`] after a restart (#12251): their
    /// runs inside the window join the pair's history, and their window in
    /// force is armed (extend-only, capped at [`MAX_SHORT_COOLDOWN`] from
    /// `now` like every window). Lapsed runs and windows are dropped. A
    /// window with no recorded cause holds like any other, and is reported as
    /// [`CooldownCause::Unknown`] (#17408).
    ///
    /// A [`CooldownCause::ForgeLadder`] window is not re-armed: it only
    /// mirrors the forge marker until the listing shows the new body, and
    /// after a restart the marker itself is read ([`super::reeval_ladder::due`]).
    /// Re-arming it would also keep a mirror armed under the pre-#12513 ladder
    /// (up to 24 h) past the rule that reads that marker as due now. A
    /// [`CooldownCause::ForgeLadderFallback`] window is re-armed: its marker
    /// was never written, so there is nothing on the forge to read back.
    pub fn restore(&mut self, pairs: Vec<PersistedPair>, now: DateTime<Utc>) {
        self.restore_for_version(
            pairs,
            now,
            Version::parse(crate::fleet_dispatch::worker::DAEMON_VERSION),
        );
    }

    pub(super) fn restore_for_version(
        &mut self,
        pairs: Vec<PersistedPair>,
        now: DateTime<Utc>,
        version: Option<Version>,
    ) {
        let window = self.cfg.repeat_window;
        for p in pairs {
            // #16802: the issue's GLM Builder streak rides its Builder pair.
            if let Some(streak) = p.glm_streak.filter(|_| p.step == StepRole::Builder) {
                self.glm_streaks.insert(p.item, streak);
            }
            let runs: Vec<_> = p
                .runs
                .into_iter()
                .filter(|at| add(*at, window) > now && *at <= now)
                .collect();
            if !runs.is_empty() {
                let entry = self.entries.entry((p.item, p.step)).or_default();
                entry.runs.extend(runs);
                entry.runs.sort_unstable();
                entry.runs.dedup();
            }
            if let Some(c) = p
                .captain
                .filter(|c| c.until > now && !supersedes(version, c.daemon_version))
            {
                self.cache_captain(
                    p.item,
                    p.step,
                    c.until,
                    c.revision,
                    c.arming_step,
                    c.daemon_version,
                    now,
                );
            }
            if let Some(mut hold) = p
                .worker_hold
                .filter(|hold| hold.until > now && !supersedes(version, hold.daemon_version))
            {
                hold.until = hold.until.min(add(now, MAX_SHORT_COOLDOWN));
                self.entries
                    .entry((p.item, p.step))
                    .or_default()
                    .worker_hold = Some(hold);
            }
            // #16601: a relaunch still pending is restored with its window,
            // whose written cause was the plain refusal's (the note on
            // `PersistedPair::relaunch`).
            let relaunch = p.relaunch.filter(|r| !r.expired(now));
            let relaunch_pending = relaunch.is_some();
            if let Some(relaunch) = relaunch {
                self.entries.entry((p.item, p.step)).or_default().relaunch = Some(relaunch);
            }
            if let Some(until) = p.until.filter(|u| *u > now) {
                let cause = match p.cause.unwrap_or(CooldownCause::Unknown) {
                    CooldownCause::ForgeLadder if p.fallback => CooldownCause::ForgeLadderFallback,
                    CooldownCause::Refused if relaunch_pending && !p.spawn_refusal_window => {
                        CooldownCause::RateLimitRetry
                    }
                    c => c,
                };
                if cause == CooldownCause::ForgeLadder
                    || (cause == CooldownCause::CaptainHold && p.captain.is_some())
                {
                    continue;
                }
                self.arm(p.item, p.step, until, cause, now);
            }
        }
    }

    /// Local windows that still apply to this draw. Compare before taking
    /// the longest window so a lifted mirror never hides an independent gate.
    pub(crate) fn draw_window(
        &self,
        item: u32,
        step: StepRole,
        head: Option<&str>,
        observation: Option<super::reeval_ladder::HoldObservation>,
        revision: Option<u64>,
    ) -> Option<Gate> {
        self.entries
            .get(&(item, step))?
            .window_for_draw(head, observation, revision)
    }

    /// Every local cooldown in force at `at`, as the draw's query.
    #[must_use]
    pub fn snapshot(&self, at: DateTime<Utc>) -> StepCooldowns {
        self.snapshot_at_heads(at, &HashMap::new())
    }

    /// The draw's local windows, with each mirror compared to the listed PR head.
    /// A cached body can describe an older write than the local mirror.
    #[must_use]
    pub fn snapshot_at_heads(
        &self,
        at: DateTime<Utc>,
        heads: &HashMap<u32, String>,
    ) -> StepCooldowns {
        let mut out = StepCooldowns::default();
        for (&(item, step), e) in &self.entries {
            if let Some(gate) = e
                .window(heads.get(&item).map(String::as_str))
                .filter(|gate| gate.until > at)
            {
                out.insert_gate(item, step, gate);
            }
        }
        out
    }
}

/// The draw's query: which `(item, step)` pairs are cooling down, and until
/// when. Built per tick from the local ledger, the peers' broadcasts and the
/// forge ladder; merged extend-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepCooldowns {
    /// Each pair's longest window, with what armed it (#16798, #17408).
    gates: BTreeMap<(u32, StepRole), Gate>,
}

impl StepCooldowns {
    /// Add a window of unknown cause; a longer one already present is kept.
    pub fn insert(&mut self, item: u32, step: StepRole, until: DateTime<Utc>) {
        self.insert_gate(item, step, Gate::new(until, CooldownCause::Unknown));
    }

    /// [`Self::insert`] with what armed the window. Of two with the same end
    /// the later one added stands, whole: the source and arming step reported
    /// are never those of a gate other than the one whose end is.
    pub(super) fn insert_gate(&mut self, item: u32, step: StepRole, gate: Gate) {
        let e = self.gates.entry((item, step)).or_insert(gate);
        if gate.until >= e.until {
            *e = gate;
        }
    }

    /// Whether `(item, step)` is cooling down at `at`.
    #[must_use]
    pub fn is_cooling(&self, item: u32, step: StepRole, at: DateTime<Utc>) -> bool {
        self.until(item, step).is_some_and(|u| u > at)
    }

    /// The window in force on `(item, step)`, with its source (#17408).
    #[must_use]
    pub fn gate(&self, item: u32, step: StepRole) -> Option<Gate> {
        self.gates.get(&(item, step)).copied()
    }

    /// The window's end for `(item, step)`, if one is recorded.
    #[must_use]
    pub fn until(&self, item: u32, step: StepRole) -> Option<DateTime<Utc>> {
        self.gate(item, step).map(|gate| gate.until)
    }

    /// Why `(item, step)` is cooling down (#16798); `None` for a window of
    /// unknown cause or none in force.
    #[must_use]
    pub fn cause(&self, item: u32, step: StepRole) -> Option<CooldownCause> {
        self.gate(item, step)
            .map(|gate| gate.source)
            .filter(|cause| *cause != CooldownCause::Unknown)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.gates.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.gates.is_empty()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "outcome_ledger_tests.rs"]
mod tests;
