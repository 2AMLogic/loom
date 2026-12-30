//! Slow private workspace admission runs without holding the registry mutex.
use super::*;
use crate::gh_invocation::AccessIntent;
use crate::tokens_pool::private_workspace::{containment::Preparer, dispatch::Selection, JobKind};

pub(crate) struct PreparedLaunch {
    pub admission: crate::runtime_preference::DispatchAdmission,
    pub model: Option<String>,
    pub selection: Option<Selection>,
}

/// The selection the preference walk left held, and the model it was selected
/// for, for the launch to use. A contained admission always holds one; a
/// host-admitted Codex candidate can too (`reserve_seat`, #14481), and is
/// consumed here rather than dropped and prepared a second time (#14512).
pub(crate) fn take_held(
    containment: &mut Preparer<'_>,
    contained: bool,
) -> Result<Option<(Selection, Option<String>)>> {
    let held = containment.take();
    if contained && held.is_none() {
        anyhow::bail!("contained admission lost its prepared private selection");
    }
    Ok(held)
}

pub(crate) fn prepare(
    registry: &Arc<Mutex<SweepRegistry>>,
    kind: &SweepKind,
    idempotency_key: Option<&str>,
    model: DispatchModel<'_>,
) -> Result<Option<PreparedLaunch>> {
    let forge = {
        let registry = registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idempotency_key.is_some_and(|key| registry.find_running_by_key(key).is_some()) {
            return Ok(None);
        }
        registry.forge_twin()
    };
    let config = &forge.config;
    if config.skip_label_flip {
        return Ok(None);
    }
    // #9548: IPC and scheduled dispatch both pass here. A sweep claims,
    // leases and comments on the workspace's repo; refuse one this
    // installation may not write to (the claim flip failing does not stop a
    // dispatch on its own).
    let gh = config
        .gh_bin
        .clone()
        .unwrap_or_else(crate::write_scope::default_gh);
    if let crate::write_scope::Verdict::Deny(why) =
        crate::write_scope::root_writable_with(&config.workspace_root, &gh)
    {
        anyhow::bail!("dispatch refused (#9548): {why}");
    }
    // A step gets its own requirements through step_spawn. PR sets have no
    // issue body to check. Resolve the repository and read outside the mutex.
    let required_capabilities = match kind {
        SweepKind::Issue(issue) => forge.declared_capabilities(*issue)?,
        SweepKind::Step { .. } | SweepKind::PrSet(_) => Vec::new(),
    };
    // A step on an issue is that issue's work, as its sweep would be; a PR
    // step names no exported issue (#11898).
    let issue = kind.issue_number().map(u64::from);
    // Verified private-clone containment (#8787) is prepared HERE — outside
    // the registry lock, where the rest of the Docker work already happens —
    // and only for a candidate whose sole unmet requirement it can satisfy.
    // The selection it holds is the exact one the launch uses: there is no
    // second account-selection pass, and a candidate the walk passes over
    // hands its lease back before the walk moves on.
    let owner = format!("dispatch-{}", uuid::Uuid::new_v4());
    let mut containment = Preparer::new(
        &config.workspace_root,
        JobKind::Sweep,
        issue,
        owner.clone(),
        Box::new(|runtime: &str, _drawn: Option<&str>| {
            model.resolve_for_runtime(config, kind, Some(runtime))
        }),
    );
    let admission = match crate::runtime_preference::resolve_for_dispatch_with(
        &config.workspace_root,
        "sweep-lifecycle",
        None,
        &mut containment,
        &required_capabilities,
    ) {
        Ok(admission) => admission,
        Err(rejection) => {
            registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .emit_event(Event::SweepGlobalRuntimeRejected {
                    kind: kind.clone(),
                    role: rejection.role.clone(),
                    runtime: rejection.runtime.clone(),
                    runtime_source: rejection.source.clone(),
                    unmet_capabilities: rejection.unmet_capabilities.clone(),
                    reason: rejection.reason.clone(),
                    repo: None,
                });
            return Err(rejection.into());
        }
    };
    let contained = admission
        .admitted
        .as_ref()
        .is_some_and(|admitted| admitted.execution.is_some());
    let (selection, resolved) =
        if let Some((selection, model)) = take_held(&mut containment, contained)? {
            (Some(selection), model)
        } else {
            // Nothing was held: release any transient lease the walk took and
            // fall back to the unchanged preparation path.
            drop(containment);
            let resolved = model.resolve(config, kind, admission.admitted.as_ref());
            let selection = Selection::prepare_for_role(
                &config.workspace_root,
                admission
                    .admitted
                    .as_ref()
                    .map_or("claude", |a| a.runtime.as_str()),
                resolved.as_deref(),
                JobKind::Sweep,
                issue,
                &owner,
                Some("sweep-lifecycle"),
                crate::tokens_pool::private_workspace::dispatch::ForgeNeed::of_kind(JobKind::Sweep),
            )?;
            (selection, resolved)
        };
    Ok(Some(PreparedLaunch {
        admission,
        model: resolved,
        selection,
    }))
}

