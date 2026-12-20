use super::git_relay::RelayRead;
use super::*;
use serde_json::json;
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[derive(clap::Subcommand)]
pub enum WorkerCommand {
    Protocol,
    /// Materialize private helper and hook paths.
    Setup,
    /// Materialize the account profile's control files before the session
    /// container binds them read-only. Host-driven, in a throwaway container.
    ProvisionControls,
    /// Report the versioned control boundary (guard code, forced policy, hook
    /// registration, readiness receipt) for host verification and binding.
    Control,
    /// Seal a staged control bundle at image build time (never at runtime).
    SealControl {
        #[arg(long, default_value = bundle::CONTROL_ROOT)]
        root: PathBuf,
    },
    /// Read only, bounded checkpoint and Git metadata.
    Snapshot {
        #[arg(long)]
        issue: Option<u64>,
    },
    /// Report this binary's launch-path capabilities as read-only JSON
    /// (#15397): today, whether it can run the sealed-registration trust
    /// path. A host asks the RUNNING container this before admitting
    /// `Trust::Sealed` for it, because a private session's image does not
    /// roll with the host daemon (#14112); an older image's binary refuses
    /// the unknown subcommand, which the host reads as unsupported.
    /// `bundle::Report` and `CONTROL_VERSION` stay unchanged, so older hosts
    /// and healthy `recorded`-trust v2 containers are unaffected.
    Capabilities,
    /// Refuse unsupported host execution from private workers.
    CheckHostJob,
    /// Validate direct adapter entry before any host Codex probe or launch.
    CheckAdapter {
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    Execute {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    Prepare(PrepareArgs),
    /// List, publish or discard the unpublished branches of this clone
    /// (`accounts session recover`, issue #14030). Without `--publish` or
    /// `--discard` nothing is mutated.
    Recover(RecoverArgs),
    /// Move an additional clone to its canonical (transferred) repository
    /// location, preserving every branch and file (`accounts session
    /// rebind`, issue #14357).
    Rebind(RebindArgs),
    /// The periodic seat reclaim (#14678): remove ended step scratch and
    /// clean, published, merged-past-grace linked worktrees inside this
    /// volume. Host-driven, under the seat lease, while the seat is idle.
    SeatReclaim(super::seat_reclaim::SeatReclaimArgs),
    /// Publish a direct launch's completed admission report from stdin.
    #[command(hide = true)]
    PublishSeatAdmission {
        #[arg(long)]
        journal_dir: PathBuf,
    },
    /// Read the boot clock for a bounded seat maintenance launch.
    SeatReclaimClock {
        /// Include the Linux boot identity so the expiry stays bound to this boot.
        #[arg(long)]
        with_boot_id: bool,
    },
    /// Git credential-helper protocol; output goes only to Git's private pipe.
    Credential {
        operation: String,
    },
}

/// The capability report `private-workspace capabilities` prints (#15397).
/// Field-shaped for forward compatibility: a host reads the fields it knows
/// and treats anything it cannot parse — or a binary that refuses the
/// subcommand outright — as absent, which fails closed to "unsupported".
#[derive(Serialize)]
struct Capabilities {
    /// This binary runs the sealed-registration launch path (#14181): it
    /// vets the profile's controls and the clone's project layers
    /// in-container and passes Codex the trust waiver, so a host may admit
    /// `Trust::Sealed` for a guarded role on this image.
    sealed_trust: bool,
}

/// This binary's own capabilities. Nothing here probes the environment:
/// the answer is a property of the code the container is already running.
fn capabilities() -> Capabilities {
    Capabilities { sealed_trust: true }
}

#[derive(clap::Args)]
pub struct PrepareArgs {
    #[arg(long)]
    pub account: String,
    #[arg(long)]
    pub repository: String,
    #[arg(long)]
    pub base: String,
    #[arg(long)]
    pub container_id: String,
    #[arg(long)]
    pub branch: Option<String>,
    /// Collision-safe directory name of an additional repository (#10795),
    /// cloned at `<volume>/work/<slug>`. Absent: the legacy `<volume>/repo`.
    #[arg(long)]
    pub slug: Option<String>,
    /// The read-only origin object mirror this clone borrows published
    /// objects through (#14680): `MIRRORS/<slug>/objects`, bound by the host
    /// and recorded in the container's mount inventory. Absent: the clone
    /// keeps fully private Git objects.
    #[arg(long)]
    pub mirror_objects: Option<String>,
}

#[derive(clap::Args)]
pub struct RecoverArgs {
    #[arg(long)]
    pub account: String,
    #[arg(long)]
    pub repository: String,
    /// The base the checkout is moved to when a discarded branch held it.
    #[arg(long)]
    pub base: String,
    /// Publish every in-scope unpublished branch to origin.
    #[arg(long, conflicts_with = "discard")]
    pub publish: bool,
    /// Delete the named branches with their unpublished commits. Requires an
    /// explicit branch scope; never touches a branch it was not named for.
    #[arg(long, conflicts_with = "publish")]
    pub discard: bool,
    /// Scope the action to one issue's own branch (`feature/issue-N`).
    #[arg(long)]
    pub issue: Option<u64>,
    /// Scope the action to a named branch (repeatable).
    #[arg(long, value_name = "BRANCH")]
    pub branch: Vec<String>,
    /// With `--discard`: remove this linked worktree (repeatable) and whatever
    /// uncommitted or untracked files it holds, when nothing at its HEAD is
    /// unpublished (#14458). Never deletes a branch; never touches a worktree
    /// it was not named for.
    #[arg(long, value_name = "PATH", requires = "discard", conflicts_with_all = ["branch", "issue"])]
    pub worktree: Vec<PathBuf>,
    /// Validate which paths this clone owns before a cross-clone discard.
    #[arg(long, requires = "worktree", hide = true)]
    pub validate_worktrees: bool,
    /// Collision-safe directory name of an additional repository (#10795).
    /// Absent: the legacy `<volume>/repo`.
    #[arg(long)]
    pub slug: Option<String>,
}

#[derive(clap::Args)]
pub struct RebindArgs {
    #[arg(long)]
    pub account: String,
    /// The registered (pre-transfer) repository URL.
    #[arg(long)]
    pub from: String,
    #[arg(long)]
    pub from_slug: String,
    /// The canonical repository URL after the transfer.
    #[arg(long)]
    pub to: String,
    #[arg(long)]
    pub to_slug: String,
    #[arg(long)]
    pub base: String,
    /// Verify and report; change nothing.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Serialize, Deserialize)]
struct Identity {
    protocol: String,
    account: String,
    repository: String,
    container_id: String,
    revision: String,
}

impl WorkerCommand {
    pub fn run(self) -> Result<()> {
        match self {
            Self::Protocol => println!("{PROTOCOL}"),
            Self::Setup => println!("{}", serde_json::to_string(&worker_setup::report())?),
            Self::ProvisionControls => {
                println!("{}", serde_json::to_string(&worker_setup::provision_controls())?)
            }
            Self::Control => println!(
                "{}",
                serde_json::to_string(&bundle::observe(
                    Path::new(bundle::CONTROL_ROOT),
                    Path::new(PROFILE)
                ))?
            ),
            Self::SealControl { root } => {
                println!("{}", serde_json::to_string(&bundle::seal(&root)?)?)
            }
            Self::Snapshot { issue } => {
                println!("{}", serde_json::to_string(&export::snapshot(issue)?)?)
            }
            Self::Capabilities => {
                println!("{}", serde_json::to_string(&capabilities())?)
            }
            Self::CheckHostJob => worker_setup::check_host_job()?,
            Self::CheckAdapter { profile } => {
                adapter::check_environment()?;
                adapter::check(profile.as_deref())?;
            }
            Self::Execute { command } => worker_setup::execute(command)?,
            Self::Prepare(args) => {
                repository_url(&args.repository)?;
                println!("{}", prepare_response(prepare(Path::new(ROOT), &args)));
            }
            Self::Recover(args) => {
                repository_url(&args.repository)?;
                valid_base(&args.base)?;
                match recover(Path::new(ROOT), &args) {
                    Ok(outcome) => {
                        println!("{}", json!({"protocol": PROTOCOL, "outcome": outcome}))
                    }
                    Err(error) => {
                        println!("{}", json!({"protocol": PROTOCOL, "error": error.to_string()}))
                    }
                }
            }
            Self::Rebind(args) => {
                repository_url(&args.from)?;
                repository_url(&args.to)?;
                valid_base(&args.base)?;
                match rebind(Path::new(ROOT), &args) {
                    Ok(outcome) => {
                        println!("{}", json!({"protocol": PROTOCOL, "outcome": outcome}))
                    }
                    Err(error) => {
                        println!("{}", json!({"protocol": PROTOCOL, "error": error.to_string()}))
                    }
                }
            }
            Self::PublishSeatAdmission { journal_dir } => {
                seat_reclaim::publish_admission_from_stdin(&journal_dir)?;
            }
            Self::SeatReclaimClock { with_boot_id: true } => {
                let clock = seat_reclaim::MaintenanceClock {
                    boot_id: maintenance_boot_id()?.to_string(),
                    boot_ms: maintenance_boot_ms()?,
                };
                println!("{}", serde_json::to_string(&clock)?);
            }
            Self::SeatReclaimClock {
                with_boot_id: false,
            } => {
                println!("{}", maintenance_boot_ms()?)
            }
            Self::SeatReclaim(args) => {
                if let Some(deadline) = args.deadline_boot_ms {
                    return bounded_seat_reclaim(&args, deadline);
                }
                let lookup = seat_reclaim::github_pr_at_head;
                match seat_reclaim::seat_reclaim(
                    Path::new(ROOT),
                    &args,
                    &lookup,
                    chrono::Utc::now(),
                ) {
                    Ok(outcome) => {
                        println!("{}", json!({"protocol": PROTOCOL, "outcome": outcome}))
                    }
                    Err(error) => {
                        println!("{}", json!({"protocol": PROTOCOL, "error": error.to_string()}))
                    }
                }
            }
            Self::Credential { operation } => credential(&operation)?,
        }
        Ok(())
    }
}

fn maintenance_boot_ms() -> Result<u64> {
    let uptime = std::fs::read_to_string("/proc/uptime")?;
    seat_reclaim::boot_millis(&uptime).context("invalid container boot clock")
}

fn maintenance_boot_id() -> Result<uuid::Uuid> {
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    uuid::Uuid::parse_str(boot_id.trim()).context("invalid container boot identity")
}

/// Run the same reclaim verb in a subprocess owned by an in-container
/// subreaper. A lost Docker client cannot cancel the watchdog, and an exec
/// that arrives after the absolute deadline cannot start reclaim at all.
#[cfg(target_os = "linux")]
fn bounded_seat_reclaim(args: &seat_reclaim::SeatReclaimArgs, deadline_ms: u64) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    use std::time::{Duration, Instant};

    let started = Instant::now();
    let same_boot = match args.deadline_boot_id {
        Some(expected) => expected == maintenance_boot_id()?,
        None => true, // Compatibility with a host that sends only the expiry.
    };
    let left = if same_boot {
        // `/proc/uptime` rounds down to centiseconds. End early by one tick
        // so the rounded clock cannot extend a launch authorization.
        let now = maintenance_boot_ms()?;
        Duration::from_millis(deadline_ms.saturating_sub(now.saturating_add(10)))
            .min(super::docker::EXEC_TIMEOUT)
    } else {
        Duration::ZERO
    };
    if left.is_zero() {
        println!("{}", json!({"protocol": PROTOCOL, "abandoned": true}));
        return Ok(());
    }
    let deadline = started + left;
    // Buffer the child's JSON report until the entire process tree is gone.
    // On expiry there may be a partial report, which must never be published.
    let mut output = tempfile::tempfile()?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "private-workspace",
            "seat-reclaim",
            "--account",
            &args.account,
        ])
        .args(["--max-age-secs", &args.max_age_secs.to_string()])
        .args(["--clone-max-age-secs", &args.clone_max_age_secs.to_string()])
        .args([
            "--clone-remove-after-secs",
            &args.clone_remove_after_secs.to_string(),
        ])
        .args(["--grace-secs", &args.grace_secs.to_string()])
        .arg("--admission-target")
        .arg(
            args.admission_target
                .as_ref()
                .context("bounded reclaim requires an admission target")?,
        )
        .stdin(Stdio::null())
        .stdout(output.try_clone()?);
    match crate::session_exec::run_until(command, deadline)? {
        None => println!("{}", json!({"protocol": PROTOCOL, "abandoned": true})),
        Some(0) => {
            output.seek(SeekFrom::Start(0))?;
            std::io::copy(&mut output, &mut std::io::stdout())?;
        }
        Some(_) => bail!("bounded seat reclaim worker failed"),
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn bounded_seat_reclaim(_: &seat_reclaim::SeatReclaimArgs, _: u64) -> Result<()> {
    bail!("bounded seat reclaim requires Linux")
}

/// The credential helper can fail before Git receives a response from the forge.
const HELPER_CAUSES: [&str; 2] = [
    "forge authentication helper failed",
    "forge authentication unavailable",
];

/// Return only static labels. Git and the remote may include credentials or
/// authenticated URLs anywhere in their diagnostics.
fn git_failure_cause(operation: &str, stderr: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(stderr);
    let helper = HELPER_CAUSES.into_iter().find(|cause| text.contains(cause));
    if helper.is_some() || operation != "push" {
        return helper;
    }
    let mut fallback = "unrecognized push failure";
    for line in text.lines().map(str::trim) {
        if line.starts_with("! [rejected]") {
            if line.ends_with("(non-fast-forward)") || line.ends_with("(fetch first)") {
                return Some("non-fast-forward");
            }
            fallback = "push rejected";
        } else if line.starts_with("! [remote rejected]") {
            fallback = "remote rejected push";
        } else if line.starts_with("remote: error: GH006:") {
            return Some("protected branch");
        } else if line.starts_with("remote: error: GH013:") {
            return Some("repository ruleset declined");
        } else if line.starts_with("fatal: Authentication failed for ") {
            return Some("authentication failed");
        } else if line.starts_with("fatal: unable to access ")
            && line.ends_with("The requested URL returned error: 403")
        {
            return Some("access forbidden (HTTP 403)");
        } else if line == "remote: Repository not found."
            || (line.starts_with("fatal: repository ") && line.ends_with(" not found"))
        {
            return Some("repository not found");
        }
    }
    Some(fallback)
}

pub(super) fn git(root: &Path, args: &[&str]) -> Result<String> {
    git_envs(root, args, &[], &[])
}

/// [`git`] with variables added on and removed from the child (#14935): a
/// relay-routed read adds its `GIT_CONFIG_*` route and strips the exec's
/// installation token, so the credential class of the Git process is the
/// route's alone.
fn git_envs(
    root: &Path,
    args: &[&str],
    add: &[(String, String)],
    strip: &[&str],
) -> Result<String> {
    String::from_utf8(git_output(root, args, add, strip)?)
        .context("workspace Git returned invalid text")
}

fn workspace_git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!loom-daemon private-workspace credential",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    command
}

fn git_output(
    root: &Path,
    args: &[impl AsRef<OsStr>],
    add: &[(String, String)],
    strip: &[&str],
) -> Result<Vec<u8>> {
    let mut command = workspace_git(root);
    command.args(args);
    for (name, value) in add {
        command.env(name, value);
    }
    for name in strip {
        command.env_remove(name);
    }
    let operation = args
        .first()
        .and_then(|arg| arg.as_ref().to_str())
        .unwrap_or("operation");
    if operation == "push" {
        command.env("LC_ALL", "C");
    }
    let result = command.output().context("start workspace Git operation")?;
    if !result.status.success() {
        // Neither URLs nor Git's stderr are emitted: a configured helper may
        // include a secret in its own diagnostic. Preserve the clone in place.
        let cause = git_failure_cause(operation, &result.stderr)
            .map(|cause| format!(", cause: {cause}"))
            .unwrap_or_default();
        bail!(
            "workspace Git {operation} failed ({}{cause}); work is retained for recovery",
            result.status
        );
    }
    Ok(result.stdout)
}

/// Use the exact registered path, including bytes that cannot be represented
/// as UTF-8. Display spellings are only suitable for diagnostics.
pub(super) fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.extend([OsStr::new("--"), path.as_os_str()]);
    git_output(repo, &args, &[], &[])?;
    Ok(())
}

