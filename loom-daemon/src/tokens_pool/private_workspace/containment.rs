//! Verified private-clone containment as runtime-admission evidence (#8787).
//!
//! Codex's native `worktreeIsolation` and `hooks` capabilities stay `partial`
//! — their own live-evidence gate is #4495/#4496 and this module does not move
//! it. What an account-private clone provides is a *different*,
//! execution-specific form of repository isolation: the whole clone at
//! `/workspace/repo` is the worker's owned sandbox, it lives on the account's
//! own named volume inside a validated container, and no host checkout,
//! sibling worktree or peer account's repository is mounted anywhere in it.
//! This module turns that verified state into a [`ContainmentProof`] that
//! runtime admission may accept for exactly one requirement
//! ([`crate::runtime_admission::CONTAINMENT_SATISFIES`]).
//!
//! **Containment replaces the filesystem-isolation obligation and nothing
//! else.** A Docker boundary does not stop an authenticated force-push, does
//! not intercept a Loom lifecycle helper, and does not audit an alternate
//! control route — so a proof is refused unless the `loom-private-control-v1`
//! boundary (#8839) is *also* intact for this exact container: the guard code
//! is image-owned and sealed, the effective guard policy is forced from the
//! host onto the Codex process, the profile's `hooks.json` / `config.toml` /
//! `loom-codex-hooks.json` are read-only mount points, the managed
//! registration names the image-owned bridge, **and** the account profile has
//! established Codex hook trust. The obligation-to-mechanism table lives in
//! `defaults/docs/guardrail-parity-codex.md`.
//!
//! A proof has no public constructor and is neither `Clone` nor `Copy`. It is
//! built only
//!
//! - on the host, from a prepared [`dispatch::Selection`] (owned exclusive
//!   lease, durable job identity, container re-inspected **by ID** with its
//!   settings/mounts/ownership re-validated, control identity re-derived
//!   in-container and matched against the one bound at preparation), and
//! - inside the worker, from the host-bound control identity the transport
//!   placed in the container process's own environment via `docker exec`,
//!   re-observed against the running boundary.
//!
//! Neither route can be reached from a configuration flag, a container label,
//! an environment variable alone, or a test-only toggle: every constructor
//! measures the running system.

use super::*;
use crate::runtime_admission::{
    AdmissionContext, ExecutionProvenance, ResolvedRuntime, RuntimeRejection,
};
use crate::tokens_pool::codex_hooks::seal;
use std::collections::BTreeMap;

/// What a proof certifies, recorded verbatim in
/// [`ExecutionProvenance::policy`] so a reader never has to infer it.
pub const POLICY: &str = "clone-isolation+sealed-control-bundle+ro-profile-controls+forced-guard-policy+managed-hook-trusted-or-sealed";

/// Precise unmet obligations. Fixed text only: a refusal is copied into host
/// logs and operator diagnostics, so it must never carry worker output,
/// operator configuration or a profile path's contents.
pub(super) const UNPREPARED: &str = "exclusive writer: this launch holds no prepared private-clone selection (owned account lease plus durable job identity), so no containment can be proven for it";
pub(super) const DRIFTED: &str = "exclusive writer and stale-context refusal: the bound private session container was replaced, renamed, stopped or re-attached between preparation and admission; recover the session before dispatch";
const UNMANAGED: &str = "protected remote operations and Loom lifecycle controls: this private clone ships no Loom hook provisioner, so no managed pre_tool_use bridge is registered for the session; container isolation alone does not prevent an authenticated force-push or a Loom lifecycle mutation";
/// The refusal for a profile whose hook trust is neither recorded nor
/// sealable (#14105). `why` is one of the sealed check's fixed, pathless,
/// secret-free reasons.
fn untrusted(why: &str) -> String {
    format!(
        "protected remote operations and Loom lifecycle controls: the account profile has not \
         established Codex hook trust since Loom's managed registration was installed, and an \
         untrusted hook fails OPEN on the pinned CLI; Loom could not seal the registration \
         instead ({why}). Fix what that names and restart the session, or accept the hook-trust \
         prompt once for this profile with CODEX_HOME at the session's mount point (Codex keys \
         trust by that hooks.json path, so trust accepted on the host does not count), then stop \
         and start the session"
    )
}
const NOT_IN_CONTAINER: &str = "container identity: this process is not running inside the bound private session container, or the clone's identity record does not match the bound job; refusing to claim containment";
const NOT_OWNED_CLONE: &str = "host, sibling and peer repository isolation: the selected clone is not an owned, independent Git root (missing, symlinked, or borrowing objects through anything other than its own read-only origin mirror)";
const MALFORMED: &str = "container identity: the bound container, control identity or base revision is malformed, absent, or predates loom-private-control-v1";
/// The refusal for a `sealed` profile on a session image whose own worker
/// binary predates sealed-registration support (#15397): the host may be
/// current, but the launch would be refused in-container seconds after it
/// started, so it fails closed here instead — before the seat is drawn.
const STALE_SEALED_IMAGE: &str = "sealed registration is unsupported by the running session image: the container's loom-daemon predates it, so an unattended guarded launch would be refused inside the container; recreate the session on a current image (private session containers do not roll with the daemon), or record Codex hook trust for the profile";
/// A proof is valid for the one clone it was measured against (#10796).
pub(super) const WRONG_CLONE: &str = "host, sibling and peer repository isolation: the containment proof or lease is bound to a different repository clone than the one this execution acts on; refusing to reuse another clone's evidence";

