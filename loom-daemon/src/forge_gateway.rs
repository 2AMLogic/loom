//! Forge reads through the `github-read` gateway (2AMLogic/2am#4367 P4).
//!
//! The gateway is a transparent read relay: for any request it returns what
//! GitHub would return to the App installation token it mints for that
//! request. A caller authenticates with a gateway key, one per (caller,
//! owner), and stock `gh` (>= 2.100.0) reaches it through `api_host` in the
//! profile's `hosts.yml`. Writes, git and releases never use it (a release
//! read with no reader pool behind it reads on the writer, #17515).
//!
//! # Config
//!
//! `forge.gateway` in the effective config (a fleet-wide value goes in the
//! fleet tier, a canary in one host's tier):
//!
//! ```json
//! "forge": { "gateway": {
//!   "origin": "https://github-proxy.example.com",
//!   "keyRefs": {
//!     "acme":  "file:/home/ubuntu/.loom/github-gateway/acme.key",
//!     "other": "ssm:///github-proxy/profiles/relay-host-other/key"
//!   }
//! } }
//! ```
//!
//! `keyRefs` (`key_refs` is accepted too) names, per owner, where that
//! owner's key is read: `file:<path>` (an owner-only file outside every
//! checkout) or `ssm://<parameter>` (the AWS CLI, decrypted). The key itself
//! never appears in config, argv, a log line or a span: it is read into
//! memory and written only into the profile's `hosts.yml` (0600, in a 0700
//! directory). An owner with no key ref keeps today's routing.
//!
//! `forge.gateway.git.keyRefs` (`key_refs` accepted too) names, per owner,
//! where that owner's **Git-read** key is read (#14935): the key of a
//! Git-enabled read profile on the relay's git transport (a routed `read`
//! profile with a `repos` list — the relay API profiles of `keyRefs` have
//! no Git access). Private-seat preparation clones and fetches through it
//! ([`crate::tokens_pool::private_workspace`]); an owner with no entry
//! keeps today's direct Git path.
//!
//! # What changes when it is set
//!
//! [`refresh`] (every [`CHECK_INTERVAL`]) publishes one read profile per
//! configured owner at `.loom/gh-config-gateway/<owner>/`, with `api_host` set, and
//! rewrites `api_host` every time it rewrites `hosts.yml`. The configured owner
//! set is published before resolving any keys, so a missing profile continues
//! to carry the gateway read policy in both the daemon and its child processes.
//! Then:
//!
//! - the daemon's reads ([`crate::gh_invocation::GhInvocation`] with read
//!   intent, and the conditional reads of [`crate::forge_etag_store`]) are
//!   offered the gateway profile first by [`route_read`], ahead of any
//!   host-held reader App. A gateway failure withdraws it like a reader, so
//!   the read falls back to the readers, and is shed when none is left
//!   (#12394);
//! - the agent `gh` front sends the reads it can classify to the gateway
//!   profile ([`crate::agent_gh::read_route`]); everything else stays on the
//!   session's credential (the writer);
//! - every CLI subcommand ([`enable_cli_reads`], #12389) routes its facade
//!   reads like the daemon's when it runs with [`DIR_ENV`] set to the
//!   daemon's published directory: how a host job (the fleet captain's
//!   label-drift) reads through the gateway while holding no GitHub
//!   credential of its own, and how the `loom-daemon` commands an agent
//!   session runs (`forge wait-checks`, `recover-orphans`, …) keep their
//!   reads off the writer;
//! - the writer profile is untouched: its token, no `api_host`.
//!
//! # Break-glass
//!
//! With `forge.gateway` unset, nothing is published, an existing
//! `.loom/gh-config-gateway/` is removed on the next pass, agents are not told
//! about it, and [`route_read`] is exactly [`crate::forge_identity::route_read`].
//! A failed version probe or gh below 2.100.0 disables gateway credentials.
//! The configured owners still require a reader or shed until a probe succeeds.
//!
//! The fleet store ([`crate::fleet_store`]) never *depends* on the gateway
//! (2am#15098, which replaced "never uses"): its cacheable reads (`fleet.json`
//! and the other tree/blob reads, with their `If-None-Match`) try the gateway
//! first so the relay can answer an unchanged file from its ETag cache, and a
//! gateway that is down, refuses or cannot see the repository falls back to
//! the reader pool, then — on a host with no reader pool at all — the writer.
//! On a gateway-only host, no reader behind the gateway, the cacheable read
//! is shed and the store serves its last copy instead (#17514, the break-glass
//! decision of 2am#4581; see `fleet_store::gh`). Still exempt, and never
//! routed through the gateway: the fresh claim read (a claim must not be
//! answered from a relay cache), every store write, and the
//! repository-visibility probe.
//!
//! Residual risk: fallback covers a gateway that is *down*, not one that
//! answers *wrongly*. `forge.gateway` can be set in the per-repo fleet tier,
//! which is materialized from this very store's `fleet.json`, so a gateway
//! serving a stale `fleet.json` that still says it is on cannot be unset by
//! editing the store alone. The store-independent unset is the host-local
//! `.loom-local/local.json` (`"forge": {"gateway": null}`), which outranks
//! the fleet tier ([`crate::config_resolver::resolve_effective_config`]).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::forge_identity::{ExhaustCause, Placement, RouteDecision, RouteRequest};

