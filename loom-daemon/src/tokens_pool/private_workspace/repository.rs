use super::git_relay::RelayRead;
use super::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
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
    /// Replace the running job's GitHub token with the one in this process's
    /// environment (#17933). Host-driven; refused once the job has ended.
    RenewToken {
        #[arg(long)]
        dir: PathBuf,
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
    /// `config get champion.standingAuthorizations` answers with the set the
    /// dispatching host passed, never the clone's own tiers (#17695), so a
    /// host may run Champion on this image.
    dispatched_standing_auth: bool,
    /// Recovery validates the live origin and the effective publish destination.
    checked_branch_recovery: bool,
    /// A running job's GitHub token can be renewed (#17933): this binary has
    /// `renew-token`, and its `gh` front and credential helper use the result.
    job_token_renewal: bool,
}

/// This binary's own capabilities. Nothing here probes the environment:
/// the answer is a property of the code the container is already running.
fn capabilities() -> Capabilities {
    Capabilities {
        sealed_trust: true,
        dispatched_standing_auth: true,
        checked_branch_recovery: true,
        job_token_renewal: true,
    }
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
                    Ok(outcome) => println!(
                        "{}",
                        json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                               "outcome": outcome})
                    ),
                    Err(error) => println!(
                        "{}",
                        json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                               "error": error.to_string()})
                    ),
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
            Self::SeatReclaim(args) => {
                let lookup = seat_reclaim::github_pr_at_head;
                let by_number = seat_reclaim::github_pr_by_number;
                match seat_reclaim::seat_reclaim(
                    Path::new(ROOT),
                    &args,
                    &lookup,
                    &by_number,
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
            Self::RenewToken { dir } => job_token::receive(&dir)?,
            Self::Credential { operation } => credential(&operation)?,
        }
        Ok(())
    }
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

fn worktree_removal_cause(stderr: &[u8]) -> Option<&'static str> {
    for line in String::from_utf8_lossy(stderr).lines() {
        if line == "fatal: working trees containing submodules cannot be moved or removed" {
            return Some("initialized submodule");
        }
        if line.ends_with(" contains modified or untracked files, use --force to delete it") {
            return Some("modified or untracked files");
        }
        if line.starts_with("fatal: cannot remove a locked working tree") {
            return Some("worktree locked");
        }
    }
    None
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
    let mut command = git_command(root, args);
    for (name, value) in add {
        command.env(name, value);
    }
    for name in strip {
        command.env_remove(name);
    }
    git_output(&mut command, args)
}

/// Git on `root`, with none of this process's own `GIT_*` variables (#17694).
/// Any of them can point Git at another repository, tree, index or object
/// store, or set configuration that hides files, and the seat pass deletes a
/// clone Git reports as clean. None is kept: the forwarded commit identity is
/// for commits, and no caller here makes one. A caller that needs a `GIT_*`
/// variable sets it on the returned command.
fn git_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!loom-daemon private-workspace credential",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    command
}

fn git_output(command: &mut Command, args: &[&str]) -> Result<String> {
    let subcommand = match args {
        ["-c", _, subcommand @ ..] => subcommand,
        _ => args,
    };
    let operation = subcommand.first().copied().unwrap_or("operation");
    let removing_worktree = subcommand.starts_with(&["worktree", "remove"]);
    if operation == "push" || removing_worktree {
        command.env("LC_ALL", "C");
    }
    let result = command.output().context("start workspace Git operation")?;
    if !result.status.success() {
        // Neither URLs nor Git's stderr are emitted: a configured helper may
        // include a secret in its own diagnostic. Preserve the clone in place.
        let cause = if removing_worktree {
            worktree_removal_cause(&result.stderr)
        } else {
            git_failure_cause(operation, &result.stderr)
        };
        let cause = cause
            .map(|cause| format!(", cause: {cause}"))
            .unwrap_or_default();
        bail!(
            "workspace Git {operation} failed ({}{cause}); work is retained for recovery",
            result.status
        );
    }
    String::from_utf8(result.stdout).context("workspace Git returned invalid text")
}

pub(super) fn origin_matches(repo: &Path, expected: &str) -> Result<bool> {
    Ok(git(repo, &["remote", "get-url", "origin"])?.trim() == expected)
}

/// `repo` is a canonical path holding its own `.git` directory, with no
/// symlink at the root, at `.git` or anywhere in the Git metadata.
fn verify_real_clone(repo: &Path) -> Result<()> {
    if !repo.join(".git").is_dir()
        || repo.canonicalize()? != repo
        || repo.join(".git").canonicalize()? != repo.join(".git")
    {
        bail!("workspace must own a real clone and private Git objects, without symlinks");
    }
    private_metadata(&repo.join(".git"))
}

/// An identity record as `recover` reads it. A decoding failure is fixed text:
/// serde's own message quotes the value it rejected (#17868).
fn recover_identity(bytes: &[u8], clone: &Path) -> Result<Identity> {
    serde_json::from_slice(bytes).map_err(|_| {
        anyhow::anyhow!(
            "{}: invalid private clone identity; preserve state for operator recovery",
            clone.display()
        )
    })
}

/// Whether Git, run in the canonical path `checkout`, works on that
/// directory. `core.worktree` can name another one, and `git status` then
/// answers for that one (#17693). Git exits 0 even when the last component
/// of the path it prints does not exist, which is not `checkout` either.
pub(super) fn resolves_to_itself(checkout: &Path) -> Result<bool> {
    let top = git(checkout, &["rev-parse", "--show-toplevel"])?;
    let top = Path::new(top.strip_suffix('\n').unwrap_or(&top));
    Ok(top.canonicalize().is_ok_and(|top| top == checkout))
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
    /// This call made a borrowing clone self-owned because its bind was
    /// absent (#17459).
    pub(super) recovered: bool,
}

#[derive(Debug)]
pub(super) struct PrepareFailure {
    error: anyhow::Error,
    pub(super) reaped: Vec<String>,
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
            "recovered": outcome.recovered,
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
        Ok((revision, recovered)) => Ok(PrepareOutcome {
            revision,
            reaped,
            recovered,
        }),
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
) -> Result<(String, bool)> {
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
    verify_real_clone(&repo)?;
    // A clone borrowing its own canonical mirror while the host bound none
    // (#17459) is made self-owned below instead of refused for good; every
    // other alternate keeps its refusal.
    let unbound = if borrow.is_none() {
        unbound_borrower(&repo, mirror_alternate(&args.repository).as_deref())?
    } else {
        false
    };
    if !unbound {
        verify_alternates(&repo, borrow.as_deref())?;
    }
    if !resolves_to_itself(&repo)? {
        bail!("workspace clone is not its own independent Git root");
    }
    if !origin_matches(&repo, &args.repository)? {
        bail!("private clone origin changed; preserve work and restore its verified identity");
    }
    // A fresh clone borrows from its mirror: normalize the alternate git
    // wrote (or establish it), then shed the local copies. An existing clone
    // migrates in place through the same idempotent step, keeping every ref,
    // the index, linked worktrees and unpublished commits (#14680).
    let mut recovered = false;
    if let Some(objects) = borrow {
        borrow_published(&repo, &objects, fresh_clone)?;
    } else if unbound {
        let staging = root
            .join("work")
            .join(format!(".recovering-{}", args.slug.as_deref().unwrap_or("repo")));
        recover_unbound_borrower(&root, &repo, &staging, &args.repository, &args.account, relay)?;
        recovered = true;
    }
    git_relay::git_read(&repo, &["fetch", "--prune", "origin"], relay, &args.repository)?;
    restore_evicted_tree(&repo)?;
    let mut origin = LiveOrigin::new(&repo, &args.repository, relay);
    reap_finished_worktrees(&root, &args.container_id, &mut origin, has_finished_pr, reaped)?;
    clean_worktrees(&root, &repo, &args.account, &args.container_id)?;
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
            // A checkout whose directory is gone cannot be entered to name
            // the commit from inside it (#17940): its registration is put on
            // a branch from the clone, and kept (see [`gone_head_cure`]).
            let cure = if confirmed_missing(Path::new(&head.path)) {
                gone_head_cure(&repo, &args.container_id, &args.account, head)?
            } else {
                "name it with a branch (git switch -c NAME) in that checkout".to_owned()
            };
            detail.push_str(&format!(
                "\n  {} at {} ({} unpushed): {cure}",
                head.path, short, head.ahead
            ));
        }
        let mut message = format!(
            "private work is stranded on a detached HEAD and would be lost by re-preparation{detail}; \
             do this before reuse (nothing was reset)"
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
            // A registration whose directory is gone (#17940) still holds
            // the branch for Git. Nothing in it can be read or lost, and the
            // switch never moves the branch, so Git's check is waived when
            // such records are all that reserve it.
            let mut switch = vec!["switch"];
            if gone_worktree_on(&repo, branch)?.is_some() {
                switch.push("--ignore-other-worktrees");
            }
            switch.push(branch);
            git(&repo, &switch)?;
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
    Ok((revision, recovered))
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
/// canonical mirror path. Preparation first recovers the one recoverable
/// shape — exactly that canonical path with no bind ([`unbound_borrower`],
/// #17459) — so the refusal here never meets it.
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
pub(super) const MIRROR_MIGRATED: &str = ".git/objects/info/loom-migrated";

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

// ---------------------------------------------------------------------------
// A borrowing clone whose mirror bind is absent (#17459).
// ---------------------------------------------------------------------------

/// The refusal every unrecoverable case shares, so a step's log can name it.
pub(super) const UNBOUND_BORROWER: &str =
    "private clone borrows its origin mirror but this session carries no bind for it";

const RECOVERY_OWNER: &str = "loom-recovery";
const RECOVERY_ORIGIN: &str = "origin.git";
const RECOVERY_LOCAL_OBJECTS: &str = "local-objects";
const RECOVERY_REFS: &str = "refs.git";
const RECOVERY_REF_LOCK: &str = "ref-lock";
const RECOVERY_TMP_PREFIX: &str = "loom-recovering-";
const ORIGIN_TRACKING: &str = "refs/remotes/origin/";
const STANDARD_ORIGIN_FETCH: &str = "+refs/heads/*:refs/remotes/origin/*";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecoveryStep {
    Staging,
    Staged,
    Proven,
    #[cfg(test)]
    RefGitKilled,
    Copied,
    UpdatedRefs,
}

#[cfg(test)]
thread_local! {
    static RECOVERY_STOP: std::cell::Cell<Option<RecoveryStep>> =
        const { std::cell::Cell::new(None) };
}

/// Stop at a durable boundary without cleanup, as if the worker were killed.
#[cfg(test)]
pub(super) fn stop_recovery_after(step: Option<RecoveryStep>) {
    RECOVERY_STOP.with(|stop| stop.set(step));
}

fn checkpoint(_step: RecoveryStep) -> Result<()> {
    #[cfg(test)]
    if RECOVERY_STOP.with(|stop| stop.get()) == Some(_step) {
        RECOVERY_STOP.with(|stop| stop.set(None));
        bail!("recovery interrupted after {_step:?}");
    }
    Ok(())
}

fn unbound_borrower(repo: &Path, canonical: Option<&str>) -> Result<bool> {
    let Some(canonical) = canonical else {
        return Ok(false);
    };
    let alternate = repo.join(".git/objects/info/alternates");
    match std::fs::symlink_metadata(&alternate) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_file() => return Ok(false),
        Ok(_) => {}
    }
    let content = std::fs::read_to_string(alternate)?;
    Ok(content.strip_suffix('\n').unwrap_or(&content) == canonical)
}