/// Evidence that one launch runs inside a verified private clone whose
/// control boundary is intact. Deliberately neither `Clone` nor constructible
/// outside this module.
#[derive(Debug)]
pub struct ContainmentProof {
    runtime: &'static str,
    account: String,
    container_id: String,
    control: String,
    base_revision: String,
    /// Canonical identity key (`host/owner/name`) of the clone this proof was
    /// measured against, and where that clone lives in the container (#10796).
    repository: String,
    clone: String,
}

/// The clone paths a private session can run in: the legacy primary, or one
/// directory of [`WORK_ROOT`] named by a safe slug. Anything else is refused.
pub(super) fn valid_clone(clone: &str) -> bool {
    clone == REPO
        || clone
            .strip_prefix(WORK_ROOT)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|slug| safe_segment(slug) && !slug.contains(".."))
}

/// The canonical key two spellings of one repository share, falling back to
/// the literal text for a legacy shape [`identify`] does not parse.
pub(super) fn repository_key(repository: &str) -> String {
    identify(repository).map_or_else(|_| repository.to_owned(), |id| id.key)
}

impl ContainmentProof {
    fn new(
        account: &str,
        container_id: &str,
        control: &str,
        base_revision: &str,
        repository: &str,
        clone: &str,
    ) -> Result<Self> {
        if !hex(container_id, 64)
            || !hex(control, 64)
            || !(hex(base_revision, 40) || hex(base_revision, 64))
            || repository.is_empty()
            || !valid_clone(clone)
        {
            bail!("{MALFORMED}");
        }
        Ok(Self {
            runtime: "codex",
            account: account.to_owned(),
            container_id: container_id.to_owned(),
            control: control.to_owned(),
            base_revision: base_revision.to_owned(),
            repository: repository_key(repository),
            clone: clone.to_owned(),
        })
    }

    /// Fail closed unless this proof was measured against `repository`.
    ///
    /// # Errors
    /// [`WRONG_CLONE`] when it was measured against another repository.
    pub fn require_repository(&self, repository: &str) -> Result<()> {
        if self.repository != repository_key(repository) {
            bail!("{WRONG_CLONE}");
        }
        Ok(())
    }

    /// Synthetic proof for admission unit tests only. Compiled out of every
    /// non-test build, so no shipped code path — flag, environment variable or
    /// configuration key — can reach it.
    #[cfg(test)]
    pub(crate) fn fixture(account: &str) -> Self {
        Self::new(
            account,
            &"a".repeat(64),
            &"c".repeat(64),
            &"b".repeat(40),
            "https://example.invalid/owner/repo",
            REPO,
        )
        .unwrap()
    }

    /// The single runtime this proof is bound to.
    #[must_use]
    pub fn runtime(&self) -> &str {
        self.runtime
    }

    /// The bound `loom-private-control-v1` identity, for the launch path to
    /// re-check against the container it is about to exec into.
    #[must_use]
    pub fn control(&self) -> &str {
        &self.control
    }

    #[must_use]
    pub fn provenance(
        &self,
        satisfied: Vec<String>,
        native: BTreeMap<String, String>,
    ) -> ExecutionProvenance {
        let short = |value: &str| value.chars().take(12).collect::<String>();
        ExecutionProvenance {
            mode: MODE.into(),
            satisfied,
            native,
            policy: POLICY.into(),
            account: self.account.clone(),
            container: short(&self.container_id),
            control: short(&self.control),
            protocol: PROTOCOL.into(),
            base_revision: self.base_revision.clone(),
            repository: self.repository.clone(),
            clone: self.clone.clone(),
        }
    }
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len && value.chars().all(|c| c.is_ascii_hexdigit())
}

/// Roles that mutate the repository and therefore need the managed policy
/// bridge in addition to containment. Mirrors `spawn-codex.sh`'s
/// `LOOM_CODEX_MUTABLE_ROLES`, plus `sweep-lifecycle`: a full sweep is one
/// runtime launch that runs the Builder and Doctor phases in-process.
#[must_use]
pub fn mutable(role: &str) -> bool {
    matches!(
        crate::runtime_admission::canonical_role(role),
        Some("builder" | "doctor" | "sweep-lifecycle")
    )
}

