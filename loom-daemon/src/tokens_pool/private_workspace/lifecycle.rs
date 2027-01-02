use super::super::account_registry::AccountDescriptor;
use super::super::session_hold::{self, OperatorHeld};
use super::super::session_lifecycle::{
    container_name, image_reference, is_release_image, mark_session_managed, release_session_image,
    same_image, DAEMON_RELEASE_TAG,
};
use super::*;
use crate::git_utils::checkout_facts::{stamp, FileStamp};
use crate::observability::ops::session_image_roll::{RollNotes, RollReason};
use crate::session_reconcile::skew::{refuse_downgrade, DaemonVersion};
use anyhow::anyhow;

const FIRST_START: &str = "first-start.json";

/// An unlocked read can serve the leased start only while the atomically
/// replaced workspace file still has the identity observed before the read.
struct WorkspaceSnapshot {
    config: Option<Config>,
    stamp: Option<FileStamp>,
    starting: bool,
}

impl WorkspaceSnapshot {
    fn read(dir: &Path) -> Result<Self> {
        let path = dir.join("workspace.json");
        let stamp = stamp(&path);
        let config = if path.try_exists()? {
            Some(load(dir)?)
        } else {
            None
        };
        Ok(Self {
            config,
            stamp,
            starting: dir.join(FIRST_START).try_exists()?,
        })
    }

    fn unchanged(&self, lease: &lease::Lease) -> Result<bool> {
        let dir = &lease.dir;
        let path = dir.join("workspace.json");
        Ok(self.stamp.is_some() == self.config.is_some()
            && self.stamp == stamp(&path)
            && self.config.is_some() == path.try_exists()?
            && self.starting == dir.join(FIRST_START).try_exists()?)
    }
}

/// An unattended registration found the recorded seat absent. Only a fresh
/// observation of that same seat can make its binding retry early.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ConfiguredSeatMissing {
    account: String,
    profile: PathBuf,
    container: String,
    engine: String,
    volume: String,
}

impl ConfiguredSeatMissing {
    pub(crate) fn of(config: &Config) -> Self {
        Self {
            account: config.account.clone(),
            profile: config.profile.clone(),
            container: config.container.clone(),
            engine: config.engine.clone(),
            volume: config.volume.clone(),
        }
    }

    pub(crate) fn observe(
        &self,
        account: &super::super::account_registry::AccountDescriptor,
        snapshot: &super::super::session_state::BindingSnapshot,
    ) -> BindingReadiness {
        use super::super::session_state::container_running;

        if self.account != account.id.name
            || account.credential_reference.canonicalize().ok().as_ref() != Some(&self.profile)
        {
            return BindingReadiness::Unverified;
        }
        let Some(current) = registrations(&self.profile).filter(|config| Self::of(config) == *self)
        else {
            return BindingReadiness::Unverified;
        };
        match snapshot.listed(&self.engine, &self.container) {
            Some(false) => return BindingReadiness::Missing,
            Some(true) => {}
            None => return BindingReadiness::Unverified,
        }
        let Some(inspection) = snapshot.snapshot.inspect_of(&self.container) else {
            return BindingReadiness::Unverified;
        };
        let state = &inspection["State"];
        if !state["Running"].is_boolean()
            || !state["Restarting"].is_boolean()
            || docker::validate_settings(&current, inspection).is_err()
        {
            BindingReadiness::Unverified
        } else if container_running(inspection) {
            BindingReadiness::Ready
        } else {
            BindingReadiness::Missing
        }
    }
}

impl std::fmt::Display for ConfiguredSeatMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("private session container is missing; refusing to recreate it with a default image (the reconcile recovery restores it with the recorded one)")
    }
}

impl std::error::Error for ConfiguredSeatMissing {}

pub fn configured(workspace: &Path, name: &str) -> Result<bool> {
    let account = account(workspace, name)?;
    Ok(state_dir(&account.credential_reference)?
        .join("workspace.json")
        .exists())
}

/// The profile's private-workspace registration, read tolerantly for
/// `accounts list` (issue #14298): a local `workspace.json` read only — no
/// docker, no lease, no engine or ownership validation — because a list of
/// every account must not fail on state one broken session left behind.
/// `None` when the profile has no private workspace, and also when the
/// state exists but cannot be read; surfacing that failure is the dedicated
/// `session status` / `session recover` path's job, not a list's.
pub fn registrations(profile: &Path) -> Option<Config> {
    let dir = state_dir(profile).ok()?;
    if !dir.join("workspace.json").is_file() {
        return None;
    }
    load(&dir).ok()
}

pub(super) fn resolve(workspace: &Path, name: &str) -> Result<(Config, PathBuf)> {
    let account = account(workspace, name)?;
    let dir = state_dir(&account.credential_reference)?;
    let config =
        load(&dir).context("no private workspace; use session start --private-clone URL")?;
    if config.account != account.id.name
        || config.profile != account.credential_reference.canonicalize()?
    {
        bail!("private session profile/account changed; preserve existing workspace for recovery");
    }
    if config.engine != docker::engine()? {
        bail!("Docker engine changed; old worker liveness is unknown, restore the original Docker context");
    }
    Ok((config, dir))
}

/// Make `repository` one of the account's repositories. The primary and an
/// already-registered repository must keep their base; a new one is added
/// (lazily cloned by its first job). Runs under the idle account lease, so a
/// pre-#10795 single-repository account is migrated only while no worker can
/// be using it, and its volume, primary clone and unfinished work are untouched.
#[cfg(test)]
pub(super) fn register(
    workspace: &Path,
    config: &mut Config,
    repository: &str,
    base: &str,
) -> Result<()> {
    register_with(config, repository, base, &|id| check_firewall(workspace, id))
}

/// [`register`] over an injected firewall check, so a batch consults one roster
/// snapshot for every repository it adds (#16550).
fn register_with(
    config: &mut Config,
    repository: &str,
    base: &str,
    firewall: &dyn Fn(&RepoId) -> Result<()>,
) -> Result<()> {
    if let Ok(known) = config.target(Some(repository)) {
        if known.base != base {
            bail!("private repository {} is already configured with base {}; retain its clone and resolve unfinished work before changing the base", known.repository, known.base);
        }
        return Ok(());
    }
    let id = identify(repository)?;
    firewall(&id)?;
    if config.repositories.iter().any(|r| r.slug == id.slug) {
        bail!("private repository directory name collides with another configured repository");
    }
    config.schema_version = config.schema_version.max(2);
    config.repositories.push(Registered {
        repository: id.url,
        base: base.to_owned(),
        slug: id.slug,
    });
    Ok(())
}

/// Refuse a repository the fleet roster marks `firewall: true` (notebook,
/// corporate) before any clone: a cached roster that cannot be read fails closed.
pub(super) fn check_firewall(workspace: &Path, id: &RepoId) -> Result<()> {
    check_firewall_with(&firewall_records(workspace)?, id)
}

/// The roster's firewalled `(name, remote)` pairs; one read serves a whole
/// batch of bindings (#16550).
type Roster = Result<Vec<(String, Option<String>)>>;

fn firewall_records(workspace: &Path) -> Roster {
    #[cfg(test)]
    ROSTER_LOADS.with(|n| n.set(n.get() + 1));
    Ok(super::super::session_lifecycle::firewalled_records(workspace)
        .context("cannot read the firewall roster; refusing to clone")?
        .into_iter()
        .map(|(_, record)| (record.name, record.remote))
        .collect())
}

#[cfg(test)]
thread_local! {
    /// Firewall roster reads on this thread (test-only read-count assertions).
    pub(super) static ROSTER_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One check against a roster snapshot; an unreadable roster fails closed.
fn check_roster(roster: &Roster, id: &RepoId) -> Result<()> {
    match roster {
        Ok(records) => check_firewall_with(records, id),
        Err(error) => Err(anyhow!("{error:#}")),
    }
}

fn check_firewall_with(records: &[(String, Option<String>)], id: &RepoId) -> Result<()> {
    if repository::firewalled(id, records) {
        bail!("refusing to clone {}: the fleet roster marks it firewall: true", id.key);
    }
    Ok(())
}

/// Validate a declared binding without touching Docker or any state (#14111):
/// a credential-free HTTPS forge URL and a safe base. Returns the repository's
/// canonical key, the identity two spellings of one repository share.
pub fn check_binding(repository: &str, base: &str) -> Result<String> {
    let url = repository_url(repository)?;
    valid_base(base)?;
    Ok(identify(&url)?.key)
}

/// The repositories an account's private workspace holds — the primary first,
/// then every registered one — as `(url, canonical key)`. `None`: the account
/// is not in private-clone mode (no `workspace.json`).
pub fn registered_repositories(
    workspace: &Path,
    name: &str,
) -> Result<Option<Vec<(String, String)>>> {
    let account = account(workspace, name)?;
    let dir = state_dir(&account.credential_reference)?;
    if !dir.join("workspace.json").exists() {
        return Ok(None);
    }
    let config = load(&dir)?;
    let key = |url: &str| identify(url).map_or_else(|_| url.to_owned(), |id| id.key);
    let mut out = vec![(config.repository.clone(), key(&config.repository))];
    out.extend(
        config
            .repositories
            .iter()
            .map(|r| (r.repository.clone(), key(&r.repository))),
    );
    Ok(Some(out))
}

/// What [`converge`] found or did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Converged {
    /// The repository was already registered with this base; nothing was touched.
    Present,
    /// The repository is now registered (the first one also prepared the workspace).
    Registered,
}

/// Make a declared binding true without an operator (#14111): register
/// `repository` on the account, by the same path as repeating
/// `session start --private-clone` while it is idle — so a busy account fails
/// with [`AccountBusy`] (retry later, never interrupted) and nothing existing
/// is ever deleted or reset.
///
/// Unlike an operator start it never lifts an operator hold (`check_hold` is
/// consulted under the account lease, before the first mutation), never
/// substitutes an image for a container that went missing (that is
/// [`recover`]'s job), and refuses an account that runs a host-mounted session
/// rather than convert it. A firewalled repository, an unknown account and a
/// base that conflicts with the registered one are refused before any Docker call.
pub fn converge(
    workspace: &Path,
    name: &str,
    repository: &str,
    base: &str,
    check_hold: &dyn Fn() -> Result<()>,
) -> Result<Converged> {
    converge_batch(workspace, name, &[(repository, base)], check_hold, None)
        .pop()
        .unwrap_or_else(|| Err(anyhow!("no convergence result")))
}

/// A refusal that belongs to the seat, not to one repository: the batch hands
/// it to every binding that still needed registering (a retained stale lease,
/// a failed start), so the reconciler reports it once per seat, not per binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SeatRefused(pub(crate) String);

impl std::fmt::Display for SeatRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SeatRefused {}

/// An error a batch hands to several bindings: typed errors the reconciler
/// matches on survive the copy, anything else keeps its full message as a
/// [`SeatRefused`].
fn replicate(error: &anyhow::Error) -> anyhow::Error {
    if let Some(absent) = error.downcast_ref::<AccountAbsent>() {
        return (*absent).into();
    }
    if let Some(busy) = error.downcast_ref::<lease::AccountBusy>() {
        return busy.clone().into();
    }
    if error.is::<OperatorHeld>() {
        return OperatorHeld.into();
    }
    if let Some(missing) = error.downcast_ref::<ConfiguredSeatMissing>() {
        return missing.clone().into();
    }
    SeatRefused(format!("{error:#}")).into()
}