#[path = "forge_gateway/outage.rs"]
pub mod outage;
#[path = "forge_gateway/publish.rs"]
mod publish;
#[path = "forge_gateway/session.rs"]
pub mod session;
pub(crate) use publish::probe_gh_version as publish_probe_gh_version;
pub use publish::{
    gateway_hosts_yaml, parse_gh_version, profile_api_host, publish_profile, refresh, safe_base,
    teardown, DaemonPublisher, Deps, GhVersion, PassOutcome, Refresher, GATEWAY_CONFIG_YAML,
    MIN_GH_VERSION,
};

#[cfg(test)]
#[path = "forge_gateway/tests.rs"]
mod tests;

/// The config block.
pub const CONFIG_KEY: &str = "forge.gateway";

/// The app id a gateway route carries through the reader chain: withdrawals,
/// spans and the `reader:<app>@<owner>` bucket label name it like a reader.
pub const GATEWAY_APP_ID: &str = "gateway";

/// Exported to agent sessions while the gateway is configured: the directory
/// holding the owner policy and any per-owner profiles. Absent (or removed)
/// otherwise. Dispatched
/// roles get it from [`crate::launch_env::apply_launch_env`] (#12207).
pub const DIR_ENV: &str = "LOOM_GH_GATEWAY_DIR";

/// `gh`'s update check is a request to `api.github.com` on its own schedule;
/// the daemon and every agent run with it off.
pub const NO_UPDATE_NOTIFIER_ENV: &str = "GH_NO_UPDATE_NOTIFIER";

/// How often [`refresh`] re-reads the config.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// The `.loom/` subdirectory holding the profiles. Distinct from
/// `gh-config-by-owner/` so the bucket-book probes, the writer and reader
/// publications and their path classifier never see a gateway profile, and
/// named `gh-config-*` on purpose: the deployed `.gitignore` block
/// (`.loom/gh-config-*/`) and every stager's credential refusal
/// (`.loom/gh-config` as a prefix) already cover it, so a profile's key can
/// never be committed, even by a stale install (#7818).
pub const DIR_NAME: &str = "gh-config-gateway";

// The key ref and the SSM read are shared with `forge.mirror`
// (crate::key_ref, crate::aws_ssm); re-exported so this module's callers and
// tests keep their paths.
pub use crate::aws_ssm::{
    first_line, parse_aws_profile, resolve_region, ssm_args, ssm_command, valid_aws_profile,
    valid_region, AwsAccess, AwsProfile, AWS_IDENTITY_ENV,
};
pub use crate::key_ref::{valid_key, KeyRef};

/// `forge.gateway`, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayConfig {
    /// The `api_host` every read profile gets.
    pub api_host: String,
    /// Owner (lowercased) → where its key is read.
    pub key_refs: BTreeMap<String, KeyRef>,
    /// Owner (lowercased) → where its **Git-read** key is read
    /// (`forge.gateway.git.keyRefs`, #14935): a Git-enabled read profile's
    /// key, apart from the relay API keys of `key_refs`, which have no Git
    /// access. An owner with no entry keeps today's direct Git path.
    pub git_key_refs: BTreeMap<String, KeyRef>,
    /// `forge.gateway.region`: the AWS region `ssm://` refs are read in,
    /// when set (else the environment's, [`resolve_region`]).
    pub region: Option<String>,
    /// `forge.gateway.awsProfile`: a named profile for `ssm://` reads, for
    /// a host whose relay-key grant is not its instance role. Unset, the
    /// read runs as the instance role; invalid, `ssm://` refs are refused
    /// ([`crate::aws_ssm`]).
    pub aws_profile: AwsProfile,
}

