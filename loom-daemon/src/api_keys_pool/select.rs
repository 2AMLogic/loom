//! Spawn-time account selection for the API-key pool (issues #8401, #8424).
//!
//! The ladder mirrors `spawn-claude.sh`'s / [`crate::tokens_pool::select`]'s
//! shape, minus the tiers that have no data source yet:
//!
//! | Tier | Claude OAuth pool | API-key pool |
//! |---|---|---|
//! | 0 | — | per-account concurrency cap (#8424 item 4) |
//! | 1 | `.ranking` health order | *not yet* — no health probe exists |
//! | 2 | `.allowlist` operator pin | `.allowlist` operator pin |
//! | 3 | active window or random | lowest in-flight with repo affinity, otherwise round-robin |
//!
//! Tier 1 is a deliberate, documented gap rather than a stub: until a health
//! probe exists there is nothing truthful to rank on, and an invented ordering
//! would be worse than round-robin. The tier-2/3 code below is written against
//! a filtered candidate set, so adding a health filter later is an additional
//! filter, not a restructure — which is exactly how tier 0 was added.
//!
//! # Tier 0: the cap is enforced, not merely recorded (#8424 item 4)
//!
//! An account already holding [`super::limits::AccountLimits::max_concurrent`]
//! live spawns ([`super::inflight`]) is marked
//! [`Ineligible::AtCapacity`] **before** the pin and rotation tiers run, so it
//! is *skipped in favour of another eligible account* rather than reported
//! after the fact. When every account is at its cap the selection fails closed
//! at 78 like any other empty pool — launching anyway would breach the
//! provider-side ceiling the operator declared, which is the failure the cap
//! exists to prevent.
//!
//! The ladder counts live spawns only. A role draw's reservation
//! ([`super::reservation`], #14983) holds a slot *for* a launch that is on its
//! way here, so counting it would refuse that launch; a successful selection
//! retires one instead.
//!
//! Which cap tier 0 enforces is decided by [`super::limits::effective_limits`]:
//! the host's `.limits.json` merged with the calling workspace's
//! `runtimes.apiKeyLimits` block (#14932) — the stricter value where both
//! declare one, and a block that cannot be parsed withholding the account
//! like any other unreadable pool state.
//!
//! # Model-class scoping (#8424 item 3)
//!
//! Selection takes the model the spawn asked for and resolves bad marks
//! *for that class*: an exhausted `glm-5.3-flash` allowance leaves the same
//! account's `glm-5` allowance selectable. A class-less mark still blocks
//! every class — see [`super::bad_marks`].
//!
//! # Fleet observations, read first (#16597)
//!
//! For the host's shared pool on a host in fleet mode, the selection reads
//! the captain's API-key observations before it takes any local lock, lets go
//! of the automatic marks a peer has since proved recovered, and withholds an
//! account a peer's failure holds until its reset. The host's own reasons are
//! the stronger statement — a disabled or locally marked account keeps its
//! reason, and the concurrency cap stays tier 0's — and no fleet failure
//! seen before a release this host has on record holds anything. Any failure
//! of the exchange leaves the ladder exactly as it is without it. See
//! [`super::fleet`].
//!
//! Failure is **fail-closed at exit 78** (`EX_CONFIG`), the same code and
//! operator-diagnostic shape an empty Claude pool produces — but only once a
//! provider is actually pooled on this host. A host with no pool at all keeps
//! today's behaviour (inherit the launching environment, or let the harness use
//! its own auth store), so the #8363 single-key trial path is unchanged.
//!
//! "No pool" means the provider directory **does not exist** (or holds no
//! account file). A directory that exists but cannot be read is the opposite
//! case and is an error on every path here — see
//! [`super::paths::PoolReadError`]. The same goes for the state files that
//! decide eligibility: an unreadable `.disabled`/`.allowlist` or an unparsable
//! `.bad_accounts.json` withholds accounts, it never frees them.

use std::path::{Path, PathBuf};

