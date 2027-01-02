//! Provider-scoped account health for runtimes which do not have Claude's
//! quota probe. This state is deliberately separate from the legacy Claude
//! `.ranking`, `.bad_tokens`, and `.failure_counts` files.
//!
//! # Model-class scoping (#8058 Phase 2)
//!
//! Phase 1 taught the *Claude* pool that an exhaustion known to be scoped to a
//! single model class should not bad-mark the account for every other class
//! (`bad_tokens::scoped_reason` / `bad_tokens::is_bad_for_class`). This module
//! is the same fix for every other provider, expressed in this module's own
//! state shape rather than in `.bad_tokens` lines:
//!
//! * An **account-wide** hold is [`AccountHealth::cooldown_until`] (plus
//!   [`HealthReason::ReauthRequired`], which is sticky and has no deadline).
//!   `TOKEN_EXHAUSTED`, `RECOVERABLE`, and `SESSION_LIMIT` all still produce
//!   one, unchanged.
//! * A **class-scoped** hold is one entry in
//!   [`AccountHealth::class_cooldowns`] — its own deadline, ageing out on its
//!   own schedule, exactly like Phase 1's per-line `.bad_tokens` marks.
//!   `MODEL_CREDITS_EXHAUSTED` produces one *when the caller names the model
//!   that was in flight*.
//!
//! The rule, in both directions — this mirrors Phase 1 deliberately, because
//! the widening/narrowing hazards are identical:
//!
//! * Nothing here ever **widens** a mark. A class-scoped hold blocks strictly
//!   less than an account-wide one: it can only ever make a class-scoped query
//!   ([`select_healthy_for_class_at`]) succeed where the account-wide one
//!   fails, never the reverse.
//! * Nothing here ever **narrows** an existing account-wide mark. A record
//!   with no class — every state written before this phase, and every
//!   `MODEL_CREDITS_EXHAUSTED` whose model the caller did not supply — stays
//!   account-wide and keeps blocking all classes. Unknown model ⇒ account-wide
//!   is the fail-safe default, never an error.
//! * The **class-less question is unchanged**: [`select_healthy_at`] and
//!   [`AccountHealth::is_eligible_at`] mean "is this account usable at all",
//!   so a live class-scoped hold still blocks them — precisely as a
//!   class-scoped `.bad_tokens` line still blocks Phase 1's [`is_bad`]. Only a
//!   caller that names a *different* class gets the narrower answer.
//! * `ReauthRequired` stays account-wide and permanent: a broken credential is
//!   broken for every class, so the sticky-reauth arm swallows class-scoped
//!   feedback exactly as it swallows every other terminal signal.
//!
//! # Fleet sharing (#15091)
//!
//! Codex exhaustion is learned per host: a host that newly seats the pool has
//! no `account-health.json` entries, so every account reads as spawnable and
//! the host pays the failed-dispatch cost the fleet already paid elsewhere.
//! [`CodexAccountHold`] carries a host's live account-wide holds over the
//! fleet-dispatch heartbeat — workers report theirs upward, the captain
//! republishes the aggregate — and [`merge_codex_holds`] lands them in this
//! file under the same never-narrows rule the module already holds: a remote
//! deadline applies only when it is later than the local one, a local hold is
//! never cleared or shortened, and a `ReauthRequired` entry is never touched.
//! A reauth hold itself never rides the wire: it has no deadline, and the
//! verification that releases it ([`clear_reauth`]) is a host-local fact.
//!
//! [`is_bad`]: super::bad_tokens::is_bad

use crate::script_helpers::now_epoch_secs;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::account_registry::{AccountDescriptor, AccountId, AccountProvider};
use super::locking::MkdirLock;

mod release_store;

const SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_EXHAUSTED_COOLDOWN_SECS: u64 = 5 * 60 * 60;
/// How far ahead a caller-supplied exhaustion horizon may be before it is
/// discarded in favour of [`DEFAULT_EXHAUSTED_COOLDOWN_SECS`] (issue #8539).
///
/// A provider that says "try again at" names a plan window's own rollover —
/// hours, or at most a monthly cycle. Anything further out is far more likely a
/// misparse (a wrong year, a date read out of unrelated prose) than a real
/// reset, and the cost is asymmetric: too *short* a hold costs one bounced
/// dispatch that immediately re-marks the account, while too *long* a hold
/// idles a working subscription with nothing scheduled to notice. 35 days is a
/// full monthly cycle plus slack.
pub const MAX_EXHAUSTION_RESET_HORIZON_SECS: u64 = 35 * 24 * 60 * 60;
pub const DEFAULT_RECOVERABLE_BACKOFF_SECS: u64 = 60;
pub const DEFAULT_SESSION_BACKOFF_SECS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TerminalClassification {
    Success,
    TokenExpired,
    TokenExhausted,
    /// Per-model-tier usage credits ran out (issue #5687). Credits are scoped
    /// to one model class, so — unlike
    /// [`TerminalClassification::TokenExhausted`], which is an account-wide
    /// plan/quota hold — this records a **class-scoped** cooldown in
    /// [`AccountHealth::class_cooldowns`] and leaves the account serving every
    /// other class (#8058 Phase 2). The two arms were fused until that phase,
    /// because the pool had no per-model account state to narrow into; it has
    /// one now.
    ///
    /// The narrowing is conditional and fail-safe: it applies only when the
    /// caller names the model that was in flight
    /// ([`record_terminal_for_model_at`]). With no model — the class-less
    /// [`record_terminal_at`] — this still records the account-wide
    /// `PlanExhausted` hold it always did, because "which class ran out" is
    /// exactly what a class-scoped mark has to know and must never guess.
    ModelCreditsExhausted,
    Recoverable,
    Timeout,
    Fatal,
    CwdDeleted,
    ModelRefusal,
    SessionLimit,
    /// The session exited 0 but the runtime's own sandbox refused every tool
    /// call, so nothing ran (#10003; cause #9979). Produced by
    /// `spawn-codex.sh`, never by the shared classifier. It records **no**
    /// account hold, because the account is not at fault: the sandbox is a
    /// property of the host's session containers. It is also not a success,
    /// so it neither clears a hold nor stamps `last_success`. The runtime-level
    /// fall-through lives in `runtime_preference::sandbox_hold`. A sweep
    /// step's `SANDBOX_UNAVAILABLE` additionally holds its own seat through
    /// `sandbox_seat_hold` (#14455), a separate write, not this arm.
    SandboxUnavailable,
    /// The account's Codex session container was not running when the tick
    /// tried to dispatch into it (#10455). Produced by `spawn-codex.sh`. Like
    /// `SandboxUnavailable` it records **no** account hold and is not a
    /// success: the account's credentials are fine, the container is down.
    SessionDown,
    /// The account's Codex session container was running but did not mount
    /// the tick's working directory (#10364): a repository registered after
    /// the container was created. Announced by `session-exec host`'s
    /// pre-exec mount check and applied by the terminal-record parser
    /// (`session_exec::refusal`), never written by the adapter script. Like
    /// `SessionDown` it records **no** account hold and is not a success: the
    /// container is stale, the account is fine.
    SessionMountStale,
    /// The private session's guard hook could not be proven for this launch:
    /// in-container admission or hook-trust vetting (`worker_setup::execute`)
    /// refused the role (#15397). Announced by the worker with the shared
    /// refusal marker and applied by the terminal-record parser, like
    /// `SessionDown`. It records **no** account hold and is not a success:
    /// the account's credentials are fine, and the dispatch draw — which
    /// skips such a seat before launching — is where the unusable seat is
    /// routed around, never the account pool.
    HooksUntrusted,
}