/// Validate a deterministic scratch directory, then establish ownership before
/// the clone creates any payload. A kill after mkdir can leave an empty
/// directory, and a kill during cleanup leaves the marker until the payload
/// is gone. Paths used by other work stay outside this directory.
fn open_recovery_staging(staging: &Path, git_dir: &Path) -> Result<()> {
    let work = staging.parent().context("recovery has no work directory")?;
    for path in [work, staging] {
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !path.symlink_metadata()?.is_dir() {
                    bail!("recovery path {} must be a real directory", path.display());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    let marker = staging.join(RECOVERY_OWNER);
    match marker.symlink_metadata() {
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::read_dir(staging)?.next().is_some() {
                bail!(
                    "unrecognized directory where the recovery staging clone belongs ({})",
                    staging.display()
                );
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(marker)?;
        }
        Err(error) => return Err(error.into()),
        Ok(_) => bail!("unrecognized recovery owner marker at {}", marker.display()),
    }
    clear_recovery_payload(staging, git_dir)
}

fn clear_recovery_payload(staging: &Path, git_dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(staging)? {
        let entry = entry?;
        let recognized = match entry.file_name().to_str() {
            Some(RECOVERY_OWNER | RECOVERY_REF_LOCK) => entry.file_type()?.is_file(),
            Some(RECOVERY_ORIGIN | RECOVERY_LOCAL_OBJECTS | RECOVERY_REFS) => {
                entry.file_type()?.is_dir()
            }
            _ => false,
        };
        if !recognized {
            bail!("unrecognized recovery staging entry at {}", entry.path().display());
        }
    }
    release_recovery_locks(staging, git_dir)?;
    for child in [RECOVERY_ORIGIN, RECOVERY_LOCAL_OBJECTS, RECOVERY_REFS] {
        match std::fs::remove_dir_all(staging.join(child)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn close_recovery_staging(staging: &Path, git_dir: &Path) -> Result<()> {
    clear_recovery_payload(staging, git_dir)?;
    std::fs::remove_file(staging.join(RECOVERY_OWNER))?;
    std::fs::remove_dir(staging)?;
    Ok(())
}

/// Prove connectivity against an isolated view of the clone's own objects
/// plus the verified origin snapshot. At that point it is safe to install
/// those objects, reconcile tracking refs, and remove the alternate, in that
/// order. The alternate stays live until the last step, including on a retry
/// after an interrupted clone, proof, copy, or ref transaction.
fn recover_unbound_borrower(
    root: &Path,
    repo: &Path,
    staging: &Path,
    repository: &str,
    account: &str,
    relay: Option<&RelayRead>,
) -> Result<()> {
    let refused = |detail: String| {
        anyhow::anyhow!(
            "{UNBOUND_BORROWER}: {detail}; recreate the seat with its mirror bind \
             (accounts.session.objectMirrors on and this repository's mirror present on the host) \
             to keep borrowing. If origin no longer serves the required objects, use \
             `loom-daemon accounts session attach {account}` to inspect the local work before \
             dropping any refs or replacing the clone; list missing objects with \
             `git fsck --connectivity-only` and inspect the named Git metadata entry"
        )
    };
    let git_dir = repo.join(".git");
    open_recovery_staging(staging, &git_dir).map_err(|error| refused(error.to_string()))?;
    checkpoint(RecoveryStep::Staging)?;

    let origin = staging.join(RECOVERY_ORIGIN);
    let staged_objects = origin.join("objects");
    let live_objects = git_dir.join("objects");
    if let Err(error) = git_relay::git_read(
        staging,
        &[
            "clone",
            "--mirror",
            "--no-local",
            "--",
            repository,
            RECOVERY_ORIGIN,
        ],
        relay,
        repository,
    ) {
        close_recovery_staging(staging, &git_dir)?;
        return Err(refused(format!("its objects could not be staged from origin ({error})")));
    }
    checkpoint(RecoveryStep::Staged)?;

    let proof = (|| {
        add_local_object_view(staging, &staged_objects, &live_objects)?;
        let (mut roots, changes) = recovery_refs(repo, &origin)?;
        stash_roots(repo, &mut roots)?;
        prove_connected(root, repo, &staged_objects, &roots, &changes)?;
        Ok::<_, anyhow::Error>(changes)
    })();
    let changes = match proof {
        Ok(changes) => changes,
        Err(error) => {
            close_recovery_staging(staging, &git_dir)?;
            return Err(refused(format!(
                "could not prove local work connects using origin's objects ({error})"
            )));
        }
    };
    checkpoint(RecoveryStep::Proven)?;

    install_recovery(repo, &git_dir, staging, &staged_objects, &changes)
        .map_err(|error| refused(error.to_string()))?;
    checkpoint(RecoveryStep::UpdatedRefs)?;

    close_recovery_staging(staging, &git_dir)?;
    let info = live_objects.join("info");
    match std::fs::remove_file(repo.join(MIRROR_MIGRATED)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::remove_file(info.join("alternates"))?;
    Ok(())
}

/// Expose only the real local pack and loose-object directories to the
/// scratch Git process. In particular, the live objects/info/alternates
/// never enters this view, even if its target is actually readable.
fn add_local_object_view(staging: &Path, staged: &Path, live: &Path) -> Result<()> {
    let local = staging.join(RECOVERY_LOCAL_OBJECTS);
    std::fs::create_dir(&local)?;
    for entry in std::fs::read_dir(live)? {
        let entry = entry?;
        let name = entry.file_name();
        if (name == "pack" || loose_object_dir(&name.to_string_lossy()))
            && entry.file_type()?.is_dir()
        {
            std::os::unix::fs::symlink(entry.path(), local.join(name))?;
        }
    }
    let mut alternate = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged.join("info/alternates"))?;
    writeln!(alternate, "../../{RECOVERY_LOCAL_OBJECTS}")?;
    Ok(())
}

fn loose_object_dir(name: &str) -> bool {
    name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

struct TrackingChange {
    name: String,
    old: String,
    new: Option<String>,
}

/// Keep local refs as proof roots, but substitute the snapshot's branch tips
/// for origin's standard tracking refs, just as a fetch with pruning would.
fn recovery_refs(repo: &Path, origin: &Path) -> Result<(BTreeSet<String>, Vec<TrackingChange>)> {
    let staged = git(
        origin,
        &[
            "for-each-ref",
            "--format=%(refname:strip=2) %(objectname)",
            "refs/heads/",
        ],
    )?;
    let served: BTreeMap<_, _> = staged
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut roots: BTreeSet<String> = served.values().map(|oid| (*oid).to_owned()).collect();
    let mut changes = Vec::new();
    let standard =
        git(repo, &["config", "--get-all", "remote.origin.fetch"])?.trim() == STANDARD_ORIGIN_FETCH;
    let refs = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(objectname)%09%(symref)",
        ],
    )?;
    for line in refs.lines() {
        let mut fields = line.splitn(3, '\t');
        let name = fields.next().context("missing proof ref name")?;
        let oid = fields.next().context("missing proof ref object")?;
        let symref = fields.next().context("missing proof symref target")?;
        if standard && name == "refs/remotes/origin/HEAD" && symref.starts_with(ORIGIN_TRACKING) {
            continue;
        }
        if let Some(branch) = name
            .strip_prefix(ORIGIN_TRACKING)
            .filter(|_| standard && symref.is_empty())
        {
            let new = served.get(branch).copied();
            if new != Some(oid) {
                changes.push(TrackingChange {
                    name: name.into(),
                    old: oid.into(),
                    new: new.map(str::to_owned),
                });
            }
        } else {
            roots.insert(oid.into());
        }
    }
    Ok((roots, changes))
}

/// Reserve the live files using Git's lock names, with hard links that let a
/// retry identify exactly the locks owned by an interrupted recovery. Git's
/// subprocess only writes to scratch, where its own locks can be discarded
/// even if it is killed in the middle of preparing the transaction.
fn reserve_recovery_refs(staging: &Path, git_dir: &Path, changes: &[TrackingChange]) -> Result<()> {
    let anchor = staging.join(RECOVERY_REF_LOCK);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&anchor)?;
    for relative in
        std::iter::once("packed-refs").chain(changes.iter().map(|change| change.name.as_str()))
    {
        let lock = git_dir.join(format!("{relative}.lock"));
        std::fs::create_dir_all(lock.parent().context("ref lock has no parent")?)?;
        std::fs::hard_link(&anchor, lock)?;
    }
    Ok(())
}

fn release_recovery_locks(staging: &Path, git_dir: &Path) -> Result<()> {
    fn remove_owned_lock(path: &Path, anchor: &std::fs::Metadata) -> std::io::Result<()> {
        match path.symlink_metadata() {
            Ok(meta)
                if meta.is_file() && meta.dev() == anchor.dev() && meta.ino() == anchor.ino() =>
            {
                std::fs::remove_file(path)
            }
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn release_tracking_locks(dir: &Path, anchor: &std::fs::Metadata) -> std::io::Result<()> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                release_tracking_locks(&entry.path(), anchor)?;
            } else if entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                remove_owned_lock(&entry.path(), anchor)?;
            }
        }
        Ok(())
    }

    let path = staging.join(RECOVERY_REF_LOCK);
    let anchor = match path.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.len() == 0 => meta,
        Ok(_) => bail!("invalid recovery ref lock anchor"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    remove_owned_lock(&git_dir.join("packed-refs.lock"), &anchor)?;
    release_tracking_locks(&git_dir.join(ORIGIN_TRACKING), &anchor)?;
    std::fs::remove_file(path)?;
    Ok(())
}

fn install_recovery(
    repo: &Path,
    git_dir: &Path,
    staging: &Path,
    staged_objects: &Path,
    changes: &[TrackingChange],
) -> Result<()> {
    let install_objects = || {
        copy_origin_objects(staged_objects, &git_dir.join("objects"))
            .context("could not install origin's proven objects")?;
        checkpoint(RecoveryStep::Copied)
    };
    if changes.is_empty() {
        return install_objects();
    }

    let result: Result<()> = (|| {
        reserve_recovery_refs(staging, git_dir, changes)
            .context("could not reconcile origin tracking refs")?;
        let refs = stage_tracking_refs(repo, git_dir, staging, staged_objects, changes)?;
        install_objects()?;
        // All expected tips were checked under the live reservations.
        // Publish each file by rename, keeping the reservations until the
        // last write. On interruption the alternate is still present and
        // the next proof computes a fresh transaction from the current refs.
        for change in changes {
            let log = Path::new("logs").join(&change.name);
            publish_ref_file(&refs.join(&log), &git_dir.join(&log))?;
        }
        publish_ref_file(&refs.join("packed-refs"), &git_dir.join("packed-refs"))?;
        for change in changes {
            publish_ref_file(&refs.join(&change.name), &git_dir.join(&change.name))?;
        }
        Ok(())
    })();
    let released = release_recovery_locks(staging, git_dir);
    result?;
    released
}

fn stage_tracking_refs(
    repo: &Path,
    git_dir: &Path,
    staging: &Path,
    objects: &Path,
    changes: &[TrackingChange],
) -> Result<PathBuf> {
    let format = git(
        repo,
        &[
            "config",
            "--default",
            "files",
            "--get",
            "extensions.refStorage",
        ],
    )?;
    if format.trim() != "files" {
        bail!("recovery cannot reconcile origin tracking refs with this Git ref storage format");
    }
    let hash = git(repo, &["rev-parse", "--show-object-format"])?;
    let refs = staging.join(RECOVERY_REFS);
    git(
        staging,
        &[
            "init",
            "--bare",
            "--template=",
            &format!("--object-format={}", hash.trim()),
            RECOVERY_REFS,
        ],
    )?;

    let snapshot = |relative: &Path| -> Result<()> {
        let from = git_dir.join(relative);
        if from.try_exists()? {
            let to = refs.join(relative);
            std::fs::create_dir_all(to.parent().context("ref snapshot has no parent")?)?;
            std::fs::copy(from, to)?;
        }
        Ok(())
    };
    snapshot(Path::new("packed-refs"))?;
    for change in changes {
        snapshot(Path::new(&change.name))?;
    }
    // A changed origin tracking ref is a replacement. Do not carry its
    // obsolete reflog into the replacement or append an entry for the old
    // tip, which might exist only in the alternate being detached.
    let mut child = git_command(
        &refs,
        &[
            "-c",
            "core.logAllRefUpdates=false",
            "update-ref",
            "--no-deref",
            "--stdin",
        ],
    )
    .env("GIT_OBJECT_DIRECTORY", objects)
    .env("GIT_NO_REPLACE_OBJECTS", "1")
    .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .context("start origin tracking ref transaction")?;
    let mut input = child.stdin.take().expect("piped update-ref input");
    let mut output = BufReader::new(child.stdout.take().expect("piped update-ref output"));
    let result = (|| {
        writeln!(input, "start")?;
        for change in changes {
            if let Some(new) = &change.new {
                writeln!(input, "update {} {new} {}", change.name, change.old)?;
            } else {
                writeln!(input, "delete {} {}", change.name, change.old)?;
            }
        }
        writeln!(input, "prepare")?;
        let mut response = String::new();
        output.read_line(&mut response)?;
        output.read_line(&mut response)?;
        if response != "start: ok\nprepare: ok\n" {
            bail!("could not reconcile origin tracking refs");
        }
        #[cfg(test)]
        if checkpoint(RecoveryStep::RefGitKilled).is_err() {
            child.kill()?;
            bail!("interrupted after killing the prepared Git ref transaction");
        }
        writeln!(input, "commit")?;
        response.clear();
        output.read_line(&mut response)?;
        if response != "commit: ok\n" {
            bail!("could not commit origin tracking refs");
        }
        Ok(())
    })();
    drop(input);
    let status = child
        .wait()
        .context("wait for origin tracking ref transaction")?;
    result?;
    if !status.success() {
        bail!("origin tracking ref transaction exited with {status}");
    }
    Ok(refs)
}

fn publish_ref_file(staged: &Path, live: &Path) -> Result<()> {
    if staged.try_exists()? {
        std::fs::create_dir_all(live.parent().context("ref file has no parent")?)?;
        std::fs::rename(staged, live)?;
    } else {
        match std::fs::remove_file(live) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Resolve each numbered stash directly through Git's ref backend. A reflog
/// walk (including git stash list) silently omits entries with missing
/// objects, precisely the case recovery needs to catch.
fn stash_roots(repo: &Path, roots: &mut BTreeSet<String>) -> Result<()> {
    let status = git_command(repo, &["reflog", "exists", "refs/stash"])
        .output()?
        .status;
    match status.code() {
        Some(1) => return Ok(()),
        Some(0) => {}
        _ => bail!("could not check the stash reflog"),
    }
    // The entry count comes from the reflog file itself, not from parsing a
    // Git error message whose wording differs between Git versions.
    let log = git(
        repo,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "logs/refs/stash",
        ],
    )?;
    let entries = std::fs::read(log.trim())
        .context("read the stash reflog")?
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .count();
    for index in 0..entries {
        let selector = format!("refs/stash@{{{index}}}");
        let output = git_command(repo, &["rev-parse", "--verify", &selector]).output()?;
        if !output.status.success() {
            bail!("could not read saved stash entry {index}");
        }
        roots.insert(String::from_utf8(output.stdout)?.trim().into());
    }
    Ok(())
}

/// Entries of a Git administration directory that name no work: the files
/// `gitrepository-layout` documents as ref-free and Git's own directories
/// other than operation state and the reflogs. Everything else at the root
/// of a `GIT_DIR` is read as a root-level ref (#17513): `git update-ref`
/// files any `SAVED_HEAD` there, and `for-each-ref` lists none of them.
/// `FETCH_HEAD` is here with them: it records what the remote served at the
/// last fetch and the next fetch rewrites it. Git's lock files (`*.lock`)
/// and a split index's `sharedindex.*` are ref-free and skipped too.
const PLAIN_ADMIN_ENTRIES: &[&str] = &[
    "HEAD",
    "FETCH_HEAD",
    "commondir",
    "gitdir",
    "index",
    "locked",
    "config",
    "config.worktree",
    "description",
    "packed-refs",
    "shallow",
    "gc.pid",
    "gc.log",
    "fsmonitor--daemon",
    "fsmonitor--daemon.ipc",
    "COMMIT_EDITMSG",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_RR",
    "SQUASH_MSG",
    "TAG_EDITMSG",
    "EDIT_DESCRIPTION",
    "NOTES_EDITMSG",
    "BISECT_LOG",
    "BISECT_NAMES",
    "BISECT_TERMS",
    "BISECT_ANCESTORS_OK",
    "branches",
    "filter",
    "hooks",
    "info",
    "lfs",
    "objects",
    "refs",
    "rr-cache",
    "worktrees",
];

/// Per-worktree state of an unfinished Git operation: read whole or not at
/// all, never piecewise.
const OPERATION_STATE: [&str; 4] = ["rebase-apply", "rebase-merge", "sequencer", "BISECT_START"];

/// A root-level ref holds one object ID per line (`MERGE_HEAD` names each
/// parent); a reflog line is ~150 bytes. An entry beyond its bound is
/// refused, not read.
const ROOT_REF_READ_LIMIT: u64 = 1024 * 1024;
const REFLOG_READ_LIMIT: u64 = 16 * 1024 * 1024;
/// How much of an entry's name a reason carries.
const ADMIN_ENTRY_NAME_LIMIT: usize = 64;

/// Why one administration directory could not be read as naming only
/// published work, before any object was examined (#17513).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AdminBlock {
    /// An unfinished Git operation's state, by name.
    Operation(&'static str),
    /// A root entry that could name work and could not be classified or
    /// read: its bounded name and what is wrong with it.
    Entry { name: String, reason: &'static str },
}

/// What one Git administration directory names outside `refs/` (#17513): its
/// root-level refs — `ORIG_HEAD`, a `SAVED_HEAD` some tool made with
/// `update-ref`, Git's own operation files — and the entries of its
/// reflogs. `for-each-ref` lists none of these, so without this read a
/// commit named only here is invisible to a preservation decision, and
/// removing the directory takes the last name of a draft with it.
#[derive(Debug, Default)]
struct AdminRoots {
    /// Set when the scan stopped at an entry it could not classify: nothing
    /// was concluded about the entries after it.
    blocked: Option<AdminBlock>,
    /// Each root-level ref, by entry name, and the objects it names.
    refs: BTreeMap<OsString, AdminRef>,
    /// Every object named by a reflog that recovery has not scheduled for
    /// replacement. Removal checks read all reflogs in the directory.
    reflog: BTreeSet<String>,
}

#[derive(Debug, Default)]
struct AdminRef {
    objects: Vec<String>,
    /// The final target of a root symref, for detecting a recovery that
    /// would move or delete an independently saved name.
    symbolic_target: Option<String>,
}

/// Work that one administration directory names and neither the checkout's
/// own HEAD nor the recorded origin's live advertisement reaches (#17513).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RootWork {
    /// An entry that could name work could not be classified or read.
    Blocked(AdminBlock),
    /// The recorded origin did not answer, so publication cannot be proven.
    OriginUnreadable,
    /// A root-level ref, by entry name.
    Reference(String),
    /// A reflog entry.
    Reflog,
}

fn is_plain_entry(name: &str) -> bool {
    PLAIN_ADMIN_ENTRIES.contains(&name)
        || name.starts_with("sharedindex.")
        || name.ends_with(".lock")
}

fn bounded_entry_name(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    match name.char_indices().nth(ADMIN_ENTRY_NAME_LIMIT) {
        Some((cut, _)) => format!("{}…", &name[..cut]),
        None => name.into_owned(),
    }
}

fn is_object_id(token: &[u8]) -> bool {
    matches!(token.len(), 40 | 64) && token.iter().all(u8::is_ascii_hexdigit)
}

fn is_null_object_id(token: &[u8]) -> bool {
    token.iter().all(|&byte| byte == b'0')
}

/// Read at most `limit` bytes of a regular file, through no symlink or FIFO.
fn read_admin_prefix(path: &Path, limit: u64) -> Result<Vec<u8>, &'static str> {
    let kind = std::fs::symlink_metadata(path)
        .map_err(|_| "unreadable")?
        .file_type();
    if kind.is_symlink() {
        return Err("a symbolic link");
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "unreadable")?;
    if !file.metadata().map_err(|_| "unreadable")?.is_file() {
        return Err("not a regular file");
    }
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| "unreadable")?;
    Ok(bytes)
}

fn read_admin_file(path: &Path, limit: u64) -> Result<Vec<u8>, &'static str> {
    let bytes = read_admin_prefix(path, limit + 1)?;
    if bytes.len() as u64 > limit {
        return Err("too large");
    }
    Ok(bytes)
}

/// The objects a root-level ref names: one object ID per line, as
/// `ORIG_HEAD` and `MERGE_HEAD` hold them, whatever follows the ID on a
/// line ignored. Resolve a symbolic ref through Git's ref backend, including
/// packed refs and chains of symrefs, in the checkout that owns the name.
fn read_root_ref(worktree: &Path, path: &Path, name: &OsStr) -> Result<AdminRef, &'static str> {
    let bytes = read_admin_file(path, ROOT_REF_READ_LIMIT)?;
    if let Some(target) = bytes.trim_ascii().strip_prefix(b"ref:") {
        if !target.trim_ascii_start().starts_with(b"refs/") {
            return Err("a symbolic ref to another root-level name");
        }
        let unreadable = "an unresolved symbolic ref";
        let name = name.to_str().ok_or(unreadable)?;
        let target = git(worktree, &["symbolic-ref", "--", name]).map_err(|_| unreadable)?;
        let target = target.trim_end_matches('\n');
        if !target.starts_with("refs/") {
            return Err(unreadable);
        }
        let oid = git(worktree, &["rev-parse", "--verify", "--end-of-options", target])
            .map_err(|_| unreadable)?;
        let oid = oid.trim_end_matches('\n');
        if !is_object_id(oid.as_bytes()) || is_null_object_id(oid.as_bytes()) {
            return Err(unreadable);
        }
        return Ok(AdminRef {
            objects: vec![oid.to_owned()],
            symbolic_target: Some(target.to_owned()),
        });
    }
    let mut reference = AdminRef::default();
    for line in bytes.split(|&byte| byte == b'\n') {
        let mut tokens = line
            .split(|&byte| byte == b' ' || byte == b'\t')
            .filter(|token| !token.is_empty());
        let Some(first) = tokens.next() else {
            continue;
        };
        if !is_object_id(first) {
            return Err("no object name in it");
        }
        if !is_null_object_id(first) {
            reference
                .objects
                .push(String::from_utf8_lossy(first).into_owned());
        }
    }
    Ok(reference)
}

