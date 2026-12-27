use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// Only fixed status codes cross the Docker boundary. TOML/hook diagnostics
/// can contain operator configuration and must never be copied to host logs.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum SetupStatus {
    Ready,
    ProfileInaccessible,
    /// The image ships no control bundle, so there is no sealed provisioner to
    /// establish the profile's control files with. Distinct from `Failed`
    /// because it is the same "wrong image" condition `bundle::Status::Missing`
    /// reports, met one step earlier — before the session exists at all.
    ControlMissing,
    Failed,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SetupReport {
    pub protocol: String,
    pub status: SetupStatus,
}

fn accessible() -> std::io::Result<()> {
    std::fs::read_dir(PROFILE)?;
    std::fs::File::open(Path::new(PROFILE).join("auth.json"))?;
    // This process owns the account lease. Prove effective access without
    // changing ownership, modes, or any operator configuration.
    let _probe = tempfile::NamedTempFile::new_in(PROFILE)?;
    Ok(())
}

fn reported(work: impl FnOnce() -> Result<()>) -> SetupReport {
    let status = if accessible().is_err() {
        SetupStatus::ProfileInaccessible
    } else if work().is_ok() {
        SetupStatus::Ready
    } else {
        SetupStatus::Failed
    };
    SetupReport {
        protocol: PROTOCOL.into(),
        status,
    }
}

pub(super) fn report() -> SetupReport {
    reported(setup)
}

/// Host-driven, pre-session provisioning of the account profile's control
/// files (issue #8839). Runs in a throwaway container with the profile mounted
/// read-write and no workspace, because the session container that follows
/// binds these files READ-ONLY — which is precisely why they cannot be written
/// from inside it.
///
/// The managed registration is established for every private session, not only
/// for a clone that happens to ship Loom's installed surface: the profile is
/// Loom's own, the registration names a fixed image-owned bridge and a fixed
/// workspace path, and a session that carries the guard is strictly safer than
/// one that does not. Nothing here reads, writes or copies `auth.json`.
pub(super) fn provision_controls() -> SetupReport {
    let control = Path::new(bundle::CONTROL_ROOT);
    let (helper, bridge) =
        (control.join(bundle::PROVISIONER), control.join("hooks/guard-codex-bridge.sh"));
    if !helper.is_file() || !bridge.is_file() {
        return SetupReport {
            protocol: PROTOCOL.into(),
            status: SetupStatus::ControlMissing,
        };
    }
    reported(|| provision(&helper, &bridge))
}

fn provision(helper: &Path, bridge: &Path) -> Result<()> {
    let profile = Path::new(PROFILE);
    // Codex's hook-trust state lives in `config.toml`, and the session binds it
    // read-only, so it has to exist before the container is created. An empty
    // file is exactly what the CLI itself would leave behind and carries no
    // trust, so creating one neither fabricates nor bypasses anything; an
    // operator's existing configuration is never rewritten.
    let config = profile.join("config.toml");
    if !config.exists() {
        let file = tempfile::NamedTempFile::new_in(profile)?;
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600))?;
        file.persist_noclobber(&config)
            .map_err(|error| error.error)?;
    }
    let common = [
        "--codex-home",
        PROFILE,
        "--workspace",
        REPO,
        "--bridge",
        bridge.to_str().context("bridge path")?,
    ];
    if !bundle::managed_registration_ready(profile)
        && !Command::new("bash")
            .arg(helper)
            .arg("install")
            .args(common)
            .output()?
            .status
            .success()
    {
        bail!("private hook provisioning failed; inspect the account locally");
    }
    // Prove the result rather than trusting the provisioner's exit status: the
    // session is about to bind these files read-only, and a registration that
    // does not name the image-owned bridge would then be frozen in place.
    if !bundle::managed_registration_ready(profile) {
        bail!("provisioned registration does not name the image-owned guard bridge");
    }
    Ok(())
}