// ---------------------------------------------------------------------------
// The obligations containment does NOT cover, proven per launch.
// ---------------------------------------------------------------------------

/// How the profile's Codex hook trust is satisfied (#14105).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trust {
    /// A `trusted_hash` is recorded for Loom's entry at the session key.
    Recorded,
    /// None is, but the registration vets as Loom's one entry (profile
    /// controls and nothing else a profile can add). The launch passes the
    /// waiver after the clone's own project layers are vetted from inside
    /// the container ([`waiver_args`], [`in_container`]).
    Sealed,
}

/// Every control-boundary obligation a mutable role needs beyond repository
/// isolation, checked against one observed [`bundle::Report`] and the
/// canonical account profile.
///
/// The caller must already have run [`bundle::accept`]/[`bundle::rebind`] on
/// this report, which is what establishes that the bundle is sealed and
/// digest-intact, the forced policy map is the supported one, the profile's
/// three control files are read-only mount points, and the container's view
/// of them is byte-identical to the host's. What remains, and is checked
/// here, is that the boundary is actually *enforcing* for this clone:
///
/// 1. the clone ships Loom's hook provisioner, so a managed registration is
///    mandatory rather than absent-and-acceptable (`Report::managed`), and
/// 2. Codex will run the registration: hook trust is recorded for it, or the
///    registration is vetted as the only hook source the trust waiver could
///    let run (#10102, [`seal`]). Without either the registration is read
///    and then ignored, silently, by the pinned CLI.
///
/// Both inputs — `hooks.json`, `config.toml` and `loom-codex-hooks.json` — are
/// members of [`bundle::PROFILE_CONTROLS`] and therefore part of the bound
/// control identity, so a verdict taken here is pinned by the same recheck
/// that pins the rest of the boundary at spawn and at exec. Any vetting
/// failure keeps the refusal: the seal only ever adds an admission path.
///
/// `sealed_support` answers whether the RUNNING container's own binary can
/// run the sealed path (#15397). It is consulted **lazily** — only after
/// recorded trust has been ruled out — so a seat with a recorded decision
/// spends zero extra Docker execs. The host passes the
/// [`docker::supports_sealed_trust`] probe; the worker side passes an
/// inherent yes, because there this code IS the image's binary.
pub(super) fn enforcing(
    report: &bundle::Report,
    profile: &Path,
    sealed_support: impl FnOnce() -> bool,
) -> Result<Trust> {
    if !report.managed {
        bail!("{UNMANAGED}");
    }
    if hook_trust_established(profile) {
        return Ok(Trust::Recorded);
    }
    // #15397: a private session container does not roll with the host
    // daemon (#14112), so the image the host would launch into may predate
    // sealed support. Refuse here, on the host, with the image named — not
    // seconds later inside the container after the seat was already drawn.
    if !sealed_support() {
        bail!("{STALE_SEALED_IMAGE}");
    }
    seal::vet_profile(profile, Path::new(PROFILE), &seal_request(Vec::new(), None))
        .map(|_| Trust::Sealed)
        .map_err(|why| anyhow::anyhow!(untrusted(&why)))
}

/// What the sealed check is asked about a private launch: the image-owned
/// bridge registration, not the host-mode workspace-independent command.
fn seal_request(codex_args: Vec<String>, launch_dir: Option<PathBuf>) -> seal::Request {
    seal::Request {
        launch_dir,
        codex_args,
        container: None,
        command: Some(bundle::registration()),
        replay_boundary: false,
    }
}

/// The trust rule of `provision-codex-hooks.sh verify`
/// ([`codex_hooks::trust_at`](super::super::codex_hooks::trust_at)), at the
/// one location a private session runs Codex from: `CODEX_HOME` =
/// [`PROFILE`], the container's mount point. Only a `trusted_hash` keyed to
/// Loom's entry under that path counts; trust taken on the host, for another
/// profile, or for another hook is trust for a hook Codex will not run here.
fn hook_trust_established(profile: &Path) -> bool {
    super::super::codex_hooks::trust_at(profile, Path::new(PROFILE)).0
}

/// The arguments the exec in the container adds ahead of Codex's own: the
/// trust waiver and plugins off, only when a guarded role runs on a profile
/// with no recorded trust and everything Codex could load as a hook source
/// vets as Loom's one entry — the profile controls, this launch's argv, and
/// the project layers of `clone` (which only a process inside the container
/// can see). Anything else is a refusal, never a launch without the hook.
///
/// # Errors
/// [`untrusted`] with the vetting failure.
pub(super) fn waiver_args(role: &str, args: &[String], clone: &Path) -> Result<Vec<String>> {
    waiver_for(Path::new(PROFILE), role, args, clone)
}