impl std::str::FromStr for TerminalClassification {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Ok(match value {
            "SUCCESS" => Self::Success,
            "TOKEN_EXPIRED" => Self::TokenExpired,
            "TOKEN_EXHAUSTED" => Self::TokenExhausted,
            "MODEL_CREDITS_EXHAUSTED" => Self::ModelCreditsExhausted,
            "RECOVERABLE" => Self::Recoverable,
            "TIMEOUT" => Self::Timeout,
            "FATAL" => Self::Fatal,
            "CWD_DELETED" => Self::CwdDeleted,
            "MODEL_REFUSAL" => Self::ModelRefusal,
            "SESSION_LIMIT" => Self::SessionLimit,
            "SANDBOX_UNAVAILABLE" => Self::SandboxUnavailable,
            "SESSION_DOWN" => Self::SessionDown,
            "SESSION_MOUNT_STALE" => Self::SessionMountStale,
            "HOOKS_UNTRUSTED" => Self::HooksUntrusted,
            other => bail!("unknown terminal classification {other:?}"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthReason {
    Healthy,
    ReauthRequired,
    PlanExhausted,
    TransientFailure,
    SessionLimit,
    /// Per-model-class usage credits ran out and the account has **no**
    /// account-wide hold (#8058 Phase 2). The blocking deadlines live in
    /// [`AccountHealth::class_cooldowns`], never in
    /// [`AccountHealth::cooldown_until`] — this reason exists so an operator
    /// reading the state file can tell "one class is out of credits" apart
    /// from the account-wide `PlanExhausted` that `TOKEN_EXHAUSTED` produces.
    ///
    /// Never overwrites a *live* account-wide reason: an account already
    /// holding a `PlanExhausted`/`TransientFailure`/`SessionLimit` cooldown
    /// keeps it, because the wider hold is the one that decides selection.
    ModelCreditsExhausted,
    /// A read-only inventory overlay. Re-read this profile's hold on the next draw.
    #[serde(skip)]
    SandboxHoldUnreadable,
}

/// A timed restriction that can coexist with a different account-wide reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TimedHold {
    reason: HealthReason,
    until: u64,
    learned_at: u64,
    provenance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountHealth {
    pub provider: AccountProvider,
    pub name: String,
    pub reason: HealthReason,
    /// Observation time of the evidence for the account-wide reason. A probe or
    /// class-scoped update that leaves a live account-wide hold intact preserves it.
    pub updated_at: u64,
    pub signal_provenance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<u64>,
    #[serde(default)]
    pub consecutive_transient_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success: Option<u64>,
    /// When a *proactive* auth-state probe last produced a conclusive result
    /// for this account (issue #6927). Distinct from `updated_at`, which any
    /// reactive terminal signal also moves: this field exists so a caller can
    /// rate-limit re-probing without re-running the probe to find out how
    /// stale it is. `None` on every record written before #6927 and on any
    /// account that has only ever been judged reactively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe: Option<u64>,
    /// Per-model-class exhaustion deadlines (#8058 Phase 2): `class` →
    /// `cooldown_until`. Written only by `MODEL_CREDITS_EXHAUSTED` feedback
    /// that named the model in flight; each entry ages out on its own
    /// schedule, independently of every other class and of the account-wide
    /// [`Self::cooldown_until`].
    ///
    /// Additive and optional, exactly like `last_probe` (#6927) before it:
    /// `#[serde(default)]` means every record written before this phase reads
    /// back as "no class-scoped holds" (i.e. account-wide behaviour,
    /// unchanged), and `skip_serializing_if` keeps the field off disk entirely
    /// until an account actually has one. That is why [`SCHEMA_VERSION`] is
    /// **not** bumped here: `read_state` rejects any version it does not
    /// recognize outright and there is no migration path, so bumping would
    /// hard-fail every live `account-health.json` on upgrade — an outage, in
    /// exchange for a field that already round-trips through both the old and
    /// the new reader.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub class_cooldowns: HashMap<String, u64>,
    /// Most recent observation of plan headroom. Only plan-exhaustion
    /// evidence can be superseded by this reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_released_at: Option<u64>,
    /// Other live Codex restrictions, including newer observations with shorter plan deadlines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) overlapping_holds: Vec<TimedHold>,
}

impl AccountHealth {
    pub(super) fn id(&self) -> AccountId {
        AccountId {
            provider: self.provider,
            name: self.name.clone(),
        }
    }

    fn primary_hold(&self) -> Option<TimedHold> {
        Some(TimedHold {
            reason: self.reason,
            until: self.cooldown_until?,
            learned_at: self.updated_at,
            provenance: self.signal_provenance.clone(),
        })
    }

    fn set_primary_hold(&mut self, hold: TimedHold) {
        self.cooldown_until = Some(hold.until);
        self.reason = hold.reason;
        self.updated_at = hold.learned_at;
        self.signal_provenance = hold.provenance;
    }

    /// Put the longest live restriction in the primary fields that selection reads.
    /// Keep shorter Codex plan observations if a later release could uncover them.
    fn insert_timed_hold(&mut self, hold: TimedHold, prefer_new_on_tie: bool, now: u64) {
        let keep = |old: &TimedHold| {
            old.until > now
                && (old.reason != hold.reason
                    || (hold.reason == HealthReason::PlanExhausted
                        && !covers_plan_observation(
                            hold.until,
                            Some(hold.learned_at),
                            old.until,
                            Some(old.learned_at),
                        )))
        };
        self.overlapping_holds.retain(keep);
        if let Some(primary) = self.primary_hold().filter(keep) {
            self.overlapping_holds.push(primary);
        }
        self.set_primary_hold(hold);
        self.promote_longest_overlap(!prefer_new_on_tie);
        if self.provider != AccountProvider::Codex {
            self.overlapping_holds.clear();
        }
    }

    fn apply_timed_hold(
        &mut self,
        reason: HealthReason,
        until: u64,
        observed_at: Option<u64>,
        provenance: &str,
        now: u64,
    ) -> bool {
        let observed_at = hold_observation(observed_at, now);
        let learned = observed_at.unwrap_or(now);
        if self.reason == HealthReason::ReauthRequired
            || self.last_success.is_some_and(|at| at > learned)
            || (reason == HealthReason::PlanExhausted
                && observed_at
                    .is_some_and(|at| self.quota_released_at.is_some_and(|released| released > at)))
        {
            return false;
        }
        // Another workspace can persist the release before this row is reconciled.
        // Promote its surviving restriction before choosing the new primary.
        let cleared = self
            .quota_released_at
            .is_some_and(|at| self.release_plan_hold(at, provenance, now));
        let primary = self.primary_hold();
        let mut same_reason = primary
            .iter()
            .chain(&self.overlapping_holds)
            .filter(|h| h.reason == reason && h.until > now);
        let keep_plan_observations =
            self.provider == AccountProvider::Codex && reason == HealthReason::PlanExhausted;
        let mut hold = TimedHold {
            reason,
            until,
            learned_at: learned,
            provenance: provenance.to_string(),
        };
        if keep_plan_observations {
            if same_reason
                .any(|h| covers_plan_observation(h.until, Some(h.learned_at), until, observed_at))
            {
                return cleared;
            }
        } else if let Some(prior) = same_reason.next() {
            hold.until = until.max(prior.until);
            // An undated legacy report may extend a deadline. Replaying it
            // supplies no new evidence about the hold's age.
            hold.learned_at = prior.learned_at.max(if until > prior.until {
                learned
            } else {
                observed_at.unwrap_or(0)
            });
            if (hold.until, hold.learned_at) == (prior.until, prior.learned_at) {
                return cleared;
            }
        }
        let prefer_new = observed_at.is_some_and(|at| at > self.updated_at);
        self.insert_timed_hold(hold, prefer_new, now);
        true
    }

    fn plan_hold_predates(&self, observed_at: u64) -> bool {
        (self.reason == HealthReason::PlanExhausted
            && self.cooldown_until.is_some()
            && self.updated_at < observed_at)
            || self
                .overlapping_holds
                .iter()
                .any(|h| h.reason == HealthReason::PlanExhausted && h.learned_at < observed_at)
    }

    fn longest_overlap(&self) -> Option<usize> {
        self.overlapping_holds
            .iter()
            .enumerate()
            .max_by_key(|(_, h)| (h.until, h.learned_at))
            .map(|(i, _)| i)
    }

    fn promote_longest_overlap(&mut self, prefer_overlap_on_tie: bool) {
        let Some(i) = self.longest_overlap() else {
            return;
        };
        let Some(primary) = self.primary_hold() else {
            return;
        };
        let other = &mut self.overlapping_holds[i];
        if other.until > primary.until || (other.until == primary.until && prefer_overlap_on_tie) {
            let longer = std::mem::replace(other, primary);
            self.set_primary_hold(longer);
        }
    }

    fn release_plan_hold(&mut self, observed_at: u64, provenance: &str, now: u64) -> bool {
        if !self.plan_hold_predates(observed_at) {
            return false;
        }
        self.overlapping_holds.retain(|h| {
            h.until > now
                && (h.reason != HealthReason::PlanExhausted || h.learned_at >= observed_at)
        });
        if self.reason == HealthReason::PlanExhausted && self.updated_at < observed_at {
            if let Some(i) = self.longest_overlap() {
                let surviving = self.overlapping_holds.swap_remove(i);
                self.set_primary_hold(surviving);
            } else {
                self.reason = HealthReason::Healthy;
                self.cooldown_until = None;
                self.updated_at = now;
                self.signal_provenance = provenance.to_string();
            }
        }
        self.quota_released_at = self.quota_released_at.max(Some(observed_at));
        true
    }

    /// Whether this account is usable **at all** at `now`.
    ///
    /// The account-wide question, unchanged by #8058 Phase 2: a live
    /// class-scoped hold still counts here, exactly as a class-scoped
    /// `.bad_tokens` line still counts for Phase 1's
    /// [`super::bad_tokens::is_bad`]. Callers that can name the class they
    /// need should ask [`Self::is_eligible_for_class_at`] instead.
    #[must_use]
    pub fn is_eligible_at(&self, now: u64) -> bool {
        self.is_eligible_for_class_at(now, None)
    }

    /// [`Self::is_eligible_at`], narrowed to one model class (#8058 Phase 2).
    ///
    /// `model_class` is an already-normalized class (see [`model_class_of`]);
    /// `None` is exactly [`Self::is_eligible_at`]. A class-scoped query is
    /// strictly narrower — it can only ever return `true` where the
    /// account-wide question returns `false`, because every account-wide hold
    /// (`ReauthRequired`, `cooldown_until`) is checked first and identically.
    #[must_use]
    pub fn is_eligible_for_class_at(&self, now: u64, model_class: Option<&str>) -> bool {
        if matches!(self.reason, HealthReason::ReauthRequired | HealthReason::SandboxHoldUnreadable)
        {
            return false;
        }
        if self.cooldown_until.is_some_and(|deadline| deadline > now) {
            return false;
        }
        self.blocking_class_cooldown_at(now, model_class).is_none()
    }

    /// The live class-scoped hold that blocks `model_class` at `now`, as
    /// `(class, cooldown_until)`, or `None` when no class hold applies.
    ///
    /// A `None` class asks the account-wide question, so *any* live class hold
    /// answers it; the one reported back is the latest-clearing (ties broken
    /// by class name) so the operator-facing message never promises an earlier
    /// recovery than the state actually allows.
    #[must_use]
    pub fn blocking_class_cooldown_at(
        &self,
        now: u64,
        model_class: Option<&str>,
    ) -> Option<(&str, u64)> {
        match model_class.and_then(normalize_class) {
            Some(queried) => self
                .class_cooldowns
                .get_key_value(&queried)
                .filter(|(_, deadline)| **deadline > now)
                .map(|(class, deadline)| (class.as_str(), *deadline)),
            None => {
                let mut blocking: Option<(&str, u64)> = None;
                for (class, deadline) in &self.class_cooldowns {
                    if *deadline <= now {
                        continue;
                    }
                    let candidate = (class.as_str(), *deadline);
                    if blocking.is_none_or(|current| {
                        (candidate.1, std::cmp::Reverse(candidate.0))
                            > (current.1, std::cmp::Reverse(current.0))
                    }) {
                        blocking = Some(candidate);
                    }
                }
                blocking
            }
        }
    }
}

/// Normalize an already-classified model class for use as a
/// [`AccountHealth::class_cooldowns`] key, or `None` when the value carries no
/// usable class (#8058 Phase 2).
///
/// Deliberately permissive-then-rejecting: trims, lowercases, and requires the
/// result to be a non-empty run of `[a-z0-9._-]`. Anything else — empty,
/// whitespace, a stray quote, an embedded space, an unstripped `@` suffix —
/// reads as **no class**, which is the account-wide (fail-safe) answer on both
/// the write and the read side.
///
/// This is the **key** normalizer, not the model classifier: it is applied to
/// values that are already a class (a stored `class_cooldowns` key, a class
/// handed to one of the `..._for_class_at` entry points). Callers holding a raw
/// model string must go through [`model_class_of`], which strips the `model@…`
/// suffix first — deliberately not done here, so a class key that somehow
/// contains an `@` is rejected rather than silently truncated into a
/// *different* class than the one that was stored.
fn normalize_class(class: &str) -> Option<String> {
    let normalized = class.trim().to_ascii_lowercase();
    if normalized.is_empty()
        || !normalized
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    Some(normalized)
}

/// Resolve a raw model alias or pinned ID to the class a class-scoped health
/// hold is keyed by, or `None` when the value carries no usable class (#8058
/// Phase 2).
///
/// A deliberate **superset** of [`super::bad_tokens::model_class_of`], not a
/// second copy of it: a Claude model is routed through that function first, so
/// `claude-opus-5` and `opus` collapse to the one `opus` class the Claude pool
/// already uses and the two phases never disagree about a shared vocabulary.
/// Every other provider — Codex above all, the reason this module exists —
/// has no such classifier, so its model string normalizes to itself
/// ([`normalize_class`]). That is the narrow direction: two Codex model names
/// that happen to share one credit pool become two independent holds, which at
/// worst costs one failed dispatch that re-marks the second class, whereas
/// collapsing them by guesswork would block a class that still had credit.
///
/// **The `model@…` suffix is stripped first** (#8380), so a suffixed model
/// collapses onto the same class as its bare form: `gpt-5-codex@high` (Loom's
/// own `model@effort` rung grammar, #3702) and `gpt-5-codex@2026-01-01` (a
/// pinned dated ID — the shape `spawn-codex.sh`'s `model=` charset keeps `@`
/// for) both classify as `gpt-5-codex`. This is not guesswork: the suffix
/// names a *reasoning effort* or a *snapshot date* of the same model, never a
/// second credit pool, and every other model classifier in the tree already
/// strips it the same way (`model_tiers::base_of`,
/// `sweep_registry::model_family`, `spawn-codex.sh`'s own `${VAR%%@*}`
/// Claude-shape check). Without it a fleet that pins suffixed IDs gets zero
/// benefit from Phase 2 — every credit exhaustion degrades to an account-wide
/// outage.
///
/// **Unrecognized is `None`, never an error** — the same contract Phase 1
/// chose. `None` degrades to today's account-wide behaviour everywhere it is
/// consumed; account health must never fail closed on a model name it has not
/// been taught. A value that is *only* a suffix (`@high`) has an empty base and
/// stays `None` rather than classifying as the effort.
#[must_use]
pub fn model_class_of(model: &str) -> Option<String> {
    super::bad_tokens::model_class_of(model).or_else(|| {
        let base = model.split_once('@').map_or(model, |(base, _)| base);
        normalize_class(base)
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HealthFile {
    version: u32,
    #[serde(default)]
    accounts: Vec<AccountHealth>,
    #[serde(default)]
    cursors: HashMap<String, u64>,
}

impl Default for HealthFile {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            accounts: Vec::new(),
            cursors: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCapacity {
    pub provider: AccountProvider,
    pub raw: usize,
    pub enabled: usize,
    pub healthy: usize,
    pub cooldown: usize,
    pub reauth_required: usize,
    /// Enabled accounts eligible for each model class currently under a live
    /// class-scoped hold (#8058 Phase 3) — the per-class counterpart of
    /// [`Self::healthy`], which answers only the account-wide question and so
    /// counts a class-scoped hold as a whole-account outage.
    ///
    /// **Empty means "no class-scoped state exists"**, not "no class has
    /// capacity": only classes with a live entry in some account's
    /// [`AccountHealth::class_cooldowns`] appear, so a provider that has never
    /// recorded one reports exactly its pre-#8058 shape and every consumer
    /// degrades to [`Self::healthy`] on its own.
    ///
    /// Narrower, never wider: each count is computed through
    /// [`AccountHealth::is_eligible_for_class_at`], which checks every
    /// account-wide hold first, so `healthy_by_class[c] >= healthy` always.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub healthy_by_class: BTreeMap<String, usize>,
    pub observed_at: u64,
}

#[derive(Debug, Clone)]
pub struct NoHealthyAccountError {
    pub provider: AccountProvider,
    pub reasons: Vec<String>,
}

impl std::fmt::Display for NoHealthyAccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reasons.is_empty() {
            return write!(
                f,
                "no healthy {:?} account is available (no eligible accounts)",
                self.provider
            );
        }
        write!(
            f,
            "no healthy {:?} account is available: {}",
            self.provider,
            self.reasons.join(", ")
        )
    }
}

impl std::error::Error for NoHealthyAccountError {}

fn state_path(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("account-health.json")
}

pub(crate) fn lock_path(workspace: &Path) -> PathBuf {
    workspace.join(".loom").join("account-health.lock")
}

fn read_state(workspace: &Path) -> Result<HealthFile> {
    let path = state_path(workspace);
    if !path.exists() {
        return Ok(HealthFile::default());
    }
    let mut state: HealthFile = serde_json::from_slice(
        &fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?,
    )
    .with_context(|| format!("malformed provider health state {}", path.display()))?;
    if state.version != SCHEMA_VERSION {
        bail!(
            "unsupported provider health schema version {} in {}",
            state.version,
            path.display()
        );
    }
    let mut ids = HashSet::new();
    for account in &mut state.accounts {
        // Older rows may have a longer session restriction behind a shortened plan hold.
        account.promote_longest_overlap(false);
        if account.name.is_empty() || !ids.insert(account.id()) {
            bail!("invalid or duplicate account in provider health state");
        }
    }
    Ok(state)
}

fn write_state(workspace: &Path, state: &HealthFile) -> Result<()> {
    let path = state_path(workspace);
    let bytes = serde_json::to_vec_pretty(state)?;
    crate::fs_util::write_atomic_in_existing_dir(
        &path,
        &bytes,
        crate::fs_util::AtomicOpts::default(),
    )?;
    Ok(())
}

fn with_state<T>(
    workspace: &Path,
    operation: impl FnOnce(&mut HealthFile) -> Result<T>,
) -> Result<T> {
    fs::create_dir_all(workspace.join(".loom"))?;
    let _lock = MkdirLock::acquire(&lock_path(workspace)).map_err(anyhow::Error::msg)?;
    let mut state = read_state(workspace)?;
    let result = operation(&mut state)?;
    write_state(workspace, &state)?;
    Ok(result)
}

fn cooldown_from_env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// When an exhaustion hold recorded at `now` should end: the provider's own
/// reported horizon when it is usable, otherwise the configured cooldown
/// (issue #8539).
///
/// "Usable" is deliberately narrow — see
/// [`record_terminal_for_class_with_reset_at`] for why the rejection cases all
/// fall back rather than fail.
fn exhaustion_deadline(now: u64, reset_at: Option<u64>) -> u64 {
    let ceiling = now.saturating_add(MAX_EXHAUSTION_RESET_HORIZON_SECS);
    reset_at
        .filter(|until| *until > now && *until <= ceiling)
        .unwrap_or_else(|| {
            now.saturating_add(cooldown_from_env(
                "LOOM_CODEX_EXHAUSTED_COOLDOWN_SECS",
                DEFAULT_EXHAUSTED_COOLDOWN_SECS,
            ))
        })
}

pub fn record_terminal(
    workspace: &Path,
    id: &AccountId,
    classification: TerminalClassification,
    provenance: &str,
) -> Result<()> {
    record_terminal_at(workspace, id, classification, provenance, now_epoch_secs())
}

/// Record terminal feedback for a `model` at the current clock
/// (`now_epoch_secs()`), carrying the **provider-reported reset horizon** the
/// failure named (issue #8539); see [`record_terminal_for_model_at`] for the
/// model-narrowing contract.
///
/// `reset_at` is a Unix timestamp read out of the provider's own refusal (for
/// Codex, [`super::codex_reset`]). It replaces the blind
/// `now + LOOM_CODEX_EXHAUSTED_COOLDOWN_SECS` deadline on the exhaustion arms
/// **only** — see [`record_terminal_for_class_with_reset_at`] for the
/// validation and for why the other arms ignore it. `None` records what
/// [`record_terminal_for_model_at`] would at `now_epoch_secs()`.
pub fn record_terminal_for_model_with_reset(
    workspace: &Path,
    id: &AccountId,
    classification: TerminalClassification,
    model: Option<&str>,
    reset_at: Option<u64>,
    provenance: &str,
) -> Result<()> {
    let class = model.and_then(model_class_of);
    record_terminal_for_class_with_reset_at(
        workspace,
        id,
        classification,
        class.as_deref(),
        reset_at,
        provenance,
        now_epoch_secs(),
    )
}

/// Record terminal feedback with no model information: every hold it writes is
/// account-wide, exactly as before #8058 Phase 2.
pub fn record_terminal_at(
    workspace: &Path,
    id: &AccountId,
    classification: TerminalClassification,
    provenance: &str,
    now: u64,
) -> Result<()> {
    record_terminal_for_class_at(workspace, id, classification, None, provenance, now)
}

/// [`record_terminal_at`], told which **model** was in flight (#8058 Phase 2).
///
/// `model` is a raw alias or pinned ID — whatever the adapter reported —
/// resolved here through [`model_class_of`], so classification happens in
/// exactly one place. `None`, an empty value, or a model that normalizes to no
/// class all reproduce [`record_terminal_at`] verbatim.
///
/// Only `MODEL_CREDITS_EXHAUSTED` uses the class: every other category is an
/// account-level fact (the credential is dead, the plan is out, the session
/// cap is hit) and stays account-wide whatever model provoked it. The one
/// other class-aware arm is `SUCCESS`, which clears the named class's hold —
/// direct evidence that that class works again.
pub fn record_terminal_for_model_at(
    workspace: &Path,
    id: &AccountId,
    classification: TerminalClassification,
    model: Option<&str>,
    provenance: &str,
    now: u64,
) -> Result<()> {
    let class = model.and_then(model_class_of);
    record_terminal_for_class_at(workspace, id, classification, class.as_deref(), provenance, now)
}

/// [`record_terminal_for_model_at`] with an **already-normalized** class
/// (see [`model_class_of`]). Callers holding a raw model string should use
/// [`record_terminal_for_model_at`] so the classification happens once.
pub fn record_terminal_for_class_at(
    workspace: &Path,
    id: &AccountId,
    classification: TerminalClassification,
    model_class: Option<&str>,
    provenance: &str,
    now: u64,
) -> Result<()> {
    record_terminal_for_class_with_reset_at(
        workspace,
        id,
        classification,
        model_class,
        None,
        provenance,
        now,
    )
}

/// [`record_terminal_for_class_at`], carrying the provider-reported reset
/// horizon (issue #8539).
///
/// # Which arms use it, and why only those
///
/// `reset_at` shapes the two **exhaustion** arms (`TOKEN_EXHAUSTED`,
/// `MODEL_CREDITS_EXHAUSTED`) and nothing else. Those are the only holds whose
/// deadline is a fact the provider knows and Loom was previously guessing: a
/// plan window rolls over at an instant the provider names. Every other
/// deadline here is a *Loom* policy — the transient backoff ladder, the
/// session-capacity pause — chosen to shape retry behaviour, not to predict a
/// provider-side event, so a horizon read out of a refusal has no authority
/// over them.
///
/// # Validation (the horizon is untrusted input)
///
/// A supplied horizon is used only when it is strictly in the future and no
/// further out than [`MAX_EXHAUSTION_RESET_HORIZON_SECS`]. Anything else — a
/// horizon already past (a stale line, a misread year), or an implausible one —
/// falls back to the configured cooldown, i.e. exactly the pre-#8539
/// behaviour. This is the one place that judgement is made, so the parser
/// upstream stays a pure reader of text and no caller can skip the check.
pub fn record_terminal_for_class_with_reset_at(
    workspace: &Path,
    id: &AccountId,
    classification: TerminalClassification,
    model_class: Option<&str>,
    reset_at: Option<u64>,
    provenance: &str,
    now: u64,
) -> Result<()> {
    if id.name.is_empty() || provenance.is_empty() {
        bail!("account identity and signal provenance are required");
    }
    let model_class = model_class.and_then(normalize_class);
    with_state(workspace, |state| {
        let existing = state.accounts.iter().position(|entry| entry.id() == *id);
        if matches!(
            classification,
            TerminalClassification::Timeout
                | TerminalClassification::Fatal
                | TerminalClassification::CwdDeleted
                | TerminalClassification::ModelRefusal
                | TerminalClassification::SandboxUnavailable
                | TerminalClassification::SessionDown
                | TerminalClassification::SessionMountStale
                | TerminalClassification::HooksUntrusted
        ) {
            return Ok(());
        }
        let entry = existing.map_or_else(
            || AccountHealth {
                provider: id.provider,
                name: id.name.clone(),
                reason: HealthReason::Healthy,
                updated_at: now,
                signal_provenance: provenance.to_string(),
                cooldown_until: None,
                consecutive_transient_failures: 0,
                last_success: None,
                last_probe: None,
                class_cooldowns: HashMap::new(),
                quota_released_at: None,
                overlapping_holds: Vec::new(),
            },
            |index| state.accounts.remove(index),
        );
        let mut entry = entry;
        let previous = entry.primary_hold();
        // Class credit feedback can update class_cooldowns without confirming
        // the live account-wide hold that this record publishes.
        let only_class = classification == TerminalClassification::ModelCreditsExhausted
            && model_class.is_some()
            && entry.cooldown_until.is_some_and(|until| until > now);
        if !only_class {
            entry.updated_at = now;
            entry.signal_provenance = provenance.to_string();
        }
        match classification {
            // Once authentication has expired, ordinary runtime feedback cannot
            // verify that credentials were repaired. Keep the hold sticky until
            // clear_reauth() performs that explicit transition.
            _ if entry.reason == HealthReason::ReauthRequired => {
                entry.cooldown_until = None;
                if classification == TerminalClassification::Success {
                    entry.last_success = Some(now);
                    entry.consecutive_transient_failures = 0;
                }
            }
            TerminalClassification::Success => {
                entry.last_success = Some(now);
                entry.consecutive_transient_failures = 0;
                entry.reason = HealthReason::Healthy;
                entry.cooldown_until = None;
                // A success on a named class proves that class recovered, and
                // says nothing about any other. A class-less success is the
                // account-wide statement it has always been, so it clears
                // every hold — which is exactly what it did before this phase,
                // when a credit exhaustion WAS the account-wide cooldown it
                // cleared. Never leaves the account more blocked than before.
                match model_class.as_deref() {
                    Some(class) => {
                        entry.class_cooldowns.remove(class);
                    }
                    None => entry.class_cooldowns.clear(),
                }
            }
            TerminalClassification::TokenExpired => {
                entry.reason = HealthReason::ReauthRequired;
                entry.cooldown_until = None;
            }
            TerminalClassification::TokenExhausted => {
                entry.reason = HealthReason::PlanExhausted;
                entry.cooldown_until = Some(exhaustion_deadline(now, reset_at));
            }
            // #8058 Phase 2: credits are scoped to one model class, so this
            // records a hold for that class alone and leaves the account
            // serving every other one. #5687 fused this with the account-wide
            // TOKEN_EXHAUSTED arm above because the pool had no per-model
            // state to narrow into; `class_cooldowns` is that state.
            //
            // With no class the arms stay fused, and deliberately so: "which
            // class ran out" is the whole content of a class-scoped mark, and
            // guessing it would block a class that still had credit. Unknown
            // model ⇒ the account-wide over-approximation, as before.
            TerminalClassification::ModelCreditsExhausted => {
                let deadline = exhaustion_deadline(now, reset_at);
                match model_class.clone() {
                    Some(class) => {
                        entry.class_cooldowns.insert(class, deadline);
                        // The account-wide summary only moves when there is no
                        // wider live hold to preserve: a running
                        // PlanExhausted / TransientFailure / SessionLimit
                        // cooldown is the one that decides selection, and a
                        // narrower fact must never overwrite it.
                        if !entry.cooldown_until.is_some_and(|until| until > now) {
                            entry.reason = HealthReason::ModelCreditsExhausted;
                            entry.cooldown_until = None;
                        }
                    }
                    None => {
                        entry.reason = HealthReason::PlanExhausted;
                        entry.cooldown_until = Some(deadline);
                    }
                }
            }
            TerminalClassification::Recoverable => {
                entry.reason = HealthReason::TransientFailure;
                entry.consecutive_transient_failures =
                    entry.consecutive_transient_failures.saturating_add(1);
                entry.cooldown_until = Some(now.saturating_add(cooldown_from_env(
                    "LOOM_CODEX_RECOVERABLE_BACKOFF_SECS",
                    DEFAULT_RECOVERABLE_BACKOFF_SECS,
                )));
            }
            TerminalClassification::SessionLimit => {
                entry.reason = HealthReason::SessionLimit;
                entry.cooldown_until = Some(now.saturating_add(cooldown_from_env(
                    "LOOM_CODEX_SESSION_BACKOFF_SECS",
                    DEFAULT_SESSION_BACKOFF_SECS,
                )));
            }
            TerminalClassification::Timeout
            | TerminalClassification::Fatal
            | TerminalClassification::CwdDeleted
            | TerminalClassification::ModelRefusal
            | TerminalClassification::SandboxUnavailable
            | TerminalClassification::SessionDown
            | TerminalClassification::SessionMountStale
            | TerminalClassification::HooksUntrusted => unreachable!(),
        }
        if entry.provider == AccountProvider::Codex && !only_class {
            entry
                .overlapping_holds
                .retain(|h| h.reason != entry.reason && h.until > now);
            if let Some(new) = entry.primary_hold() {
                if let Some(previous) = previous.filter(|h| h.reason != new.reason && h.until > now)
                {
                    entry.overlapping_holds.push(previous);
                }
                // A local terminal can replace even a same-reason deadline
                // with a shorter one. Keep the longest remaining restriction visible.
                entry.promote_longest_overlap(false);
            } else {
                entry.overlapping_holds.clear();
            }
        }
        state.accounts.push(entry);
        state
            .accounts
            .sort_by(|a, b| (a.provider as u8, &a.name).cmp(&(b.provider as u8, &b.name)));
        Ok(())
    })
}

/// Conclusive result of a *proactive* auth-state probe (issue #6927). Only
/// the two states a probe can actually establish are representable: an
/// inconclusive probe (container down, CLI missing, timeout, unparseable
/// output) must never reach this API, because "we could not tell" is not
/// evidence of either health or expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    LoggedIn,
    NotLoggedIn,
}

/// What [`record_probe_at`] actually changed, so a caller can report it
/// without re-reading the state file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeEffect {
    /// The account was newly excluded from selection ([`HealthReason::ReauthRequired`]).
    MarkedReauthRequired,
    /// A pre-existing reauth hold was released — the healthy probe is the
    /// independent verification [`clear_reauth`] demands of its callers.
    ClearedReauthHold,
    /// Health already agreed with the probe; only the probe stamp moved.
    Unchanged,
}

/// Apply a proactive auth-state probe result to an account's health record.
///
/// This is the pre-dispatch sibling of [`record_terminal_at`]: it drives the
/// *same* [`HealthReason::ReauthRequired`] exclusion [`select_healthy_at`]
/// already honours, but from evidence gathered before any work is dispatched
/// rather than from a dispatch that already failed. It is deliberately a
/// separate entry point rather than another [`TerminalClassification`] arm —
/// a probe result is not a terminal runtime outcome, must not touch
/// `last_success`, transient-failure counters, or any cooldown, and (unlike
/// ordinary runtime feedback, which cannot verify repaired credentials) a
/// healthy probe IS the independent verification a hold release requires.
pub fn record_probe_at(
    workspace: &Path,
    id: &AccountId,
    outcome: ProbeOutcome,
    provenance: &str,
    now: u64,
) -> Result<ProbeEffect> {
    if id.name.is_empty() || provenance.is_empty() {
        bail!("account identity and signal provenance are required");
    }
    with_state(workspace, |state| {
        let index = state.accounts.iter().position(|entry| entry.id() == *id);
        let mut entry = index.map_or_else(
            || AccountHealth {
                provider: id.provider,
                name: id.name.clone(),
                reason: HealthReason::Healthy,
                updated_at: now,
                signal_provenance: provenance.to_string(),
                cooldown_until: None,
                consecutive_transient_failures: 0,
                last_success: None,
                last_probe: None,
                class_cooldowns: HashMap::new(),
                quota_released_at: None,
                overlapping_holds: Vec::new(),
            },
            |index| state.accounts.remove(index),
        );
        entry.last_probe = Some(now);
        let effect = match outcome {
            ProbeOutcome::NotLoggedIn if entry.reason != HealthReason::ReauthRequired => {
                entry.reason = HealthReason::ReauthRequired;
                entry.overlapping_holds.clear();
                // Same shape as the reactive TOKEN_EXPIRED arm: a reauth hold
                // is sticky, never a timed cooldown, so it cannot lapse back
                // into selection just because time passed.
                entry.cooldown_until = None;
                entry.updated_at = now;
                entry.signal_provenance = provenance.to_string();
                ProbeEffect::MarkedReauthRequired
            }
            ProbeOutcome::LoggedIn if entry.reason == HealthReason::ReauthRequired => {
                entry.reason = HealthReason::Healthy;
                entry.cooldown_until = None;
                entry.consecutive_transient_failures = 0;
                entry.updated_at = now;
                entry.signal_provenance = provenance.to_string();
                ProbeEffect::ClearedReauthHold
            }
            // A healthy probe says nothing about an exhaustion cooldown, a
            // per-class credit hold, or a transient-failure backoff, so it
            // deliberately leaves all three alone — it only ever releases an
            // auth hold.
            ProbeOutcome::LoggedIn | ProbeOutcome::NotLoggedIn => ProbeEffect::Unchanged,
        };
        state.accounts.push(entry);
        state
            .accounts
            .sort_by(|a, b| (a.provider as u8, &a.name).cmp(&(b.provider as u8, &b.name)));
        Ok(effect)
    })
}

/// Conclusive result of a proactive **availability** probe (issue #8407) —
/// the quota-headroom sibling of [`ProbeOutcome`], which establishes only
/// auth validity.
///
/// As with [`ProbeOutcome`], only states a measurement can actually establish
/// are representable. "No reading", "a reading whose own window already rolled
/// over", and "a schema this reader does not understand" are all absences of
/// evidence and must never reach this API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailabilityOutcome {
    /// The reading taken at `observed_at` found the plan exhausted until the
    /// binding window resets at `until`. Both times are epoch seconds.
    Exhausted { until: u64, observed_at: u64 },
    /// The subscription measurably had headroom when the reading was taken at
    /// `observed_at` (epoch seconds).
    Available { observed_at: u64 },
}

/// What [`record_availability_at`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityEffect {
    /// A plan-exhaustion cooldown was armed (or extended) from the reading.
    MarkedExhausted,
    /// A plan-exhaustion cooldown was released by a *newer* reading showing
    /// headroom.
    ClearedExhaustionHold,
    /// The reading left the account-wide hold and its deadline unchanged.
    Unchanged,
}

/// Apply a proactive availability measurement to an account's health record.
///
/// The selection-time counterpart of [`record_terminal_at`]'s reactive
/// `TOKEN_EXHAUSTED` arm: it writes the *same* [`HealthReason::PlanExhausted`]
/// cooldown [`select_healthy_at`] already honours, but from a reading taken
/// before any work is dispatched rather than from a dispatch that already
/// died.
///
/// Three guardrails keep a measurement from ever widening or narrowing more
/// than the evidence supports:
///
/// * **A re-auth hold outranks it.** A broken credential is not a quota fact,
///   and an availability reading is not the independent verification a
///   re-auth release requires ([`record_probe_at`] is).
/// * **A hold is never shortened.** An `Exhausted` reading takes the *later*
///   of the existing deadline and its own, so a reactive hold recorded from a
///   real dispatch failure can never be cut short by a measurement.
/// * **A release requires strictly newer evidence.** `Available` clears a
///   plan-exhaustion cooldown only when the reading post-dates the record it
///   would release; a reading taken before that hold was written says nothing
///   about it. Transient backoffs, session-limit holds and class-scoped credit
///   holds are never touched — they are not plan-exhaustion facts.
pub fn record_availability_at(
    workspace: &Path,
    id: &AccountId,
    outcome: AvailabilityOutcome,
    provenance: &str,
    now: u64,
) -> Result<AvailabilityEffect> {
    if id.name.is_empty() || provenance.is_empty() {
        bail!("account identity and signal provenance are required");
    }
    with_state(workspace, |state| {
        let index = state.accounts.iter().position(|entry| entry.id() == *id);
        let mut entry = index.map_or_else(
            || AccountHealth {
                provider: id.provider,
                name: id.name.clone(),
                reason: HealthReason::Healthy,
                updated_at: now,
                signal_provenance: provenance.to_string(),
                cooldown_until: None,
                consecutive_transient_failures: 0,
                last_success: None,
                last_probe: None,
                class_cooldowns: HashMap::new(),
                quota_released_at: None,
                overlapping_holds: Vec::new(),
            },
            |index| state.accounts.remove(index),
        );
        entry.last_probe = Some(now);
        let effect = if entry.reason == HealthReason::ReauthRequired {
            AvailabilityEffect::Unchanged
        } else {
            match outcome {
                AvailabilityOutcome::Exhausted { until, observed_at } => {
                    if id.provider == AccountProvider::Codex {
                        let saved =
                            release_store::read_or_warn(&release_store::directory(workspace));
                        entry.quota_released_at =
                            entry.quota_released_at.max(saved.get(&id.name).copied());
                    }
                    let previous = (entry.reason, entry.cooldown_until);
                    entry.apply_timed_hold(
                        HealthReason::PlanExhausted,
                        until,
                        Some(observed_at),
                        provenance,
                        now,
                    );
                    if previous != (entry.reason, entry.cooldown_until) {
                        AvailabilityEffect::MarkedExhausted
                    } else {
                        AvailabilityEffect::Unchanged
                    }
                }
                AvailabilityOutcome::Available { observed_at }
                    if observed_at <= now.saturating_add(RELEASE_SKEW_SECS) =>
                {
                    entry.quota_released_at = entry.quota_released_at.max(Some(observed_at));
                    if entry.release_plan_hold(observed_at, provenance, now) {
                        AvailabilityEffect::ClearedExhaustionHold
                    } else {
                        AvailabilityEffect::Unchanged
                    }
                }
                AvailabilityOutcome::Available { .. } => AvailabilityEffect::Unchanged,
            }
        };
        state.accounts.push(entry);
        state
            .accounts
            .sort_by(|a, b| (a.provider as u8, &a.name).cmp(&(b.provider as u8, &b.name)));
        Ok(effect)
    })
}

/// Clear an auth hold only after the caller has independently verified reauth.
pub fn clear_reauth(workspace: &Path, id: &AccountId, provenance: &str) -> Result<()> {
    with_state(workspace, |state| {
        let entry = state
            .accounts
            .iter_mut()
            .find(|entry| entry.id() == *id)
            .ok_or_else(|| anyhow!("no health record for {:?}/{}", id.provider, id.name))?;
        if entry.reason != HealthReason::ReauthRequired {
            bail!("account is not awaiting reauthentication");
        }
        entry.reason = HealthReason::Healthy;
        entry.cooldown_until = None;
        entry.consecutive_transient_failures = 0;
        entry.updated_at = now_epoch_secs();
        entry.signal_provenance = provenance.to_string();
        Ok(())
    })
}

// -----------------------------------------------------------------
// #15091: the fleet heartbeat's Codex account holds
// -----------------------------------------------------------------

/// The `signal_provenance` a remotely learned hold records, so an operator
/// reading `account-health.json` can tell a fleet-reported hold from a local
/// dispatch failure (#15091).
pub const FLEET_HOLD_PROVENANCE: &str = "fleet-heartbeat";

/// The longest account name a fleet hold may carry (#15091). Account names
/// are short (`a-z0-9-`); anything longer is a misbehaving peer, not a pool.
const MAX_FLEET_HOLD_NAME_LEN: usize = 128;

/// The most holds one [`merge_codex_holds`] applies, and the most the
/// captain's aggregate keeps, per heartbeat and in total (#15091). A fleet
/// pool has a handful of accounts; the bound exists so a hostile or buggy
/// peer cannot grow the state file or the answer without limit.
pub const MAX_FLEET_HOLDS: usize = 256;

/// One Codex account-wide hold as it rides the fleet-dispatch heartbeat
/// (#15091): exactly the account-wide fields of [`AccountHealth`] the wire
/// needs — account name, reason, deadline. No credential material, and never
/// a `ReauthRequired` (sticky, no deadline — see the module docs).
///
/// `reason` is a plain string, deliberately not a [`HealthReason`]: a later
/// captain may know a reason this build does not, and an unknown reason must
/// read as "ignore that hold", never as a malformed heartbeat (the
/// mixed-version contract [`super::fleet_probe`] holds for `token_probe`).
/// The vocabulary is the snake_case text [`HealthReason`] serializes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexAccountHold {
    /// Account name (the health record's `name`).
    pub name: String,
    /// The hold's reason (`plan_exhausted`, `transient_failure`,
    /// `session_limit`, `model_credits_exhausted`).
    pub reason: String,
    /// When the hold ends, Unix epoch seconds.
    pub cooldown_until: u64,
    /// When the originating host *learned* this hold (its record's
    /// `updated_at`), Unix epoch seconds. A merge stamps this — not "now" —
    /// into `updated_at` so `record_availability_at`'s "release requires
    /// strictly newer evidence" guardrail still compares like quantities.
    /// Absent from an old peer ⇒ the receiver falls back to `now`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_at: Option<u64>,
}

// Keep comparable clocks through relay, retaining the receipt-time fallback
// for implausibly future observations from older peers.
fn hold_observation(at: Option<u64>, now: u64) -> Option<u64> {
    at.map(|at| {
        if at <= now.saturating_add(RELEASE_SKEW_SECS) {
            at
        } else {
            now
        }
    })
}

/// The wire text of a reason a heartbeat may carry: the **timed,
/// account-wide** holds only (#15091). `Healthy` is not a hold, and
/// `ReauthRequired` is sticky and deadline-less — neither ever rides (nor the sticky `SandboxHoldUnreadable`).
fn timed_reason_wire(reason: HealthReason) -> Option<&'static str> {
    match reason {
        HealthReason::PlanExhausted => Some("plan_exhausted"),
        HealthReason::TransientFailure => Some("transient_failure"),
        HealthReason::SessionLimit => Some("session_limit"),
        HealthReason::ModelCreditsExhausted => Some("model_credits_exhausted"),
        HealthReason::Healthy
        | HealthReason::ReauthRequired
        | HealthReason::SandboxHoldUnreadable => None,
    }
}