impl SweepRegistry {
    /// A trusted empty body declares no requirements. An unreadable body
    /// defers dispatch before it can claim anything (#17963).
    fn declared_capabilities(&self, issue: u32) -> Result<Vec<String>> {
        let root = &self.config.workspace_root;
        let declaration = if crate::gitea_read::on_gitea(root) {
            crate::gitea_builder::declaration_text(root, None, issue).ok()
        } else {
            self.github_declaration_text(issue)
        };
        let Some(text) = declaration else {
            anyhow::bail!(
                "dispatch deferred (#17963): the body of issue #{issue} could not be read, so its \
                 declared capabilities are unknown"
            );
        };
        Ok(crate::capability::required_for_launch(&text))
    }

    /// The text that declares `issue`'s capabilities on GitHub: its body when
    /// the opener is trusted, else the trusted comments' marker lines.
    fn github_declaration_text(&self, issue: u32) -> Option<String> {
        use crate::comment_trust::records;
        let (owner, repo) = self.resolve_owner_repo()?;
        let gh = self.resolved_gh();
        let cmd = self
            .gh_inv("guard.issue_declaration", AccessIntent::Read, &gh)
            .arg("api")
            .arg(format!("repos/{owner}/{repo}/issues/{issue}"))
            .arg("--jq")
            .arg(format!("{{body: (.body // \"\"), {}}}", records::AUTHOR_JQ));
        let output = self.run_counted(cmd).ok()??;
        if !output.status.success() {
            return None;
        }
        let row: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        let body = row.get("body")?.as_str()?;
        let policy = crate::comment_trust::TrustPolicy::for_root(&self.config.workspace_root);
        if policy.trusts_json(&row) {
            return Some(body.to_owned());
        }
        // The same `gh` as the body read. No trusted comment declares nothing;
        // only a failed or unparsable listing is unknown.
        let cmd = self
            .gh_inv("guard.issue_declaration_comments", AccessIntent::Read, &gh)
            .arg("api")
            .arg(format!("repos/{owner}/{repo}/issues/{issue}/comments"))
            .arg("--paginate");
        let output = self.run_counted(cmd).ok()??;
        if !output.status.success() {
            return None;
        }
        let comments = policy.trusted_listing(&output.stdout)?;
        Some(crate::capability::comment_declarations(&records::bodies(&comments)))
    }

    /// Refuse a lock-held recovery of an issue whose declared capabilities are
    /// non-empty or unreadable (#17963); scheduled dispatch redraws it through
    /// [`prepare`], which places it.
    pub(crate) fn defer_declared_capabilities(&self, issue: u32) -> Result<()> {
        let required = self.declared_capabilities(issue)?;
        if !required.is_empty() {
            anyhow::bail!(
                "{}: issue #{issue} declares [{}]; recovery is left to scheduled dispatch, \
                 which places it on a runtime that holds them",
                crate::capability::CAPABILITY_MISSING_REASON,
                required.join(", ")
            );
        }
        Ok(())
    }

    /// Registry API for dispatchers that can release their mutex around slow
    /// account/workspace preparation. IPC and scheduled dispatch use this same
    /// preparation/begin/poll/finish protocol.
    pub fn dispatch_unlocked(
        registry: &Arc<Mutex<Self>>,
        kind: &SweepKind,
        idempotency_key: Option<String>,
        model: Option<&str>,
        effort: Option<&str>,
        depends_on: Option<u32>,
        origin: DispatchOrigin,
    ) -> Result<DispatchOutcome> {
        dispatch_model_releasing_poll_lock(
            registry,
            kind,
            idempotency_key,
            DispatchModel::Request(model),
            effort,
            depends_on,
            origin,
        )
    }