/// [`waiver_args`] against the profile files at `profile` (the container's
/// mount point in production; Codex's trust is always keyed to [`PROFILE`]).
pub(super) fn waiver_for(
    profile: &Path,
    role: &str,
    args: &[String],
    clone: &Path,
) -> Result<Vec<String>> {
    if !(mutable(role) || crate::runtime_preference::codex_guard::guarded(role)) {
        return Ok(Vec::new());
    }
    if hook_trust_established(profile) {
        return Ok(Vec::new());
    }
    let request = seal_request(args.to_vec(), Some(clone.to_owned()));
    seal::vet(profile, Path::new(PROFILE), &request)
        .map_err(|why| anyhow::anyhow!(untrusted(&why)))?;
    Ok([
        seal::BYPASS_FLAG,
        seal::PLUGINS_OFF[0],
        seal::PLUGINS_OFF[1],
    ]
    .map(str::to_owned)
    .to_vec())
}

/// `waiver` placed where `spawn-codex.sh` puts it: right after `exec` (and
/// `resume`), ahead of every other flag.
pub(super) fn with_waiver(args: &[String], waiver: Vec<String>) -> Vec<String> {
    let at = match args.first().map(String::as_str) {
        Some("exec") => 1 + usize::from(args.get(1).map(String::as_str) == Some("resume")),
        _ => 0,
    };
    let mut out = args.to_vec();
    out.splice(at..at, waiver);
    out
}

/// What the status commands show for a profile's hook trust (#14105):
/// `recorded` (Codex has a trust decision for Loom's entry), `sealed` (none,
/// but the registration vets, so a launch passes the waiver) or `missing`.
/// Profile-level only: a clone's project layers are vetted at launch.
#[must_use]
pub fn trust_state(profile: &Path) -> &'static str {
    super::super::codex_hooks::trust_state(profile, &bundle::registration())
}

/// [`trust_state`] for the telemetry sampler (#15292): `None` when the profile
/// could not be assessed, so a read failure never reports as `missing`.
#[must_use]
pub fn assessed_trust_state(profile: &Path) -> Option<&'static str> {
    super::super::codex_hooks::assessed_trust_state(profile, &bundle::registration())
}

// ---------------------------------------------------------------------------
// Host side.
// ---------------------------------------------------------------------------

/// Build the host-side proof for an already re-validated container and its
/// freshly re-observed control boundary. Called only by
/// [`dispatch::Selection::contain`], which owns the lease and has just
/// re-inspected the container by ID.
///
/// `sealed_support` is the sealed-trust capability probe for the RUNNING
/// container ([`docker::supports_sealed_trust`] in production); it runs only
/// when the profile has no recorded trust, so a healthy `recorded` seat
/// takes zero extra Docker execs (#15397).
pub(super) fn host_proof(
    config: &Config,
    report: &bundle::Report,
    job: &lease::Job,
    target: &Target,
    sealed_support: impl FnOnce() -> bool,
) -> Result<ContainmentProof> {
    // The durable job must name exactly the clone this selection prepared; a
    // lease left by another clone's job never certifies this one.
    let expected = if target.slug.is_some() {
        target.repository.as_str()
    } else {
        ""
    };
    if job.repository != expected {
        bail!("{WRONG_CLONE}");
    }
    enforcing(report, &config.profile, sealed_support)?;
    ContainmentProof::new(
        &config.account,
        &job.container_id,
        &job.control,
        &job.base_revision,
        &target.repository,
        &target.path,
    )
}

/// Resolve the model a candidate runtime would launch with, so account
/// selection during preparation is model-aware in exactly the way the launch
/// will be. Supplied by the dispatch path that owns model resolution. The
/// second argument is the model a role draw's pick for this candidate pins
/// (#12748), which the launch uses in preference to a configured default.
pub type ModelFor<'a> = Box<dyn Fn(&str, Option<&str>) -> Option<String> + 'a>;

/// Prepare a fresh private selection and try to satisfy an eligible
/// `rejection` with it. The selection — and with it the exclusive account
/// lease — is dropped on every refusal, so a rejected candidate never keeps an
/// account reserved. Docker work happens here, which every caller runs outside
/// its scheduler/registry lock.
#[allow(clippy::too_many_arguments)]
pub fn admit_new(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    rejection: RuntimeRejection,
    model: Option<&str>,
    kind: JobKind,
    issue: Option<u64>,
    owner: &str,
) -> Result<(ResolvedRuntime, dispatch::Selection, ContainmentProof), RuntimeRejection> {
    if !rejection.containment_eligible() {
        return Err(rejection);
    }
    let selection = dispatch::Selection::prepare_contained(
        root,
        model,
        kind,
        issue,
        owner,
        role,
        dispatch::ForgeNeed::of_role(role),
        false,
    );
    admit_selection(root, role, explicit, rejection, selection)
}

