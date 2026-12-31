//! Ordered runtime preference with fall-through (Issue #8436).
//!
//! Runtime selection used to be **static**: `LOOM_RUNTIME` >
//! `runtimes.roles.<role>` / `runtimes.default` > built-in `claude`, decided
//! with no reference to whether the chosen runtime's credentials can actually
//! serve a launch. Exhaustion was handled per runtime and the only response
//! was to stop — the #7708 host-level pool-exhaustion hold for sweeps, the
//! #6201/#8408 pre-spawn skip for role ticks. A host with a dead Claude pool,
//! valid Codex seats, and a working pay-per-use endpoint therefore sat idle.
//!
//! Operator direction (2026-09-20): **prefer the Claude and Codex subscription
//! accounts whenever they can serve the work; use a pay-per-use
//! OpenAI-compatible endpoint through a native runtime only as a backstop.**
//! That is an ordered preference with fall-through, which the static model
//! cannot express — `runtimes.default: "opencode"` would send *all* work to
//! the metered endpoint and strand the seats already paid for.
//!
//! ```jsonc
//! "runtimes": {
//!   "preference": ["claude", "codex", {"runtime": "opencode", "modelProfile": "zai-metered"}],
//!   "rolePreference": { "judge": ["codex", "claude"] },
//!   "backstopCeiling": { "maxConcurrent": 2, "appliesFrom": 2 }
//! }
//! ```
//!
//! # What this module is, and is not
//!
//! It started as only the **resolution half** of #8436: config parsing, the
//! shared availability mapping ([`availability`]), and the pure ordered walk
//! ([`resolve`]). Issue #8554 wired it into dispatch, so a configured
//! `runtimes.preference` now changes real launches at three seams:
//!
//! - `sweep_registry::dispatch` resolves a sweep's runtime through
//!   [`resolve_for_dispatch`] — a one-for-one substitution for
//!   [`crate::runtime_admission::resolve_and_admit`].
//! - `work_finder::pool_preflight`'s #7708 host-level hold arms only when the
//!   **whole** list is unavailable, instead of whenever the Claude pool is dry.
//! - `role_runner::runtime_preflight` lets the list choose a role tick's tap,
//!   keeping the #6201/#8408 pre-spawn gate as the fail-closed reporter.
//!
//! Issue #8555 added the fourth piece: the per-host admission bound on the
//! metered backstop tier ([`ceiling`]), asked during the same walk and applied
//! at the first two of those seams — `resolve_for_dispatch` hands the sweep
//! path a [`ceiling::Reservation`] to attach to the child it spawns. Issue
//! #8599 carried the chosen tier into the `role_tick.outcome` record /
//! per-sweep launch record, via [`PreferenceStamp`] and the shared
//! `crate::launch_env::apply_launch_env` pin site.
//!
//! **A tap's `modelProfile` gates *and* pins (#8602).** [`Tap`]'s optional
//! profile is honoured when [`availability`] decides whether the tap can
//! serve (it reads exactly that profile's provider + credential pool), and
//! [`PreferenceStamp::model_profile`] carries the same value out to
//! [`crate::launch_env::apply_launch_env`], which pins `LOOM_MODEL_PROFILE`
//! beside `LOOM_RUNTIME` so the launched child resolves the identical profile
//! availability just checked. Bare-runtime entries — every tap in the shipped
//! examples that is not the metered backstop — pin nothing, matching
//! `Tap::model_profile`'s own `None`, so "absent config is byte-identical"
//! holds for this field too.
//!
//! # Invariants
//!
//! - **Absent config is byte-identical.** With no `preference`/`rolePreference`
//!   key, [`resolve_runtime`] returns exactly what
//!   [`crate::runtime_admission::resolve_and_admit`] returns, having consulted
//!   no pool at all.
//! - **An operator pin wins outright and disables fall-through.** An explicit
//!   per-dispatch runtime, `LOOM_RUNTIME_<ROLE>`, or `LOOM_RUNTIME` short-
//!   circuits to static resolution even when a preference list is configured.
//!   A pin is a deliberate act; silently routing around it would make it
//!   useless for the debugging it exists for.
//! - **Preference is never an admission override.** A runtime a role cannot be
//!   admitted onto is skipped, never forced. `defaults/runtimes/codex.json`
//!   declares `worktreeIsolation: "partial"` and `builder.json`/`doctor.json`
//!   require it, so for build work `["claude","codex","opencode"]` is
//!   effectively `claude -> opencode`. The same holds for a model profile's
//!   `excludedRoles` (#11400): a `{"runtime":"opencode","modelProfile":
//!   "zai-flash"}` entry is skipped for Judge/Curator as
//!   `not-admitted(excludedRole)`.
//! - **The backstop ceiling bounds spend, it never gates on a human.** A
//!   governed tap that is at its per-host ceiling (or that this work is not
//!   eligible for) is skipped with a recorded reason exactly like an
//!   unavailable tap; the walk continues, a recovered higher tap is still
//!   preferred, and nothing waits for approval. Absent config touches no state
//!   at all.
//! - **Fail-closed stays fail-closed.** When every listed tap is skipped the
//!   result carries no choice, and the caller holds/skips exactly as it does
//!   today. The #7708 hold becomes "hold when the *whole list* is exhausted".
//!
//! # One sweep, one runtime
//!
//! A sweep uses one runtime throughout (`runtime_admission`'s own module
//! doc). Fall-through is therefore decided at **dispatch**, never
//! mid-sweep: a sweep that exhausts its runtime in flight fails and is
//! re-dispatched, where it re-resolves. Hysteresis falls out of that for free
//! — once a higher-preference pool recovers, new spawns return to it while
//! in-flight backstop sweeps finish where they are. No pinning mechanism is
//! needed, and none is provided.
//!
//! # Judge independence
//!
//! A native sweep runs every phase in one session with no subagents, so a
//! preference list that lands Builder and Judge on the same single-session
//! runtime weakens review independence. `rolePreference.judge` exists to keep
//! Judge on a different tap from the one that built the change; prefer
//! configuring it over relying on the fleet-wide order.

pub mod availability;
pub mod ceiling;
pub mod codex_guard;
pub mod handoff;
pub mod launch_failure_hold;
pub mod resolve;
pub mod role_draw;
pub mod sandbox_hold;

pub use availability::{availability, availability_in, Availability, BinaryEnv, CredentialSource};
pub use ceiling::{BackstopCeiling, Intent, Reservation};
pub use resolve::{
    CeilingSkip, ChosenTap, PreferenceStamp, Resolution, SkipReason, SkippedTap, Tap,
    PREFERENCE_LOG_MARKER,
};