struct StartSeat<'a> {
    account: &'a AccountDescriptor,
    lease: lease::Lease,
    existing: Option<Config>,
    roster: Option<&'a Roster>,
}

/// [`converge`] for every due binding of one account at once (#16550): the
/// account is resolved, the firewall roster and `workspace.json` are read
/// once, and every missing valid binding is registered under ONE lease with
/// one container start, one primary `prepare`/`setup`/`control` and one
/// `workspace.json` write. One result per binding, in input order. A binding
/// that is invalid, firewalled, conflicting or colliding fails alone; an
/// account-level refusal (absent, busy, held, seat missing) fails only the
/// bindings that still needed registering — already-registered ones report
/// [`Converged::Present`] without a single Docker, lease or mirror call.
///
/// `refreshed_mirrors` is the reconcile pass's set of host mirrors already
/// refreshed, so several seats of one pass do not refetch a shared store.
pub fn converge_batch(
    workspace: &Path,
    name: &str,
    bindings: &[(&str, &str)],
    check_hold: &dyn Fn() -> Result<()>,
    refreshed_mirrors: Option<&mut std::collections::HashSet<(PathBuf, String)>>,
) -> Vec<Result<Converged>> {
    converge_batch_on_profile(workspace, name, None, bindings, check_hold, refreshed_mirrors)
}

/// Keep the reconciler's batch bound to its selected seat even when an
/// inventory changes between the pass snapshot and this registration.
pub(crate) fn converge_batch_on_profile(
    workspace: &Path,
    name: &str,
    selected: Option<&AccountDescriptor>,
    bindings: &[(&str, &str)],
    check_hold: &dyn Fn() -> Result<()>,
    refreshed_mirrors: Option<&mut mirror::RefreshedMirrors>,
) -> Vec<Result<Converged>> {
    let mut out: Vec<Option<Result<Converged>>> = bindings.iter().map(|_| None).collect();
    // (index, url, base, identity) of every binding that passed input checks.
    let mut checked: Vec<(usize, String, &str, RepoId)> = Vec::new();
    for (i, (repository, base)) in bindings.iter().enumerate() {
        let verdict = repository_url(repository).and_then(|url| {
            valid_base(base)?;
            let id = identify(&url)?;
            Ok((url, id))
        });
        match verdict {
            Ok((url, id)) => checked.push((i, url, base, id)),
            Err(error) => out[i] = Some(Err(error)),
        }
    }
    if !checked.is_empty() {
        let result = account(workspace, name).and_then(|account| {
            if selected.is_some_and(|seat| {
                seat.id != account.id || seat.credential_reference != account.credential_reference
            }) {
                return Err(AccountAbsent::SelectedRoot.into());
            }
            classify_and_start(
                workspace,
                &account,
                &mut out,
                &checked,
                check_hold,
                refreshed_mirrors,
                lease::Lease::acquire,
            )
        });
        if let Err(error) = result {
            for (i, ..) in checked {
                out[i] = Some(Err(replicate(&error)));
            }
        }
    }
    out.into_iter()
        .map(|result| result.unwrap_or_else(|| Err(anyhow!("binding was not converged"))))
        .collect()
}

pub(super) fn classify_and_start(
    workspace: &Path,
    account: &AccountDescriptor,
    out: &mut [Option<Result<Converged>>],
    checked: &[CheckedBinding<'_>],
    check_hold: &dyn Fn() -> Result<()>,
    refreshed_mirrors: Option<&mut mirror::RefreshedMirrors>,
    acquire: impl FnOnce(&Path) -> Result<lease::Lease>,
) -> Result<()> {
    let records = firewall_records(workspace);
    let profile = account.credential_reference.canonicalize()?;
    let dir = state_dir(&profile)?;
    let mut snapshot = WorkspaceSnapshot::read(&dir)?;
    let mut missing = classify(checked, out, &records, &profile, &snapshot);
    if missing.is_empty() {
        return Ok(());
    }
    let lease = match acquire(&dir) {
        Ok(lease) => lease,
        Err(error) => {
            for entry in missing {
                out[entry.0] = Some(Err(replicate(&error)));
            }
            return Ok(());
        }
    };
    if !snapshot.unchanged(&lease)? {
        snapshot = WorkspaceSnapshot::read(&dir)?;
        missing = classify(checked, out, &records, &profile, &snapshot);
        if missing.is_empty() {
            return Ok(());
        }
    }
    let requested: Vec<(&str, &str)> = missing
        .iter()
        .map(|(_, url, base, _)| (url.as_str(), *base))
        .collect();
    let mut refusals: Vec<Option<anyhow::Error>> = missing.iter().map(|_| None).collect();
    let started = start_batch(
        workspace,
        StartSeat {
            account,
            lease,
            existing: snapshot.config,
            roster: Some(&records),
        },
        &requested,
        None,
        Some(check_hold),
        refreshed_mirrors,
        &mut refusals,
    );
    for (entry, refusal) in missing.iter().zip(refusals) {
        out[entry.0] = Some(match (refusal, &started) {
            (Some(error), _) => Err(error),
            (None, Ok(_)) => Ok(Converged::Registered),
            (None, Err(error)) => Err(replicate(error)),
        });
    }
    Ok(())
}

type CheckedBinding<'a> = (usize, String, &'a str, RepoId);

fn classify<'a>(
    checked: &'a [CheckedBinding<'a>],
    out: &mut [Option<Result<Converged>>],
    records: &Roster,
    profile: &Path,
    snapshot: &WorkspaceSnapshot,
) -> Vec<&'a CheckedBinding<'a>> {
    let host_mounted =
        snapshot.config.is_none() && super::super::session_lifecycle::is_session_managed(profile);
    let mut missing = Vec::new();
    for entry in checked {
        let (i, url, base, id) = entry;
        if let Err(error) = check_roster(records, id) {
            out[*i] = Some(Err(error));
        } else if let Some(known) = snapshot
            .config
            .as_ref()
            .and_then(|config| config.target(Some(url)).ok())
        {
            if known.base == *base && snapshot.starting {
                missing.push(entry);
                continue;
            }
            out[*i] = Some(if known.base == *base {
                Ok(Converged::Present)
            } else {
                Err(anyhow!("private repository {} is already configured with base {}; retain its clone and resolve unfinished work before changing the base", known.repository, known.base))
            });
        } else if host_mounted {
            out[*i] = Some(Err(anyhow!("account runs a host-mounted session; a binding does not convert it (stop it, recover its work, then run session start --private-clone once)")));
        } else {
            missing.push(entry);
        }
    }
    missing
}

pub fn start(
    workspace: &Path,
    name: &str,
    repository: &str,
    base: &str,
    image: Option<&str>,
) -> Result<Status> {
    repository_url(repository)?;
    valid_base(base)?;
    let account = account(workspace, name)?;
    let dir = state_dir(&account.credential_reference)?;
    let lease = lease::Lease::acquire(&dir)?;
    let existing = if dir.join("workspace.json").try_exists()? {
        Some(load(&dir)?)
    } else {
        None
    };
    let mut refusals = [None];
    let started = start_batch(
        workspace,
        StartSeat {
            account: &account,
            lease,
            existing,
            roster: None,
        },
        &[(repository, base)],
        image,
        None,
        None,
        &mut refusals,
    );
    match refusals {
        [Some(error)] => Err(error),
        [None] => started,
    }
}