/// The [`HealthReason`] a wire reason names, when it is one a merge applies.
/// Unknown text — a newer peer's vocabulary — is `None`, i.e. ignored.
fn timed_reason_of(wire: &str) -> Option<HealthReason> {
    match wire {
        "plan_exhausted" => Some(HealthReason::PlanExhausted),
        "transient_failure" => Some(HealthReason::TransientFailure),
        "session_limit" => Some(HealthReason::SessionLimit),
        "model_credits_exhausted" => Some(HealthReason::ModelCreditsExhausted),
        _ => None,
    }
}

// Only discard an observation when its replacement survives every release
// that it would survive, and blocks at least as long.
fn covers_plan_observation(
    until: u64,
    learned: Option<u64>,
    other_until: u64,
    other_learned: Option<u64>,
) -> bool {
    until >= other_until && learned >= other_learned
}

impl CodexAccountHold {
    /// Select the later deadline, using observation time to break a tie.
    /// A plan deadline always travels with its own observation time.
    #[must_use]
    pub fn relayed(self, other: Self) -> Self {
        let merge_age = self.reason == other.reason && self.reason != "plan_exhausted";
        let learned_at = self.learned_at.max(other.learned_at);
        let mut winner =
            if (other.cooldown_until, other.learned_at) > (self.cooldown_until, self.learned_at) {
                other
            } else {
                self
            };
        if merge_age {
            winner.learned_at = learned_at;
        }
        winner
    }

