//! Publishing the gateway read profiles: the daemon's refresh pass, the gh
//! version gate, and the profile files themselves.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{base_dir, parse, set_active, Active, GatewayConfig, KeyRef, CHECK_INTERVAL};

/// The credential kind (`tk`) a gateway profile's rows carry.
pub const CRED_KIND: &str = "gateway";

/// Below this, `gh` ignores `api_host` without a word and would send the
/// gateway key to `api.github.com`.
pub const MIN_GH_VERSION: GhVersion = GhVersion(2, 100, 0);

/// How often the profiles are rewritten even when nothing changed, so a
/// rotated key (a store edit plus apply) is picked up.
const REPUBLISH: Duration = crate::credential_preflight::GITHUB_APP_REFRESH_INTERVAL;

/// The file beside the profiles naming the `gh` the daemon version-checked.
pub(super) const GH_MARKER: &str = "gh-ok";

/// The configured owner policy, atomically published before touching any
/// profile. Contains only lowercased owner names, one per line. A leading dot
/// keeps the filename distinct from every valid GitHub owner.
pub(super) const CONFIGURED_OWNERS: &str = ".configured-owners";

/// `gh --version` deadline: it never touches the network.
const GH_VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// A `gh` release, `MAJOR.MINOR.PATCH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GhVersion(pub u32, pub u32, pub u32);

impl std::fmt::Display for GhVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The version in `gh --version` output (`gh version 2.102.0 (2026-…)`).
#[must_use]
pub fn parse_gh_version(out: &str) -> Option<GhVersion> {
    let line = out.lines().next()?;
    let mut words = line.split_whitespace();
    words.find(|w| *w == "version")?;
    let v = words.next()?.trim_start_matches('v');
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(str::parse::<u32>);
    let (a, b, c) = (parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?);
    Some(GhVersion(a, b, c))
}

/// What a pass needs from the outside world (tests inject it).
pub trait Deps {
    /// The `gh` the daemon runs, canonicalized, and its version.
    fn gh(&self, base: &Path) -> Option<(PathBuf, GhVersion)>;
    /// Read an owner's key.
    ///
    /// # Errors
    ///
    /// A reason that never contains the key.
    fn read_key(&self, r: &KeyRef, aws: &super::AwsAccess<'_>) -> Result<String, String>;
}

pub(crate) struct RealDeps;

impl Deps for RealDeps {
    fn gh(&self, base: &Path) -> Option<(PathBuf, GhVersion)> {
        let program = crate::gh_invocation::resolver::resolve().program;
        let path = canonical_program(&program)?;
        Some((path, probe_gh_version(Path::new(&program), base)?))
    }