impl GatewayConfig {
    /// A stable digest of what the profiles depend on, keys excluded.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{:?}|{:?}|{:?}|{:?}",
            self.api_host, self.key_refs, self.git_key_refs, self.region, self.aws_profile
        )
    }
}

/// The `api_host` of `origin`: `https://host` or a bare `host`, no path,
/// port or credentials, and never GitHub itself (that would send a gateway
/// key to GitHub).
///
/// # Errors
///
/// A reason the origin is refused.
pub fn api_host_of(origin: &str) -> Result<String, String> {
    crate::key_ref::https_host(origin, "the gateway")
}

/// Parse `forge.gateway` from the effective config. `None` when it is
/// absent, `null`, or unusable (with the reasons).
#[must_use]
pub fn parse(effective: &Value) -> (Option<GatewayConfig>, Vec<String>) {
    let mut warnings = Vec::new();
    let block = match crate::config_resolver::get_path(effective, CONFIG_KEY) {
        None | Some(Value::Null) => return (None, warnings),
        Some(Value::Object(m)) => m,
        Some(_) => {
            warnings.push(format!("{CONFIG_KEY} must be an object; the gateway stays off"));
            return (None, warnings);
        }
    };
    let api_host = match block.get("origin").and_then(Value::as_str).map(api_host_of) {
        Some(Ok(h)) => h,
        Some(Err(e)) => {
            warnings.push(format!("{CONFIG_KEY}.origin: {e}; the gateway stays off"));
            return (None, warnings);
        }
        None => {
            warnings.push(format!("{CONFIG_KEY}.origin is required; the gateway stays off"));
            return (None, warnings);
        }
    };
    let refs = block.get("keyRefs").or_else(|| block.get("key_refs"));
    let Some(Value::Object(refs)) = refs else {
        warnings
            .push(format!("{CONFIG_KEY}.keyRefs must map owner -> key ref; the gateway stays off"));
        return (None, warnings);
    };
    let mut key_refs = BTreeMap::new();
    for (owner, spec) in refs {
        if owner.starts_with('_') {
            continue; // a `_note` key
        }
        if !crate::forge_bucket_book::valid_owner(owner) {
            warnings.push(format!("{CONFIG_KEY}.keyRefs: {owner} is not an owner; dropped"));
            continue;
        }
        match spec.as_str().map(KeyRef::parse) {
            Some(Ok(r)) => {
                key_refs.insert(owner.to_ascii_lowercase(), r);
            }
            Some(Err(e)) => warnings.push(format!("{CONFIG_KEY}.keyRefs.{owner}: {e}; dropped")),
            None => {
                warnings.push(format!("{CONFIG_KEY}.keyRefs.{owner} must be a string; dropped"))
            }
        }
    }
    if key_refs.is_empty() {
        warnings.push(format!("{CONFIG_KEY}.keyRefs names no usable owner; the gateway stays off"));
        return (None, warnings);
    }
    let git_key_refs = parse_git_key_refs(block, &mut warnings);
    let region = match block.get("region") {
        None | Some(Value::Null) => None,
        Some(Value::String(r)) if valid_region(r.trim()) => Some(r.trim().to_string()),
        Some(other) => {
            warnings.push(format!(
                "{CONFIG_KEY}.region must be an AWS region name, not {other}; ignored"
            ));
            None
        }
    };
    let aws_profile = parse_aws_profile(block, CONFIG_KEY, &mut warnings);
    (
        Some(GatewayConfig {
            api_host,
            key_refs,
            git_key_refs,
            region,
            aws_profile,
        }),
        warnings,
    )
}

/// The config key the Git-read key refs are named by in errors.
pub const GIT_REFS_KEY: &str = "forge.gateway.git.keyRefs";

