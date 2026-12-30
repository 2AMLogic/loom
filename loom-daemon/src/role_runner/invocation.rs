//! Runtime admission and traced invocation for scheduled roles.
use super::*;
use crate::observability::lifecycle::pre_launch;

/// The outcome and telemetry from one invocation, captured before the
/// Champion's follow-up ratification runs can reuse the same runner.
pub(super) struct InvocationOutcome {
    pub(super) outcome: RoleTickOutcome,
    pub(super) resolved: Option<crate::role_tick_telemetry::ResolvedLaunch>,
    pub(super) trace: Option<crate::observability::lifecycle::RoleTrace>,
    pub(super) unlaunched: Option<crate::observability::lifecycle::RoleFailure>,
    /// Private to this module, so [`Self::invoke`] is the only way to build
    /// one (#17552).
    _noted: (),
}

impl InvocationOutcome {
    /// Run one ordinary tick's invocation — idle, interval or roll-resume —
    /// and capture what its close pass needs.
    ///
    /// #17552: each of those callers runs the close pass itself, after the
    /// invocation has closed its root, so the invocation is noted as owed its
    /// usage first ([`usage_owed`](crate::observability::lifecycle::usage_owed)):
    /// a daemon that stops between the two leaves a debt recovery pays with a
    /// `run_interrupted` marker, never a run with no usage record of either
    /// kind. Nothing else can build an `InvocationOutcome`, so a caller
    /// cannot hand a close pass an invocation that was not noted.
    pub(super) fn invoke<R: RoleInvocationRunner + ?Sized>(
        runner: &mut R,
        role: &str,
        prompt: &str,
    ) -> Self {
        crate::observability::lifecycle::usage_owed::note();
        let outcome = runner.invoke(role, prompt);
        // A runner that never reached the traced invocation left the note.
        crate::observability::lifecycle::usage_owed::take();
        Self {
            outcome,
            resolved: runner.resolved_launch(),
            trace: runner.trace_context(),
            unlaunched: runner.unlaunched_failure(),
            _noted: (),
        }
    }
}