fn admit_selection(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    rejection: RuntimeRejection,
    selection: Result<Option<dispatch::Selection>>,
) -> Result<(ResolvedRuntime, dispatch::Selection, ContainmentProof), RuntimeRejection> {
    let mut selection = match selection {
        Ok(Some(selection)) => selection,
        Ok(None) => {
            return Err(rejection.with_containment_failure(
                "host, sibling and peer repository isolation: no private-clone workspace is \
                 configured for the selected Codex account (bare-host, shared-mount and ambient \
                 sessions keep the native partial capability and are refused here)",
            ))
        }
        Err(error) => return Err(rejection.with_containment_failure(&error.to_string())),
    };
    // The bounded walk proved this winning seat moments earlier, in this same
    // dispatch decision with nothing in between; admit against exactly that
    // proof instead of a second Docker inspect-and-exec round-trip (#14626).
    // A selection that arrives unproven still proves fresh here, so nothing
    // outside the walk's own capture is ever admitted against.
    let proof = match selection.proof_for_admission(root) {
        Ok(proof) => proof,
        Err(error) => return Err(rejection.with_containment_failure(&error.to_string())),
    };
    if let Err(error) = require_workspace_repository(root, &proof) {
        return Err(rejection.with_containment_failure(&error.to_string()));
    }
    let admitted = admit_with(root, role, explicit, &proof)?;
    if let Err(error) = selection.record_admission(&admitted) {
        return Err(RuntimeRejection {
            role: admitted.role,
            runtime: admitted.runtime,
            source: admitted.source,
            unmet_capabilities: vec![crate::runtime_admission::CONTAINMENT_SATISFIES.into()],
            reason: format!("could not record containment provenance: {error}"),
            exhausted_summary_line: None,
        });
    }
    log::info!(
        "runtime_admission: {role} admitted on codex via verified private-clone containment — \
         {}{} (#8787)",
        crate::runtime_admission::CONTAINMENT_LOG_MARKER,
        admitted
            .execution
            .as_ref()
            .map(ExecutionProvenance::summary)
            .unwrap_or_default()
    );
    Ok((admitted, selection, proof))
}

/// A proof certifies the clone of the repository this workspace is the host
/// checkout of, nothing else (#10796).
fn require_workspace_repository(root: &Path, proof: &ContainmentProof) -> Result<()> {
    let logical = dispatch::logical_repository(root).context(WRONG_CLONE)?;
    proof.require_repository(&logical)
}

/// Admission against an existing proof. A thin, single-purpose wrapper so no
/// call site has to name [`AdmissionContext`] itself.
///
/// # Errors
/// The ordinary [`RuntimeRejection`] when any requirement other than
/// repository isolation is unmet, or when the proof is bound to a different
/// runtime than the binding chose.
pub fn admit_with(
    root: &Path,
    role: &str,
    explicit: Option<&str>,
    proof: &ContainmentProof,
) -> Result<ResolvedRuntime, RuntimeRejection> {
    crate::runtime_admission::resolve_and_admit_in(
        root,
        role,
        explicit,
        AdmissionContext::PrivateClone(proof),
    )
}

/// The containment side of one dispatch decision. At most one private
/// selection is held at a time; a candidate the preference walk passes over
/// releases it (and its lease) before the walk moves on.
pub struct Preparer<'a> {
    root: PathBuf,
    kind: JobKind,
    issue: Option<u64>,
    owner: String,
    model_for: ModelFor<'a>,
    held: Option<(dispatch::Selection, Option<ContainmentProof>, Option<String>)>,
    seat_unavailable: bool,
    /// Why this launch requires the host checkout (#16588).
    barred: Option<&'static str>,
    /// This preparer answers a read-only diagnostic (`roles draw --explain`)
    /// rather than a launch (#17486): it reserves seats, and takes no
    /// maintenance turn while doing so.
    probe: bool,
}

impl<'a> Preparer<'a> {
    #[must_use]
    pub fn new(
        root: &Path,
        kind: JobKind,
        issue: Option<u64>,
        owner: String,
        model_for: ModelFor<'a>,
    ) -> Self {
        Self {
            root: root.to_owned(),
            kind,
            issue,
            owner,
            model_for,
            held: None,
            seat_unavailable: false,
            barred: None,
            probe: false,
        }
    }

