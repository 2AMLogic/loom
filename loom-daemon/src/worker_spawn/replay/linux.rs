use super::WorkerArgs;
use crate::runtime_admission::ExecutionProvenance;
use ed25519_dalek::{Signature, VerifyingKey};
use rustix::fs::{fcntl_get_seals, SealFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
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
        let namespace = |kind: &str| -> Check<u64> {
            namespace_id(kind, fs::read_link(format!("/proc/self/ns/{kind}")).map_err(|_| err)?)
        };
        Ok(Self {
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map_err(|_| err)?
                .trim_end()
                .into(),
            pid_namespace: namespace("pid")?,
            mount_namespace: namespace("mnt")?,
            net_namespace: namespace("net")?,
            pid,
            start_ticks: crate::allocator::procfs::start_time_ticks(pid).map_err(|_| err)?,
        })
    }
}

fn namespace_id(kind: &str, target: impl AsRef<OsStr>) -> Check<u64> {
    let err = "cannot identify worker process";
    let digits = std::str::from_utf8(target.as_ref().as_encoded_bytes())
        .map_err(|_| err)?
        .strip_prefix(kind)
        .and_then(|rest| rest.strip_prefix(":["))
        .and_then(|rest| rest.strip_suffix(']'))
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .ok_or(err)?;
    digits.parse().map_err(|_| err)
}

/// Walk only as far as the signed worker. The supervisor above it may be
/// outside the confined UID's procfs access.
fn has_worker_ancestor(
    mut pid: u32,
    worker: &Process,
    read_stat: impl Fn(u32) -> std::io::Result<String>,
) -> Check<bool> {
    let err = "cannot identify worker process";
    for depth in 0..=64 {
        let stat = read_stat(pid).map_err(|_| err)?;
        let ticks = crate::allocator::procfs::parse_start_time_ticks(&stat).map_err(|_| err)?;
        if depth > 0 && pid == worker.pid {
            return Ok(ticks == worker.start_ticks);
        }
        pid = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse().ok())
            .ok_or(err)?;
        if pid == 0 {
            break;
        }
    }
    Ok(false)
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

// Walk from the root down. A root-owned name in a root-owned sticky
// directory cannot be replaced by the unprivileged stage UID.
fn protected_path(path: &Path, leaf: impl Fn(&fs::Metadata) -> bool) -> bool {
    let chain: Vec<_> = path.ancestors().collect();
    path.is_absolute()
        && chain.into_iter().rev().all(|part| {
            fs::symlink_metadata(part).is_ok_and(|m| {
                m.uid() == 0
                    && if part == path {
                        leaf(&m)
                    } else {
                        m.is_dir() && (m.mode() & 0o022 == 0 || m.mode() & libc::S_ISVTX != 0)
                    }
            })
        })
}

fn protected_file(path: &Path) -> bool {
    protected_path(path, |m| m.is_file() && m.mode() & 0o022 == 0)
}

fn protected_directory(path: &Path) -> bool {
    protected_path(path, |m| m.is_dir() && m.mode() & 0o022 == 0)
}

fn immutable(file: &File) -> bool {
    // The kernel returns an int, even on architectures where the ioctl
    // request encodes the size of long.
    let mut flags: libc::c_int = 0;
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) };
    const FS_IMMUTABLE_FL: libc::c_int = 0x0000_0010;
    rc == 0 && flags & FS_IMMUTABLE_FL != 0
}