impl RoleInvocationRunner for ScriptRoleInvocationRunner {
    fn invoke(&mut self, role: &str, prompt: &str) -> RoleTickOutcome {
        let trace_root = self.workspace_root.clone();
        // #13502: the session's output is whatever lands in its role log from
        // here on; remember where the log ended before launch.
        let log_path = role_log_path(&self.logs_dir(), role);
        let log_start = std::fs::metadata(&log_path).map_or(0, |m| m.len());
        let mut output = launch::TickOutput::default();
        self.last_output = None;
        self.resolved_launch = None;
        let (outcome, context, unlaunched) =
            crate::observability::lifecycle::role_invocation_classified(&trace_root, role, || {
                let script = match self.resolve_spawn_bin() {
                    Ok(p) => p,
                    Err(e) => {
                        note_pre_spawn_skip(
                            &self.logs_dir(),
                            role,
                            &format!("spawn-bin unresolved: {e}"),
                        );
                        pre_launch::note(pre_launch::SPAWN_BIN_UNRESOLVED);
                        return RoleTickOutcome::Failure(e);
                    }
                };
                // Resolve the runtime BEFORE the credential-pool preflight (#8408): the
                // gate reads the pool the admitted runtime draws from, never Claude's
                // by default. Claude keeps its old ordering (pool gate ahead of an
                // admission rejection), including on incomplete installations.
                //
                // #8787: a Codex binding whose ONLY unmet requirement is
                // repository isolation (a scheduled Doctor, say) may instead
                // be admitted on verified private-clone containment.
                // Preparation is Docker work, done here on the blocking
                // launch path; the selection it holds is the one the launch
                // uses, never a second account pick.
                let model_hint = resolve_role_runner_model(&self.workspace_root, role);
                let mut containment =
                    crate::tokens_pool::private_workspace::containment::Preparer::new(
                        &self.workspace_root,
                        crate::tokens_pool::private_workspace::JobKind::Role,
                        None,
                        format!("role-{role}-{}", uuid::Uuid::new_v4()),
                        Box::new(move |runtime: &str, drawn: Option<&str>| {
                            // Same precedence as the launch below (#12748):
                            // the draw's model, then the resolved hint.
                            let (model, source) = match drawn {
                                Some(drawn) => (drawn.to_string(), "role-draw".to_string()),
                                None => model_hint.clone(),
                            };
                            let (model, _) =
                                reconcile_unpinned_model_with_runtime(runtime, model, source);
                            (!model.is_empty()).then_some(model)
                        }),
                    );
                let mut admission_result = self.spawn_bin.is_none().then(|| {
                    match crate::runtime_admission::resolve_and_admit(
                        &self.workspace_root,
                        role,
                        None,
                    ) {
                        Err(rejection) if rejection.containment_eligible() => {
                            use crate::runtime_preference::ContainmentPreparer;
                            containment.contain(role, None, None, rejection)
                        }
                        other => other,
                    }
                });
                // #8555: the metered backstop slot this tick's resolution took,
                // if any. It is carried by value from here to the spawn site —
                // never parked in shared state — so the several pre-spawn
                // bail-outs below release it simply by dropping it, and no
                // concurrent role tick or sweep dispatch can collide with it.
                let backstop = match runtime_preflight::check(
                    &self.workspace_root,
                    &self.logs_dir(),
                    role,
                    admission_result.as_ref(),
                    &mut containment,
                    // A role tick has no per-step runtime constraints.
                    None,
                    None,
                    &[],
                    // It draws its tracked attempt (#11726).
                    true,
                    // Nor an item whose capabilities it must hold (#17963).
                    &[],
                ) {
                    // #8554: a configured `runtimes.preference` /
                    // `rolePreference.<role>` list decided this tick's tap —
                    // launch with THAT runtime, not the one static admission
                    // named. Re-pointed here (before model resolution) so
                    // #7894's reconciliation and #5028's mismatch refusal
                    // both judge the model against the runtime that will
                    // actually run. An absent `admitted` means no list applied:
                    // proceed with the admission already resolved, unchanged.
                    Ok(chosen) => {
                        if let Some(runtime) = chosen.admitted {
                            admission_result = Some(Ok(runtime));
                        }
                        chosen.backstop
                    }
                    Err(outcome) => return outcome,
                };
                // Issue #5028 (follow-up to #5001 AC2/AC3): runtime admission now
                // resolves BEFORE the model, because the runtime is a per-role INPUT
                // to the model/runtime mismatch check just below — a Claude-shaped
                // model can only be judged wrong once the admitted runtime is known.
                let admission = if let Some(result) = admission_result {
                    match result {
                        Ok(value) => Some(value),
                        Err(e) => {
                            note_pre_spawn_skip(
                                &self.logs_dir(),
                                role,
                                &format!("runtime admission rejected: {e}"),
                            );
                            return RoleTickOutcome::RuntimeRejected(e);
                        }
                    }
                } else {
                    None
                };
                // Issue #4501: pin the child's model instead of inheriting the account's
                // interactive CLI default (`fable` on the host that filed the issue,
                // where every role child burned the most constrained quota tier and then
                // died on "You've reached your Fable 5 limit").
                // #11726: a role draw whose pick names a model (`claude/opus`)
                // pins it.
                let drawn_model = admission
                    .as_ref()
                    .and_then(|a| a.preference.as_ref())
                    .and_then(|p| p.model.clone());
                let (model, model_source) = match drawn_model {
                    Some(drawn) => (drawn, "role-draw".to_string()),
                    // #14962: through the launch form, which drops a
                    // *configured-tier* model the admitted native profile's
                    // own model differs from (the profile's model launches
                    // instead of a `profile_selection` refusal); a drawn pin
                    // is forwarded verbatim and keeps its refusal.
                    None => resolve_role_runner_model_for_launch(
                        &self.workspace_root,
                        role,
                        admission.as_ref().map(|a| a.runtime.as_str()),
                        admission
                            .as_ref()
                            .and_then(|a| a.preference.as_ref())
                            .and_then(|p| p.model_profile.as_deref()),
                    ),
                };
                // Issue #7894: an UNPINNED model that conflicts with the admitted
                // runtime degrades to the runtime CLI's own default rather than being
                // refused below — see `reconcile_unpinned_model_with_runtime`. Only the
                // shipped-default tier is touched, so an explicit pin still reaches
                // #5028's refusal unchanged.
                let (model, mut model_source) = match &admission {
                    Some(admitted) => reconcile_unpinned_model_with_runtime(
                        &admitted.runtime,
                        model,
                        model_source,
                    ),
                    None => (model, model_source),
                };
                // Issue #5028: refuse a launch whose resolved model is a provable
                // conflict with the just-admitted runtime — e.g.
                // `runtimes.roles.judge = "codex"` with
                // `autonomous.roleRunner.roleModels.judge = "sonnet"`, a Claude-shaped
                // pin the Codex adapter rejects with an HTTP 400. Detected here, before
                // any spawn, so the role runner skips the doomed launch instead of
                // burning a tick (and a token draw) on a guaranteed failure every time
                // (#5001 AC2/AC3). Since #7894 this only ever fires on a model that
                // came from a tier an operator actually configured: an unpinned
                // conflict was already degraded to the CLI-default pass-through just
                // above, so the refusal is now exclusively about a wrong *stated
                // intent*, never about a default nobody chose.
                // Gated on `admission` being `Some` — tests that opt out of admission
                // via `spawn_bin` have no resolved runtime to check against, and are
                // unaffected (mirrors the token-pool preflight's `spawn_bin.is_none()`
                // gate above).
                if let Some(admitted) = &admission {
                    if let Some(reason) =
                        crate::sweep_registry::model_runtime_mismatch(&admitted.runtime, &model)
                    {
                        MODEL_RUNTIME_MISMATCH_SKIP_COUNT.record();
                        let mismatch = ModelRuntimeMismatch {
                            role: role.to_string(),
                            runtime: admitted.runtime.clone(),
                            model,
                            model_source,
                            reason,
                        };
                        note_pre_spawn_skip(&self.logs_dir(), role, &mismatch.detail());
                        return RoleTickOutcome::ModelRuntimeMismatch(mismatch);
                    }
                }
                // Selection-time model fallback (#13873): when no account is
                // usable for the configured model's class, fall one rung down
                // `autonomous.modelFallback.chain` instead of holding the
                // tick. Applied AFTER the mismatch preflight above — a wrong
                // *stated* intent keeps its refusal — and re-resolved on
                // every tick, so the launch returns to the configured model
                // the moment an account usable for it reappears. The
                // per-role log header (model=… source=…) names the fallback
                // through the source label so `role_tick.outcome` records it.
                let model = {
                    let effective = crate::sweep_registry::model_fallback::effective_model(
                        &self.workspace_root,
                        &model,
                    );
                    if let Some(fallback) = &effective.fallback {
                        log::info!(
                            "role_runner: {role} model {from} → {model} (selection-time \
                             fallback: {reason}, #13873)",
                            from = fallback.from,
                            model = effective.model,
                            reason = fallback.reason,
                        );
                        model_source = format!(
                            "{model_source} +fallback({}→{}: {})",
                            fallback.from, effective.model, fallback.reason
                        );
                    }
                    effective.model
                };
                // Issue #8054: the reasoning-effort axis, resolved independently of the
                // model (no shipped default — unconfigured resolves to the empty string,
                // which the emission site renders as no `--effort` argument at all).
                // Resolved AFTER the mismatch preflight above so a refused launch does
                // not pay for a second config read.
                // Issue #14017: resolved against the admitted runtime, so a role that
                // draws both Claude and Codex can carry a different effort for each
                // (`roleEfforts.<role>@<runtime>`) and a Codex launch never runs unset.
                // Issue #14963: through the launch form, which drops an *unqualified*
                // effort the admitted native profile's `allowedEfforts` does not
                // include — the profile's own effort launches instead of a
                // `profile_selection` refusal — while a runtime-qualified pin is
                // forwarded verbatim and keeps its refusal.
                let (effort, effort_source) = resolve_role_runner_effort_for_launch(
                    &self.workspace_root,
                    role,
                    admission.as_ref().map(|a| a.runtime.as_str()),
                    admission
                        .as_ref()
                        .and_then(|a| a.preference.as_ref())
                        .and_then(|p| p.model_profile.as_deref()),
                    // #15205: the post-fallback model `select` will see.
                    Some(model.as_str()),
                );
                // Issue #8056: the launched values, captured for the durable
                // `role_tick.outcome` record. Set here — after every pre-spawn bail-out
                // above has already returned — so "resolved" never claims a model for a
                // tick that skipped before resolving one.
                // #8599: the preference stamp of the runtime this tick landed on
                // rides along with the model/effort, so `role_tick.outcome` can
                // report the chosen tier without re-resolving anything.
                // 2am#4393: the draw that chose this tap rides the tick's
                // exported `loom.role_attempt` span (`None` clears it).
                // #11855: an assigned Judge/Doctor tick's PR rides its span.
                crate::observability::lifecycle::role_target::note_prompt(role, prompt);
                crate::observability::lifecycle::role_draw::note_role_draw(
                    admission
                        .as_ref()
                        .and_then(|a| a.preference.as_ref())
                        .and_then(|p| p.draw.as_deref()),
                );
                self.resolved_launch = Some(
                    crate::role_tick_telemetry::ResolvedLaunch::new(&model, &effort)
                        .with_preference(admission.as_ref().and_then(|a| a.preference.clone()))
                        .with_prompt_tree(&self.workspace_root),
                );
                run_role_with_timeout(
                    &script,
                    &self.workspace_root,
                    &self.gh(),
                    role,
                    prompt,
                    self.logs_dir(),
                    self.timeout,
                    &model,
                    &model_source,
                    &effort,
                    &effort_source,
                    admission.as_ref(),
                    self.load_per_core_override,
                    backstop,
                    containment.take().map(|(selection, _)| selection),
                    self.roll_resume.as_ref(),
                    &mut output,
                )
            });
        self.trace_context = context;
        self.unlaunched_failure = unlaunched;
        self.log_anchor = output.anchor().map(str::to_string);
        self.last_output = output.finish(&log_path, log_start);
        if let Some(launch) = &mut self.resolved_launch {
            // #14664/#16148: the session ids and the evidence of a session at
            // all, read once off this invocation's own output.
            launch.output =
                crate::role_tick_telemetry::LaunchOutput::read(self.last_output.as_deref());
        }
        outcome
    }

    fn last_output(&self) -> Option<String> {
        self.last_output.clone()
    }

    fn log_anchor(&self) -> Option<String> {
        self.log_anchor.clone()
    }

    fn resolved_launch(&self) -> Option<crate::role_tick_telemetry::ResolvedLaunch> {
        self.resolved_launch.clone()
    }

    fn trace_context(&self) -> Option<crate::observability::lifecycle::RoleTrace> {
        self.trace_context.clone()
    }

    fn unlaunched_failure(&self) -> Option<crate::observability::lifecycle::RoleFailure> {
        self.unlaunched_failure.clone()
    }

    fn workspace_root(&self) -> Option<&Path> {
        Some(self.workspace_root.as_path())
    }
}

/// The log bytes appended after `start`, lossily decoded; `None` when the log
/// is unreadable, shrank (rotated), or nothing was appended. Checks `stat`
/// first so an unchanged log is never opened.
pub(super) fn read_log_since(path: &Path, start: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    if std::fs::metadata(path).ok()?.len() <= start {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    if f.metadata().ok()?.len() <= start {
        return None;
    }
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}
