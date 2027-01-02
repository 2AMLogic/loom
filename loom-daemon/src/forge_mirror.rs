//! Discovery reads from a GitHub state mirror, and the pull of its change
//! stream (2AMLogic/2am#4367 P5).
//!
//! A state mirror is an operator-run service that holds, per repo, what the
//! fleet asks about (issues and PRs with their labels, state, author and body;
//! check outcomes per head) kept current from GitHub App webhooks and a slow
//! reconcile. Every repo's entry carries its **freshness watermark**
//! (`last_event_at`, `last_reconciled_at`, `served_at`). It also serves a
//! per-repo, sequence-numbered **change stream** that a consumer pulls with its
//! own cursor.
//!
//! # Config
//!
//! `forge.mirror` in the effective config (a fleet-wide value goes in the
//! fleet tier, a canary in one host's tier), the same tiering as
//! [`crate::forge_gateway`]:
//!
//! ```json
//! "forge": { "mirror": {
//!   "origin": "https://events.example.com",
//!   "keyRef": "ssm:///events/keys/host-a",
//!   "region": "example-region-1",
//!   "maxStalenessSecs": 600
//! } }
//! ```
//!
//! `keyRef` (`key_ref` is accepted too) is `file:<path>` or `ssm://<parameter>`
//! ([`crate::key_ref::KeyRef`], read by [`crate::aws_ssm`]; `awsProfile` names
//! a profile in the default `~/.aws` files, unset is the instance role, and an
//! invalid one refuses `ssm://` reads): the key is
//! read into memory and sent only as `Authorization: Bearer`, never in argv,
//! a log line, a span or a status surface. `maxStalenessSecs` (default
//! [`DEFAULT_MAX_STALENESS_SECS`], clamped to
//! `[`[`MIN_STALENESS_SECS`]`, `[`MAX_STALENESS_CEILING_SECS`]`]`) is the
//! worklist's staleness bound. `loom.discovery.stale_repos` counts every
//! worklist repo with no usable event or reconcile time, or whose newest
//! such time is older than the bound. This includes refused repos. A vouched
//! repo with status `ok` can still supply rows when stale. The worker
//! treats their PR heads as unverified and holds Builder dispatch for that repo.
//! `changePollSecs` (default [`DEFAULT_CHANGE_POLL_SECS`]) is how often the
//! change stream is pulled.
//!
//! # What it changes when set
//!
//! - **Discovery reads** ([`crate::discovery`]). In `worklist` mode the worker
//!   requests one worklist per step tick. The default `direct` mode lists per repo.
//! - **Change stream** ([`wake`]). The worker persists a cursor per repo and
//!   records change-to-pull latency. The fleet captain uses its own cursors
//!   to refresh queue entries for changed repos from the worklist.
//!
//! # What it never changes
//!
//! Reads that gate a write. Claim, label-transition and merge reads stay on
//! the gateway or the forge: the
//! worklist ([`crate::discovery`]) is the only mirror read that serves
//! discovery.
//!
//! # Break-glass
//!
//! Unsetting `forge.mirror` selects per-repo listings on the worker. The
//! router can still use a live gateway profile for the repo's owner. The
//! worker clears [`active`] and stops pulling changes at its next
//! [`CHECK_INTERVAL`] refresh.
//! The captain resolves its own mirror when it starts its queue feed.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::aws_ssm::{AwsAccess, AwsProfile};
use crate::key_ref::KeyRef;

pub mod client;
pub mod wake;

#[cfg(test)]
mod tests;

/// How a mirror request ended, as the `outcome` label of
/// `loom.forge.mirror.reads`. Only change-stream requests are counted
/// (`caller = wake`); the worklist read has its own tick-span facts
/// (`loom.discovery.worklist.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The mirror answered.
    Hit,
    /// A request failed (transport, status, auth, malformed).
    Error,
}

impl Outcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Error => "error",
        }
    }
}

/// Why the mirror cannot hold a repo: it is not known to be on `github.com`
/// (#18139).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OffMirror {
    /// The repo is on this GitHub host, which its listings name.
    Host(String),
    /// A Gitea repo, an unresolved SSH alias or a slug GitHub does not allow.
    /// Listed by its slug alone, with a separate cache key.
    Unverified(String),
    /// A GitHub repo whose remotes are on several hosts, with nothing to say
    /// which one `gh` named it from. It is not listed: its slug alone could
    /// reach another forge's repo.
    Ambiguous,
}

impl OffMirror {
    /// What caches key the repo under, before its slug.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Host(name) | Self::Unverified(name) => name,
            Self::Ambiguous => "ambiguous",
        }
    }
}