/// [`start`] for several repositories at once (#16550): they are
/// registered on one in-memory config, persisted by one `workspace.json`
/// write, and the container start / primary `prepare` / `setup` / `control`
/// leg runs once. A repository that cannot be registered (bad URL or base,
/// conflicting base, slug collision) is reported in `refusals[i]` and does not
/// stop its siblings; an `Err` return is account-level and applies to every
/// binding without a refusal. Nothing is cloned inside the seat for an added
/// repository: its first job clones it lazily.
fn start_batch(
    workspace: &Path,
    seat: StartSeat<'_>,
    bindings: &[(&str, &str)],
    image: Option<&str>,
    unattended: Option<&dyn Fn() -> Result<()>>,
    mut refreshed_mirrors: Option<&mut mirror::RefreshedMirrors>,
    refusals: &mut [Option<anyhow::Error>],
) -> Result<Status> {
    let mut valid: Vec<(usize, String, &str)> = Vec::new();
    for (i, (repository, base)) in bindings.iter().enumerate() {
        match repository_url(repository).and_then(|url| valid_base(base).map(|()| url)) {
            Ok(url) => valid.push((i, url, base)),
            Err(error) => refusals[i] = Some(error),
        }
    }
    if valid.is_empty() {
        bail!("no valid repository to register");
    }
    let StartSeat {
        account,
        lease,
        existing,
        roster: supplied,
    } = seat;
    let own_roster = std::cell::OnceCell::new();
    let roster =
        || supplied.unwrap_or_else(|| own_roster.get_or_init(|| firewall_records(workspace)));
    let profile = account.credential_reference.canonicalize()?;
    let dir = &lease.dir;
    let engine = docker::engine()?;
    let existed = existing.is_some();
    if unattended.is_some()
        && !existed
        && super::super::session_lifecycle::is_session_managed(&profile)
    {
        bail!("account runs a host-mounted session; refusing to convert it");
    }
    let pending_path = dir.join(FIRST_START);
    let continuing = existed && pending_path.try_exists()?;
    // Repositories this call adds; a first-ever registration adds the primary too.
    let mut added: Vec<String> = Vec::new();
    let mut config = if let Some(mut existing) = existing {
        if existing.account != account.id.name
            || existing.profile != profile
            || existing.engine != engine
        {
            bail!("private workspace identity differs (account/profile/engine); retain its volume and resolve unfinished work before configuring a new session");
        }
        if continuing {
            check_roster(roster(), &identify(&existing.repository)?)?;
            // These registrations were written for recovery, before the first
            // prepare/control and host mirror work had finished.
            added.push(existing.repository.clone());
            added.extend(
                existing
                    .repositories
                    .iter()
                    .map(|repo| repo.repository.clone()),
            );
        }
        for (i, url, base) in &valid {
            let before = existing.repositories.len();
            match register_with(&mut existing, url, base, &|id| check_roster(roster(), id)) {
                Ok(()) if existing.repositories.len() > before => added.push(url.clone()),
                Ok(()) => {}
                Err(error) => refusals[*i] = Some(error),
            }
        }
        existing
    } else {
        let gh_config = resolve_gh_config(workspace)?;
        let (_, primary, primary_base) = &valid[0];
        let mut fresh = Config {
            schema_version: 1,
            account: account.id.name.clone(),
            container: container_name(&account.id.name),
            engine,
            docker_desktop: docker::desktop()?,
            repository: primary.clone(),
            base: (*primary_base).to_owned(),
            repositories: Vec::new(),
            volume: workspace_volume_name(&account.id.name),
            profile,
            gh_config,
            gh_gateway: None,
            seat_secret: None,
            session_image: None,
            extra_mounts: Vec::new(),
            mirror_binds: Vec::new(),
            image_choice: None,
        };
        added.push(primary.clone());
        for (i, url, base) in &valid[1..] {
            let before = fresh.repositories.len();
            match register_with(&mut fresh, url, base, &|id| check_roster(roster(), id)) {
                Ok(()) if fresh.repositories.len() > before => added.push(url.clone()),
                Ok(()) => {}
                Err(error) => refusals[*i] = Some(error),
            }
        }
        fresh
    };
    if valid.iter().all(|(i, ..)| refusals[*i].is_some()) {
        bail!("no repository could be registered");
    }
    let state = docker::inspect(&config.container)?;
    let state_was_none = state.is_none();
    // Whether `plan_binds` already proved, refreshed and attached this
    // container's mirrors, which makes a second host refresh redundant.
    let mut mirrors_planned = false;
    // What `plan_binds` fetched and how long that took, for the registration
    // cost log: it runs before the container timer, so neither would
    // otherwise see it (#16550).
    let mut planned = (mirror::RefreshCounts::default(), std::time::Duration::ZERO);
    if let Some(state) = &state {
        if image.is_some_and(|requested| state["Config"]["Image"] != requested) {
            bail!("session image differs from --image; stop the idle container before recreating it with the requested image");
        }
        docker::validate(&config, state)?;
    }
    lease.recover(&config, state.as_ref())?;
    if !docker::idle(state.as_ref(), &config.container)? {
        return Err(lease::AccountBusy(
            "session has an unleased worker; stop it before preparing the workspace",
        )
        .into());
    }
    if let Some(check_hold) = unattended {
        if session_hold::held_across(std::slice::from_ref(&config.profile)) {
            return Err(OperatorHeld.into());
        }
        check_hold()?;
        if existed
            && state.is_none()
            && (!continuing || super::super::session_lifecycle::is_session_managed(&config.profile))
        {
            return Err(ConfiguredSeatMissing::of(&config).into());
        }
    }
    // The image and read-only mounts a NEW container gets are decided here,
    // once, and recorded in `workspace.json` (#14451): `validate_settings`,
    // `recover` and `status` all read the record, never the live config, so a
    // config edit cannot reshape a seat behind an unattended restart. A
    // container that already exists keeps what it was created with; the
    // configured values apply from the next stop + start. The host tier decides
    // for a seat serving several repositories — `workspace` is the same root
    // the reconciler reads the keys from.
    let mut start_image = image.map(str::to_owned);
    if state.is_none() && continuing && unattended.is_some() {
        // Resume the interrupted creation with its chosen image and binds,
        // even if the daemon version or live session settings have changed.
        start_image = Some(serde_json::from_slice(&std::fs::read(&pending_path)?)?);
        if config
            .gh_gateway
            .as_ref()
            .is_some_and(|p| !crate::forge_gateway::safe_base(p))
        {
            config.gh_gateway = None;
        }
        check_mounts(workspace, &config)?;
        if let Some(configured) = &config.session_image {
            docker::verify_image(configured)?;
        }
        mirror::ensure_bound(workspace, &config)?;
    } else if state.is_none() {
        if existed {
            // A roll that died left this seat's stopped original under its
            // backup name. Recomputing the record here would leave one that
            // matches neither side of that roll, and its recovery would then
            // refuse for good; the create below refuses the backup as a peer
            // in any case. Leave the record alone. An operator's hold is
            // still lifted, so the reconcile pass is free to finish or undo
            // the roll, which is what this start asked for.
            if let Some(backup) = image_roll::pending_backup(&config.container)? {
                if unattended.is_none() {
                    session_hold::lift_holds(std::slice::from_ref(&config.profile))?;
                }
                bail!(
                    "an interrupted image roll left this session's original stopped as {backup}; \
                     its record was left unchanged so the reconcile pass can finish or undo the \
                     roll (start again once it has)"
                );
            }
        }
        let configured = super::super::session_image::read_session_image_config(workspace)?;
        let configured_image = configured.image.clone();
        let inherited_pin = configured_image.is_some();
        if start_image.is_none() {
            start_image.clone_from(&configured_image);
        }
        config.session_image = if start_image == configured_image {
            configured_image
        } else {
            None
        };
        // How the image was chosen is recorded with it (#17632): an explicit
        // `--image` is the operator's own choice, even when it equalled the
        // pin, and is never replaced; the configured pin, inherited without
        // one, is followed as it changes.
        config.image_choice = if image.is_some() {
            Some(ImageChoice::Explicit)
        } else if inherited_pin {
            Some(ImageChoice::Pin)
        } else {
            None
        };
        config.extra_mounts = configured.extra_mounts;
        config.gh_gateway = resolve_gh_gateway(workspace);
        // The Codex seat class's secret file, from the host tier alone. A
        // refused source refuses the creation: a seat made without it would
        // run every job without the file the host configured, silently.
        config.seat_secret = resolve_seat_secret()?;
        check_extra_mounts(workspace, &config)?;
        if let Some(configured) = &config.session_image {
            docker::verify_image(configured)?;
        }
        // The origin object mirrors a NEW container borrows through (#14680):
        // proved, refreshed and attached here, under this account's lease, so
        // the binds are in place before Docker exposes the objects
        // directories. A repository whose mirror cannot be established keeps
        // a fully private clone (no bind, no alternate) — unless the host
        // still holds a store that repository was proved for once, which is
        // bound as-is so a clone that already borrows keeps preparing
        // (#17218); the session is never refused for a mirror's sake.
        mirrors_planned = configured.object_mirrors;
        config.mirror_binds = if configured.object_mirrors {
            let plan_started = std::time::Instant::now();
            let (binds, counts) =
                mirror::plan_binds(workspace, &config, refreshed_mirrors.as_deref_mut());
            planned = (counts, plan_started.elapsed());
            binds
        } else {
            Vec::new()
        };
        // Only now is the full set of host sources known. Refuse before
        // recording the config, lifting a hold or provisioning the profile.
        docker::check_bind_sources(&config)?;
    } else {
        check_mounts(workspace, &config)?;
        if image.is_none() {
            warn_if_config_drifted(workspace, &config);
        }
    }
    // An existing container already serves the recorded repositories, so the
    // added registrations are persisted only after preparation and the control
    // check succeed: a transient Docker failure then leaves the batch
    // unregistered, and the next pass retries it — and its mirror refresh —
    // instead of reading the persisted entries as complete. A container that
    // must be created is recorded first, as recovery reads the record.
    let defer_save = existed && state.is_some();
    if !existed || (continuing && state.is_none() && unattended.is_none()) {
        // Publish the intent first, so the recovery identity below can never
        // be mistaken for a completed batch after a crash.
        let release = release_session_image(DAEMON_RELEASE_TAG);
        save(&pending_path, &start_image.as_deref().unwrap_or(&release))?;
    }
    if !defer_save {
        save(&dir.join("workspace.json"), &config)?;
    }
    if unattended.is_none() {
        // An operator start lifts the hold an operator `stop` left, before the
        // first mutation, so a failure past this point leaves the session down
        // and unheld — which the reconciler then recovers on its backoff, the
        // operator's stated intent — never running and held (#10453, #12772).
        session_hold::lift_holds(std::slice::from_ref(&config.profile))?;
    }
    let container_started = std::time::Instant::now();
    match state {
        None => {
            // Without an explicit or configured image the seat starts from
            // the running daemon's release image, never the mutable `:latest`
            // that a daemon roll would leave behind (#14112).
            let release = release_session_image(DAEMON_RELEASE_TAG);
            let image = start_image.as_deref().unwrap_or(&release);
            // The account profile's hook registration, Codex trust state and
            // readiness receipt are established HERE, in a throwaway container
            // carrying nothing but the profile — because the session created on
            // the next line binds all three read-only, and a session cannot
            // provision what it is forbidden to write (issue #8839). An
            // already-provisioned profile is left byte-for-byte alone.
            docker::provision_controls(&config, image)?;
            docker::create(&config, image)?;
        }
        Some(state) if state["State"]["Running"] != true => {
            docker::start(&config, &config.container)?;
        }
        Some(_) => {}
    }
    let state = docker::inspect(&config.container)?.context("created session disappeared")?;
    docker::validate(&config, &state)?;
    mark_session_managed(&config.profile, &config.container)?;
    let id = state["Id"].as_str().context("container id unavailable")?;
    // Adopt before any probe: even an image/protocol failure must not permit
    // a host-direct process to refresh this profile behind its new owner.
    docker::prepare(&config, workspace, id, None)?;
    // A session may not come up at all unless its image ships a control
    // boundary this host supports: provisioning the managed hook and then
    // discovering the bundle is missing/stale would leave an apparently ready
    // session whose guard code lives in worker-writable paths (issue #8839).
    docker::setup(&config)?;
    docker::control(&config, id)?;
    if defer_save {
        save(&dir.join("workspace.json"), &config)?;
    }
    let container_elapsed = container_started.elapsed();
    // #14500: an operator start is a state change the seat's sandbox hold
    // cannot outlive, as on the host-mounted path. Only an operator's: an
    // unattended start says nothing about the sandbox, and leaves the hold
    // to age out.
    if unattended.is_none() {
        if let Err(error) = super::super::sandbox_seat_hold::clear(workspace, &account.id) {
            log::warn!(
                "private session {} is running, but its sandbox seat hold could not be released \
                 ({error:#}); the seat stays passed over until the hold ages out or a dispatch \
                 on it runs a command",
                account.id.name
            );
        }
    }
    // Host mirrors (#14680): populate and refresh the per-repository object
    // stores from origin under a proved read authority. Deliberately last
    // and never a gate — a mirror that cannot be proved or fetched leaves
    // the session and its private clones exactly as they were. An unattended
    // registration refreshes only what it added (#16550): the stores of the
    // repositories registered before it are as fresh as their own
    // registration left them, and sweeping them again per binding is the
    // quadratic cost this batch removes. An operator start keeps the full sweep.
    let mirror_started = std::time::Instant::now();
    let mirror_planned_elapsed = if state_was_none && mirrors_planned {
        planned.1
    } else {
        std::time::Duration::ZERO
    };
    let counts = if state_was_none && mirrors_planned {
        planned.0
    } else if unattended.is_some() {
        let targets: Vec<Target> = added
            .iter()
            .filter(|url| {
                !continuing || !identify(url).is_ok_and(|id| config.mirror_binds.contains(&id.slug))
            })
            .filter_map(|url| config.target(Some(url)).ok())
            .collect();
        mirror::refresh_targets(workspace, &config.account, &targets, refreshed_mirrors)
    } else {
        mirror::refresh_session_mirrors(workspace, &config)
    };
    if !existed || continuing {
        std::fs::remove_file(&pending_path).context("complete private workspace first start")?;
    }
    if !added.is_empty() {
        log::info!(
            "private session {}: registered {} repositor{} in one batch: container/primary \
             prepare {} ms, host mirror refresh {} ms ({} refreshed, {} already refreshed this pass)",
            config.account,
            added.len(),
            if added.len() == 1 { "y" } else { "ies" },
            container_elapsed.as_millis(),
            (mirror_started.elapsed() + mirror_planned_elapsed).as_millis(),
            counts.refreshed,
            counts.deduplicated
        );
    }
    snapshot(config, dir, workspace)
}

/// The forge configuration directory a NEW private workspace records and
/// binds read-only at [`GH_CONFIG`], or `None` when none may be mounted.
///
/// The daemon-owned GitHub App directories under the workspace root's own
/// `.loom/` are deliberately not recorded ([`daemon_owned_gh_config`]): an
/// App-only host delivers its installation token per exec as `GH_TOKEN`
/// (`forge_auth`, #13916), so binding the directory would only re-expose
/// the credential inside the seat — and it lives inside the daemon's own
/// checkout, which the ancestor check below rightly refuses. Before #14744
/// that refusal kept unattended `session_reconcile` from ever creating a
/// seat on an App-only host, because the daemon activates that directory
/// as its process-global `GH_CONFIG_DIR` at startup. Every other directory
/// at or under a git checkout keeps the refusal.
fn resolve_gh_config(workspace: &Path) -> Result<Option<PathBuf>> {
    resolve_gh_config_with(
        workspace,
        std::env::var_os("GH_CONFIG_DIR"),
        dirs::home_dir().map(|home| home.join(".config/gh")),
        crate::credential_preflight::primary_workspace_root(),
    )
}