fn open_control(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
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

const GIT_ENV: [(&str, &str); 4] = [
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_NO_LAZY_FETCH", "1"),
];

fn git_env(workspace: &Path) -> Check<impl Iterator<Item = (&'static str, OsString)>> {
    let workspace = workspace
        .to_str()
        .ok_or("unsupported replay workspace path")?;
    // Git's own single-quoted parameter format keeps these settings intact
    // when the Codex shell filters *_KEY_* environment names. A fresh Builder
    // worktree must not try to write upstream tracking into the protected
    // local config when it branches from origin/main.
    let safe_directory = crate::shell_quote::shell_quote(&format!("safe.directory={workspace}"));
    let parameters = format!("{safe_directory} 'branch.autoSetupMerge=false'");
    Ok(GIT_ENV
        .into_iter()
        .map(|(key, value)| (key, OsString::from(value)))
        .chain(std::iter::once(("GIT_CONFIG_PARAMETERS", parameters.into()))))
}

fn unbound_git_env(key: &std::ffi::OsStr) -> bool {
    key.as_encoded_bytes().starts_with(b"GIT_")
        && !matches!(
            key.to_str(),
            Some(
                "GIT_AUTHOR_NAME"
                    | "GIT_AUTHOR_EMAIL"
                    | "GIT_AUTHOR_DATE"
                    | "GIT_COMMITTER_NAME"
                    | "GIT_COMMITTER_EMAIL"
                    | "GIT_COMMITTER_DATE"
            )
        )
}

fn pin_git_env(command: &mut Command, workspace: &Path) -> Check<()> {
    let overrides: Vec<_> = std::env::vars_os()
        .map(|(key, _)| key)
        .chain(command.get_envs().map(|(key, _)| key.to_owned()))
        .filter(|key| unbound_git_env(key))
        .collect();
    for key in overrides {
        command.env_remove(key);
    }
    command.envs(git_env(workspace)?);
    Ok(())
}

fn check_git_env(
    workspace: &Path,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Check<()> {
    let expected: BTreeMap<_, _> = git_env(workspace)?.collect();
    let actual: BTreeMap<_, _> = env
        .into_iter()
        .filter(|(key, _)| unbound_git_env(key))
        .collect();
    if actual.len() != expected.len()
        || expected
            .iter()
            .any(|(key, value)| actual.get(std::ffi::OsStr::new(key)) != Some(value))
    {
        return Err("replay Git environment does not match the verified clone");
    }
    Ok(())
}

fn verify_packaged_codex(scripts: &Path, is_protected: impl FnOnce(&Path) -> bool) -> Check<()> {
    let err = "replay requires the protected bundle's bin/codex executable";
    let codex = scripts.parent().ok_or(err)?.join("bin/codex");
    if !is_protected(&codex) || !crate::fs_util::is_executable(&codex) {
        return Err(err);
    }
    Ok(())
}

fn verify_exec_environment(scripts: &Path, env: impl Fn(&str) -> Option<OsString>) -> Check<()> {
    let path = env("PATH").ok_or("replay requires a protected executable search path")?;
    if !std::env::split_paths(&path).all(|dir| protected_directory(&dir))
        || crate::fs_util::find_executable_in("git", &path).as_deref()
            != Some(Path::new("/usr/bin/git"))
    {
        return Err("replay requires a protected executable search path with system Git");
    }
    verify_packaged_codex(scripts, protected_file)?;
    if [
        "BASH_ENV",
        "ENV",
        "CDPATH",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "CODEX_API_KEY",
        "OPENAI_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "OPENAI_ACCESS_TOKEN",
        "LOOM_RESUME_SESSION_ID",
        "LOOM_RESUME_PROMPT",
    ]
    .iter()
    .any(|key| env(key).is_some_and(|value| !value.is_empty()))
    {
        return Err("conflicting replay shell, credential or session inputs");
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Check<String> {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.env_clear()
        .envs(git_env(root)?)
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

/// The stage can update refs and objects, but cannot replace the local
/// transport configuration. Reject includes (even inactive conditionals)
/// and per-worktree configuration so no later branch or file creation can
/// introduce an additional, stage-writable config source.
fn verify_git_config(root: &Path, is_protected: impl Fn(&Path) -> bool) -> Check<()> {
    let git_dir = root.join(".git");
    let config = git_dir.join("config");
    if !is_protected(&config) {
        return Err("replay requires protected local Git configuration");
    }
    // A stage-writable .git directory could otherwise acquire a commondir
    // marker after the check, redirecting Git to another config and object
    // store. Pin it to itself with a protected marker or protect its absence.
    let common = git_dir.join("commondir");
    let common_pinned = match common.symlink_metadata() {
        Ok(_) => {
            is_protected(&common)
                && fs::read_to_string(&common)
                    .is_ok_and(|text| matches!(text.as_str(), "." | ".\n"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => protected_directory(&git_dir),
        Err(_) => false,
    };
    if !common_pinned {
        return Err("replay requires a protected Git common directory binding");
    }
    let keys = git(
        root,
        &[
            "config",
            "--file",
            ".git/config",
            "--no-includes",
            "--null",
            "--name-only",
            "--list",
        ],
    )?;
    if keys.split_terminator('\0').any(|key| {
        key.starts_with("include.")
            || key.starts_with("includeif.")
            || key == "extensions.worktreeconfig"
    }) {
        return Err("replay Git configuration must be self-contained");
    }
    // Git's legacy .git/remotes/origin and .git/branches/origin files are
    // fallback URL sources if the remote has no URL in local config.
    if !keys
        .split_terminator('\0')
        .any(|key| key == "remote.origin.url")
    {
        return Err("replay Git origin must be declared in protected local configuration");
    }
    Ok(())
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
        if &self.process != process {
            return Err("worker process identity mismatch");
        }
        self.verify_record(profile, now)
    }

    fn verify_record(&self, profile: &str, now: i64) -> Check<()> {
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

    fn verify_repository(&self, repo: Option<OsString>) -> Check<()> {
        if repo.is_some_and(|value| !value.is_empty() && value != self.repository.as_str()) {
            return Err("replay forge repository mismatch");
        }
        Ok(())
    }

    fn pin_repository(&self, command: &mut Command) -> Check<()> {
        self.verify_repository(super::super::child_env(command, "LOOM_REPO"))?;
        command.env("LOOM_REPO", &self.repository);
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
        self.verify_repository(env("LOOM_REPO"))?;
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

    fn verify_auth(&self, home: &Path, admission: bool) -> Check<()> {
        let err = "reserved account credential binding mismatch";
        let auth = home.join("auth.json");
        if self.auth_file.path != auth {
            return Err(err);
        }
        let file = open_control(&auth).map_err(|_| err)?;
        let before = file.metadata().map_err(|_| err)?;
        if !before.is_file()
            || !(1..=MAX_AUTH_BYTES).contains(&before.len())
            || before.mode() & 0o077 != 0
            || (before.dev(), before.ino()) != (self.auth_file.device, self.auth_file.inode)
        {
            return Err(err);
        }

        if admission
            && (before.uid() != self.stage_uid
                || !home.parent().is_some_and(protected_directory)
                || !immutable(&file))
        {
            return Err(
                "reserved account credential and profile path require supervisor protection",
            );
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

    fn verify_inputs(
        &self,
        scripts: &Path,
        home: &Path,
        daemon: &Path,
        admission: bool,
    ) -> Check<()> {
        if self.codex_home.path != home
            || !self.codex_home.matches(home)
            || !home
                .symlink_metadata()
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
        self.verify_auth(home, admission)?;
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
        self.verify_hook_process(&current, &profile, chrono::Utc::now().timestamp(), |pid| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
        })
    }

    fn verify_hook_process(
        &self,
        current: &Process,
        profile: &str,
        now: i64,
        read_stat: impl Fn(u32) -> std::io::Result<String>,
    ) -> Check<()> {
        let bound = &self.process;
        let same_kernel = current.boot_id == bound.boot_id
            && current.pid_namespace == bound.pid_namespace
            && current.mount_namespace == bound.mount_namespace
            && current.net_namespace == bound.net_namespace;
        if current.pid == bound.pid
            || !same_kernel
            || !has_worker_ancestor(current.pid, bound, read_stat)?
        {
            return Err("worker process identity mismatch");
        }
        self.verify_record(profile, now)
    }

    fn verify_bound(
        &self,
        cwd: &Path,
        scripts: &Path,
        env: impl Fn(&str) -> Option<OsString>,
        admission: bool,
    ) -> Check<()> {
        let home = self.selected_home(cwd, &env)?;
        if admission {
            verify_exec_environment(scripts, &env)?;
            // Protect the configuration before reading the effective origin.
            verify_git_config(cwd, protected_file)?;
        }
        self.verify_clone(cwd, &env)?;
        self.verify_inputs(scripts, &home, Path::new("/proc/self/exe"), admission)?;
        if ![&self.daemon.path, &self.selector.path, &self.adapter.path]
            .into_iter()
            .all(|p| protected_file(p))
        {
            return Err("runtime controls require protected files and parents");
        }
        self.verify_time(chrono::Utc::now().timestamp())
    }

    /// Pin the clone's project-layer boundary. The root-owned .git directory
    /// and its HEAD marker remain in place while Git updates other metadata.
    /// The empty immutable .codex prevents a project source from appearing.
    fn verify_project_controls(&self) -> Check<()> {
        let err =
            "replay clone requires a protected Git root and an empty immutable .codex directory";
        if !protected_file(&self.git_dir.path.join("HEAD")) {
            return Err(err);
        }
        let dot = self.workspace.path.join(".codex");
        let dir = open_control(&dot).map_err(|_| err)?;
        if !dir.metadata().is_ok_and(|m| m.is_dir() && m.uid() == 0)
            || !immutable(&dir)
            || !dot
                .read_dir()
                .is_ok_and(|mut entries| entries.next().is_none())
        {
            return Err(err);
        }
        Ok(())
    }

    fn scripts(&self) -> Check<&Path> {
        self.adapter.path.parent().ok_or("missing packaged adapter")
    }

    fn verify_replay_controls(&self, scripts: &Path) -> Check<()> {
        verify_no_system_config(Path::new("/etc"), protected_directory)?;
        verify_guard_bundle(scripts, protected_file, protected_directory)?;
        self.verify_project_controls()?;
        verify_protected_controls(&self.codex_home.path)
    }
}

/// The Docker seal has no system or managed Codex configuration layer.
/// Replay must establish the same absence under a protected /etc, including
/// rejecting an unreadable entry or a dangling symlink.
fn verify_no_system_config(etc: &Path, is_protected: impl FnOnce(&Path) -> bool) -> Check<()> {
    if !is_protected(etc)
        || !etc
            .join("codex")
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("replay requires protected /etc with no system Codex configuration");
    }
    Ok(())
}

/// Verify the paths from which the adapter and replay bridge load code.
fn verify_guard_bundle(
    scripts: &Path,
    is_protected_file: impl Fn(&Path) -> bool,
    is_protected_directory: impl Fn(&Path) -> bool,
) -> Check<()> {
    use crate::tokens_pool::private_workspace::bundle::sealed_assets;
    let err = "replay hooks require a protected, readable runtime bundle";
    let bundle = scripts.parent().ok_or(err)?;
    // This runs under the restricted stage identity. A protected file can
    // still be unreadable to Bash (e.g. root-owned mode 0600) or denied by
    // AppArmor. Open it, after proving its name is protected, to check access.
    let readable = |path: &Path| is_protected_file(path) && open_control(path).is_ok();
    if !is_protected_directory(&scripts.join("lib"))
        || !is_protected_directory(&bundle.join("hooks"))
        || !sealed_assets()
            .chain([
                "scripts/spawn-worker.sh",
                "scripts/spawn-codex.sh",
                "scripts/lib/locate-daemon-bin.sh",
                "scripts/lib/repo-root.sh",
                // Captured dispatch and the memory scope source these (#16272).
                "scripts/lib/spawn-codex-headless.sh",
                "scripts/lib/agent-scope.sh",
                "scripts/lib/systemd-user.sh",
                "scripts/lib/bounded-run.sh",
                "roles/builder.json",
                "roles/judge.json",
            ])
            .all(|name| readable(&bundle.join(name)))
    {
        return Err(err);
    }
    // The protected directories keep optional helpers' absence stable.
    for name in [
        "scripts/lib/classify-error.sh",
        "scripts/lib/expand-role-prompt.sh",
        "scripts/lib/sandbox-wrap.sh",
        "scripts/lib/script-helper.sh",
        "hooks/roll-pause.sh",
    ] {
        let path = bundle.join(name);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) if readable(&path) => {}
            _ => return Err(err),
        }
    }
    Ok(())
}

/// Every control file in `codex_home` is a root-owned, non-writable regular
/// file with `FS_IMMUTABLE_FL` set. The stage can write session state in
/// `codex_home`, but cannot modify, unlink or rename over these controls.
pub(crate) fn verify_protected_controls(codex_home: &Path) -> Check<()> {
    use crate::tokens_pool::private_workspace::bundle::PROFILE_CONTROLS;
    for name in PROFILE_CONTROLS {
        let path = codex_home.join(name);
        let file =
            open_control(&path).map_err(|_| "profile control file is missing or unreadable")?;
        let meta = file
            .metadata()
            .map_err(|_| "profile control file is unreadable")?;
        if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err("profile control file must be root-owned and read-only");
        }
        if !immutable(&file) {
            return Err("profile control file is not immutable");
        }
    }
    Ok(())
}

/// Authenticate the signed replay launch record on descriptor 3 and prove its
/// kernel, process, workspace, forge, account and immutable profile-control
/// bindings for `codex-hooks verify --allow-sealed`.
pub(crate) fn verify_for_hooks(codex_home: &Path, launch_dir: &Path) -> Check<String> {
    let record = launch_record()?;
    record.verify_hook_kernel()?;
    if launch_dir != record.workspace.path
        || std::env::current_dir().ok().as_deref() != Some(launch_dir)
        || codex_home != record.codex_home.path
    {
        return Err("replay hook workspace or reserved profile mismatch");
    }
    check_git_env(launch_dir, std::env::vars_os())?;
    if std::env::var_os("LOOM_REPO").as_deref() != Some(record.repository.as_ref()) {
        return Err("replay forge repository mismatch");
    }
    let scripts = record.scripts()?;
    record.verify_bound(launch_dir, scripts, |key| std::env::var_os(key), true)?;
    record.verify_replay_controls(scripts)?;
    record.verify_time(chrono::Utc::now().timestamp())?;
    let bridge = scripts
        .parent()
        .ok_or("missing packaged bridge")?
        .join("hooks/guard-codex-bridge.sh");
    hook_command(&bridge, launch_dir, &record.daemon.path, &record.role)
}

fn hook_command(bridge: &Path, workspace: &Path, daemon: &Path, role: &str) -> Check<String> {
    fn quote(path: &Path) -> Check<String> {
        let text = path
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or("unsupported replay hook path")?;
        Ok(crate::shell_quote::shell_quote(text))
    }

    Ok(format!(
        "exec /usr/bin/env -u BASH_ENV -u ENV -u CDPATH LOOM_DAEMON_SELF_BIN={} LOOM_ROLE={} /bin/bash {} --project-root {} --loom-hook-version 1 --replay-protected",
        quote(daemon)?,
        crate::shell_quote::shell_quote(role),
        quote(bridge)?,
        quote(workspace)?
    ))
}

fn launch_record() -> Check<Record> {
    // Reopening descriptor 3 starts at offset zero with a CLOEXEC handle.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/proc/self/fd/3")
        .map_err(|_| "missing launch record")?;
    authenticate(file, &issuer()?)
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

    pub(super) fn workspace(&self) -> &Path {
        &self.record.workspace.path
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
    pub(super) fn hold(&self, command: &mut Command) -> Check<()> {
        self.record.verify_kernel()?;
        pin_git_env(command, self.workspace())?;
        self.record.pin_repository(command)?;
        command
            .env("LOOM_WORKSPACE", self.workspace())
            .env("LOOM_DAEMON_SELF_BIN", &self.record.daemon.path)
            .envs(crate::tokens_pool::private_workspace::bundle::POLICY);
        let cwd = std::env::current_dir().map_err(|_| "workspace unavailable")?;
        let cwd = command.get_current_dir().unwrap_or(&cwd);
        self.record.verify_bound(
            cwd,
            &self.scripts,
            |key| super::super::child_env(command, key),
            true,
        )?;
        self.record.verify_replay_controls(&self.scripts)?;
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

pub(super) fn launch(args: &WorkerArgs, admission: bool) -> Check<Launch> {
    let record = launch_record()?;
    let scripts = args
        .scripts_dir
        .as_deref()
        .ok_or("missing packaged selector")?;
    let cwd = std::env::current_dir().map_err(|_| "workspace unavailable")?;
    record.verify_kernel()?;
    record.verify_bound(&cwd, scripts, |key| std::env::var_os(key), admission)?;
    if admission {
        record.verify_replay_controls(scripts)?;
    }
    Ok(Launch {
        record,
        scripts: scripts.to_path_buf(),
        worker_args: args.args.clone(),
    })
}

pub(super) fn check(args: &WorkerArgs) -> Check<()> {
    launch(args, false).map(|_| ())
}

#[cfg(test)]
mod tests;