    /// Keep distinct plan observations on the existing heartbeat list when
    /// neither can replace the other. A release may arrive after both.
    pub(crate) fn merge_into(self, holds: &mut Vec<Self>) {
        let same_reason = |h: &Self| h.name == self.name && h.reason == self.reason;
        if self.reason == "plan_exhausted" {
            let covers = |a: &Self, b: &Self| {
                covers_plan_observation(
                    a.cooldown_until,
                    a.learned_at,
                    b.cooldown_until,
                    b.learned_at,
                )
            };
            if holds.iter().any(|h| same_reason(h) && covers(h, &self)) {
                return;
            }
            holds.retain(|h| !same_reason(h) || !covers(&self, h));
        } else if let Some(i) = holds.iter().position(same_reason) {
            let old = holds.swap_remove(i);
            holds.push(old.relayed(self));
            return;
        }
        if holds.len() < MAX_FLEET_HOLDS {
            holds.push(self);
        }
    }

    /// Whether this hold is one the wire may carry and a merge may apply at
    /// `now`: a sane name, a timed reason, a deadline that is strictly in the
    /// future and no further out than [`MAX_EXHAUSTION_RESET_HORIZON_SECS`].
    ///
    /// The horizon ceiling is the same #8539 judgement a locally recorded
    /// reset horizon passes: a deadline months out is far more likely a
    /// misparse than a real reset, and too *long* a hold idles a working
    /// account with nothing scheduled to notice. An implausible remote hold
    /// is dropped, not clamped — there is no trusted fact left to clamp to.
    #[must_use]
    pub fn is_carriable(&self, now: u64) -> bool {
        !self.name.is_empty()
            && self.name.len() <= MAX_FLEET_HOLD_NAME_LEN
            && timed_reason_of(&self.reason).is_some()
            && self.cooldown_until > now
            && self.cooldown_until <= now.saturating_add(MAX_EXHAUSTION_RESET_HORIZON_SECS)
    }
}