use crate::capability::LaunchEnvironment;
use crate::runtime_admission::{canonical_role, ResolvedRuntime, RuntimeRejection, RuntimeSource};
use crate::step_dispatch::rate_limit_retry::RelaunchPlan;
use serde_json::Value;
use std::path::Path;

/// Which config key supplied the preference list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceSource {
    /// `runtimes.rolePreference.<role>` — the per-role override.
    RolePreference,
    /// `runtimes.preference` — the fleet-wide default order.
    FleetPreference,
    /// `runtimes.roleDraw.<role>` — the weighted per-attempt draw (#11726).
    RoleDraw,
    /// A Builder draw pinned to Codex after two failed GLM attempts on its
    /// issue (#16802): the walk ran over that one tap.
    Escalation,
    /// A rate-limited step's relaunch on the runtime it ran on (#16601): the
    /// walk ran over that one tap.
    Relaunch,
}

impl PreferenceSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RolePreference => "role-preference",
            Self::FleetPreference => "preference",
            Self::RoleDraw => "role-draw",
            Self::Escalation => "escalation",
            Self::Relaunch => "relaunch",
        }
    }
}

/// Why resolution stayed on the pre-#8436 static path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticReason {
    /// No `preference`/`rolePreference` key applies to this role.
    NoPreferenceConfigured,
    /// An operator pin is in force; the named source disables fall-through.
    OperatorPin(RuntimeSource),
}

/// The result of asking "what runtime should this launch use?".
#[derive(Debug)]
pub enum Decision {
    /// Static resolution, byte-identical to pre-#8436 behaviour. No credential
    /// pool was read.
    Static {
        reason: StaticReason,
        result: Result<ResolvedRuntime, RuntimeRejection>,
    },
    /// The ordered preference list decided. `resolution.chosen == None` means
    /// every listed tap was skipped: fail closed, exactly as today.
    Preference {
        source: PreferenceSource,
        resolution: Resolution<ResolvedRuntime>,
        /// The backstop slot this decision holds (#8555), present only when
        /// the chosen tap is a governed backstop tier **and** a concurrency
        /// ceiling is configured.
        ///
        /// **The launch path must [`ceiling::Reservation::attach`] it to the
        /// spawned worker's PID.** Until it does, the slot is owned by *this*
        /// process and is released when the `Decision` is dropped — so a
        /// caller that resolves and then does not launch cannot leak it, and a
        /// caller that launches without attaching runs uncounted rather than
        /// pinning a slot forever.
        backstop: Option<ceiling::Reservation>,
        /// The weighted draw's decision record when `roleDraw` decided
        /// (#11726): the walk ran over the drawn order.
        draw: Option<Box<role_draw::RoleDrawRecord>>,
        /// #16802: the Builder escalation that pinned this walk to one tap,
        /// Codex, when one did.
        escalation: Option<Box<crate::step_dispatch::glm_escalation::Escalation>>,
    },
}

impl Decision {
    /// Take the backstop reservation out of this decision, for the launch path
    /// to attach to the worker it spawns.
    pub fn take_backstop(&mut self) -> Option<ceiling::Reservation> {
        match self {
            Self::Static { .. } => None,
            Self::Preference { backstop, .. } => backstop.take(),
        }
    }

    /// The admitted runtime, when one was chosen.
    #[must_use]
    pub fn admitted(&self) -> Option<&ResolvedRuntime> {
        match self {
            Self::Static { result, .. } => result.as_ref().ok(),
            Self::Preference { resolution, .. } => {
                resolution.chosen.as_ref().map(|chosen| &chosen.admitted)
            }
        }
    }

    /// The `# LOOM_RUNTIME_PREFERENCE …` marker for this decision, or `None`
    /// on the static path (which has no tiers to report and whose log output
    /// must not change).
    #[must_use]
    pub fn marker_line(&self) -> Option<String> {
        match self {
            Self::Static { .. } => None,
            Self::Preference {
                source,
                resolution,
                backstop,
                draw,
                escalation,
            } => {
                let mut line = format!("{} source={}", resolution.marker_line(), source.as_str());
                if let Some(draw) = draw {
                    line.push_str(&format!(" {}", draw.marker_fragment()));
                }
                // #16802: why this launch runs on one pinned tap.
                if let Some(escalation) = escalation {
                    line.push_str(&format!(
                        " escalated_from={} failures={}",
                        escalation.from, escalation.failures
                    ));
                }
                // How much of the metered ceiling this launch consumed, so
                // "the fleet is pinned at its backstop ceiling" is greppable
                // from the same marker that records the fall-through itself.
                if let Some(reservation) = backstop {
                    line.push_str(&format!(" backstop={}", reservation.summary()));
                }
                Some(line)
            }
        }
    }

    /// The [`PreferenceStamp`] to carry on the admitted runtime (#8599), or
    /// `None` on the static path (no tiers to report) and in the fail-closed
    /// case (no chosen tap). Stamping the admission is what gets the chosen
    /// tier out of the daemon log and into the per-launch records: the launch
    /// surfaces read it off [`ResolvedRuntime::preference`] rather than
    /// re-resolving anything.
    ///
    /// The stamped marker is [`Self::marker_line`] verbatim — the exact line
    /// the daemon logs, including the `backstop=` reservation summary (#8555)
    /// when the chosen tap holds a metered slot — so the launch record and the
    /// daemon log can never disagree.
    #[must_use]
    pub fn stamp(&self) -> Option<PreferenceStamp> {
        let Self::Preference {
            source,
            resolution,
            draw,
            escalation,
            ..
        } = self
        else {
            return None;
        };
        let mut stamp = role_draw_stamp(resolution.stamp(source.as_str()), draw.as_deref())?;
        if let Some(line) = self.marker_line() {
            stamp.marker = line;
        }
        stamp.escalation = escalation.clone();
        Some(stamp)
    }

    /// Collapse this decision into the ordinary admission shape every
    /// existing dispatch call site already expects, so wiring the preference
    /// resolver in is a straight substitution for
    /// [`crate::runtime_admission::resolve_and_admit`] (#8554).
    ///
    /// The static path's `result` passes through unchanged — including its
    /// `Err` shape — preserving the "absent config is byte-identical"
    /// invariant all the way to the error a caller sees. The preference
    /// path's fail-closed case (every tap skipped) is reported as a
    /// [`RuntimeRejection`] whose `reason` is
    /// [`Resolution::exhausted_diagnostic`], naming every skipped tap and
    /// why, so a refused dispatch stays as diagnosable as the single-runtime
    /// rejection it replaces.
    ///
    /// # Errors
    /// The static path's own rejection, or — on the preference path, when
    /// every listed tap was skipped — the fail-closed rejection built from
    /// [`Resolution::exhausted_diagnostic`].
    pub fn into_admission(self, role: &str) -> Result<ResolvedRuntime, RuntimeRejection> {
        match self {
            Self::Static { result, .. } => result,
            Self::Preference {
                resolution, draw, ..
            } => match resolution.chosen {
                Some(chosen) => Ok(chosen.admitted),
                None => Err(RuntimeRejection {
                    role: role.to_string(),
                    runtime: String::new(),
                    source: RuntimeSource::Preference,
                    unmet_capabilities: vec![],
                    reason: exhausted_with_draw(&resolution, draw.as_deref(), role),
                    exhausted_summary_line: Some(
                        exhausted_summary_with_draw(&resolution, draw.as_deref(), role)
                            .into_boxed_str(),
                    ),
                }),
            },
        }
    }
}