/// The Git child shape a relay-routed preparation read uses (#14935): the
/// same argv and helper contract as [`git`], over the route's environment
/// (see `git_relay::git_read`). The canonical-origin check and every other
/// invocation stay unwritten by the route, so they keep seeing the clone as
/// it is recorded.
pub(super) fn git_routed(
    root: &Path,
    args: &[&str],
    env: &[(String, String)],
    strip: &[&str],
) -> Result<String> {
    git_envs(root, args, env, strip)
}

/// What one `prepare` resolved, plus the finished-PR linked worktrees its
/// automatic reap removed (display paths, same form as
/// `RecoverOutcome::removed_worktrees`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PrepareOutcome {
    pub(super) revision: String,
    pub(super) reaped: Vec<String>,
}

#[derive(Debug)]
pub(super) struct PrepareFailure {
    error: anyhow::Error,
    reaped: Vec<String>,
}

impl std::fmt::Display for PrepareFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, f)
    }
}

impl std::error::Error for PrepareFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

pub(super) fn prepare_response(
    outcome: Result<PrepareOutcome, PrepareFailure>,
) -> serde_json::Value {
    match outcome {
        Ok(outcome) => json!({
            "protocol": PROTOCOL,
            "revision": outcome.revision,
            "reaped_worktrees": outcome.reaped,
        }),
        Err(failure) => json!({
            "protocol": PROTOCOL,
            "error": failure.to_string(),
            "reaped_worktrees": failure.reaped,
        }),
    }
}

pub(super) fn prepare(root: &Path, args: &PrepareArgs) -> Result<PrepareOutcome, PrepareFailure> {
    prepare_with_pr_lookup(root, args, &finished_pr, &crate::forge_etag_store::host_tmp_base())
}

/// The real lookup uses the credentials that the host already scopes to this
/// clone's exec. Local tests supply a lookup and never contact a forge.
pub(super) fn prepare_with_pr_lookup(
    root: &Path,
    args: &PrepareArgs,
    has_finished_pr: &dyn Fn(&Path, &str, &str, &str) -> bool,
    temp_base: &Path,
) -> Result<PrepareOutcome, PrepareFailure> {
    // #14935: the exec's relay route, adopted only when the daemon proved
    // one. A violated contract is a refusal, never a silent direct fetch.
    let relay = match RelayRead::from_env_for(&args.repository, &|name| std::env::var_os(name)) {
        Ok(relay) => relay,
        Err(error) => {
            return Err(PrepareFailure {
                error: anyhow::Error::msg(error),
                reaped: Vec::new(),
            });
        }
    };
    prepare_with_relay(root, args, has_finished_pr, temp_base, relay.as_ref())
}

/// [`prepare_with_pr_lookup`] with the relay route injected (tests); the
/// production path adopts it from the exec's environment.
pub(super) fn prepare_with_relay(
    root: &Path,
    args: &PrepareArgs,
    has_finished_pr: &dyn Fn(&Path, &str, &str, &str) -> bool,
    temp_base: &Path,
    relay: Option<&RelayRead>,
) -> Result<PrepareOutcome, PrepareFailure> {
    let mut reaped = Vec::new();
    match prepare_revision(root, args, has_finished_pr, temp_base, &mut reaped, relay) {
        Ok(revision) => Ok(PrepareOutcome { revision, reaped }),
        Err(error) => Err(PrepareFailure { error, reaped }),
    }
}

/// The directory [`require_writable_temp`] probes in: private (0700), unique
/// per call (#16056 — a path keyed on the pid alone is one path for every
/// concurrent caller in a process, and two of them remove or recreate each
/// other's probe), and removed when the handle is dropped.
fn temp_probe(temp_base: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("loom-temp-probe-")
        // `tempfile` 3.27 creates with the process default unless told
        // otherwise, which a umask of 022 makes world-readable.
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(temp_base)
}

/// Probe that [`temp_base`] can hold a private directory and a file in it
/// (#14929). A full or read-only seat temp dir previously surfaced as a
/// misleading `workspace Git fetch failed (…128)` or dirty-clone refusal;
/// refusing here names the actual cause before any clone work is touched,
/// and no Loom state directory is ever created in the job's working
/// directory as a fallback (the resolved base stays absolute — see
/// [`crate::forge_etag_store::host_tmp_base`]).
fn require_writable_temp(temp_base: &Path) -> Result<()> {
    let probed =
        temp_probe(temp_base).and_then(|probe| std::fs::write(probe.path().join("writable"), b""));
    match probed {
        Ok(()) => Ok(()),
        Err(error) => bail!(
            "{SEAT_TEMP_UNWRITABLE_REASON}: resolved temp directory {} is not writable ({error}); \
             reclaim the seat's temp space (caches belong on its cache volume) before retrying",
            temp_base.display()
        ),
    }
}

