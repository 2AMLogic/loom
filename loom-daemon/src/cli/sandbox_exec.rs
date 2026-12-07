//! `loom-daemon sandbox exec` (#17185, phase 1 of #17182): the Landlock
//! launcher.
//!
//! The guard hooks predict from command text where a write lands; the kernel
//! knows. This applies a Landlock ruleset to the calling thread and then
//! `exec`s the command in its place, so the command's whole process tree
//! inherits one rule: read everywhere, write only to the directories a Loom
//! agent legitimately writes. [`build_grants`] is that policy as a pure
//! function — paths, home and tmp in, a sorted grant list out — so the grant
//! list and its digest are unit-testable without a kernel.
//!
//! Phase 1 ships the launcher on its own; nothing calls it yet (phase 2,
//! #17187, wires it into the spawn scripts).
//!
//! Contract: exactly one line on stderr, `# LOOM_SANDBOX status=<…>
//! abi=<…> ruleset=<…>`, printed before the exec; then the command replaces
//! this process and its exit status is the launcher's. A kernel without
//! Landlock, or a non-Linux build, runs the command unsandboxed with
//! `status=unsupported` and changes nothing else — never a failure. A path
//! the caller named that is not a directory, or a ruleset the kernel refused,
//! is an error and nothing runs.
//!
//! Read-only on purpose: the primary checkout — its working tree and its
//! `.loom/hooks` — and `.git/hooks`, `.git/config` in the shared git dir, every
//! other worktree, and the rest of the user config tree. The git-dir grants
//! cover a *linked* worktree's writes; a primary checkout's index and HEAD
//! live in the shared git dir and are not granted. `--worktree` must be a
//! linked worktree (or outside any repository): a primary checkout is refused,
//! since its `.git` sits beneath the recursive write grant. A linked
//! worktree's own `.loom/hooks` is beneath that grant too and stays writable
//! by design; the read-only `.loom/hooks` is the primary checkout's.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

#[cfg(target_os = "linux")]
use landlock::{AccessFs, PathBeneath, PathFd};
// `AccessFs::from_all` is a trait method, and the trait's name is this module's own.
#[cfg(target_os = "linux")]
use landlock::Access as _;

/// Makes the launcher skip Landlock and report `status=unsupported`. Test
/// seam for the integration test on a kernel that has Landlock: read before
/// the ruleset is built, and only by the launcher — the caller that chose to
/// launch under a sandbox in the first place.
const TEST_UNSUPPORTED_ENV: &str = "LOOM_TEST_SANDBOX_UNSUPPORTED";

/// Read everywhere: the root, read-only.
const ROOT: &str = "/";

/// Entries of the shared git dir a linked worktree writes.
const GIT_ENTRIES: [&str; 4] = ["objects", "refs", "logs", "packed-refs"];

/// The harness state dirs under `$HOME` the agent runtimes write.
const HOME_ENTRIES: [&str; 3] = [".claude", ".codex", ".gemini"];

/// Device nodes a command writes to.
const DEVICES: [&str; 3] = ["/dev/null", "/dev/full", "/dev/tty"];

/// Ceiling on the one `git rev-parse` that locates the worktree's own git dir.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The crate's top ABI: every right it knows is requested, and the kernel
/// keeps the ones it has.
#[cfg(target_os = "linux")]
const TOP_ABI: landlock::ABI = landlock::ABI::V10;

/// The rights a rule on a file may carry; the rest are directory-only.
#[cfg(target_os = "linux")]
const FILE_RIGHTS: landlock::BitFlags<AccessFs> = landlock::make_bitflags!(AccessFs::{
    ReadFile | WriteFile | Execute | Truncate | IoctlDev | ResolveUnix
});

#[derive(clap::Subcommand)]
pub(crate) enum SandboxCommand {
    /// Run a command under a Landlock ruleset: read everywhere, write only to
    /// the worktree and the directories a Loom agent legitimately writes.
    Exec(SandboxExecArgs),
}

impl SandboxCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            Self::Exec(args) => args.run(),
        }
    }
}

#[derive(clap::Args)]
pub(crate) struct SandboxExecArgs {
    /// The worktree the command may write to.
    #[arg(long, value_name = "PATH")]
    worktree: PathBuf,