const GITHUB: &str = "github.com";

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Why the mirror cannot hold the repo `slug` resolved for the workspace at
/// `root`, or `None` for a `github.com` repo (#18139).
///
/// A repo is `github.com`'s only when everything that places it says so: the
/// forge `root` is configured for, `GH_HOST` when it is set, and, unless
/// `LOOM_REPO` named the slug, the remote `gh` resolved it from
/// ([`crate::forge_repo_facts::host_of`]), which need not be `origin`. A slug
/// GitHub does not allow is refused: the mirror would reject the whole
/// request that named it.
#[must_use]
pub fn off_mirror(root: &std::path::Path, slug: &str) -> Option<OffMirror> {
    use crate::forge_repo_facts::Host;
    let host = if env_value("LOOM_REPO").as_deref() == Some(slug) {
        Some(Host::Api(GITHUB.to_string()))
    } else {
        crate::forge_repo_facts::host_of(root, slug)
    };
    let forge = crate::forge_cmd::detect_forge(Some(root));
    if forge != crate::forge_cmd::ForgeType::GitHub {
        let name = host.map(|h| h.name().to_owned()).filter(|h| h != GITHUB);
        return Some(OffMirror::Unverified(
            name.unwrap_or_else(|| format!("{forge:?}").to_ascii_lowercase()),
        ));
    }
    let named = env_value("GH_HOST").map(|h| h.to_ascii_lowercase());
    if let Some(host) = named.filter(|h| h != GITHUB) {
        return Some(OffMirror::Host(host));
    }
    match host {
        None => Some(OffMirror::Ambiguous),
        Some(Host::UnresolvedSsh(alias)) => Some(OffMirror::Unverified(format!("ssh:{alias}"))),
        Some(Host::Api(host)) if host != GITHUB => Some(OffMirror::Host(host)),
        Some(Host::Api(host)) => (!valid_slug(slug)).then_some(OffMirror::Unverified(host)),
    }
}

/// The lowercase `owner/name` of the repo the workspace at `root` works on
/// (`LOOM_REPO`, else the one `gh` resolves, as the step gather's registry
/// does), or `None` when the mirror cannot hold it ([`off_mirror`]). Makes no
/// forge read.
#[must_use]
pub fn resolve_repo(root: &std::path::Path) -> Option<String> {
    let slug = env_value("LOOM_REPO").or_else(|| crate::forge_repo_facts::remembered_slug(root))?;
    off_mirror(root, &slug)
        .is_none()
        .then(|| slug.to_ascii_lowercase())
}

/// `owner/name` as GitHub allows them: the shared slug rule plus GitHub's
/// stricter owner rule (the mirror is github.com-only).
#[must_use]
pub fn valid_slug(slug: &str) -> bool {
    crate::forge_slug::valid_github_slug(slug)
}

/// The config block.
pub const CONFIG_KEY: &str = "forge.mirror";

/// Default worklist bound for listing freshness and `loom.discovery.stale_repos`.
pub const DEFAULT_MAX_STALENESS_SECS: u64 = 600;

/// The bound's floor: below this a healthy mirror would count stale between
/// two deliveries.
pub const MIN_STALENESS_SECS: u64 = 30;

/// The bound's ceiling: ADR-0021's hard cap on discovery staleness ("never
/// more than 15 minutes").
pub const MAX_STALENESS_CEILING_SECS: u64 = 15 * 60;

/// Default change-stream pull cadence.
pub const DEFAULT_CHANGE_POLL_SECS: u64 = 30;

/// Change-stream pull cadence bounds.
pub const MIN_CHANGE_POLL_SECS: u64 = 10;
pub const MAX_CHANGE_POLL_SECS: u64 = 300;

/// How often the block is re-read.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How often the key is re-read even when nothing changed, so a rotation
/// (a store edit plus apply) is picked up.
const KEY_REFRESH: Duration = crate::credential_preflight::GITHUB_APP_REFRESH_INTERVAL;

/// `forge.mirror`, validated. Holds a key *location*, never a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorConfig {
    /// The mirror's host (`https://` is implied).
    pub host: String,
    /// Where the subscriber key is read.
    pub key_ref: KeyRef,
    /// `forge.mirror.region` for an `ssm://` ref, when set.
    pub region: Option<String>,
    /// `forge.mirror.awsProfile`: the identity an `ssm://` ref is read as
    /// (unset: the instance role; invalid: `ssm://` refs are refused).
    pub aws_profile: AwsProfile,
    /// The age bound for worklist evidence and `loom.discovery.stale_repos`.
    pub max_staleness: Duration,
    /// The change-stream pull cadence.
    pub change_poll: Duration,
}