    fn read_key(&self, r: &KeyRef, aws: &super::AwsAccess<'_>) -> Result<String, String> {
        r.read(aws, super::CONFIG_KEY)
    }
}

/// `program` (a path, or a bare name looked up on `PATH`), canonicalized.
pub(super) fn canonical_program(program: &str) -> Option<PathBuf> {
    let p = Path::new(program);
    let found = if p.components().count() > 1 {
        Some(p.to_path_buf())
    } else {
        crate::fs_util::find_executable_on_path(program)
    }?;
    std::fs::canonicalize(found).ok()
}

/// Probe `gh --version` directly with no forge credentials and a bounded
/// deadline. Used by container workers (and cross-OS container mounts where
/// the host's recorded `gh` path does not exist inside the Linux container)
/// to prove `gh >= MIN_GH_VERSION` before routing through the gateway.
#[must_use]
pub(crate) fn probe_gh_version(gh: &Path, base: &Path) -> Option<GhVersion> {
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

    // The base itself holds no profile. Naming it also keeps the workers'
    // App wrapper from minting a token for this local probe.
    let out = GhInvocation::new(
        Operation::new("gh.version"),
        AccessIntent::Read,
        GhTarget::None,
        GH_VERSION_TIMEOUT,
    )
    .program(gh.to_str()?)
    .arg("--version")
    .gh_config_dir(Some(base))
    .without_token_env()
    .gateway_exempt()
    .run();
    parse_gh_version(&String::from_utf8_lossy(&out.ok_output()?.stdout))
}

/// Whether `base`'s marker names `gh` (canonicalized), or — when the host's
/// recorded path does not exist in this filesystem (e.g. a macOS host's
/// `/opt/homebrew/bin/gh` mounted into a Linux session container whose `gh`
/// is `/usr/bin/gh`) — `gh` itself reports at least [`MIN_GH_VERSION`].
/// When the recorded path *does* exist, only an exact canonical match passes,
/// so a second, unverified `gh` on the same host is still rejected.
#[must_use]
pub(super) fn gh_marker_matches(
    base: &Path,
    gh: &Path,
    foreign_version_ok: &OnceLock<bool>,
) -> bool {
    if !private_file(&base.join(GH_MARKER)) {
        return false;
    }
    let Ok(recorded) = std::fs::read_to_string(base.join(GH_MARKER)) else {
        return false;
    };
    let recorded = recorded.trim();
    if recorded.is_empty() {
        return false;
    }
    let Ok(canon) = std::fs::canonicalize(gh) else {
        return false;
    };
    if canon.to_string_lossy() == recorded {
        return true;
    }
    !Path::new(recorded).exists()
        && *foreign_version_ok
            .get_or_init(|| probe_gh_version(&canon, base).is_some_and(|v| v >= MIN_GH_VERSION))
}

/// Whether `path` is a real (non-symlink) directory owned by a trusted uid
/// that no other user can write to: what the daemon publishes (0700).
fn private_dir(path: &Path) -> bool {
    owned_and_closed(path, true)
}

/// As [`private_dir`], for a regular file (the daemon writes 0600).
pub(super) fn private_file(path: &Path) -> bool {
    owned_and_closed(path, false)
}

/// Outside a container, only the effective uid is trusted. Inside a Docker
/// container (`/.dockerenv`), Docker Desktop on macOS presents host bind
/// mounts as uid 0 while the worker runs as uid 1000 (`loom`), so uid 0 is
/// accepted there alongside `euid` (still requiring `mode & 0o022 == 0`).
pub(super) const fn uid_trusted(uid: u32, euid: u32, in_container: bool) -> bool {
    uid == euid || (in_container && uid == 0)
}

fn owned_and_closed(path: &Path, dir: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let kind = if dir { m.is_dir() } else { m.is_file() };
    // SAFETY: geteuid only reads the caller's effective user id.
    let euid = unsafe { libc::geteuid() };
    kind && uid_trusted(m.uid(), euid, Path::new("/.dockerenv").exists()) && m.mode() & 0o022 == 0
}

/// Whether a consumer other than the daemon may trust `base` (the value of
/// `LOOM_GH_GATEWAY_DIR`): the shape the daemon publishes ([`base_dir`]),
/// and a base directory it alone could have written. A private owner policy
/// can stand alone while no `gh` has passed validation. A legacy publication
/// requires its private `gh-ok` marker. Neither accepts an unsafe marker.
/// The front and a CLI subcommand share this one check.
#[must_use]
pub fn safe_base(base: &Path) -> bool {
    let outage = base.join(super::outage::FRONT_OUTAGE);
    let outage_ok = match std::fs::symlink_metadata(&outage) {
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        Ok(_) => private_file(&outage),
    };
    let marker = base.join(GH_MARKER);
    let marker_ok = match std::fs::symlink_metadata(&marker) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            private_file(&base.join(CONFIGURED_OWNERS))
        }
        _ => private_file(&marker),
    };
    base.file_name().is_some_and(|n| n == super::DIR_NAME)
        && base
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == ".loom")
        && private_dir(base)
        && marker_ok
        && outage_ok
}

/// The configured owner's policy, when a publication has the policy file.
/// Older publications have only the profile directories. An unreadable policy
/// in an adopted base cannot establish that an owner is unconfigured.
pub(super) fn owner_configured(base: &Path, owner: &str) -> Option<bool> {
    let path = base.join(CONFIGURED_OWNERS);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Ok(_) if private_file(&path) => Some(
            std::fs::read_to_string(path)
                .map_or(true, |owners| owners.lines().any(|line| line == owner)),
        ),
        _ => Some(true),
    }
}