use crate::tokens_pool::locking::MkdirLock;
use crate::tokens_pool::repo_affinity::{repo_affinity_hash, repo_affinity_slug};
use crate::tokens_pool::{rng::Rng, rotation::next_rotation_index};

use super::inflight::{self, Lease};
use super::paths::{provider_dir, resolve_provider_root, resolve_provider_root_in, PoolReadError};
use super::registry::{
    list_provider_for_class, provider_is_pooled, read_credential, ApiKeyAccount, Credential,
    Ineligible, ALLOWLIST_FILE,
};

/// Exit code when no account is available (sysexits.h `EX_CONFIG`), identical
/// to [`crate::tokens_pool::select::EX_CONFIG`].
pub const EX_CONFIG: i32 = 78;

/// A selected account plus its credential. No `Serialize`; `Debug` redacts.
pub struct SelectedApiKey {
    pub provider: String,
    /// The account **name** — this is what may be recorded in a launch record,
    /// a journal, or a log line.
    pub name: String,
    pub credential: Credential,
    pub path: PathBuf,
    /// The pool the account was selected from, with its workspace and fleet
    /// link (#16597): what a later mark, release or publication about this
    /// launch's key must speak for, resolved here so nothing downstream has to
    /// resolve it again — or could resolve it differently.
    pub site: super::fleet::Site,
    /// This spawn's hold on the account, counted by the concurrency cap
    /// (#8424 item 4). `None` when the lease store was unusable — the spawn
    /// proceeds uncapped, see [`super::inflight`].
    ///
    /// **Dropping it does not release it**, deliberately: the ordinary caller
    /// `exec`s a harness immediately afterwards, so the lease must outlive
    /// this handle and is reaped when the owning PID dies. A caller that
    /// *supervises* the run instead should call [`Lease::release`] when it
    /// ends.
    pub lease: Option<Lease>,
}

impl std::fmt::Debug for SelectedApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectedApiKey")
            .field("provider", &self.provider)
            .field("name", &self.name)
            .field("credential", &self.credential)
            .field("path", &self.path)
            .field("lease", &self.lease.as_ref().map(Lease::path))
            .finish()
    }
}

/// Every registered account for this provider is unusable right now.
#[derive(Debug)]
pub struct EmptyApiKeyPoolError(pub String);

impl std::fmt::Display for EmptyApiKeyPoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for EmptyApiKeyPoolError {}

/// `true` when `workspace`'s effective pool holds at least one account for
/// `provider` — the signal that pool selection, and therefore fail-closed
/// behaviour, applies at all.
///
/// # Errors
/// [`PoolReadError`] when a pool directory exists but cannot be read. The spawn
/// path must turn that into exit 78, **not** into "unpooled".
pub fn is_pooled(workspace: &Path, provider: &str) -> Result<bool, PoolReadError> {
    provider_is_pooled(&resolve_provider_root(workspace, provider)?, provider)
}

/// Select one account for `provider` from `workspace`'s effective pool.
pub fn select_api_key(
    workspace: &Path,
    provider: &str,
    rng: Option<&mut Rng>,
) -> Result<SelectedApiKey, EmptyApiKeyPoolError> {
    select_api_key_for(workspace, provider, None, None, rng)
}

/// [`select_api_key`] for a caller that knows which variable the credential is
/// *for* (a profile's `credentialEnv`) and which model the spawn will ask for.
///
/// An account whose file assigns a different variable is withheld: the pool
/// namespace is only a directory name, so without this check a key registered
/// under the wrong namespace would be injected under this profile's harness
/// variable and sent to the other provider's endpoint.
///
/// `model_class` narrows bad marks to one model class (#8424 item 3) — pass
/// the model id the spawn resolved (`glm-5.3-flash`); `None` keeps the
/// account-wide behaviour, where any active mark withholds the account.
///
/// # Errors
/// [`PoolReadError`] wrapped in [`EmptyApiKeyPoolError`] when a pool directory
/// exists but cannot be read.
pub fn select_api_key_for(
    workspace: &Path,
    provider: &str,
    expected_env: Option<&str>,
    model_class: Option<&str>,
    rng: Option<&mut Rng>,
) -> Result<SelectedApiKey, EmptyApiKeyPoolError> {
    let site = super::fleet::Site::resolve(workspace, provider)
        .map_err(|e| EmptyApiKeyPoolError(e.to_string()))?;
    select_api_key_in(&site, provider, expected_env, model_class, rng)
}