    /// A preparer for a read-only diagnostic (#17486): the seats it reserves
    /// get no maintenance turn, so reading an explanation never reclaims and
    /// never spends the turn the next job is owed.
    #[must_use]
    pub fn probing(mut self) -> Self {
        self.probe = true;
        self
    }

    /// Keep both containment admission and ordinary seat reservation on the
    /// host checkout. A private-only candidate refuses with `why`, so the
    /// preference walk can try another runtime.
    pub fn bar_containment(&mut self, why: &'static str) {
        self.barred = Some(why);
        self.held = None;
    }

    pub(crate) fn model_for_runtime(&self, runtime: &str, drawn: Option<&str>) -> Option<String> {
        (self.model_for)(runtime, drawn)
    }

    /// Whether a candidate could not reserve a seat on this host during the draw.
    pub(crate) fn seat_unavailable(&self) -> bool {
        self.seat_unavailable
    }

    fn note_seat_availability(&mut self, selection: &Result<Option<dispatch::Selection>>) {
        self.seat_unavailable |= selection.as_ref().is_err_and(|error| {
            error.is::<super::AccountBusy>()
                || error.is::<super::super::health::NoHealthyAccountError>()
                // #14578: only a walk where EVERY tried seat was busy means
                // the pool has no idle seat. A seat that failed for any other
                // reason (a containment proof that could not be taken) is
                // reported with its own reason, never counted as busy.
                || error
                    .downcast_ref::<dispatch::NoEligibleSeat>()
                    .is_some_and(|exhausted| exhausted.all_busy)
        });
    }

    /// Hand the prepared selection — and the model it was selected for — to
    /// the launch path. `None` when the launch uses no managed seat.
    pub fn take(&mut self) -> Option<(dispatch::Selection, Option<String>)> {
        self.held
            .take()
            .map(|(selection, _, model)| (selection, model))
    }

    /// Both static admission and the preference walk share one lease,
    /// including when the ledger requests a specific Codex profile.
    pub(crate) fn contain_with_pin(
        &mut self,
        role: &str,
        explicit: Option<&str>,
        drawn_model: Option<&str>,
        rejection: RuntimeRejection,
        pinned_profile: Option<&Path>,
    ) -> Result<ResolvedRuntime, RuntimeRejection> {
        if !rejection.containment_eligible() {
            return Err(rejection);
        }
        if let Some(why) = self.barred {
            return Err(rejection.with_containment_failure(why));
        }
        let model = (self.model_for)("codex", drawn_model);
        // One dispatch holds one account lease. A re-admission during the same
        // decision (the static pass, then the preference walk) reuses the proof
        // already prepared instead of selecting a second account — but only
        // for the same model: account selection is model-aware, so a draw
        // naming a different model gets its own selection (#12748).
        if let Some((selection, Some(proof), held_model)) = &self.held {
            if *held_model == model {
                // A first pass may have fallen back from an unavailable
                // resume to a different seat. Keep that lease for the fresh
                // fallback, but never attach the other profile's session.
                if pinned_profile.is_some_and(|path| !selection.matches_profile(path)) {
                    return Err(rejection.with_containment_failure(dispatch::WRONG_ACCOUNT));
                }
                if let Err(error) = require_workspace_repository(&self.root, proof) {
                    return Err(rejection.with_containment_failure(&error.to_string()));
                }
                return admit_with(&self.root, role, explicit, proof);
            }
        }
        self.held = None;
        let selection = dispatch::Selection::prepare_contained_with_pin(
            &self.root,
            model.as_deref(),
            self.kind,
            self.issue,
            &self.owner,
            role,
            dispatch::ForgeNeed::of_role(role),
            self.probe,
            pinned_profile,
        );
        // Only a failed pool walk establishes seat availability. A failed
        // session pin can still fall back to that walk.
        if pinned_profile.is_none() {
            self.note_seat_availability(&selection);
        }
        let (admitted, selection, proof) =
            admit_selection(&self.root, role, explicit, rejection, selection)?;
        self.held = Some((selection, Some(proof), model));
        Ok(admitted)
    }