impl MirrorConfig {
    /// A stable digest of what the active state depends on, the key excluded.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{:?}|{:?}|{:?}|{}|{}",
            self.host,
            self.key_ref,
            self.region,
            self.aws_profile,
            self.max_staleness.as_secs(),
            self.change_poll.as_secs()
        )
    }
}

fn secs_field(
    block: &serde_json::Map<String, Value>,
    names: &[&str],
    default: u64,
    (lo, hi): (u64, u64),
    warnings: &mut Vec<String>,
) -> u64 {
    let Some((name, raw)) = names
        .iter()
        .find_map(|n| block.get(*n).map(|v| (*n, v)))
        .filter(|(_, v)| !v.is_null())
    else {
        return default;
    };
    match raw.as_u64() {
        Some(v) if (lo..=hi).contains(&v) => v,
        Some(v) => {
            let clamped = v.clamp(lo, hi);
            warnings.push(format!(
                "{CONFIG_KEY}.{name} = {v} is outside [{lo}, {hi}]; using {clamped}"
            ));
            clamped
        }
        None => {
            warnings.push(format!(
                "{CONFIG_KEY}.{name} must be a whole number of seconds; using {default}"
            ));
            default
        }
    }
}

/// Parse `forge.mirror` from the effective config. `None` when it is absent,
/// `null`, or unusable (with the reasons).
#[must_use]
pub fn parse(effective: &Value) -> (Option<MirrorConfig>, Vec<String>) {
    let mut warnings = Vec::new();
    let block = match crate::config_resolver::get_path(effective, CONFIG_KEY) {
        None | Some(Value::Null) => return (None, warnings),
        Some(Value::Object(m)) => m,
        Some(_) => {
            warnings.push(format!("{CONFIG_KEY} must be an object; the mirror stays off"));
            return (None, warnings);
        }
    };
    let host = match block
        .get("origin")
        .and_then(Value::as_str)
        .map(|o| crate::key_ref::https_host(o, "the mirror"))
    {
        Some(Ok(h)) => h,
        Some(Err(e)) => {
            warnings.push(format!("{CONFIG_KEY}.origin: {e}; the mirror stays off"));
            return (None, warnings);
        }
        None => {
            warnings.push(format!("{CONFIG_KEY}.origin is required; the mirror stays off"));
            return (None, warnings);
        }
    };
    let key_ref = match block
        .get("keyRef")
        .or_else(|| block.get("key_ref"))
        .map(|v| v.as_str().map(KeyRef::parse))
    {
        Some(Some(Ok(r))) => r,
        Some(Some(Err(e))) => {
            warnings.push(format!("{CONFIG_KEY}.keyRef: {e}; the mirror stays off"));
            return (None, warnings);
        }
        Some(None) => {
            warnings.push(format!("{CONFIG_KEY}.keyRef must be a string; the mirror stays off"));
            return (None, warnings);
        }
        None => {
            warnings.push(format!("{CONFIG_KEY}.keyRef is required; the mirror stays off"));
            return (None, warnings);
        }
    };
    let region = match block.get("region") {
        None | Some(Value::Null) => None,
        Some(Value::String(r)) if crate::aws_ssm::valid_region(r.trim()) => {
            Some(r.trim().to_string())
        }
        Some(other) => {
            warnings.push(format!(
                "{CONFIG_KEY}.region must be an AWS region name, not {other}; ignored"
            ));
            None
        }
    };
    let aws_profile = crate::aws_ssm::parse_aws_profile(block, CONFIG_KEY, &mut warnings);
    let max_staleness = secs_field(
        block,
        &["maxStalenessSecs", "max_staleness_secs"],
        DEFAULT_MAX_STALENESS_SECS,
        (MIN_STALENESS_SECS, MAX_STALENESS_CEILING_SECS),
        &mut warnings,
    );
    let change_poll = secs_field(
        block,
        &["changePollSecs", "change_poll_secs"],
        DEFAULT_CHANGE_POLL_SECS,
        (MIN_CHANGE_POLL_SECS, MAX_CHANGE_POLL_SECS),
        &mut warnings,
    );
    (
        Some(MirrorConfig {
            host,
            key_ref,
            region,
            aws_profile,
            max_staleness: Duration::from_secs(max_staleness),
            change_poll: Duration::from_secs(change_poll),
        }),
        warnings,
    )
}

// ---------------------------------------------------------------------------
// The live mirror in this process
// ---------------------------------------------------------------------------