/// `forge.gateway.git.keyRefs` (`key_refs` accepted): owner → where that
/// owner's **Git-read** key is read (#14935). The Git-enabled read profile
/// of the relay's git transport is a profile edit and a key apart from the
/// relay API keys, so its refs live in their own sub-block; an empty or
/// absent block leaves every owner on today's direct Git path. The gateway
/// as a whole stays on for API reads either way.
fn parse_git_key_refs(
    block: &serde_json::Map<String, Value>,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, KeyRef> {
    let Some(git) = block.get("git") else {
        return BTreeMap::new();
    };
    let refs = match git {
        Value::Null => return BTreeMap::new(),
        Value::Object(git) => git.get("keyRefs").or_else(|| git.get("key_refs")),
        other => {
            warnings.push(format!(
                "{CONFIG_KEY}.git must be an object, not {other}; Git reads keep today's direct path"
            ));
            return BTreeMap::new();
        }
    };
    let Some(Value::Object(refs)) = refs else {
        warnings.push(format!(
            "{GIT_REFS_KEY} must map owner -> key ref; Git reads keep today's direct path"
        ));
        return BTreeMap::new();
    };
    let mut key_refs = BTreeMap::new();
    for (owner, spec) in refs {
        if owner.starts_with('_') {
            continue; // a `_note` key
        }
        if !crate::forge_bucket_book::valid_owner(owner) {
            warnings.push(format!("{GIT_REFS_KEY}: {owner} is not an owner; dropped"));
            continue;
        }
        match spec.as_str().map(KeyRef::parse) {
            Some(Ok(r)) => {
                key_refs.insert(owner.to_ascii_lowercase(), r);
            }
            Some(Err(e)) => warnings.push(format!("{GIT_REFS_KEY}.{owner}: {e}; dropped")),
            None => warnings.push(format!("{GIT_REFS_KEY}.{owner} must be a string; dropped")),
        }
    }
    if key_refs.is_empty() {
        warnings.push(format!(
            "{GIT_REFS_KEY} names no usable owner; Git reads keep today's direct path"
        ));
    }
    key_refs
}

/// `<workspace>/.loom/gh-config-gateway`.
#[must_use]
pub fn base_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".loom").join(DIR_NAME)
}

/// The owner a `…/.loom/gh-config-gateway/<owner>` directory is the profile of.
#[must_use]
pub fn owner_of_profile_dir(dir: &Path) -> Option<String> {
    let owner = dir.file_name()?.to_str()?;
    let parent = dir.parent()?;
    let is_base = parent.file_name()? == DIR_NAME
        && parent.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new(".loom"));
    (is_base && crate::forge_bucket_book::valid_owner(owner)).then(|| owner.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Which profiles are live in this process
// ---------------------------------------------------------------------------

/// The daemon's configured publication, including when no profile is usable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Active {
    pub base: PathBuf,
    /// The owners whose profiles the daemon last published successfully.
    pub owners: BTreeSet<String>,
    /// Every configured owner, updated before profile refresh begins.
    configured_owners: BTreeSet<String>,
}

impl Active {
    fn configured(base: PathBuf, cfg: &GatewayConfig) -> Self {
        Self {
            base,
            configured_owners: cfg.key_refs.keys().cloned().collect(),
            owners: BTreeSet::new(),
        }
    }
}

/// `Some` once this process runs the refresh loop (the daemon): from then on
/// only what it published routes, whatever the environment says.
static DAEMON: OnceLock<RwLock<Option<Active>>> = OnceLock::new();

/// A front adopts the published policy independently of permission to use a
/// credential. A missing or revoked `gh-ok` disables every profile, even for
/// a process that adopted the base before a failed refresh.
#[derive(Debug)]
struct Front {
    base: PathBuf,
    gh: Option<PathBuf>,
    foreign_version_ok: OnceLock<bool>,
}

impl Front {
    fn profiles_usable(&self) -> bool {
        self.gh
            .as_deref()
            .is_some_and(|gh| publish::gh_marker_matches(&self.base, gh, &self.foreign_version_ok))
    }
}

static FRONT: OnceLock<Option<Front>> = OnceLock::new();

fn set_active(active: Option<Active>) {
    let lock = DAEMON.get_or_init(|| RwLock::new(None));
    if let Ok(mut g) = lock.write() {
        *g = active;
    }
}

/// The daemon's configured publication, if any.
#[must_use]
pub fn active() -> Option<Active> {
    DAEMON.get()?.read().ok()?.clone()
}

/// The front's half: adopt [`DIR_ENV`] once per process, when it names a
/// trusted publication. Only the version-checked `next_gh` may use its profiles.
/// The owner policy remains in effect during an outage ([`route_read`]).
pub fn enable_front(next_gh: &Path) {
    let _ = FRONT.set(adopted_base(std::env::var_os(DIR_ENV), Some(next_gh.to_owned())));
}