fn setup() -> Result<()> {
    let repo = Path::new(REPO);
    if repo.canonicalize()? != repo || !repo.join(".git").is_dir() {
        bail!("private setup requires the owned clone");
    }
    let control = Path::new(bundle::CONTROL_ROOT);
    // Loom's own source installs ignored helper symlinks. Consumer repositories
    // carry installed helpers in Git. Never copy host scripts into the worker.
    // `.loom/hooks` is the one entry that may point OUT of the clone: when the
    // image ships a control bundle, the worker's own view of the guards is that
    // read-only bundle rather than the writable `defaults/hooks` it could edit.
    for (installed, source) in [
        (".loom/scripts", "defaults/scripts"),
        (".loom/hooks", "defaults/hooks"),
        (".loom/roles", "defaults/roles"),
        (".claude/commands/loom", "defaults/.claude/commands/loom"),
    ] {
        let target = repo.join(installed);
        // Redirect only a link this setup would have created anyway. A clone
        // whose repository ships no `defaults/hooks` gets no new path here:
        // materializing one would leave the clone untracked-dirty, which the
        // next admission's `prepare` correctly refuses.
        let bundled = installed == ".loom/hooks" && control.join("hooks").is_dir();
        if !target.exists() && repo.join(source).is_dir() {
            std::fs::create_dir_all(target.parent().unwrap())?;
            let link = if bundled {
                control.join("hooks")
            } else {
                repo.join(source)
            };
            std::os::unix::fs::symlink(link, &target)?;
        }
        // A helper that does not exist cannot escape anything: a repository
        // carrying no installed Loom surface at all is a supported private
        // clone, it simply has no managed guard registration to establish.
        if target.exists() {
            let resolved = target.canonicalize()?;
            if !resolved.starts_with(repo) && !resolved.starts_with(control) {
                bail!("installed private helper escaped its clone");
            }
        }
    }
    control::audit()?;
    // A session whose profile controls are mount-protected was provisioned by
    // the host before this container existed, and cannot be provisioned from
    // here at all: writing the registration is `EROFS` by construction. That is
    // not a degraded path — whether the frozen registration is the RIGHT one is
    // decided by `bundle::observe`, which the host consults immediately after
    // this and refuses admission on. Attempting a doomed write here would turn
    // a correctly protected session into a setup failure.
    if bundle::ProfileImmutability::observe(Path::new(PROFILE)).proven() {
        return Ok(());
    }
    // Only a repository that ships Loom's installed surface has a managed hook
    // to establish. The provisioner that is RUN, though, is the image-owned
    // copy whenever the session image carries a control bundle: it both writes
    // and checks the readiness evidence, so executing the clone's copy would
    // let a worker certify its own readiness by replacing one tracked file.
    if !repo
        .join(".loom/scripts/provision-codex-hooks.sh")
        .is_file()
    {
        return Ok(());
    }
    let bundled = control.join(bundle::PROVISIONER);
    let helper = if bundled.is_file() {
        bundled
    } else {
        repo.join(".loom/scripts/provision-codex-hooks.sh")
    };
    // Register the image-owned bridge explicitly. Without it the managed entry
    // would name a path inside the clone, where deleting one file removes
    // enforcement for the whole session (issue #8839).
    let bridge = control.join("hooks/guard-codex-bridge.sh");
    let mut common = vec!["--codex-home", PROFILE, "--workspace", REPO];
    if bridge.is_file() {
        common.extend(["--bridge", bridge.to_str().context("bridge path")?]);
    }
    let status = Command::new("bash")
        .arg(&helper)
        .arg("verify")
        .args(&common)
        .arg("--json")
        .output()?;
    if !status.status.success() {
        let result = Command::new("bash")
            .arg(&helper)
            .arg("install")
            .args(&common)
            .output()?;
        if !result.status.success() {
            bail!("private hook provisioning failed; inspect the account locally");
        }
    }
    Ok(())
}

/// `off` when `spawn-codex.sh` launched the role on its short contract
/// (#17934). A name rather than a `-c` in the forwarded argv, because an older
/// image's argument audit would refuse the launch over the option.
pub(super) const ROLE_SKILLS_ENV: &str = "LOOM_CODEX_ROLE_SKILLS";

/// The Codex option that leaves out every `loom-*` skill `clone` installs:
/// `skills.config`, <https://developers.openai.com/codex/skills>. A copied
/// install puts them in `.agents/skills`, a linked one in the `loom` link
/// inside it.
fn role_skills_off(clone: &Path) -> Vec<String> {
    let mut names: Vec<String> = [".agents/skills", ".agents/skills/loom"]
        .into_iter()
        .filter_map(|root| std::fs::read_dir(clone.join(root)).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("loom-"))
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    names.sort();
    names.dedup();
    let rules: Vec<String> = names
        .iter()
        .map(|name| format!("{{name={name:?},enabled=false}}"))
        .collect();
    vec!["-c".into(), format!("skills.config=[{}]", rules.join(","))]
}