/// [`resolve_gh_config`] over an injected `GH_CONFIG_DIR` value and
/// home-default directory (tests): the same resolution and the same
/// ancestor refusal for every directory the daemon does not own.
pub(super) fn resolve_gh_config_with(
    workspace: &Path,
    gh_config_dir: Option<std::ffi::OsString>,
    home_default: Option<PathBuf>,
    primary_root: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    let resolved = gh_config_dir
        .map(PathBuf::from)
        .or(home_default)
        .filter(|path| path.is_dir())
        .map(|path| path.canonicalize())
        .transpose()?
        .filter(|path| !daemon_owned_gh_config(workspace, primary_root.as_deref(), path));
    if let Some(path) = &resolved {
        for parent in path.ancestors() {
            if parent.join(".git").exists() {
                bail!("forge credentials must be outside every repository/worktree");
            }
        }
    }
    Ok(resolved)
}

/// `true` when `path` (already canonicalized) is one of the daemon-owned
/// GitHub App credential directories: the process-global `GH_CONFIG_DIR` the
/// daemon activates at startup
/// ([`crate::credential_preflight::github_app_gh_config_dir`]) or a per-owner
/// sibling ([`github_app_gh_config_dir_for_owner`]), under either the daemon's
/// primary workspace root (the credential owner: startup config belongs to it,
/// whichever registered checkout acts) or the acting `workspace`.
///
/// Both sides are compared canonicalized: `path` already is, so each expected
/// location is canonicalized too (an aliased `.loom` or `gh-config` resolves
/// to the same place). A root that cannot be resolved owns nothing, so the
/// caller's refusal stands.
fn daemon_owned_gh_config(workspace: &Path, primary_root: Option<&Path>, path: &Path) -> bool {
    std::iter::once(workspace)
        .chain(primary_root)
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| {
            let canon = |p: PathBuf| p.canonicalize().unwrap_or(p);
            if path == canon(crate::credential_preflight::github_app_gh_config_dir(&root)) {
                return true;
            }
            let owners = canon(root.join(".loom").join("gh-config-by-owner"));
            path.strip_prefix(&owners)
                .is_ok_and(|rest| rest.components().count() == 1)
        })
}

/// The Codex seat class's secret file a newly created or rolled private
/// session binds read-only at [`crate::seat_env::IN_SEAT_PATH`], from the
/// host's `accounts.session.seatEnv`. `None` without the setting or when the
/// class has no file.
fn resolve_seat_secret() -> Result<Option<crate::seat_env::SecretBind>> {
    let Some(configured) = crate::seat_env::read_host()? else {
        return Ok(None);
    };
    configured.container_bind(
        crate::seat_env::SeatClass::Codex,
        crate::seat_env::secrets_dir().as_deref(),
        dirs::home_dir().as_deref(),
    )
}

/// The host's published gateway read-profile directory
/// (`<root>/.loom/gh-config-gateway`) a newly created or rolled private
/// session binds read-only at [`GH_GATEWAY`], or `None` when no trusted
/// publication is present (#17271).
fn resolve_gh_gateway(workspace: &Path) -> Option<PathBuf> {
    resolve_gh_gateway_with(
        workspace,
        crate::forge_gateway::active().map(|a| a.base),
        std::env::var_os(crate::forge_gateway::DIR_ENV),
        crate::credential_preflight::primary_workspace_root(),
        std::env::var_os("LOOM_WORKSPACE"),
    )
}

pub(super) fn resolve_gh_gateway_with(
    workspace: &Path,
    active_base: Option<PathBuf>,
    env_gateway: Option<std::ffi::OsString>,
    primary_root: Option<PathBuf>,
    loom_workspace: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(base) = active_base {
        candidates.push(base);
    }
    if let Some(env) = env_gateway.filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(env));
    }
    for root in [
        primary_root,
        loom_workspace.filter(|v| !v.is_empty()).map(PathBuf::from),
        Some(workspace.to_path_buf()),
    ]
    .into_iter()
    .flatten()
    {
        candidates.push(crate::forge_gateway::base_dir(&root));
    }
    candidates.into_iter().find_map(|dir| {
        let loom_is_real_dir = dir
            .parent()
            .and_then(|p| p.symlink_metadata().ok())
            .is_some_and(|m| m.file_type().is_dir());
        if !loom_is_real_dir || !crate::forge_gateway::safe_base(&dir) {
            return None;
        }
        dir.canonicalize().ok()
    })
}

/// Unattended recovery of an already-configured private session whose
/// container is stopped or gone (#12772). Unlike [`start`] it never provisions:
/// it resolves the persisted identity, resumes a stopped container or recreates
/// a missing one against the surviving volume and the recorded `image`, then
/// re-verifies ownership, mounts and controls. It does not run `prepare`, so no
/// clone, fetch or reset touches unfinished work, and a restart is not an
/// admission: each job still proves its own containment.
///
/// `check_hold` runs under the exclusive account lease, immediately before the
/// first mutation, and fails the recovery when an operator hold has appeared.
/// The hold [`stop`] writes in the account profile is checked there too, so a
/// caller with a narrower view of the account cannot restart a stopped one.
/// Because [`stop`] writes its hold and [`recover`] reads it under the same
/// exclusive lease, the two cannot interleave: a stop either lands before the
/// check (the recovery refuses) or after the whole recovery (it stops the
/// recovered container); there is no running-and-held outcome to undo.
pub fn recover(
    workspace: &Path,
    name: &str,
    image: Option<&str>,
    check_hold: &dyn Fn() -> Result<()>,
) -> Result<Status> {
    let (mut config, dir) = resolve(workspace, name)?;
    let lease = lease::Lease::acquire(&dir)?;
    if load(&dir)? != config {
        return Err(lease::AccountBusy(ROLL_CHANGED).into());
    }
    let profile = config.profile.clone();
    let held = || -> Result<()> {
        if session_hold::held_across(std::slice::from_ref(&profile)) {
            return Err(OperatorHeld.into());
        }
        check_hold()
    };
    let recovered = image_roll::recover_interrupted(workspace, &dir, &config, &held, None)?;
    if let Some(recovered) = recovered {
        config = recovered;
    }
    check_mounts(workspace, &config)?;
    let state = docker::inspect(&config.container)?;
    if let Some(state) = &state {
        docker::validate(&config, state)?;
    }
    lease.recover(&config, state.as_ref())?;
    if !docker::idle(state.as_ref(), &config.container)? {
        bail!("private session has an unleased or unverified worker; not recovering it");
    }
    match &state {
        Some(state) if state["State"]["Running"] == true => {}
        Some(_) => {
            held()?;
            docker::start(&config, &config.container)?;
        }
        None => {
            // `create` would silently make an empty volume; recovery must not.
            if !docker::volume_exists(&config.volume)? {
                bail!(
                    "private workspace volume {} is missing; refusing to create an empty \
                     replacement (restore it or reconfigure with session start --private-clone)",
                    config.volume
                );
            }
            // The image an operator `start` recorded from the configuration wins
            // over the last one the reconciler saw, and is re-verified: a
            // daemon roll that changed the sealed bundle refuses a
            // not-yet-rebuilt derived image rather than swapping in another
            // (#14451), exactly as host mode does.
            let image = match config.session_image.as_deref() {
                Some(recorded) => recorded,
                None => image.context(
                    "recorded session image is unknown; refusing to substitute one (start the \
                     session by hand with --image)",
                )?,
            };
            docker::image_present(image)?;
            if config.session_image.is_some() {
                docker::verify_image(image)?;
            }
            held()?;
            if config
                .gh_gateway
                .as_ref()
                .is_some_and(|p| !crate::forge_gateway::safe_base(p))
            {
                config.gh_gateway = None;
                save(&dir.join("workspace.json"), &config)?;
            }
            // The recreation must install exactly the mirror binds the lost
            // container carried (#14680): a clone that shed published objects
            // into its mirror needs that store back, so a missing one is
            // re-fetched from origin here and a store that cannot be
            // re-established refuses the recreation rather than leaving the
            // clone on a dangling alternate.
            mirror::ensure_bound(workspace, &config)?;
            docker::provision_controls(&config, image)?;
            docker::create(&config, image)?;
        }
    }
    let state = docker::inspect(&config.container)?.context("recovered session disappeared")?;
    docker::validate(&config, &state)?;
    if state["State"]["Running"] != true {
        bail!("recovered private session is not running");
    }
    mark_session_managed(&config.profile, &config.container)?;
    let id = state["Id"].as_str().context("container id unavailable")?;
    docker::setup(&config)?;
    docker::control(&config, id)?;
    snapshot(config, &dir, workspace)
}

/// The image a roll needed could not be obtained: neither on hand nor
/// pullable. Typed so the reconcile pass retries the pull on a backoff instead
/// of counting a failure — right after a daemon roll the release workflow has
/// usually not published the session image yet (#14112, as #13493 is for the
/// host-mounted path). The seat was not touched.
#[derive(Debug)]
pub struct ImageUnavailable(pub String);

impl std::fmt::Display for ImageUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the expected session image {} is not available (neither local nor pullable); the \
                         seat was left as it was",
            self.0
        )
    }
}

impl std::error::Error for ImageUnavailable {}

/// The configured pin a seat that follows it was to be moved onto is on hand
/// but refused: its sealed control bundle does not match this daemon (#17632).
/// The seat was not touched. Typed so the reconcile pass counts the image
/// pair as attempted: the refusal stands until the pin changes.
#[derive(Debug)]
pub struct TargetRefused(pub String);

impl std::fmt::Display for TargetRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the configured session image {} was refused before the seat was touched",
            self.0
        )
    }
}

impl std::error::Error for TargetRefused {}

/// What an unattended image roll of a private session did (#14112).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rolled {
    /// The idle seat was recreated from the expected image, against the
    /// volume and profile it already had.
    Recreated,
    /// Nothing was done: the seat runs an image the roll never replaces — a
    /// recorded override (issue #14019), an image outside the stock repositories,
    /// or a newer release than the target.
    Kept,
    /// Nothing to do: the seat already runs the expected image, or is not
    /// running (a stopped or missing one is [`recover`]'s, and is rolled by a
    /// later pass once it runs again).
    Unchanged,
}

/// The configured `accounts.session.image`, when one is configured and the
/// block can be read. An unreadable block reads as unset: it changes nothing.
pub(super) fn configured_pin(workspace: &Path) -> Option<String> {
    super::super::session_image::read_session_image_config(workspace)
        .ok()?
        .image
}

/// Whether the seat registered for `profile` follows the configured pin
/// (#17632); `false` without a readable registration.
pub(crate) fn follows_pin(profile: &Path) -> bool {
    registrations(profile).is_some_and(|config| config.follows_pin())
}

/// A recorded override takes precedence (#14451). Otherwise a seat in either
/// stock repository expects `release`, even if started with an explicit tag
/// or digest. A seat in another repository expects its running image. With
/// neither a recorded override nor a container the expected image is unknown
/// (`tokens_pool::session_image::expected_image`). A seat that follows the
/// configured pin expects it, whatever it runs (#17632).
pub(super) fn expected_image(
    config: &Config,
    workspace: &Path,
    running: Option<&str>,
    release: &str,
) -> Option<String> {
    if config.follows_pin() {
        if let Some(pin) = configured_pin(workspace) {
            return Some(pin);
        }
    }
    crate::tokens_pool::session_image::expected_image(
        config.session_image.as_deref(),
        running,
        release,
    )
}