/// [`select_api_key_for`] over an already-resolved [`super::fleet::Site`]: the
/// pool root, its workspace and its fleet link. Split out so the precedence
/// rule and the fleet rules are testable without the process-global
/// `LOOM_SHARED_API_KEYS_DIR`, which every concurrently running test reads.
pub fn select_api_key_in(
    site: &super::fleet::Site,
    provider: &str,
    expected_env: Option<&str>,
    model_class: Option<&str>,
    rng: Option<&mut Rng>,
) -> Result<SelectedApiKey, EmptyApiKeyPoolError> {
    let root = &site.root;
    let unreadable = |e: PoolReadError| EmptyApiKeyPoolError(e.to_string());
    // Tier 0's cap is whichever source declares it — the host's
    // `.limits.json` or the workspace's `runtimes.apiKeyLimits` block
    // (#14932). Resolved once here, where the workspace is in hand: the
    // config belongs to the caller, so it caps a shared-pool account too.
    let configured = super::limits::ConfiguredLimits::from_workspace(&site.workspace);
    // An unrecognisable model normalizes to `None` — i.e. account-wide marks,
    // today's behaviour — rather than failing the spawn.
    let model_class = model_class.and_then(super::bad_marks::normalize_model_class);

    // The fleet's observations, read before anything local is locked
    // (#16597). A slow or absent captain delays this selection by its call
    // deadline and nothing else: the capacity lock below is not held while
    // the network is asked, so another local selection is never behind it.
    // A local pool, a host without a captain and any failed read all yield an
    // empty snapshot, which holds nothing and reconciles nothing.
    let snapshot = super::fleet::Snapshot::fetch(&site.link);
    // What a peer has since proved recovered is let go here first, so the
    // listing below — which reads the marks file — already shows it gone.
    super::fleet::reconcile(site, provider, &snapshot);

    let mut accounts = list_provider_for_class(root, provider, model_class.as_deref(), &configured)
        .map_err(unreadable)?;
    if let Some(expected) = expected_env {
        for account in &mut accounts {
            let Some(actual) = account.env_name.as_deref().filter(|a| *a != expected) else {
                continue;
            };
            // Both names passed the strict `UPPER_SNAKE_CASE` check, so
            // neither can be key material.
            account.problem = Some(format!(
                "assigns {actual}, but the profile's credentialEnv is {expected}; register it \
                 with `--env-var {expected}`"
            ));
            account.ineligible = Some(Ineligible::Malformed);
        }
    }
    if accounts.is_empty() {
        return Err(EmptyApiKeyPoolError(format!(
            "No API-key accounts registered for provider {provider:?} in {}. Register one with \
             `loom-daemon api-keys add {provider} <name> --key-file <path>`.",
            root.display()
        )));
    }
    hold_for_fleet(site, provider, &snapshot, model_class.as_deref(), &mut accounts);

    let mut owned_rng;
    let rng: &mut Rng = match rng {
        Some(r) => r,
        None => {
            owned_rng = Rng::from_entropy();
            &mut owned_rng
        }
    };

    // Tier 0: per-account concurrency cap (#8424 item 4), and lowest-inflight
    // tie serialization when repo affinity is active (#18122). Held across the
    // count *and* the lease registration below, so two concurrent spawns
    // cannot both read `in_flight == cap - 1` (or `in_flight == 0` on the same
    // repo-sticky key) and both admit themselves.
    // `None` means "nothing to serialise, or the lock store is unusable" — in
    // both cases selection degrades open rather than failing.
    let affinity_slug = repo_affinity_slug(&site.workspace);
    let _cap_lock = capacity_lock(root, provider, &accounts, affinity_slug.is_some());
    mark_accounts_at_capacity(root, provider, &mut accounts);

    let eligible: Vec<&ApiKeyAccount> = accounts.iter().filter(|a| a.selectable()).collect();
    if eligible.is_empty() {
        return Err(EmptyApiKeyPoolError(exhausted_detail(provider, root, &accounts)));
    }

    // Tier 2: operator pin. An empty intersection is a stale pin, not a reason
    // to strand the spawner — fall through to the full eligible set, the same
    // fail-safe the Claude pool applies to stale advisory exclusions.
    // An allowlist that exists but cannot be read is not a stale pin — the
    // operator's restriction is unknown, so do not guess past it.
    let pinned = super::registry::read_list(root, provider, ALLOWLIST_FILE)
        .map_err(|e| EmptyApiKeyPoolError(format!("operator pin is unreadable: {e}")))?;
    let mut candidates: Vec<&ApiKeyAccount> = if pinned.is_empty() {
        eligible.clone()
    } else {
        let intersection: Vec<&ApiKeyAccount> = eligible
            .iter()
            .copied()
            .filter(|a| pinned.contains(&a.name))
            .collect();
        if intersection.is_empty() {
            eligible.clone()
        } else {
            intersection
        }
    };
    candidates.sort_by(|a, b| a.name.cmp(&b.name));

    // Tier 3 (#18122): when workspace repo identity resolves, prefer accounts
    // tied for the lowest live in-flight lease count (`0` = idle first) and
    // select deterministically by `repo_affinity_hash(slug) % best.len()`, so
    // consecutive launches of the same repo reuse the same idle key without
    // stacking concurrent launches onto a busy key. Falls back to the
    // round-robin cursor when no repo identity resolves.
    let chosen = match affinity_slug.as_deref() {
        Some(_) if candidates.len() <= 1 => candidates[0],
        Some(slug) => {
            let counts: Vec<(&ApiKeyAccount, u32)> = candidates
                .iter()
                .map(|&a| (a, inflight::live_count(root, provider, &a.name)))
                .collect();
            let min_inflight = counts.iter().map(|(_, c)| *c).min().unwrap_or(0);
            let best: Vec<&ApiKeyAccount> = counts
                .into_iter()
                .filter_map(|(a, c)| (c == min_inflight).then_some(a))
                .collect();
            let index = (repo_affinity_hash(slug) % (best.len() as u64)) as usize;
            best[index]
        }
        None => {
            let dir = provider_dir(root, provider);
            let index = next_rotation_index(&dir, candidates.len(), rng);
            candidates[index.min(candidates.len() - 1)]
        }
    };

    let credential = read_credential(root, provider, &chosen.name)
        .map_err(|e| EmptyApiKeyPoolError(format!("selected account became unreadable: {e}")))?;
    // Re-check against `expected_env` on the value just read, not only on the
    // earlier `describe` pass (issue #8450 item 7): narrows the window against
    // a concurrent `add --force --env-var OTHER` that changes the account's
    // assigned variable between eligibility filtering and this read.
    if let Some(expected) = expected_env {
        if credential.env_name != expected {
            return Err(EmptyApiKeyPoolError(format!(
                "selected account {provider}/{} now assigns {}, but the profile's credentialEnv \
                 is {expected} — it was changed concurrently; retry selection",
                chosen.name, credential.env_name
            )));
        }
    }
    // Count this spawn against the chosen account, still under `_cap_lock`.
    let lease = inflight::register(root, provider, &chosen.name);
    // #14983: this acquire is what a role draw's reservation was holding the
    // slot for. Retire one in the same locked step, so the slot is counted
    // once (as the lease) instead of twice.
    super::reservation::consume_one(root, provider);
    Ok(SelectedApiKey {
        provider: provider.to_string(),
        name: chosen.name.clone(),
        credential,
        path: chosen.path.clone(),
        site: site.clone(),
        lease,
    })
}