pub(super) fn execute(command: Vec<String>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    if std::env::var("LOOM_PRIVATE_WORKSPACE").as_deref() != Ok("1") {
        bail!("private execution context missing");
    }
    control::audit()?;
    control::audit_args(&command)?;
    let role = std::env::var("LOOM_ROLE").unwrap_or_default();
    if !role.is_empty() {
        // #15397: an admission the worker cannot prove is a seat-configuration
        // fact, not a transient failure. Announce the category and exit with
        // the refusal code so the tick's terminal record is relabelled
        // HOOKS_UNTRUSTED instead of RECOVERABLE — a RECOVERABLE mark would
        // put a bogus transient hold on the account and re-draw this same
        // unusable seat after every backoff window.
        if let Err(cause) = admit_role(&role) {
            // Only a failed containment proof is a hook-trust refusal; a
            // static rejection (missing adapter, bad manifest, unknown role)
            // keeps its ordinary error so the clone or adapter gets repaired.
            match admission_failure(cause) {
                AdmissionFailure::Refuse(refusal) => refusal.emit_and_exit(),
                AdmissionFailure::Error(cause) => return Err(cause),
            }
        }
    }
    let (bin, args) = command.split_first().context("private command missing")?;
    let mut child = Command::new(bin);
    let clone = selected_clone()?;
    // A guarded role on a profile with no recorded hook trust runs on the
    // sealed registration (#14105). Vetted against the argv as given, then
    // the waiver is added: the audit above never sees Loom's own flags.
    let waiver = if Path::new(bin)
        .file_name()
        .is_some_and(|name| name == "codex")
    {
        // Same refusal semantics as admission above (#15397).
        let mut own = match containment::waiver_args(&role, args, &clone) {
            Ok(waiver) => waiver,
            Err(cause) => HooksRefusal::new(&cause).emit_and_exit(),
        };
        if std::env::var(ROLE_SKILLS_ENV).as_deref() == Ok("off") {
            own.extend(role_skills_off(&clone));
        }
        own
    } else {
        Vec::new()
    };
    child
        .args(containment::with_waiver(args, waiver))
        .current_dir(&clone);
    // The last check before the model runs, on the boundary the host bound at
    // admission. Nothing has started yet — the session was proven idle — so a
    // boundary that is Ready here is the boundary Codex will read its hook
    // registration from, and the forced policy is applied on this exact exec.
    control_boundary(&mut child)?;
    let error = child.exec();
    Err(error.into())
}

/// Marks an admission error as a containment-proof / hook-trust failure, as
/// opposed to a static admission rejection.
#[derive(Debug)]
struct HooksUntrustedCause(String);

impl std::fmt::Display for HooksUntrustedCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HooksUntrustedCause {}

fn hooks_untrusted(message: String) -> anyhow::Error {
    anyhow::Error::new(HooksUntrustedCause(message))
}

fn is_hooks_untrusted(cause: &anyhow::Error) -> bool {
    cause.is::<HooksUntrustedCause>()
}

/// What the worker does with a failed role admission.
enum AdmissionFailure {
    /// A hook-trust / containment refusal: announce the category and exit 78.
    Refuse(HooksRefusal),
    /// A static rejection: an ordinary error, no marker, exit 1.
    Error(anyhow::Error),
}

/// Decide, at the worker entry, whether an admission error is a hook-trust
/// refusal or an ordinary static rejection.
fn admission_failure(cause: anyhow::Error) -> AdmissionFailure {
    if is_hooks_untrusted(&cause) {
        AdmissionFailure::Refuse(HooksRefusal::new(&cause))
    } else {
        AdmissionFailure::Error(cause)
    }
}

/// The in-container admission or hook-trust vetting refused this launch
/// (#15397): the cause text, the refusal-category announcement for stderr,
/// and the shared refusal exit code. The announce line reaches the tick's log
/// through the adapter's stderr pass-through, and the daemon's terminal-record
/// parser relabels the generic `RECOVERABLE` the adapter's classifier writes
/// for this exit code to [`TerminalClassification::HooksUntrusted`] — the
/// same contract `SESSION_DOWN` and `SESSION_MOUNT_STALE` already ride. The
/// cause text is a fixed, secret-free obligation string by construction.
#[derive(Debug)]
struct HooksRefusal {
    diagnostic: String,
    marker: Option<String>,
    exit_code: i32,
}