/// Whether a consumer may trust the published profile `dir` (`<base>/<owner>`)
/// and its `hosts.yml`: neither a symlink, both ours and closed to others.
#[must_use]
pub fn safe_profile(dir: &Path) -> bool {
    private_dir(dir) && private_file(&dir.join("hosts.yml"))
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassOutcome {
    /// `forge.gateway` is unset (or unusable): nothing is published.
    Off,
    /// `gh` is missing or below [`MIN_GH_VERSION`]: no gateway credential is published.
    GhTooOld(Option<GhVersion>),
    /// Profiles (re)written for `owners`; `failed` could not be.
    Published {
        owners: Vec<String>,
        failed: Vec<String>,
    },
    /// Nothing was due.
    Unchanged,
}

/// The refresh loop's memory between passes.
#[derive(Debug, Default)]
pub struct Refresher {
    fingerprint: Option<String>,
    at: Option<Instant>,
    published: BTreeSet<String>,
    logged: HashSet<String>,
    /// The `gh` (path, version) the last successful pass published with, so a
    /// replaced `gh` is reported on the next refresh (#12147).
    gh_seen: Option<(PathBuf, GhVersion)>,
}

impl Refresher {
    fn log_once(&mut self, key: String, f: impl FnOnce(&str)) {
        if self.logged.insert(key.clone()) {
            f(&key);
        }
    }

    /// The `gh` the last successful pass published with.
    #[must_use]
    pub fn gh_seen(&self) -> Option<&(PathBuf, GhVersion)> {
        self.gh_seen.as_ref()
    }

    /// One pass for the workspace at `ws` against its live config.
    pub fn pass(&mut self, ws: &Path, now: Instant) -> PassOutcome {
        let effective = crate::config_resolver::resolve_effective_config(ws);
        self.pass_with(ws, &effective, now, &RealDeps)
    }

    /// [`Refresher::pass`] with the config and the outside world injected.
    pub fn pass_with(
        &mut self,
        ws: &Path,
        effective: &Value,
        now: Instant,
        deps: &dyn Deps,
    ) -> PassOutcome {
        let base = base_dir(ws);
        let (cfg, warnings) = parse(effective);
        for w in warnings {
            self.log_once(w, |w| log::warn!("forge_gateway: {w} — 2am#4367"));
        }
        let Some(cfg) = cfg else {
            if self.fingerprint.take().is_some() || base.exists() {
                log::info!(
                    "forge_gateway: forge.gateway is unset; removing the gateway read profiles, \
                     reads use the readers and the writer as before — 2am#4367"
                );
            }
            self.off(&base);
            return PassOutcome::Off;
        };
        let fp = cfg.fingerprint();
        let missing = !base.join(CONFIGURED_OWNERS).is_file()
            || !base.join(GH_MARKER).is_file()
            || self
                .published
                .iter()
                .any(|o| !base.join(o).join("hosts.yml").is_file());
        let due = self.fingerprint.as_deref() != Some(fp.as_str())
            || self.at.is_none_or(|at| now.duration_since(at) >= REPUBLISH)
            || missing;
        if !due {
            return PassOutcome::Unchanged;
        }
        self.fingerprint = Some(fp);
        self.at = Some(now);
        let mut active = Active::configured(base, &cfg);
        active.owners = self
            .published
            .intersection(&active.configured_owners)
            .cloned()
            .collect();
        if let Err(e) = install_owner_policy(&active, &cfg) {
            return self.publication_failed(active, &e);
        }
        let gh = deps.gh(&active.base);
        let seen = gh.as_ref().map(|(_, v)| *v);
        let Some((gh_path, version)) = gh.filter(|(_, v)| *v >= MIN_GH_VERSION) else {
            let shown = seen.map_or_else(|| "unknown".to_string(), |v| v.to_string());
            self.log_once(format!("gh {shown}"), |_| {
                log::warn!(
                    "forge_gateway: forge.gateway is set but gh is {shown}, below \
                     {MIN_GH_VERSION} (older gh ignores api_host); configured owners use readers or shed \
                     until gh passes validation — 2am#4367"
                );
            });
            self.withdraw_profiles(active);
            return PassOutcome::GhTooOld(seen);
        };
        if let Err(e) = publish_gh_marker(&active.base, &gh_path) {
            return self.publication_failed(active, &e);
        }
        self.publish_all(active, &cfg, &gh_path, version, deps)
    }

    /// Keep the configured policy in both views when there is no credential
    /// we can offer. Revoke the executable marker before cleaning up profiles.
    fn withdraw_profiles(&mut self, mut active: Active) {
        self.published.clear();
        active.owners.clear();
        let base = active.base.clone();
        set_active(Some(active));
        if private_dir(&base) {
            if let Err(e) = revoke_gh_marker(&base) {
                log::warn!("forge_gateway: cannot revoke the gh marker in {}: {e}", base.display());
            }
            remove_strays(&base, &self.published);
        }
    }

    fn publication_failed(&mut self, active: Active, e: &std::io::Error) -> PassOutcome {
        self.log_once(
            format!("cannot publish gateway policy in {}: {e}", active.base.display()),
            |m| {
                log::warn!("forge_gateway: {m}");
            },
        );
        self.at = None;
        let failed = active.configured_owners.iter().cloned().collect();
        self.withdraw_profiles(active);
        PassOutcome::Published {
            owners: Vec::new(),
            failed,
        }
    }

    fn publish_all(
        &mut self,
        mut active: Active,
        cfg: &GatewayConfig,
        gh_path: &Path,
        version: GhVersion,
        deps: &dyn Deps,
    ) -> PassOutcome {
        let wrote = write_all(&active.base, cfg, deps);
        for (owner, why) in &wrote.failed {
            self.log_once(format!("{owner}: {why}"), |m| {
                log::warn!(
                    "forge_gateway: no gateway profile for {m}; that owner's reads use \
                     readers or shed — 2am#4367"
                );
            });
        }
        let owners = wrote.owners;
        let failed: Vec<String> = wrote.failed.into_iter().map(|(owner, _)| owner).collect();
        let set: BTreeSet<String> = owners.iter().cloned().collect();
        // The version is re-probed on every due pass; what used to hide an
        // upgraded `gh` was this line logging only when the owner set moved.
        let gh_now = (gh_path.to_path_buf(), version);
        let gh_changed = self.gh_seen.as_ref().is_some_and(|prev| *prev != gh_now);
        if gh_changed {
            log::info!(
                "forge_gateway: gh changed to {} (gh {version}) — 2am#4367",
                gh_path.display()
            );
        }
        self.gh_seen = Some(gh_now);
        if set != self.published {
            log::info!(
                "forge_gateway: gateway read profiles live for [{}] via {} (gh {version}) — 2am#4367",
                owners.join(", "),
                cfg.api_host
            );
        }
        self.published = set.clone();
        active.owners = set;
        set_active(Some(active));
        PassOutcome::Published { owners, failed }
    }

    fn off(&mut self, base: &Path) {
        set_active(None);
        self.published.clear();
        self.at = None;
        teardown(base);
    }
}

/// Install policy before a session can inherit the base. Only local marker
/// writes hold the lock. Version probes and key lookups happen outside it.
fn install_owner_policy(active: &Active, cfg: &GatewayConfig) -> std::io::Result<()> {
    let mut guard = super::DAEMON
        .get_or_init(|| RwLock::new(None))
        .write()
        .map_err(|_| std::io::Error::other("gateway state lock poisoned"))?;
    *guard = Some(active.clone());
    ensure_private_dir(&active.base)?;
    publish_policy(&active.base, cfg)?;
    if active.owners.is_empty() {
        // On cold boot even a marker left by the last daemon must be
        // revalidated before a child can use any remaining credential.
        revoke_gh_marker(&active.base)?;
    }
    Ok(())
}

fn revoke_gh_marker(base: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(base.join(GH_MARKER)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Publish the routing policy before changing any profile, even if all key
/// lookups will fail. A new front can adopt the base throughout the refresh.
pub(super) fn publish_policy(base: &Path, cfg: &GatewayConfig) -> std::io::Result<()> {
    let configured = cfg
        .key_refs
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    write_private(&base.join(CONFIGURED_OWNERS), configured.as_bytes())
}

pub(super) fn publish_gh_marker(base: &Path, gh_path: &Path) -> std::io::Result<()> {
    write_private(&base.join(GH_MARKER), gh_path.to_string_lossy().as_bytes())
}

/// [`write_all`]'s result: what a pass wrote and what it could not (with a
/// reason that never contains the key).
#[derive(Debug, Clone, Default)]
pub(super) struct WriteAll {
    pub owners: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// The profile writes of one pass, shared by the daemon's refresh loop and the
/// session publisher ([`super::session`]). Both publish the policy first.
/// Owns no process state (the daemon's `Active` set and log-once bookkeeping
/// stay with [`Refresher`]).
pub(super) fn write_all(base: &Path, cfg: &GatewayConfig, deps: &dyn Deps) -> WriteAll {
    let mut owners = Vec::new();
    let mut failed = Vec::new();
    let region = super::resolve_region(cfg.region.as_deref(), &|k| {
        std::env::var(k).ok().filter(|v| !v.is_empty())
    });
    let aws = super::AwsAccess {
        region: region.as_deref(),
        profile: &cfg.aws_profile,
    };
    for (owner, r) in &cfg.key_refs {
        let dir = base.join(owner);
        let result = deps
            .read_key(r, &aws)
            .and_then(|key| publish_profile(&dir, &key, &cfg.api_host).map_err(|e| e.to_string()));
        match result {
            Ok(()) => owners.push(owner.clone()),
            Err(why) => {
                let _ = std::fs::remove_dir_all(&dir);
                failed.push((owner.clone(), why));
            }
        }
    }
    remove_strays(base, &cfg.key_refs.keys().cloned().collect());
    WriteAll { owners, failed }
}

/// Remove every profile under `base` whose owner is not in `keep`.
fn remove_strays(base: &Path, keep: &BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.path().is_dir() && !keep.contains(&name) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Remove every gateway profile.
pub fn teardown(base: &Path) {
    if base.exists() {
        let _ = std::fs::remove_dir_all(base);
    }
}

pub(super) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Write `bytes` to `path` atomically, created 0600 (never readable by
/// others, not even for an instant).
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::fs_util::write_atomic(
        path,
        bytes,
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: false,
        },
    )
}

/// The gateway profile's `config.yml`: `version: 1` skips gh's account
/// migration (which calls `/user`). No `git_protocol`: a gateway profile is
/// never a git credential.
pub const GATEWAY_CONFIG_YAML: &str = "version: 1\n";

/// The gateway profile's `hosts.yml`: the key and `api_host`, nothing else.
/// Unlike the App profiles (`credential_preflight::gh_hosts_yaml`) it names
/// no `user` and no `git_protocol`, so `gh auth git-credential` run under it
/// has nothing to hand git, and the key cannot become a git password.
#[must_use]
pub fn gateway_hosts_yaml(key: &str, api_host: &str) -> String {
    format!("github.com:\n    oauth_token: {key}\n    api_host: {api_host}\n")
}

/// The `api_host` a published profile in `dir` names (the page walk keeps
/// its next links on it).
#[must_use]
pub fn profile_api_host(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("hosts.yml")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("api_host:"))
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
}

/// Publish one read profile: `config.yml` and a `hosts.yml` carrying `key`
/// with `api_host`, both 0600 in a 0700 `dir`. `api_host` is written every
/// time `hosts.yml` is.
///
/// # Errors
///
/// When a file cannot be written.
pub fn publish_profile(dir: &Path, key: &str, api_host: &str) -> std::io::Result<()> {
    if !super::valid_key(key) || super::api_host_of(api_host).as_deref() != Ok(api_host) {
        return Err(std::io::Error::other("refusing an invalid gateway key or api_host"));
    }
    ensure_private_dir(dir)?;
    write_private(&dir.join("config.yml"), GATEWAY_CONFIG_YAML.as_bytes())?;
    write_private(&dir.join("hosts.yml"), gateway_hosts_yaml(key, api_host).as_bytes())
}

/// One pass for `ws` (see [`Refresher`]).
pub fn refresh(state: &mut Refresher, ws: &Path) -> PassOutcome {
    state.pass(ws, Instant::now())
}

/// One publisher for the daemon's startup store read and subsequent refreshes.
/// A startup pass can outlive its time budget. Its publication must finish
/// before a periodic pass updates the same credentials and markers.
#[derive(Clone)]
pub struct DaemonPublisher {
    workspace: PathBuf,
    state: Arc<Mutex<Refresher>>,
}

impl DaemonPublisher {
    #[must_use]
    pub fn new(workspace: &Path) -> Self {
        let effective = crate::config_resolver::resolve_effective_config(workspace);
        let (config, _) = parse(&effective);
        if let Some(cfg) = config {
            let active = Active::configured(base_dir(workspace), &cfg);
            if let Err(e) = install_owner_policy(&active, &cfg) {
                log::warn!(
                    "forge_gateway: cannot publish initial policy in {}: {e}",
                    active.base.display()
                );
            }
        } else {
            set_active(None);
        }
        Self {
            workspace: workspace.to_owned(),
            state: Arc::default(),
        }
    }

    pub(crate) fn refresh(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        refresh(&mut state, &self.workspace);
    }

    /// Re-read the just-rendered fleet configuration, then check every minute.
    pub fn spawn_refresh(self) {
        tokio::spawn(async move {
            loop {
                let publisher = self.clone();
                let _ = tokio::task::spawn_blocking(move || publisher.refresh()).await;
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        });
    }
}