    /// An extra directory the command may write to; repeat for each one.
    #[arg(long, value_name = "PATH")]
    scratch: Vec<PathBuf>,

    /// The cargo target directory the command may write to.
    #[arg(long, value_name = "PATH")]
    cargo_target: Option<PathBuf>,

    /// The command to run, then its arguments.
    #[arg(last = true, required = true, value_name = "CMD")]
    command: Vec<OsString>,
}

impl SandboxExecArgs {
    /// Returns only when the command could not run.
    fn run(self) -> Result<()> {
        let inputs = collect_inputs(&self)?;
        let grants = retain_present(build_grants(&inputs))?;
        let ruleset = digest(&grants);
        let report = if std::env::var_os(TEST_UNSUPPORTED_ENV).is_some() {
            Report::unsupported()
        } else {
            enforce(&grants)?
        };
        eprintln!("{}", report.line(&ruleset));
        exec(&self.command)
    }
}

/// What one grant allows beneath its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Access {
    /// List and read.
    Read,
    /// Read, write, create, remove and rename.
    Write,
}

impl Access {
    fn record(self) -> &'static str {
        match self {
            Self::Read => "r",
            Self::Write => "rw",
        }
    }
}

/// One rule of the ruleset: everything beneath `path` gets `access`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    /// Absolute path the rule is anchored at.
    pub(crate) path: PathBuf,
    /// What is allowed beneath `path`.
    pub(crate) access: Access,
    /// A path the caller named: it must be there when the ruleset is built.
    /// Any other grant is dropped when its path is not.
    pub(crate) required: bool,
}

/// Everything the grant list is derived from, already absolute.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GrantInputs {
    /// `--worktree`.
    pub(crate) worktree: PathBuf,
    /// `--scratch`.
    pub(crate) scratch: Vec<PathBuf>,
    /// `--cargo-target`.
    pub(crate) cargo_target: Option<PathBuf>,
    /// The git dir a worktree shares with its siblings (`git rev-parse
    /// --git-common-dir`): `objects`, `refs`, `logs` and `packed-refs`
    /// beneath it are writable.
    pub(crate) git_common_dir: Option<PathBuf>,
    /// This worktree's own git dir, `<common>/worktrees/<name>`: writable in
    /// full. `None` for a primary checkout, or outside a repository.
    pub(crate) git_worktree_dir: Option<PathBuf>,
    /// `$HOME`: the harness state dirs beneath it are writable.
    pub(crate) home: Option<PathBuf>,
    /// `/tmp`, then every `$TMPDIR`.
    pub(crate) tmp: Vec<PathBuf>,
}

/// The policy as a pure function: the grant list for `inputs`, sorted by path
/// so the digest does not depend on argument order. A path granted twice
/// keeps its widest entry.
#[must_use]
pub(crate) fn build_grants(inputs: &GrantInputs) -> Vec<Grant> {
    fn write(grants: &mut Vec<Grant>, path: PathBuf, required: bool) {
        grants.push(Grant {
            path,
            access: Access::Write,
            required,
        });
    }

    let mut grants = vec![Grant {
        path: PathBuf::from(ROOT),
        access: Access::Read,
        required: true,
    }];
    write(&mut grants, inputs.worktree.clone(), true);
    for path in &inputs.scratch {
        write(&mut grants, path.clone(), true);
    }
    if let Some(path) = &inputs.cargo_target {
        write(&mut grants, path.clone(), true);
    }
    if let Some(common) = &inputs.git_common_dir {
        for entry in GIT_ENTRIES {
            write(&mut grants, common.join(entry), false);
        }
    }
    if let Some(dir) = &inputs.git_worktree_dir {
        write(&mut grants, dir.clone(), false);
    }
    if let Some(home) = &inputs.home {
        for entry in HOME_ENTRIES {
            write(&mut grants, home.join(entry), false);
        }
    }
    for path in &inputs.tmp {
        write(&mut grants, path.clone(), false);
    }
    for device in DEVICES {
        write(&mut grants, PathBuf::from(device), false);
    }
    sort_dedup(&mut grants);
    grants
}

/// Sort by path, widest access and caller-named first, then keep one entry
/// per path — the first of each run, which is that widest one.
fn sort_dedup(grants: &mut Vec<Grant>) {
    grants.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| b.access.cmp(&a.access))
            .then_with(|| b.required.cmp(&a.required))
    });
    grants.dedup_by(|a, b| a.path == b.path);
}