impl HooksRefusal {
    fn new(cause: &anyhow::Error) -> Self {
        Self {
            diagnostic: format!("private-workspace execute: {cause:#}"),
            marker: crate::session_exec::refusal::marker_line(
                crate::tokens_pool::health::TerminalClassification::HooksUntrusted,
            ),
            exit_code: crate::session_exec::refusal::REFUSAL_EXIT_CODE,
        }
    }

    fn emit_and_exit(self) -> ! {
        eprintln!("{}", self.diagnostic);
        if let Some(marker) = &self.marker {
            eprintln!("{marker}");
        }
        std::process::exit(self.exit_code)
    }
}

/// The worker's own, independent admission of the role it is about to exec —
/// deliberately a repeat of the host's, taken from inside the container where
/// the clone's real manifests live.
///
/// Static admission is asked first and unchanged. Only a rejection that
/// verified private-clone containment could satisfy (#8787) — Codex, with
/// repository isolation as the SOLE unmet requirement — is retried against a
/// proof built here from the host-bound control identity plus the running
/// boundary. Everything else still fails closed with its original diagnostic,
/// and a containment refusal names the precise obligation that was not met.
fn admit_role(role: &str) -> Result<()> {
    let clone = selected_clone()?;
    let repository = std::env::var("LOOM_PRIVATE_REPOSITORY").unwrap_or_default();
    let clone_text = clone.to_string_lossy();
    let rejection = match crate::runtime_admission::resolve_and_admit(&clone, role, Some("codex")) {
        // A merging role needs no containment for admission, but it acts
        // with merge/verdict authority, so the guard obligations a mutable
        // role proves (managed registration naming the sealed bridge,
        // Codex trust recorded for it) must hold here too (#9390
        // follow-up). The same in-container proof, minus the admission it
        // would otherwise grant.
        Ok(_) if crate::runtime_preference::codex_guard::guarded(role) => {
            let bound = std::env::var("LOOM_PRIVATE_CONTROL").unwrap_or_default();
            let revision = std::env::var("LOOM_PRIVATE_BASE_REVISION").unwrap_or_default();
            let account = std::env::var("LOOM_ACCOUNT_NAME").unwrap_or_default();
            containment::in_container(&account, &bound, &revision, &repository, &clone_text)
                .map_err(|error| {
                    hooks_untrusted(format!(
                        "role {role} requires Loom's guard hook, but it is not \
                         proven for this private session: {error}"
                    ))
                })?;
            return Ok(());
        }
        Ok(_) => return Ok(()),
        Err(rejection) if rejection.containment_eligible() => rejection,
        Err(rejection) => bail!("{}", rejection.diagnostic()),
    };
    // The transport wrote both of these onto this container process with
    // `docker exec --env`, from the host-owned lease, after re-validating the
    // container by ID. A worker cannot write its own process environment
    // before it is created, and neither value is read from the writable clone.
    let bound = std::env::var("LOOM_PRIVATE_CONTROL").unwrap_or_default();
    let revision = std::env::var("LOOM_PRIVATE_BASE_REVISION").unwrap_or_default();
    let account = std::env::var("LOOM_ACCOUNT_NAME").unwrap_or_default();
    let proof = containment::in_container(&account, &bound, &revision, &repository, &clone_text)
        .map_err(|error| {
            hooks_untrusted(
                rejection
                    .clone()
                    .with_containment_failure(&error.to_string())
                    .diagnostic(),
            )
        })?;
    let admitted = containment::admit_with(&clone, role, Some("codex"), &proof)
        .map_err(|e| anyhow::anyhow!(e.diagnostic()))?;
    if let Some(execution) = &admitted.execution {
        eprintln!("{}{}", crate::runtime_admission::CONTAINMENT_LOG_MARKER, execution.summary());
    }
    Ok(())
}

/// Recheck the bound control identity in-container and force the pinned policy.
/// The bound identity arrives in this process's environment from the host's
/// `docker exec`, which the worker cannot write.
fn control_boundary(child: &mut Command) -> Result<()> {
    let bound = std::env::var("LOOM_PRIVATE_CONTROL").unwrap_or_default();
    let root = Path::new(bundle::CONTROL_ROOT);
    if bound.is_empty() && bundle::manifest(root)?.is_none() {
        // A session image without the control boundary keeps the pre-#8839
        // behavior of host and shared-mount sessions: unchanged, and still
        // gated by the unchanged `partial` hook/worktree-isolation capability.
        return Ok(());
    }
    bundle::rebind(&bundle::observe(root, Path::new(PROFILE)), Path::new(PROFILE), &bound)?;
    bundle::apply_policy(child);
    Ok(())
}