fn prepare_revision(
    root: &Path,
    args: &PrepareArgs,
    has_finished_pr: &dyn Fn(&Path, &str, &str, &str) -> bool,
    temp_base: &Path,
    reaped: &mut Vec<String>,
    relay: Option<&RelayRead>,
) -> Result<String> {
    valid_base(&args.base)?;
    require_writable_temp(temp_base)?;
    if args.account.is_empty() || args.container_id.is_empty() {
        bail!("workspace account and container identity are required");
    }
    // Before any mutation: a mirror path may only ever be this repository's
    // own canonical mirror location, never another repository's or an
    // arbitrary objects directory (#14680).
    if let Some(objects) = &args.mirror_objects {
        if mirror_alternate(&args.repository).as_deref() != Some(objects.as_str()) {
            bail!(
                "object mirror {objects} is not this repository's own read-only origin mirror; \
                 refusing to borrow another repository's objects"
            );
        }
    }
    let root = root.canonicalize()?;
    let (repo, record, staging) = match &args.slug {
        None => (root.join("repo"), root.join("identity.json"), None),
        Some(slug) => additional_paths(&root, slug, &args.account)?,
    };
    let mut identity = if record.exists() {
        let existing: Identity = serde_json::from_slice(&std::fs::read(&record)?)?;
        if existing.protocol != PROTOCOL
            || existing.account != args.account
            || existing.repository != args.repository
        {
            bail!("private clone identity mismatch; do not reset or remove unknown work");
        }
        existing
    } else {
        // Empty means truly empty; an interrupted/foreign clone is not ours to
        // clean. Docker's named volume does not require filesystem lost+found.
        if staging.is_none() && std::fs::read_dir(&root)?.next().is_some() {
            bail!("unrecognized nonempty workspace volume; retain it for recovery");
        }
        if staging.is_some() && repo.symlink_metadata().is_ok() {
            bail!(
                "unrecognized directory where an additional clone belongs; retain it for recovery"
            );
        }
        let identity = Identity {
            protocol: PROTOCOL.into(),
            account: args.account.clone(),
            repository: args.repository.clone(),
            container_id: args.container_id.clone(),
            revision: String::new(),
        };
        save(&record, &identity)?;
        identity
    };
    // Whether THIS call performed the clone: a clone we just made carries no
    // work yet, so its alternates file is ours to normalize rather than a
    // foreign one to refuse (#14680).
    let fresh_clone = match &staging {
        Some(_) => repo.symlink_metadata().is_err(),
        None => !repo.exists(),
    };
    if let Some(staging) = &staging {
        if repo.symlink_metadata().is_err() {
            // A staging directory is only ever a clone that never completed:
            // nothing runs in it and it is not the ready path, so it carries
            // no work and is safe to discard (a ready clone is never staged).
            discard_staging(staging)?;
            let relative = staging.strip_prefix(&root)?.to_string_lossy().into_owned();
            git_relay::git_read(
                &root,
                &clone_args(&args.repository, &relative, args.mirror_objects.as_deref())?,
                relay,
                &args.repository,
            )?;
            // The ready path appears only once the clone is complete.
            std::fs::rename(staging, &repo)?;
        }
    } else if !repo.exists() {
        git_relay::git_read(
            &root,
            &clone_args(&args.repository, "repo", args.mirror_objects.as_deref())?,
            relay,
            &args.repository,
        )?;
    }
    let borrow = args.mirror_objects.clone();
    if !repo.join(".git").is_dir()
        || repo.canonicalize()? != repo
        || repo.join(".git").canonicalize()? != repo.join(".git")
    {
        bail!("workspace must own a real clone and private Git objects, without symlinks");
    }
    verify_alternates(&repo, args.mirror_objects.as_deref())?;
    if Path::new(git(&repo, &["rev-parse", "--show-toplevel"])?.trim()).canonicalize()? != repo {
        bail!("workspace clone is not its own independent Git root");
    }
    if git(&repo, &["remote", "get-url", "origin"])?.trim() != args.repository {
        bail!("private clone origin changed; preserve work and restore its verified identity");
    }
    recover_worktree_removals(&root, &repo)?;
    private_metadata(&repo.join(".git"))?;
    // A fresh clone borrows from its mirror: normalize the alternate git
    // wrote (or establish it), then shed the local copies. An existing clone
    // migrates in place through the same idempotent step, keeping every ref,
    // the index, linked worktrees and unpublished commits (#14680).
    if let Some(objects) = borrow {
        borrow_published(&repo, &objects, fresh_clone)?;
    }
    git_relay::git_read(&repo, &["fetch", "--prune", "origin"], relay, &args.repository)?;
    restore_evicted_tree(&repo)?;
    reap_finished_worktrees(&root, &repo, &args.repository, has_finished_pr, reaped)?;
    clean_worktrees(&root, &repo, &args.account)?;
    // Unpublished commits are only stranded when no branch names them:
    // preparation never moves a branch (a resumed one keeps its local tip)
    // and never touches another one, so work carried by a branch ref
    // survives every later step — on this clone and on every other clone of
    // the account, whose preparations are independent (#14030). A detached
    // HEAD here or in a linked worktree can be lost by re-preparing and
    // still refuses; the refusal names the branches the `accounts session
    // recover` verb clears.
    let stranded = stranded_heads(&repo)?;
    if !stranded.is_empty() {
        let mut detail = String::new();
        for head in &stranded {
            let short = head.revision.get(..8).unwrap_or(&head.revision);
            detail.push_str(&format!("\n  {} at {} ({} unpushed)", head.path, short, head.ahead));
        }
        let mut message = format!(
            "private work is stranded on a detached HEAD and would be lost by re-preparation{detail}; \
             name it with a branch (git switch -c NAME) before reuse (nothing was reset)"
        );
        let unpublished = unpublished_branches(&repo)?;
        if !unpublished.is_empty() {
            let names = unpublished
                .iter()
                .map(|b| format!("{} ({} ahead)", b.branch, b.ahead))
                .collect::<Vec<_>>()
                .join(", ");
            message.push_str(&format!(
                "; unpublished branches {names} can be cleared with \
                 `loom-daemon accounts session recover {} --publish` \
                 (or `--discard --branch BRANCH`)",
                args.account
            ));
        }
        bail!("{message}");
    }
    let remote = format!("refs/remotes/origin/{}", args.base);
    let revision = git(&repo, &["rev-parse", "--verify", &format!("{remote}^{{commit}}")])
        .or_else(|_| {
            if args.base.len() == 40 && args.base.chars().all(|c| c.is_ascii_hexdigit()) {
                git(
                    &repo,
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("{}^{{commit}}", args.base),
                    ],
                )
            } else {
                bail!("base branch is not present on origin");
            }
        })?
        .trim()
        .to_owned();
    if let Some(branch) = &args.branch {
        git(&repo, &["check-ref-format", "--branch", branch])?;
        // Never reset an existing branch. Resumption keeps its published tip.
        if git(&repo, &["show-ref", "--verify", &format!("refs/heads/{branch}")]).is_ok() {
            // A contained step creates its own worktree under the clone
            // (#14122): clean and inside the volume, so `clean_worktrees`
            // passes it, `stranded_heads` skips its named branch, and Git
            // would refuse the switch below with its stderr suppressed.
            // Name the holder and the cure that actually clears each shape
            // of the hold instead.
            if let Some(holder) = holding_worktree(&repo, branch)? {
                bail!("{}", held_branch_refusal(&repo, &holder, branch, &args.account)?);
            }
            git(&repo, &["switch", branch])?;
        } else {
            let remote_branch = format!("refs/remotes/origin/{branch}");
            let start = if git(&repo, &["show-ref", "--verify", &remote_branch]).is_ok() {
                &remote_branch
            } else {
                &revision
            };
            git(&repo, &["switch", "--create", branch, start])?;
        }
    } else {
        git(&repo, &["switch", "--detach", &revision])?;
    }
    git(
        &repo,
        &[
            "config",
            "credential.helper",
            "!loom-daemon private-workspace credential",
        ],
    )?;
    std::fs::create_dir_all(root.join("cache"))?;
    identity.container_id = args.container_id.clone();
    identity.revision.clone_from(&revision);
    save(&record, &identity)?;
    Ok(revision)
}

/// The `git clone` argument list, borrowing from the origin object mirror
/// when one is bound (#14680): `--reference-if-able` names the mirror's own
/// directory so a fresh clone announces the mirror's objects as haves and
/// starts life with the alternate already in place. A reference git cannot
/// use is skipped with a warning, and [`borrow_published`] below establishes
/// or refuses the alternate regardless of what git wrote.
fn clone_args<'a>(
    repository: &'a str,
    dest: &'a str,
    mirror: Option<&'a str>,
) -> Result<Vec<&'a str>> {
    let mut args = vec!["clone", "--no-local", "--no-hardlinks"];
    if let Some(objects) = mirror {
        let reference = Path::new(objects)
            .parent()
            .context("object mirror path has no repository directory")?;
        args.push("--reference-if-able");
        args.push(
            reference
                .to_str()
                .context("object mirror path is not valid UTF-8")?,
        );
    }
    args.extend(["--", repository, dest]);
    Ok(args)
}

/// The one alternate shape a clone may carry (#14680): no
/// alternate at all (a private clone, always supported), or exactly the
/// mirror objects path the caller authorized for THIS repository. Anything
/// else — a second entry, a wrong path, an alternate with no authorized
/// mirror — is refused, preserving the work in place. The caller decides
/// what is authorized: preparation passes the mirror the host bound (or
/// `None`, refusing every alternate), admission passes the repository's
/// canonical mirror path.
pub(crate) fn verify_alternates(repo: &Path, mirror: Option<&str>) -> Result<()> {
    let file = repo.join(".git/objects/info/alternates");
    let Some(expected) = mirror else {
        // Refuse any entry without opening it. An unexpected alternate can
        // be unreadable or a special file.
        match std::fs::symlink_metadata(&file) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        bail!(
            "workspace must own a real clone and private Git objects; its object alternate is \
             not authorized for this session (a clone that already borrows needs its mirror \
             bind back: restore the mirror, or re-enable accounts.session.objectMirrors)"
        );
    };
    let content = match std::fs::read_to_string(&file) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if content.lines().count() > 1 || content.trim() != expected {
        bail!(
            "workspace must own a real clone and private Git objects; its object alternate must \
             name exactly this repository's read-only origin mirror"
        );
    }
    Ok(())
}

/// Marker recording that a clone finished borrowing from its mirror: present
/// together with a matching alternates file, it makes re-preparation skip
/// straight past the migration; absent (an interrupted migration), the whole
/// idempotent step simply runs again.
const MIRROR_MIGRATED: &str = ".git/objects/info/loom-migrated";

/// Make `repo` borrow its repository's published objects from the mirror at
/// `objects`, shedding the local copies (#14680). Every step is idempotent
/// and ordered so an interruption is retried safely: the alternate is
/// verified and written first, `repack -a -d -l` then rewrites only the
/// local store (`-l` never pulls borrowed objects back in) and drops the
/// local duplicates, and `fsck --full` proves object connectivity through
/// the borrowed store before the completion marker is written.
///
/// `fresh`: the caller performed the clone in this same call, so git's own
/// `--reference-if-able` output is normalized rather than treated as
/// foreign. Any other pre-existing alternate content is refused, never
/// overwritten.
pub(super) fn borrow_published(repo: &Path, objects: &str, fresh: bool) -> Result<()> {
    let alternates = repo.join(".git/objects/info/alternates");
    let current = std::fs::read_to_string(&alternates).ok();
    let settled = current.as_deref().is_some_and(|c| c.trim() == objects)
        && std::fs::read_to_string(repo.join(MIRROR_MIGRATED))
            .map(|m| m.trim() == objects)
            .unwrap_or(false);
    if settled {
        return Ok(());
    }
    if let Some(current) = &current {
        if !(fresh || current.trim() == objects) {
            bail!(
                "private clone carries a foreign object alternate; retain it for recovery \
                 instead of re-pointing it"
            );
        }
    }
    // Verify the alternate BEFORE repacking against it: a missing, symlinked
    // or indirect mirror must refuse the migration, not strand the clone.
    let mirror = Path::new(objects);
    let metadata = std::fs::symlink_metadata(mirror)
        .with_context(|| format!("origin object mirror {objects} is not mounted"))?;
    if !metadata.is_dir()
        || mirror
            .canonicalize()
            .with_context(|| format!("origin object mirror {objects} is not a real directory"))?
            != mirror
    {
        bail!("origin object mirror {objects} must be a real directory, not a link");
    }
    if mirror.join("info/alternates").exists() {
        bail!("origin object mirror {objects} carries its own alternates; indirect mirrors are refused");
    }
    std::fs::create_dir_all(
        alternates
            .parent()
            .context("alternates file has no parent directory")?,
    )?;
    std::fs::write(&alternates, format!("{objects}\n"))?;
    // Local-only repack: borrowed objects stay borrowed, local duplicates of
    // published objects are dropped, and unpublished work stays local.
    git(repo, &["repack", "-a", "-d", "-l"])?;
    // Connectivity through the borrowed store is the migration's proof:
    // every ref of this clone must resolve through mirror + local objects.
    git(repo, &["fsck", "--full"])?;
    std::fs::write(repo.join(MIRROR_MIGRATED), format!("{objects}\n"))?;
    Ok(())
}

/// Worktree HEADs (the main checkout included) whose detached HEAD carries
/// commits no ref of `origin` reaches: preparation could leave them unnamed.
pub(super) fn stranded_heads(repo: &Path) -> Result<Vec<DetachedWork>> {
    let mut stranded = Vec::new();
    for worktree in worktrees(repo)? {
        // `current_branch` answers `None` only when detached.
        if current_branch(&worktree)?.is_some() {
            continue;
        }
        let ahead = ahead_of_origin(&worktree, "HEAD")?;
        if ahead > 0 {
            stranded.push(DetachedWork {
                path: worktree.display().to_string(),
                revision: git(&worktree, &["rev-parse", "HEAD"])?.trim().to_owned(),
                ahead,
            });
        }
    }
    Ok(stranded)
}

/// The first linked worktree whose checkout holds `branch`, if any. At most
/// one exists: Git never checks a branch out in two worktrees. The main
/// checkout is skipped — holding the branch there is what preparation itself
/// establishes, and switching to it is a no-op, not a refusal.
pub(super) fn holding_worktree(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let main = repo.canonicalize()?;
    for worktree in worktrees(repo)? {
        if worktree.canonicalize()? == main {
            continue;
        }
        if current_branch(&worktree)?.as_deref() == Some(branch) {
            return Ok(Some(worktree));
        }
    }
    Ok(None)
}