/// Withhold every otherwise-selectable account a fleet failure holds
/// (#16597), so the tiers below never offer it.
///
/// Run after the local listing, and only on accounts that survived it: a
/// disabled, malformed or locally bad-marked account keeps its own, stronger
/// reason, and an account at its concurrency cap is still tier 0's to skip.
/// A hold released on this host — by a success seen after it, or by an
/// operator's `unblock` — does not apply; the fleet's word is no newer than
/// the host's own. Nor does an observation this host reported itself: its own
/// marks are authoritative here, so a hold the backoff later shortened on
/// this host is not lengthened again by the fleet's copy of the first one
/// (see [`super::fleet::Snapshot::hold`] for the reporter match).
fn hold_for_fleet(
    site: &super::fleet::Site,
    provider: &str,
    snapshot: &super::fleet::Snapshot,
    model_class: Option<&str>,
    accounts: &mut [ApiKeyAccount],
) {
    if snapshot.observations.is_empty() {
        return;
    }
    // A releases file that cannot be read frees nothing: every fleet failure
    // then holds, which is the direction that only ever withholds.
    let releases = match super::bad_marks::read_releases(&site.root, provider) {
        Ok(releases) => releases,
        Err(error) => {
            log::warn!(
                "api-keys pool: {error}; every fleet observation of provider {provider:?} \
                 holds until it is repaired"
            );
            Vec::new()
        }
    };
    let now = super::bad_marks::epoch_now();
    let this_host = site.link.captain().map(|captain| captain.host_id.as_str());
    for account in accounts.iter_mut().filter(|a| a.selectable()) {
        let Some(hold) =
            snapshot.hold(provider, &account.name, model_class, now, &releases, this_host)
        else {
            continue;
        };
        let Some(resets_at) = hold.resets_at else {
            continue;
        };
        account.problem = Some(format!(
            "held by a fleet observation from {}: {}{}, resets at unix {}",
            hold.reported_by,
            super::fleet::label(hold.kind),
            hold.model_class
                .as_deref()
                .map_or_else(String::new, |class| format!(" [model-class:{class}]")),
            resets_at
        ));
        account.ineligible = Some(Ineligible::FleetHeld);
        account.resets_at = hold.resets_at;
    }
}