/// A CLI subcommand's half (2AMLogic/2am#4367 P4): a `loom-daemon
/// <subcommand>` run by a host job (the fleet captain's label-drift job) or
/// by an agent session (`forge wait-checks`, `recover-orphans`,
/// `check-stale-blocked`, …, #12389) is neither the daemon nor the agent
/// front, so without this its reads never see the gateway and go to
/// whatever `GH_CONFIG_DIR` it inherited — the writer. It
/// honours the owner policy in a trusted [`DIR_ENV`] ([`publish::safe_base`]).
/// A credential requires a version-checked executable. Inside an
/// agent session the facade's `gh` is the front itself, which execs the
/// next `gh` on `PATH`, so that one is checked ([`cli_base_with`]). The
/// variable names a directory, never a key. A no-op in the daemon, whose own
/// published set always wins ([`profile_for`]), and once per process (also a
/// no-op after [`enable_front`] ran in the same process); unset,
/// nothing changes. Every CLI subcommand calls it before it parses its own
/// arguments ([`enable_cli_reads`]). A recorded outage does not un-adopt the
/// base: on a host with no reader pool it is what keeps a withdrawn gateway
/// shedding instead of reading on the writer (#17514, [`route_read`]).
/// A gateway outage it hits is recorded in the worker's cache
/// ([`note_outage_from_front`]).
pub fn enable_cli() {
    if DAEMON.get().is_some() {
        return;
    }
    let dir_env = std::env::var_os(DIR_ENV).filter(|v| !v.is_empty());
    // Unset: nothing to check, and no `PATH` walk on every CLI start.
    let base = dir_env.and_then(|dir| {
        let program = crate::gh_invocation::resolver::resolve().program;
        cli_base_with(Some(dir), &program, &crate::agent_gh::next_gh::resolve)
    });
    let _ = FRONT.set(base);
}

/// The read routing every `loom-daemon <subcommand>` process gets (#12389):
/// the gateway profiles ([`enable_cli`]) and the daemon's reader pool
/// ([`crate::forge_identity::enable_front_readers`]) that its environment
/// names, so its reads go to the gateway, then a reader. Both only adopt what the daemon exported
/// ([`DIR_ENV`], [`crate::forge_identity::FRONT_ROOT_ENV`]) after the same
/// checks the agent front applies; with neither set (a host shell, a test)
/// nothing changes and every read stays on the writer.
///
/// A process that adopted either one is **reader-only** from then on
/// ([`cli_reads_reader_only`], operator ruling #12394): its routable reads
/// never fall back to the writer, they are shed and the command defers
/// ("no answer"). Fresh-before-write reads pinned with
/// [`crate::gh_invocation::GhInvocation::writer_identity`] are not routed at
/// all and keep the writer.
pub fn enable_cli_reads() {
    enable_cli();
    crate::forge_identity::enable_front_readers();
    let routed = any_live() || crate::forge_identity::front_root().is_some();
    let _ = CLI_READER_ONLY.set(DAEMON.get().is_none() && routed);
}

/// Set once by [`enable_cli_reads`]: this CLI process routes its reads and
/// may not send them to the writer.
static CLI_READER_ONLY: OnceLock<bool> = OnceLock::new();

/// Whether this process is a CLI subcommand whose reads may not use the
/// writer ([`enable_cli_reads`]). `false` in the daemon, in the agent front
/// and in any process with no read route adopted.
#[must_use]
pub fn cli_reads_reader_only() -> bool {
    CLI_READER_ONLY.get().copied().unwrap_or(false)
}

/// A tools CLI in explicit fleet mode still expects a reader when a configured
/// gateway is unavailable or its reader pool cannot serve this repository.
static REQUIRE_CLI_READER: OnceLock<()> = OnceLock::new();

pub(crate) fn require_cli_read_route() {
    let _ = REQUIRE_CLI_READER.set(());
}

pub(crate) fn cli_read_route_required() -> bool {
    REQUIRE_CLI_READER.get().is_some()
}

/// [`enable_cli`]'s decision as a test sees it: the base that would be
/// adopted for `program` (a path or a bare name looked up on `PATH`, as the
/// facade will run it), outside a front outage at `now`.
#[cfg(test)]
fn cli_base(dir_env: Option<OsString>, program: &str, now: SystemTime) -> Option<PathBuf> {
    cli_base_with(dir_env, program, &|| None)
        .filter(|front| front.profiles_usable() && !outage::front_outage_active(&front.base, now))
        .map(|front| front.base)
}

/// [`adopted_base`] with the front's `next_gh` lookup injected: when `program`
/// resolves to a `loom-daemon` (the agent `gh` front, first on an agent
/// session's `PATH`), the `gh` that will answer is the one the front execs,
/// so that is the one the daemon's marker must name.
fn cli_base_with(
    dir_env: Option<OsString>,
    program: &str,
    next_gh: &dyn Fn() -> Option<PathBuf>,
) -> Option<Front> {
    let gh = publish::canonical_program(program).and_then(|gh| {
        if gh.file_name() == Some(std::ffi::OsStr::new("loom-daemon")) {
            next_gh()
        } else {
            Some(gh)
        }
    });
    adopted_base(dir_env, gh)
}