/// This workspace's live Codex account-wide holds, as a heartbeat reports
/// them upward (#15091): every Codex record under a timed hold whose
/// deadline has not passed, sorted by name for a stable wire order.
///
/// The wire vocabulary deliberately includes the short `transient_failure` /
/// `session_limit` holds: their deadlines (`now + 60s` / `now + 30s`) normally
/// expire before a heartbeat delivers them and are then dropped by
/// [`CodexAccountHold::is_carriable`]; one that does land only propagates a
/// host-local blip for under a minute.
///
/// `None` when there is nothing to report — the state file is unreadable
/// (a read failure publishes nothing; the field is omitted, exactly what an
/// old worker sends) or no hold is live. A `ReauthRequired` entry never
/// rides (see [`CodexAccountHold`]).
#[must_use]
pub fn live_codex_holds(workspace: &Path, now: u64) -> Option<Vec<CodexAccountHold>> {
    let state = read_state(workspace).ok()?;
    let mut holds: Vec<CodexAccountHold> = state
        .accounts
        .into_iter()
        .filter(|entry| entry.provider == AccountProvider::Codex)
        .flat_map(|entry| {
            let primary = entry.primary_hold();
            primary
                .into_iter()
                .chain(entry.overlapping_holds)
                .filter_map(move |hold| {
                    let reason = timed_reason_wire(hold.reason)?;
                    (hold.until > now).then(|| CodexAccountHold {
                        name: entry.name.clone(),
                        reason: reason.to_owned(),
                        cooldown_until: hold.until,
                        learned_at: Some(hold.learned_at),
                    })
                })
        })
        .collect();
    holds.sort_by(|a, b| (&a.name, &a.reason).cmp(&(&b.name, &b.reason)));
    (!holds.is_empty()).then_some(holds)
}