/// [`AccountBusy`] for a seat a job or an unleased worker is using: its image
/// roll waits, and nothing of it is interrupted.
const ROLL_BUSY: &str =
    "private session is busy; moving it onto the daemon's release image waits until it is idle";
/// [`AccountBusy`] for a seat that changed, or stopped being provably idle,
/// between the roll's two looks at it.
const ROLL_CHANGED: &str =
    "private session changed while its image roll was prepared; the roll is retried once it is idle";

/// Unattended image roll of a configured private session (#14112): the
/// counterpart of [`recover`] for a seat that is **running** on an image other
/// than the one the daemon's release expects — a `:latest` seat a daemon roll
/// left behind, or one on the previous release tag. The idle seat is removed
/// and recreated from `image` against its surviving volume and profile, so
/// every clone, branch and credential stays where it was.
///
/// Like [`recover`] it runs under the exclusive account lease, never lifts an
/// operator hold ([`OperatorHeld`]), never runs `prepare`, and re-verifies
/// ownership, mounts and controls afterwards. A seat a job or an unleased
/// worker is using is [`AccountBusy`]: the caller defers and never interrupts.
/// A seat on a recorded override (issue #14019) or an image outside the stock
/// repositories is [`Rolled::Kept`].
///
/// **A seat that follows the configured pin** (`accounts.session.image`,
/// #17632) is the one exception: it is recreated from the configured pin in
/// place of its recorded one — the previous digest of the same repository, a
/// stock image — and its record then names the pin. The target must be the
/// configured pin itself; a pin that cannot be read changes nothing.
///
/// # Checks before stopping the container
///
/// Obtain the image, check the recorded mounts and recheck idle/hold before
/// changing the seat. Keep the original container stopped until its replacement
/// passes verification. A failed replacement restores the original under the lease.
/// A following seat's pin is also probed for the sealed control bundle this
/// daemon enforces before the stop ([`TargetRefused`]).
///
/// # Records
///
/// Every outcome is one `loom.codex_session.image_rolls` record (#17720):
/// `rolled`, `deferred` (busy, changed, or the image is not obtainable),
/// `failed` (the replacement, its rollback, or an error before the seat was
/// touched) or `kept` (an override or an explicit image, a newer release),
/// with the image versions and what the seat kept. An operator hold records
/// nothing: it is not a roll outcome.
///
/// # Errors
/// The seat is busy ([`AccountBusy`]) or held ([`OperatorHeld`]), `image`
/// could not be obtained ([`ImageUnavailable`]) or was refused
/// ([`TargetRefused`]), the seat fails validation, or a Docker call fails.
pub fn roll(
    workspace: &Path,
    name: &str,
    image: &str,
    check_hold: &dyn Fn() -> Result<()>,
) -> Result<Rolled> {
    let (config, dir) = resolve(workspace, name)?;
    let mut notes = RollNotes::new(&config.account, &config.container, image);
    // Only a seat that follows the configured pin has its recorded image
    // replaced (#17632), and only by that pin.
    let onto_pin = config.follows_pin() && configured_pin(workspace).as_deref() == Some(image);
    // An override seat is never rolled (issue #14019): its derived image
    // carries the daemon it was built on, so recreating from it reproduces
    // the same skew, and the stock image is not a replacement for it.
    if config.session_image.is_some() && !onto_pin {
        let advice = match config.image_choice {
            Some(ImageChoice::Explicit) => {
                "started with --image; never replaced while a pin is configured (stop and start \
                 the seat without --image to change its image)"
            }
            _ => {
                "no record of how its image was chosen; `accounts session follow-pin` marks it \
                  to follow accounts.session.image, or stop and start the seat"
            }
        };
        log::warn!(
            "private session {}: runs the configured override image {}; a daemon roll does not \
             move it ({advice})",
            config.account,
            config.session_image.as_deref().unwrap_or_default()
        );
        // Read-only, for the record alone: what the seat runs and keeps.
        if let Some(state) = docker::inspect(&config.container).ok().flatten() {
            notes.on(
                state["Config"]["Image"].as_str().unwrap_or_default(),
                docker::kept_checks(Some(&config), Some(&state)).with_credential(&config.profile),
            );
        }
        notes.kept(RollReason::OverrideImage);
        return Ok(Rolled::Kept);
    }
    let lease = match lease::Lease::acquire(&dir) {
        Ok(lease) => lease,
        Err(error) => {
            if error.downcast_ref::<AccountBusy>().is_some() {
                notes.deferred(RollReason::Busy);
            }
            return Err(error);
        }
    };
    let result =
        roll_under_lease(&config, &dir, workspace, image, onto_pin, &lease, check_hold, &mut notes);
    let held = result
        .as_ref()
        .is_err_and(|error| error.is::<OperatorHeld>());
    let recorded = notes.recorded()
        || result.as_ref().is_err_and(|error| {
            error.is::<image_roll::RollAttempted>() || error.is::<image_roll::Recorded>()
        });
    if result.is_err() && !recorded && !held {
        notes.failed(RollReason::PreflightFailed);
    }
    result
}

/// [`roll`] from the lease on: the seat is looked at, and changed only once
/// every check has passed. Each decision records its own outcome through
/// `notes`; an error that recorded nothing is [`roll`]'s to record. `onto_pin`
/// says the roll moves a seat that follows the pin onto it (#17632).
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn roll_under_lease(
    config: &Config,
    dir: &Path,
    workspace: &Path,
    image: &str,
    onto_pin: bool,
    lease: &lease::Lease,
    check_hold: &dyn Fn() -> Result<()>,
    notes: &mut RollNotes,
) -> Result<Rolled> {
    if load(dir)? != *config {
        notes.deferred(RollReason::Changed);
        return Err(lease::AccountBusy(ROLL_CHANGED).into());
    }
    let held = || -> Result<()> {
        if session_hold::held_across(std::slice::from_ref(&config.profile)) {
            return Err(OperatorHeld.into());
        }
        check_hold()
    };
    let recovered = image_roll::recover_interrupted(workspace, dir, config, &held, Some(image))?;
    let config = recovered.as_ref().unwrap_or(config);
    let state = docker::inspect(&config.container)?;
    let Some(state) = state.filter(|state| reports_running(Some(state))) else {
        // Stopped, restarting or missing: `recover` brings it back in place,
        // and a later pass rolls it once it runs.
        return Ok(Rolled::Unchanged);
    };
    let running = state["Config"]["Image"].as_str().unwrap_or_default();
    notes.on(
        running,
        docker::kept_checks(Some(config), Some(&state)).with_credential(&config.profile),
    );
    if onto_pin {
        // A seat that follows the pin is expected on it whatever it runs —
        // the previous digest of the same repository, which a comparison
        // without the digest cannot tell apart.
        if same_image(running, image) {
            return Ok(Rolled::Unchanged);
        }
    } else {
        if !is_release_image(running) {
            log::warn!(
                "private session {}: runs {}, an image named explicitly rather than the stock \
                 session image; the daemon never substitutes one for it (stop and start \
                 the seat with the image you want)",
                config.account,
                running
            );
            notes.kept(RollReason::ExplicitImage);
            return Ok(Rolled::Kept);
        }
        let running_ref = image_reference(running);
        if running_ref == image {
            return Ok(Rolled::Unchanged);
        }
        // The reconciler's earlier snapshot may describe a different container.
        if DaemonVersion::from_image(running_ref)
            .is_some_and(|version| refuse_downgrade(image, &[&version]).is_err())
        {
            notes.kept(RollReason::NewerRelease);
            return Ok(Rolled::Kept);
        }
    }
    docker::validate(config, &state)?;
    // A released flock can leave a live worker named in job.json. Defer before
    // stale-lease recovery so its record survives and the next pass retries.
    if !docker::idle(Some(&state), &config.container)? {
        notes.deferred(RollReason::Busy);
        return Err(lease::AccountBusy(ROLL_BUSY).into());
    }
    lease.recover(config, Some(&state))?;
    held()?;
    match docker::ensure_image(image) {
        Ok(()) => {}
        Err(error)
            if error
                .downcast_ref::<super::super::docker_cli::DockerTimedOut>()
                .is_some() =>
        {
            return Err(error);
        }
        Err(error) => {
            notes.deferred(RollReason::ImageUnavailable);
            return Err(error.context(ImageUnavailable(image.to_owned())));
        }
    }
    if onto_pin {
        // The pin is a derived image: its sealed control bundle is proven
        // against this daemon before the seat is touched (#17632), exactly
        // as at a create. A refusal leaves the seat running and is not
        // retried for the same pair.
        docker::verify_image(image).context(TargetRefused(image.to_owned()))?;
    }
    check_extra_mounts(workspace, config)?;
    // The recreation must carry exactly the mirror binds the seat has
    // (#14680): a clone that borrows through one dangles without it.
    mirror::ensure_bound(workspace, config)?;
    // Looked at once more under the lease, right before stopping the container:
    // the same container, still running, still provably idle.
    let now = docker::inspect(&config.container)?
        .context("private session disappeared while its image roll was prepared")?;
    if !reports_running(Some(&now))
        || now["Id"] != state["Id"]
        || !docker::idle(Some(&now), &config.container)?
    {
        notes.deferred(RollReason::Changed);
        return Err(lease::AccountBusy(ROLL_CHANGED).into());
    }
    held()?;
    let mut target_config = config.clone();
    target_config.gh_gateway = resolve_gh_gateway(workspace);
    // The original must be safe to restart on rollback. Never substitute
    // a stale recorded bind for a refused replacement.
    docker::check_bind_sources(config)?;
    target_config.seat_secret = resolve_seat_secret()?;
    docker::check_bind_sources(&target_config)?;
    if onto_pin {
        // From here the seat runs the pin: a later recovery recreates it
        // from the same image.
        target_config.session_image = Some(image.to_owned());
    }
    let checks = image_roll::replace(workspace, dir, config, &target_config, &now, image)?;
    log::warn!(
        "private session {}: ran {}; recreated it from {} against its existing volume, clones \
         and profile",
        config.account,
        running,
        image
    );
    notes.rolled(RollReason::ImageRoll, checks);
    Ok(Rolled::Recreated)
}

/// Docker reports the requested bind paths, even after an independent
/// restart. Check their current host targets before admitting work. Keep
/// plain inventory validation available for status and stop.
pub(super) fn validate_for_work(
    workspace: &Path,
    config: &Config,
    state: &serde_json::Value,
) -> Result<()> {
    check_mounts(workspace, config)?;
    docker::validate(config, state)
}

/// Both the current host sources and the full extra-mount policy must
/// still hold when a recorded seat is reused.
pub(super) fn check_mounts(workspace: &Path, config: &Config) -> Result<()> {
    docker::check_bind_sources(config)?;
    check_extra_mounts(workspace, config)
}