/// A legacy publication proves its identity with the executable marker. A
/// private owner policy also applies while that executable is unavailable.
fn adopted_base(dir_env: Option<OsString>, gh: Option<PathBuf>) -> Option<Front> {
    let base = PathBuf::from(dir_env?);
    if !publish::safe_base(&base) {
        return None;
    }
    let front = Front {
        base,
        gh,
        foreign_version_ok: OnceLock::new(),
    };
    (publish::private_file(&front.base.join(publish::CONFIGURED_OWNERS)) || front.profiles_usable())
        .then_some(front)
}

/// Whether this non-daemon process adopted a gateway base, a recorded
/// outage aside: then the host has a read route beyond the session's
/// credential, so a read neither a gateway nor a reader answers is shed,
/// never run on the writer (#12394, #17514).
#[must_use]
pub fn adopted() -> bool {
    DAEMON.get().is_none()
        && FRONT
            .get()
            .and_then(Option::as_ref)
            .is_some_and(|front| front.base.is_dir())
}

/// After a read chain withdrew the gateway for an outage in a non-daemon
/// process, record it in the worker's cache so the next process skips the
/// gateway for the window. A no-op in the daemon and with no adopted base.
fn note_outage_from_front() {
    if DAEMON.get().is_some() {
        return;
    }
    if let Some(Some(front)) = FRONT.get() {
        outage::note_front_outage(&front.base);
    }
}

/// Whether any gateway profile can route in this process. `false` while
/// `forge.gateway` is unset, so callers skip even the local work of
/// classifying a call; in a non-daemon process also for the window of a
/// recorded front outage (reads the outage marker on each call).
#[must_use]
pub fn any_live() -> bool {
    match DAEMON.get() {
        Some(_) => active().is_some_and(|a| !a.owners.is_empty()),
        None => {
            FRONT
                .get()
                .and_then(Option::as_ref)
                .is_some_and(Front::profiles_usable)
                && front_outage_until(SystemTime::now()).is_none()
        }
    }
}

/// The live gateway profile directory for `owner`, if any.
#[must_use]
pub fn profile_for(owner: &str) -> Option<PathBuf> {
    if front_outage_until(SystemTime::now()).is_some() {
        return None;
    }
    match profile_status(owner) {
        ProfileStatus::Published(dir) => Some(dir),
        ProfileStatus::Unconfigured | ProfileStatus::Unavailable => None,
    }
}

/// The configured gateway's availability, independent of temporary holds.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProfileStatus {
    Unconfigured,
    Unavailable,
    Published(PathBuf),
}

/// Resolve an owner's policy and profile together. The daemon installs the
/// configured owner set before refreshing any profile; a front or CLI reads
/// the same set from the publication. Missing profiles for those owners shed
/// or fall back to readers. Older publications without the policy marker
/// still route by profile presence.
pub(crate) fn profile_status(owner: &str) -> ProfileStatus {
    let owner = owner.to_ascii_lowercase();
    if let Some(lock) = DAEMON.get() {
        let Ok(guard) = lock.read() else {
            return ProfileStatus::Unavailable;
        };
        let Some(a) = guard.as_ref() else {
            return ProfileStatus::Unconfigured;
        };
        if !a.configured_owners.contains(&owner) {
            return ProfileStatus::Unconfigured;
        }
        let dir = a.base.join(&owner);
        return if a.owners.contains(&owner) && dir.join("hosts.yml").is_file() {
            ProfileStatus::Published(dir)
        } else {
            ProfileStatus::Unavailable
        };
    }
    let Some(front) = FRONT.get().and_then(Option::as_ref) else {
        return ProfileStatus::Unconfigured;
    };
    let configured = publish::owner_configured(&front.base, &owner);
    if configured == Some(false) {
        return ProfileStatus::Unconfigured;
    }
    let dir = front.base.join(owner);
    if front.profiles_usable() && publish::safe_profile(&dir) {
        ProfileStatus::Published(dir)
    } else if configured == Some(true) {
        ProfileStatus::Unavailable
    } else {
        ProfileStatus::Unconfigured
    }
}

fn front_outage_until(now: SystemTime) -> Option<SystemTime> {
    if DAEMON.get().is_some() {
        return None;
    }
    outage::front_outage_until(&FRONT.get()?.as_ref()?.base, now)
}