/// The workspace roots whose `account-health.json` a draw actually reads
/// (#15091): the registered roots the role runner ticks, or `fallback` when
/// the registry is empty or unreadable (the single-workspace shape).
///
/// `account-health.json` is per-workspace and every consumer reads it at the
/// root it was handed, so a fleet hold must be applied to — and reported
/// from — each of these, never the daemon's own (usually unregistered)
/// host root.
#[must_use]
pub fn codex_health_roots(fallback: &Path) -> Vec<PathBuf> {
    crate::workspace_registry::WorkspaceRegistry::load_effective_roots(fallback)
        .into_iter()
        .filter(|root| root.is_dir())
        .collect()
}

/// The name-sorted union of live holds across roots. Each plan deadline keeps its
/// observation time so a release can distinguish it from a newer, shorter hold.
#[must_use]
pub fn live_codex_holds_across(roots: &[PathBuf], now: u64) -> Option<Vec<CodexAccountHold>> {
    let releases = known_codex_releases_across(roots, now);
    reported_codex_holds(roots, [], &releases, now)
}

/// Remove superseded evidence from the report, even
/// if a contended workspace has yet to clear its local health row.
pub(crate) fn reported_codex_holds(
    roots: &[PathBuf],
    fleet: impl IntoIterator<Item = CodexAccountHold>,
    releases: &[CodexQuotaRelease],
    now: u64,
) -> Option<Vec<CodexAccountHold>> {
    let local = roots
        .iter()
        .flat_map(|root| live_codex_holds(root, now).unwrap_or_default());
    let mut merged = Vec::new();
    for hold in local
        .chain(fleet)
        .filter(|h| !releases.iter().any(|r| r.supersedes(h)))
    {
        hold.merge_into(&mut merged);
    }
    merged.sort_by(|a, b| {
        (&a.name, &a.reason)
            .cmp(&(&b.name, &b.reason))
            .then_with(|| b.cooldown_until.cmp(&a.cooldown_until))
    });
    (!merged.is_empty()).then_some(merged)
}

/// [`merge_codex_holds`] into every root of `roots`; returns the total applied.
pub fn merge_codex_holds_across(roots: &[PathBuf], holds: &[CodexAccountHold], now: u64) -> usize {
    roots
        .iter()
        .map(|root| merge_codex_holds(root, holds, now))
        .sum()
}

/// Merge holds received on a heartbeat answer into this workspace's state
/// (#15091), and return how many were applied.
///
/// **Never narrows** — the module's rule, applied to a remote fact:
///
/// * The later deadline wins. Equal deadlines prefer the newer observation.
///   Same-reason evidence can refresh a hold without shortening it.
/// * A local hold is never cleared or shortened; `class_cooldowns`,
///   `last_success`, transient-failure counters and cursors are untouched.
/// * A `ReauthRequired` entry is never touched — a remote timed hold never
///   converts it, and reauth never rides the wire to be merged back.
/// * A hold is stamped with when it was *learned* (`learned_at`, else
///   `now`). A newer dispatch success supersedes any timed hold; newer
///   measured headroom supersedes only a plan-exhaustion hold.
/// * A hold that is expired, implausibly far out, or names an unknown
///   reason is ignored, never an error.
///
/// Failures never propagate: a worker that cannot merge keeps its local
/// evidence and retries on the next heartbeat (the same contract
/// [`super::fleet_probe::apply_snapshot`] holds).
pub fn merge_codex_holds(workspace: &Path, holds: &[CodexAccountHold], now: u64) -> usize {
    let valid: Vec<&CodexAccountHold> = holds.iter().filter(|h| h.is_carriable(now)).collect();
    if valid.is_empty() {
        return 0;
    }
    let result = (|| -> Result<usize> {
        // A registered checkout may have moved since the registry was read.
        // Create only its state directory, never the workspace itself.
        match fs::create_dir(workspace.join(".loom")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        }
        let _lock = MkdirLock::acquire(&lock_path(workspace)).map_err(anyhow::Error::msg)?;
        let mut state = read_state(workspace)?;
        let releases = release_store::read_or_warn(&release_store::directory(workspace));
        let mut applied = 0;
        for hold in valid.iter().take(MAX_FLEET_HOLDS) {
            let Some(reason) = timed_reason_of(&hold.reason) else {
                continue;
            };
            let observation = hold_observation(hold.learned_at, now);
            if reason == HealthReason::PlanExhausted
                && observation.is_some_and(|at| {
                    releases
                        .get(&hold.name)
                        .is_some_and(|&released| at < released)
                })
            {
                continue;
            }
            let id = AccountId {
                provider: AccountProvider::Codex,
                name: hold.name.clone(),
            };
            let learned = observation.unwrap_or(now);
            match state.accounts.iter().position(|entry| entry.id() == id) {
                None => {
                    state.accounts.push(AccountHealth {
                        provider: AccountProvider::Codex,
                        name: hold.name.clone(),
                        reason,
                        updated_at: learned,
                        signal_provenance: FLEET_HOLD_PROVENANCE.to_string(),
                        cooldown_until: Some(hold.cooldown_until),
                        consecutive_transient_failures: 0,
                        last_success: None,
                        last_probe: None,
                        class_cooldowns: HashMap::new(),
                        quota_released_at: releases.get(&id.name).copied(),
                        overlapping_holds: Vec::new(),
                    });
                    applied += 1;
                }
                Some(index) => {
                    let entry = &mut state.accounts[index];
                    entry.quota_released_at =
                        entry.quota_released_at.max(releases.get(&id.name).copied());
                    if entry.apply_timed_hold(
                        reason,
                        hold.cooldown_until,
                        observation,
                        FLEET_HOLD_PROVENANCE,
                        now,
                    ) {
                        applied += 1;
                    }
                }
            }
        }
        if applied > 0 {
            state
                .accounts
                .sort_by(|a, b| (a.provider as u8, &a.name).cmp(&(b.provider as u8, &b.name)));
            write_state(workspace, &state)?;
        }
        Ok(applied)
    })();
    result.unwrap_or_else(|error| {
        log::warn!(
            "tokens_pool: could not merge the fleet's codex holds into {}: {error}; keeping \
             local evidence",
            state_path(workspace).display()
        );
        0
    })
}

// -----------------------------------------------------------------
// #16472: quota-release evidence (a live headroom reading that lifts a
// plan-exhaustion hold) rides the heartbeat the way a hold does
// -----------------------------------------------------------------

/// The `signal_provenance` a hold released by the session watch's live seat
/// reading records (#16472).
pub const SESSION_WATCH_RELEASE_PROVENANCE: &str = "codex-session-watch";