/// Attach a role draw's record (and the model its pick pins) to `stamp`
/// (#11726). Identity when `draw` is `None`.
#[must_use]
pub fn role_draw_stamp(
    stamp: Option<PreferenceStamp>,
    draw: Option<&role_draw::RoleDrawRecord>,
) -> Option<PreferenceStamp> {
    let mut stamp = stamp?;
    if let Some(draw) = draw {
        stamp.model.clone_from(&draw.model);
        stamp
            .marker
            .push_str(&format!(" {}", draw.marker_fragment()));
        stamp.draw = Some(Box::new(draw.clone()));
    }
    Some(stamp)
}

/// [`Resolution::exhausted_diagnostic`] plus the role draw's table, when a
/// draw decided (#11726) — so an empty-after-exclusions stage says so.
#[must_use]
pub fn exhausted_with_draw<T>(
    resolution: &Resolution<T>,
    draw: Option<&role_draw::RoleDrawRecord>,
    role: &str,
) -> String {
    let mut out = resolution.exhausted_diagnostic(role);
    if let Some(draw) = draw {
        out.push_str(&draw.diagnostic_suffix());
    }
    out
}

/// [`Resolution::exhausted_summary_line`] plus the role draw's replay
/// fragment, when a draw decided (#11726) — the one-line counterpart of
/// [`exhausted_with_draw`] that the daemon log's refusal line carries
/// (#14026), so a draw that drew a tap admission then refused still says
/// which table and pick produced the order.
#[must_use]
pub fn exhausted_summary_with_draw<T>(
    resolution: &Resolution<T>,
    draw: Option<&role_draw::RoleDrawRecord>,
    role: &str,
) -> String {
    let mut out = resolution.exhausted_summary_line(role);
    if let Some(draw) = draw {
        out.push_str(&format!(" ({})", draw.marker_fragment()));
    }
    out
}

/// One resolution's answer to "what does this launch run on, and what did
/// choosing it cost?" — the admitted runtime together with the metered
/// backstop slot that settling on it took (#8555).
///
/// The two travel together, by value, because the slot has to reach the
/// spawned child's PID and the runtime has to reach the spawn arguments: they
/// are the same journey. A caller moves this whole value along whatever
/// intermediate already crosses its own resolve→spawn seam
/// (`PreparedIssueDispatch` on the sweep path, the role tick's local on the
/// role-runner path) and calls [`handoff::attach`] at the far end. **Dropping
/// it releases the slot**, so every early return between resolution and spawn
/// is correct with no unwinding code — see [`handoff`] for why this is carried
/// rather than parked in shared state.
///
/// `admitted` is `Option` because a caller may have no runtime to name at all:
/// `sweep_registry`'s hermetic fixtures skip admission entirely, and
/// `role_runner::runtime_preflight` reports "keep the admission you already
/// had" the same way. Neither can hold a backstop slot, so an absent runtime
/// always comes with an absent reservation.
#[derive(Debug, Default)]
pub struct DispatchAdmission {
    /// The runtime this launch should use, when this resolution named one.
    pub admitted: Option<ResolvedRuntime>,
    /// The metered slot the choice consumed, present only when the chosen tap
    /// is a governed backstop tier **and** a ceiling is configured.
    pub backstop: Option<ceiling::Reservation>,
}

impl DispatchAdmission {
    /// "No runtime named here, and nothing metered" — the shape a caller that
    /// opted out of admission gets back.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }
}

/// Resolve the runtime for one dispatch and collapse the answer to the
/// ordinary admission shape, logging the `# LOOM_RUNTIME_PREFERENCE` marker
/// on the way when a preference list actually decided (#8554).
///
/// The point of this wrapper is that a dispatch call site swaps
/// [`crate::runtime_admission::resolve_and_admit`] for it with no branching of
/// its own — same arity, same `Err` shape on the static path — so wiring
/// preference into a call site cannot drift from the marker/collapse handling
/// every other call site does.
///
/// `now` is read here rather than taken as a parameter because every
/// production caller wants the wall clock; a test that needs a pinned clock
/// calls [`resolve_runtime`] directly, which is the seam that takes one.
///
/// # Side effect
/// This is the **dispatch-intent** entry point ([`Intent::Dispatch`]), so
/// settling on a governed backstop tap takes a metered slot (#8555). That is
/// why the return type is [`DispatchAdmission`] rather than a bare
/// [`ResolvedRuntime`]: the slot rides back to the caller, which **must** hand
/// it to the spawned child with [`handoff::attach`]. A caller that drops it
/// instead releases the slot — correct for a dispatch that never launches,
/// and merely uncounted for one that does.
///
/// # Errors
/// The static path's own rejection, a malformed-preference rejection, or —
/// when every listed tap was skipped — the fail-closed rejection
/// [`Decision::into_admission`] builds from
/// [`Resolution::exhausted_diagnostic`].
pub fn resolve_for_dispatch(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
) -> Result<DispatchAdmission, RuntimeRejection> {
    resolve_for_dispatch_with(root, role, explicit, &mut NoContainment, &[])
}