/// The first 16 hex digits of SHA-256 over the grant list, one
/// `<path>\t<access>\n` record per grant — a function of the applied ruleset
/// and of nothing else.
#[must_use]
pub(crate) fn digest(grants: &[Grant]) -> String {
    let mut hasher = Sha256::new();
    for grant in grants {
        hasher.update(grant.path.as_os_str().as_encoded_bytes());
        hasher.update(b"\t");
        hasher.update(grant.access.record());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())[..16].to_owned()
}

/// Drop every optional grant whose path is not there, and refuse when a
/// caller-named one is not: a rule is anchored on an open descriptor, so a
/// missing path cannot be granted, and a worktree that vanished since the
/// check must not leave its own command unconfined on it.
fn retain_present(grants: Vec<Grant>) -> Result<Vec<Grant>> {
    let mut kept = Vec::with_capacity(grants.len());
    for grant in grants {
        match grant.path.try_exists() {
            Ok(true) => kept.push(grant),
            Ok(false) if !grant.required => {}
            Err(_) if !grant.required => {}
            Ok(false) => {
                bail!("{} is gone before the ruleset could be built", grant.path.display())
            }
            Err(err) => bail!("{}: {err}", grant.path.display()),
        }
    }
    Ok(kept)
}

/// What the args and the environment name, as absolute paths — refusing a
/// caller-named path that is not a directory, since there is nothing to grant
/// beneath it.
fn collect_inputs(args: &SandboxExecArgs) -> Result<GrantInputs> {
    let worktree = directory(&args.worktree, "--worktree")?;
    let scratch = args
        .scratch
        .iter()
        .map(|path| directory(path, "--scratch"))
        .collect::<Result<Vec<_>>>()?;
    let cargo_target = args
        .cargo_target
        .as_deref()
        .map(|path| directory(path, "--cargo-target"))
        .transpose()?;
    let (git_common_dir, git_worktree_dir) = git_dirs(&worktree);
    if git_common_dir.is_some() && git_worktree_dir.is_none() {
        // A primary checkout holds its `.git` beneath the recursive write grant,
        // which would make `.git/hooks` and `.git/config` writable.
        bail!(
            "--worktree {} is a primary checkout, not a linked worktree: its `.git/hooks` and \
             `.git/config` would be writable",
            worktree.display()
        );
    }
    let home = std::env::var_os("HOME").and_then(|home| std::fs::canonicalize(home).ok());
    let tmp = tmpdirs(std::env::var_os("TMPDIR").as_deref());
    Ok(GrantInputs {
        worktree,
        scratch,
        cargo_target,
        git_common_dir,
        git_worktree_dir,
        home,
        tmp,
    })
}

/// `path` as the absolute directory the caller named it as.
fn directory(path: &Path, flag: &str) -> Result<PathBuf> {
    let absolute =
        std::fs::canonicalize(path).with_context(|| format!("{flag} {}", path.display()))?;
    if !absolute.is_dir() {
        bail!("{flag} {} is not a directory", path.display());
    }
    Ok(absolute)
}

/// `(--git-common-dir, --git-dir)` of the worktree, absolute; `(None, None)`
/// outside a repository. The per-worktree dir is kept only when it is a
/// linked worktree's (`<common>/worktrees/<name>`): a primary checkout's git
/// dir is the shared one, and granting it whole would open `.git/hooks` and
/// `.git/config`.
fn git_dirs(worktree: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let Some(common) = crate::git_utils::git_common_dir(worktree) else {
        return (None, None);
    };
    let own = crate::cmd_out::run(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-dir"],
        worktree,
        GIT_TIMEOUT,
    )
    .ok_output()
    .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    .filter(|dir| dir.starts_with(common.join("worktrees")));
    (Some(common), own)
}

/// `/tmp`, then `$TMPDIR`: absolute; one that cannot be resolved is left out.
fn tmpdirs(tmpdir: Option<&OsStr>) -> Vec<PathBuf> {
    let mut tmp = vec![PathBuf::from("/tmp")];
    if let Some(dir) = tmpdir.filter(|dir| !dir.is_empty()) {
        tmp.push(PathBuf::from(dir));
    }
    tmp.into_iter()
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .collect()
}