/// How long a release is announced on the wire (#16472). Local ordering evidence
/// remains usable for the full [`MAX_EXHAUSTION_RESET_HORIZON_SECS`].
pub const RELEASE_EVIDENCE_TTL_SECS: u64 = 24 * 60 * 60;

/// How far ahead of the receiver's clock a release's observation may sit
/// (#16472): ordinary clock skew, never a way to supersede later holds.
const RELEASE_SKEW_SECS: u64 = 300;

/// One observation of plan headroom as it rides the fleet-dispatch heartbeat
/// (#16472): an account and the time the measurement was *taken* (not when
/// it was relayed). Optional on both heartbeat directions, so a peer that
/// sends none continues to report holds normally, and an unknown peer's
/// payload without it reads as "no evidence".
///
/// Evidence, never a command: a receiver clears a plan-exhaustion hold only
/// when `observed_at` is strictly newer than the hold's own evidence, exactly
/// the rule [`record_availability_at`] applies to a local reading. It cannot
/// lift reauthentication, transient, session or model-class restrictions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexQuotaRelease {
    /// Account name (the health record's `name`).
    pub name: String,
    /// When the headroom was measured, Unix epoch seconds.
    pub observed_at: u64,
}

impl CodexQuotaRelease {
    /// Whether the wire may carry this and a merge may apply it at `now`: a
    /// sane name, a real timestamp no further ahead than clock skew, and not
    /// older than [`RELEASE_EVIDENCE_TTL_SECS`].
    #[must_use]
    pub fn is_carriable(&self, now: u64) -> bool {
        self.can_order_holds(now)
            && now.saturating_sub(self.observed_at) <= RELEASE_EVIDENCE_TTL_SECS
    }

    /// An offline peer can replay a live hold long after a release stops riding heartbeats.
    pub(crate) fn can_order_holds(&self, now: u64) -> bool {
        !self.name.is_empty()
            && self.name.len() <= MAX_FLEET_HOLD_NAME_LEN
            && self.observed_at > 0
            && self.observed_at <= now.saturating_add(RELEASE_SKEW_SECS)
            && now.saturating_sub(self.observed_at) <= MAX_EXHAUSTION_RESET_HORIZON_SECS
    }

    /// Whether this evidence post-dates `hold`, so the hold must not be
    /// carried or applied: a dated plan-exhaustion hold learned strictly before
    /// the measurement. An undated hold, another reason's hold, or an equal
    /// time is preserved.
    #[must_use]
    pub fn supersedes(&self, hold: &CodexAccountHold) -> bool {
        hold.name == self.name
            && hold.reason == "plan_exhausted"
            && hold.learned_at.is_some_and(|at| at < self.observed_at)
    }

    /// The later observation of two reports of the same account.
    #[must_use]
    pub fn relayed(self, other: Self) -> Self {
        if other.observed_at > self.observed_at {
            other
        } else {
            self
        }
    }
}

/// This workspace's release evidence, as a heartbeat reports it upward
/// (#16472): every Codex record whose newest observed headroom is recent
/// enough to carry, name-sorted. `None` when unreadable or nothing qualifies,
/// which omits the field exactly as an old worker would.
#[must_use]
pub fn live_codex_releases(workspace: &Path, now: u64) -> Option<Vec<CodexQuotaRelease>> {
    live_codex_releases_across(&[workspace.to_path_buf()], now)
}

/// Union manual ranking observations in workspace rows with the host's durable
/// watch and heartbeat observations. Read the shared file once per report.
#[must_use]
pub fn live_codex_releases_across(roots: &[PathBuf], now: u64) -> Option<Vec<CodexQuotaRelease>> {
    let live: Vec<_> = known_codex_releases_across(roots, now)
        .into_iter()
        .filter(|r| r.is_carriable(now))
        .take(MAX_FLEET_HOLDS)
        .collect();
    (!live.is_empty()).then_some(live)
}

/// Durable ordering evidence is retained for the full exhaustion horizon.
/// Only outgoing release announcements have the shorter heartbeat TTL.
pub(crate) fn known_codex_releases_across(roots: &[PathBuf], now: u64) -> Vec<CodexQuotaRelease> {
    let mut newest = release_store::Observations::new();
    let mut stores = HashSet::new();
    for root in roots {
        let dir = release_store::directory(root);
        if stores.insert(dir.clone()) {
            for (name, observed_at) in release_store::read_or_warn(&dir) {
                release_store::record(&mut newest, name, observed_at);
            }
        }
        if let Ok(state) = read_state(root) {
            for entry in state
                .accounts
                .into_iter()
                .filter(|e| e.provider == AccountProvider::Codex)
            {
                if let Some(observed_at) = entry.quota_released_at {
                    release_store::record(&mut newest, entry.name, observed_at);
                }
            }
        }
    }
    newest
        .into_iter()
        .map(|(name, observed_at)| CodexQuotaRelease { name, observed_at })
        .filter(|r| r.can_order_holds(now))
        .collect()
}

/// Record one batch of evidence per host and reconcile actual plan holds in
/// its registered roots. A duplicate still retries any previously failed clear.
pub fn apply_codex_releases_across(
    roots: &[PathBuf],
    releases: &[CodexQuotaRelease],
    provenance: &str,
    now: u64,
) -> usize {
    let fresh = releases
        .iter()
        .filter(|r| r.is_carriable(now))
        .take(MAX_FLEET_HOLDS);
    reconcile_codex_releases_across(roots, fresh, provenance, now)
}

/// Retry locally known evidence even after it has aged off the wire. Callers
/// admitting a new reading use `apply_codex_releases_across` to check its age.
pub(crate) fn reconcile_codex_releases_across<'a>(
    roots: &[PathBuf],
    releases: impl IntoIterator<Item = &'a CodexQuotaRelease>,
    provenance: &str,
    now: u64,
) -> usize {
    let mut newest = release_store::Observations::new();
    for release in releases {
        release_store::record(&mut newest, release.name.clone(), release.observed_at);
    }
    if newest.is_empty() || provenance.is_empty() {
        return 0;
    }
    let mut stores = HashMap::new();
    let mut cleared = 0;
    for root in roots {
        let dir = release_store::directory(root);
        let saved = stores.entry(dir).or_insert_with_key(|dir| {
            release_store::remember(dir, &newest, now)
                .inspect_err(|error| {
                    log::warn!(
                        "could not record Codex release evidence in {}: {error}",
                        dir.display()
                    );
                })
                .is_ok()
        });
        if *saved {
            match clear_workspace_holds(root, &newest, provenance, now) {
                Ok(count) => cleared += count,
                Err(error) => {
                    log::warn!("could not apply Codex release to {}: {error}", root.display())
                }
            }
        }
    }
    cleared
}

fn clear_workspace_holds(
    workspace: &Path,
    releases: &release_store::Observations,
    provenance: &str,
    now: u64,
) -> Result<usize> {
    let matching = |entry: &AccountHealth| {
        if entry.provider != AccountProvider::Codex {
            return None;
        }
        releases
            .get(&entry.name)
            .copied()
            .filter(|&at| entry.plan_hold_predates(at))
    };
    // A hold writer that acquired the lock before the observation was saved
    // may still commit older evidence. Wait for it before deciding to skip.
    let lock = lock_path(workspace);
    if !lock.exists()
        && !read_state(workspace)?
            .accounts
            .iter()
            .any(|e| matching(e).is_some())
    {
        return Ok(0);
    }
    let _lock = MkdirLock::acquire(&lock).map_err(anyhow::Error::msg)?;
    let mut state = read_state(workspace)?;
    let mut cleared = 0;
    for entry in &mut state.accounts {
        if let Some(at) = matching(entry) {
            entry.release_plan_hold(at, provenance, now);
            cleared += 1;
        }
    }
    if cleared > 0 {
        write_state(workspace, &state)?;
    }
    Ok(cleared)
}

/// Apply release evidence to this workspace's health, returning how many
/// plan-exhaustion holds it cleared (#16472).
///
/// The evidence is the same fact [`record_availability_at`] acts on, learned
/// elsewhere (the session watch's live seat reading, another workspace or
/// host): a hold clears only when the measurement is **strictly newer** than
/// the hold's evidence. Equal or older evidence, `ReauthRequired`, transient,
/// session and class-scoped holds, and a record with no hold are untouched.
/// A cleared record keeps the observation as `quota_released_at`, so a dated
/// exhaustion learned before it cannot re-arm the hold while a genuinely newer
/// one can.
///
/// The state file is rewritten only when a hold clears: the watch calls this
/// every pass, and most passes have nothing to release. Repeating the same
/// evidence is a no-op. Failures never propagate; the next pass or heartbeat
/// retries.
pub fn apply_codex_releases(
    workspace: &Path,
    releases: &[CodexQuotaRelease],
    provenance: &str,
    now: u64,
) -> usize {
    apply_codex_releases_across(&[workspace.to_path_buf()], releases, provenance, now)
}

pub fn account_health(workspace: &Path, id: &AccountId) -> Result<Option<AccountHealth>> {
    Ok(read_state(workspace)?
        .accounts
        .into_iter()
        .find(|entry| entry.id() == *id))
}

/// Every health record in the workspace's `account-health.json`, keyed by
/// account (Issue #8444) — **one** read and parse of the file.
///
/// [`account_health`] answers the same question for a single account, but a
/// caller asking it in a loop re-reads and re-parses the whole file per
/// account and can observe two different versions of it within one logical
/// pass (the role runner's pre-spawn codex gate did exactly that). Fails the
/// same way `account_health` does — an unreadable or malformed state file is
/// an error, never an empty snapshot, so callers keep failing closed on it.
pub fn health_snapshot(workspace: &Path) -> Result<HashMap<AccountId, AccountHealth>> {
    Ok(read_state(workspace)?
        .accounts
        .into_iter()
        .map(|entry| (entry.id(), entry))
        .collect())
}

/// Workspace credential health plus any sandbox holds on these shared profiles.
pub(crate) fn inventory_health_snapshot(
    workspace: &Path,
    inventory: &[AccountDescriptor],
    now: u64,
) -> Result<HashMap<AccountId, AccountHealth>> {
    let mut health = health_snapshot(workspace)?;
    super::sandbox_seat_hold::apply_to_snapshot(&mut health, inventory, now);
    Ok(health)
}

/// Select a healthy account for `provider` — the account-wide question, whose
/// meaning is unchanged by #8058 Phase 2 (a live class-scoped hold still
/// excludes the account). Callers that know which model they are about to run
/// should use [`select_healthy_for_model_at`] instead.
pub fn select_healthy_at(
    workspace: &Path,
    provider: AccountProvider,
    inventory: &[AccountDescriptor],
    now: u64,
) -> Result<AccountDescriptor> {
    select_healthy_for_class_at(workspace, provider, inventory, None, now)
}