/// Serialise the count-then-register window of tier 0 (and lowest-inflight
/// repo-affinity selection, #18122), or `None` when there is nothing to
/// serialise or the lock store is unusable (degrade open — see
/// [`super::inflight`]).
fn capacity_lock(
    root: &Path,
    provider: &str,
    accounts: &[ApiKeyAccount],
    has_repo_affinity: bool,
) -> Option<MkdirLock> {
    if !accounts.iter().any(|a| a.max_concurrent.is_some())
        && !(has_repo_affinity && accounts.len() > 1)
    {
        return None;
    }
    MkdirLock::acquire(&provider_dir(root, provider).join(".inflight.lock")).ok()
}

/// Mark every selectable account that already holds its declared number of
/// live spawns as [`Ineligible::AtCapacity`], so the tiers below skip it.
///
/// Only accounts that are otherwise selectable are counted: an account already
/// excluded for a stronger reason (disabled, malformed, bad-marked) must keep
/// reporting that reason, and counting leases for it would be wasted IO.
fn mark_accounts_at_capacity(root: &Path, provider: &str, accounts: &mut [ApiKeyAccount]) {
    for account in accounts.iter_mut() {
        let Some(cap) = account.max_concurrent.filter(|_| account.selectable()) else {
            continue;
        };
        let in_flight = inflight::live_count(root, provider, &account.name);
        if in_flight >= cap {
            account.problem = Some(format!(
                "at its declared concurrency cap ({in_flight} in flight, maxConcurrent {cap})"
            ));
            account.ineligible = Some(Ineligible::AtCapacity);
        }
    }
}