/// Every object the reflogs under `logs` name, read as bytes since a stash
/// message may hold any byte. `relative` is the ref the log belongs to,
/// from `logs/` down, so only logs the recovery transaction will replace
/// can be omitted from the proof.
fn reflog_roots(
    logs: &Path,
    relative: &Path,
    replaced_logs: &BTreeSet<&Path>,
    roots: &mut AdminRoots,
) -> std::io::Result<()> {
    fn blocked(roots: &mut AdminRoots, name: &OsStr, reason: &'static str) {
        roots.blocked = Some(AdminBlock::Entry {
            name: bounded_entry_name(name),
            reason,
        });
    }
    if !std::fs::symlink_metadata(logs)?.file_type().is_dir() {
        blocked(roots, logs.file_name().unwrap_or_default(), "not a directory");
        return Ok(());
    }
    for entry in std::fs::read_dir(logs)? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            reflog_roots(&entry.path(), &path, replaced_logs, roots)?;
            if roots.blocked.is_some() {
                return Ok(());
            }
            continue;
        }
        if replaced_logs.contains(path.as_path()) {
            continue;
        }
        let bytes = match read_admin_file(&entry.path(), REFLOG_READ_LIMIT) {
            Ok(bytes) => bytes,
            Err(reason) => {
                blocked(roots, &entry.file_name(), reason);
                return Ok(());
            }
        };
        for line in bytes.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let mut tokens = line.split(|&byte| byte == b' ');
            match (tokens.next(), tokens.next()) {
                (Some(old), Some(new)) if is_object_id(old) && is_object_id(new) => {
                    for oid in [old, new] {
                        if !is_null_object_id(oid) {
                            roots
                                .reflog
                                .insert(String::from_utf8_lossy(oid).into_owned());
                        }
                    }
                }
                _ => {
                    blocked(roots, &entry.file_name(), "no reflog entry in it");
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// Read one Git administration directory — a linked worktree's
/// (`.git/worktrees/<name>`) or a clone's own `.git` — naming every object
/// it holds outside `refs/`, or the entry that stopped the read.
fn admin_dir_roots(
    worktree: &Path,
    git_dir: &Path,
    replaced_logs: &BTreeSet<&Path>,
) -> Result<AdminRoots> {
    let mut roots = AdminRoots::default();
    for entry in std::fs::read_dir(git_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_plain_entry(&name.to_string_lossy()) {
            continue;
        }
        if let Some(state) = OPERATION_STATE.iter().find(|state| name == **state) {
            roots.blocked = Some(AdminBlock::Operation(state));
            return Ok(roots);
        }
        if entry.file_type()?.is_dir() {
            match name.to_str() {
                Some("logs") => {
                    reflog_roots(&entry.path(), Path::new(""), replaced_logs, &mut roots)?
                }
                // Lost-and-found names dangling objects. Submodules have
                // their own repositories and may hold unpublished work.
                Some("lost-found" | "modules")
                    if std::fs::read_dir(entry.path())?
                        .next()
                        .transpose()?
                        .is_none() => {}
                Some("lost-found" | "modules") => {
                    roots.blocked = Some(AdminBlock::Entry {
                        name: bounded_entry_name(&name),
                        reason: "a directory that may hold saved work",
                    })
                }
                _ => {
                    roots.blocked = Some(AdminBlock::Entry {
                        name: bounded_entry_name(&name),
                        reason: "an unrecognized directory",
                    })
                }
            }
            if roots.blocked.is_some() {
                return Ok(roots);
            }
            continue;
        }
        match read_root_ref(worktree, &entry.path(), &name) {
            Ok(reference) => {
                if !reference.objects.is_empty() {
                    roots.refs.insert(name, reference);
                }
            }
            Err(reason) => {
                roots.blocked = Some(AdminBlock::Entry {
                    name: bounded_entry_name(&name),
                    reason,
                });
                return Ok(roots);
            }
        }
    }
    Ok(roots)
}

/// The administration directory of the linked worktree at `path` when it is
/// this clone's own, under `repo/.git/worktrees`; `None` for anything else.
pub(super) fn linked_admin_dir(repo: &Path, path: &Path) -> Result<Option<PathBuf>> {
    let git_dir = git(path, &["rev-parse", "--absolute-git-dir"])?;
    let git_dir = Path::new(git_dir.trim_end_matches('\n')).canonicalize()?;
    Ok(
        (git_dir.parent() == Some(repo.join(".git").join("worktrees").as_path()))
            .then_some(git_dir),
    )
}

/// The commit a checkout's HEAD names, or `None` for an unborn HEAD.
pub(super) fn head_commit(path: &Path) -> Result<Option<String>> {
    let output =
        git_command(path, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).output()?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|head| !head.is_empty()))
}

/// Keep a question about the clone's own objects from being answered by a
/// partial clone's promisor remote: a lazy fetch would turn a missing object
/// into a present one. `GIT_NO_LAZY_FETCH` is ignored by older Git, so every
/// transport is refused too.
fn local_objects_only(command: &mut Command) -> &mut Command {
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
}

/// Verify every candidate before using it as a positive rev-list input.
fn all_existing_commits(path: &Path, objects: &[String]) -> Result<bool> {
    let mut child = local_objects_only(&mut git_command(path, &["cat-file", "--batch-check"]))
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start workspace Git object check")?;
    let mut input = child.stdin.take().expect("piped object check input");
    let mut output = BufReader::new(child.stdout.take().expect("piped object check output"));
    let result = (|| {
        let mut line = String::new();
        for oid in objects {
            // Drain the reply before sending the next request so neither
            // end can fill its pipe while waiting for the other.
            writeln!(input, "{oid}")?;
            line.clear();
            output.read_line(&mut line)?;
            let mut fields = line.split_ascii_whitespace();
            if fields.next() != Some(oid.as_str()) {
                bail!("workspace Git returned an invalid object listing");
            }
            if fields.next() != Some("commit") {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    drop(input);
    drop(output);
    let status = child.wait()?;
    if !status.success() {
        bail!("workspace Git cat-file failed ({status}); work is retained for recovery");
    }
    result
}

/// Whether the history of `from` contains every commit in `commits`: one
/// walk per group, since rev-list names a commit only when `from` does not
/// reach it, so an empty answer clears the whole group.
fn contains_all(path: &Path, commits: &[&str], from: &[&str]) -> Result<bool> {
    let mut args = vec![
        "--no-replace-objects",
        "rev-list",
        "--max-count=1",
        "--ignore-missing",
    ];
    args.extend_from_slice(commits);
    args.push("--not");
    args.extend_from_slice(from);
    args.push("--");
    let ahead = git_envs(path, &args, &[("GIT_GRAFT_FILE".into(), "/dev/null".into())], &[])?;
    Ok(ahead.trim().is_empty())
}

/// Where a checkout's `tip` stands in the history of the final `head` of its
/// merged PR (#17893). The seat pass removes a checkout left at an earlier
/// commit of a merged PR only on [`MergedHistory::Within`]; every other
/// answer keeps the checkout, each naming its own uncertainty.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum MergedHistory {
    /// `tip` is `head` or one of its ancestors.
    Within,
    /// Both are commits the clone holds, and the history of `head` does not
    /// reach `tip`.
    Divergent,
    /// The clone does not hold `head`, or holds it as something other than a
    /// commit.
    MissingHead,
    /// `head` is not an object ID Git can be asked about.
    UnusableHead,
    /// Git did not answer.
    Inconclusive,
}

/// Whether the history of the merged PR's final `head` contains `tip`
/// (#17893), read in the checkout `path`. Neither replace refs nor grafts
/// take part, as in [`contains_all`], and nothing is fetched, a partial
/// clone included: a head the clone never received is never a guess.
pub(super) fn merged_history(path: &Path, tip: &str, head: &str) -> MergedHistory {
    if !is_object_id(head.as_bytes()) {
        return MergedHistory::UnusableHead;
    }
    if tip == head {
        return MergedHistory::Within;
    }
    match all_existing_commits(path, &[tip.to_owned(), head.to_owned()]) {
        Ok(true) => {}
        Ok(false) => return MergedHistory::MissingHead,
        Err(_) => return MergedHistory::Inconclusive,
    }
    let mut command = git_command(
        path,
        &[
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            "--",
            tip,
            head,
        ],
    );
    command.env("GIT_GRAFT_FILE", "/dev/null");
    let Ok(output) = local_objects_only(&mut command).output() else {
        return MergedHistory::Inconclusive;
    };
    // Git exits 1 for a commit outside the history and, when it cannot read
    // a parent on the way, for a history it did not finish walking. Only
    // its own complaint tells the two apart, and it is never ignored.
    let unreadable = String::from_utf8_lossy(&output.stderr)
        .lines()
        .any(|line| line.starts_with("error:") || line.starts_with("fatal:"));
    match (output.status.code(), unreadable) {
        (Some(0), false) => MergedHistory::Within,
        // A shallow walk stops silently at the boundary, so "not reached"
        // proves divergence only in a complete history.
        (Some(1), false) if is_complete_history(path) => MergedHistory::Divergent,
        _ => MergedHistory::Inconclusive,
    }
}

/// Whether Git confirms the repository of `path` is not shallow.
fn is_complete_history(path: &Path) -> bool {
    git_command(path, &["rev-parse", "--is-shallow-repository"])
        .output()
        .is_ok_and(|output| {
            output.status.success() && output.stdout.trim_ascii() == b"false".as_slice()
        })
}

/// Longest one bounded object fetch during `seat_reclaim` may run when the pass
/// itself carries no tighter admission budget (#18062).
const SEAT_RECLAIM_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Remaining time window a `seat_reclaim` pass grants one bounded Git fetch, or
/// `None` when the pass's budget is spent (#18062).
pub(super) type FetchWindow<'a> = &'a dyn Fn(std::time::Duration) -> Option<std::time::Duration>;

#[derive(Default)]
struct AdvertisedOrigin {
    /// Sorted unique OIDs advertised by `ls-remote --refs`.
    oids: Vec<String>,
    /// Raw `(oid, refname)` rows from `ls-remote --refs`.
    rows: Vec<(String, String)>,
    /// Set once missing advertised refs have been fetched (or none were missing).
    fetched_missing: bool,
}

fn safe_fetch_refname(refname: &str) -> bool {
    refname.starts_with("refs/")
        && !refname.contains("..")
        && !refname.ends_with('/')
        && !refname.ends_with(".lock")
        && !refname
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || ":+*?[\\^~@{".contains(c))
}

/// Subset of `objects` that are not currently present as commits in `path`'s
/// local/alternate object store (without lazy promisor fetches).
fn missing_commits(path: &Path, objects: &[String]) -> Result<BTreeSet<String>> {
    if objects.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = local_objects_only(&mut git_command(path, &["cat-file", "--batch-check"]))
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start workspace Git object check")?;
    let mut input = child.stdin.take().expect("piped object check input");
    let mut output = BufReader::new(child.stdout.take().expect("piped object check output"));
    let mut missing = BTreeSet::new();
    let result = (|| -> Result<()> {
        let mut line = String::new();
        for oid in objects {
            writeln!(input, "{oid}")?;
            line.clear();
            output.read_line(&mut line)?;
            let mut fields = line.split_ascii_whitespace();
            if fields.next() != Some(oid.as_str()) {
                bail!("workspace Git returned an invalid object listing");
            }
            if fields.next() != Some("commit") {
                missing.insert(oid.clone());
            }
        }
        Ok(())
    })();
    drop(input);
    drop(output);
    let status = child.wait()?;
    if !status.success() {
        bail!("workspace Git cat-file failed ({status}); work is retained for recovery");
    }
    result?;
    Ok(missing)
}

/// Bounded object-only fetch from `expected` into `repo`'s object store:
/// updates no refs (`refs/remotes/origin/*` and branches stay untouched),
/// writes no `FETCH_HEAD`, runs no auto-gc, and never emits Git's stderr.
fn fetch_objects_bounded(
    repo: &Path,
    expected: &str,
    specs: &[&str],
    relay: Option<&RelayRead>,
    timeout: std::time::Duration,
) -> bool {
    if specs.is_empty() || timeout.is_zero() {
        return false;
    }
    if !specs
        .iter()
        .all(|s| *s == "refs/heads/*" || is_object_id(s.as_bytes()) || safe_fetch_refname(s))
    {
        return false;
    }
    if !origin_matches(repo, expected).unwrap_or(false) {
        return false;
    }
    let mut args = vec![
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "fetch",
        "-q",
        "--no-tags",
        "--no-write-fetch-head",
        "--",
        expected,
    ];
    args.extend_from_slice(specs);
    let mut command = git_command(repo, &args);
    if let Some(relay) = relay {
        if relay.probe().is_err() {
            return false;
        }
        for (name, value) in relay.git_env(expected) {
            command.env(name, value);
        }
        for name in git_relay::ROUTED_STRIP {
            command.env_remove(name);
        }
    }
    matches!(
        crate::proc_exec::run_bounded(command, timeout),
        Ok(crate::proc_exec::Completion::Exited(output)) if output.status.success()
    )
}

/// Fetch missing merged-PR final `heads` into `repo`'s object store within
/// `fetch_window` (#18062). Tries targeted commit OIDs (and `refs/pull/<pr>/head`
/// when `pr_number` is known) first, falling back to `refs/heads/*` when the
/// remote forbids unadvertised SHA wants and the PR head is reachable from an
/// advertised branch. Returns `true` when at least one previously-missing head
/// commit is now available locally.
pub(super) fn fetch_merged_heads(
    repo: &Path,
    expected: &str,
    heads: &[String],
    pr_number: Option<u64>,
    relay: Option<&RelayRead>,
    fetch_window: FetchWindow<'_>,
) -> bool {
    let valid: Vec<String> = heads
        .iter()
        .filter(|h| is_object_id(h.as_bytes()))
        .cloned()
        .collect();
    let Ok(before_missing) = missing_commits(repo, &valid) else {
        return false;
    };
    if before_missing.is_empty() {
        return false;
    }
    if !origin_matches(repo, expected).unwrap_or(false) {
        return false;
    }
    let pr_ref = pr_number.map(|pr| format!("refs/pull/{pr}/head"));
    let mut targeted: Vec<&str> = before_missing.iter().map(String::as_str).collect();
    if let Some(r) = pr_ref.as_deref() {
        targeted.push(r);
    }
    for chunk in targeted.chunks(128) {
        let Some(timeout) = fetch_window(SEAT_RECLAIM_FETCH_TIMEOUT) else {
            break;
        };
        let _ = fetch_objects_bounded(repo, expected, chunk, relay, timeout);
    }
    let remaining: Vec<String> = before_missing.iter().cloned().collect();
    let Ok(after_targeted) = missing_commits(repo, &remaining) else {
        return false;
    };
    if !after_targeted.is_empty() {
        if let Some(r) = pr_ref.as_deref() {
            if let Some(timeout) = fetch_window(SEAT_RECLAIM_FETCH_TIMEOUT) {
                let _ = fetch_objects_bounded(repo, expected, &[r], relay, timeout);
            }
        }
        if missing_commits(repo, &remaining).is_ok_and(|m| !m.is_empty()) {
            if let Some(timeout) = fetch_window(SEAT_RECLAIM_FETCH_TIMEOUT) {
                let _ = fetch_objects_bounded(repo, expected, &["refs/heads/*"], relay, timeout);
            }
        }
    }
    missing_commits(repo, &remaining).is_ok_and(|after| after.len() < before_missing.len())
}

/// The recorded origin's live advertisement, read once and only when some
/// candidate is not reachable from the checkout's own HEAD.
pub(super) struct LiveOrigin<'a> {
    repo: &'a Path,
    expected: &'a str,
    relay: Option<&'a RelayRead>,
    fetch_window: Option<FetchWindow<'a>>,
    /// Kept, failure included, so the pass asks the origin at most once.
    advertised: Option<anyhow::Result<AdvertisedOrigin>>,
}

impl<'a> LiveOrigin<'a> {
    pub(super) fn new(repo: &'a Path, expected: &'a str, relay: Option<&'a RelayRead>) -> Self {
        Self {
            repo,
            expected,
            relay,
            fetch_window: None,
            advertised: None,
        }
    }

    pub(super) fn with_fetch_window(
        repo: &'a Path,
        expected: &'a str,
        relay: Option<&'a RelayRead>,
        fetch_window: FetchWindow<'a>,
    ) -> Self {
        Self {
            repo,
            expected,
            relay,
            fetch_window: Some(fetch_window),
            advertised: None,
        }
    }

    pub(super) fn relay(&self) -> Option<&'a RelayRead> {
        self.relay
    }

    /// Every advertised object ID, or `Err` while the origin does not answer.
    fn advertised(&mut self) -> Result<&[String], ()> {
        let advertised = self.advertised.get_or_insert_with(|| {
            anyhow::ensure!(
                origin_matches(self.repo, self.expected)?,
                "clone origin differs from its recorded repository"
            );
            let listed = git_relay::git_read(
                self.repo,
                &["ls-remote", "--refs", "--", self.expected],
                self.relay,
                self.expected,
            )?;
            let mut oids = Vec::new();
            let mut rows = Vec::new();
            for row in listed.lines() {
                let (oid, refname) = row.split_once('\t').context("invalid origin ref listing")?;
                anyhow::ensure!(
                    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid origin object ID"
                );
                oids.push(oid.to_owned());
                rows.push((oid.to_owned(), refname.to_owned()));
            }
            oids.sort_unstable();
            oids.dedup();
            Ok(AdvertisedOrigin {
                oids,
                rows,
                fetched_missing: false,
            })
        });
        advertised
            .as_ref()
            .map(|adv| adv.oids.as_slice())
            .map_err(|_| ())
    }

    /// Fetch any advertised refs from `origin` whose tip commits are not yet in
    /// `self.repo`'s object store (#18062), at most once per `LiveOrigin` and
    /// strictly within `self.fetch_window`. Returns `true` when at least one
    /// missing advertised ref fetch completed.
    fn fetch_missing_advertised(&mut self) -> bool {
        let Some(fetch_window) = self.fetch_window else {
            return false;
        };
        let Some(Ok(adv)) = self.advertised.as_mut() else {
            return false;
        };
        if adv.fetched_missing {
            return false;
        }
        adv.fetched_missing = true;
        let Ok(missing) = missing_commits(self.repo, &adv.oids) else {
            return false;
        };
        if missing.is_empty() {
            return false;
        }
        let mut specs: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for (oid, refname) in &adv.rows {
            if missing.contains(oid) && safe_fetch_refname(refname) && seen.insert(refname.clone())
            {
                specs.push(refname.clone());
            }
        }
        if specs.is_empty() {
            return false;
        }
        let mut fetched_any = false;
        let spec_refs: Vec<&str> = specs.iter().map(String::as_str).collect();
        for chunk in spec_refs.chunks(128) {
            let Some(timeout) = fetch_window(SEAT_RECLAIM_FETCH_TIMEOUT) else {
                break;
            };
            if fetch_objects_bounded(self.repo, self.expected, chunk, self.relay, timeout) {
                fetched_any = true;
            }
        }
        fetched_any
    }
}