    /// Compatibility entry for lock-held watchdog/reaper paths. A private
    /// recovery must be requested through unlocked dispatch; never block the
    /// daemon's status mutex with Docker or silently route it to another pool.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_issue_dispatch_with_model(
        &mut self,
        kind: &SweepKind,
        idempotency_key: Option<String>,
        model: DispatchModel<'_>,
        effort: Option<&str>,
        depends_on: Option<u32>,
        resume_bypass_pr: Option<u32>,
        origin: DispatchOrigin,
    ) -> Result<BeginIssueDispatch> {
        let existing = idempotency_key
            .as_deref()
            .is_some_and(|key| self.find_running_by_key(key).is_some());
        if !existing && !self.config.skip_label_flip {
            let private_issue = kind.issue_number().is_some_and(|n| {
                crate::tokens_pool::private_workspace::export::has_issue(
                    &self.config.workspace_root,
                    n,
                )
            });
            let codex = crate::runtime_admission::resolve_binding(
                &self.config.workspace_root,
                "sweep-lifecycle",
                None,
            )
            .is_ok_and(|(runtime, _)| runtime == "codex");
            if private_issue
                || (codex
                    && crate::tokens_pool::private_workspace::dispatch::uses_private(
                        &self.config.workspace_root,
                    )?)
            {
                anyhow::bail!("private workspace requires recovery/preparation through unlocked dispatch; no issue claim or account failover was attempted");
            }
        }
        self.begin_prepared_issue_dispatch(
            kind,
            idempotency_key,
            model,
            effort,
            depends_on,
            resume_bypass_pr,
            None,
            origin,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_private_dispatch_returns_before_admission_or_account_preparation() {
        let root = tempfile::tempdir().unwrap();
        let mut registry = SweepRegistry::new(SweepRegistryConfig::new(root.path().into()));
        std::fs::create_dir_all(root.path().join(".loom/private-jobs")).unwrap();
        std::fs::write(root.path().join(".loom/private-jobs/issue-7.json"), "{}").unwrap();
        let entry = SweepInfo {
            token_name: "private-account".into(),
            runtime: "codex".into(),
            idempotency_key: Some("same-key".into()),
            ..SweepInfo::test_fixture(
                "existing",
                SweepKind::Issue(7),
                123,
                root.path().join("existing.log"),
            )
        };
        registry.entries.insert(entry.sweep_id.clone(), entry);
        let registry = Arc::new(Mutex::new(registry));
        // No runtime manifests/account config exist: any attempt to re-admit
        // or prepare would fail instead of returning the existing sweep.
        assert!(prepare(
            &registry,
            &SweepKind::Issue(7),
            Some("same-key"),
            DispatchModel::Request(None)
        )
        .unwrap()
        .is_none());
        let mut registry = registry.lock().unwrap();
        let result = registry
            .begin_issue_dispatch_with_model(
                &SweepKind::Issue(7),
                Some("same-key".into()),
                DispatchModel::Request(None),
                None,
                None,
                None,
                DispatchOrigin::Unknown,
            )
            .unwrap();
        match result {
            BeginIssueDispatch::Done(Ok(outcome)) => {
                assert!(!outcome.was_new);
                assert_eq!(outcome.sweep_id, "existing");
            }
            _ => panic!("idempotency retry prepared or spawned a new job"),
        }
    }

    fn empty() -> Preparer<'static> {
        Preparer::new(
            std::path::Path::new("."),
            JobKind::Sweep,
            None,
            "owner".into(),
            Box::new(|_, _| None),
        )
    }

    #[test]
    fn nothing_held_falls_back_unless_the_admission_was_contained() {
        assert!(take_held(&mut empty(), false).unwrap().is_none());
        let error = take_held(&mut empty(), true)
            .err()
            .expect("contained needs a selection");
        assert!(error.to_string().contains("contained admission lost"), "{error}");
    }

    #[test]
    #[serial_test::serial]
    fn an_outsiders_issue_is_declared_by_a_trusted_comment() {
        let _repo = crate::env_test_support::EnvGuard::set("LOOM_REPO", "o/r");
        let outsider = MARKED
            .replace("OWNER", "NONE")
            .replace("\"o\"", "\"drive-by\"");
        let dir = tempfile::tempdir().unwrap();
        let (gh, _) = fake_gh(dir.path(), Some(&outsider));
        std::fs::write(
            dir.path().join("comments"),
            r#"[{"body":"<!-- loom:capability=tailnet-access -->","author_association":"OWNER","user":{"login":"o","type":"User"}},{"body":"<!-- loom:capability=forge-admin-token -->","author_association":"NONE","user":{"login":"drive-by","type":"User"}}]"#,
        )
        .unwrap();
        let mut config = SweepRegistryConfig::new(dir.path().into());
        config.gh_bin = Some(gh);
        let read = SweepRegistry::new(config).declared_capabilities(7).unwrap();
        assert_eq!(read, vec!["tailnet-access".to_string()]);
    }

    const MARKED: &str = r#"{"body":"<!-- loom:capability=host-sudo -->","author_association":"OWNER","user":{"login":"o","type":"User"}}"#;

    /// A `gh` that logs each call and answers the issue read with `reply`, or
    /// fails it when `reply` is `None`.
    fn fake_gh(dir: &Path, reply: Option<&str>) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let (gh, log) = (dir.join("gh"), dir.join("calls"));
        let answer = reply.map_or("exit 1".to_string(), |r| {
            std::fs::write(dir.join("reply"), r).unwrap();
            format!("cat '{}'", dir.join("reply").display())
        });
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in *issues/7/comments*) cat '{}' 2>/dev/null \
                 || echo '[]';; *issues/7*) {answer};; esac\n",
                log.display(),
                dir.join("comments").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        (gh, log)
    }

    #[test]
    #[serial_test::serial]
    fn only_a_trusted_body_declares_and_an_unread_one_is_an_error() {
        let _repo = crate::env_test_support::EnvGuard::set("LOOM_REPO", "o/r");
        let untrusted = MARKED
            .replace("OWNER", "NONE")
            .replace("\"o\"", "\"drive-by\"");
        let empty = MARKED.replace("<!-- loom:capability=host-sudo -->", "");
        for (reply, expected) in [
            (Some(MARKED), Some(vec!["host-sudo".to_string()])),
            (Some(untrusted.as_str()), Some(vec![])),
            (Some(empty.as_str()), Some(vec![])),
            (Some("{}"), None),
            (None, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (gh, _) = fake_gh(dir.path(), reply);
            let mut config = SweepRegistryConfig::new(dir.path().into());
            config.gh_bin = Some(gh);
            let read = SweepRegistry::new(config).declared_capabilities(7);
            assert_eq!(read.ok(), expected, "{reply:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_lock_held_recovery_of_a_marked_issue_claims_and_spawns_nothing() {
        let _repo = crate::env_test_support::EnvGuard::set("LOOM_REPO", "o/r");
        for (reply, expected) in [
            (Some(MARKED), "capability_missing"),
            (None, "declared capabilities are unknown"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            crate::sweep_registry::test_support::touch_sweep_command(dir.path());
            let (gh, log) = fake_gh(dir.path(), reply);
            let mut config = SweepRegistryConfig::new(dir.path().into());
            config.gh_bin = Some(gh);
            config.skip_label_flip = false;
            let mut registry = SweepRegistry::new(config);
            let refused = registry.begin_issue_dispatch_with_model(
                &SweepKind::Issue(7),
                None,
                DispatchModel::Retry(None),
                None,
                None,
                None,
                DispatchOrigin::ReaperRetry,
            );
            let why = refused.err().expect("deferred").to_string();
            assert!(why.contains(expected), "{why}");
            assert!(registry.entries.is_empty());
            assert!(!registry.config.locks_dir().join("issue-7").exists());
            let calls = std::fs::read_to_string(log).unwrap_or_default();
            assert!(!calls.contains("issue edit"), "{calls}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn the_preparer_places_opencode_where_the_worker_will_run_it() {
        use crate::capability::LaunchEnvironment;
        use crate::env_test_support::EnvGuard;
        use crate::runtime_preference::ContainmentPreparer as _;
        let _clear = EnvGuard::clear(&["LOOM_SPAWN_CONTAINERIZED", "LOOM_ACCOUNT_PROVIDER"]);
        let root = tempfile::tempdir().unwrap();
        let admitted = crate::runtime_admission::ResolvedRuntime {
            role: "builder".into(),
            runtime: "opencode".into(),
            source: crate::runtime_admission::RuntimeSource::Explicit,
            adapter: root.path().join("spawn-worker.sh"),
            role_manifest: std::path::PathBuf::new(),
            runtime_manifest: std::path::PathBuf::new(),
            suggested_worker_type: None,
            preference: None,
            execution: None,
        };
        let preparer =
            Preparer::new(root.path(), JobKind::Sweep, None, "test".into(), Box::new(|_, _| None));
        for (containment, expected) in [
            ("0", LaunchEnvironment::Host),
            ("1", LaunchEnvironment::Seat),
        ] {
            let _native = EnvGuard::set("LOOM_NATIVE_CONTAINERIZED", containment);
            assert_eq!(preparer.environment(&admitted), expected, "{containment}");
        }
    }
}
