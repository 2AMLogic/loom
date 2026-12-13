use super::WorkerArgs;
use crate::runtime_admission::ExecutionProvenance;
use ed25519_dalek::{Signature, VerifyingKey};
use rustix::fs::{fcntl_get_seals, SealFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const DOMAIN: &[u8] = b"loom.2am-replay.launch.v1\0";
const PROTOCOL: &str = "loom.2am-replay.launch.v1";
const ISSUER_KEY: &str = "/etc/loom/2am-replay/supervisor.pub";
const PROFILE: &str = "eda-replay-model-v1 (enforce)";
const MAX_RECORD: u64 = 16 * 1024;
const MAX_AUTH_BYTES: u64 = 1024 * 1024;
type Check<T> = Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    job: String,
    attempt: String,
    role: String,
    issued_at: i64,
    expires_at: i64,
    reservation_expires_at: i64,
    stage_uid: u32,
    process: Process,
    workspace: Location,
    git_dir: Location,
    forge_port: u16,
    repository: String,
    base: String,
    account: String,
    codex_home: Location,
    auth_file: Location,
    auth_sha256: String,
    bundle_sha256: String,
    daemon: Location,
    selector: Location,
    adapter: Location,
}

#[derive(Deserialize, PartialEq, Clone, Debug)]
#[serde(deny_unknown_fields)]
struct Process {
    boot_id: String,
    pid_namespace: u64,
    mount_namespace: u64,
    net_namespace: u64,
    pid: u32,
    start_ticks: u64,
}

impl Process {
    fn current() -> Check<Self> {
        let err = "cannot identify worker process";
        let pid = std::process::id();
        Ok(Self {
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map_err(|_| err)?
                .trim_end()
                .into(),
            pid_namespace: fs::metadata("/proc/self/ns/pid").map_err(|_| err)?.ino(),
            mount_namespace: fs::metadata("/proc/self/ns/mnt").map_err(|_| err)?.ino(),
            net_namespace: fs::metadata("/proc/self/ns/net").map_err(|_| err)?.ino(),
            pid,
            start_ticks: crate::allocator::procfs::start_time_ticks(pid).map_err(|_| err)?,
        })
    }
}

/// `(pid, start_ticks)` of every ancestor of `pid`, nearest first.
fn ancestor_chain(pid: u32) -> Check<Vec<(u32, u64)>> {
    let err = "cannot identify worker process";
    let mut out = Vec::new();
    let mut at = pid;
    while out.len() < 64 {
        let stat = fs::read_to_string(format!("/proc/{at}/stat")).map_err(|_| err)?;
        let ppid: u32 = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse().ok())
            .ok_or(err)?;
        if ppid == 0 {
            break;
        }
        let ticks = crate::allocator::procfs::start_time_ticks(ppid).map_err(|_| err)?;
        out.push((ppid, ticks));
        at = ppid;
    }
    Ok(out)
}

// The DAC checks on packaged controls assume an unprivileged worker through exec.
fn unprivileged(status: &str, stage_uid: u32) -> bool {
    let field = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
    };
    let uid = field("Uid:").and_then(|s| {
        s.split_whitespace()
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
            .ok()
    });
    stage_uid != 0
        && uid.is_some_and(|ids| ids == [stage_uid; 4])
        && ["CapPrm:", "CapEff:", "CapAmb:"]
            .iter()
            .all(|key| field(key).and_then(|s| u64::from_str_radix(s, 16).ok()) == Some(0))
        && field("NoNewPrivs:") == Some("1")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Location {
    fn matches(&self, actual: &Path) -> bool {
        actual.canonicalize().is_ok_and(|p| self.path == p)
            && fs::metadata(actual).is_ok_and(|m| (m.dev(), m.ino()) == (self.device, self.inode))
    }
}

// All callers pass absolute paths. Check from the filesystem root downward:
// once a parent is protected, a stage user cannot swap the next component.
fn protected_file(path: &Path) -> bool {
    let chain: Vec<_> = path.ancestors().collect();
    path.is_absolute()
        && chain.into_iter().rev().all(|part| {
            fs::symlink_metadata(part).is_ok_and(|m| {
                m.uid() == 0
                    && m.mode() & 0o022 == 0
                    && if part == path {
                        m.is_file()
                    } else {
                        m.is_dir()
                    }
            })
        })
}