/// The mirror this process reads, as the last refresh left it.
#[derive(Clone)]
pub struct Active {
    /// `https://<host>` (a loopback `http://` origin only in tests).
    pub base_url: String,
    key: String,
    /// The age bound for worklist evidence and `loom.discovery.stale_repos`.
    pub max_staleness: Duration,
    /// The change-stream pull cadence.
    pub change_poll: Duration,
}

impl std::fmt::Debug for Active {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Active")
            .field("base_url", &self.base_url)
            .field("key", &"<redacted>")
            .field("max_staleness", &self.max_staleness)
            .field("change_poll", &self.change_poll)
            .finish()
    }
}

impl Active {
    /// The active state for `cfg` with its key read.
    #[must_use]
    pub fn new(cfg: &MirrorConfig, key: String) -> Self {
        Self {
            base_url: format!("https://{}", cfg.host),
            key,
            max_staleness: cfg.max_staleness,
            change_poll: cfg.change_poll,
        }
    }

    /// A mirror this caller holds itself: its own URL, key and bounds, apart
    /// from the process-global [`active`] (a captain reading with a
    /// fleet-spanning key). `base_url` is the origin, e.g. `https://<host>`.
    #[must_use]
    pub fn with_key(
        base_url: String,
        key: String,
        max_staleness: Duration,
        change_poll: Duration,
    ) -> Self {
        Self {
            base_url,
            key,
            max_staleness,
            change_poll,
        }
    }

    /// A loopback mirror for tests.
    #[cfg(test)]
    #[must_use]
    pub fn for_test(base_url: &str, max_staleness: Duration) -> Self {
        Self {
            base_url: base_url.to_string(),
            key: "2ge_test_key_0123456789abcdef".to_string(),
            max_staleness,
            change_poll: Duration::from_secs(DEFAULT_CHANGE_POLL_SECS),
        }
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// Whether `other` is this mirror read with this key: what one answered,
    /// validator included, holds for the other (#18139).
    pub(crate) fn same_reader(&self, other: &Self) -> bool {
        self.base_url == other.base_url && self.key == other.key
    }
}

static ACTIVE: RwLock<Option<Arc<Active>>> = RwLock::new(None);

/// Set when the mirror refused the key (`401`), so the next refresh re-reads
/// it instead of waiting for [`KEY_REFRESH`].
static KEY_REJECTED: AtomicBool = AtomicBool::new(false);

/// The live mirror, or `None` while `forge.mirror` is unset (break-glass) or
/// its key cannot be read.
#[must_use]
pub fn active() -> Option<Arc<Active>> {
    ACTIVE.read().ok()?.clone()
}

/// Whether a mirror is live in this process. A caller checks this before any
/// work of its own (a thread hop, a repo resolution), so an unset mirror
/// costs one lock read.
#[must_use]
pub fn is_active() -> bool {
    ACTIVE.read().is_ok_and(|g| g.is_some())
}

pub(crate) fn set_active(active: Option<Arc<Active>>) {
    if let Ok(mut g) = ACTIVE.write() {
        *g = active;
    }
}

/// The mirror answered `401`: re-read the key on the next refresh.
pub(crate) fn note_key_rejected() {
    KEY_REJECTED.store(true, Ordering::Relaxed);
}

/// What one refresh pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassOutcome {
    /// `forge.mirror` is unset or unusable: nothing is live.
    Off,
    /// The key could not be read: nothing is live (reason never names a key).
    KeyFailed(String),
    /// The mirror is live (re)built from the config and a freshly read key.
    Active,
    /// Nothing was due.
    Unchanged,
}

/// Reads a key from its ref (and region): the reason on failure never names
/// the key.
pub type KeyReader<'a> = dyn Fn(&KeyRef, &AwsAccess<'_>) -> Result<String, String> + 'a;

/// Read `cfg`'s key through `read_key`, resolving the AWS region it needs.
fn read_cfg_key(cfg: &MirrorConfig, read_key: &KeyReader<'_>) -> Result<String, String> {
    let region = match &cfg.key_ref {
        KeyRef::Ssm(_) => crate::aws_ssm::resolve_region(cfg.region.as_deref(), &|k| {
            std::env::var(k).ok().filter(|v| !v.is_empty())
        }),
        KeyRef::File(_) => None,
    };
    let aws = AwsAccess {
        region: region.as_deref(),
        profile: &cfg.aws_profile,
    };
    read_key(&cfg.key_ref, &aws)
}