/// [`select_healthy_at`], narrowed to the class the **model** belongs to
/// (#8058 Phase 2).
///
/// `model` is a raw alias or pinned ID, resolved through [`model_class_of`].
/// `None`, an empty value, or a model that normalizes to no class all
/// reproduce [`select_healthy_at`] exactly — selection must never fail closed
/// on a model name it does not recognize.
pub fn select_healthy_for_model_at(
    workspace: &Path,
    provider: AccountProvider,
    inventory: &[AccountDescriptor],
    model: Option<&str>,
    now: u64,
) -> Result<AccountDescriptor> {
    let class = model.and_then(model_class_of);
    select_healthy_for_class_at(workspace, provider, inventory, class.as_deref(), now)
}

/// Two weekly readings closer than this are the same reading — a float
/// artifact of `used_percent / 100`, not a real difference in headroom.
const WEEKLY_TIE_EPSILON: f64 = 1e-9;

/// The live weekly utilization (0..1) of each enabled Codex account in
/// `inventory`, keyed by account. An account with no usable weekly reading is
/// simply absent: absent means *unknown*, never zero (#14585).
///
/// Only Codex has a locally recorded weekly window; every other provider gets
/// an empty map and keeps its existing selection order.
fn weekly_utilization_by_account(
    provider: AccountProvider,
    inventory: &[AccountDescriptor],
    now: u64,
) -> HashMap<AccountId, f64> {
    if provider != AccountProvider::Codex {
        return HashMap::new();
    }
    let enabled = || {
        inventory
            .iter()
            .filter(|account| account.id.provider == provider && account.enabled)
    };
    // A lone seat has nothing to be ranked against; skip the reads.
    if enabled().nth(1).is_none() {
        return HashMap::new();
    }
    enabled()
        .filter_map(|account| {
            super::codex_check::weekly_utilization_at(&account.credential_reference, now)
                .map(|fraction| (account.id.clone(), fraction))
        })
        .collect()
}

/// Narrow `candidates` — already reduced to one health group — to the seats
/// tied for the lowest measured weekly utilization, so the round-robin cursor
/// then rotates among *those* (#14585).
///
/// Ranking needs comparable evidence: unless **every** candidate has a weekly
/// reading the group is left untouched and the existing round-robin applies.
/// Preferring the measured seats over unmeasured ones would starve a seat on
/// the strength of someone else's data; a lone unknown is not evidence of
/// headroom *or* of a wall.
fn narrow_to_lowest_weekly_utilization(
    candidates: &mut Vec<AccountDescriptor>,
    weekly: &HashMap<AccountId, f64>,
) {
    if candidates.len() < 2 {
        return;
    }
    let Some(readings) = candidates
        .iter()
        .map(|account| weekly.get(&account.id).copied())
        .collect::<Option<Vec<f64>>>()
    else {
        return;
    };
    let lowest = readings.iter().copied().fold(f64::INFINITY, f64::min);
    let mut keep = readings
        .iter()
        .map(|reading| reading - lowest <= WEEKLY_TIE_EPSILON);
    candidates.retain(|_| keep.next().unwrap_or(false));
}

/// [`select_healthy_for_model_at`] with an **already-normalized** class (see
/// [`model_class_of`]).
///
/// This is the single scan both the class-aware and the account-wide readers
/// share, so the two can never drift — the same shape Phase 1 chose for
/// `bad_tokens::blocking_entry_in_dir_for_class`.
pub fn select_healthy_for_class_at(
    workspace: &Path,
    provider: AccountProvider,
    inventory: &[AccountDescriptor],
    model_class: Option<&str>,
    now: u64,
) -> Result<AccountDescriptor> {
    let model_class = model_class.and_then(normalize_class);
    let model_class = model_class.as_deref();
    // Bounded, read-only rollout and git-config reads (#14585, #18122) — done
    // before the health-state lock is taken so file I/O never extends the
    // critical section.
    let weekly = weekly_utilization_by_account(provider, inventory, now);
    let affinity_slug = super::repo_affinity::repo_affinity_slug(workspace);
    with_state(workspace, |state| {
        for entry in &mut state.accounts {
            if entry.reason == HealthReason::TransientFailure
                && entry.cooldown_until.is_some_and(|deadline| deadline <= now)
            {
                entry.reason = HealthReason::Healthy;
                entry.cooldown_until = None;
                entry.consecutive_transient_failures = 0;
                entry.updated_at = now;
            }
            // Expired class holds are dropped on sight so `class_cooldowns`
            // cannot grow without bound, and the account-wide summary follows
            // them out: once the last class hold has aged away there is
            // nothing left for `ModelCreditsExhausted` to describe.
            let expired = entry.class_cooldowns.len();
            entry.class_cooldowns.retain(|_, deadline| *deadline > now);
            if entry.class_cooldowns.len() != expired
                && entry.class_cooldowns.is_empty()
                && entry.reason == HealthReason::ModelCreditsExhausted
                && entry.cooldown_until.is_none_or(|until| until <= now)
            {
                entry.reason = HealthReason::Healthy;
                entry.updated_at = now;
            }
        }
        let mut health: HashMap<AccountId, AccountHealth> = state
            .accounts
            .iter()
            .cloned()
            .map(|entry| (entry.id(), entry))
            .collect();
        super::sandbox_seat_hold::apply_to_snapshot(&mut health, inventory, now);
        let mut candidates: Vec<_> = inventory
            .iter()
            .filter(|account| account.id.provider == provider && account.enabled)
            .filter(|account| {
                health
                    .get(&account.id)
                    .is_none_or(|entry| entry.is_eligible_for_class_at(now, model_class))
            })
            .cloned()
            .collect();
        candidates.sort_by_key(|account| {
            (
                health
                    .get(&account.id)
                    .map_or(0, |entry| entry.consecutive_transient_failures),
                account.id.name.clone(),
            )
        });
        if candidates.is_empty() {
            let reasons = inventory
                .iter()
                .filter(|account| account.id.provider == provider)
                .map(|account| {
                    let reason = if !account.enabled {
                        "disabled".to_string()
                    } else if let Some(entry) = health.get(&account.id) {
                        match entry.reason {
                            HealthReason::ReauthRequired => "reauth_required".to_string(),
                            HealthReason::SandboxHoldUnreadable => {
                                "sandbox_hold_unreadable".to_string()
                            }
                            // An account-wide cooldown is reported exactly as
                            // before; only when there is none does a live
                            // class hold get named, so the operator can see
                            // *which* class is out rather than a bare
                            // "unavailable" (#8058 Phase 2).
                            _ => match entry.cooldown_until {
                                Some(until) => format!("cooldown_until={until}"),
                                None => entry
                                    .blocking_class_cooldown_at(now, model_class)
                                    .map_or_else(
                                        || "unavailable".to_string(),
                                        |(class, until)| {
                                            format!("model_class={class} cooldown_until={until}")
                                        },
                                    ),
                            },
                        }
                    } else {
                        "unavailable".to_string()
                    };
                    format!("{}={reason}", account.id.name)
                })
                .collect();
            return Err(NoHealthyAccountError { provider, reasons }.into());
        }
        let fewest = health
            .get(&candidates[0].id)
            .map_or(0, |entry| entry.consecutive_transient_failures);
        candidates.retain(|account| {
            health
                .get(&account.id)
                .map_or(0, |entry| entry.consecutive_transient_failures)
                == fewest
        });
        narrow_to_lowest_weekly_utilization(&mut candidates, &weekly);
        let cursor_key = format!("{provider:?}").to_ascii_lowercase();
        let cursor = state.cursors.entry(cursor_key).or_default();
        let chosen = match affinity_slug.as_deref().filter(|_| candidates.len() > 1) {
            Some(slug) => {
                candidates.sort_by(|a, b| a.id.name.cmp(&b.id.name));
                let index = (super::repo_affinity::repo_affinity_hash(slug)
                    % (candidates.len() as u64)) as usize;
                candidates[index].clone()
            }
            None => candidates[*cursor as usize % candidates.len()].clone(),
        };
        *cursor = cursor.saturating_add(1);
        Ok(chosen)
    })
}

pub fn provider_capacity_at(
    workspace: &Path,
    provider: AccountProvider,
    inventory: &[AccountDescriptor],
    now: u64,
) -> Result<ProviderCapacity> {
    let health = inventory_health_snapshot(workspace, inventory, now)?;
    let accounts: Vec<_> = inventory
        .iter()
        .filter(|account| account.id.provider == provider)
        .collect();
    let enabled: Vec<_> = accounts.iter().filter(|account| account.enabled).collect();
    let reauth_required = enabled
        .iter()
        .filter(|account| {
            health
                .get(&account.id)
                .is_some_and(|entry| entry.reason == HealthReason::ReauthRequired)
        })
        .count();
    // Capacity answers the account-wide question, so a live class-scoped hold
    // counts here too (#8058 Phase 2) — `select_healthy_at` excludes the
    // account for exactly that reason, and a capacity report that disagreed
    // with selection would be the dishonest kind.
    let cooldown = enabled
        .iter()
        .filter(|account| {
            health.get(&account.id).is_some_and(|entry| {
                entry.reason != HealthReason::ReauthRequired && !entry.is_eligible_at(now)
            })
        })
        .count();
    // #8058 Phase 3: the classes worth reporting are exactly those some
    // enabled account is *currently* held for. An expired entry names no live
    // hold, so including it would report a class whose count equals `healthy`
    // and tell the operator nothing; a provider with no class-scoped state at
    // all reports an empty map and every surface degrades to `healthy`.
    let live_classes: std::collections::BTreeSet<String> = enabled
        .iter()
        .filter_map(|account| health.get(&account.id))
        .flat_map(|entry| &entry.class_cooldowns)
        .filter(|(_, deadline)| **deadline > now)
        .map(|(class, _)| class.clone())
        .collect();
    let healthy_by_class = live_classes
        .into_iter()
        .map(|class| {
            let count = enabled
                .iter()
                .filter(|account| {
                    health
                        .get(&account.id)
                        .is_none_or(|entry| entry.is_eligible_for_class_at(now, Some(&class)))
                })
                .count();
            (class, count)
        })
        .collect();
    Ok(ProviderCapacity {
        provider,
        raw: accounts.len(),
        enabled: enabled.len(),
        healthy: enabled.len().saturating_sub(reauth_required + cooldown),
        cooldown,
        reauth_required,
        healthy_by_class,
        observed_at: now,
    })
}

#[cfg(test)]
mod tests;