/// What the kernel did with the ruleset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Enforcement {
    /// Every requested right is enforced.
    Enforced,
    /// The kernel's ABI is older than the crate's top: it enforces what it has.
    Partial,
    /// No Landlock: the command runs as it would without the launcher.
    Unsupported,
}

impl Enforcement {
    fn token(self) -> &'static str {
        match self {
            Self::Enforced => "enforced",
            Self::Partial => "partial",
            Self::Unsupported => "unsupported",
        }
    }
}

/// The verdict on one launch, as the status line reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) enforcement: Enforcement,
    /// The kernel's Landlock ABI; `None` without Landlock.
    pub(crate) abi: Option<i32>,
}

impl Report {
    fn unsupported() -> Self {
        Self {
            enforcement: Enforcement::Unsupported,
            abi: None,
        }
    }

    /// The one stderr line: `# LOOM_SANDBOX status=<…> abi=<…> ruleset=<…>`.
    #[must_use]
    pub(crate) fn line(&self, ruleset: &str) -> String {
        let abi = self
            .abi
            .map_or_else(|| "none".to_owned(), |abi| abi.to_string());
        format!("# LOOM_SANDBOX status={} abi={abi} ruleset={ruleset}", self.enforcement.token())
    }
}

/// Apply the ruleset to the calling thread, best effort: an older kernel
/// handles the rights it has and reports [`Enforcement::Partial`].
/// [`Enforcement::Unsupported`] leaves the thread exactly as it was —
/// `no_new_privs` included, which the crate would otherwise set before it
/// knows the kernel has no Landlock.
#[cfg(target_os = "linux")]
fn enforce(grants: &[Grant]) -> Result<Report> {
    use landlock::{LandlockStatus, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus};

    let created = Ruleset::default()
        .handle_access(AccessFs::from_all(TOP_ABI))?
        .create()?;
    // Without Landlock the crate builds no ruleset at all, and only the
    // descriptor tells — so it is asked before `restrict_self`.
    if Option::<std::os::fd::OwnedFd>::from(created.try_clone()?).is_none() {
        return Ok(Report::unsupported());
    }
    let mut created = created;
    for grant in grants {
        created = created.add_rule(rule(grant, TOP_ABI)?)?;
    }
    let status = created.restrict_self()?;
    let abi = match status.landlock {
        LandlockStatus::Available { effective_abi, .. } => Some(effective_abi as i32),
        LandlockStatus::NotEnabled | LandlockStatus::NotImplemented => None,
    };
    let enforcement = match status.ruleset {
        RulesetStatus::FullyEnforced => Enforcement::Enforced,
        RulesetStatus::PartiallyEnforced => Enforcement::Partial,
        RulesetStatus::NotEnforced => Enforcement::Unsupported,
    };
    Ok(Report { enforcement, abi })
}

/// One grant as a `path_beneath` rule, anchored on the path's descriptor.
#[cfg(target_os = "linux")]
fn rule(grant: &Grant, abi: landlock::ABI) -> Result<PathBeneath<PathFd>> {
    let fd = PathFd::new(&grant.path)
        .with_context(|| format!("cannot open {}", grant.path.display()))?;
    let access = match grant.access {
        Access::Read => AccessFs::from_read(abi),
        Access::Write => AccessFs::from_all(abi),
    };
    // `packed-refs` and the device nodes are files: directory-only rights
    // are masked off, as the crate's own rule helper does.
    let is_dir = std::fs::metadata(&grant.path).is_ok_and(|meta| meta.is_dir());
    Ok(PathBeneath::new(fd, if is_dir { access } else { access & FILE_RIGHTS }))
}

#[cfg(not(target_os = "linux"))]
fn enforce(_: &[Grant]) -> Result<Report> {
    Ok(Report::unsupported())
}

/// Replace this process with `command`; returns only when it could not.
fn exec(command: &[OsString]) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let Some((program, args)) = command.split_first() else {
        bail!("no command to run");
    };
    let err = std::process::Command::new(program).args(args).exec();
    bail!("{}: {err}", program.to_string_lossy())
}

#[cfg(test)]
#[path = "sandbox_exec_tests.rs"]
mod tests;