/// [`resolve_for_dispatch`] for a launch path that is able to prepare verified
/// private-clone containment (#8787).
///
/// The preparer is consulted **only** for a candidate whose sole unmet
/// requirement containment can satisfy
/// ([`RuntimeRejection::containment_eligible`]); every other rejection passes
/// through untouched. The contained selection the preparer holds must travel
/// to the spawn together with the admission — see
/// `tokens_pool::private_workspace::containment::Preparer::take`.
///
/// `required` (#17963) is the item's declared host credentials: a launch
/// whose environment does not hold every one is refused `capability_missing`,
/// on the static and pinned paths here as on the walk.
///
/// # Errors
/// As [`resolve_for_dispatch`]; a containment refusal carries the precise
/// unmet obligation appended to the original rejection's reason.
pub fn resolve_for_dispatch_with(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    preparer: &mut dyn ContainmentPreparer,
    required: &[String],
) -> Result<DispatchAdmission, RuntimeRejection> {
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0);
    // A sweep dispatch, not a role tick: the launch-failure hold (#11453)
    // never applies here.
    let context = DispatchContext {
        intent: Intent::Dispatch,
        role_tick: false,
        required_capabilities: required,
        ..Default::default()
    };
    let mut decision = resolve_runtime_contained(root, role, explicit, now, context, preparer)?;
    if let Some(marker) = decision.marker_line() {
        log::info!("runtime_preference: {role} resolved by preference list — {marker} (#8554)");
    }
    // #8599: stamp the decision onto the admission so the launch surfaces can
    // report the chosen tier without re-resolving it. `None` on the static
    // path keeps "absent config is byte-identical" intact all the way to the
    // child's environment.
    let stamp = decision.stamp();
    let backstop = decision.take_backstop();
    // #17963: the walk already gated every candidate it considered, once its
    // seat was reserved; a static or pinned launch is gated here, on what the
    // preparer knows of where it runs.
    let static_path = matches!(decision, Decision::Static { .. });
    let admitted = decision.into_admission(role);
    let mut admitted = if static_path {
        require_capabilities(admitted, required, |admitted| preparer.environment(admitted))?
    } else {
        admitted?
    };
    admitted.preference = stamp;
    Ok(DispatchAdmission {
        admitted: Some(admitted),
        backstop,
    })
}

/// Parse one preference-list entry: a bare runtime id, or an object naming the
/// runtime and the model profile that binds its provider + credential source.
fn parse_tap(entry: &Value, path: &str, index: usize) -> Result<Tap, String> {
    let nonempty = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    match entry {
        Value::String(runtime) => nonempty(Some(runtime))
            .map(|runtime| Tap {
                runtime,
                model_profile: None,
                model: None,
            })
            .ok_or_else(|| format!("{path}[{index}] is an empty runtime name")),
        Value::Object(map) => {
            let runtime = nonempty(map.get("runtime").and_then(Value::as_str))
                .ok_or_else(|| format!("{path}[{index}] must name a non-empty \"runtime\""))?;
            let model_profile = match map.get("modelProfile") {
                None | Some(Value::Null) => None,
                Some(Value::String(profile)) => Some(
                    nonempty(Some(profile))
                        .ok_or_else(|| format!("{path}[{index}] has an empty \"modelProfile\""))?,
                ),
                Some(_) => {
                    return Err(format!("{path}[{index}] \"modelProfile\" must be a string"))
                }
            };
            let unknown: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|key| !matches!(*key, "runtime" | "modelProfile"))
                .collect();
            if !unknown.is_empty() {
                return Err(format!(
                    "{path}[{index}] has unknown key(s): {} (known: runtime, modelProfile)",
                    unknown.join(", ")
                ));
            }
            Ok(Tap {
                runtime,
                model_profile,
                model: None,
            })
        }
        _ => Err(format!(
            "{path}[{index}] must be a runtime name or an object with a \"runtime\" key"
        )),
    }
}

/// Parse a JSON array of preference entries. An **empty** array is `Ok(None)`
/// — "unset, fall through to the next tier" — matching the established
/// empty-value semantics of `runtimes.roles.<role>: ""`.
fn parse_list(value: &Value, path: &str) -> Result<Option<Vec<Tap>>, String> {
    let Some(entries) = value.as_array() else {
        return Err(format!("{path} must be an array of runtime names"));
    };
    if entries.is_empty() {
        return Ok(None);
    }
    let taps = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| parse_tap(entry, path, index))
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = std::collections::BTreeSet::new();
    for tap in &taps {
        if !seen.insert(tap.to_string()) {
            return Err(format!(
                "{path} lists {tap} more than once; a duplicate entry can never be reached and \
                 is more likely a typo than an intent"
            ));
        }
    }
    Ok(taps.into())
}

/// The preference list that applies to `role`, if any:
/// `runtimes.rolePreference.<role>` first, then `runtimes.preference`.
///
/// Fail-closed shape validation, in the spirit of `runtimes.roles` (#4494): an
/// unknown `rolePreference` key, a non-array value, a malformed entry, or a
/// duplicated tap is an **error**, not a silently-ignored entry. A
/// misconfigured preference list that degraded silently would strand work on
/// the very tier the operator was trying to route around.
///
/// # Errors
/// A formatted message naming the offending key, for the caller to surface as
/// a [`RuntimeRejection`] or a `loom-daemon validate` finding.
pub fn preference_for(
    config: &Value,
    role: &str,
) -> Result<Option<(PreferenceSource, Vec<Tap>)>, String> {
    if let Some(per_role) = crate::config_resolver::get_path(config, "runtimes.rolePreference") {
        let Some(map) = per_role.as_object() else {
            return Err(
                "runtimes.rolePreference must be an object mapping role names to preference lists"
                    .to_string(),
            );
        };
        let mut unknown: Vec<String> = map
            .keys()
            .filter(|key| canonical_role(key).is_none())
            .cloned()
            .collect();
        unknown.sort();
        if !unknown.is_empty() {
            return Err(format!(
                "unknown role name(s) in runtimes.rolePreference: {}",
                unknown.join(", ")
            ));
        }
        // Validate EVERY list, not just the requested role's — the same
        // whole-map discipline `validate_runtimes_roles_shape` applies, so a
        // typo in a sibling role's list surfaces on the next launch of any
        // role rather than only when that role happens to tick.
        for (key, value) in map {
            parse_list(value, &format!("runtimes.rolePreference.{key}"))?;
        }
        if let Some(value) = map.get(role) {
            if let Some(taps) = parse_list(value, &format!("runtimes.rolePreference.{role}"))? {
                return Ok(Some((PreferenceSource::RolePreference, taps)));
            }
        }
    }
    let Some(fleet) = crate::config_resolver::get_path(config, "runtimes.preference") else {
        return Ok(None);
    };
    Ok(parse_list(fleet, "runtimes.preference")?
        .map(|taps| (PreferenceSource::FleetPreference, taps)))
}

/// Proactively check a resolved config's preference keys for the same
/// fail-closed problems [`preference_for`] rejects at resolution time, so
/// `loom-daemon validate` can surface them before any launch hits them — the
/// counterpart of
/// [`crate::runtime_admission::check_runtimes_roles_config`].
#[must_use]
pub fn check_runtimes_preference_config(config: &Value) -> Vec<String> {
    // `sweep-lifecycle` is only a probe role here: `preference_for` validates
    // the whole `rolePreference` map plus `runtimes.preference` regardless of
    // which role is asked about.
    let mut findings = match preference_for(config, "sweep-lifecycle") {
        Ok(_) => Vec::new(),
        Err(message) => vec![format!("runtimes preference: {message}")],
    };
    findings.extend(ceiling::check_config(config));
    // #14932: a `runtimes.apiKeyLimits` block that cannot be understood
    // withholds accounts at selection time, so name it here first.
    findings.extend(
        crate::api_keys_pool::limits::ConfiguredLimits::check_config(config)
            .into_iter()
            .map(|offence| format!("runtimes api-key limits: {offence}")),
    );
    findings
}