/// Whether the objects a checkout names outside `refs/` are all published.
#[derive(Debug, PartialEq, Eq)]
enum Publication {
    Published,
    /// An object is missing, is not a commit, or is a commit neither the
    /// checkout's HEAD nor the origin's live advertisement contains.
    Unpublished,
    /// The recorded origin did not answer, so nothing can be proven.
    OriginUnreadable,
}

fn contained_in_advertised(path: &Path, pending: &[&str], advertised: &[&str]) -> Result<bool> {
    if advertised.is_empty() {
        return Ok(false);
    }
    if advertised.len() <= 512 {
        for chunk in pending.chunks(512) {
            if !contains_all(path, chunk, advertised)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    for oid in pending {
        if !live_ref_contains(path, oid, advertised)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether any of `objects` is work nothing published reaches (#17513):
/// an object that is missing or not a commit, or a commit neither
/// `anchors` — the checkout's HEAD (plus any verified merged-PR final head,
/// #18062) — nor the origin's live advertisement contains. Everything
/// reachable from `anchors` clears without contacting the origin.
fn unpublished_objects(
    path: &Path,
    objects: &[String],
    anchors: &[&str],
    live: &mut LiveOrigin<'_>,
) -> Result<Publication> {
    if objects.is_empty() {
        return Ok(Publication::Published);
    }
    if !all_existing_commits(path, objects)? {
        return Ok(Publication::Unpublished);
    }
    let mut pending: Vec<&str> = objects.iter().map(String::as_str).collect();
    if !anchors.is_empty() {
        let mut beyond = Vec::new();
        for chunk in pending.chunks(512) {
            if !contains_all(path, chunk, anchors)? {
                beyond.extend(chunk);
            }
        }
        pending = beyond;
    }
    if pending.is_empty() {
        return Ok(Publication::Published);
    }
    // Bound argv even for an origin advertising tens of thousands of refs.
    // A candidate is published if any one group contains it.
    let advertised: Vec<String> = match live.advertised() {
        Ok(listed) => listed.to_vec(),
        Err(()) => return Ok(Publication::OriginUnreadable),
    };
    pending.retain(|oid| {
        advertised
            .binary_search_by(|a| a.as_str().cmp(*oid))
            .is_err()
    });
    if pending.is_empty() {
        return Ok(Publication::Published);
    }
    let adv_refs: Vec<&str> = advertised.iter().map(String::as_str).collect();
    if contained_in_advertised(path, &pending, &adv_refs)? {
        return Ok(Publication::Published);
    }
    // #18062: `contains_all` uses `--ignore-missing`, so an ancestor of an
    // advertised tip the clone has not fetched yet looks unpublished until
    // those missing advertised tips are fetched into the object store.
    if live.fetch_missing_advertised() && contained_in_advertised(path, &pending, &adv_refs)? {
        return Ok(Publication::Published);
    }
    Ok(Publication::Unpublished)
}

/// The first work one administration directory names outside `refs/` that
/// neither `anchor` nor the recorded origin reaches (#17513), or the entry
/// that could not be read at all. Resolve refs in `path`, the checkout that
/// owns `git_dir`. Read publication evidence through the owning clone.
pub(super) fn unpublished_root_work(
    path: &Path,
    git_dir: &Path,
    anchor: Option<&str>,
    live: &mut LiveOrigin<'_>,
) -> Result<Option<RootWork>> {
    let anchors: Vec<&str> = anchor.into_iter().collect();
    unpublished_root_work_with_anchors(path, git_dir, &anchors, live)
}

/// [`unpublished_root_work`] against multiple verified published commit anchors
/// (e.g. `HEAD` plus a merged PR's fetched final head commit, #18062).
pub(super) fn unpublished_root_work_with_anchors(
    path: &Path,
    git_dir: &Path,
    anchors: &[&str],
    live: &mut LiveOrigin<'_>,
) -> Result<Option<RootWork>> {
    let roots = admin_dir_roots(path, git_dir, &BTreeSet::new())?;
    if let Some(block) = roots.blocked {
        return Ok(Some(RootWork::Blocked(block)));
    }
    for (name, reference) in roots.refs {
        match unpublished_objects(path, &reference.objects, anchors, live)? {
            Publication::Published => {}
            Publication::Unpublished => {
                return Ok(Some(RootWork::Reference(bounded_entry_name(&name))));
            }
            Publication::OriginUnreadable => return Ok(Some(RootWork::OriginUnreadable)),
        }
    }
    let reflog: Vec<String> = roots.reflog.into_iter().collect();
    Ok(match unpublished_objects(path, &reflog, anchors, live)? {
        Publication::Published => None,
        Publication::Unpublished => Some(RootWork::Reflog),
        Publication::OriginUnreadable => Some(RootWork::OriginUnreadable),
    })
}

/// Explicit roots keep fsck from reading obsolete tracking tips. Run from
/// each real worktree so Git checks its HEAD and index using its own metadata.
fn prove_connected(
    root: &Path,
    repo: &Path,
    objects: &Path,
    roots: &BTreeSet<String>,
    changes: &[TrackingChange],
) -> Result<()> {
    let replaced_tracking = changes
        .iter()
        .map(|change| Path::new(&change.name))
        .collect();
    let no_replacements = BTreeSet::new();
    for entry in worktree_entries(repo)? {
        // The registered worktree can still hold local work even if its
        // checkout is offline. Keep borrowing until we can check its index
        // and operation state as well as the recorded HEAD.
        let worktree = entry.path.canonicalize().with_context(|| {
            format!("recovery cannot inspect registered worktree {}", entry.path.display())
        })?;
        if !worktree.starts_with(root) {
            bail!("recovery worktree is outside the private volume");
        }
        let mut roots: Vec<_> = roots.iter().map(String::as_str).collect();
        let main_git_dir = repo.join(".git");
        let git_dir = git(&worktree, &["rev-parse", "--absolute-git-dir"])?;
        let git_dir = Path::new(git_dir.trim_end_matches('\n')).canonicalize()?;
        let private_refs;
        if worktree != repo {
            let common =
                git(&worktree, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
            if Path::new(common.trim_end_matches('\n')).canonicalize()? != main_git_dir
                || git_dir.parent() != Some(main_git_dir.join("worktrees").as_path())
            {
                bail!("recovery worktree is outside this clone's Git metadata");
            }
            private_refs = git(
                &worktree,
                &[
                    "for-each-ref",
                    "--format=%(objectname)",
                    "refs/bisect/",
                    "refs/worktree/",
                    "refs/rewritten/",
                ],
            )?;
            roots.extend(private_refs.lines());
        }
        roots.extend(entry.head.as_deref());
        let replaced_logs = if worktree == repo {
            &replaced_tracking
        } else {
            &no_replacements
        };
        let operations = operation_roots(&worktree, &git_dir, replaced_logs, &replaced_tracking)?;
        roots.extend(operations.iter().map(String::as_str));
        // Bound argv size for repositories with very large ref sets.
        let mut batches = roots.chunks(4096);
        loop {
            let batch = batches.next().unwrap_or_default();
            let mut args = vec![
                "fsck",
                "--full",
                "--connectivity-only",
                "--no-reflogs",
                "--cache",
                "--no-dangling",
            ];
            args.extend_from_slice(batch);
            let mut command = git_command(&worktree, &args);
            git_output(
                command
                    .env("GIT_OBJECT_DIRECTORY", objects)
                    .env("GIT_NO_REPLACE_OBJECTS", "1")
                    .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES"),
                &args,
            )?;
            if batches.len() == 0 {
                break;
            }
        }
    }
    Ok(())
}

/// Git's operation state is per worktree. Merge can name several parents,
/// and an autostash or conflict-resolution tree may exist only here. So is
/// every root-level ref and reflog entry (#17513): `ORIG_HEAD` on its own
/// included — it is where a reset or a rebase left a draft — since the
/// operator's ruling protects whatever still names a commit. An entry that
/// cannot be read refuses the proof before the alternate is detached.
fn operation_roots(
    worktree: &Path,
    git_dir: &Path,
    replaced_logs: &BTreeSet<&Path>,
    replaced_tracking: &BTreeSet<&Path>,
) -> Result<Vec<String>> {
    let roots = admin_dir_roots(worktree, git_dir, replaced_logs)?;
    match roots.blocked {
        Some(AdminBlock::Operation(state)) => {
            bail!("finish the Git operation ({state}) in {} before recovering", worktree.display())
        }
        Some(AdminBlock::Entry { name, reason }) => bail!(
            "Git metadata entry {} in {} is {reason}; move it aside before recovering",
            name.escape_debug(),
            worktree.display()
        ),
        None => {}
    }
    let mut all: Vec<_> = roots.reflog.into_iter().collect();
    for (name, reference) in roots.refs {
        if reference
            .symbolic_target
            .as_deref()
            .is_some_and(|target| replaced_tracking.contains(Path::new(target)))
        {
            bail!(
                "Git metadata entry {} in {} points to a tracking ref recovery would replace",
                bounded_entry_name(&name).escape_debug(),
                worktree.display()
            );
        }
        all.extend(reference.objects);
    }
    Ok(all)
}

/// Copy every object the staging clone holds into the clone's object store
/// (#17459): its packs and — a small fetch is unpacked rather than packed —
/// its loose objects, each linked where the volume allows and copied
/// otherwise, each through a prefixed temporary name so an interrupted copy
/// never leaves a partial object under its final name. A file already
/// present is complete — object names derive from their content — so a
/// retry skips it. A pack is written before its index: an interruption
/// between the two leaves an index-less pack Git ignores, which the retry
/// completes.
fn copy_origin_objects(from: &Path, to: &Path) -> Result<()> {
    /// A pack before the index that makes it readable, everything else last.
    fn pack_rank(path: &Path) -> (u8, String) {
        let name = file_name(path);
        (
            match name.rsplit_once('.') {
                Some((_, "pack")) => 0,
                Some((_, "idx")) => 1,
                _ => 2,
            },
            name,
        )
    }
    fn file_name(path: &Path) -> String {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn plain_rank(path: &Path) -> (u8, String) {
        (0, file_name(path))
    }
    /// Link or copy every regular file of `source` into `target`, in
    /// `rank` order, under its own name.
    fn link_files(source: &Path, target: &Path, rank: fn(&Path) -> (u8, String)) -> Result<()> {
        std::fs::create_dir_all(target)?;
        for entry in std::fs::read_dir(target)?.flatten() {
            let path = entry.path();
            if file_name(&path).starts_with(RECOVERY_TMP_PREFIX) && entry.file_type()?.is_file() {
                std::fs::remove_file(&path)?;
            }
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(source)?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()))
            .collect();
        files.sort_by_key(|path| rank(path));
        for path in files {
            let name = path
                .file_name()
                .context("origin object has no file name")?
                .to_string_lossy()
                .into_owned();
            let final_path = target.join(&name);
            if final_path.symlink_metadata().is_ok() {
                continue;
            }
            let temp = target.join(format!("{RECOVERY_TMP_PREFIX}{name}"));
            if std::fs::hard_link(&path, &temp).is_err() {
                std::fs::copy(&path, &temp)?;
            }
            std::fs::rename(&temp, &final_path)?;
        }
        Ok(())
    }
    link_files(&from.join("pack"), &to.join("pack"), pack_rank)?;
    let mut directories: Vec<String> = std::fs::read_dir(from)?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| loose_object_dir(name))
        .collect();
    directories.sort();
    for name in directories {
        link_files(&from.join(&name), &to.join(&name), plain_rank)?;
    }
    Ok(())
}

/// Worktree HEADs (the main checkout included) whose detached HEAD carries
/// commits no ref of `origin` reaches: preparation could leave them unnamed.
/// Read from the registrations, never inside the checkouts (#17224): one that
/// can no longer be entered still reports the HEAD it records.
pub(super) fn stranded_heads(repo: &Path) -> Result<Vec<DetachedWork>> {
    let mut stranded = Vec::new();
    for WorktreeEntry {
        path, branch, head, ..
    } in worktree_entries(repo)?
    {
        // A branch names the commits; only a detached HEAD strands them, and
        // an unborn one has none to strand.
        if branch.is_some() {
            continue;
        }
        let Some(revision) = head.as_deref() else {
            continue;
        };
        let ahead = in_checkout(&path, || ahead_of_origin(repo, revision))?;
        if ahead > 0 {
            stranded.push(DetachedWork {
                path: path.display().to_string(),
                revision: revision.to_owned(),
                ahead,
            });
        }
    }
    Ok(stranded)
}

/// The registered checkouts of `repo` that can no longer be read (#17224),
/// in Git's listing order. Nothing is read inside them: each is reported with
/// the branch its registration records.
pub(super) fn broken_worktrees(repo: &Path) -> Result<Vec<BrokenWorktree>> {
    let main = repo.canonicalize()?;
    Ok(worktree_entries(repo)?
        .into_iter()
        .filter_map(|entry| {
            let reason = entry.breakage(&main)?;
            Some(BrokenWorktree {
                path: entry.path.display().to_string(),
                reason: reason.to_owned(),
                branch: entry.branch,
            })
        })
        .collect())
}

/// A Git read that failed inside one registered checkout (#17224): the bare
/// failure, beside the checkout it stopped. A report that already names the
/// checkout reads `source`; one that does not displays the whole, path first.
#[derive(Debug)]
pub(super) struct CheckoutFailure {
    pub(super) path: PathBuf,
    pub(super) source: anyhow::Error,
}

impl std::fmt::Display for CheckoutFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display().to_string().escape_debug(), self.source)
    }
}

impl std::error::Error for CheckoutFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// A Git call scoped to one registered checkout: a failure it raises names
/// that checkout, so a refusal says which entry stopped it (#17224, as
/// `seat-reclaim` does since #17485). A failure that already names a
/// checkout passes through unchanged — a linked checkout read inside the
/// clone, or the clone's own reads under `recover` — so the innermost one
/// is the one named (#17868).
fn in_checkout<T>(path: &Path, read: impl FnOnce() -> Result<T>) -> Result<T> {
    read().map_err(|source| {
        if source.is::<CheckoutFailure>() {
            return source;
        }
        anyhow::Error::new(CheckoutFailure {
            path: path.to_path_buf(),
            source,
        })
    })
}

/// The first linked worktree whose checkout holds `branch`, if any. At most
/// one exists: Git never checks a branch out in two worktrees. The main
/// checkout is skipped — holding the branch there is what preparation itself
/// establishes, and switching to it is a no-op, not a refusal. A checkout that
/// can no longer be read is skipped too (#17224): the cures this names remove
/// a worktree, which recover refuses for a broken one. One whose directory is
/// gone is among those, though Git still counts it for its branch:
/// [`gone_worktree_on`] finds that record (#17940).
pub(super) fn holding_worktree(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let main = repo.canonicalize()?;
    for entry in worktree_entries(repo)? {
        if entry.breakage(&main).is_some() {
            continue;
        }
        let worktree = &entry.path;
        if worktree.canonicalize()? == main {
            continue;
        }
        if current_branch(worktree)?.as_deref() == Some(branch) {
            return Ok(Some(worktree.clone()));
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
            let bytes = std::fs::read(root.join("identity.json")).context(
                "the account's primary workspace is not prepared; start the session first",
            )?;
            let primary = recover_identity(&bytes, &root.join("work").join(slug))?;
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
        broken_worktrees: Vec::new(),
        removed_worktrees: Vec::new(),
    }
}

/// What sits at a registered clone's location (#17868).
enum CloneLocation {
    /// A `.git` directory is there.
    Clone,
    /// Confirmed missing, or an empty directory: never materialized.
    Absent,
    /// Anything else: nothing of the account's can be read there, and nothing
    /// in it is this verb's to change.
    NotARepository,
}

/// Only a confirmed missing or empty location is `Absent`. One that cannot be
/// inspected is an error: it may hold work, so it must not answer as owning
/// nothing.
fn clone_location(repo: &Path) -> Result<CloneLocation> {
    use std::io::ErrorKind;
    // The kind alone: a fixed cause beside the clone's path.
    let unreadable = |error: std::io::Error| {
        anyhow::anyhow!(
            "{} could not be inspected ({}); recover cannot tell what it holds, so it changed \
             nothing there",
            repo.display(),
            error.kind()
        )
    };
    let meta = match std::fs::symlink_metadata(repo) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(CloneLocation::Absent),
        Err(error) => return Err(unreadable(error)),
    };
    match std::fs::metadata(repo.join(".git")) {
        Ok(git_dir) if git_dir.is_dir() => return Ok(CloneLocation::Clone),
        Ok(_) => return Ok(CloneLocation::NotARepository),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(error) => return Err(unreadable(error)),
    }
    if !meta.is_dir() {
        return Ok(CloneLocation::NotARepository);
    }
    // One entry is enough to ask: the question is only whether anything is there.
    Ok(match std::fs::read_dir(repo).map_err(unreadable)?.next() {
        None => CloneLocation::Absent,
        Some(Ok(_)) => CloneLocation::NotARepository,
        Some(Err(error)) => return Err(unreadable(error)),
    })
}

/// List, publish or discard the clone's unpublished branches (#14030).
/// Publish only ever fast-forwards `origin`; discard requires an explicit
/// branch scope, deletes only branches it was named for, and never removes
/// the volume or moves a branch ref other than the ones being discarded.
pub(super) fn recover(root: &Path, args: &RecoverArgs) -> Result<RecoverOutcome> {
    if !args.worktree.is_empty() && (!args.branch.is_empty() || args.issue.is_some()) {
        bail!("discard accepts a worktree scope or a branch/issue scope, separately");
    }
    if args.discard && args.branch.is_empty() && args.issue.is_none() && args.worktree.is_empty() {
        bail!("discard requires an explicit scope (--branch BRANCH, --issue N or --worktree PATH)");
    }
    // Canonical, as preparation has it: a clone path is compared with its own
    // resolution.
    let root = &root.canonicalize()?;
    let (repo, record) = recover_paths(root, args)?;
    let location = clone_location(&repo)?;
    if matches!(location, CloneLocation::NotARepository) {
        bail!(
            "{} exists but is not a Git repository; recover read nothing in it and changed \
             nothing — inspect it by hand on the host (`docker exec <session container> \
             ls -la {}`) and move it aside once its contents are accounted for",
            repo.display(),
            repo.display()
        );
    }
    if matches!(location, CloneLocation::Absent) {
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
    // Every read and action below is the clone's own: a failure names it, so
    // one clone's refusal is never mistaken for another's (#17868).
    in_checkout(&repo, || recover_clone(root, &repo, &record, args))
}

/// The reads and actions of one materialized clone.
fn recover_clone(
    root: &Path,
    repo: &Path,
    record: &Path,
    args: &RecoverArgs,
) -> Result<RecoverOutcome> {
    // The identity record lives outside the clone and still matches when the
    // location has been re-pointed at another repository: nothing is read or
    // changed until the clone is shown to be its own (#17868).
    verify_real_clone(repo)?;
    if !resolves_to_itself(repo)? {
        bail!("workspace clone is not its own independent Git root");
    }
    // The path `in_checkout` adds names the clone here.
    let identity: Identity = serde_json::from_slice(&std::fs::read(record)?).map_err(|_| {
        anyhow::anyhow!("invalid private clone identity; preserve state for operator recovery")
    })?;
    if identity.protocol != PROTOCOL
        || identity.account != args.account
        || identity.repository != args.repository
    {
        bail!("private clone identity mismatch; do not reset or remove unknown work");
    }
    // The record says what was registered; only the clone's own origin says
    // whose branches these are.
    if !origin_matches(repo, &args.repository)? {
        bail!("private clone origin changed; preserve work and restore its verified identity");
    }
    if args.publish {
        let push = git(repo, &["remote", "get-url", "--push", "--all", "origin"])?;
        if push.trim() != args.repository {
            bail!(
                "private clone push destination differs from its registration; nothing was \
                 published"
            );
        }
    }
    let mut outcome = RecoverOutcome {
        repository: args.repository.clone(),
        cloned: true,
        branches: unpublished_branches(repo)?,
        published: Vec::new(),
        discarded: Vec::new(),
        ignored: Vec::new(),
        detached: stranded_heads(repo)?,
        dirty_worktrees: Vec::new(),
        broken_worktrees: broken_worktrees(repo)?,
        removed_worktrees: Vec::new(),
    };
    if !args.worktree.is_empty() {
        let targets =
            named_worktrees(root, repo, &args.worktree, &mut outcome.ignored, &args.account)?;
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
            let named = path.display().to_string();
            in_checkout(&path, || git(repo, &["worktree", "remove", "--force", &named]))?;
            outcome.removed_worktrees.push(named);
        }
    }
    let mut scope = args.branch.clone();
    if let Some(issue) = args.issue {
        let name = format!("feature/issue-{issue}");
        git(repo, &["check-ref-format", "--branch", &name])?;
        scope.push(name);
    }
    scope.sort();
    scope.dedup();
    if !scope.is_empty() {
        let local = local_branch_refs(repo)?;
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
            publish(repo, name)?;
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
        let holds = holds_of(repo, &targets, &args.account)?;
        let main_target = if holds.main.is_empty() {
            None
        } else {
            Some(discard_target(repo, &args.base)?)
        };
        for name in &targets {
            discard_branch(repo, &holds, name, main_target.as_deref())?;
            outcome.discarded.push(name.clone());
        }
    }
    let remaining = inspect_recoverable_work(root, repo)?;
    outcome.branches = remaining.branches;
    outcome.detached = remaining.detached;
    outcome.dirty_worktrees = remaining.dirty_worktrees;
    outcome.broken_worktrees = remaining.broken_worktrees;
    Ok(outcome)
}

/// The clone-level unpublished/dirty state `accounts session recover` reports
/// (#14030, #14458) and `seat-reclaim` consults before evicting an idle
/// clone's working tree (#16005).
pub(super) struct CloneRecoverableWork {
    pub(super) branches: Vec<UnpublishedBranch>,
    pub(super) detached: Vec<DetachedWork>,
    pub(super) dirty_worktrees: Vec<DirtyWorktree>,
    pub(super) broken_worktrees: Vec<BrokenWorktree>,
}

pub(super) fn inspect_recoverable_work(root: &Path, repo: &Path) -> Result<CloneRecoverableWork> {
    Ok(CloneRecoverableWork {
        branches: unpublished_branches(repo)?,
        detached: stranded_heads(repo)?,
        dirty_worktrees: dirty_worktrees(root, repo)?,
        broken_worktrees: broken_worktrees(repo)?,
    })
}

/// Marker recording that `seat-reclaim` evicted this clone's working tree
/// while keeping `.git` (#16005). Stored as a regular file under `.git/info/`
/// (never a symlink, preserving [`private_metadata`]).
pub(super) const TREE_EVICTED_MARKER: &str = ".git/info/loom-tree-evicted";

pub(super) fn is_tree_evicted(repo: &Path) -> bool {
    repo.join(TREE_EVICTED_MARKER).is_file()
}

/// Re-materialize an idle clone's working tree if `seat-reclaim` evicted it
/// (#16005). Restores tracked files from `HEAD` without touching untracked
/// files, then clears the marker before [`clean_worktrees`] runs.
fn restore_evicted_tree(repo: &Path) -> Result<()> {
    if !is_tree_evicted(repo) {
        return Ok(());
    }
    if git(repo, &["rev-parse", "--verify", "HEAD"]).is_ok() {
        git(repo, &["checkout", "--force", "HEAD"])?;
    }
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

/// Only ordinary cached entries (`H`) let status compare every tracked file.
/// `ls-files -v` uses lowercase tags for assume-unchanged and `S` for
/// skip-worktree. C-quoting keeps each path on one UTF-8 line.
pub(super) fn index_hides_tracked_paths(path: &Path) -> Result<bool> {
    let entries = git(path, &["-c", "core.quotePath=true", "ls-files", "-v"])?;
    Ok(entries.lines().any(|entry| !entry.starts_with("H ")))
}

/// Explicit refs private to a worktree are destroyed with its Git directory.
/// Publication of HEAD alone says nothing about the commits these refs name.
/// The root-level refs and reflogs of that directory are read apart, in
/// [`unpublished_root_work`]: `for-each-ref` lists none of them.
pub(super) fn has_worktree_private_refs(path: &Path) -> Result<bool> {
    Ok(!git(
        path,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/worktree",
            "refs/bisect",
            "refs/rewritten",
        ],
    )?
    .is_empty())
}

/// Check one advertisement from the verified origin. Tags, notes and other
/// custom refs need their exact name and object. Before discarding the object
/// store, HEAD and all branch and origin-tracking tips also need a live ref
/// that reaches their commit. The tracking cache itself cannot prove that.
pub(super) fn has_unpublished_refs(path: &Path, remove_whole: bool) -> Result<bool> {
    use std::collections::HashSet;

    let refs = git(path, &["for-each-ref", "--format=%(objectname)%09%(refname)"])?;
    let mut tips = HashSet::new();
    let mut other_refs = Vec::new();
    for reference in refs.lines() {
        let (oid, name) = reference
            .split_once('\t')
            .context("workspace Git returned an invalid ref listing")?;
        if name.starts_with("refs/heads/") || name.starts_with("refs/remotes/origin/") {
            tips.insert(oid);
        } else {
            other_refs.push(reference);
        }
    }
    if !remove_whole && other_refs.is_empty() {
        return Ok(false);
    }
    let advertised = git(path, &["ls-remote", "--refs", "origin"])?;
    let published: HashSet<_> = advertised.lines().collect();
    if other_refs
        .into_iter()
        .any(|reference| !published.contains(reference))
    {
        return Ok(true);
    }
    if !remove_whole {
        return Ok(false);
    }
    let head = git(path, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    tips.insert(head.trim());
    let mut live = HashSet::new();
    for row in published {
        let (oid, _) = row.split_once('\t').context("invalid origin ref listing")?;
        anyhow::ensure!(
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid origin object ID"
        );
        live.insert(oid);
    }
    tips.retain(|tip| !live.contains(tip));
    let live: Vec<_> = live.into_iter().collect();
    for tip in tips {
        if !live_ref_contains(path, tip, &live)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn live_ref_contains(path: &Path, tip: &str, live: &[&str]) -> Result<bool> {
    // Resolve the positive commit strictly. --ignore-missing below only
    // permits advertised tips the clone never fetched to supply no evidence.
    let commit = git(path, &["rev-parse", "--verify", &format!("{tip}^{{commit}}")])?;
    if commit.trim() != tip {
        return Ok(false); // Peeling a tag would discard its annotation.
    }
    let commit = commit.trim();
    // A tip is recoverable if any one group contains its entire history.
    for group in live.chunks(512) {
        if contains_all(path, &[commit], group)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `repo` holds any stash (`refs/stash` reflog non-empty). A stash
/// lives only in `.git`, so it survives a working-tree eviction but is lost
/// with the clone: the seat pass preserves a stashed clone (#16145).
pub(super) fn has_stash(repo: &Path) -> Result<bool> {
    Ok(!git(repo, &["stash", "list"])?.trim().is_empty())
}

/// The prefix of the directory an in-progress whole-clone removal moved the
/// clone to (#16145): `work/.removing-<slug>`. It is a reserved residue path,
/// never a ready clone name. Seat reclaim checks it for registrations before
/// cleanup, and `prepare` only ever looks at `.cloning-<slug>`.
pub(super) const REMOVING_PREFIX: &str = ".removing-";

/// Where [`remove_idle_clone`] renames `clone` to before deleting it. The
/// rename replaces an empty directory already there, so a caller decides on
/// this path as well as on the clone (#17997).
pub(super) fn removal_destination(clone: &Path) -> Option<PathBuf> {
    let name = clone.file_name()?.to_string_lossy();
    Some(clone.parent()?.join(format!("{REMOVING_PREFIX}{name}")))
}

/// Remove an additional clone whole, `.git` included, with its identity
/// record (#16145). The caller has proven the clone idle and clean; this is
/// the mechanics, ordered so no failure can strand the seat on a half-state:
///
/// 1. the clone is **renamed** out of its ready path into
///    `work/.removing-<slug>` (atomic, same directory), so from here on
///    `prepare` for this slug sees no clone and re-clones cleanly;
/// 2. the identity record is removed (already absent is fine) — a record
///    without a clone is re-cloned too, so this order is safe either way;
/// 3. the renamed directory is deleted. If that fails, the leftover is
///    outside every enumeration and the next pass finishes it through
///    `sweep_abandoned_removals`.
///
/// Nothing here reads the clone before the rename: the caller measures what
/// the removal frees and reads its budget before it calls, so no walk of the
/// clone separates that read from the first change (#17653).
pub(super) fn remove_idle_clone(clone: &Path, record: &Path) -> std::io::Result<()> {
    let removing = removal_destination(clone).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "clone path has no parent or name")
    })?;
    std::fs::rename(clone, &removing)?;
    match std::fs::remove_file(record) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::remove_dir_all(&removing)
}

/// Finish a whole-clone removal an earlier pass left behind (#16145): delete
/// every `work/.removing-<slug>` directory under `work`. Such a directory is
/// only ever written by `remove_idle_clone`, after the clone passed every
/// idle and cleanliness gate, so its contents are garbage by construction. A
/// symlink is never followed and never removed, a surviving registered
/// checkout protects its containing directory, and so does an object store a
/// bare repository borrows (#17997), keyed by store and paired with the
/// repository that borrows it. A directory that still cannot be deleted is
/// left for the next pass. Returns the bytes freed.
pub(super) fn sweep_abandoned_removals(
    work: &Path,
    protected_paths: &BTreeSet<PathBuf>,
    borrowed: &BTreeMap<PathBuf, PathBuf>,
) -> u64 {
    let mut freed = 0;
    let Ok(entries) = std::fs::read_dir(work) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(slug) = name.strip_prefix(REMOVING_PREFIX) else {
            continue;
        };
        if !safe_segment(slug) || slug.contains("..") || protected_paths.contains(&entry.path()) {
            continue;
        }
        if let Some((store, borrower)) = borrowed
            .iter()
            .find(|(store, _)| store.starts_with(entry.path()))
        {
            log::info!(
                "seat_reclaim: kept removal residue {}: bare repository {} borrows its object \
                 store {}",
                entry.path().display(),
                borrower.display(),
                store.display()
            );
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let bytes = crate::fs_util::dir_size_bytes(&entry.path()).unwrap_or(0);
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => freed += bytes,
            Err(error) => log::debug!(
                "seat_reclaim: could not finish removing {}: {error}",
                entry.path().display()
            ),
        }
    }
    freed
}

/// How deep a chain of `info/alternates` files is read: Git's own limit
/// (`MAX_DEPTH`). A store named by a file read at this depth is borrowed, but
/// its own alternates are not read — exactly as far as Git reaches.
const ALTERNATES_DEPTH: usize = 5;

/// The most an `info/alternates` file may hold to be read at all. Git reads
/// the whole file; a larger one is refused rather than guessed at.
const ALTERNATES_LIMIT: u64 = 1 << 20;

/// Every object store a repository with objects at `objects` borrows through
/// `info/alternates` (#17997), in the order Git finds them. Each entry is
/// resolved to its real directory as Git reaches it: a relative entry
/// against the real `objects` directory, a link anywhere in the path
/// followed, every byte of the line kept, a trailing carriage return
/// included (#17997: it can be part of a name). The stores an entry borrows
/// in turn are followed too, so a repository that borrows from a store which
/// borrows from a clone reaches that clone. An entry naming no existing
/// directory borrows nothing — Git skips it — and so does a cycle. A file
/// that cannot be read, an entry that cannot be resolved, or a C-quoted
/// entry (not parsed here) is an error: a caller deciding what may be removed
/// never guesses.
///
/// `reached` receives every path looked up on the way to the repository's
/// object storage and to what it borrows: each directory and link, not only
/// where they end. Removing any one of them can cut Git off.
pub(super) fn borrowed_object_stores(
    objects: &Path,
    reached: &mut BTreeSet<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let mut stores = Vec::new();
    let real = match objects.canonicalize() {
        Ok(real) => real,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(stores),
        Err(error) => return Err(error).context("object store cannot be resolved"),
    };
    record_lookups(objects, reached).context("object store cannot be resolved")?;
    // Git skips an entry naming the repository's own store.
    let mut visited = BTreeSet::from([real.clone()]);
    read_alternates(&real, 0, &mut visited, &mut stores, reached)?;
    Ok(stores)
}

/// Add to `reached` every path looked up to resolve `path`, an absolute path
/// the caller has already resolved (so no link cycle is left to end).
pub(super) fn record_lookups(path: &Path, reached: &mut BTreeSet<PathBuf>) -> std::io::Result<()> {
    let split = |path: &Path| -> Vec<PathBuf> {
        let parts = path.components().rev();
        parts.map(|part| PathBuf::from(part.as_os_str())).collect()
    };
    let mut pending = split(path);
    let mut current = PathBuf::new();
    while let Some(part) = pending.pop() {
        match part.components().next() {
            Some(std::path::Component::ParentDir) => {
                current.pop();
            }
            Some(std::path::Component::Normal(_)) => {
                let next = current.join(&part);
                reached.insert(next.clone());
                if next.symlink_metadata()?.is_symlink() {
                    pending.extend(split(&next.read_link()?));
                } else {
                    current = next;
                }
            }
            Some(std::path::Component::CurDir) | None => {}
            Some(_) => current = part,
        }
    }
    Ok(())
}

/// Record the storage directories Git looks up and the object data and
/// alternates it can read there, including their paths behind symlinks.
fn record_storage(objects: &Path, depth: usize, reached: &mut BTreeSet<PathBuf>) -> Result<()> {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let fanout = (0..=u8::MAX).map(|byte| format!("{byte:02x}"));
    let named = ["", "pack", "info"].map(str::to_owned);
    for subdir in named.into_iter().chain(fanout) {
        let directory = objects.join(&subdir);
        let physical = match directory.symlink_metadata() {
            Ok(kind) if kind.is_symlink() => match directory.canonicalize() {
                Ok(physical) => physical,
                Err(error) if error.kind() == NotFound => continue,
                Err(error) => {
                    return Err(error).context("object storage directory link cannot be resolved")
                }
            },
            Ok(kind) if kind.is_dir() => directory.clone(),
            Ok(_) => continue,
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => continue,
            Err(error) => {
                return Err(error).context("object storage directory cannot be inspected")
            }
        };
        let entries = match std::fs::read_dir(&physical) {
            Ok(entries) => entries,
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => continue,
            Err(error) => return Err(error).context("object store cannot be listed"),
        };
        if physical != directory {
            record_lookups(&directory, reached)?;
        } else {
            reached.insert(directory);
        }
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let bytes = name.as_bytes();
            let used = match subdir.as_str() {
                "" => false,
                "info" => depth <= ALTERNATES_DEPTH && bytes == b"alternates",
                "pack" => {
                    matches!(bytes, b"multi-pack-index" | b"multi-pack-index.d")
                        || [
                            ".pack",
                            ".idx",
                            ".bitmap",
                            ".rev",
                            ".keep",
                            ".promisor",
                            ".mtimes",
                        ]
                        .iter()
                        .any(|suffix| bytes.ends_with(suffix.as_bytes()))
                }
                _ => matches!(bytes.len(), 38 | 62) && bytes.iter().all(u8::is_ascii_hexdigit),
            };
            if !used {
                continue;
            }
            let kind = entry.file_type()?;
            let path = physical.join(name);
            if kind.is_file() {
                reached.insert(path);
            } else if kind.is_symlink() {
                match path.canonicalize() {
                    Ok(_) => record_lookups(&path, reached)?,
                    Err(error) if error.kind() == NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("object store link {} cannot be resolved", path.display())
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

fn read_alternates(
    objects: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    stores: &mut Vec<PathBuf>,
    reached: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    record_storage(objects, depth, reached)?;
    if depth > ALTERNATES_DEPTH {
        return Ok(());
    }
    let Some(text) = read_alternates_file(&objects.join("info/alternates"))? else {
        return Ok(());
    };
    for entry in text.split('\n') {
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        anyhow::ensure!(
            !entry.starts_with('"'),
            "quoted alternate object store {entry:?} is not supported"
        );
        let named = Path::new(entry);
        let target = if named.is_absolute() {
            named.to_path_buf()
        } else {
            objects.join(named)
        };
        let resolved = match target.canonicalize() {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("alternate object store {entry:?} cannot be resolved")
                });
            }
        };
        let is_dir = match std::fs::metadata(&resolved) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("alternate object store {entry:?} cannot be inspected")
                });
            }
        };
        if !is_dir {
            continue;
        }
        // Before the cycle check: a second route to a store is needed too.
        record_lookups(&target, reached)
            .with_context(|| format!("alternate object store {entry:?} cannot be resolved"))?;
        if !visited.insert(resolved.clone()) {
            continue;
        }
        stores.push(resolved.clone());
        read_alternates(&resolved, depth + 1, visited, stores, reached)?;
    }
    Ok(())
}