/// Per-account "why not" detail, mirroring the Claude pool's empty-pool error
/// (#4643): say which accounts exist, why each was excluded, and which binary
/// decided, so a recurrence is diagnosable from the log alone.
fn exhausted_detail(provider: &str, root: &Path, accounts: &[ApiKeyAccount]) -> String {
    let detail: String = accounts
        .iter()
        .map(|a| {
            let reason = match &a.ineligible {
                Some(Ineligible::Disabled) => {
                    format!(
                        "disabled by operator — `loom-daemon api-keys enable {provider} {}`",
                        a.name
                    )
                }
                Some(Ineligible::Malformed) => format!(
                    "unusable file ({}) — re-register with `loom-daemon api-keys add {provider} {} \
                     --key-file <path> --force`",
                    a.problem.as_deref().unwrap_or("malformed"),
                    a.name
                ),
                Some(Ineligible::Exhausted) => format!(
                    "{} — clears on its own, or `loom-daemon api-keys unblock {provider} {}`",
                    a.problem.as_deref().unwrap_or("bad-marked"),
                    a.name
                ),
                // Nothing to unblock here: the mark is another host's. An
                // operator who believes the key works unblocks it on the host
                // that reported it, and that host's next launch proves it.
                Some(Ineligible::FleetHeld) => format!(
                    "{} — clears at its reset, or once a request on the key succeeds",
                    a.problem
                        .as_deref()
                        .unwrap_or("held by a fleet observation")
                ),
                Some(Ineligible::AtCapacity) => format!(
                    "{} — clears as soon as one of those spawns exits, or {}",
                    a.problem.as_deref().unwrap_or("at its concurrency cap"),
                    raise_cap_hint(provider, a)
                ),
                Some(Ineligible::Unverifiable) => format!(
                    "withheld, pool state unreadable — {}",
                    a.problem.as_deref().unwrap_or("state file unreadable")
                ),
                None => "eligible".to_string(),
            };
            format!("\n  - {}: {reason}", a.name)
        })
        .collect();
    format!(
        "All {} API-key account(s) for provider {provider:?} in {} are disabled, unusable, or at \
         their concurrency cap.\
         {detail}\n  deciding binary: {}\n  \
         Inspect with `loom-daemon api-keys health --provider {provider}`.",
        accounts.len(),
        root.display(),
        crate::tokens_pool::select::deciding_binary_identity(),
    )
}

/// How to raise the cap that is actually holding `account` back. A cap the
/// config declares binds over a looser file cap (#14932: the stricter value
/// wins), so `api-keys limit` — which writes the file — would change nothing
/// and the operator would be left believing it had.
fn raise_cap_hint(provider: &str, account: &ApiKeyAccount) -> String {
    match account.max_concurrent_source {
        super::limits::LimitSource::Config | super::limits::LimitSource::BothConfig => format!(
            "raise `runtimes.apiKeyLimits.{provider}.{}.maxConcurrent` in the workspace config",
            account.name
        ),
        _ => format!(
            "raise it with `loom-daemon api-keys limit {provider} {} --max-concurrent <N>`",
            account.name
        ),
    }
}