/// Refuse the recorded extra read-only mounts a private session must never
/// have (#14451): the host-mode denylist for the host source, and a container
/// target that shadows or nests inside `/workspace`, the `CODEX_HOME` profile,
/// the sealed bundle root or the forge-configuration mount. Run before a
/// container is created, so a refused mount never reaches Docker.
fn check_extra_mounts(workspace: &Path, config: &Config) -> Result<()> {
    if config.extra_mounts.is_empty() {
        return Ok(());
    }
    let reserved = [
        PathBuf::from(ROOT),
        PathBuf::from(PROFILE),
        PathBuf::from(GH_CONFIG),
        PathBuf::from(GH_GATEWAY),
        // The seat class's secret file: an extra mount must never shadow it.
        PathBuf::from(crate::seat_env::IN_SEAT_PATH),
        // The origin mirror bind namespace (#14680): an operator extra mount
        // must never squat on a mirror's `MIRRORS/<slug>/objects` path.
        PathBuf::from(MIRRORS),
    ];
    super::super::session_mount_gate::check_private_extra_mounts(
        &config.extra_mounts,
        workspace,
        &reserved,
    )
}

/// An operator `start` over a container that already exists keeps the
/// image and mounts it was created with; say so when the configuration now
/// asks for something else, so the edit is not mistaken for applied.
fn warn_if_config_drifted(workspace: &Path, config: &Config) {
    let Ok(configured) = super::super::session_image::read_session_image_config(workspace) else {
        return;
    };
    if configured.extra_mounts != config.extra_mounts
        || (configured.image.is_some() && configured.image != config.session_image)
    {
        log::warn!(
            "private session {}: accounts.session image/extraMounts differ from the running \
             container's; they apply after `accounts session stop` and a new `start`",
            config.account
        );
    }
    // Same for the seat class's secret file: a container keeps the bind it
    // was created with.
    if resolve_seat_secret().is_ok_and(|bind| bind != config.seat_secret) {
        log::warn!(
            "private session {}: accounts.session.seatEnv secret file differs from the running \
             container's; it applies after `accounts session stop` and a new `start`, or at the \
             next image roll",
            config.account
        );
    }
}