/// The text of `info/alternates` at `path`, a symbolic link followed as Git
/// follows one. `None` when there is no file to read: nothing at the path,
/// or a parent that is not a directory, the two cases Git steps over. Any
/// other failure — a directory, a special file, more than
/// [`ALTERNATES_LIMIT`] bytes — is an error, and never a blocking read.
fn read_alternates_file(path: &Path) -> Result<Option<String>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), NotFound | NotADirectory) => return Ok(None),
        Err(error) => return Err(error).context("info/alternates cannot be read"),
    };
    anyhow::ensure!(file.metadata()?.is_file(), "info/alternates is not a regular file");
    let mut bytes = Vec::new();
    file.take(ALTERNATES_LIMIT + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= ALTERNATES_LIMIT, "info/alternates is too large to read");
    let text = String::from_utf8(bytes).context("info/alternates is not valid UTF-8")?;
    Ok(Some(text))
}

/// Evict `repo`'s checked-out working tree while keeping `.git` intact
/// (#16005). Writes [`TREE_EVICTED_MARKER`] first so an interrupted removal is
/// recovered cleanly by the next `seat-reclaim` or `prepare` pass rather than
/// misclassified as uncommitted deletions. Never follows symlinks.
///
/// The marker write is the first thing it does: what the eviction frees is
/// [`working_tree_bytes`], which the caller measures before it reads its
/// budget and calls (#17653).
pub(super) fn evict_working_tree(repo: &Path, entries: &[PathBuf]) -> std::io::Result<()> {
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
    Ok(())
}