/// The refusal for a linked worktree holding the requested branch (#14122).
/// Names the holding path, the branch, and the cure that actually clears the
/// hold. Recovery cannot clear a published branch's hold — `--publish` only
/// re-pushes and `--discard` never deletes a branch carrying no unpublished
/// commits — so an already-published hold names the hand removal that works.
pub(super) fn held_branch_refusal(
    repo: &Path,
    holder: &Path,
    branch: &str,
    account: &str,
) -> Result<String> {
    let ahead = ahead_of_origin(repo, &format!("refs/heads/{branch}"))?;
    let mut message = format!(
        "linked worktree {} holds {branch}; Git refuses a branch already \
         checked out in another worktree, and the hold survives every reuse",
        holder.display()
    );
    if ahead > 0 {
        message.push_str(&format!(
            "; clear it with `loom-daemon accounts session recover {account} \
             --discard --branch {branch}` (removes this worktree and deletes \
             the branch, its {ahead} unpublished commit(s) included), or push \
             them first (`recover {account} --publish`) and remove the \
             worktree by hand (`accounts session attach {account}`, then \
             `git worktree remove {path}`) — a published branch is never \
             discarded",
            path = holder.display(),
        ));
    } else {
        message.push_str(&format!(
            "; the branch is already on origin, where `recover {account}` \
             cannot clear the hold (`--publish` only re-pushes it, `--discard` \
             ignores a branch with no unpublished commits), so remove the \
             worktree by hand (`accounts session attach {account}`, then \
             `git worktree remove {path}`) — nothing unpublished is lost",
            path = holder.display(),
        ));
    }
    Ok(message)
}

/// Every local branch of `repo` as `(full ref, branch name)`, enumerated by
/// full refname with the single `refs/heads/` prefix stripped once: PR-fetch
/// residue (`refs/<name>`, `refs/remotes/<name>`) cannot shorten
/// `refs/heads/<name>` into the non-name `heads/<name>` the way
/// `%(refname:short)` does (#15027).
fn local_branch_refs(repo: &Path) -> Result<Vec<(String, String)>> {
    let refs = git(repo, &["for-each-ref", "--format=%(refname)", "refs/heads/"])?;
    Ok(refs
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            r.strip_prefix("refs/heads/")
                .map(|name| (r.to_owned(), name.to_owned()))
        })
        .collect())
}

/// The branch checked out at `path`, or `None` when detached. `git branch
/// --show-current` prints the true name where `rev-parse --abbrev-ref HEAD`
/// shortens a residue-shadowed branch to `heads/<name>` (#15027).
pub(super) fn current_branch(path: &Path) -> Result<Option<String>> {
    let name = git(path, &["branch", "--show-current"])?.trim().to_owned();
    Ok((!name.is_empty()).then_some(name))
}

/// Every local branch with commits no remote-tracking ref of `origin`
/// reaches, with its ahead count.
pub(super) fn unpublished_branches(repo: &Path) -> Result<Vec<UnpublishedBranch>> {
    let mut unpublished = Vec::new();
    for (full_ref, name) in local_branch_refs(repo)? {
        let ahead = ahead_of_origin(repo, &full_ref)?;
        if ahead > 0 {
            unpublished.push(UnpublishedBranch {
                branch: name,
                ahead,
            });
        }
    }
    Ok(unpublished)
}

pub(super) fn ahead_of_origin(repo: &Path, revision: &str) -> Result<u64> {
    git(repo, &["rev-list", "--count", revision, "--not", "--remotes=origin"])?
        .trim()
        .parse::<u64>()
        .context("workspace Git returned a non-numeric ahead count")
}

/// The objects reachable from all refs (and HEAD) include every object
/// reachable from origin's tracking refs and any verified origin tag that
/// is present locally. Equal counts prove the sets are identical, including
/// directly tagged blobs and trees and annotated tag objects.
pub(super) fn has_unpublished_ref_objects(repo: &Path) -> Result<bool> {
    let count = |revisions: &[&str]| -> Result<u64> {
        let mut args = vec![
            "--no-replace-objects",
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "--count",
        ];
        args.extend_from_slice(revisions);
        git(repo, &args)?
            .trim()
            .parse()
            .context("workspace Git returned a non-numeric object count")
    };
    // A clean clone normally needs only a short difference walk. Without
    // bitmaps Git can include an explicitly tagged blob even when origin
    // reaches it via a commit, so confirm a nonempty difference exactly.
    if count(&["--max-count=1", "--all", "--not", "--remotes=origin"])? == 0 {
        return Ok(false);
    }
    let local = count(&["--all"])?;
    if local == count(&["--remotes=origin"])? {
        return Ok(false);
    }

    // Tags are shared local refs, with no remote-tracking namespace. Only
    // an exact object ID advertised by origin proves the tag object itself
    // was published. In particular, a peeled commit or a matching tag name
    // alone cannot prove publication of an annotated tag.
    let local_tags = git(repo, &["for-each-ref", "--format=%(objectname)", "refs/tags/"])?;
    if local_tags.is_empty() {
        return Ok(true);
    }
    let local_tags: std::collections::BTreeSet<_> = local_tags.lines().collect();
    let advertised = git(repo, &["ls-remote", "--tags", "--refs", "origin"])?;
    let mut published = std::collections::BTreeSet::new();
    for line in advertised.lines() {
        let (oid, name) = line
            .split_once('\t')
            .context("invalid origin tag listing")?;
        anyhow::ensure!(
            matches!(oid.len(), 40 | 64)
                && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
                && name.starts_with("refs/tags/"),
            "invalid origin tag listing"
        );
        if local_tags.contains(oid) {
            published.insert(oid);
        }
    }
    let mut revisions = vec!["--remotes=origin"];
    revisions.extend(published);
    Ok(local != count(&revisions)?)
}

/// The clone paths a `recover` call acts on. Unlike `additional_paths` this
/// never creates anything: a clone that was never materialized has nothing
/// to recover.
fn recover_paths(root: &Path, args: &RecoverArgs) -> Result<(PathBuf, PathBuf)> {
    match &args.slug {
        None => Ok((root.join("repo"), root.join("identity.json"))),
        Some(slug) => {
            if !safe_segment(slug) || slug.contains("..") {
                bail!("additional repository directory name is unsafe");
            }
            let primary: Identity =
                serde_json::from_slice(&std::fs::read(root.join("identity.json")).context(
                    "the account's primary workspace is not prepared; start the session first",
                )?)?;
            if primary.protocol != PROTOCOL || primary.account != args.account {
                bail!("private workspace account identity mismatch; do not reset or remove unknown work");
            }
            Ok((
                root.join("work").join(slug),
                root.join("work")
                    .join(".identity")
                    .join(format!("{slug}.json")),
            ))
        }
    }
}

/// Nothing to recover where the account never materialized a clone.
fn empty_outcome(repository: &str) -> RecoverOutcome {
    RecoverOutcome {
        repository: repository.to_owned(),
        cloned: false,
        branches: Vec::new(),
        published: Vec::new(),
        discarded: Vec::new(),
        ignored: Vec::new(),
        detached: Vec::new(),
        dirty_worktrees: Vec::new(),
        removed_worktrees: Vec::new(),
    }
}

/// List, publish or discard the clone's unpublished branches (#14030).
/// Publish only ever fast-forwards `origin`; discard requires an explicit
/// branch scope, deletes only branches it was named for, and never removes
/// the volume or moves a branch ref other than the ones being discarded.
pub(super) fn recover(root: &Path, args: &RecoverArgs) -> Result<RecoverOutcome> {
    if !args.worktree.is_empty() && (!args.branch.is_empty() || args.issue.is_some()) {
        bail!("discard accepts a worktree scope or a branch/issue scope, separately");
    }
    let (repo, record) = recover_paths(root, args)?;
    if !repo.join(".git").is_dir() {
        let mut outcome = empty_outcome(&args.repository);
        if args.validate_worktrees {
            outcome.ignored = args
                .worktree
                .iter()
                .map(|path| path.display().to_string())
                .collect();
        } else if !args.worktree.is_empty() {
            bail!("named worktree is unavailable in this clone");
        }
        return Ok(outcome);
    }
    let identity: Identity = serde_json::from_slice(&std::fs::read(&record)?)?;
    if identity.protocol != PROTOCOL
        || identity.account != args.account
        || identity.repository != args.repository
    {
        bail!("private clone identity mismatch; do not reset or remove unknown work");
    }
    let mut outcome = RecoverOutcome {
        repository: args.repository.clone(),
        cloned: true,
        branches: unpublished_branches(&repo)?,
        published: Vec::new(),
        discarded: Vec::new(),
        ignored: Vec::new(),
        detached: stranded_heads(&repo)?,
        dirty_worktrees: Vec::new(),
        removed_worktrees: Vec::new(),
    };
    if !args.worktree.is_empty() {
        let targets = named_worktrees(root, &repo, &args.worktree, &mut outcome.ignored)?;
        if args.validate_worktrees {
            return Ok(outcome);
        }
        if !args.discard || !outcome.ignored.is_empty() {
            bail!(
                "discard requires paths in this clone; unavailable: {}",
                outcome.ignored.join(", ")
            );
        }
        for path in targets {
            remove_worktree(&repo, &path, true)?;
            outcome.removed_worktrees.push(path.display().to_string());
        }
    }
    let mut scope = args.branch.clone();
    if let Some(issue) = args.issue {
        let name = format!("feature/issue-{issue}");
        git(&repo, &["check-ref-format", "--branch", &name])?;
        scope.push(name);
    }
    scope.sort();
    scope.dedup();
    if args.discard && scope.is_empty() && args.worktree.is_empty() {
        bail!("discard requires an explicit scope (--branch BRANCH, --issue N or --worktree PATH)");
    }
    if !scope.is_empty() {
        let local = local_branch_refs(&repo)?;
        for name in &scope {
            if !local.iter().any(|(_, local)| local == name) {
                outcome.ignored.push(name.clone());
            }
        }
    }
    if args.publish {
        let targets: Vec<String> = if scope.is_empty() {
            outcome
                .branches
                .iter()
                .map(|b| b.branch.clone())
                .collect::<Vec<_>>()
        } else {
            scope
                .iter()
                .filter(|name| !outcome.ignored.contains(*name))
                .cloned()
                .collect::<Vec<_>>()
        };
        for name in &targets {
            publish(&repo, name)?;
            outcome.published.push(name.clone());
        }
    } else if args.discard && !scope.is_empty() {
        // A scoped branch with nothing unpublished is left alone: deleting a
        // published (or absent) branch is never part of a discard.
        let targets: Vec<String> = scope
            .iter()
            .filter(|name| outcome.branches.iter().any(|b| name.as_str() == b.branch))
            .cloned()
            .collect();
        for name in &scope {
            if !targets.contains(name) && !outcome.ignored.contains(name) {
                outcome.ignored.push(name.clone());
            }
        }
        // Validate every holding checkout and resolve the discard base
        // before mutating any of them, so a dirty worktree or an
        // unresolvable base cannot leave a half-done discard behind.
        let holds = holds_of(&repo, &targets)?;
        let main_target = if holds.main.is_empty() {
            None
        } else {
            Some(discard_target(&repo, &args.base)?)
        };
        for name in &targets {
            discard_branch(&repo, &holds, name, main_target.as_deref())?;
            outcome.discarded.push(name.clone());
        }
    }
    let remaining = inspect_recoverable_work(root, &repo)?;
    outcome.branches = remaining.branches;
    outcome.detached = remaining.detached;
    outcome.dirty_worktrees = remaining.dirty_worktrees;
    Ok(outcome)
}

/// The clone-level unpublished/dirty state `accounts session recover` reports
/// (#14030, #14458) and `seat-reclaim` consults before evicting an idle
/// clone's working tree (#16005).
pub(super) struct CloneRecoverableWork {
    pub(super) branches: Vec<UnpublishedBranch>,
    pub(super) detached: Vec<DetachedWork>,
    pub(super) dirty_worktrees: Vec<DirtyWorktree>,
}