fn issuer() -> Check<VerifyingKey> {
    let path = Path::new(ISSUER_KEY);
    let err = "trusted supervisor key unavailable";
    if !protected_file(path) {
        return Err(err);
    }
    let key: [u8; 32] = fs::read(path)
        .map_err(|_| err)?
        .try_into()
        .map_err(|_| err)?;
    VerifyingKey::from_bytes(&key).map_err(|_| err)
}

fn authenticate(file: File, issuer: &VerifyingKey) -> Check<Record> {
    let seals = SealFlags::WRITE | SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL;
    if !fcntl_get_seals(&file).is_ok_and(|s| s.contains(seals)) {
        return Err("immutable launch record required");
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "unreadable launch record")?;
    if bytes.len() as u64 > MAX_RECORD || bytes.len() <= Signature::BYTE_SIZE {
        return Err("invalid launch record size");
    }
    let (signature, json) = bytes.split_at(Signature::BYTE_SIZE);
    let signature = Signature::from_slice(signature).map_err(|_| "invalid supervisor signature")?;
    issuer
        .verify_strict(&[DOMAIN, json].concat(), &signature)
        .map_err(|_| "invalid supervisor signature")?;
    serde_json::from_slice(json).map_err(|_| "invalid launch record schema")
}

fn git(root: &Path, args: &[&str]) -> Check<String> {
    // Query the real clone with the system Git. Ignore parent-supplied Git
    // directories, rewrites, replacement objects, and credential helpers.
    let mut cmd = Command::new("/usr/bin/git");
    cmd.env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .current_dir(root)
        .args(args);
    let out = crate::proc_exec::run_bounded(cmd, std::time::Duration::from_secs(5))
        .ok()
        .and_then(|c| c.output())
        .filter(|o| o.status.success())
        .ok_or("clone query failed")?;
    String::from_utf8(out.stdout).map_err(|_| "invalid clone metadata")
}