    /// Reserve specifically `pinned_profile` for a host-admitted Codex resume
    /// (#18123). When `pinned_profile` is a shared host-mode profile and the
    /// role is guarded (`Judge`, `Champion`), also checks that the profile's
    /// managed hook is ready.
    pub(crate) fn reserve_pinned_seat(
        &mut self,
        admitted: &ResolvedRuntime,
        drawn_model: Option<&str>,
        pinned_profile: &Path,
    ) -> Result<(), RuntimeRejection> {
        if admitted.runtime != "codex" || admitted.execution.is_some() {
            return Ok(());
        }
        crate::runtime_preference::ContainmentPreparer::release(self);
        let model = (self.model_for)("codex", drawn_model);
        let selection = dispatch::Selection::prepare_idle_pinned(
            &self.root,
            model.as_deref(),
            self.kind,
            self.issue,
            &self.owner,
            &admitted.role,
            dispatch::ForgeNeed::of_role(&admitted.role),
            self.barred,
            self.probe,
            pinned_profile,
        )
        .map_err(|error| RuntimeRejection {
            role: admitted.role.clone(),
            runtime: admitted.runtime.clone(),
            source: admitted.source.clone(),
            unmet_capabilities: vec![],
            reason: if error.is::<super::AccountBusy>() {
                dispatch::NO_IDLE_SEAT.to_string()
            } else {
                error.to_string()
            },
            exhausted_summary_line: None,
        })?;
        if selection.is_none()
            && crate::runtime_preference::codex_guard::guarded(&admitted.role)
            && !crate::runtime_preference::codex_guard::ready(&self.root, pinned_profile)
        {
            return Err(RuntimeRejection {
                role: admitted.role.clone(),
                runtime: admitted.runtime.clone(),
                source: admitted.source.clone(),
                unmet_capabilities: vec![],
                reason: "pinned Codex profile guard hook is not ready".to_string(),
                exhausted_summary_line: None,
            });
        }
        self.held = selection.map(|selection| (selection, None, model));
        Ok(())
    }
}