pub(super) fn inspect_recoverable_work(root: &Path, repo: &Path) -> Result<CloneRecoverableWork> {
    Ok(CloneRecoverableWork {
        branches: unpublished_branches(repo)?,
        detached: stranded_heads(repo)?,
        dirty_worktrees: dirty_worktrees(root, repo)?,
    })
}

/// Marker recording that `seat-reclaim` evicted this clone's working tree
/// while keeping `.git` (#16005). Stored as a regular file under `.git/info/`
/// (never a symlink, preserving [`private_metadata`]).
pub(super) const TREE_EVICTED_MARKER: &str = ".git/info/loom-tree-evicted";

pub(super) fn is_tree_evicted(repo: &Path) -> bool {
    repo.join(TREE_EVICTED_MARKER).is_file()
}

/// Restore only missing index entries. A writer may have recreated files or
/// staged changes since eviction. Leave both versions for the normal dirty
/// check, and keep the marker if an obstruction makes restoration incomplete.
fn restore_evicted_tree(repo: &Path) -> Result<()> {
    if !is_tree_evicted(repo) {
        return Ok(());
    }
    // Stream literal path bytes to Git: a full eviction can exceed argv
    // limits, and a tracked filename need not be UTF-8. Without --force,
    // checkout-index refuses obstructions, including a symlinked parent.
    let mut listing = workspace_git(repo)
        .args(["ls-files", "--deleted", "-z"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let paths = listing
        .stdout
        .take()
        .context("open list of evicted paths")?;
    let restored = workspace_git(repo)
        .args(["checkout-index", "--stdin", "-z"])
        .stdin(paths)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let listed = listing.wait()?;
    anyhow::ensure!(
        listed.success() && restored?.success(),
        "could not restore missing indexed paths; preserve the clone and resolve the obstruction"
    );
    match std::fs::remove_file(repo.join(TREE_EVICTED_MARKER)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Non-`.git` direct children of `repo` (#16005).
pub(super) fn working_tree_entries(repo: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(repo)? {
        let entry = entry?;
        if entry.file_name() != std::ffi::OsStr::new(".git") {
            out.push(entry.path());
        }
    }
    Ok(out)
}

/// Whether `repo` holds any stash (`refs/stash` reflog non-empty). A stash
/// lives only in `.git`, so it survives a working-tree eviction but is lost
/// with the clone: the seat pass preserves a stashed clone (#16145).
pub(super) fn has_stash(repo: &Path) -> Result<bool> {
    Ok(!git(repo, &["stash", "list"])?.trim().is_empty())
}

/// The prefix of the directory an in-progress whole-clone removal moved the
/// clone to (#16145): `work/.removing-<unique>`. It fails `safe_segment`, so
/// `seat_reclaim::volume_clones` never enumerates it, and `prepare` only
/// ever looks at `.cloning-<slug>`.
pub(super) const REMOVING_PREFIX: &str = ".removing-";

/// Remove an additional clone whole, `.git` included, with its identity
/// record (#16145). The caller has proven the clone idle and clean; this is
/// the mechanics, ordered so no failure can strand the seat on a half-state:
///
/// 1. the clone is **renamed** atomically into a fresh sibling directory.
///    `prepare` can re-clone the slug, and future removals get their own slot;
/// 2. the identity record is removed (already absent is fine) — a record
///    without a clone is re-cloned too, so this order is safe either way;
/// 3. the renamed directory is deleted. If that fails, the leftover is
///    outside every enumeration. A later pass can finish it after proving the
///    clone safe to delete.
///
/// Returns the bytes the whole clone held, measured before the rename.
pub(super) fn remove_idle_clone(clone: &Path, record: &Path) -> std::io::Result<u64> {
    let bytes = crate::fs_util::dir_size_bytes(clone).unwrap_or(0);
    let parent = clone.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "clone path has no parent directory")
    })?;
    let slot = tempfile::Builder::new()
        .prefix(REMOVING_PREFIX)
        .tempdir_in(parent)?;
    std::fs::rename(clone, slot.path())?;
    let removing = slot.keep();
    match std::fs::remove_file(record) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::remove_dir_all(&removing)?;
    Ok(bytes)
}

/// Evict `repo`'s checked-out working tree while keeping `.git` intact
/// (#16005). Writes [`TREE_EVICTED_MARKER`] first so an interrupted removal is
/// recovered cleanly by the next `seat-reclaim` or `prepare` pass rather than
/// misclassified as uncommitted deletions. Never follows symlinks.
pub(super) fn evict_working_tree(repo: &Path, entries: &[PathBuf]) -> std::io::Result<u64> {
    let bytes: u64 = entries
        .iter()
        .map(|p| crate::fs_util::tree_size_bytes(p))
        .fold(0u64, u64::saturating_add);
    crate::fs_util::write_atomic(
        &repo.join(TREE_EVICTED_MARKER),
        b"1\n",
        crate::fs_util::AtomicOpts::default(),
    )?;
    for entry in entries {
        if entry.file_name() == Some(std::ffi::OsStr::new(".git")) {
            continue;
        }
        let res = match std::fs::symlink_metadata(entry) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(entry),
            Ok(_) => std::fs::remove_file(entry),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
        res?;
    }
    Ok(bytes)
}

fn clone_state(path: &Path) -> Result<CloneState> {
    if !path.join(".git").is_dir() {
        return Ok(CloneState {
            path: path.to_string_lossy().into_owned(),
            ..CloneState::default()
        });
    }
    Ok(CloneState {
        path: path.to_string_lossy().into_owned(),
        populated: true,
        branches: unpublished_branches(path)?,
        dirty: is_dirty(path)?,
        detached: stranded_heads(path)?.len(),
    })
}

fn is_dirty(path: &Path) -> Result<bool> {
    let evicted = is_tree_evicted(path);
    let status = git(path, &["status", "--porcelain=v1", "--untracked-files=all"])?;
    Ok(status
        .lines()
        .any(|line| !(evicted && line.starts_with(" D "))))
}

/// The local work a move must leave exactly as it found it: every branch tip,
/// the checked-out revision and the uncommitted files. Unlike [`CloneState`]
/// this holds nothing derived from remote-tracking refs, so a branch published
/// (or a remote ref pruned) while the move runs cannot change it.
#[derive(Debug, PartialEq)]
struct LocalWork {
    tips: String,
    head: String,
    dirty: bool,
}

fn local_work(path: &Path) -> Result<LocalWork> {
    Ok(LocalWork {
        tips: git(
            path,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/heads",
            ],
        )?,
        // An unborn HEAD has no revision to compare: both sides read empty.
        head: git(path, &["rev-parse", "HEAD"]).unwrap_or_default(),
        dirty: is_dirty(path)?,
    })
}

fn read_identity(record: &Path, account: &str) -> Result<Option<Identity>> {
    if !record.exists() {
        return Ok(None);
    }
    let identity: Identity = serde_json::from_slice(&std::fs::read(record)?)?;
    if identity.protocol != PROTOCOL || identity.account != account {
        bail!("private clone identity mismatch; do not reset or remove unknown work");
    }
    Ok(Some(identity))
}

/// A clone location must be absent or a real clone: anything else is not ours.
fn require_clone_or_absent(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok() && !path.join(".git").is_dir() {
        bail!("unrecognized directory at {}; retain it for recovery", path.display());
    }
    Ok(())
}

/// The canonical repository must be the transferred one: its base branch
/// shares history with the clone's own `origin/<base>`. Reads the remote into
/// `FETCH_HEAD` only; no ref or branch of the clone moves.
fn verify_canonical(repo: &Path, to: &str, base: &str) -> Result<()> {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/origin/{base}^{{commit}}"),
        ],
    )
    .context("the clone has no origin/<base> to compare the canonical repository with")?;
    git(repo, &["fetch", "--no-tags", "--", to, base])
        .context("cannot read the base branch of the canonical repository")?;
    git(
        repo,
        &[
            "merge-base",
            &format!("refs/remotes/origin/{base}"),
            "FETCH_HEAD",
        ],
    )
    .context(
        "wrong repository: the canonical URL's base branch shares no history with this clone",
    )?;
    Ok(())
}

/// Move an additional clone to the slug of its canonical (post-transfer)
/// repository and re-point it (#14357). Nothing is deleted: the directory is
/// renamed on the same volume, the identity record is rewritten, and `origin`
/// is set. Both locations populated is reported and left intact. Every step is
/// ordered so an interrupted run is finished by repeating it.
pub(super) fn rebind(root: &Path, args: &RebindArgs) -> Result<RebindOutcome> {
    for slug in [&args.from_slug, &args.to_slug] {
        if !safe_segment(slug) || slug.contains("..") {
            bail!("additional repository directory name is unsafe");
        }
    }
    if args.from_slug == args.to_slug {
        bail!("old and canonical repositories share one directory; this is not a transfer");
    }
    let root = root.canonicalize()?;
    read_identity(&root.join("identity.json"), &args.account)?
        .context("the account's primary workspace is not prepared; start the session first")?;
    let work = root.join("work");
    let identities = work.join(".identity");
    let (old, new) = (work.join(&args.from_slug), work.join(&args.to_slug));
    let old_record = identities.join(format!("{}.json", args.from_slug));
    let new_record = identities.join(format!("{}.json", args.to_slug));
    require_clone_or_absent(&old)?;
    require_clone_or_absent(&new)?;
    let (old_pop, new_pop) = (old.join(".git").is_dir(), new.join(".git").is_dir());
    let outcome = |status, from: CloneState, to: CloneState| Ok(RebindOutcome { status, from, to });
    if !old_pop && !new_pop {
        return outcome(RebindStatus::NotCloned, clone_state(&old)?, clone_state(&new)?);
    }
    if old_pop && new_pop {
        return outcome(RebindStatus::BothPopulated, clone_state(&old)?, clone_state(&new)?);
    }
    let repo = if old_pop { &old } else { &new };
    if repo.canonicalize()? != *repo || !repo.join(".git").canonicalize()?.starts_with(repo) {
        bail!("workspace clone must be a real directory without symlinks");
    }
    let before = clone_state(repo)?;
    let local_before = local_work(repo)?;
    // A linked worktree records absolute paths into the old location.
    if worktrees(repo)?.len() > 1 {
        bail!(
            "the clone has linked worktrees whose paths a move would break; \
             finish or remove them first (nothing was changed)"
        );
    }
    let origin = git(repo, &["remote", "get-url", "origin"])?;
    let origin = origin.trim();
    // A leftover record at the canonical slug from an earlier preparation that
    // never cloned must not shadow the record of the clone that exists.
    let record = if old_pop {
        read_identity(&old_record, &args.account)?
    } else {
        match read_identity(&new_record, &args.account)? {
            Some(found) => Some(found),
            None => read_identity(&old_record, &args.account)?,
        }
    };
    let record = record.context("the clone has no identity record; retain it for recovery")?;
    let known = |url: &str| same_repository(url, &args.from) || same_repository(url, &args.to);
    if !known(&record.repository) || !known(origin) {
        bail!("private clone identity mismatch; do not reset or remove unknown work");
    }
    let settled =
        !old_pop && record.repository == args.to && origin == args.to && !old_record.exists();
    if !settled {
        verify_canonical(repo, &args.to, &args.base)?;
    }
    if args.dry_run {
        let status = if settled {
            RebindStatus::AlreadyBound
        } else {
            RebindStatus::DryRun
        };
        let (from, to) = if old_pop {
            (before, clone_state(&new)?)
        } else {
            (clone_state(&old)?, before)
        };
        return outcome(status, from, to);
    }
    if old_pop {
        std::fs::rename(&old, &new)?;
    }
    // Record before origin before retiring the old record: each step is
    // idempotent, and a crash leaves the clone at its new directory with a
    // record or origin the repeat recognizes (either spelling) and finishes.
    let mut identity = record;
    identity.repository.clone_from(&args.to);
    save(&new_record, &identity)?;
    git(&new, &["remote", "set-url", "origin", &args.to])?;
    if old_record.exists() {
        std::fs::remove_file(&old_record)?;
    }
    git(&new, &["fetch", "--prune", "origin"])?;
    // Verify what the move could have lost (branch tips, HEAD, dirty files),
    // not the unpublished counts: `fetch --prune` moves the remote-tracking
    // refs those are derived from, so an upstream publish or prune is not a
    // bad move (the report below shows the post-fetch counts).
    if local_work(&new)? != local_before {
        bail!(
            "the clone's branches or files changed during the move; inspect {} before retrying",
            new.display()
        );
    }
    let after = clone_state(&new)?;
    outcome(
        if old_pop {
            RebindStatus::Moved
        } else {
            RebindStatus::AlreadyBound
        },
        if old_pop { before } else { clone_state(&old)? },
        after,
    )
}