fn hex_digest(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn slug(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.len() <= 128
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

impl Record {
    fn selected_home(&self, cwd: &Path, env: impl Fn(&str) -> Option<OsString>) -> Check<PathBuf> {
        for (key, expected) in [
            ("LOOM_RUNTIME", "codex"),
            ("LOOM_ROLE", &self.role),
            ("LOOM_REPLAY_JOB", &self.job),
            ("LOOM_REPLAY_ATTEMPT", &self.attempt),
            ("LOOM_ACCOUNT_NAME", &self.account),
        ] {
            if env(key).as_deref() != Some(expected.as_ref()) {
                return Err("job, role or reserved account mismatch");
            }
        }
        if env("LOOM_WORKSPACE").is_some_and(|v| Path::new(&v) != cwd)
            || env(&format!("LOOM_RUNTIME_{}", self.role.to_ascii_uppercase()))
                .is_some_and(|v| !v.is_empty() && v != "codex")
            || env("LOOM_ACCOUNT_PROVIDER").is_some_and(|v| v != "codex")
            || env("LOOM_CODEX_SESSION_EXEC").is_some_and(|v| v != "0")
            || [
                "LOOM_CODEX_HOME",
                "LOOM_CODEX_PROFILE",
                "LOOM_SPAWN_NO_EXPORT",
                "LOOM_PRIVATE_LEASE_FD",
            ]
            .iter()
            .any(|k| env(k).is_some())
        {
            return Err("conflicting replay launch inputs");
        }
        env("CODEX_HOME")
            .map(PathBuf::from)
            .ok_or("missing reserved profile")
    }

    fn verify_process(&self, process: &Process, profile: &str, now: i64) -> Check<()> {
        if self.version != 1
            || !slug(&self.job)
            || !slug(&self.attempt)
            || !matches!(self.role.as_str(), "builder" | "judge")
            || !crate::worker_spawn::egress_proxy::rotation::is_account_name(&self.account)
            || !hex_digest(&self.auth_sha256, 64)
            || !hex_digest(&self.bundle_sha256, 64)
        {
            return Err("unsupported launch record");
        }
        if &self.process != process {
            return Err("worker process identity mismatch");
        }
        if profile.trim_end_matches('\n') != PROFILE {
            return Err("required AppArmor profile is not enforced");
        }
        self.verify_time(now)
    }

    fn verify_time(&self, now: i64) -> Check<()> {
        if self.issued_at > now
            || now >= self.expires_at
            || self.expires_at.saturating_sub(self.issued_at) > 120
            || self.expires_at > self.reservation_expires_at
        {
            return Err("launch or account reservation outside validity window");
        }
        Ok(())
    }

    fn verify_clone(&self, cwd: &Path, env: impl Fn(&str) -> Option<OsString>) -> Check<()> {
        let repo = self.repository.split_once('/');
        if self.forge_port == 0
            || !repo.is_some_and(|(owner, name)| slug(owner) && slug(name))
            || !hex_digest(&self.base, 40)
        {
            return Err("invalid loopback repository or base");
        }
        // Both the daemon and the shell forge helpers give these explicit
        // settings precedence over checkout and machine configuration.
        let api = format!("http://127.0.0.1:{}", self.forge_port);
        if env("LOOM_FORGE_TYPE").as_deref() != Some("gitea".as_ref())
            || !env("GITEA_URL").is_some_and(|value| {
                value
                    .to_str()
                    .is_some_and(|url| url.strip_suffix('/').unwrap_or(url) == api)
            })
        {
            return Err("replay forge API endpoint or type mismatch");
        }
        let dot_git = cwd.join(".git");
        if !self.workspace.matches(cwd)
            || !self.git_dir.matches(&dot_git)
            || self.git_dir.path != self.workspace.path.join(".git")
            || !dot_git.is_dir()
        {
            return Err("workspace or clone identity mismatch");
        }
        if !fs::symlink_metadata(dot_git.join("objects")).is_ok_and(|m| m.is_dir())
            || ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"]
                .iter()
                .any(|key| env(key).is_some_and(|value| !value.is_empty()))
            || crate::tokens_pool::private_workspace::verify_alternates(cwd, None).is_err()
        {
            return Err("replay clone must own its Git objects");
        }
        let layout = git(
            cwd,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-common-dir",
            ],
        )?;
        let mut lines = layout.lines().map(Path::new);
        if lines.next() != Some(&self.workspace.path)
            || lines.next() != Some(&dot_git)
            || lines.next().is_some()
            || git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])? != format!("{}\n", self.base)
        {
            return Err("clone root or base mismatch");
        }
        let expected = format!("{api}/{}.git\n", self.repository);
        if git(cwd, &["remote", "get-url", "--all", "origin"])? != expected
            || git(cwd, &["remote", "get-url", "--push", "--all", "origin"])? != expected
        {
            return Err("clone origin mismatch");
        }
        Ok(())
    }

    fn verify_auth(&self, home: &Path) -> Check<()> {
        let err = "reserved account credential binding mismatch";
        let auth = home.join("auth.json");
        if self.auth_file.path != auth {
            return Err(err);
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&auth)
            .map_err(|_| err)?;
        let before = file.metadata().map_err(|_| err)?;
        if !before.is_file()
            || !(1..=MAX_AUTH_BYTES).contains(&before.len())
            || before.mode() & 0o077 != 0
            || (before.dev(), before.ino()) != (self.auth_file.device, self.auth_file.inode)
        {
            return Err(err);
        }

        // Match the supervisor's signed digest against the opened file.
        // Bound the read even if the file grows after stat.
        let mut bytes = Vec::new();
        file.take(before.len() + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| err)?;
        if bytes.len() as u64 != before.len()
            || hex::encode(Sha256::digest(&bytes)) != self.auth_sha256
        {
            return Err(err);
        }
        // Also check that the credential path still names this file version.
        let after = fs::symlink_metadata(auth).map_err(|_| err)?;
        if (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
            != (before.dev(), before.ino(), before.ctime(), before.ctime_nsec())
        {
            return Err(err);
        }
        Ok(())
    }

    fn verify_inputs(&self, scripts: &Path, home: &Path, daemon: &Path) -> Check<()> {
        if self.codex_home.path != home
            || !self.codex_home.matches(home)
            || !home
                .metadata()
                .is_ok_and(|m| m.is_dir() && m.mode() & 0o077 == 0)
            || !home
                .join(".session-managed.json")
                .try_exists()
                .is_ok_and(|present| !present)
            || crate::tokens_pool::paths::is_inside_git_worktree(home)
            || self.workspace.path.starts_with(home)
        {
            return Err("reserved profile mismatch");
        }
        self.verify_auth(home)?;
        let selector = scripts.join("spawn-worker.sh");
        let adapter = scripts.join("spawn-codex.sh");
        if self.selector.path != selector
            || self.adapter.path != adapter
            || !self.daemon.matches(daemon)
            || !self.selector.matches(&selector)
            || !self.adapter.matches(&adapter)
        {
            return Err("runtime bundle file identity mismatch");
        }
        Ok(())
    }

    fn verify_kernel(&self) -> Check<()> {
        let profile = fs::read_to_string("/proc/self/attr/current")
            .map_err(|_| "AppArmor label unavailable")?;
        if !fs::read_to_string("/proc/self/status").is_ok_and(|s| unprivileged(&s, self.stage_uid))
        {
            return Err("unprivileged replay worker required");
        }
        self.verify_process(&Process::current()?, &profile, chrono::Utc::now().timestamp())
    }

    /// The hooks verifier runs in a child of the bound worker (`spawn-codex.sh`
    /// -> `provision-codex-hooks.sh` -> `codex-hooks verify`), so it cannot
    /// equal the worker. It proves it is *under* it: the kernel facts that
    /// inherit across fork/exec, plus a live ancestor with the recorded pid and
    /// start time.
    fn verify_hook_kernel(&self) -> Check<()> {
        let profile = fs::read_to_string("/proc/self/attr/current")
            .map_err(|_| "AppArmor label unavailable")?;
        if !fs::read_to_string("/proc/self/status").is_ok_and(|s| unprivileged(&s, self.stage_uid))
        {
            return Err("unprivileged replay worker required");
        }
        let current = Process::current()?;
        let ancestors = ancestor_chain(current.pid)?;
        self.verify_hook_process(&current, &ancestors, &profile, chrono::Utc::now().timestamp())
    }

    /// `ancestors` is `(pid, start_ticks)` for each ancestor of `current`.
    fn verify_hook_process(
        &self,
        current: &Process,
        ancestors: &[(u32, u64)],
        profile: &str,
        now: i64,
    ) -> Check<()> {
        let bound = &self.process;
        let same_kernel = current.boot_id == bound.boot_id
            && current.pid_namespace == bound.pid_namespace
            && current.mount_namespace == bound.mount_namespace
            && current.net_namespace == bound.net_namespace;
        if !same_kernel || !ancestors.contains(&(bound.pid, bound.start_ticks)) {
            return Err("worker process identity mismatch");
        }
        // Reuse the shared record/profile/time checks against the bound identity.
        self.verify_process(&self.process.clone(), profile, now)
    }

    fn verify_bound(
        &self,
        cwd: &Path,
        scripts: &Path,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Check<()> {
        let home = self.selected_home(cwd, &env)?;
        self.verify_clone(cwd, &env)?;
        self.verify_inputs(scripts, &home, Path::new("/proc/self/exe"))?;
        if ![&self.daemon.path, &self.selector.path, &self.adapter.path]
            .into_iter()
            .all(|p| protected_file(p))
        {
            return Err("runtime controls require protected files and parents");
        }
        self.verify_time(chrono::Utc::now().timestamp())
    }

    /// Profile control files (`hooks.json`, `config.toml`,
    /// `loom-codex-hooks.json`) must be root-owned, non-writable by group or
    /// other, regular files with `FS_IMMUTABLE_FL` set, so the unprivileged
    /// stage process cannot modify, unlink or rename over them in its writable
    /// `CODEX_HOME` directory.
    fn verify_controls(&self) -> Check<()> {
        verify_protected_controls(&self.codex_home.path)
    }
}

/// Every control file in `codex_home` is a root-owned, non-writable regular
/// file with `FS_IMMUTABLE_FL` set. `codex_home` itself stays stage-owned for
/// `auth.json` and Codex's session state; `FS_IMMUTABLE_FL` prevents even the
/// directory's owner from modifying, unlinking or renaming over the file.
pub(crate) fn verify_protected_controls(codex_home: &Path) -> Check<()> {
    use crate::tokens_pool::private_workspace::bundle::PROFILE_CONTROLS;
    for name in PROFILE_CONTROLS {
        let path = codex_home.join(name);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&path)
            .map_err(|_| "profile control file is missing or unreadable")?;
        let meta = file
            .metadata()
            .map_err(|_| "profile control file is unreadable")?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err("profile control file must be root-owned and read-only");
        }
        let mut flags: libc::c_long = 0;
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
        if rc != 0 {
            return Err("profile control file immutability cannot be verified");
        }
        const FS_IMMUTABLE_FL: libc::c_long = 0x0000_0010;
        if flags & FS_IMMUTABLE_FL == 0 {
            return Err("profile control file is not immutable");
        }
    }
    Ok(())
}