/// Publish, discard or just list the unpublished branches of an account's
/// private clones (`accounts session recover`, #14030). Same guard policy as
/// a job: resolved workspace identity, a validated running session, and the
/// exclusive account lease held for the whole call — so it can never race a
/// running step, and nothing touches the volume or a branch other than the
/// ones named by an explicit discard scope.
///
/// Every clone is asked. One that refuses or fails is reported in the
/// report's `failed` list, by repository and clone path with its cause, and
/// never taken for clean or done; the clones that answered are still reported
/// and acted on (#17868). After a failure, branch actions continue only on
/// an image that verifies clone identity. A lost exec also requires a fresh
/// idle check. Worktree removal requires every clone to have answered what it owns.
pub fn session_recover(
    workspace: &Path,
    name: &str,
    action: RecoverAction,
    issue: Option<u64>,
    branches: &[String],
    worktrees: &[PathBuf],
) -> Result<RecoverReport> {
    if !worktrees.is_empty()
        && (action != RecoverAction::Discard || !branches.is_empty() || issue.is_some())
    {
        bail!("discard accepts a worktree scope or a branch/issue scope, separately");
    }
    // The worker refuses a scopeless discard too, once per clone; refused
    // here first, it stays the usage error it is instead of reading as every
    // clone having failed (#17868).
    if action == RecoverAction::Discard
        && issue.is_none()
        && branches.is_empty()
        && worktrees.is_empty()
    {
        bail!("discard requires an explicit scope (--branch BRANCH, --issue N or --worktree PATH)");
    }
    let (config, dir) = resolve(workspace, name)?;
    let targets = {
        let mut targets = vec![config.primary()];
        for registered in &config.repositories {
            targets.push(config.target(Some(&registered.repository))?);
        }
        targets
    };
    // Parity with a job on an additional clone: an excluded forge never
    // reaches git, not even for a publish.
    for target in targets.iter().filter(|t| t.slug.is_some()) {
        check_firewall(workspace, &identify(&target.repository)?)?;
    }
    let _lease = lease::Lease::acquire(&dir)?;
    let state = docker::inspect(&config.container)?
        .context("private session is stopped; start it first")?;
    docker::validate(&config, &state)?;
    let id = state["Id"].as_str().context("container id unavailable")?;
    if state["State"]["Running"] != true || !docker::idle(Some(&state), id)? {
        bail!("private session is not running and idle; refuse recover admission");
    }
    // Resolved per exec (an installation token outlives no job), but checked
    // for every clone up front: a publish pushes, and with no write credential
    // for a GitHub clone the in-container helper can only fail, so refuse
    // before ANY exec and name what to provide (#14433). List and discard
    // never push.
    let recovery_targets: Vec<_> = targets
        .iter()
        .map(|target| (target, forge_auth::ExecAuth::resolve(workspace, &target.repository)))
        .collect();
    if action == RecoverAction::Publish {
        if let Some((target, auth)) = recovery_targets
            .iter()
            .find(|(_, auth)| auth.github_token_missing())
        {
            // An owner whose only published credential is provably expired
            // reaches the same bail (`config_dir_for` skips a matched-but-
            // expired directory), but the message must not tell the operator
            // to publish an App config that is already published (#14435).
            if auth.expired() {
                bail!(
                    "private workspace forge credential for {} is expired and no fresher \
                     one is published; the credential refresh has not renewed it; the \
                     unpublished work is retained",
                    target.repository
                );
            }
            bail!(
                "no GitHub write credential for {}: no published App config for the \
                 repository owner was found (.loom/gh-config-by-owner/<owner>/hosts.yml \
                 under the running daemon's workspace root, which this command reads from \
                 the daemon itself; if no daemon answered, start it or export \
                 LOOM_MACHINE_CHECKOUT=<that root> as an override) and no GH_TOKEN is in \
                 the environment; the unpublished work is retained",
                target.repository
            );
        }
    }
    let session = docker::RecoverySession {
        account: &config.account,
        id,
    };
    let paths_by_clone = if worktrees.is_empty() {
        vec![Vec::new(); targets.len()]
    } else {
        // Check every path across all clones while holding the same account
        // lease. A refusal in a later clone must not follow a removal in an
        // earlier one. The worker revalidates its scope before executing it.
        let mut validations = Vec::new();
        let mut refused = Vec::new();
        for (target, auth) in &recovery_targets {
            match docker::recover_target(
                &session,
                target,
                RecoverAction::ValidateWorktrees,
                None,
                &[],
                worktrees,
                auth,
            ) {
                Ok(outcome) => validations.push(outcome),
                Err(failure) => refused.push(refused_clone(target, failure.error)),
            }
        }
        // Every clone is still asked, so one run names each that cannot say
        // what it owns; none of them is taken for owning nothing.
        if !refused.is_empty() {
            bail!(
                "no worktree was removed: {} — rerun once every clone can be read",
                refused
                    .iter()
                    .map(FailedClone::describe)
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
        plan_worktree_discard(worktrees, &validations)?
    };
    let mut clones = Vec::new();
    let mut failed = Vec::new();
    let mut withheld = Vec::new();
    let mut withheld_branch_actions = Vec::new();
    // All execs address the inspected container ID, so one probe suffices.
    let checked_branch_recovery =
        std::cell::LazyCell::new(|| docker::supports_checked_branch_recovery(id));
    let branch_action =
        worktrees.is_empty() && matches!(action, RecoverAction::Publish | RecoverAction::Discard);
    let mut withhold_branch_actions = false;
    let mut remaining = recovery_targets.into_iter().zip(paths_by_clone).peekable();
    while let Some(((target, auth), mut paths)) = remaining.next() {
        // The preflight's ownership answers stop holding once any clone fails:
        // no further removal is issued, and the clones left are only listed.
        if !failed.is_empty() {
            withheld.extend(paths.drain(..).map(|path| path.display().to_string()));
        }
        let action = if !worktrees.is_empty() && paths.is_empty() {
            RecoverAction::List
        } else if withhold_branch_actions {
            withheld_branch_actions.push(target.repository.clone());
            RecoverAction::List
        } else {
            action
        };
        match docker::recover_target(&session, target, action, issue, branches, &paths, &auth) {
            Ok(outcome) => {
                // #18060: a listing, or a recovery that found nothing to
                // act on, leaves the clone as it was.
                if !(outcome.published.is_empty()
                    && outcome.discarded.is_empty()
                    && outcome.removed_worktrees.is_empty())
                {
                    super::dirty_seats::forget(&dir, &target.repository);
                }
                clones.push(outcome);
            }
            Err(failure) => {
                if branch_action && !withhold_branch_actions && remaining.peek().is_some() {
                    // A capability reply proves identity checks, but a lost
                    // client may have left the previous worker running.
                    withhold_branch_actions = !*checked_branch_recovery
                        || (failure.completion_unknown && !recovery_seat_idle(id));
                }
                failed.push(refused_clone(target, failure.error));
            }
        }
    }
    let request = match action {
        RecoverAction::Publish => RecoverRequest::Publish,
        RecoverAction::Discard if worktrees.is_empty() => RecoverRequest::BranchDiscard,
        RecoverAction::Discard => RecoverRequest::WorktreeDiscard,
        RecoverAction::List | RecoverAction::ValidateWorktrees => RecoverRequest::List,
    };
    let report = RecoverReport {
        account: config.account.clone(),
        request,
        clones,
        failed,
        withheld,
        withheld_branch_actions,
    };
    if report.failed.is_empty()
        && action != RecoverAction::List
        && (issue.is_some() || !branches.is_empty() || !worktrees.is_empty())
        && report.clones.iter().all(|clone| {
            clone.published.is_empty()
                && clone.discarded.is_empty()
                && clone.removed_worktrees.is_empty()
        })
    {
        bail!(
            "no clone of this account has unpublished commits on the named branches or a \
             worktree at the named paths; run the listing form (`accounts session recover \
             {name}`) to see what is unpublished and which worktrees are dirty"
        );
    }
    Ok(report)
}

/// Reinspect the pinned container, including its current exec records. A
/// missing, replaced or uninspectable seat cannot authorize another mutation.
fn recovery_seat_idle(id: &str) -> bool {
    let Ok(Some(state)) = docker::inspect_id(id) else {
        return false;
    };
    state["Id"] == id
        && reports_running(Some(&state))
        && docker::idle(Some(&state), id).unwrap_or(false)
}

/// A clone whose recover exec refused or failed, beside the clone (#17868):
/// the bare cause, never Git's stderr (#17224), for the caller to name.
fn refused_clone(target: &Target, error: anyhow::Error) -> FailedClone {
    FailedClone {
        repository: target.repository.clone(),
        path: target.path.clone(),
        error: format!("{error:#}"),
    }
}

pub(super) fn plan_worktree_discard(
    worktrees: &[PathBuf],
    validations: &[RecoverOutcome],
) -> Result<Vec<Vec<PathBuf>>> {
    let mut by_clone = vec![Vec::new(); validations.len()];
    for path in worktrees {
        let name = path.display().to_string();
        let mut owners = validations
            .iter()
            .enumerate()
            .filter(|(_, clone)| clone.cloned && !clone.ignored.contains(&name));
        let Some((index, _)) = owners.next() else {
            bail!("no clone of this account owns worktree {}; nothing removed", path.display());
        };
        if owners.next().is_some() {
            bail!("multiple clones claim worktree {}; nothing removed", path.display());
        }
        by_clone[index].push(path.clone());
    }
    Ok(by_clone)
}

/// Rebind an additional private-clone registration to the repository's
/// canonical URL after a forge transfer (`accounts session rebind`, #14357),
/// keeping its clone, local branches, dirty files and unpublished commits.
///
/// Guards are the job policy's plus the hold check: resolved workspace
/// identity, a firewall check on the NEW url, the exclusive account lease, a
/// running idle session, and no operator hold, all before the first mutation
/// (a busy account is [`AccountBusy`], a held one [`OperatorHeld`]; neither is
/// ever interrupted or lifted). The in-volume step verifies the canonical
/// repository shares history with the clone before anything moves, and
/// reports (changing nothing) when both locations already hold a clone.
/// `workspace.json` is rewritten only after the volume is done, so a crash in
/// between is finished by repeating the call. Re-running a completed rebind
/// verifies and reports it. The primary repository is never rebound here.
pub fn rebind(
    workspace: &Path,
    name: &str,
    from: &str,
    to: &str,
    dry_run: bool,
) -> Result<RebindReport> {
    let (from_id, to_id) = (identify(&repository_url(from)?)?, identify(&repository_url(to)?)?);
    if from_id.key == to_id.key {
        bail!("old and canonical URLs name the same repository; a spelling change needs no rebind");
    }
    let (mut config, dir) = resolve(workspace, name)?;
    let is_primary = |key: &str| identify(&config.repository).is_ok_and(|id| id.key == key);
    if is_primary(&from_id.key) || is_primary(&to_id.key) {
        bail!(
            "the primary repository cannot be rebound; only additional registrations ({})",
            registered_urls(&config)
        );
    }
    let find = |key: &str| {
        config
            .repositories
            .iter()
            .position(|r| identify(&r.repository).is_ok_and(|id| id.key == key))
    };
    let (old_at, new_at) = (find(&from_id.key), find(&to_id.key));
    let from_reg = match (old_at, new_at) {
        (Some(at), _) => config.repositories[at].clone(),
        // Old registration already retired: verify the canonical one.
        (None, Some(at)) => Registered {
            repository: from_id.url.clone(),
            base: config.repositories[at].base.clone(),
            slug: from_id.slug.clone(),
        },
        (None, None) => bail!(
            "neither {} nor {} is registered on this account (registered: {})",
            from_id.url,
            to_id.url,
            registered_urls(&config)
        ),
    };
    if let Some(at) = new_at {
        if config.repositories[at].base != from_reg.base {
            bail!("the old and canonical registrations use different bases; resolve that before rebinding");
        }
    }
    check_firewall(workspace, &to_id)?;
    let _lease = lease::Lease::acquire(&dir)?;
    let state = docker::inspect(&config.container)?
        .context("private session is stopped; start it first")?;
    docker::validate(&config, &state)?;
    if state["State"]["Running"] != true || !docker::idle(Some(&state), &config.container)? {
        return Err(
            lease::AccountBusy("private session is not running and idle; try again later").into()
        );
    }
    if session_hold::held_across(std::slice::from_ref(&config.profile)) {
        return Err(OperatorHeld.into());
    }
    let auth = forge_auth::ExecAuth::resolve(workspace, &to_id.url);
    let outcome = docker::rebind_target(&config, &from_reg, &to_id, dry_run, &auth)?;
    let settled = matches!(
        outcome.status,
        RebindStatus::Moved | RebindStatus::AlreadyBound | RebindStatus::NotCloned
    );
    let canonical = Registered {
        repository: to_id.url.clone(),
        base: from_reg.base.clone(),
        slug: to_id.slug.clone(),
    };
    let wanted: Vec<Registered> = {
        let mut list = Vec::new();
        for registered in &config.repositories {
            let key = identify(&registered.repository).map(|id| id.key).ok();
            if key.as_deref() == Some(from_id.key.as_str())
                || key.as_deref() == Some(to_id.key.as_str())
            {
                if !list.contains(&canonical) {
                    list.push(canonical.clone());
                }
            } else {
                list.push(registered.clone());
            }
        }
        list
    };
    let registration_changed = wanted != config.repositories;
    if settled && registration_changed && !dry_run {
        config.repositories = wanted;
        save(&dir.join("workspace.json"), &config)?;
    }
    Ok(RebindReport {
        account: config.account.clone(),
        from: from_id.url,
        to: to_id.url,
        base: from_reg.base,
        status: outcome.status,
        registration_changed: registration_changed && (settled || dry_run),
        clone_path: format!("{WORK_ROOT}/{}", to_id.slug),
        before: if outcome.from.populated {
            outcome.from
        } else {
            outcome.to.clone()
        },
        after: outcome.to,
    })
}

fn registered_urls(config: &Config) -> String {
    std::iter::once(config.repository.as_str())
        .chain(config.repositories.iter().map(|r| r.repository.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Mark every private seat on this host as following the configured
/// `accounts.session.image` (#17632), reporting what happened to each.
///
/// A seat whose record predates its image provenance cannot say whether its
/// image was inherited from the pin or chosen with `--image`, so it is never
/// moved onto the pin until someone says it follows it: here, for every seat
/// at once. Each record is rewritten under its exclusive account lease, so a
/// job, a start or a roll holding the seat is never raced and neither write
/// is lost; a busy seat is reported and left for a later run (safe to
/// repeat). A seat recorded as started with `--image` is never converted, and
/// one that already follows the pin is left alone. No container is stopped or
/// started: the reconcile pass moves a marked seat onto the pin once idle.
///
/// Every seat counts, whether or not a registered workspace lists its account:
/// the seats are the `.private-sessions` directories of the Codex profile root
/// that hold a `workspace.json`. Sorted by account.
///
/// # Errors
/// The Codex profile root is disabled or cannot be listed.
pub fn follow_all() -> Result<Vec<SeatFollow>> {
    let root = crate::tokens_pool::paths::codex_profile_root().context(
        "the Codex profile root is disabled (LOOM_CODEX_PROFILE_ROOT); no private seat can be found",
    )?;
    let sessions = root.join(".private-sessions");
    let entries = match std::fs::read_dir(&sessions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(
                anyhow::Error::from(error).context(format!("cannot list {}", sessions.display()))
            );
        }
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        // A seat's state is a real directory beside its profile, never a link.
        if !entry.file_type()?.is_dir() || !entry.path().join("workspace.json").is_file() {
            continue;
        }
        let mut seat = SeatFollow {
            account: entry.file_name().to_string_lossy().into_owned(),
            outcome: FollowOutcome::Unreadable,
            error: None,
        };
        let result = follow_seat(&entry.path(), &mut seat.account);
        match result {
            Ok(outcome) => seat.outcome = outcome,
            Err(error) if error.downcast_ref::<AccountBusy>().is_some() => {
                seat.outcome = FollowOutcome::Busy;
            }
            Err(error) => seat.error = Some(format!("{error:#}")),
        }
        out.push(seat);
    }
    out.sort_by(|a, b| a.account.cmp(&b.account));
    Ok(out)
}

/// [`follow_all`] for one seat's state directory: read, mark and write under
/// the account lease, or say why not.
fn follow_seat(dir: &Path, account: &mut String) -> Result<FollowOutcome> {
    let mut located = |config: &Config| -> Result<()> {
        account.clone_from(&config.account);
        anyhow::ensure!(
            state_dir(&config.profile)? == dir.canonicalize()?,
            "the record belongs to the profile {}, not this directory",
            config.profile.display()
        );
        Ok(())
    };
    located(&load(dir)?)?;
    // Everything else that rewrites a seat's record holds this lease for its
    // whole read-modify-write, so the mark and that change cannot lose each other.
    let _lease = lease::Lease::acquire(dir)?;
    let mut config = load(dir)?;
    located(&config)?;
    match config.image_choice {
        Some(ImageChoice::Explicit) => Ok(FollowOutcome::Explicit),
        Some(ImageChoice::Pin) => Ok(FollowOutcome::AlreadyFollowed),
        None => {
            config.image_choice = Some(ImageChoice::Pin);
            save(&dir.join("workspace.json"), &config)?;
            log::info!(
                "private session {account}: marked as following accounts.session.image; the \
                 reconcile pass moves it onto the configured pin once it is idle"
            );
            Ok(FollowOutcome::Marked)
        }
    }
}

/// The `running` status field from a `docker inspect` object. Docker sets
/// `State.Running=true` while a crash-looping seat backs off under
/// `--restart unless-stopped`, so the shared `container_running` rule
/// (`Restarting` is down, #10453) decides, not `State.Running` alone (#15015).
pub(super) fn reports_running(state: Option<&serde_json::Value>) -> bool {
    state.is_some_and(super::super::session_state::container_running)
}

fn snapshot(config: Config, dir: &Path, workspace: &Path) -> Result<Status> {
    let state = docker::inspect(&config.container)?;
    if let Some(state) = &state {
        docker::validate(&config, state)?;
    }
    let running = state.as_ref().and_then(|s| s["Config"]["Image"].as_str());
    let release = release_session_image(DAEMON_RELEASE_TAG);
    Ok(Status {
        workspace_mode: MODE,
        private_root: REPO,
        container_id: state
            .as_ref()
            .and_then(|s| s["Id"].as_str().map(str::to_owned)),
        image: running.map(str::to_owned),
        expected_image: expected_image(&config, workspace, running, &release),
        follows_pin: config.follows_pin(),
        extra_mounts: config.extra_mounts.clone(),
        running: reports_running(state.as_ref()),
        held: session_hold::held_across(std::slice::from_ref(&config.profile)),
        lease: lease::read(dir)?,
        admission: lease::admission(dir)?,
        config,
    })
}

pub fn status(workspace: &Path, name: &str) -> Result<Status> {
    let (config, dir) = resolve(workspace, name)?;
    snapshot(config, &dir, workspace)
}

pub fn stop(workspace: &Path, name: &str, force: bool) -> Result<Status> {
    let (config, dir) = resolve(workspace, name)?;
    let lease = lease::Lease::acquire(&dir)?;
    let state = docker::inspect(&config.container)?;
    if state.is_none() {
        lease.recover(&config, None)?;
    }
    if let Some(state) = &state {
        docker::validate(&config, state)?;
    }
    if !force && !docker::idle(state.as_ref(), &config.container)? {
        bail!("private session has a surviving worker; wait for cleanup or explicitly use --force");
    }
    // A stop is deliberate, so it stays down: the operator hold is written
    // under the exclusive lease, before `docker stop`, and the reconciler's
    // unattended `recover` refuses a held account until an operator `start`
    // lifts it (#10453, #12772). Written even when no container exists, so a
    // session already gone is not recreated behind the operator either.
    session_hold::write_hold(&config.profile, session_hold::now_unix_ms())?;
    if state.is_some() {
        docker::command(&["stop", "--time", "15", &config.container])?;
        let stopped =
            docker::inspect(&config.container)?.context("container disappeared during stop")?;
        if stopped["State"]["Running"] != false {
            bail!("container stop not confirmed");
        }
        docker::command(&["rm", &config.container])?;
    }
    // Deliberately retain the volume, account profile and clone identity.
    lease.finish()?;
    snapshot(config, &dir, workspace)
}

/// CLI-process entry point: session-exec installs cancellation handlers.
/// Daemon integration must launch this command as a child, not call it in-process.
pub fn run_job(workspace: &Path, args: JobArgs) -> Result<i32> {
    run_job_with(workspace, args, crate::session_exec::run_host)
}

pub(super) fn run_job_with(
    workspace: &Path,
    args: JobArgs,
    run: impl FnOnce(crate::session_exec::HostArgs) -> Result<i32>,
) -> Result<i32> {
    if args.owner.is_empty() || args.owner.chars().any(char::is_control) {
        bail!("job owner must be a nonempty, printable identity");
    }
    let (config, dir) = resolve(workspace, &args.name)?;
    let target = config.target(args.repository.as_deref())?;
    if target.slug.is_some() {
        // Before the lease and any clone: an excluded forge never reaches git.
        check_firewall(workspace, &identify(&target.repository)?)?;
    }
    // #17486: resolved before the lease, so the job's window is never spent
    // on a configuration lookup.
    let maintenance = super::seat_reclaim::Maintenance::resolve(workspace);
    let lease = lease::Lease::acquire(&dir)?;
    let state = docker::inspect(&config.container)?
        .context("private session is stopped; start it first")?;
    validate_for_work(workspace, &config, &state)?;
    lease.recover(&config, Some(&state))?;
    if state["State"]["Running"] != true || !docker::idle(Some(&state), &config.container)? {
        bail!("private session is not running and idle; refuse job admission");
    }
    // One bounded maintenance turn before the job begins (#17486): the seat
    // is leased and idle, so nothing in flight is preempted.
    let state = super::seat_reclaim::admission_turn(
        workspace,
        &maintenance,
        &config,
        &dir,
        &state,
        &std::cell::Cell::new(None),
    )?
    .unwrap_or(state);
    let id = state["Id"].as_str().context("container id unavailable")?;
    let mut job = lease::Job {
        owner: args.owner,
        kind: args.kind,
        issue: args.issue,
        branch: args.branch.clone(),
        container_id: id.to_owned(),
        base_revision: String::new(),
        host_pid: std::process::id(),
        control: String::new(),
        repository: if target.slug.is_some() {
            target.repository.clone()
        } else {
            String::new()
        },
    };
    // Publish before clone/fetch/branch operations; a host crash cannot turn a
    // still-running preparation exec into an apparently free account.
    lease.begin(&job)?;
    docker::reclaim_legacy_uv_venv(&state, id)?;
    job.base_revision =
        docker::prepare_target(&config, workspace, &target, id, args.branch.as_deref())?;
    job.control = docker::control(&config, id)?;
    lease.begin(&job)?;
    // A fresh credential for the job's own exec (#13916), never the one the
    // prepare exec carried: a long preparation must not hand the job a token
    // that is already close to expiry.
    let auth = forge_auth::ExecAuth::resolve(workspace, &target.repository);
    if let Some(life) = auth.job_start_life(std::time::SystemTime::now()) {
        eprintln!("private session: {life}");
    }
    let mut env: Vec<String> = auth.names().iter().map(|name| (*name).to_owned()).collect();
    // Supervised jobs are mutable work too: carry the same forced guard policy
    // and the bound identity the adapter path carries.
    env.extend(bundle::policy_env());
    env.push(format!("LOOM_PRIVATE_CLONE={}", target.path));
    env.push(format!("LOOM_PRIVATE_CONTROL={}", job.control));
    env.push(format!("LOOM_PRIVATE_REPOSITORY={}", target.repository));
    env.push(UV_PROJECT_ENV.into());
    // #17921: the login the job's pushes carry, when this exec's credential
    // proves it, as every dispatched step is told.
    let mut child_env = auth.child_env();
    if let Some((name, slug)) = forge_auth::writer_login_env(&auth, workspace) {
        env.push(name.to_owned());
        child_env.push((name.to_owned(), slug));
    }
    docker::recheck_control(&config, id, &job.control)?;
    let mut exec = crate::session_exec::HostArgs {
        owner_pid: None,
        container: config.container.clone(),
        workdir: target.path.clone(),
        env,
        child_env,
        stderr_file: None,
        codex_stdout_id: None,
        command: args.command,
    };
    crate::seat_env::extend_job_env(&mut exec, &target.repository, job.issue);
    // The job's token is renewed while it runs, and not after (#17933).
    let code = super::job_token::supervise(
        exec,
        &auth,
        workspace,
        &target.repository,
        &lease.dir,
        &job,
        run,
    )?;
    let after =
        docker::inspect(&config.container)?.context("session disappeared before lease release")?;
    if after["Id"] != id || !docker::idle(Some(&after), &config.container)? {
        bail!("worker returned but account idle state is unproven; retain lease for recovery");
    }
    lease.finish()?;
    Ok(code)
}

/// The leased seat maintenance pass (#14678): the periodic, all-clones idle
/// counterpart of [`run_job`]'s admission. Same exclusive account lease and
/// the same containment + running-and-idle proof, but **no job and no
/// `docker::prepare_target`** — preparation runs `clean_worktrees`, which
/// refuses a dirty worktree, while this pass must reach a dirty seat's
/// scratch and report its dirty worktrees as preserved instead of stopping.
///
/// Every seat is independent: a busy, stopped or non-idle seat is skipped
/// with its typed reason ([`super::seat_reclaim::SeatSkip`] — a retry is the
/// next pass's job, not a failure), never holding up the others. The
/// `.identity` record of every clone the pass keeps, and the private-clone
/// invariants (an alternate only ever being the clone's own read-only origin
/// mirror, #14680), are untouched — the in-container verb only ever removes
/// step scratch, clean, published, merged-past-grace worktrees, the working
/// tree of an idle additional clone and, past a second idle window (#16145),
/// such a clone whole, its record with it.
/// The walk over every seat with explicit verb windows and no maintenance
/// record in play — the pass exactly as it ran before #17486. The
/// configuration-resolved form the daemon drives is [`seat_reclaim_paced`].
/// Test seam: production always resolves its windows and record.
#[cfg(test)]
pub(super) fn seat_reclaim_walk(
    workspace: &Path,
    windows: &super::seat_reclaim::VerbWindows,
    pacing: Option<&super::seat_reclaim::Maintenance>,
) -> Vec<super::seat_reclaim::SeatWalkResult> {
    seat_reclaim_seats(workspace, windows, pacing)
}

/// [`seat_reclaim`] as the production walk drives it (#17486): the verb's
/// windows and the seat's maintenance record in play. A seat whose last turn
/// — a job admission's or an earlier walk's — is within the minimum interval
/// is skipped [`SeatSkip::Recent`] rather than swept a second time, and a
/// seat the walk sweeps is recorded, so the next admission waits too.
pub fn seat_reclaim_paced(
    workspace: &Path,
    maintenance: &super::seat_reclaim::Maintenance,
) -> Vec<super::seat_reclaim::SeatWalkResult> {
    seat_reclaim_seats(workspace, &maintenance.windows, Some(maintenance))
}

fn seat_reclaim_seats(
    workspace: &Path,
    windows: &super::seat_reclaim::VerbWindows,
    pacing: Option<&super::seat_reclaim::Maintenance>,
) -> Vec<super::seat_reclaim::SeatWalkResult> {
    use super::super::account_registry::{account_inventory, AccountProvider};

    let mut out = Vec::new();
    let Ok(accounts) = account_inventory(workspace, AccountProvider::Codex) else {
        return out;
    };
    for descriptor in accounts {
        let name = descriptor.id.name.clone();
        // A tolerant read: an account without a private workspace is not a
        // seat, and one whose state cannot be read is skipped below by name.
        let Some(config) = registrations(&descriptor.credential_reference) else {
            continue;
        };
        // #14777's baseline: one monotonic timer per seat attempt, so a walk
        // report distinguishes how long each seat took — a cheap skip from a
        // 600s-bounded exec — where the `reaper.pass` spans alone publish
        // only point-in-time results.
        let started = std::time::Instant::now();
        // The image the container runs, for the seat's `loom.seat_reclaim`
        // span (#17217): filled once the attempt inspects the container, so
        // it is known for a seat that ran as well as for one the verb
        // refused, and `None` for an attempt that returned before that.
        let mut image = None;
        let result = seat_reclaim_one(workspace, &config, windows, pacing, &mut image);
        out.push(super::seat_reclaim::SeatWalkResult {
            account: name,
            result,
            elapsed: started.elapsed(),
            image,
        });
    }
    out
}

/// One seat's pass; every early return is a typed skip, never an error worth
/// failing the host pass over. `Busy`, `Stopped` and `NotIdle` are the pass
/// working as designed; every other step's failure is a seat the pass should
/// have reached and could not, and the walk reports it at `warn` (#15968)
/// with the failing step's token on its span (#17485).
/// `image` receives the session image reference the container runs, set as
/// soon as the container is inspected (#17217), so a skip before that point
/// leaves it `None`.
fn seat_reclaim_one(
    workspace: &Path,
    config: &Config,
    windows: &super::seat_reclaim::VerbWindows,
    pacing: Option<&super::seat_reclaim::Maintenance>,
    image: &mut Option<String>,
) -> Result<super::seat_reclaim::SeatReclaimOutcome, super::seat_reclaim::SeatSkip> {
    use super::seat_reclaim::{SeatFailure, SeatSkip};
    let dir = state_dir(&config.profile)
        .map_err(|e| SeatSkip::failed(SeatFailure::StateDir, e.to_string()))?;
    let lease = lease::Lease::acquire(&dir).map_err(|error| {
        if error.downcast_ref::<AccountBusy>().is_some() {
            SeatSkip::Busy
        } else {
            SeatSkip::failed(SeatFailure::Lease, error.to_string())
        }
    })?;
    let state = docker::inspect(&config.container)
        .map_err(|e| SeatSkip::failed(SeatFailure::Inspect, e.to_string()))?
        .ok_or(SeatSkip::Stopped)?;
    *image = state["Config"]["Image"].as_str().map(str::to_owned);
    validate_for_work(workspace, config, &state)
        .map_err(|e| SeatSkip::failed(SeatFailure::Containment, e.to_string()))?;
    lease
        .recover(config, Some(&state))
        .map_err(|e| SeatSkip::failed(SeatFailure::Lease, e.to_string()))?;
    if state["State"]["Running"] != true
        || !docker::idle(Some(&state), &config.container)
            .map_err(|e| SeatSkip::failed(SeatFailure::Idle, e.to_string()))?
    {
        return Err(SeatSkip::NotIdle);
    }
    if state["Id"].as_str().is_none() {
        return Err(SeatSkip::failed(SeatFailure::ContainerIdentity, "container id unavailable"));
    }
    // The seat's maintenance record (#17486) is in play once a job admission
    // has left one or this workspace turns maintenance on; with neither the
    // walk is exactly what it was. A seat turned recently — by an admission
    // or an earlier walk — waits for its interval instead of being swept
    // twice in a row.
    let recorded = dir.join(super::seat_reclaim::MAINTENANCE_RECORD).exists();
    if let Some(maintenance) = pacing {
        if (recorded || maintenance.window.is_some())
            && !super::seat_reclaim::turn_due(&dir, chrono::Utc::now(), maintenance.min_interval)
        {
            return Err(SeatSkip::Recent);
        }
    }
    // The credential scope of the account's primary repository, the same
    // context `recover` execs under: the verb's PR probes need a forge
    // identity, and the scope never widens past the account's own remotes.
    let auth = forge_auth::ExecAuth::resolve(workspace, &config.repository);
    // The image the container runs rides into the skip (#15968), so the
    // warning names exactly what an operator has to update.
    let outcome = super::seat_reclaim::endpoint_skip(
        docker::seat_reclaim(
            config,
            windows.max_age_secs,
            windows.clone_max_age_secs,
            windows.clone_remove_after_secs,
            windows.grace_secs,
            &auth,
        ),
        state["Config"]["Image"].as_str(),
    );
    if let Ok(outcome) = &outcome {
        super::dirty_seats::maintained(&dir, outcome);
    }
    if outcome.is_ok() && pacing.is_some_and(|m| recorded || m.window.is_some()) {
        let _ = super::seat_reclaim::record_turn(&dir, chrono::Utc::now());
    }
    outcome
}