/// Push `branch` to `origin` without ever forcing: a diverged remote refuses.
fn publish(repo: &Path, branch: &str) -> Result<()> {
    git(
        repo,
        &[
            "push",
            "origin",
            &format!("refs/heads/{branch}:refs/heads/{branch}"),
        ],
    )?;
    Ok(())
}

/// The worktrees (linked ones and the main checkout) that hold each branch.
struct Holds {
    /// Linked worktree to remove, per branch.
    worktrees: Vec<(String, PathBuf)>,
    /// The main checkout holds this branch and must be moved off it.
    main: Vec<String>,
}

fn holds_of(repo: &Path, branches: &[String]) -> Result<Holds> {
    let main = repo.canonicalize()?;
    let mut holds = Holds {
        worktrees: Vec::new(),
        main: Vec::new(),
    };
    for name in branches {
        for worktree in worktrees(repo)? {
            if current_branch(&worktree)?.as_deref() != Some(name.as_str()) {
                continue;
            }
            let is_main = worktree.canonicalize()? == main;
            // Every holding checkout is dirty-checked — the main checkout
            // included, since `prepare` leaves it on the requested branch:
            // a dirty holder of any kind refuses the whole discard.
            if !git(&worktree, &["status", "--porcelain=v1", "--untracked-files=all"])?.is_empty() {
                bail!(
                    "{} {} on discarded branch {} has uncommitted changes; resolve them by hand first",
                    if is_main { "main checkout" } else { "worktree" },
                    worktree.display(),
                    name
                );
            }
            if is_main {
                holds.main.push(name.clone());
            } else {
                holds.worktrees.push((name.clone(), worktree));
            }
        }
    }
    Ok(holds)
}

fn discard_branch(
    repo: &Path,
    holds: &Holds,
    branch: &str,
    main_target: Option<&str>,
) -> Result<()> {
    for (name, worktree) in &holds.worktrees {
        if name == branch {
            remove_worktree(repo, worktree, false)?;
        }
    }
    // Move the checkout off the branch without touching any branch ref:
    // detach it where preparation itself would (the base on origin, or a
    // bare base revision, both resolved before any mutation). Detaching at
    // HEAD would leave the discarded commits stranded and refused all over
    // again.
    if let Some(target) = main_target.filter(|_| holds.main.iter().any(|name| name == branch)) {
        git(repo, &["switch", "--detach", target])?;
    }
    git(repo, &["branch", "-D", branch])?;
    Ok(())
}

/// The detached target a discard moves a holding main checkout to: the base
/// on `origin`, or a bare base revision. Resolved once, before the first
/// mutation, so an unresolvable base refuses the whole discard instead of
/// landing mid-way through a multi-branch scope.
fn discard_target(repo: &Path, base: &str) -> Result<String> {
    let target = format!("refs/remotes/origin/{base}");
    if git(repo, &["rev-parse", "--verify", &target]).is_ok() {
        Ok(target)
    } else if base.len() == 40 && base.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(base.to_owned())
    } else {
        bail!(
            "cannot move the checkout off a discarded branch: base {base} is not on origin; name the work with a branch by hand"
        )
    }
}

/// Paths of an additional repository: `(clone, identity record, staging)`.
/// Refuses unless the account's primary workspace was established first and
/// every directory on the way is a real directory of this volume.
fn additional_paths(
    root: &Path,
    slug: &str,
    account: &str,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>)> {
    if !safe_segment(slug) || slug.contains("..") {
        bail!("additional repository directory name is unsafe");
    }
    let primary: Identity = serde_json::from_slice(
        &std::fs::read(root.join("identity.json"))
            .context("the account's primary workspace is not prepared; start the session first")?,
    )?;
    if primary.protocol != PROTOCOL || primary.account != account {
        bail!("private workspace account identity mismatch; do not reset or remove unknown work");
    }
    let work = root.join("work");
    let identities = work.join(".identity");
    for dir in [&work, &identities] {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => bail!("workspace {} must be a real directory, not a link", dir.display()),
            Err(_) => std::fs::create_dir(dir)?,
        }
    }
    Ok((
        work.join(slug),
        identities.join(format!("{slug}.json")),
        Some(work.join(format!(".cloning-{slug}"))),
    ))
}

fn discard_staging(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    Ok(())
}