/// What dispatch knows about the *work* being launched, as opposed to the role
/// launching it.
///
/// It is a struct rather than a bare argument so a later admission question
/// can be added without re-churning every call site.
#[derive(Debug, Clone, Copy, Default)]
pub struct DispatchContext<'a> {
    /// Whether this resolution precedes a real launch (and so may take a
    /// metered slot) or is a read-only probe. Defaults to
    /// [`Intent::Probe`] — `work_finder::pool_preflight` re-resolves on every
    /// tick for every workspace purely to decide whether to hold, and a probe
    /// that consumed capacity would refuse the very dispatch it was asked
    /// about.
    pub intent: Intent,
    /// Whether this resolution is gated as a **role run**: set by
    /// `role_runner::runtime_preflight::check`, for role ticks and stage steps
    /// alike, and by `step_dispatch`'s exhausted-pool retry probe. Such a walk
    /// consults the per-workspace launch-failure hold
    /// ([`launch_failure_hold`], #11453) and, on [`Intent::Dispatch`], holds
    /// the pool slot it picks (#14983). A sweep dispatch and every
    /// `work_finder::pool_preflight` probe default to `false`. It does not
    /// choose the draw's attempt: see [`Self::tracked_attempt`].
    pub role_tick: bool,
    /// Whether a role draw (#11726) takes the role tick's tracked attempt
    /// ([`role_draw::attempts`]) rather than attempt 1. Set only for a role
    /// tick. A stage step leaves it `false`, also where its role runs ticks
    /// too (Champion), and so does everything else (#17838).
    pub tracked_attempt: bool,
    /// #16802: a Builder draw escalated to Codex. The walk then runs over
    /// that one tap alone — no draw table, no preference list — so it never
    /// lands on Claude; with no Codex headroom it fails closed. An operator
    /// pin still wins, as it does over every preference.
    pub escalation: Option<&'a crate::step_dispatch::glm_escalation::Escalation>,
    /// Runtimes that have already approved this head, excluded from independent review.
    pub exclude_runtimes: &'a [String],
    /// #16601: a rate-limited step's relaunch. Pinned, the walk runs over
    /// that one runtime alone — the one whose worktree holds the refused
    /// session's edits — like an escalation; a fallback leaves its given-up
    /// runtimes out of the walk. An escalation in force wins over a pin.
    pub relaunch: Option<&'a crate::step_dispatch::rate_limit_retry::RelaunchPlan>,
    /// #17963: the host credentials the item declares
    /// (`<!-- loom:capability=<name> -->`). A candidate whose **execution
    /// environment** — the host, or the seat the launch is placed in — does
    /// not hold every one of them is passed over like an unavailable tap,
    /// and the callers' static and pinned paths refuse it outright. Empty for
    /// every unmarked item, which leaves the walk byte-identical.
    pub required_capabilities: &'a [String],
}

/// The operator pin in force for `role`, if any — the three tiers that
/// outrank a preference list and disable fall-through.
pub(crate) fn operator_pin(canonical: &str, explicit: Option<&str>) -> Option<RuntimeSource> {
    let set = |value: Option<String>| value.is_some_and(|v| !v.trim().is_empty());
    if set(explicit.map(str::to_string)) {
        return Some(RuntimeSource::Explicit);
    }
    let role_env = format!("LOOM_RUNTIME_{}", canonical.replace('-', "_").to_ascii_uppercase());
    if set(std::env::var(role_env).ok()) {
        return Some(RuntimeSource::RoleEnvironment);
    }
    if set(std::env::var("LOOM_RUNTIME").ok()) {
        return Some(RuntimeSource::GlobalEnvironment);
    }
    None
}

/// Resolve the runtime for `role`, walking the configured preference list
/// against live admission and credential availability.
///
/// `now` is epoch seconds, threaded through to the codex pool's cooldown
/// arithmetic so a test can pin it.
///
/// # Errors
/// A [`RuntimeRejection`] when the preference configuration itself is
/// malformed — resolution fails closed rather than degrading to a silently
/// different order.
pub fn resolve_runtime(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    now: u64,
) -> Result<Decision, RuntimeRejection> {
    resolve_runtime_for(root, role, explicit, now, DispatchContext::default())
}

/// [`resolve_runtime`] with what dispatch knows about the work itself — the
/// form the work finder and role runner call once they carry a
/// [`DispatchContext`].
///
/// # Side effect
/// Unlike the rest of this module, choosing a **governed backstop tap** under a
/// configured ceiling *takes a slot* (a lease file under
/// [`ceiling::lease_dir`]): the count and the choice have to be atomic or two
/// concurrent dispatches both admit at `limit - 1`. The slot rides on the
/// returned [`Decision`] and is released when it drops, so a caller that
/// resolves without launching cannot leak it.
///
/// # Errors
/// As [`resolve_runtime`].
pub fn resolve_runtime_for(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    now: u64,
    context: DispatchContext,
) -> Result<Decision, RuntimeRejection> {
    resolve_runtime_contained(root, role, explicit, now, context, &mut NoContainment)
}

/// A launch path's ability to satisfy a containment-eligible rejection with
/// verified private-clone isolation (#8787).
///
/// Implemented by `tokens_pool::private_workspace::containment::Preparer`,
/// which prepares a leased, Docker-validated, control-boundary-verified
/// private selection and admits against the proof built from it. Resolution
/// itself never constructs a proof. With [`NoContainment`] — every read-only
/// probe, and every caller that cannot carry a prepared selection all the way
/// to its own spawn — behaviour is exactly the pre-#8787 static admission.
pub trait ContainmentPreparer {
    /// Try to admit `role` under `explicit` using verified containment.
    ///
    /// # Errors
    /// The original `rejection` (with the unmet obligation appended) whenever
    /// containment does not apply or cannot be proven. An implementation must
    /// never widen the rejection into an admission on any other basis.
    ///
    /// `drawn_model` is the model a role draw's pick for this candidate pins
    /// (#12748), so account selection is for the model the launch will use.
    fn contain(
        &mut self,
        role: &str,
        explicit: Option<&str>,
        drawn_model: Option<&str>,
        rejection: RuntimeRejection,
    ) -> Result<ResolvedRuntime, RuntimeRejection>;
    /// Reserve a managed seat for a host-admitted candidate before it can win
    /// a dispatch. Read-only probes have no launch to carry the lease to.
    fn reserve_seat(
        &mut self,
        _admitted: &ResolvedRuntime,
        _drawn_model: Option<&str>,
    ) -> Result<(), RuntimeRejection> {
        Ok(())
    }