impl crate::runtime_preference::ContainmentPreparer for Preparer<'_> {
    fn contain(
        &mut self,
        role: &str,
        explicit: Option<&str>,
        drawn_model: Option<&str>,
        rejection: RuntimeRejection,
    ) -> Result<ResolvedRuntime, RuntimeRejection> {
        self.contain_with_pin(role, explicit, drawn_model, rejection, None)
    }

    fn reserve_seat(
        &mut self,
        admitted: &ResolvedRuntime,
        drawn_model: Option<&str>,
    ) -> Result<(), RuntimeRejection> {
        if admitted.runtime != "codex" {
            return Ok(());
        }
        let model = (self.model_for)("codex", drawn_model);
        if let Some(execution) = &admitted.execution {
            // Static preflight can present the first admission after a
            // second pass. Never launch it without its own proven lease.
            if let Some((selection, Some(proof), held_model)) = &self.held {
                if *held_model == model
                    && selection.lease().is_some()
                    && selection.name == execution.account
                    && proof.provenance(execution.satisfied.clone(), execution.native.clone())
                        == *execution
                {
                    return Ok(());
                }
            }
            return Err(RuntimeRejection {
                role: admitted.role.clone(),
                runtime: admitted.runtime.clone(),
                source: admitted.source.clone(),
                unmet_capabilities: vec![crate::runtime_admission::CONTAINMENT_SATISFIES.into()],
                reason: UNPREPARED.into(),
                exhausted_summary_line: None,
            });
        }
        self.release();
        let selection = dispatch::Selection::prepare_idle(
            &self.root,
            model.as_deref(),
            self.kind,
            self.issue,
            &self.owner,
            &admitted.role,
            dispatch::ForgeNeed::of_role(&admitted.role),
            self.barred,
            self.probe,
        );
        self.note_seat_availability(&selection);
        let selection = selection.map_err(|error| RuntimeRejection {
            role: admitted.role.clone(),
            runtime: admitted.runtime.clone(),
            source: admitted.source.clone(),
            unmet_capabilities: vec![],
            reason: if error.is::<super::AccountBusy>() {
                dispatch::NO_IDLE_SEAT.to_string()
            } else {
                error.to_string()
            },
            exhausted_summary_line: None,
        })?;
        self.held = selection.map(|selection| (selection, None, model));
        Ok(())
    }

    fn release(&mut self) {
        self.held = None;
    }

    fn environment(&self, admitted: &ResolvedRuntime) -> crate::capability::LaunchEnvironment {
        use crate::capability::LaunchEnvironment;
        match admitted.runtime.as_str() {
            // Every Codex launch this preparer knows enters a managed seat:
            // the private clone it just proved, or the session seat reserved
            // for it. Neither mounts the host's credentials.
            "codex" => LaunchEnvironment::Seat,
            // No account is selected on this path: with seats on the host the
            // answer stays fail-closed until the adapter picks one.
            "claude" => crate::tokens_pool::claude_seat::launch_environment(
                &self.root,
                &admitted.adapter,
                None,
            ),
            runtime => {
                crate::worker_spawn::adapter_environment(runtime, &admitted.adapter, &self.root)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Worker side: runs inside the private session container.
// ---------------------------------------------------------------------------

/// Build the worker-side proof, immediately before the model is exec'd.
///
/// `bound` is the control identity the host wrote onto **this container
/// process** through `docker exec --env` after re-validating the container and
/// lease; a worker cannot write it. The boundary is then re-observed from the
/// image-owned bundle and the read-only profile controls, and must still hash
/// to that same identity.
pub(super) fn in_container(
    account: &str,
    bound: &str,
    revision: &str,
    repository: &str,
    clone: &str,
) -> Result<ContainmentProof> {
    let profile = Path::new(PROFILE);
    let report = bundle::observe(Path::new(bundle::CONTROL_ROOT), profile);
    bundle::rebind(&report, profile, bound)?;
    // The worker side IS the session image's binary (#15397): sealed support
    // is inherent here, and there is no Docker inside the session to ask.
    let trust = enforcing(&report, profile, || true)?;
    // The profile vetted; what the host could not see is the clone Codex starts in.
    if trust == Trust::Sealed {
        seal::vet_project_layers(Path::new(clone))
            .map_err(|why| anyhow::anyhow!(untrusted(&why)))?;
    }
    let id = in_bound_container(revision, repository, clone)?;
    ContainmentProof::new(account, &id, bound, revision, repository, clone)
}

/// Where the identity record of `clone` lives, and that the clone really is
/// the one `repository` names: the primary's record is `/workspace/identity.json`;
/// an additional clone's is `/workspace/work/.identity/<slug>.json` and its
/// directory name must be the slug derived from the repository itself.
pub(super) fn identity_record(repository: &str, clone: &str) -> Result<PathBuf> {
    if !valid_clone(clone) {
        bail!("{NOT_IN_CONTAINER}");
    }
    let Some(slug) = clone
        .strip_prefix(WORK_ROOT)
        .and_then(|r| r.strip_prefix('/'))
    else {
        return Ok(Path::new(ROOT).join("identity.json"));
    };
    if identify(repository).ok().map(|id| id.slug).as_deref() != Some(slug) {
        bail!("{WRONG_CLONE}");
    }
    Ok(Path::new(WORK_ROOT)
        .join(".identity")
        .join(format!("{slug}.json")))
}

/// Prove this process really is inside the container the host bound, and that
/// the clone under it is still an owned, independent Git root. Returns the
/// container ID taken from the clone's own identity record.
///
/// A bare host process cannot satisfy this: it needs the private clone's
/// identity record at `/workspace`, a hostname equal to the bound container's
/// short ID, a read-only root filesystem (one of the settings
/// `docker::validate_settings` requires of the session), and an owned
/// `/workspace/repo` whose only possible object alternate is its own
/// read-only origin mirror (#14680): exactly the canonical mirror path for
/// THIS repository, mounted read-only, never indirect.
fn in_bound_container(revision: &str, repository: &str, clone: &str) -> Result<String> {
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(identity_record(repository, clone)?)?)?;
    let id = record["container_id"].as_str().unwrap_or_default();
    if record["protocol"] != PROTOCOL
        || !hex(id, 64)
        || record["revision"] != revision
        || record["repository"].as_str() != Some(repository)
        || std::env::var("LOOM_PRIVATE_REPOSITORY").ok().as_deref() != Some(repository)
    {
        bail!("{NOT_IN_CONTAINER}");
    }
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")?;
    if hostname.trim() != &id[..12] || !path_read_only(Path::new("/"))? {
        bail!("{NOT_IN_CONTAINER}");
    }
    let repo = Path::new(clone);
    if repo.canonicalize()? != repo || !std::fs::symlink_metadata(repo.join(".git"))?.is_dir() {
        bail!("{NOT_OWNED_CLONE}");
    }
    repository::verify_alternates(repo, mirror_alternate(repository).as_deref())?;
    // With an alternate present, prove it is the read-only mirror bind it
    // claims to be — from inside the worker, where the proof counts (#14680).
    if let Ok(content) = std::fs::read_to_string(repo.join(".git/objects/info/alternates")) {
        let mirror = PathBuf::from(content.trim());
        let metadata = std::fs::symlink_metadata(&mirror)?;
        if !metadata.is_dir()
            || mirror.canonicalize()? != mirror
            || mirror.join("info/alternates").exists()
            || !path_read_only(&mirror)?
        {
            bail!("{NOT_OWNED_CLONE}");
        }
    }
    // No process environment may widen the object stores this clone reads.
    if std::env::var("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        bail!("{NOT_OWNED_CLONE}");
    }
    Ok(id.to_owned())
}

/// Whether the filesystem at `path` is mounted read-only, as the container's
/// own mount table reports it: the root filesystem for the container check,
/// and the origin mirror bind for the alternate check (#14680).
fn path_read_only(path: &Path) -> Result<bool> {
    let path = std::ffi::CString::new(path.to_string_lossy().as_bytes())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(stat.f_flag & libc::ST_RDONLY != 0)
}