/// The mirror `effective` configures, with its key read, apart from the
/// process-global [`active`] (a caller that runs its own feed, e.g. the
/// fleet-dispatch captain). `Ok(None)` while `forge.mirror` is unset or
/// unusable; `Err` names why the key could not be read (never the key).
///
/// # Errors
///
/// The key reader's reason.
pub fn build_active(effective: &Value, read_key: &KeyReader<'_>) -> Result<Option<Active>, String> {
    let (cfg, warnings) = parse(effective);
    for w in warnings {
        log::warn!("forge_mirror: {w} — 2am#4367");
    }
    let Some(cfg) = cfg else {
        return Ok(None);
    };
    let key = read_cfg_key(&cfg, read_key)?;
    Ok(Some(Active::new(&cfg, key)))
}

/// The refresh loop's memory between passes.
#[derive(Debug, Default)]
pub struct Refresher {
    fingerprint: Option<String>,
    key_at: Option<Instant>,
    logged: HashSet<String>,
    /// After a failed key read: the config it failed for, how many reads in a
    /// row failed, and when the next is allowed ([`key_retry_delay`]).
    failed: Option<(String, u32, Instant)>,
}

/// The first retry after a failed key read.
pub const KEY_RETRY_BASE: Duration = Duration::from_secs(60);

/// The longest wait between key reads that keep failing.
pub const KEY_RETRY_CAP: Duration = Duration::from_secs(15 * 60);

/// How long to wait after the `n`th failed key read in a row (`n` >= 1):
/// 60 s, doubling, capped at 15 minutes, so a key that cannot be read does
/// not respawn the AWS CLI every refresh.
#[must_use]
pub fn key_retry_delay(n: u32) -> Duration {
    KEY_RETRY_BASE
        .saturating_mul(1u32 << n.saturating_sub(1).min(10))
        .min(KEY_RETRY_CAP)
}

impl Refresher {
    fn log_once(&mut self, key: String, f: impl FnOnce(&str)) {
        if self.logged.insert(key.clone()) {
            f(&key);
        }
    }

    /// One pass against `effective`, with the key reader injected.
    pub fn pass_with(
        &mut self,
        effective: &Value,
        now: Instant,
        read_key: &KeyReader<'_>,
    ) -> PassOutcome {
        let (cfg, warnings) = parse(effective);
        for w in warnings {
            self.log_once(w, |w| log::warn!("forge_mirror: {w} — 2am#4367"));
        }
        let Some(cfg) = cfg else {
            if self.fingerprint.take().is_some() {
                log::info!("forge_mirror: worker mirror client disabled — 2am#4367");
            }
            self.key_at = None;
            self.failed = None;
            set_active(None);
            return PassOutcome::Off;
        };
        let fp = cfg.fingerprint();
        let rejected = KEY_REJECTED.swap(false, Ordering::Relaxed);
        let due = self.fingerprint.as_deref() != Some(fp.as_str())
            || self
                .key_at
                .is_none_or(|at| now.duration_since(at) >= KEY_REFRESH)
            || rejected
            || !is_active();
        if !due {
            return PassOutcome::Unchanged;
        }
        // A key that failed for this same config waits out its backoff; a
        // config change retries at once.
        if let Some((failed_fp, _, retry_at)) = &self.failed {
            if *failed_fp == fp && now < *retry_at {
                return PassOutcome::Unchanged;
            }
        }
        match read_cfg_key(&cfg, read_key) {
            Ok(key) => {
                if self.fingerprint.as_deref() != Some(fp.as_str()) {
                    log::info!(
                        "forge_mirror: worker mirror client ready for {}, staleness bound {}s, \
                         change poll interval {}s — 2am#4367",
                        cfg.host,
                        cfg.max_staleness.as_secs(),
                        cfg.change_poll.as_secs()
                    );
                }
                self.fingerprint = Some(fp);
                self.key_at = Some(now);
                self.failed = None;
                set_active(Some(Arc::new(Active::new(&cfg, key))));
                PassOutcome::Active
            }
            Err(e) => {
                // Keep the fingerprint unset so a later pass retries, after
                // the backoff for this config.
                let n = match &self.failed {
                    Some((f, n, _)) if *f == fp => n.saturating_add(1),
                    _ => 1,
                };
                self.failed = Some((fp, n, now + key_retry_delay(n)));
                self.fingerprint = None;
                self.key_at = None;
                set_active(None);
                self.log_once(format!("the mirror key could not be read: {e}"), |m| {
                    log::warn!("forge_mirror: {m}; the mirror stays off — 2am#4367");
                });
                PassOutcome::KeyFailed(e)
            }
        }
    }

    /// One pass for the workspace at `ws` against its live config.
    pub fn pass(&mut self, ws: &std::path::Path, now: Instant) -> PassOutcome {
        let effective = crate::config_resolver::resolve_effective_config(ws);
        self.pass_with(&effective, now, &|r, aws| r.read(aws, CONFIG_KEY))
    }
}