/// Authenticate the signed replay launch record on descriptor 3 and prove its
/// kernel, process, workspace, forge, account and immutable profile-control
/// bindings for `codex-hooks verify --allow-sealed`.
pub(crate) fn verify_for_hooks(codex_home: &Path, launch_dir: &Path) -> Check<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/proc/self/fd/3")
        .map_err(|_| "missing launch record")?;
    let record = authenticate(file, &issuer()?)?;
    record.verify_hook_kernel()?;
    let home = record.selected_home(launch_dir, |key| std::env::var_os(key))?;
    if home != codex_home && codex_home.canonicalize().ok().as_deref() != Some(home.as_path()) {
        return Err("reserved profile mismatch");
    }
    if record.codex_home.path != home {
        return Err("reserved profile mismatch");
    }
    record.verify_clone(launch_dir, |key| std::env::var_os(key))?;
    record.verify_auth(&home)?;
    record.verify_controls()?;
    record.verify_time(chrono::Utc::now().timestamp())
}

// The obligations the signed record binds for one launch, for the admission
// provenance. Hook parity is not among them: codex-hooks verify proves it
// separately, under the same boundary.
const POLICY: &str = "job-exclusive-clone+enforced-apparmor-profile+unprivileged-stage-process+signed-launch-record+loopback-forge";