/// Secret-free health snapshot for one provider.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderHealth {
    pub provider: String,
    pub dir: PathBuf,
    pub total: usize,
    pub selectable: usize,
    pub disabled: usize,
    pub malformed: usize,
    /// Accounts with an active [`super::bad_marks`] entry (exhausted/rate-
    /// limited, until their reset horizon).
    pub exhausted: usize,
    /// Accounts that declare a concurrency cap and are currently holding it
    /// (#8424 item 4). Transient by nature — it clears as spawns exit — and
    /// counted live here rather than derived from
    /// [`Ineligible::AtCapacity`], which only the selection ladder sets.
    pub at_capacity: usize,
    /// Selectable accounts that are also under their declared concurrency cap
    /// right now: what the selection ladder's tier 0 would actually offer a
    /// spawn (#14944). [`Self::selectable`] alone ignores the cap (only the
    /// ladder sets [`Ineligible::AtCapacity`]), so a caller deciding "would a
    /// launch get a credential?" must read this. Not serialized: the health
    /// JSON is unchanged, and `selectable` / `atCapacity` already carry both
    /// halves for a human.
    #[serde(skip)]
    pub selectable_under_cap: usize,
    /// Slots a draw could still take: the selectable accounts' declared caps,
    /// minus live spawns, minus other draws' live reservations
    /// ([`super::reservation`], #14983). `None` when a selectable account
    /// declares no cap (no finite count) or none is selectable. A read like
    /// [`Self::selectable_under_cap`]; only
    /// [`super::reservation::try_reserve`] holds a slot. Not serialized.
    #[serde(skip)]
    pub unreserved_slots: Option<usize>,
    /// Accounts withheld because `.disabled` / `.bad_accounts.json` exists but
    /// cannot be read or parsed.
    pub unverifiable: usize,
    /// Set when the provider directory itself exists but cannot be read. Every
    /// count above is then `0` and means "unknown", not "none".
    pub unreadable: Option<String>,
    /// Accounts whose file permissions are looser than `0600`.
    pub insecure_permissions: Vec<String>,
    /// The operator pin (`.allowlist`), when it could be read. Empty means "no
    /// pin" — but only when [`Self::pin_unreadable`] is also `None`; see there.
    pub pinned: Vec<String>,
    /// Set when `.allowlist` exists but could not be read. [`Self::pinned`] is
    /// then `[]`, which must **not** be read as "no pin": selection itself
    /// fails closed on an unreadable allowlist (issue #8450 item 6) — this
    /// field is what lets `health` say so instead of misreporting "no pin".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin_unreadable: Option<String>,
    /// Last successful `api-keys sync --from …` into the root that serves this
    /// provider (#8511), or `None` on a host that has never synced (or whose
    /// state file is damaged). Informational only — unlike `.disabled` or
    /// `.bad_accounts.json` it decides nothing about eligibility, so an
    /// unreadable one degrades to `None` here instead of withholding accounts.
    /// Its purpose is the opposite of a gate: a host whose sync has been failing
    /// for days shows a stale timestamp rather than a quietly shrinking pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<super::sync::SyncState>,
    pub accounts: Vec<ApiKeyAccount>,
}

/// Every registered account visible from `workspace` (or just `provider`'s),
/// each provider read from its own effective root, with limits as the pool
/// enforces them: `.limits.json` merged with `workspace`'s
/// `runtimes.apiKeyLimits` block (#14932), each tagged with its source.
///
/// # Errors
/// [`PoolReadError`] when any pool directory involved exists but cannot be
/// read — `list` must say so rather than print "no accounts registered".
pub fn list_accounts(
    workspace: &Path,
    provider: Option<&str>,
) -> Result<Vec<ApiKeyAccount>, PoolReadError> {
    list_accounts_in(
        &super::paths::pool_roots(workspace),
        provider,
        &super::limits::ConfiguredLimits::from_workspace(workspace),
    )
}

/// [`list_accounts`] over an explicit, precedence-ordered root list.
///
/// Passing a single root is how a management verb reaches accounts the
/// ordinary precedence rule shadows: once a repo registers its own accounts
/// for a provider, that provider's shared machine-level accounts resolve away
/// and were unreachable from the repo (issue #8450 item 1). `--shared` on
/// `list`/`health` passes `&[shared_api_keys_dir()]` here.
///
/// `configured` is the calling workspace's `runtimes.apiKeyLimits` block
/// (#14932) — the caller's, whoever owns the root, so a shared account is
/// reported under the same cap selection would enforce on it.
///
/// # Errors
/// [`PoolReadError`] when any pool directory involved exists but cannot be read.
pub fn list_accounts_in(
    roots: &[std::path::PathBuf],
    provider: Option<&str>,
    configured: &super::limits::ConfiguredLimits,
) -> Result<Vec<ApiKeyAccount>, PoolReadError> {
    let providers = match provider {
        Some(p) => vec![p.to_string()],
        None => super::paths::list_providers_in(roots)?,
    };
    let mut accounts = Vec::new();
    for p in &providers {
        accounts.extend(list_provider_for_class(
            &resolve_provider_root_in(roots, p)?,
            p,
            None,
            configured,
        )?);
    }
    Ok(accounts)
}