/// The variables an agent session gets: `GH_NO_UPDATE_NOTIFIER=1` always,
/// [`DIR_ENV`] while the gateway is configured (even with no usable profile),
/// and the reader root
/// ([`crate::forge_identity::FRONT_ROOT_ENV`]) the front's served reads fall
/// back to. `None` removes a variable.
///
/// In the daemon, [`DIR_ENV`] is what it published, so an inherited value can
/// never route. Anywhere else (the `loom-daemon worker` process
/// `spawn-worker.sh` starts and then `exec`s into the agent) it is the value
/// this process inherited from the daemon, when that is still a
/// [`publish::safe_base`]. Before #12207 such a process computed `None`
/// here, having published nothing itself, and stripped the variable from
/// every dispatched agent: the front's reads then all went to the writer.
#[must_use]
pub fn agent_env() -> Vec<(&'static str, Option<OsString>)> {
    let gateway = match DAEMON.get() {
        Some(_) => active().map(|a| a.base.into_os_string()),
        None => inherited_base(std::env::var_os(DIR_ENV)),
    };
    vec![
        (NO_UPDATE_NOTIFIER_ENV, Some(OsString::from("1"))),
        (DIR_ENV, gateway),
        (
            crate::forge_identity::FRONT_ROOT_ENV,
            crate::forge_identity::agent_reader_root(),
        ),
    ]
}

/// A non-daemon spawner's [`DIR_ENV`]: `inherited` when it names a
/// [`publish::safe_base`], else `None`.
fn inherited_base(inherited: Option<OsString>) -> Option<OsString> {
    inherited.filter(|v| !v.is_empty() && publish::safe_base(Path::new(v)))
}