    /// Return any seat reserved for a candidate the walk passed over.
    fn release(&mut self);

    /// Where a launch on `admitted` runs — on the host, or in the seat the
    /// preparer places it in — which decides what capabilities it holds
    /// (#17963). Asked after [`Self::reserve_seat`], once the seat is known.
    ///
    /// The default is the fail-closed answer: a path that cannot say where
    /// its launch runs is credited with a seat's declarations, never the
    /// host's credentials.
    fn environment(&self, _admitted: &ResolvedRuntime) -> LaunchEnvironment {
        LaunchEnvironment::Seat
    }
}

/// The default: no containment is available on this path.
pub struct NoContainment;

impl ContainmentPreparer for NoContainment {
    fn contain(
        &mut self,
        _role: &str,
        _explicit: Option<&str>,
        _drawn_model: Option<&str>,
        rejection: RuntimeRejection,
    ) -> Result<ResolvedRuntime, RuntimeRejection> {
        Err(rejection)
    }
    fn release(&mut self) {}
}

/// The #17963 refusal of a launch whose execution environment lacks a
/// declared capability: reason `capability_missing`, naming the capability
/// and the runtime. `source` stays whatever admitted the runtime.
#[must_use]
pub(crate) fn capability_missing_rejection(
    admitted: &ResolvedRuntime,
    environment: crate::capability::LaunchEnvironment,
    missing: &[String],
) -> RuntimeRejection {
    RuntimeRejection {
        role: admitted.role.clone(),
        runtime: admitted.runtime.clone(),
        source: admitted.source.clone(),
        unmet_capabilities: vec![],
        reason: format!(
            "{}: {}",
            crate::capability::CAPABILITY_MISSING_REASON,
            crate::capability::missing_detail(environment, &admitted.runtime, missing)
        ),
        exhausted_summary_line: None,
    }
}

/// Refuse `admitted` when the environment `environment` names for it lacks
/// one of `required` (#17963). Identity for an unmarked item.
pub(crate) fn require_capabilities(
    admitted: Result<ResolvedRuntime, RuntimeRejection>,
    required: &[String],
    environment: impl FnOnce(&ResolvedRuntime) -> crate::capability::LaunchEnvironment,
) -> Result<ResolvedRuntime, RuntimeRejection> {
    admitted.and_then(|admitted| {
        let environment = environment(&admitted);
        let missing =
            crate::capability::missing_from_environment(environment, &admitted.runtime, required);
        if missing.is_empty() {
            Ok(admitted)
        } else {
            Err(capability_missing_rejection(&admitted, environment, &missing))
        }
    })
}

/// Whether `rejection` is the #17963 capability refusal, so a caller can
/// keep it from being read as an ordinary admission failure.
#[must_use]
pub fn is_capability_missing(rejection: &RuntimeRejection) -> bool {
    rejection
        .reason
        .starts_with(crate::capability::CAPABILITY_MISSING_REASON)
}

/// Static admission, retried through `preparer` only when containment could
/// satisfy the rejection. The binding is unchanged, so an explicit operator
/// pin stays a pin: a contained retry is always for the SAME runtime the
/// binding chose, never a fall-through to a different one.
pub(crate) fn admit_static(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    model_profile: Option<&str>,
    drawn_model: Option<&str>,
    preparer: &mut dyn ContainmentPreparer,
    exclude_runtimes: &[String],
) -> Result<ResolvedRuntime, RuntimeRejection> {
    // `model_profile` is a preference tap's own profile (#11400), so the
    // profile's `excludedRoles` is judged against the profile the launch will
    // pin, not the fallback default.
    match crate::runtime_admission::resolve_and_admit_profiled(
        root,
        role,
        explicit,
        model_profile,
        crate::runtime_admission::AdmissionContext::Host,
    ) {
        Ok(admitted) if exclude_runtimes.contains(&admitted.runtime) => Err(RuntimeRejection {
            role: admitted.role,
            runtime: admitted.runtime,
            source: admitted.source,
            unmet_capabilities: vec![],
            reason: "runtime already reviewed this head".into(),
            exhausted_summary_line: None,
        }),
        Err(rejection)
            if rejection.containment_eligible()
                && !exclude_runtimes.contains(&rejection.runtime) =>
        {
            preparer.contain(role, explicit, drawn_model, rejection)
        }
        other => other,
    }
}