/// The clone the host selected for this execution, from the process
/// environment the host's `docker exec` wrote (a worker cannot write it before
/// it exists). Unset is the legacy primary; anything that is not the primary or
/// one directory of [`WORK_ROOT`] is refused.
pub(super) fn selected_clone() -> Result<PathBuf> {
    match std::env::var("LOOM_PRIVATE_CLONE") {
        Err(_) => Ok(PathBuf::from(REPO)),
        Ok(clone) if containment::valid_clone(&clone) => Ok(PathBuf::from(clone)),
        Ok(_) => bail!("{}", containment::WRONG_CLONE),
    }
}

pub(super) fn check_host_job() -> Result<()> {
    // Presence in the private mount is stronger than a caller-controlled env
    // flag. A worker cannot unset a variable to turn SSH execution back on.
    if Path::new("/workspace/identity.json").exists()
        || std::env::var_os("LOOM_PRIVATE_WORKSPACE").is_some()
    {
        bail!("run-job host/SSH/Docker executors are unsupported in private-clone v1; run supported build commands directly in the owned clone");
    }
    Ok(())
}

#[cfg(test)]
mod role_skills_tests {
    use super::*;

    /// #17934: only installed `loom-*` skills are named, and a clone with none
    /// adds no option.
    #[test]
    fn role_skills_off_names_the_clones_loom_skills_only() {
        let clone = tempfile::tempdir().unwrap();
        assert!(role_skills_off(clone.path()).is_empty());
        for name in ["repo", "loom-judge", "loom-builder"] {
            let dir = clone.path().join(".agents/skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "x").unwrap();
        }
        std::fs::create_dir_all(clone.path().join(".agents/skills/loom-empty")).unwrap();
        let args = role_skills_off(clone.path());
        assert_eq!(
            args,
            [
                "-c",
                r#"skills.config=[{name="loom-builder",enabled=false},{name="loom-judge",enabled=false}]"#
            ]
        );
        assert!(toml::from_str::<toml::Value>(&args[1]).is_ok());
    }

    /// The linked installer's one `.agents/skills/loom` symlink is looked
    /// into, and a sibling skill of the repository's own is left alone.
    #[test]
    fn role_skills_off_follows_the_linked_installs_parent() {
        let clone = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        for dir in [
            tree.path().join("loom-judge"),
            clone.path().join(".agents/skills/repo"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "x").unwrap();
        }
        std::os::unix::fs::symlink(tree.path(), clone.path().join(".agents/skills/loom")).unwrap();
        assert_eq!(
            role_skills_off(clone.path()),
            ["-c", r#"skills.config=[{name="loom-judge",enabled=false}]"#]
        );
    }
}

#[cfg(test)]
mod hooks_untrusted_tests {
    use super::*;

    const MARKER: &str = "# LOOM_SESSION_REFUSAL v=1 category=HOOKS_UNTRUSTED";

    /// The worker-entry decision: status and marker for a failed admission.
    fn entry(cause: anyhow::Error) -> Result<(i32, String), anyhow::Error> {
        match admission_failure(cause) {
            AdmissionFailure::Refuse(r) => Ok((r.exit_code, r.marker.unwrap_or_default())),
            AdmissionFailure::Error(e) => Err(e),
        }
    }

    #[test]
    fn a_containment_failure_exits_78_with_the_marker() {
        let (code, marker) = entry(hooks_untrusted("proof missing".into())).expect("refusal");
        assert_eq!(code, 78);
        assert_eq!(marker, MARKER);
    }

    #[test]
    fn a_static_admission_rejection_stays_an_ordinary_error_without_the_marker() {
        let cause = entry(anyhow::anyhow!("adapter spawn-codex.sh is missing"))
            .expect_err("static rejection is not a refusal");
        assert!(format!("{cause:#}").contains("is missing"));
    }

    #[test]
    fn an_unknown_role_through_admission_is_an_ordinary_error() {
        let cause = admit_role("no-such-role-15397").expect_err("unknown role is refused");
        assert!(entry(cause).is_err(), "unknown role must not be marked");
    }
}