/// The bytes [`evict_working_tree`] frees for `entries`: a recursive walk of
/// each, never following symlinks. Read-only, and as slow as the working
/// tree is large.
pub(super) fn working_tree_bytes(entries: &[PathBuf]) -> u64 {
    entries
        .iter()
        .map(|p| crate::fs_util::tree_size_bytes(p))
        .fold(0u64, u64::saturating_add)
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
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(record)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        bail!("private clone identity must be a regular file");
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        bail!("private clone identity exceeds 64 KiB");
    }
    let identity: Identity = serde_json::from_slice(&bytes)
        .context("invalid private clone identity; preserve state for operator recovery")?;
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

/// Every holder of `branches`, resolved from the registrations before any
/// discard mutates one of them.
fn holds_of(repo: &Path, branches: &[String], account: &str) -> Result<Holds> {
    let main = repo.canonicalize()?;
    let entries = worktree_entries(repo)?;
    let mut holds = Holds {
        worktrees: Vec::new(),
        main: Vec::new(),
    };
    for name in branches {
        for entry in &entries {
            let worktree = &entry.path;
            if entry.branch.as_deref() != Some(name.as_str()) {
                continue;
            }
            // The registration holds its branch while nothing can be read
            // inside it: Git refuses to delete a branch a registered checkout
            // is on, and a broken checkout can be neither dirty-checked nor
            // removed (#17224).
            if let Some(why) = entry.breakage(&main) {
                bail!(
                    "worktree {} on discarded branch {name} can no longer be read ({why}); Git \
                     refuses to delete a branch a registered worktree is on, and recover neither \
                     repairs nor removes a broken checkout: {} before retrying",
                    worktree.display(),
                    repair_hint(why, worktree, account)
                );
            }
            let is_main = worktree.canonicalize()? == main;
            // Every holding checkout is dirty-checked — the main checkout
            // included, since `prepare` leaves it on the requested branch:
            // a dirty holder of any kind refuses the whole discard.
            let status = in_checkout(worktree, || {
                git(worktree, &["status", "--porcelain=v1", "--untracked-files=all"])
            })?;
            if !status.is_empty() {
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
                holds.worktrees.push((name.clone(), worktree.clone()));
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
            git(repo, &["worktree", "remove", &worktree.display().to_string()])?;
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
    pub(super) head: Option<String>,
    /// The branch the registration records; `None` on a detached HEAD.
    pub(super) branch: Option<String>,
}

/// Why a registered checkout cannot be read (#17224): its directory is gone.
pub(super) const CHECKOUT_MISSING: &str = "its directory is missing";
/// Why a registered checkout cannot be read (#17224): Git will not resolve
/// it to this clone's registration of it, whether the `.git` link is lost or
/// invalid, another repository answers in its place, or the registration
/// itself is damaged.
pub(super) const CHECKOUT_UNREADABLE: &str = "it can no longer be entered as this clone's checkout";

/// The by-hand cure for a checkout recover refuses to touch (#17224): Git
/// repairs a checkout that is still there, and only unregisters one that is
/// not.
fn repair_hint(why: &'static str, path: &Path, account: &str) -> String {
    let path = crate::shell_quote::shell_quote(&path.display().to_string());
    let account = crate::shell_quote::shell_quote(account);
    if why == CHECKOUT_MISSING {
        format!(
            "remove its registration by hand (`accounts session attach {account}`, then \
             `git worktree remove --force {path}`)"
        )
    } else {
        format!(
            "repair it by hand (`accounts session attach {account}`, then `git worktree repair \
             {path}`)"
        )
    }
}

impl WorktreeEntry {
    /// `Some(why)` when nothing can be read inside this checkout (#17224);
    /// `repo` is the clone as Git names it. The main checkout answered the
    /// listing itself. A linked one is readable only while Git still resolves
    /// it to this clone's own registration of it; past that, Git fails
    /// outright inside it — or, for a directory within the clone, walks up
    /// and silently answers for the enclosing checkout.
    pub(super) fn breakage(&self, repo: &Path) -> Option<&'static str> {
        if self.path.canonicalize().is_ok_and(|path| path == repo) {
            return None;
        }
        match linked_admin_dir(repo, &self.path) {
            Ok(Some(_)) => None,
            Err(_) if confirmed_missing(&self.path) => Some(CHECKOUT_MISSING),
            _ => Some(CHECKOUT_UNREADABLE),
        }
    }
}

/// Whether nothing at all is at `path`. A lookup that fails any other way (a
/// parent that cannot be searched, say) proves nothing about what is there.
fn confirmed_missing(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// The start of a command that runs Git in this seat from the host. A refused
/// private seat admits no job, shell or attach, so the by-hand cures for a
/// gone checkout go straight to the running container (#17940).
fn seat_git(container: &str) -> String {
    format!("docker exec {} git", crate::shell_quote::shell_quote(container))
}

/// Every linked worktree registration of `repo` as `(admin directory,
/// registered checkout)`, read from the admin directories themselves.
fn registrations(repo: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let admins = repo.join(".git").join("worktrees");
    if confirmed_missing(&admins) {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&admins)
        .with_context(|| format!("worktree registrations {}", admins.display()))?
    {
        let admin = entry?.path();
        let link = admin.join("gitdir");
        if confirmed_missing(&link) {
            continue;
        }
        let bytes = std::fs::read(&link)
            .with_context(|| format!("worktree registration {}", link.display()))?;
        let target = admin.join(OsStr::from_bytes(bytes.trim_ascii_end()));
        if let Some(checkout) = target.parent() {
            found.push((admin.clone(), checkout.to_path_buf()));
        }
    }
    Ok(found)
}

/// The cure for a detached, unpublished HEAD on a registration whose directory
/// is gone (#17940). The registration is kept: its reflog and other private
/// state may be all that names earlier work, so it is put on a branch instead
/// of being removed.
fn gone_head_cure(
    repo: &Path,
    container: &str,
    account: &str,
    head: &DetachedWork,
) -> Result<String> {
    let admin = registrations(repo)?
        .into_iter()
        .find(|(_, checkout)| checkout == Path::new(&head.path))
        .map(|(admin, _)| admin)
        .with_context(|| format!("no registration found for worktree {}", head.path))?;
    let git = seat_git(container);
    Ok(format!(
        "its directory is gone, so name the commit and put its registration on that branch, from \
         the host: `{git} -C {clone} branch NAME {revision} && {git} --git-dir={admin} \
         symbolic-ref HEAD refs/heads/NAME`. Keep the registration (do not remove or prune it: \
         its reflog may be all that holds earlier work); `loom-daemon accounts session recover \
         {account} --publish` then pushes the branch",
        clone = crate::shell_quote::shell_quote(&repo.display().to_string()),
        revision = head.revision,
        admin = crate::shell_quote::shell_quote(&admin.display().to_string()),
        account = crate::shell_quote::shell_quote(account),
    ))
}

/// The canonical path of the registered checkout `entry`, for preparation to
/// inspect — or `None` when its directory is gone (#17940) and it is not
/// locked. Git lists such a record as prunable: nothing can be read, judged
/// or reaped inside it, and its branch and every commit stay in the clone,
/// so preparation steps over it where it failed on the missing path. A
/// locked record is held back from `prune` on purpose, so it is neither
/// skipped nor removed: the refusal names it and a cure that needs no
/// directory. Any other record that cannot be resolved is named as well,
/// never a bare "not found".
fn present_worktree(
    entry: &WorktreeEntry,
    repo: &Path,
    container: &str,
) -> Result<Option<PathBuf>> {
    if entry.breakage(repo) == Some(CHECKOUT_MISSING) {
        if !entry.locked {
            return Ok(None);
        }
        let path = crate::shell_quote::shell_quote(&entry.path.display().to_string());
        let clone = crate::shell_quote::shell_quote(&repo.display().to_string());
        let git = seat_git(container);
        bail!(
            "locked worktree {} can no longer be read ({CHECKOUT_MISSING}); Git holds a locked \
             record back from `prune`, and preparation neither skips nor removes a locked \
             worktree: once its lock is no longer needed, unlock it from the host (`{git} -C \
             {clone} worktree unlock {path}`). Do not remove the registration: its HEAD and \
             reflog may be all that holds unpublished work, and unlocked it is kept and stepped \
             over",
            entry.path.display()
        );
    }
    entry
        .path
        .canonicalize()
        .map(Some)
        .with_context(|| format!("registered worktree {}", entry.path.display()))
}

/// The registered checkout whose directory is gone (#17940) and whose
/// registration puts it on `branch`, if any, **provided nothing else reserves
/// the branch**. Git still counts that record for the branch — it refuses `git
/// switch` on it as used there — though nothing can be read inside it, and
/// none of the cures for a live holder, which remove a worktree, apply to it.
///
/// The switch's waiver drops Git's check for every worktree at once, so this
/// answers `None` if any other one reserves the branch: one that is not a
/// confirmed-missing, unlocked record, whether it is on the branch or is
/// bisecting or rebasing it (detached, so its listing names no branch).
pub(super) fn gone_worktree_on(repo: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let main = repo.canonicalize()?;
    let mut gone = None;
    for entry in worktree_entries(repo)? {
        if entry.branch.as_deref() != Some(branch)
            || entry.path.canonicalize().is_ok_and(|path| path == main)
        {
            continue;
        }
        if entry.locked || entry.breakage(&main) != Some(CHECKOUT_MISSING) {
            return Ok(None);
        }
        gone = Some(entry.path);
    }
    if gone.is_none() {
        return Ok(None);
    }
    let full = format!("refs/heads/{branch}");
    for (admin, checkout) in registrations(&main)? {
        if confirmed_missing(&checkout) && confirmed_missing(&admin.join("locked")) {
            continue;
        }
        for (state, name) in [
            ("BISECT_START", branch),
            ("rebase-merge/head-name", full.as_str()),
            ("rebase-apply/head-name", full.as_str()),
        ] {
            let state = admin.join(state);
            if confirmed_missing(&state) {
                continue;
            }
            let recorded = std::fs::read(&state)
                .with_context(|| format!("worktree state {}", state.display()))?;
            if recorded.trim_ascii_end() == name.as_bytes() {
                return Ok(None);
            }
        }
    }
    Ok(gone)
}

pub(super) fn worktree_entries(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    Ok(parse_worktree_entries(&git(repo, &["worktree", "list", "--porcelain", "-z"])?))
}

pub(super) fn bare_worktree_entries(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let listing = git(repo, &["--git-dir=.", "worktree", "list", "--porcelain", "-z"])?;
    Ok(parse_worktree_entries(&listing))
}

fn parse_worktree_entries(listing: &str) -> Vec<WorktreeEntry> {
    listing
        .split("\0\0")
        .filter_map(|record| {
            let mut fields = record.split('\0');
            let path = PathBuf::from(fields.next()?.strip_prefix("worktree ")?);
            let mut head = None;
            let mut branch = None;
            let mut locked = false;
            for field in fields {
                if let Some(oid) = field.strip_prefix("HEAD ") {
                    head = oid.bytes().any(|byte| byte != b'0').then(|| oid.to_owned());
                }
                if let Some(r#ref) = field.strip_prefix("branch ") {
                    branch = r#ref.strip_prefix("refs/heads/").map(str::to_owned);
                }
                locked |= field == "locked" || field.starts_with("locked ");
            }
            Some(WorktreeEntry {
                path,
                locked,
                head,
                branch,
            })
        })
        .collect()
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

/// A Git repository inside a checkout that the checkout's own status never
/// reports (#17651), or where the search for one stopped.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NestedRepository {
    /// A repository, by its bounded path relative to the checkout.
    Found(String),
    /// The bounded relative path where inspection failed, and the error.
    Unreadable { path: String, error: String },
}

/// Search `checkout` for a Git repository that removing the checkout would
/// delete (#17651). [`worktree_status`] cannot see one: status lists nothing
/// under an ignored directory and never a `.git` entry, so a repository
/// initialized under an ignored `target/` — or inside a tracked directory —
/// leaves the checkout clean while its commits and edits exist nowhere else.
///
/// These shapes count, anywhere below the checkout's own `.git`:
///
/// - an entry named `.git`, whatever its type: a repository's directory, the
///   gitfile of a checkout whose Git directory is elsewhere, or a link to
///   one. Git tracks no path of that name, so nothing vouches for it;
/// - a bare repository, including one with linked or separate storage. Both
///   storage directories (`objects` and `refs`) also protect a repository
///   with a damaged `HEAD`. With only one directory or with storage links,
///   look for a Git `HEAD` to distinguish the layout from build output;
/// - `HEAD` beside `commondir`, whose objects and refs live in the Git
///   directory that file names. Neither file is read.
///
/// Committed bare fixtures count too: no parent commit vouches for what a
/// repository can reach, so their checkouts are never reclaimed.
pub(super) fn nested_repository(checkout: &Path) -> Option<NestedRepository> {
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let shown = || {
            bounded_entry_name(if relative.as_os_str().is_empty() {
                OsStr::new(".")
            } else {
                relative.as_os_str()
            })
        };
        match directory_holds_repository(checkout, &relative, &mut pending) {
            Ok(true) => return Some(NestedRepository::Found(shown())),
            Ok(false) => {}
            Err(error) => {
                return Some(NestedRepository::Unreadable {
                    path: shown(),
                    error: error.to_string(),
                })
            }
        }
    }
    None
}

fn directory_holds_repository(
    checkout: &Path,
    relative: &Path,
    pending: &mut Vec<PathBuf>,
) -> Result<bool> {
    let dir = checkout.join(relative);
    let nested = !relative.as_os_str().is_empty();
    let mut head = None;
    let mut common_dir = false;
    let mut storage_dirs = 0;
    let mut linked_storage = false;
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            if nested {
                return Ok(true);
            }
            continue;
        }
        let kind = entry.file_type()?;
        match name.to_str() {
            Some("HEAD") => head = Some(kind),
            Some("commondir") => common_dir = true,
            Some("objects" | "refs") if kind.is_symlink() => linked_storage = true,
            Some("objects" | "refs") if kind.is_dir() => storage_dirs += 1,
            _ => {}
        }
        if kind.is_dir() {
            pending.push(relative.join(name));
        }
    }
    Ok(nested
        && (storage_dirs == 2
            || common_dir && head.is_some()
            || (storage_dirs > 0 || linked_storage) && has_git_head(&dir, head)?))
}

