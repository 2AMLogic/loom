use super::WorkerArgs;
use ed25519_dalek::{Signature, VerifyingKey};
use rustix::fs::{fcntl_get_seals, SealFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const DOMAIN: &[u8] = b"loom.2am-replay.launch.v1\0";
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

#[derive(Deserialize, PartialEq)]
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
}

pub(super) fn check(args: &WorkerArgs) -> Check<()> {
    // Reopening the fixed descriptor starts at offset zero and takes an owned
    // CLOEXEC handle. O_NONBLOCK avoids waiting on a substituted FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/proc/self/fd/3")
        .map_err(|_| "missing launch record")?;
    let record = authenticate(file, &issuer()?)?;
    let profile =
        fs::read_to_string("/proc/self/attr/current").map_err(|_| "AppArmor label unavailable")?;
    if !fs::read_to_string("/proc/self/status").is_ok_and(|s| unprivileged(&s, record.stage_uid)) {
        return Err("unprivileged replay worker required");
    }
    record.verify_process(&Process::current()?, &profile, chrono::Utc::now().timestamp())?;

    let cwd = std::env::current_dir().map_err(|_| "workspace unavailable")?;
    let home = record.selected_home(&cwd, |key| std::env::var_os(key))?;
    record.verify_clone(&cwd, |key| std::env::var_os(key))?;
    let scripts = args
        .scripts_dir
        .as_deref()
        .ok_or("missing packaged selector")?;
    record.verify_inputs(scripts, &home, Path::new("/proc/self/exe"))?;
    if ![
        &record.daemon.path,
        &record.selector.path,
        &record.adapter.path,
    ]
    .into_iter()
    .all(|p| protected_file(p))
    {
        return Err("runtime controls require protected files and parents");
    }
    record.verify_time(chrono::Utc::now().timestamp())
}

#[cfg(test)]
mod tests;