/// The per-candidate gates a spawn walk asks after admission: the role-tick
/// launch-failure hold (#11453), credential availability, then the backstop
/// ceiling (#8555) — in that order. A contained candidate a gate passes over
/// has its prepared selection released here (#8787).
///
/// Shared verbatim by the real walk ([`resolve_runtime_in`]'s gate closure)
/// and the explain view's per-candidate probe ([`probe_candidate`], #14027),
/// so the read-only view cannot drift from what a launch would decide.
///
/// Returns the backstop slot taken for a governed tap ([`Intent::Dispatch`];
/// a probe is count-less and always `None`).
#[allow(clippy::too_many_arguments)]
fn gate_admitted_candidate(
    root: &Path,
    role: &str,
    tap: &Tap,
    tier: usize,
    admitted: &ResolvedRuntime,
    now: u64,
    context: DispatchContext,
    config: &Value,
    binary_env: &availability::BinaryEnv,
    ceiling_config: Option<&ceiling::BackstopCeiling>,
    preparer: &mut dyn ContainmentPreparer,
) -> Result<Option<ceiling::Reservation>, SkipReason> {
    // A candidate that is about to be skipped must give its account lease
    // back before the walk moves on.
    let release = |preparer: &mut dyn ContainmentPreparer| {
        if admitted.runtime == "codex" {
            preparer.release();
        }
    };
    // #11453: a tap that failed to launch the same deterministic way
    // N times in a row in this workspace is passed over by this
    // role's ticks until its hold clears. Role ticks only: a sweep
    // never reads the hold, and an operator pin never reaches here.
    if context.role_tick {
        let key = launch_failure_hold::Key::new(root, role, tap);
        let fingerprint = || launch_failure_hold::fingerprint(config, tap);
        if let Some(hold) = launch_failure_hold::active(&key, fingerprint, now) {
            release(preparer);
            return Err(SkipReason::Unavailable {
                source: launch_failure_hold::SKIP_SOURCE.to_string(),
                detail: hold.describe(now),
            });
        }
    }
    let credential_source =
        match availability::availability_in(root, tap, admitted, now, binary_env) {
            state if state.is_spawnable() => state.source().clone(),
            state => {
                release(preparer);
                return Err(state
                    .skip_reason()
                    .expect("a non-spawnable availability always yields a skip reason"));
            }
        };
    if context.intent == Intent::Dispatch {
        preparer
            .reserve_seat(admitted, tap.model.as_deref())
            .map_err(|rejection| SkipReason::NotAdmitted {
                unmet: rejection.unmet_capabilities,
                detail: rejection.reason,
            })?;
    }
    // #17963: asked once the seat is reserved, since the seat decides what
    // the launch can reach. A runtime whose environment lacks a declared
    // capability is passed over exactly like a dry one, and gives its seat back.
    if !context.required_capabilities.is_empty() {
        let environment = preparer.environment(admitted);
        let missing = crate::capability::missing_from_environment(
            environment,
            &admitted.runtime,
            context.required_capabilities,
        );
        if !missing.is_empty() {
            release(preparer);
            return Err(SkipReason::Capability {
                detail: crate::capability::missing_detail(environment, &admitted.runtime, &missing),
            });
        }
    }
    // The ceiling is asked LAST, and only for the tiers it governs:
    // credentials first means a tap that could not have run anyway is
    // never charged a metered slot, and asking last means the slot is
    // taken only for a tap the walk is about to return.
    let backstop = match ceiling_config.filter(|c| c.governs(tier)) {
        None => None,
        Some(bound) => match ceiling::admit(bound, role, tap, context.intent) {
            ceiling::Verdict::Admitted(slot) => slot,
            ceiling::Verdict::Refused(reason) => {
                release(preparer);
                return Err(reason);
            }
        },
    };
    // #14983: a dispatching role tick holds the pool slot its pick was drawn
    // against; the availability read above holds nothing, and a tick admits
    // several runs of a role before any child has acquired. Taken after every
    // other gate, so it is only ever held for the tap the walk returns; a
    // refusal here drops `backstop`, which releases that slot.
    if let Err(reason) = hold_pool_slot(root, &credential_source, context) {
        release(preparer);
        return Err(reason);
    }
    Ok(backstop)
}

/// Hold one slot of the API-key pool a spawnable tap draws from (#14983), when
/// this is a **dispatching role tick**: the one caller whose pick is followed
/// by exactly one launch and one acquire. A probe holds nothing. Sweep and
/// step dispatch do not reserve either: they re-resolve per phase, so a
/// reservation there would not pair with an acquire and would hold a slot the
/// sweep's own phases then could not draw.
///
/// The hold is not carried to the launch: the launched child's acquire
/// retires it, and one that is never acquired expires
/// ([`crate::api_keys_pool::reservation`]).
///
/// # Errors
/// [`SkipReason::Unavailable`] when other draws and live spawns hold every
/// slot: the walk passes the tap over and continues down its row.
fn hold_pool_slot(
    root: &Path,
    source: &CredentialSource,
    context: DispatchContext,
) -> Result<(), SkipReason> {
    use crate::api_keys_pool::reservation::{try_reserve, Reserve};
    let CredentialSource::ApiKeys { provider } = source else {
        return Ok(());
    };
    if !(context.role_tick && context.intent == Intent::Dispatch) {
        return Ok(());
    }
    match try_reserve(root, provider) {
        Reserve::Held(_) | Reserve::Unbounded => Ok(()),
        Reserve::AtCap { .. } => Err(SkipReason::Unavailable {
            source: source.wire(),
            detail: availability::reserved_detail(provider),
        }),
    }
}

/// The explain view's per-candidate question (#14027): exactly the question
/// the spawn walk asks one tap of a draw table — admission first (with the
/// caller's containment preparer, so a containment-eligible refusal is
/// retried on the real private-clone path), then the availability and
/// ceiling gates ([`gate_admitted_candidate`]) — asked here one candidate at
/// a time, because the real walk short-circuits on the first admitted tap
/// and the view must mark every candidate.
///
/// A probe never launches and never keeps a prepared selection: the caller's
/// preparer is released before returning, whatever the outcome, so any
/// account lease containment preparation took is finished before the view
/// returns (#14027). Pass [`Intent::Probe`] so the ceiling ask is
/// count-less (#8555).
///
/// # Errors
/// The walk's own skip reason for this tap: [`SkipReason::NotAdmitted`] with
/// the full rejection detail when admission (or its containment retry)
/// refused, [`SkipReason::Unavailable`] on a dry credential pool or a
/// role-tick launch-failure hold, [`SkipReason::Ceiling`] when the metered
/// tier is bound or its configuration is unreadable (the real walk fails
/// closed the same way before it would ask any tap).
pub(crate) fn probe_candidate(
    root: &Path,
    role: &str,
    tap: &Tap,
    tier: usize,
    now: u64,
    context: DispatchContext,
    preparer: &mut dyn ContainmentPreparer,
) -> Result<ResolvedRuntime, SkipReason> {
    let canonical = canonical_role(role).unwrap_or(role);
    let binary_env = availability::BinaryEnv::from_process();
    let config = crate::config_resolver::resolve_effective_config(root);
    let admitted = admit_static(
        root,
        canonical,
        Some(&tap.runtime),
        tap.model_profile.as_deref(),
        tap.model.as_deref(),
        preparer,
        context.exclude_runtimes,
    )
    .map_err(|rejection| SkipReason::NotAdmitted {
        unmet: rejection.unmet_capabilities.clone(),
        detail: rejection.reason.clone(),
    });
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(reason) => {
            preparer.release();
            return Err(reason);
        }
    };
    // A malformed ceiling configuration fails the real walk closed before it
    // asks any tap; the probe renders the same verdict per candidate.
    let ceiling_config = match ceiling::configured(&config) {
        Ok(configured) => configured,
        Err(reason) => {
            preparer.release();
            return Err(SkipReason::Ceiling {
                skip: CeilingSkip::Unknown,
                detail: reason,
            });
        }
    };
    let outcome = gate_admitted_candidate(
        root,
        canonical,
        tap,
        tier,
        &admitted,
        now,
        context,
        &config,
        &binary_env,
        ceiling_config.as_ref(),
        preparer,
    );
    // The probe never launches: a prepared selection is always given back,
    // whatever the gates decided (#14027). A probe is never charged a
    // backstop slot, so the gates' `Ok` slot is always `None` here.
    preparer.release();
    outcome.map(|_slot| admitted)
}