/// Whether the front may trust a profile directory it was pointed at by its
/// environment (a gateway or a reader `GH_CONFIG_DIR`): see
/// [`publish::safe_profile`].
#[must_use]
pub fn trusted_profile(dir: &Path) -> bool {
    publish::safe_profile(dir)
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

/// The read router the facade and the conditional reads use: the gateway
/// profile for the repo's owner when one is live and not withdrawn, else
/// [`crate::forge_identity::route_read`] unchanged.
///
/// A withdrawn gateway with no reader pool behind it is
/// [`ExhaustCause::Withdrawn`], not [`RouteDecision::NoPool`]: "no pool"
/// sends every read to the writer, and the gateway's outage withdrawal
/// (#12101) would then put a gateway-only host's deferrable reads on the
/// dispatch App for as long as it lasts (2026-10-15). That holds in a
/// non-daemon process too (#17514): the agent `gh` front and a CLI
/// subcommand started during a recorded front outage adopt their base
/// all the same ([`FRONT`]), so for them the gateway is *withdrawn* until
/// the marker's instant, never absent — the host-held readers that used to
/// answer in that window are not coming back (2AMLogic/2am#4815).
#[must_use]
pub fn route_read(req: &RouteRequest<'_>, now: SystemTime) -> RouteDecision {
    let gateway_until = match gateway_decision(req, now, &profile_status) {
        reader @ RouteDecision::Reader { .. } => return reader,
        RouteDecision::Exhausted { until, .. } => Some(until),
        RouteDecision::NoPool => None,
    };
    let pool = crate::forge_identity::route_read(req, now);
    let pool = match pool {
        // The gateway was part of this route. A non-primary gateway hold
        // must veto the stronger proof from the readers behind it.
        RouteDecision::Exhausted {
            until,
            cause: ExhaustCause::GraphqlPrimaryBudget,
        } if gateway_until.is_some()
            && (crate::forge_read_pool::is_withdrawn_at(GATEWAY_APP_ID, now)
                || crate::forge_identity::repo_withdrawn_at(
                    GATEWAY_APP_ID,
                    req.owner_repo,
                    now,
                )
                || !crate::forge_identity::route::primary_graphql_withdrawn_at(
                    GATEWAY_APP_ID,
                    crate::credential_preflight::owner_of_nwo(req.owner_repo),
                    now,
                )) =>
        {
            RouteDecision::Exhausted {
                until,
                cause: ExhaustCause::Budget,
            }
        }
        decision => decision,
    };
    match (req.cooldown(GATEWAY_APP_ID, now), gateway_until, &pool) {
        (Some(_), Some(gateway_until), RouteDecision::Exhausted { until, .. })
            if gateway_until < *until =>
        {
            return RouteDecision::Exhausted {
                until: gateway_until,
                cause: ExhaustCause::Withdrawn,
            };
        }
        _ => {}
    }
    match past_withdrawn_gateway(pool, gateway_until) {
        RouteDecision::NoPool if cli_read_route_required() => RouteDecision::Exhausted {
            until: now + crate::forge_read_pool::DEFAULT_WITHDRAWAL,
            cause: ExhaustCause::Unavailable,
        },
        decision => decision,
    }
}

/// The reader pool's answer `pool`, unless it is [`RouteDecision::NoPool`]
/// while the owner's gateway is withdrawn until `gateway_until`: then an
/// [`ExhaustCause::Withdrawn`] exhaustion until then.
#[must_use]
pub fn past_withdrawn_gateway(
    pool: RouteDecision,
    gateway_until: Option<SystemTime>,
) -> RouteDecision {
    match (pool, gateway_until) {
        (RouteDecision::NoPool, Some(until)) => RouteDecision::Exhausted {
            until,
            cause: ExhaustCause::Withdrawn,
        },
        (pool, _) => pool,
    }
}

/// The gateway can serve this request again when every applicable hold ends.
fn withdrawn_until(owner: &str, req: &RouteRequest<'_>, now: SystemTime) -> Option<SystemTime> {
    [
        req.cooldown(GATEWAY_APP_ID, now),
        crate::forge_read_pool::withdrawn_until(GATEWAY_APP_ID, now),
        crate::forge_identity::repo_withdrawn_until(GATEWAY_APP_ID, req.owner_repo, now),
        crate::forge_read_pool::scoped_withdrawal_until(GATEWAY_APP_ID, owner, req.resource, now),
        front_outage_until(now),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// The gateway's answer for `req`, with the profile lookup injected.
#[must_use]
pub fn decide(
    req: &RouteRequest<'_>,
    now: SystemTime,
    lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<RouteDecision> {
    match gateway_decision(req, now, &|owner| match lookup(owner) {
        Some(dir) => ProfileStatus::Published(dir),
        None => ProfileStatus::Unconfigured,
    }) {
        reader @ RouteDecision::Reader { .. } => Some(reader),
        _ => None,
    }
}

/// Resolve the gateway once per read. Both the facade and the fleet store
/// need to distinguish an eligible profile under a hold from an absent one.
pub(crate) fn gateway_decision(
    req: &RouteRequest<'_>,
    now: SystemTime,
    lookup: &dyn Fn(&str) -> ProfileStatus,
) -> RouteDecision {
    if !crate::forge_identity::route::is_github(req.host) {
        return RouteDecision::NoPool;
    }
    let owner = crate::credential_preflight::owner_of_nwo(req.owner_repo).to_ascii_lowercase();
    if owner.is_empty() {
        return RouteDecision::NoPool;
    }
    let dir = match lookup(&owner) {
        ProfileStatus::Published(dir) => dir,
        ProfileStatus::Unavailable => {
            return RouteDecision::Exhausted {
                until: now + crate::forge_read_pool::DEFAULT_WITHDRAWAL,
                cause: ExhaustCause::Withdrawn,
            };
        }
        ProfileStatus::Unconfigured => return RouteDecision::NoPool,
    };
    if let Some(until) = withdrawn_until(&owner, req, now) {
        return RouteDecision::Exhausted {
            until,
            cause: ExhaustCause::Withdrawn,
        };
    }
    RouteDecision::Reader {
        dir,
        app_id: GATEWAY_APP_ID.to_string(),
        placement: Placement::Home,
    }
}

/// `decision`, unless it is the gateway: then the reader pool's answer for
/// `req`. For a read rerunning past a gateway fault that did not withdraw it
/// ([`outage::Fault::Rerun`]), so the rerun reaches the readers before the
/// writer.
#[must_use]
pub fn past_gateway(
    decision: RouteDecision,
    req: &RouteRequest<'_>,
    now: SystemTime,
) -> RouteDecision {
    match decision {
        RouteDecision::Reader { ref app_id, .. } if app_id == GATEWAY_APP_ID => {
            crate::forge_identity::route_read(req, now)
        }
        other => other,
    }
}

/// The `route` label of a `loom.forge.calls` row: `gateway` for a call the
/// gateway served, `direct_read` for a read that reached GitHub directly (a
/// reader App or the writer: the leak a classifier gap shows up as), and
/// `direct` for everything else.
#[must_use]
pub fn route_label(cred_kind: &str, read: bool) -> &'static str {
    if cred_kind == publish::CRED_KIND {
        "gateway"
    } else if read {
        "direct_read"
    } else {
        "direct"
    }
}

/// The closed `route` vocabulary (ingest validation).
pub const ROUTES: &[&str] = &["gateway", "direct_read", "direct", "none"];

/// The credential kind a gateway profile books as.
pub use publish::CRED_KIND;