/// Git writes HEAD as a symbolic ref or a detached object ID. Older Git
/// layouts can use a symlink. Recognize the link without opening its target.
fn has_git_head(dir: &Path, kind: Option<std::fs::FileType>) -> std::io::Result<bool> {
    let Some(kind) = kind else { return Ok(false) };
    if !kind.is_file() {
        return Ok(kind.is_symlink());
    }
    // A symbolic HEAD starts with its ref prefix. Bound the read because a
    // candidate named HEAD may instead be a large build artifact.
    let bytes = read_admin_prefix(&dir.join("HEAD"), 256).map_err(std::io::Error::other)?;
    let head = bytes.trim_ascii_end();
    Ok(is_object_id(head)
        || head
            .strip_prefix(b"ref:")
            .is_some_and(|name| name.trim_ascii_start().starts_with(b"refs/")))
}

fn clean_worktrees(root: &Path, repo: &Path, account: &str, container: &str) -> Result<()> {
    for entry in worktree_entries(repo)? {
        let Some(canonical) = present_worktree(&entry, repo, container)? else {
            continue;
        };
        if !canonical.starts_with(root) {
            bail!("worktree points outside the private volume; refuse reuse");
        }
        let path = &entry.path;
        let status = worktree_status(path)?;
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
            canonical != repo && !entry.locked && ahead_of_origin(path, "HEAD")? == 0,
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
/// [`worktree_status`] calls dirty, with its counts (#14458). A checkout that
/// can no longer be read is neither: nothing is run inside it, and the
/// listing reports it apart (#17224).
fn dirty_worktrees(root: &Path, repo: &Path) -> Result<Vec<DirtyWorktree>> {
    let root = root.canonicalize()?;
    let main = repo.canonicalize()?;
    let mut dirty = Vec::new();
    for entry in worktree_entries(repo)? {
        if entry.breakage(&main).is_some() {
            continue;
        }
        let path = &entry.path;
        let status = in_checkout(path, || worktree_status(path))?;
        if status.is_empty() {
            continue;
        }
        let untracked = status.iter().filter(|line| line.starts_with("?? ")).count();
        let canonical = path.canonicalize()?;
        let unpublished = in_checkout(path, || ahead_of_origin(path, "HEAD"))?;
        dirty.push(DirtyWorktree {
            path: path.display().to_string(),
            branch: entry.branch.clone(),
            tracked: status.len() - untracked,
            untracked,
            unpublished,
            discardable: canonical != main
                && canonical.starts_with(&root)
                && !entry.locked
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
    account: &str,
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
        // Git cannot remove a checkout it can no longer enter, and nothing
        // read inside this one would be its own state (#17224).
        if let Some(why) = entry.breakage(&main) {
            bail!(
                "worktree {} can no longer be read ({why}); recover cannot tell what it holds, so \
                 it removes neither it nor its registration: {} before retrying",
                path.display(),
                repair_hint(why, path, account)
            );
        }
        let unpublished = in_checkout(path, || ahead_of_origin(path, "HEAD"))?;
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

/// The repository recorded for a clone belonging to this account (the
/// primary's record is at the volume root, an additional clone's under
/// `work/.identity/`), or `None` when no record exists. An unreadable or
/// foreign record is an error: the seat's inventory cannot be trusted.
pub(super) fn recorded_identity(record: &Path, account: &str) -> Result<Option<String>> {
    Ok(read_identity(record, account)?.map(|identity| identity.repository))
}

/// Reclaim only an in-volume linked checkout whose tip is published and
/// whose own repository and branch have a finished PR at that exact tip.
/// Keep the branch ref and every commit. A missing, open or unreadable PR
/// leaves the checkout for the usual recovery flow, even if Git ancestry
/// alone would make its tip look merged. A registration whose directory is
/// gone has nothing to reclaim and is stepped over (#17940).
fn reap_finished_worktrees(
    root: &Path,
    container: &str,
    origin: &mut LiveOrigin<'_>,
    has_finished_pr: &dyn Fn(&Path, &str, &str, &str) -> bool,
    reaped: &mut Vec<String>,
) -> Result<()> {
    let repo = origin.repo;
    for entry in worktree_entries(repo)? {
        let Some(canonical) = present_worktree(&entry, repo, container)? else {
            continue;
        };
        if entry.locked || canonical == repo || !canonical.starts_with(root) {
            continue;
        }
        let path = &entry.path;
        let Some(branch) = current_branch(path)? else {
            continue;
        };
        if ahead_of_origin(path, "HEAD")? > 0 {
            continue;
        }
        let tip = git(path, &["rev-parse", "HEAD"])?;
        if !has_finished_pr(repo, origin.expected, &branch, tip.trim()) {
            continue;
        }
        let Some(admin_dir) = linked_admin_dir(repo, &canonical)? else {
            continue;
        };
        if has_worktree_private_refs(path)?
            || unpublished_root_work(path, &admin_dir, Some(tip.trim()), origin)?.is_some()
        {
            continue;
        }
        let display_path = path.display().to_string();
        git(repo, &["worktree", "remove", "--force", &display_path])?;
        reaped.push(display_path);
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

/// #17694: which `GIT_*` variables a workspace Git child sees.
#[cfg(test)]
mod inherited_environment_tests {
    use super::*;

    const REPO_ENV: &str = "LOOM_TEST_INHERITED_GIT_REPO";

    /// Run by [`git_sees_only_the_variables_its_caller_set`] in its own
    /// process, which inherited an `inherited` value for each variable a
    /// caller sets, and for some no caller does.
    #[test]
    #[ignore = "run in a child process by git_sees_only_the_variables_its_caller_set"]
    fn environment_child() {
        let Some(repo) = std::env::var_os(REPO_ENV).map(PathBuf::from) else {
            return;
        };
        // An alias prints the environment Git itself was given.
        let print = ["-c", "alias.print-env=!env", "print-env"];
        let git_variables = |printed: String| -> Vec<String> {
            printed
                .lines()
                .filter(|line| line.starts_with("GIT_"))
                .map(str::to_owned)
                .collect()
        };
        let plain = git_variables(git(&repo, &print).unwrap());
        assert!(plain.iter().any(|line| line == "GIT_TERMINAL_PROMPT=0"), "{plain:?}");
        assert!(!plain.iter().any(|line| line.contains("inherited")), "{plain:?}");

        let canonical = "https://github.com/o/r.git";
        let relay = RelayRead::from_env_for(canonical, &|name| match name {
            "LOOM_PRIVATE_GIT_RELAY_URL" => Some("https://relay.example.invalid/o/r.git".into()),
            "LOOM_PRIVATE_GIT_RELAY_HEADER" => Some("Authorization: Bearer k".into()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        let mut set = relay.git_env(canonical);
        let objects = repo.join(".git/objects").to_str().unwrap().to_owned();
        set.extend([
            ("GIT_OBJECT_DIRECTORY".to_owned(), objects),
            ("GIT_NO_REPLACE_OBJECTS".to_owned(), "1".to_owned()),
            ("GIT_GRAFT_FILE".to_owned(), "/dev/null".to_owned()),
        ]);
        let routed = git_variables(git_envs(&repo, &print, &set, &[]).unwrap());
        for (name, value) in &set {
            let line = format!("{name}={value}");
            assert!(routed.contains(&line), "missing {line} in {routed:?}");
        }
        assert!(!routed.iter().any(|line| line.contains("inherited")), "{routed:?}");
        // And Git acts on the route.
        let url = git_envs(&repo, &["ls-remote", "--get-url", canonical], &set, &[]).unwrap();
        assert_eq!(url.trim(), "https://relay.example.invalid/o/r.git");
    }

    #[test]
    fn git_sees_only_the_variables_its_caller_set() {
        let _fork = super::super::tests::fork_guard();
        let temp = tempfile::tempdir().unwrap();
        crate::test_git_helpers::run(temp.path(), &["init", "-b", "main"]);
        let module = module_path!().split_once("::").unwrap().1;
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                &format!("{module}::environment_child"),
                "--ignored",
                "--test-threads=1",
            ])
            .env(REPO_ENV, temp.path())
            // One pair more than the relay's route sets.
            .env("GIT_CONFIG_COUNT", "4");
        for index in 0..4 {
            child
                .env(format!("GIT_CONFIG_KEY_{index}"), "loom.inherited")
                .env(format!("GIT_CONFIG_VALUE_{index}"), "inherited");
        }
        for name in [
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_AUTHOR_NAME",
            "GIT_GRAFT_FILE",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_OBJECT_DIRECTORY",
            "GIT_TERMINAL_PROMPT",
        ] {
            child.env(name, "inherited");
        }
        let output = child
            .env("GIT_CONFIG_PARAMETERS", "'loom.inherited'='inherited'")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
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
        assert_eq!(
            report,
            serde_json::json!({
                "sealed_trust": true,
                "dispatched_standing_auth": true,
                "checked_branch_recovery": true,
                "job_token_renewal": true,
            })
        );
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

/// #17513: how one administration directory is read — what is a root-level
/// ref, what is ref-free state, and what refuses the read.
#[cfg(test)]
mod admin_roots_tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const NONE: &str = "0000000000000000000000000000000000000000";

    fn git_dir() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let git_dir = temp.path().join("git");
        std::fs::create_dir(&git_dir).unwrap();
        (temp, git_dir)
    }

    fn write(git_dir: &Path, name: &str, body: impl AsRef<[u8]>) {
        std::fs::write(git_dir.join(name), body).unwrap();
    }

    #[test]
    fn root_refs_and_plain_state_are_told_apart() {
        let (_temp, git_dir) = git_dir();
        for (name, body) in [
            ("HEAD", "ref: refs/heads/main\n"),
            (
                "FETCH_HEAD",
                "2222222222222222222222222222222222222222\t\t\tbranch 'feat' of origin\n",
            ),
            ("index", ""),
            ("packed-refs", ""),
            ("index.lock", ""),
            ("sharedindex.abcdef", "binary"),
            ("COMMIT_EDITMSG", "subject\n\nbody\n"),
            ("MERGE_MSG", "Merge branch 'x'\n"),
            ("EMPTY_HEAD", "\n"),
        ] {
            write(&git_dir, name, body);
        }
        std::fs::create_dir_all(git_dir.join("objects/info")).unwrap();
        std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        write(&git_dir, "ORIG_HEAD", format!("{A}\n"));
        write(&git_dir, "SAVED_HEAD", A);
        write(&git_dir, "MERGE_HEAD", format!("{A}\n{B}\n"));
        let shared_prefix = "L".repeat(64);
        let first = format!("{shared_prefix}_FIRST");
        let second = format!("{shared_prefix}_SECOND");
        write(&git_dir, &first, A);
        write(&git_dir, &second, B);
        write(
            &git_dir,
            "FETCH_HEAD",
            format!("{NONE}\t\tbranch 'gone' of origin\n{A}\t\tbranch 'main' of origin\n"),
        );

        let roots = admin_dir_roots(&git_dir, &git_dir, &BTreeSet::new()).unwrap();
        assert_eq!(roots.blocked, None);
        assert_eq!(roots.reflog, BTreeSet::new());
        let refs = &roots.refs;
        assert_eq!(refs[OsStr::new("ORIG_HEAD")].objects, [A]);
        assert_eq!(refs[OsStr::new("MERGE_HEAD")].objects, [A, B]);
        assert_eq!(refs[OsStr::new("SAVED_HEAD")].objects, [A]);
        assert_eq!(refs[OsStr::new(&first)].objects, [A]);
        assert_eq!(refs[OsStr::new(&second)].objects, [B]);
        assert_eq!(refs.len(), 5, "{refs:?}");
    }

    #[test]
    fn reflogs_are_read_as_bytes_and_only_replaced_logs_can_be_skipped() {
        let (_temp, git_dir) = git_dir();
        let logs = git_dir.join("logs");
        let line = |old: &str, new: &str, message: &[u8]| {
            format!("{old} {new} Loom Test <loom@example.com> 1 +0000\t")
                .into_bytes()
                .into_iter()
                .chain(message.iter().copied())
                .chain(b"\n".iter().copied())
                .collect::<Vec<u8>>()
        };
        std::fs::create_dir_all(logs.join("refs/heads")).unwrap();
        std::fs::create_dir_all(logs.join("refs/remotes/origin")).unwrap();
        write(&git_dir, "logs/HEAD", line(NONE, A, b"checkout: moving"));
        // A stash message may hold any byte (#17459).
        write(
            &git_dir,
            "logs/refs/stash",
            [
                line(A, B, b"WIP on main: a\xffb"),
                line(B, NONE, b"drop: x"),
            ]
            .concat(),
        );
        write(&git_dir, "logs/refs/heads/main", line(NONE, A, b"clone: from origin"));
        let tracking = "refs/remotes/origin/main";
        let old_tip = "3333333333333333333333333333333333333333";
        write(&git_dir, &format!("logs/{tracking}"), line(NONE, old_tip, b"fetch: head"));

        let roots = admin_dir_roots(&git_dir, &git_dir, &BTreeSet::new()).unwrap();
        assert_eq!(roots.blocked, None);
        assert_eq!(roots.reflog, BTreeSet::from([A.to_owned(), B.to_owned(), old_tip.to_owned()]));

        let replaced_logs = BTreeSet::from([Path::new(tracking)]);
        let roots = admin_dir_roots(&git_dir, &git_dir, &replaced_logs).unwrap();
        assert_eq!(roots.blocked, None);
        assert_eq!(roots.reflog, BTreeSet::from([A.to_owned(), B.to_owned()]));
        assert!(roots.refs.is_empty());
    }

    #[test]
    fn what_cannot_be_classified_or_read_refuses_the_whole_directory() {
        let (_temp, git_dir) = git_dir();
        std::fs::create_dir_all(git_dir.join("logs/refs/heads")).unwrap();
        write(
            &git_dir,
            "logs/refs/heads/main",
            format!("{NONE} {A} Loom Test <l@e> 1 +0000\tclone\n"),
        );
        write(&git_dir, "ORIG_HEAD", format!("{A}\n"));
        let inspect = || admin_dir_roots(&git_dir, &git_dir, &BTreeSet::new()).unwrap();

        let entry = |name: &str, reason: &'static str| {
            Some(AdminBlock::Entry {
                name: name.to_owned(),
                reason,
            })
        };
        std::fs::create_dir(git_dir.join("mystery")).unwrap();
        assert_eq!(inspect().blocked, entry("mystery", "an unrecognized directory"));
        std::fs::remove_dir(git_dir.join("mystery")).unwrap();

        write(&git_dir, "SAVED", "not a ref\n");
        assert_eq!(inspect().blocked, entry("SAVED", "no object name in it"));
        std::fs::remove_file(git_dir.join("SAVED")).unwrap();

        write(&git_dir, "elsewhere", format!("{B}\n"));
        std::os::unix::fs::symlink(git_dir.join("elsewhere"), git_dir.join("LINK_HEAD")).unwrap();
        assert_eq!(inspect().blocked, entry("LINK_HEAD", "a symbolic link"));
        std::fs::remove_file(git_dir.join("LINK_HEAD")).unwrap();
        std::fs::remove_file(git_dir.join("elsewhere")).unwrap();

        write(&git_dir, "BIG_HEAD", vec![b'x'; ROOT_REF_READ_LIMIT as usize + 1]);
        assert_eq!(inspect().blocked, entry("BIG_HEAD", "too large"));
        std::fs::remove_file(git_dir.join("BIG_HEAD")).unwrap();

        write(&git_dir, "LOOP_HEAD", "ref: SAVED_HEAD\n");
        assert_eq!(
            inspect().blocked,
            entry("LOOP_HEAD", "a symbolic ref to another root-level name")
        );
        std::fs::remove_file(git_dir.join("LOOP_HEAD")).unwrap();

        let long: String = "L".repeat(200);
        write(&git_dir, &long, "x");
        let blocked = inspect().blocked;
        assert!(
            matches!(&blocked, Some(AdminBlock::Entry { name, .. }) if name.len() == ADMIN_ENTRY_NAME_LIMIT + '…'.len_utf8()),
            "{blocked:?}"
        );
        std::fs::remove_file(git_dir.join(long)).unwrap();

        write(
            &git_dir,
            "logs/refs/heads/broken",
            format!("{NONE} not-an-object Loom Test <l@e> 1 +0000\tx\n"),
        );
        assert_eq!(inspect().blocked, entry("broken", "no reflog entry in it"));
        std::fs::remove_file(git_dir.join("logs/refs/heads/broken")).unwrap();

        std::fs::create_dir(git_dir.join("sequencer")).unwrap();
        assert_eq!(inspect().blocked, Some(AdminBlock::Operation("sequencer")));

        // With every stray entry gone, the directory reads clean again.
        std::fs::remove_dir(git_dir.join("sequencer")).unwrap();
        let roots = inspect();
        assert_eq!(roots.blocked, None);
        assert_eq!(roots.refs.len(), 1);
        assert_eq!(roots.refs[OsStr::new("ORIG_HEAD")].objects, [A]);
        assert_eq!(roots.reflog, BTreeSet::from([A.to_owned()]));
    }

    #[test]
    fn the_object_check_drains_both_pipes_for_a_large_batch() {
        use crate::test_git_helpers::{configure, run};

        let _fork = super::super::tests::fork_guard();
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        run(repo, &["init", "-b", "main"]);
        configure(repo);
        run(repo, &["commit", "--allow-empty", "-m", "published"]);
        let oid = run(repo, &["rev-parse", "HEAD"]);
        let mut objects = vec![oid; 1024];
        assert!(all_existing_commits(repo, &objects).unwrap());
        objects.push(A.to_owned());
        assert!(!all_existing_commits(repo, &objects).unwrap());
    }
}

/// #17893: the history question the seat pass asks before it removes a
/// checkout left at an earlier commit of its merged PR.
#[cfg(test)]
mod merged_history_tests {
    use super::*;
    use crate::test_git_helpers::{commit_file, configure, run, unwalkable_commit};

    const ABSENT: &str = "1111111111111111111111111111111111111111";

    #[test]
    fn only_a_tip_the_merged_head_reaches_is_within() {
        let _fork = super::super::tests::fork_guard();
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        run(repo, &["init", "-b", "main"]);
        configure(repo);
        let base = commit_file(repo, "base", "base", "base");
        let earlier = commit_file(repo, "earlier", "earlier", "earlier");
        let final_head = commit_file(repo, "final", "final", "final");
        run(repo, &["checkout", "-q", "-b", "beside", &base]);
        let beside = commit_file(repo, "beside", "beside", "beside");

        // The merged head itself, and an earlier commit of the same PR.
        assert_eq!(merged_history(repo, &final_head, &final_head), MergedHistory::Within);
        assert_eq!(merged_history(repo, &earlier, &final_head), MergedHistory::Within);
        // A commit on another line, and a merged head the checkout moved past.
        assert_eq!(merged_history(repo, &beside, &final_head), MergedHistory::Divergent);
        assert_eq!(merged_history(repo, &final_head, &earlier), MergedHistory::Divergent);

        // A head the clone lacks, holds as something else, or never named
        // as an object: nothing is fetched and nothing is guessed.
        assert_eq!(merged_history(repo, &earlier, ABSENT), MergedHistory::MissingHead);
        let tree = run(repo, &["rev-parse", "HEAD^{tree}"]);
        assert_eq!(merged_history(repo, &earlier, &tree), MergedHistory::MissingHead);
        assert_eq!(merged_history(repo, &earlier, "final"), MergedHistory::UnusableHead);
        assert_eq!(merged_history(repo, &earlier, "--end-of-options"), MergedHistory::UnusableHead);

        // A history Git cannot walk is no answer, and neither is a directory
        // that is not a repository.
        let unwalkable = unwalkable_commit(repo);
        assert_eq!(merged_history(repo, &earlier, &unwalkable), MergedHistory::Inconclusive);
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(
            merged_history(elsewhere.path(), &earlier, &final_head),
            MergedHistory::Inconclusive
        );

        // A replaced commit and a graft both make `beside` descend from
        // `earlier`; neither is history.
        run(repo, &["replace", "--graft", &beside, &earlier]);
        assert_eq!(merged_history(repo, &earlier, &beside), MergedHistory::Divergent);
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        std::fs::write(repo.join(".git/info/grafts"), format!("{beside} {earlier}\n")).unwrap();
        assert_eq!(merged_history(repo, &earlier, &beside), MergedHistory::Divergent);
    }

    /// A `file://` clone of `source`, so shallow and filter options apply.
    fn clone_of(source: &Path, into: &Path, options: &[&str]) {
        let url = format!("file://{}", source.display());
        let into = into.to_string_lossy();
        let mut args = vec!["clone", "-q"];
        args.extend_from_slice(options);
        args.extend_from_slice(&[&url, &into]);
        run(source, &args);
    }

    #[test]
    fn a_head_a_partial_clone_lacks_is_not_fetched_to_answer() {
        let _fork = super::super::tests::fork_guard();
        let temp = tempfile::tempdir().unwrap();
        let (source, partial) = (temp.path().join("source"), temp.path().join("partial"));
        std::fs::create_dir(&source).unwrap();
        run(&source, &["init", "-q", "-b", "main"]);
        configure(&source);
        run(&source, &["config", "uploadpack.allowFilter", "true"]);
        run(&source, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let tip = commit_file(&source, "base", "base", "base");
        clone_of(&source, &partial, &["--filter=blob:none"]);
        let head = commit_file(&source, "final", "final", "final");

        let answer = merged_history(&partial, &tip, &head);
        assert!(
            matches!(answer, MergedHistory::MissingHead | MergedHistory::Inconclusive),
            "{answer:?}"
        );
        let held =
            || run(&partial, &["cat-file", "--batch-all-objects", "--batch-check"]).contains(&head);
        assert!(!held(), "the inspection must leave the head absent");
        // The promisor would have supplied it to an unguarded lookup.
        assert_eq!(run(&partial, &["cat-file", "-t", &head]), "commit");
        assert!(held());
    }

    #[test]
    fn a_shallow_history_never_proves_divergence() {
        let _fork = super::super::tests::fork_guard();
        let temp = tempfile::tempdir().unwrap();
        let (source, shallow) = (temp.path().join("source"), temp.path().join("shallow"));
        std::fs::create_dir(&source).unwrap();
        run(&source, &["init", "-q", "-b", "main"]);
        configure(&source);
        let earlier = commit_file(&source, "earlier", "earlier", "earlier");
        run(&source, &["branch", "earlier"]);
        commit_file(&source, "between", "between", "between");
        let head = commit_file(&source, "final", "final", "final");
        clone_of(&source, &shallow, &["--depth", "1", "--no-single-branch"]);

        assert_eq!(merged_history(&source, &earlier, &head), MergedHistory::Within);
        assert_eq!(merged_history(&shallow, &earlier, &head), MergedHistory::Inconclusive);
    }
}

/// #17997: what a repository borrows through `info/alternates`, read as Git
/// reads it, and what refuses the read.
#[cfg(test)]
mod alternates_tests {
    use super::*;
    use crate::test_git_helpers::{commit_file, configure, git_out, run};

    /// A checkout with one commit at `work/donor`, and its tip.
    fn donor(temp: &Path) -> (PathBuf, String) {
        let donor = temp.join("work/donor");
        std::fs::create_dir_all(&donor).unwrap();
        run(&donor, &["init", "-q", "-b", "main"]);
        configure(&donor);
        let tip = commit_file(&donor, "fixture", "payload", "fixture");
        (donor, tip)
    }

    /// A bare repository `work/<name>` whose `main` names `tip` only through
    /// the object stores `alternates` names, one per line.
    fn borrower(temp: &Path, name: &str, alternates: &str, tip: &str) -> PathBuf {
        let bare = temp.join("work").join(name);
        run(temp, &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        std::fs::create_dir_all(bare.join("objects/info")).unwrap();
        std::fs::write(bare.join("objects/info/alternates"), alternates).unwrap();
        // Refuses an object Git cannot reach through the alternates.
        run(&bare, &["update-ref", "refs/heads/main", tip]);
        assert_eq!(run(&bare, &["cat-file", "-t", "refs/heads/main"]), "commit");
        bare
    }

    fn real(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    fn objects_of(repository: &Path) -> PathBuf {
        real(&repository.join("objects"))
    }

    fn borrowed(objects: &Path) -> Result<Vec<PathBuf>> {
        borrowed_object_stores(objects, &mut BTreeSet::new())
    }

    #[test]
    fn entries_resolve_as_git_resolves_them() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let objects = objects_of(&donor.join(".git"));
        std::os::unix::fs::symlink(&donor, temp.path().join("work/link")).unwrap();
        let bare = borrower(
            temp.path(),
            "borrower.git",
            &format!(
                "# a comment\n\n{}/\n../../link/.git/objects\n../../donor/.git/objects\n\
                 /nonexistent/objects\n",
                objects.display()
            ),
            &tip,
        );

        // Every line but the dangling one names the same store: by an
        // absolute path with a trailing slash,
        // through a link, and relative to the real objects directory.
        assert_eq!(borrowed(&bare.join("objects")).unwrap(), vec![objects]);
    }

    /// A carriage return is part of the name, as it is to Git.
    #[test]
    fn a_trailing_carriage_return_is_part_of_the_entry() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let objects = objects_of(&donor.join(".git"));
        let link = real(temp.path()).join("link\r");
        std::os::unix::fs::symlink(&objects, &link).unwrap();
        // `borrower` has Git read the tip, which only this entry provides.
        let bare = borrower(temp.path(), "borrower.git", &format!("{}\n", link.display()), &tip);

        let mut reached = BTreeSet::new();
        let stores = borrowed_object_stores(&bare.join("objects"), &mut reached).unwrap();

        assert_eq!(stores, vec![objects]);
        assert!(reached.contains(&link), "{reached:?}");
    }

    /// A link to one loose object is a path Git needs too.
    #[test]
    fn a_loose_object_link_is_reached() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let target = real(&donor)
            .join(".git/objects")
            .join(&tip[..2])
            .join(&tip[2..]);
        let bare = temp.path().join("work/borrower.git");
        run(temp.path(), &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        std::fs::create_dir(bare.join("objects").join(&tip[..2])).unwrap();
        std::os::unix::fs::symlink(&target, bare.join("objects").join(&tip[..2]).join(&tip[2..]))
            .unwrap();

        let mut reached = BTreeSet::new();
        borrowed_object_stores(&bare.join("objects"), &mut reached).unwrap();

        assert!(reached.contains(&target), "{reached:?}");
    }

    #[test]
    fn a_relative_entry_is_against_the_real_objects_directory() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let objects = objects_of(&donor.join(".git"));
        let bare = temp.path().join("work/borrower.git");
        run(temp.path(), &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        // The repository's own `objects` is a link to a store elsewhere
        // that borrows the donor by a path relative to itself.
        let store = temp.path().join("store");
        std::fs::create_dir_all(store.join("info")).unwrap();
        std::fs::write(store.join("info/alternates"), "../work/donor/.git/objects\n").unwrap();
        std::fs::remove_dir_all(bare.join("objects")).unwrap();
        std::os::unix::fs::symlink(&store, bare.join("objects")).unwrap();
        run(&bare, &["update-ref", "refs/heads/main", &tip]);
        assert_eq!(run(&bare, &["cat-file", "-t", "refs/heads/main"]), "commit");

        assert_eq!(borrowed(&bare.join("objects")).unwrap(), vec![objects]);
    }

    #[test]
    fn stores_are_followed_transitively_and_a_cycle_ends() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let a = borrower(
            temp.path(),
            "a.git",
            &format!("{}\n", donor.join(".git/objects").display()),
            &tip,
        );
        let b = borrower(
            temp.path(),
            "b.git",
            &format!("{}\n{}\n", a.join("objects").display(), donor.join(".git/objects").display()),
            &tip,
        );
        let cycle = borrower(
            temp.path(),
            "cycle.git",
            &format!("{}\n../../cycle2.git/objects\n", b.join("objects").display()),
            &tip,
        );
        let other = borrower(
            temp.path(),
            "cycle2.git",
            &format!("../../cycle.git/objects\n{}\n", cycle.join("objects").display()),
            &tip,
        );

        // First met, first listed: the chain to the donor, then the cycle
        // closing on the repository's own store, which is never a borrow.
        assert_eq!(
            borrowed(&cycle.join("objects")).unwrap(),
            vec![
                objects_of(&b),
                objects_of(&a),
                objects_of(&donor.join(".git")),
                objects_of(&other)
            ]
        );
    }

    #[test]
    fn the_depth_is_gits_own() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let mut chain = vec![borrower(
            temp.path(),
            "d1.git",
            &format!("{}\n", donor.join(".git/objects").display()),
            &tip,
        )];
        for index in 2..=6 {
            chain.push(borrower(
                temp.path(),
                &format!("d{index}.git"),
                &format!("{}\n", chain[index - 2].join("objects").display()),
                &tip,
            ));
        }
        // A seventh link is past Git's limit: Git itself reads nothing
        // through it, so it is written without the proof `borrower` asks.
        let seventh = temp.path().join("work/d7.git");
        run(
            temp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                seventh.to_str().unwrap(),
            ],
        );
        std::fs::write(
            seventh.join("objects/info/alternates"),
            format!("{}\n", chain[5].join("objects").display()),
        )
        .unwrap();
        assert!(!git_out(&seventh, &["update-ref", "refs/heads/main", &tip])
            .status
            .success());
        chain.push(seventh);

        let stores = |repository: &Path| borrowed(&repository.join("objects")).unwrap();
        let donor_objects = objects_of(&donor.join(".git"));
        let mut six: Vec<PathBuf> = (0..5)
            .rev()
            .map(|index| objects_of(&chain[index]))
            .collect();
        six.push(donor_objects);
        assert_eq!(stores(&chain[5]), six, "six links reach the donor, last");
        assert_eq!(
            stores(&chain[6]),
            (0..6)
                .rev()
                .map(|index| objects_of(&chain[index]))
                .collect::<Vec<_>>(),
            "the seventh reads one store short of the donor"
        );
    }

    #[test]
    fn what_git_cannot_read_borrows_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let (_donor, _tip) = donor(temp.path());
        let bare = temp.path().join("work/bare.git");
        run(temp.path(), &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        let stores = |objects: &Path| borrowed(objects).unwrap();

        assert!(stores(&bare.join("objects")).is_empty());
        assert!(stores(&bare.join("objects/absent")).is_empty());
        // A comment, a blank line and a dangling entry name nothing, and a
        // file is no object store.
        std::fs::write(
            bare.join("objects/info/alternates"),
            "# nothing\n\n/nonexistent/objects\r\n../objects/info/alternates\n",
        )
        .unwrap();
        assert!(stores(&bare.join("objects")).is_empty());
    }

    #[test]
    fn an_unreadable_or_unresolvable_entry_refuses_the_read() {
        let temp = tempfile::tempdir().unwrap();
        let (_donor, _tip) = donor(temp.path());
        let bare = temp.path().join("work/bare.git");
        run(temp.path(), &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        std::fs::create_dir_all(bare.join("objects/info/alternates")).unwrap();
        let error = borrowed(&bare.join("objects")).unwrap_err().to_string();
        assert!(error.contains("is not a regular file"), "{error}");

        let bare = temp.path().join("work/looped.git");
        run(temp.path(), &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        std::fs::create_dir_all(bare.join("objects/info")).unwrap();
        std::fs::write(bare.join("objects/info/alternates"), "../../loop/.git/objects\n").unwrap();
        std::os::unix::fs::symlink("loop", temp.path().join("work/loop")).unwrap();
        let error = borrowed(&bare.join("objects")).unwrap_err().to_string();
        assert!(error.contains("cannot be resolved"), "{error}");
    }

    /// Git reads a C-quoted entry; this walk does not, so it must not treat
    /// one as naming nothing.
    #[test]
    fn a_quoted_entry_refuses_the_read() {
        let temp = tempfile::tempdir().unwrap();
        let (donor, tip) = donor(temp.path());
        let quoted = format!("\"{}\"\n", donor.join(".git/objects").display());
        let bare = borrower(temp.path(), "borrower.git", &quoted, &tip);
        let error = borrowed(&bare.join("objects")).unwrap_err().to_string();
        assert!(error.contains("quoted alternate"), "{error}");
    }

    #[test]
    fn every_path_on_the_way_to_a_store_is_reached() {
        let temp = tempfile::tempdir().unwrap();
        let root = real(temp.path());
        let (donor, tip) = donor(&root);
        let objects = donor.join(".git/objects");
        let external = root.join("external");
        std::fs::rename(&objects, &external).unwrap();
        std::os::unix::fs::symlink(&external, &objects).unwrap();
        // A link to the store, and a detour through a directory and back.
        std::os::unix::fs::symlink(&external, donor.join(".git/borrowed")).unwrap();
        std::fs::create_dir(donor.join("detour")).unwrap();
        let entries = format!(
            "{}\n{}\n",
            donor.join(".git/borrowed").display(),
            donor.join("detour/../.git/objects").display()
        );
        let bare = borrower(&root, "borrower.git", &entries, &tip);

        let mut reached = BTreeSet::new();
        let stores = borrowed_object_stores(&bare.join("objects"), &mut reached).unwrap();

        assert_eq!(stores, vec![external]);
        for path in [".git/borrowed", ".git/objects", "detour"] {
            assert!(reached.contains(&donor.join(path)), "{path}: {reached:?}");
        }
    }
}