/// [`resolve_runtime_for`] with a [`ContainmentPreparer`] (#8787).
///
/// # Errors
/// As [`resolve_runtime`].
pub fn resolve_runtime_contained(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    now: u64,
    context: DispatchContext,
    preparer: &mut dyn ContainmentPreparer,
) -> Result<Decision, RuntimeRejection> {
    let binary_env = availability::BinaryEnv::from_process();
    resolve_runtime_in(root, role, explicit, now, context, preparer, &binary_env)
}

/// [`resolve_runtime_contained`] with the tier-3 binary gate's environment
/// reads injected (#9368), so a test of the walk decides which CLIs are
/// "installed" without mutating `PATH` or depending on the host.
fn resolve_runtime_in(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    now: u64,
    context: DispatchContext,
    preparer: &mut dyn ContainmentPreparer,
    binary_env: &availability::BinaryEnv,
) -> Result<Decision, RuntimeRejection> {
    let Some(canonical) = canonical_role(role) else {
        // Unknown roles are not this module's error to shape: hand straight
        // back the rejection `resolve_and_admit` already produces for them.
        return Ok(Decision::Static {
            reason: StaticReason::NoPreferenceConfigured,
            result: crate::runtime_admission::resolve_and_admit(root, role, explicit),
        });
    };
    // #16601: a relaunch pinned to the runtime it ran on replaces the walk
    // with that one tap (an escalation in force still wins); a fallback
    // leaves its given-up runtimes out of whatever walk runs.
    let relaunch = context.relaunch.filter(|_| context.escalation.is_none());
    let relaunch_pin = relaunch.and_then(|plan| plan.pinned());
    let relaunch_excluded = (relaunch.is_some() && relaunch_pin.is_none())
        .then(|| {
            let mut excluded = context.exclude_runtimes.to_vec();
            for runtime in relaunch.map(RelaunchPlan::excluded).unwrap_or_default() {
                if !excluded.contains(runtime) {
                    excluded.push(runtime.clone());
                }
            }
            excluded
        })
        .filter(|excluded: &Vec<String>| !excluded.is_empty());
    let exclusions: &[String] = relaunch_excluded
        .as_deref()
        .unwrap_or(context.exclude_runtimes);
    if let Some(pin) = operator_pin(canonical, explicit) {
        // A pin disables fall-through. Containment may satisfy the PINNED
        // runtime's own repository-isolation requirement, but a refusal here
        // never moves the launch to a different runtime (#8787).
        return Ok(Decision::Static {
            reason: StaticReason::OperatorPin(pin),
            result: admit_static(root, role, explicit, None, None, preparer, exclusions),
        });
    }
    let config = crate::config_resolver::resolve_effective_config(root);
    // #11726: a `runtimes.roleDraw` table for this role and attempt replaces
    // the ordered list — the walk below runs over the seeded, weighted order
    // instead. With no table, `rolePreference` decides exactly as before.
    // #16802: an escalated Builder draw replaces both with its one pinned
    // tap, so neither table nor list can offer it Claude. So does a pinned
    // relaunch (#16601).
    let draw_plan = (context.escalation.is_none() && relaunch_pin.is_none())
        .then(|| role_draw::prepare(root, canonical, now, context.tracked_attempt, exclusions))
        .flatten();
    let (source, taps) = if context.escalation.is_some() {
        (
            PreferenceSource::Escalation,
            vec![Tap::runtime(
                crate::step_dispatch::glm_escalation::ESCALATION_ROUTE,
            )],
        )
    } else if let Some(runtime) = relaunch_pin {
        (PreferenceSource::Relaunch, vec![Tap::runtime(runtime)])
    } else if let Some(plan) = &draw_plan {
        (PreferenceSource::RoleDraw, plan.taps())
    } else {
        let listed = preference_for(&config, canonical).map_err(|reason| RuntimeRejection {
            role: canonical.to_string(),
            runtime: String::new(),
            source: RuntimeSource::Preference,
            unmet_capabilities: vec![],
            reason,
            exhausted_summary_line: None,
        })?;
        let Some(listed) = listed else {
            return Ok(Decision::Static {
                reason: StaticReason::NoPreferenceConfigured,
                result: admit_static(root, role, None, None, None, preparer, exclusions),
            });
        };
        listed
    };
    let backstop_ceiling = ceiling::configured(&config).map_err(|reason| RuntimeRejection {
        role: canonical.to_string(),
        runtime: String::new(),
        source: RuntimeSource::Preference,
        unmet_capabilities: vec![],
        reason,
        exhausted_summary_line: None,
    })?;
    // Filled in by the availability closure below when — and only when — the
    // walk settles on a governed backstop tap. `resolve` short-circuits on the
    // first `Ok`, so at most one slot is ever taken per walk, and it always
    // belongs to the tap actually chosen.
    let mut reservation: Option<ceiling::Reservation> = None;
    // Both walk questions may touch the preparer: admission to prepare a
    // contained candidate, availability/ceiling to release one the walk then
    // passes over.
    let preparer = std::cell::RefCell::new(preparer);
    let resolution = resolve::resolve(
        &taps,
        |tap| {
            admit_static(
                root,
                canonical,
                Some(&tap.runtime),
                tap.model_profile.as_deref(),
                tap.model.as_deref(),
                *preparer.borrow_mut(),
                exclusions,
            )
            .map(|mut admitted| {
                // The walk chose among candidates; it is not the operator
                // pin `Explicit` denotes, even though each candidate was
                // offered to admission as an explicit runtime.
                admitted.source = RuntimeSource::Preference;
                admitted
            })
            .map_err(|rejection| SkipReason::NotAdmitted {
                unmet: rejection.unmet_capabilities.clone(),
                detail: rejection.reason.clone(),
            })
        },
        |tier, tap, admitted| {
            let slot = gate_admitted_candidate(
                root,
                canonical,
                tap,
                tier,
                admitted,
                now,
                context,
                &config,
                binary_env,
                backstop_ceiling.as_ref(),
                *preparer.borrow_mut(),
            )?;
            reservation = slot;
            Ok(())
        },
    );
    // An account reservation survives only when its runtime is chosen.
    if !resolution
        .chosen
        .as_ref()
        .is_some_and(|chosen| chosen.admitted.runtime == "codex")
    {
        preparer.borrow_mut().release();
    }
    let draw = draw_plan.map(|plan| Box::new(plan.finish(&resolution)));
    Ok(Decision::Preference {
        source,
        resolution,
        backstop: reservation,
        draw,
        escalation: context
            .escalation
            .map(|escalation| Box::new(escalation.clone())),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod binary_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod capability_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod containment_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod escalation_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod excluded_role_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod gateway_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod launch_failure_hold_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod pooled_tier3_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod relaunch_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod role_draw_resolve_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod sandbox_hold_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod unprovisioned_tests;