/// An authenticated replay launch: the record plus the packaged inputs it was
/// measured against. Only [`launch`] constructs one.
pub(super) struct Launch {
    record: Record,
    scripts: PathBuf,
    worker_args: Vec<OsString>,
}

impl Launch {
    pub(super) fn account(&self) -> &str {
        &self.record.account
    }

    /// Whether this proof may satisfy a requirement of `role` on `runtime`.
    pub(super) fn satisfies(&self, runtime: &str, role: &str) -> bool {
        runtime == "codex" && role == self.record.role
    }

    pub(super) fn provenance(
        &self,
        satisfied: Vec<String>,
        native: BTreeMap<String, String>,
    ) -> ExecutionProvenance {
        ExecutionProvenance {
            mode: "replay-boundary".into(),
            satisfied,
            native,
            policy: POLICY.into(),
            account: self.record.account.clone(),
            container: "-".into(),
            control: PROFILE.trim_end_matches(" (enforce)").into(),
            protocol: PROTOCOL.into(),
            base_revision: self.record.base.clone(),
            repository: format!(
                "http://127.0.0.1:{}/{}",
                self.record.forge_port, self.record.repository
            ),
            clone: self.record.workspace.path.display().to_string(),
        }
    }

    /// Re-verify every binding against the process about to be exec'd.
    pub(super) fn hold(&self, command: &Command) -> Check<()> {
        let cwd = std::env::current_dir().map_err(|_| "workspace unavailable")?;
        let cwd = command.get_current_dir().unwrap_or(&cwd);
        self.record.verify_kernel()?;
        self.record
            .verify_bound(cwd, &self.scripts, |key| super::super::child_env(command, key))?;
        // No alias, wrapper or rewritten argument may stand in for the
        // packaged adapter the record and the bundle identity named.
        if Path::new(command.get_program()) != self.record.adapter.path {
            return Err("replay launch would exec an unverified adapter");
        }
        if !command
            .get_args()
            .eq(self.worker_args.iter().map(std::ffi::OsStr::new))
        {
            return Err("replay launch would change the stage arguments");
        }
        Ok(())
    }
}

pub(super) fn launch(args: &WorkerArgs) -> Check<Launch> {
    // Reopening the fixed descriptor starts at offset zero and takes an owned
    // CLOEXEC handle. O_NONBLOCK avoids waiting on a substituted FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/proc/self/fd/3")
        .map_err(|_| "missing launch record")?;
    let record = authenticate(file, &issuer()?)?;
    let scripts = args
        .scripts_dir
        .as_deref()
        .ok_or("missing packaged selector")?;
    let cwd = std::env::current_dir().map_err(|_| "workspace unavailable")?;
    record.verify_kernel()?;
    record.verify_bound(&cwd, scripts, |key| std::env::var_os(key))?;
    Ok(Launch {
        record,
        scripts: scripts.to_path_buf(),
        worker_args: args.args.clone(),
    })
}

pub(super) fn check(args: &WorkerArgs) -> Check<()> {
    launch(args).map(|_| ())
}

#[cfg(test)]
mod tests;