/// Forge identity (`host/owner/name`, lowercase) of a roster remote in any of
/// its spellings: `https://h/o/n(.git)`, `ssh://git@h/o/n`, `git@h:o/n(.git)`.
fn remote_key(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let (host, path) = if let Some((_, rest)) = remote.split_once("://") {
        let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
        rest.split_once('/')?
    } else {
        let (host, path) = remote
            .rsplit_once('@')
            .map_or(remote, |(_, r)| r)
            .split_once(':')?;
        (host, path)
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    Some(format!("{}/{}", host.split(':').next()?, path).to_ascii_lowercase())
}

/// Whether `id` is a repository the fleet roster marks `firewall: true`
/// (notebook/corporate). Matches the remote's forge identity, and — failing
/// closed for a record with no usable remote — the record's own name against
/// the repository name. `records` are `(name, remote)` pairs.
pub(super) fn firewalled(id: &RepoId, records: &[(String, Option<String>)]) -> bool {
    let (authority, rest) = id.key.split_once('/').unwrap_or((id.key.as_str(), ""));
    let without_port = format!("{}/{rest}", authority.split(':').next().unwrap_or(authority));
    let name = id.key.rsplit('/').next().unwrap_or("");
    records
        .iter()
        .any(|(record, remote)| match remote.as_deref().and_then(remote_key) {
            Some(key) => key == without_port,
            None => record.to_ascii_lowercase() == name,
        })
}

fn worktrees(repo: &Path) -> Result<Vec<PathBuf>> {
    Ok(worktree_entries(repo)?
        .into_iter()
        .map(|entry| entry.path)
        .collect())
}

pub(super) struct WorktreeEntry {
    pub(super) path: PathBuf,
    pub(super) locked: bool,
}

pub(super) fn worktree_entries(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    // Git can give a successful, main-only list when its linked worktree
    // admin directory cannot be read. Verify it was able to enumerate every
    // registration before using the list to authorize any removal.
    let admin = repo.join(".git/worktrees");
    let mut linked = 0;
    match admin.symlink_metadata() {
        Ok(metadata) => {
            anyhow::ensure!(metadata.is_dir(), "invalid Git worktree admin directory");
            for entry in admin
                .read_dir()
                .context("list Git worktree registrations")?
            {
                let kind = entry?.file_type()?;
                anyhow::ensure!(!kind.is_symlink(), "Git worktree registration is a symlink");
                linked += usize::from(kind.is_dir());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let output = git_output(repo, &["worktree", "list", "--porcelain", "-z"], &[], &[])?;
    let records = output
        .strip_suffix(b"\0\0")
        .context("incomplete Git worktree list")?;
    let mut fields = records.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    while let Some(header) = fields.next() {
        let path = header
            .strip_prefix(b"worktree ")
            .context("invalid Git worktree header")?;
        let mut locked = false;
        for field in fields.by_ref().take_while(|field| !field.is_empty()) {
            locked |= field == b"locked" || field.starts_with(b"locked ");
        }
        entries.push(WorktreeEntry {
            path: PathBuf::from(OsStr::from_bytes(path)),
            locked,
        });
    }
    anyhow::ensure!(entries.len() == linked + 1, "incomplete Git worktree inventory");
    Ok(entries)
}

/// The dirty refusal names at most this many paths, so an operator can tell
/// stranded work from residue without exhausting the message (#14160).
const DIRTY_PATH_LIMIT: usize = 10;

/// Ignore only untracked Loom runtime residue (#14160) and tool caches
/// (#14458). Porcelain v1 C-quotes special path bytes, including newlines,
/// keeping each changed path on a single line. Both prefixes are literal in
/// a quoted path, so status of any tracked edit is preserved verbatim.
pub(super) fn worktree_status(path: &Path) -> Result<Vec<String>> {
    let evicted = is_tree_evicted(path);
    let status = git(
        path,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotePath=true",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    Ok(status
        .lines()
        .filter(|line| {
            if evicted && line.starts_with(" D ") {
                return false;
            }
            !line.strip_prefix("?? ").is_some_and(|path| {
                let path = path.strip_prefix('"').unwrap_or(path);
                path.starts_with(".loom/lease-renew/") || path.starts_with(".cache/")
            })
        })
        .map(str::to_owned)
        .collect())
}

const RECLAIMED_TREE: &str = "loom-reclaimed-tree";
const WORKTREE_REMOVALS: &str = ".loom-worktree-removals";
const WORKTREE_REMOVAL_MARKER: &str = "loom-worktree-removal-v1";
const DETACHED_WORKTREE: &str = "detached";

/// Git removes this directory along with the linked checkout, even though
/// the two paths are separate. Verify the registration in both directions.
pub(super) fn linked_worktree_admin(root: &Path, repo: &Path, path: &Path) -> Result<PathBuf> {
    let worktrees = repo.join(".git/worktrees");
    let git_dir = git_output(path, &["rev-parse", "--absolute-git-dir"], &[], &[])?;
    let admin = Path::new(OsStr::from_bytes(git_dir.strip_suffix(b"\n").unwrap_or(&git_dir)));
    anyhow::ensure!(
        admin.parent() == Some(worktrees.as_path()) && admin.canonicalize()? == admin,
        "worktree admin directory is outside its clone",
    );
    anyhow::ensure!(
        registered_worktree(root, admin)? == path,
        "Git worktree registration does not match the checkout"
    );
    Ok(admin.to_owned())
}

/// Move a proven clean worktree into its own Git admin directory. That
/// atomic rename is also a recovery marker. From then on a fresh preparation
/// can detach the registration atomically, without deleting files on its
/// critical path or pruning anyone else's worktree.
pub(super) fn reclaim_worktree(root: &Path, path: &Path, admin: &Path) -> Result<bool> {
    if !git(
        path,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?
    .is_empty()
    {
        return Ok(false);
    }
    let staging = worktree_removal_root(root)?;
    std::fs::rename(path, admin.join(RECLAIMED_TREE))?;
    let removed = detach_reclaimed_worktree(root, &staging, admin)?;
    purge_worktree_removal(&removed)?;
    Ok(true)
}

/// Look for Git files and directories in the data about to be removed.
/// No registration lookup can enumerate every possible owner of a worktree.
/// Never follow symlinks, and require a complete walk to return false.
pub(super) fn contains_other_checkout(
    directory: &Path,
    expected_checkout: Option<&Path>,
) -> Result<bool> {
    let expected_git_dir = expected_checkout.map(|checkout| checkout.join(".git"));
    let mut pending = vec![directory.to_owned()];
    while let Some(parent) = pending.pop() {
        let (mut head, mut objects, mut refs) = (false, false, false);
        for entry in parent
            .read_dir()
            .with_context(|| format!("inspect checkouts under {}", parent.display()))?
        {
            let entry = entry?;
            let kind = entry.file_type()?;
            match entry.file_name().as_bytes() {
                b".git" if Some(parent.as_path()) != expected_checkout => return Ok(true),
                b"HEAD" => head = kind.is_file() || kind.is_symlink(),
                b"objects" => objects = kind.is_dir() || kind.is_symlink(),
                b"refs" => refs = kind.is_dir() || kind.is_symlink(),
                _ => {}
            }
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
        // Bare and separate Git directories have no enclosing .git marker.
        // Their object store can back a checkout anywhere on the volume.
        if head && objects && refs && Some(parent.as_path()) != expected_git_dir.as_deref() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Worktree-private refs are named local state stored in the Git admin
/// directory itself (refs/worktree, refs/bisect and refs/rewritten). Unlike
/// a branch, they disappear when the admin directory does. Preserve them
/// even when their objects also exist elsewhere: their names and purpose
/// cannot be reconstructed from the shared object database.
pub(super) fn has_private_worktree_refs(admin: &Path) -> Result<bool> {
    use std::io::ErrorKind::NotFound;

    // Packed or reftable storage is also private here. A detached removal
    // may no longer have a valid common-dir pointer for Git enumeration.
    for name in ["packed-refs", "reftable"] {
        match admin.join(name).symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    let refs = admin.join("refs");
    match refs.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(true),
        Err(error) if error.kind() == NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let mut pending = vec![refs];
    while let Some(directory) = pending.pop() {
        for entry in directory.read_dir()? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                return Ok(true);
            }
            pending.push(entry.path());
        }
    }
    Ok(false)
}

/// Local work hidden from porcelain status must survive recursive removal.
pub(super) fn git_state_preserve_reason(path: &Path, admin: &Path) -> Result<Option<&'static str>> {
    use std::io::ErrorKind::NotFound;

    // A paused operation can have a clean index and a published HEAD while
    // its only copy of local changes lives in the per-worktree Git directory.
    for marker in [
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "REBASE_HEAD",
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_START",
    ] {
        match admin.join(marker).symlink_metadata() {
            Ok(_) => return Ok(Some("Git operation in progress")),
            Err(error) if error.kind() == NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    match admin.join("modules").symlink_metadata() {
        Ok(_) => return Ok(Some("contains submodule data")),
        Err(error) if error.kind() == NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let index = git_output(path, &["ls-files", "-v", "--stage", "-z"], &[], &[])?;
    for entry in index
        .split(|&byte| byte == b'\0')
        .filter(|entry| !entry.is_empty())
    {
        // With -v, lowercase tags mark assume-unchanged and S marks skip-worktree.
        // Inspect bytes so non-UTF-8 paths receive the same protection.
        if entry[0].is_ascii_lowercase() || entry[0] == b'S' {
            return Ok(Some("Git index suppresses change detection"));
        }
        if !entry[1..].starts_with(b" 160000 ") {
            continue;
        }
        let separator = entry
            .iter()
            .position(|&byte| byte == b'\t')
            .context("invalid Git index entry")?;
        let checkout = path.join(OsStr::from_bytes(&entry[separator + 1..]));
        match checkout.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                if checkout.read_dir()?.next().transpose()?.is_some() {
                    return Ok(Some("contains submodule data"));
                }
            }
            Ok(_) => return Ok(Some("contains submodule data")),
            Err(error) if error.kind() == NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

fn worktree_removal_root(root: &Path) -> Result<PathBuf> {
    let staging = root.join(WORKTREE_REMOVALS);
    match std::fs::create_dir(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    anyhow::ensure!(staging.symlink_metadata()?.is_dir(), "invalid worktree removal directory");
    Ok(staging)
}

fn registered_worktree(root: &Path, admin: &Path) -> Result<PathBuf> {
    let backref = admin.join("gitdir");
    anyhow::ensure!(backref.symlink_metadata()?.is_file(), "invalid Git worktree backreference");
    let gitfile = std::fs::read(backref)?;
    let gitfile = Path::new(OsStr::from_bytes(gitfile.strip_suffix(b"\n").unwrap_or(&gitfile)));
    let original = gitfile
        .parent()
        .context("worktree has no registered path")?;
    let original = admin.join(original);
    let parent = original
        .parent()
        .context("worktree has no parent")?
        .canonicalize()?;
    let name = original.file_name().context("worktree has no name")?;
    anyhow::ensure!(
        gitfile.file_name().is_some_and(|name| name == ".git") && parent.starts_with(root),
        "cannot verify the reclaimed worktree's original path",
    );
    Ok(parent.join(name))
}

fn detach_reclaimed_worktree(root: &Path, staging: &Path, admin: &Path) -> Result<PathBuf> {
    anyhow::ensure!(
        !has_private_worktree_refs(admin)?,
        "reclaimed worktree still contains private Git refs"
    );
    let original = registered_worktree(root, admin)?;
    anyhow::ensure!(
        original
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
        "reclaimed worktree path is still in use",
    );
    let staged_gitfile = admin.join(RECLAIMED_TREE).join(".git");
    anyhow::ensure!(
        staged_gitfile.symlink_metadata()?.is_file(),
        "invalid staged worktree Git file"
    );
    let contents = std::fs::read(staged_gitfile)?;
    let target = contents
        .strip_suffix(b"\n")
        .unwrap_or(&contents)
        .strip_prefix(b"gitdir: ")
        .context("invalid staged worktree registration")?;
    let target = Path::new(OsStr::from_bytes(target));
    // A relative gitdir is relative to the original checkout, which has
    // already moved. Resolve it from the original parent after its first `..`.
    let target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        let relative = target.strip_prefix("..")?;
        original
            .parent()
            .context("worktree has no parent")?
            .join(relative)
            .canonicalize()?
    };
    anyhow::ensure!(target == admin, "staged worktree registration changed");
    // Reserve a fresh slot with an ownership marker outside the payload.
    // The atomic rename commits the detach. A cancelled recursive delete
    // leaves the marker intact for the next pass, even if it deleted the
    // Git backreferences inside the payload.
    let slot = staging.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&slot)?;
    std::fs::File::create_new(slot.join(WORKTREE_REMOVAL_MARKER))?;
    std::fs::rename(admin, slot.join(DETACHED_WORKTREE))?;
    Ok(slot)
}

pub(super) fn recover_worktree_removals(root: &Path, repo: &Path) -> Result<()> {
    let worktrees = repo.join(".git/worktrees");
    match worktrees.symlink_metadata() {
        Ok(meta) => anyhow::ensure!(
            meta.is_dir() && worktrees.canonicalize()? == worktrees,
            "invalid Git worktree admin directory"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    for entry in std::fs::read_dir(worktrees)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && entry
                .path()
                .join(RECLAIMED_TREE)
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir())
        {
            detach_reclaimed_worktree(root, &worktree_removal_root(root)?, &entry.path())?;
        }
    }
    Ok(())
}

pub(super) fn sweep_worktree_removals(root: &Path) -> Result<()> {
    let staging = root.join(WORKTREE_REMOVALS);
    match staging.symlink_metadata() {
        Ok(meta) => anyhow::ensure!(meta.is_dir(), "invalid worktree removal directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    for entry in std::fs::read_dir(staging)? {
        let entry = entry?;
        if uuid::Uuid::try_parse(&entry.file_name().to_string_lossy()).is_err()
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let slot = entry.path();
        let marker = match slot.join(WORKTREE_REMOVAL_MARKER).symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !marker.is_file() || marker.len() != 0 {
            continue;
        }
        // An older worker could have detached an admin directory with
        // private refs. Retain both its payload and the object databases
        // on which those refs can depend; the owner is no longer registered.
        anyhow::ensure!(
            !has_private_worktree_refs(&slot.join(DETACHED_WORKTREE))?,
            "staged worktree removal contains private Git refs"
        );
        if let Err(error) = purge_worktree_removal(&slot) {
            log::debug!("seat reclaim could not finish removing a worktree: {error}");
        }
    }
    Ok(())
}

fn purge_worktree_removal(slot: &Path) -> Result<()> {
    use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};

    let detached = slot.join(DETACHED_WORKTREE);
    match detached.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {
            anyhow::ensure!(
                !has_private_worktree_refs(&detached)?,
                "staged worktree removal contains private Git refs"
            );
            anyhow::ensure!(
                !contains_other_checkout(&detached, Some(&detached.join(RECLAIMED_TREE)))?,
                "staged worktree removal contains another checkout"
            );
            std::fs::remove_dir_all(detached)?;
        }
        Ok(_) => bail!("invalid detached worktree directory"),
        Err(error) if error.kind() == NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::remove_file(slot.join(WORKTREE_REMOVAL_MARKER))?;
    match std::fs::remove_dir(slot) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == DirectoryNotEmpty => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn clean_worktrees(root: &Path, repo: &Path, account: &str) -> Result<()> {
    for WorktreeEntry { path, locked } in worktree_entries(repo)? {
        let canonical = path.canonicalize()?;
        if !canonical.starts_with(root) {
            bail!("worktree points outside the private volume; refuse reuse");
        }
        let status = worktree_status(&path)?;
        if status.is_empty() {
            continue;
        }
        let mut detail = status
            .iter()
            .take(DIRTY_PATH_LIMIT)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ");
        if status.len() > DIRTY_PATH_LIMIT {
            detail.push_str(&format!("\n  … and {} more", status.len() - DIRTY_PATH_LIMIT));
        }
        let guidance = recovery_guidance(
            account,
            &path.display().to_string(),
            canonical != repo
                && !locked
                && path.to_str().is_some()
                && ahead_of_origin(&path, "HEAD")? == 0,
        );
        let account = crate::shell_quote::shell_quote(account);
        bail!(
            "{SEAT_DIRTY_REASON}: private clone/worktree is dirty; retain and recover its work before reuse ({}):\n  {detail}\n\
             list every dirty worktree with `loom-daemon accounts session recover {account}`; {guidance}",
            path.display()
        );
    }
    Ok(())
}

/// Every worktree of the clone (the main checkout included) that
/// [`worktree_status`] calls dirty, with its counts (#14458).
fn dirty_worktrees(root: &Path, repo: &Path) -> Result<Vec<DirtyWorktree>> {
    let root = root.canonicalize()?;
    let main = repo.canonicalize()?;
    let mut dirty = Vec::new();
    for WorktreeEntry { path, locked } in worktree_entries(repo)? {
        let status = worktree_status(&path)?;
        if status.is_empty() {
            continue;
        }
        let untracked = status.iter().filter(|line| line.starts_with("?? ")).count();
        let branch = current_branch(&path)?;
        let canonical = path.canonicalize()?;
        let unpublished = ahead_of_origin(&path, "HEAD")?;
        dirty.push(DirtyWorktree {
            path: path.display().to_string(),
            branch,
            tracked: status.len() - untracked,
            untracked,
            unpublished,
            // A path that is not valid UTF-8 cannot be named unambiguously:
            // its display spelling collides with a literal U+FFFD name.
            discardable: canonical != main
                && path.to_str().is_some()
                && canonical.starts_with(&root)
                && !locked
                && unpublished == 0,
        });
    }
    Ok(dirty)
}

/// Resolve the entire requested scope before removal. Unknown paths may be
/// owned by a sibling clone; the host must account for every one before it
/// asks any clone to remove its own. Aliases target one canonical worktree.
fn named_worktrees(
    root: &Path,
    repo: &Path,
    named: &[PathBuf],
    ignored: &mut Vec<String>,
) -> Result<Vec<PathBuf>> {
    let root = root.canonicalize()?;
    let main = repo.canonicalize()?;
    let listed: Vec<_> = worktree_entries(repo)?
        .into_iter()
        .filter_map(|entry| Some((entry.path.canonicalize().ok()?, entry)))
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut targets = Vec::new();
    for want in named {
        let wanted = want.canonicalize().ok();
        let Some((canonical, entry)) = listed
            .iter()
            .find(|(path, _)| Some(path) == wanted.as_ref())
        else {
            ignored.push(want.display().to_string());
            continue;
        };
        if !seen.insert(canonical) {
            continue;
        }
        let path = &entry.path;
        if path.to_str().is_none() {
            bail!(
                "worktree {} has a name that is not valid UTF-8 and cannot be named unambiguously; save or resolve its changes in place",
                path.display()
            );
        }
        if *canonical == main {
            bail!(
                "{} is the clone's main checkout; save or resolve its changes in place",
                path.display()
            );
        }
        if entry.locked {
            bail!("worktree {} is locked; save or resolve its changes in place", path.display());
        }
        if !canonical.starts_with(&root) {
            bail!("worktree points outside the private volume; refuse removal");
        }
        let unpublished = ahead_of_origin(path, "HEAD")?;
        if unpublished > 0 {
            bail!(
                "worktree {} carries {unpublished} unpublished commit(s); save or publish them before removing the worktree",
                path.display()
            );
        }
        targets.push(path.clone());
    }
    Ok(targets)
}

fn finished_pr(repo: &Path, repository: &str, branch: &str, tip: &str) -> bool {
    let host = std::env::var("GH_HOST").unwrap_or_else(|_| "github.com".into());
    let Some(slug) = super::forge_auth::github_slug(repository, &host) else {
        return false;
    };
    crate::worktree_ops::clean_owner::finished_pr_at_head(repo, &host, &slug, branch, tip)
}

/// `(repository, account)` recorded for one clone by its identity record
/// (the legacy primary's at the volume root, an additional clone's under
/// `work/.identity/`), or `None` when no record exists. A record that exists
/// but is invalid or foreign is an error — the caller preserves the clone.
pub(super) fn recorded_identity(record: &Path) -> Result<Option<(String, String)>> {
    match std::fs::read(record) {
        Ok(bytes) => {
            let identity: Identity = serde_json::from_slice(&bytes)
                .context("invalid private clone identity; preserve state for operator recovery")?;
            if identity.protocol != PROTOCOL {
                bail!("private clone identity protocol mismatch; preserve state for operator recovery");
            }
            Ok(Some((identity.repository, identity.account)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reclaim only an in-volume linked checkout whose tip is published and
/// whose own repository and branch have a finished PR at that exact tip.
/// Keep the branch ref and every commit. A missing, open or unreadable PR
/// leaves the checkout for the usual recovery flow, even if Git ancestry
/// alone would make its tip look merged.
fn reap_finished_worktrees(
    root: &Path,
    repo: &Path,
    repository: &str,
    has_finished_pr: &dyn Fn(&Path, &str, &str, &str) -> bool,
    reaped: &mut Vec<String>,
) -> Result<()> {
    let mut worktrees = seat_reclaim::VolumeWorktrees::new(root);
    for WorktreeEntry { path, locked } in worktree_entries(repo)? {
        let canonical = path.canonicalize()?;
        if locked || canonical == repo || !canonical.starts_with(root) {
            continue;
        }
        let Some(branch) = current_branch(&path)? else {
            continue;
        };
        if ahead_of_origin(&path, "HEAD")? > 0 {
            continue;
        }
        let tip = git(&path, &["rev-parse", "HEAD"])?;
        if !has_finished_pr(repo, repository, &branch, tip.trim()) {
            continue;
        }
        match linked_worktree_admin(root, repo, &canonical).and_then(|admin| {
            worktrees.preserve_reason(&canonical, seat_reclaim::RemovalRoot::LinkedWorktree(&admin))
        }) {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(error) => {
                // Finished-PR cleanup is optional. Preserve the remaining
                // checkouts and let preparation run its normal reuse checks.
                log::warn!("skipping finished worktree removal: cannot inspect checkout and Git directory: {error:#}");
                break;
            }
        }
        remove_worktree(repo, &path, true)?;
        worktrees.worktree_removed(&path);
        reaped.push(
            path.to_str()
                .map_or_else(|| format!("{path:?}"), str::to_owned),
        );
    }
    Ok(())
}

fn credential(operation: &str) -> Result<()> {
    if operation != "get" {
        return Ok(());
    }
    let repository = std::env::var("LOOM_PRIVATE_REPOSITORY")
        .context("credential request has no repository scope")?;
    let expected = reqwest::Url::parse(&repository)?;
    let mut request = String::new();
    std::io::stdin().take(8192).read_to_string(&mut request)?;
    let host = request.lines().find_map(|line| line.strip_prefix("host="));
    let scheme = request
        .lines()
        .find_map(|line| line.strip_prefix("protocol="));
    let expected_host = match expected.port() {
        Some(port) => format!("{}:{port}", expected.host_str().unwrap_or("")),
        None => expected.host_str().unwrap_or("").to_owned(),
    };
    if scheme != Some("https") || host != Some(expected_host.as_str()) {
        bail!("credential request is outside the configured forge");
    }
    let gh_host = std::env::var("GH_HOST").unwrap_or_else(|_| "github.com".into());
    let github = expected.host_str() == Some(gh_host.as_str());
    let gitea_username = std::env::var("GITEA_USERNAME").ok();
    let username = credential_username(github, gitea_username.as_deref())?;
    let names = if github {
        ["GH_TOKEN", "GITHUB_TOKEN"]
    } else {
        ["GITEA_TOKEN", "FORGE_TOKEN"]
    };
    for name in names {
        if let Ok(token) = std::env::var(name) {
            if !token.is_empty() && !token.chars().any(char::is_control) {
                println!("username={username}\npassword={token}\n");
                return Ok(());
            }
        }
    }
    use crate::gh_invocation::{AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation};
    use crate::proc_exec::ExecError;
    // Through the one `gh` choke point (#9985): stdin is the request, stdout
    // git's answer, stderr discarded — never captured.
    let helper = GhInvocation::new(
        Operation::new("auth.git_credential"),
        AccessIntent::Read,
        GhTarget::None,
        std::time::Duration::ZERO,
    )
    .args(["auth", "git-credential", "get"])
    .credential_helper(request)
    .execute();
    match helper {
        Ok(GhCompletion::Passthrough(status)) if status.success() => Ok(()),
        Err(ExecError::Spawn(e)) => Err(anyhow::Error::new(e).context(
            "forge authentication unavailable; provide an external gh profile or supported token environment",
        )),
        Err(ExecError::Collect(e)) => Err(e.into()),
        Ok(_) => bail!("forge authentication helper failed"),
    }
}

pub(super) fn credential_username(github: bool, gitea_username: Option<&str>) -> Result<&str> {
    let username = if github {
        "x-access-token"
    } else {
        gitea_username
            .filter(|name| !name.is_empty())
            .unwrap_or("x-access-token")
    };
    if username.contains(':') || username.chars().any(char::is_control) {
        bail!("Gitea username must not contain ':' or control characters");
    }
    Ok(username)
}

fn private_metadata(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        bail!("private Git metadata/objects must not contain symlinks");
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            private_metadata(&entry?.path())?;
        }
    }
    Ok(())
}

/// #16056: under plain `cargo test` every test shares one pid, so a probe
/// path keyed on the pid alone is ONE path for every concurrent caller of
/// `prepare()`, and two callers remove each other's probe (`EEXIST`, or a
/// write into a directory the other just deleted). The probe path is unique
/// per call, so concurrent callers on one base never touch the same directory.
#[cfg(test)]
mod temp_probe_tests {
    use super::*;

    #[test]
    fn concurrent_callers_on_one_temp_base_never_share_a_probe_path() {
        const THREADS: usize = 8;
        const ITERATIONS: usize = 200;
        let base = tempfile::tempdir().unwrap();
        let start = std::sync::Barrier::new(THREADS);
        let failures: Vec<String> = std::thread::scope(|s| {
            let workers: Vec<_> = (0..THREADS)
                .map(|_| {
                    s.spawn(|| {
                        let mut first_failure = None;
                        for _ in 0..ITERATIONS {
                            // Every iteration lines the callers up, so each
                            // one overlaps the other seven's probe.
                            start.wait();
                            // Keep looping past a failure: a thread that
                            // returned early would leave the rest waiting on
                            // the barrier forever.
                            if let Err(error) = require_writable_temp(base.path()) {
                                first_failure.get_or_insert_with(|| error.to_string());
                            }
                        }
                        first_failure
                    })
                })
                .collect();
            workers
                .into_iter()
                .filter_map(|worker| worker.join().expect("a probing thread panicked"))
                .collect()
        });
        assert!(
            failures.is_empty(),
            "{THREADS} concurrent callers x {ITERATIONS} probes on one base, {} failed: {}",
            failures.len(),
            failures.join("\n")
        );
        // A successful probe leaves nothing behind in the base.
        let residue: Vec<String> = std::fs::read_dir(base.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(residue, Vec::<String>::new(), "no probe residue is left behind");
    }

    /// The behaviour the unique path must not change: the probe is a private
    /// (0700) directory, and it is gone once its handle is dropped.
    #[test]
    fn the_probe_is_a_private_directory_removed_with_its_handle() {
        let base = tempfile::tempdir().unwrap();
        let probe = temp_probe(base.path()).unwrap();
        let path = probe.path().to_path_buf();
        assert!(path.starts_with(base.path()) && path.is_dir(), "{}", path.display());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "the probe directory is private");
        drop(probe);
        assert!(!path.exists(), "the probe is removed afterwards");
    }
}

#[cfg(test)]
mod git_failure_cause_tests {
    use super::*;

    #[test]
    fn push_refusals_report_only_fixed_causes() {
        for (diagnostic, expected) in [
            (" ! [rejected]        b -> b (non-fast-forward)", "non-fast-forward"),
            (" ! [rejected]        b -> b (fetch first)", "non-fast-forward"),
            ("remote: error: GH006: Protected branch update failed for refs/heads/b.", "protected branch"),
            ("remote: error: GH013: Repository rule violations found for refs/heads/b.", "repository ruleset declined"),
            ("fatal: Authentication failed for 'https://example.invalid/'", "authentication failed"),
            ("fatal: unable to access 'https://example.invalid/': The requested URL returned error: 403", "access forbidden (HTTP 403)"),
            ("fatal: repository 'https://example.invalid/' not found", "repository not found"),
            (" ! [remote rejected] b -> b (pre-receive hook declined)", "remote rejected push"),
            (" ! [rejected]        b -> b (already exists)", "push rejected"),
            ("fatal: could not resolve host example.invalid", "unrecognized push failure"),
        ] {
            let stderr = format!("To https://x:ghs_FAKE_TOKEN@example.invalid/r\n{diagnostic}\nerror: failed to push some refs\n");
            assert_eq!(git_failure_cause("push", stderr.as_bytes()), Some(expected), "{diagnostic}");
        }
    }

    #[test]
    fn helper_failures_take_precedence_and_remain_visible_on_reads() {
        let stderr = b"Error: forge authentication helper failed\nfatal: could not read Username for 'https://github.com'\n";
        assert_eq!(git_failure_cause("fetch", stderr), Some("forge authentication helper failed"));
        let missing = b"Error: forge authentication unavailable; provide an external gh profile";
        assert_eq!(git_failure_cause("push", missing), Some("forge authentication unavailable"));
        assert_eq!(
            git_failure_cause(
                "fetch",
                b"fatal: Authentication failed for 'https://x:ghs_FAKE_TOKEN@example.invalid/'"
            ),
            None
        );
    }
}

/// #15397: the capabilities report is read-only JSON a host parses with
/// serde, so its shape is pinned here — including that it is NOT part of
/// `bundle::Report` (whose `deny_unknown_fields` an older host would reject).
#[cfg(test)]
mod capabilities_tests {
    use super::*;

    #[test]
    fn the_report_names_sealed_trust_and_the_control_version_is_unchanged() {
        let report = serde_json::to_value(capabilities()).unwrap();
        assert_eq!(report, serde_json::json!({"sealed_trust": true}));
        // The compatibility contract of the probe: the report is a NEW
        // endpoint, not a field on the existing control report.
        let control: serde_json::Value = serde_json::to_value(bundle::Report {
            protocol: bundle::CONTROL_PROTOCOL.into(),
            control_version: bundle::CONTROL_VERSION,
            status: bundle::Status::Ready,
            codex_cli: "codex 0.146.0".into(),
            identity: "a".repeat(64),
            profile: Default::default(),
            managed: true,
        })
        .unwrap();
        assert_eq!(control["control_version"], 2);
        assert!(control.get("sealed_trust").is_none());
        // And the shape an older host's strict parser accepts stays intact.
        assert!(serde_json::from_str::<bundle::Report>(&control.to_string()).is_ok());
    }
}