/// Snapshot `provider`'s pool health, or every pooled provider when `provider`
/// is `None`. An unreadable provider directory is reported in its own entry
/// ([`ProviderHealth::unreadable`]) so it cannot hide the healthy ones.
///
/// Limits are read as the pool enforces them (#14932), from `workspace`'s
/// resolved config — which is what makes a config-declared cap count toward
/// `at_capacity`, `selectable_under_cap` and `unreserved_slots`.
///
/// # Errors
/// [`PoolReadError`] when a pool *root* cannot be enumerated at all.
pub fn health(
    workspace: &Path,
    provider: Option<&str>,
) -> Result<Vec<ProviderHealth>, PoolReadError> {
    health_in(
        &super::paths::pool_roots(workspace),
        provider,
        &super::limits::ConfiguredLimits::from_workspace(workspace),
    )
}

/// [`health`] over an explicit, precedence-ordered root list — see
/// [`list_accounts_in`] for why a management verb needs one (issue #8450 item 1)
/// and for what `configured` is (#14932). A caller that already resolved the
/// workspace's config passes it here rather than resolving it a second time.
///
/// # Errors
/// [`PoolReadError`] when a pool *root* cannot be enumerated at all.
pub fn health_in(
    roots: &[std::path::PathBuf],
    provider: Option<&str>,
    configured: &super::limits::ConfiguredLimits,
) -> Result<Vec<ProviderHealth>, PoolReadError> {
    let providers = match provider {
        Some(p) => vec![p.to_string()],
        None => super::paths::list_providers_in(roots)?,
    };
    Ok(providers
        .into_iter()
        .map(|provider| {
            let resolved = resolve_provider_root_in(roots, &provider).and_then(|root| {
                list_provider_for_class(&root, &provider, None, configured)
                    .map(|accounts| (root, accounts))
            });
            let (root, accounts, unreadable) = match resolved {
                Ok((root, accounts)) => (root, accounts, None),
                Err(e) => (
                    e.path
                        .parent()
                        .map_or_else(|| e.path.clone(), Path::to_path_buf),
                    Vec::new(),
                    Some(e.to_string()),
                ),
            };
            let count = |kind: Ineligible| {
                accounts
                    .iter()
                    .filter(|a| a.ineligible.as_ref() == Some(&kind))
                    .count()
            };
            // `.allowlist` unreadable withholds every account from selection
            // (see `select_api_key_for`'s own `read_list` call), so `health`
            // must surface that read error rather than reporting "no pin".
            let (pinned, pin_unreadable) =
                match super::registry::read_list(&root, &provider, ALLOWLIST_FILE) {
                    Ok(list) => (list, None),
                    Err(e) => (Vec::new(), Some(e)),
                };
            let at_cap = |a: &ApiKeyAccount| {
                a.max_concurrent
                    .is_some_and(|cap| inflight::live_count(&root, &provider, &a.name) >= cap)
            };
            ProviderHealth {
                dir: provider_dir(&root, &provider),
                total: accounts.len(),
                selectable: accounts.iter().filter(|a| a.selectable()).count(),
                disabled: count(Ineligible::Disabled),
                malformed: count(Ineligible::Malformed),
                exhausted: count(Ineligible::Exhausted),
                at_capacity: accounts.iter().filter(|a| at_cap(a)).count(),
                selectable_under_cap: accounts
                    .iter()
                    .filter(|a| a.selectable() && !at_cap(a))
                    .count(),
                unreserved_slots: super::reservation::capped_slots(&root, &provider, &accounts)
                    .map(|(slots, in_flight)| {
                        slots
                            .saturating_sub(in_flight)
                            .saturating_sub(super::reservation::live_count(&root, &provider))
                    }),
                unverifiable: count(Ineligible::Unverifiable),
                unreadable,
                insecure_permissions: accounts
                    .iter()
                    .filter(|a| !a.permissions_ok)
                    .map(|a| a.name.clone())
                    .collect(),
                pinned,
                pin_unreadable,
                last_sync: super::sync::read_state(&root).ok().flatten(),
                accounts,
                provider,
            }
        })
        .collect())
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;
