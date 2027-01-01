//! The selected account and its preparation lease travel together to spawn.
use super::*;
use std::cell::Cell;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// The seat writer state `roles draw --explain` reports (#14936).
pub(crate) use super::forge_auth::WriterView;

/// Every matching seat is busy, or none was offered to the walk at all;
/// self-heals as seats free. A seat that was offered and failed its own
/// preparation is reported by [`exhausted_error`] instead, so its refusal
/// stays diagnosable and the draw can fall through (#15397).
pub(super) const NO_IDLE_SEAT: &str = "no idle seat";
/// The resolved repository is served by no inventoried account: a routing
/// misconfiguration, not contention (#14512).
pub(super) const NO_SEAT_SERVES_REPOSITORY: &str = "no seat serves this repository";
pub(super) const WRONG_ACCOUNT: &str =
    "private dispatch account or profile does not match the named account";

/// Match the adapter's home precedence. A session may supply a home only
/// when it agrees with the operator's binding, including a named account.
/// Refuse the resume before any lease or host-mode early return so the
/// caller can retry fresh with the original binding intact.
fn pinned_home(
    root: &Path,
    resume: Option<&Path>,
    name: Option<&std::ffi::OsStr>,
) -> Result<Option<PathBuf>> {
    let home = adapter::home_override();
    let Some(resume) = resume else {
        return Ok(home);
    };
    // NO_EXPORT ignores the resume's LOOM_CODEX_HOME entirely.
    if std::env::var_os("LOOM_SPAWN_NO_EXPORT").is_some_and(|v| !v.is_empty()) {
        bail!("{WRONG_ACCOUNT}");
    }
    let explicit = match (home, name) {
        (Some(path), _) => Some(path),
        // With private seats, fresh dispatch prepares a registry account by
        // name. On a shared host it leaves the pin for spawn-codex.sh, where
        // the same text identifies a directory and may be a different seat.
        (None, Some(name)) if uses_private(root)? => {
            Some(account(root, name.to_str().context(WRONG_ACCOUNT)?)?.credential_reference)
        }
        (None, Some(name)) => {
            let name = name.to_str().context(WRONG_ACCOUNT)?;
            crate::tokens_pool::account_registry::validate_name(name)?;
            Some(adapter::named_home(Path::new(name)).context(WRONG_ACCOUNT)?)
        }
        (None, None) => None,
    };
    if let Some(path) = explicit {
        if !path.is_absolute() || path.canonicalize()? != resume.canonicalize()? {
            bail!("{WRONG_ACCOUNT}");
        }
    }
    Ok(Some(resume.to_owned()))
}

/// Champion is not started on a seat whose image answers
/// `champion.standingAuthorizations` from the clone's committed config (#17695):
/// a prompt older than that image's fix would merge under it. A stock seat is
/// rolled to this daemon's release once idle (#14112); a configured override
/// image has to be rebuilt.
pub(super) const STALE_STANDING_AUTH_IMAGE: &str =
    "seat image too old for Champion: it cannot read the dispatched \
     champion.standingAuthorizations; roll or rebuild the session image";

/// How many seats may fail to read the repository before one walk stops
/// offering it more (#17684). Every seat reads the same repository, so the
/// rest would very likely fail too, at 20-odd seconds each. One failure proves
/// nothing (a damaged clone or a full disk also fails a fetch), and with a
/// limit of two a single broken seat would let one transient error end the walk.
const REPOSITORY_READ_FAILURES_MAX: usize = 3;

/// A preparation that succeeded but took at least this long is logged
/// (#17684): the failed ones took 22 to 23 s each.
const SLOW_PREPARATION: Duration = Duration::from_secs(10);

/// The one descriptor a private dispatch hands its account lease down on.
/// Also the only value `roll_pause::resume::release_inherited_lease` accepts.
pub(crate) const LEASE_FD: i32 = 198;

/// What the launch a seat is prepared for does on the forge (#14936).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgeNeed {
    /// Pushes and attributed writes as the fleet's writer: Builder, Doctor,
    /// and the sweeps and steps that host them. A GitHub target with no
    /// usable writer is refused before the lease.
    Writer,
    /// No push of its own: admission keeps its earlier path and refuses only
    /// a provably expired credential.
    Any,
}

impl ForgeNeed {
    /// The need of a launch for `role`, in any spelling [`canonical_role`]
    /// accepts.
    ///
    /// Only the roles whose job IS a push (Builder, Doctor, the sweep
    /// lifecycle) need the writer. Judge and Guide do push in some lanes (a
    /// branch update or conflict resolution, a docs PR branch), but those are
    /// conditional, and most of their launches only read: refusing them
    /// without a writer would change admission for seats that are mostly
    /// fine (#14936 scopes itself to Builder and Doctor). They are admitted
    /// on the earlier rule and fail at push time if the lane is reached.
    ///
    /// [`canonical_role`]: crate::runtime_admission::canonical_role
    #[must_use]
    pub fn of_role(role: &str) -> Self {
        match crate::runtime_admission::canonical_role(role) {
            Some("builder" | "doctor" | "sweep-lifecycle") => Self::Writer,
            _ => Self::Any,
        }
    }

    /// The need a job kind alone implies: a sweep hosts the Builder and
    /// Doctor steps, so it pushes; a role job's need is its role's, which the
    /// kind does not name.
    #[must_use]
    pub fn of_kind(kind: JobKind) -> Self {
        match kind {
            JobKind::Sweep => Self::Writer,
            JobKind::Role | JobKind::Interactive => Self::Any,
        }
    }
}

/// The seat writer state of `workspace` for its logical repository, as
/// `roles draw --explain` reports it (#14936).
pub(crate) fn writer_state(
    workspace: &Path,
    now: std::time::SystemTime,
) -> super::forge_auth::WriterView {
    let repository = logical_repository(workspace);
    super::forge_auth::writer_view(
        workspace,
        repository.as_deref(),
        &|name| std::env::var_os(name),
        &|dir| super::forge_auth::read_token(dir, None),
        crate::credential_preflight::primary_workspace_root().as_deref(),
        &crate::cli::common::primary_workspace_root_from_daemon,
        now,
    )
}

pub struct Selection {
    pub name: String,
    profile: PathBuf,
    prepared: Option<Prepared>,
    /// The containment proof this selection's own admission walk captured
    /// (#14626). The walk proves every winning candidate before it can win;
    /// the admission that consumes this selection runs against exactly that
    /// proof instead of re-proving the same seat a second Docker
    /// inspect-and-exec round-trip later. Never carried across an await, a
    /// lock or a second dispatch: it is spent by the one admission it was
    /// taken for, and anything later proves fresh.
    proven: Option<containment::ContainmentProof>,
}

struct Prepared {
    lease: lease::Lease,
    /// The clone THIS execution was prepared in (#10796). Every later proof,
    /// admission and launch is bound to it, never to the account's primary.
    target: Target,
    record: Option<export::PreparedRecord>,
    handed_off: std::cell::Cell<bool>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        // Preparation completed and no child was given the descriptor. On a
        // preparation failure no Prepared is constructed: durable uncertainty
        // remains for the next idle-proof recovery.
        if !self.handed_off.get() {
            let _ = self.lease.finish();
            if let Some(record) = &self.record {
                let _ = record.rollback();
            }
        }
    }
}

/// Cheap inventory-only check, usable under a registry mutex. It never probes
/// Docker or credentials. Old lock-held retry paths must stop for recovery.
pub fn uses_private(root: &Path) -> Result<bool> {
    if super::super::paths::codex_profile_root().is_none() {
        return Ok(false);
    }
    for account in super::super::account_registry::account_inventory_quiet(
        root,
        super::super::account_registry::AccountProvider::Codex,
    )? {
        if state_dir(&account.credential_reference)?
            .join("workspace.json")
            .exists()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

enum SeatPolicy<'a> {
    /// Containment admission (#8787): every eligible seat is tried at most
    /// once, and a candidate only wins when a containment proof can be taken
    /// for it — the winning lease, proof and launch stay bound to one seat.
    Contained { role: &'a str },
    /// Launch through the admitted runtime's own preparation: a busy seat is
    /// passed over for the next eligible one, with no containment requirement
    /// of its own.
    Existing { role: Option<&'a str> },
    Idle {
        role: &'a str,
        host_only: Option<&'a str>,
    },
    /// The one account a caller resolved by name and must launch on: never
    /// walks, so a busy named seat refuses with its own reason instead of
    /// handing back a different seat (#14627).
    Named(&'a Config),
}

/// Why the bounded seat walk passed one candidate over.
enum SeatOutcome {
    /// Another holder owns the seat's exclusive lease, or its session is
    /// already running work.
    Busy,
    /// The seat was idle but could not be prepared — a containment proof that
    /// could not be taken, a stopped session, an expired credential. Carries
    /// that refusal's own text, so an idle seat is never counted as busy.
    Failed(String),
}

/// Every eligible seat was tried once and none could be prepared. Names each
/// seat and why it was passed over, so a refusal can be read (#14578).
#[derive(Debug)]
pub(super) struct NoEligibleSeat {
    summary: String,
    /// Every tried seat was busy: the pool has no idle seat at all. A seat
    /// that failed for any other reason never turns this on.
    pub(super) all_busy: bool,
}

impl std::fmt::Display for NoEligibleSeat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary)
    }
}

impl std::error::Error for NoEligibleSeat {}

/// One line: refusal texts ride host logs and draw rows, never multi-line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a seat's preparation failed on reading the repository itself: the
/// clone, the fetch, or the relay's refusal of either (#17684).
///
/// Read from the refusal's text, because the worker that wrote it is the
/// session image's and can be older than this daemon.
pub(super) fn repository_read_failed(reason: &str) -> bool {
    let Some(refusal) = reason.strip_prefix(docker::PREPARE_REFUSED) else {
        return false;
    };
    // The recovery of a clone whose mirror is gone wraps its own clone's error.
    let read = refusal
        .split_once("could not be staged from origin (")
        .map_or(refusal, |(_, inner)| inner);
    read.starts_with("workspace Git fetch failed (")
        || read.starts_with("workspace Git clone failed (")
        // `relay <host> …` is the relay's answer. `relay Git …` is a refusal
        // of the route's configuration, made before anything is read.
        || (read.starts_with("relay ") && !read.starts_with("relay Git "))
}

/// Each tried seat and why it was passed over.
fn passed_over_detail(passed_over: &[(String, SeatOutcome)]) -> String {
    passed_over
        .iter()
        .map(|(name, outcome)| match outcome {
            SeatOutcome::Busy => format!("{name} busy"),
            SeatOutcome::Failed(error) => format!("{name} failed: {error}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The error for a walk that exhausted every eligible seat.
fn exhausted_error(passed_over: &[(String, SeatOutcome)]) -> NoEligibleSeat {
    let busy = passed_over
        .iter()
        .filter(|(_, outcome)| matches!(outcome, SeatOutcome::Busy))
        .count();
    NoEligibleSeat {
        summary: format!(
            "no eligible seat could be prepared ({} of {} eligible seats idle): {}",
            passed_over.len() - busy,
            passed_over.len(),
            passed_over_detail(passed_over)
        ),
        all_busy: busy == passed_over.len(),
    }
}

/// The error for a walk stopped with eligible seats left, because
/// `unreadable` seats could not read the repository (#17684). It gives no pool
/// size: the walk never learned how many of the others were idle.
fn unreadable_error(unreadable: usize, passed_over: &[(String, SeatOutcome)]) -> NoEligibleSeat {
    NoEligibleSeat {
        summary: format!(
            "no eligible seat could be prepared (stopped: {unreadable} seats could not read the \
             repository, others untried): {}",
            passed_over_detail(passed_over)
        ),
        all_busy: false,
    }
}

/// The log line for a seat that prepared, when it was slow to (#17684).
fn slow_preparation(seat: &str, repository: &str, took: Duration) -> Option<String> {
    (took >= SLOW_PREPARATION).then(|| {
        format!("Codex seat {seat}: preparing {repository} took {:.1}s", took.as_secs_f64())
    })
}

#[cfg(test)]
impl Selection {
    /// A held reservation (lease taken, job begun) for tests in other modules,
    /// shaped like the one `reserve_seat` hands a read-only launch (#14481).
    pub(crate) fn reserved_for_test(dir: &Path) -> Self {
        let lease = lease::Lease::acquire(dir).unwrap();
        lease
            .begin(&lease::Job {
                owner: "test".into(),
                kind: JobKind::Role,
                issue: None,
                branch: None,
                container_id: "a".repeat(64),
                base_revision: String::new(),
                host_pid: std::process::id(),
                control: "c".repeat(64),
                repository: String::new(),
            })
            .unwrap();
        let config = Config {
            schema_version: 1,
            account: "fixture".into(),
            container: "c".into(),
            engine: "e".into(),
            docker_desktop: false,
            repository: "https://example.invalid/owner/repo".into(),
            base: "main".into(),
            repositories: vec![],
            volume: "v".into(),
            profile: PathBuf::from("/nonexistent"),
            gh_config: None,
            gh_gateway: None,
            seat_secret: None,
            session_image: None,
            extra_mounts: Vec::new(),
            mirror_binds: Vec::new(),
            image_choice: None,
        };
        Selection {
            name: "fixture".into(),
            profile: dir.join("profile"),
            prepared: Some(Prepared {
                lease,
                target: Config::primary(&config),
                record: None,
                handed_off: std::cell::Cell::new(false),
            }),
            proven: None,
        }
    }
}

impl Selection {
    /// [`Self::prepare_as`] with the need the job kind alone implies,
    /// [`ForgeNeed::of_kind`] (`kind`): a [`JobKind::Sweep`] needs a writer,
    /// and a [`JobKind::Role`] job is admitted as [`ForgeNeed::Any`]. The seat
    /// is still selected for the process's `LOOM_ROLE`, so a Builder or Doctor
    /// launch that reaches for this shorter entry point gets its role's seat
    /// and silently loses the pre-lease missing-writer refusal (#14936): the
    /// lease is taken, the job begins, and its first `git fetch` runs
    /// credential-less. A role job whose role pushes must call
    /// [`Self::prepare_as`] with [`ForgeNeed::of_role`].
    pub fn prepare(
        root: &Path,
        runtime: &str,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
    ) -> Result<Option<Self>> {
        Self::prepare_as(root, runtime, model, kind, issue, owner, ForgeNeed::of_kind(kind))
    }

    /// [`Self::prepare`] for a launch whose forge need is known beyond its
    /// job kind — a role job's need is its role's (#14936). The role for seat
    /// selection is the process's `LOOM_ROLE`.
    pub fn prepare_as(
        root: &Path,
        runtime: &str,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        need: ForgeNeed,
    ) -> Result<Option<Self>> {
        let role = std::env::var("LOOM_ROLE").ok();
        Self::prepare_for_role(root, runtime, model, kind, issue, owner, role.as_deref(), need)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_for_role(
        root: &Path,
        runtime: &str,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        role: Option<&str>,
        need: ForgeNeed,
    ) -> Result<Option<Self>> {
        Self::prepare_with(
            root,
            runtime,
            model,
            kind,
            issue,
            owner,
            SeatPolicy::Existing { role },
            need,
            false,
            None,
        )
    }

    /// Reserve a seat for a host-admitted read-only launch. Try each eligible
    /// seat at most once, and keep the successful lease through the spawn.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_idle(
        root: &Path,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        role: &str,
        need: ForgeNeed,
        host_only: Option<&str>,
        probe: bool,
    ) -> Result<Option<Self>> {
        Self::prepare_idle_with_pin(
            root, model, kind, issue, owner, role, need, host_only, probe, None,
        )
    }

    /// [`Self::prepare_idle`] pinned to one recorded Codex profile (#18123).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_idle_pinned(
        root: &Path,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        role: &str,
        need: ForgeNeed,
        host_only: Option<&str>,
        probe: bool,
        pinned_profile: &Path,
    ) -> Result<Option<Self>> {
        Self::prepare_idle_with_pin(
            root,
            model,
            kind,
            issue,
            owner,
            role,
            need,
            host_only,
            probe,
            Some(pinned_profile),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_idle_with_pin(
        root: &Path,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        role: &str,
        need: ForgeNeed,
        host_only: Option<&str>,
        probe: bool,
        pinned_profile: Option<&Path>,
    ) -> Result<Option<Self>> {
        let selection = Self::prepare_with(
            root,
            "codex",
            model,
            kind,
            issue,
            owner,
            SeatPolicy::Idle { role, host_only },
            need,
            probe,
            pinned_profile,
        )?;
        // A launch without a selection can draw again in worker_spawn. Only
        // leave that choice open when the inventory has no private seats.
        if let (None, Some(why)) = (&selection, host_only) {
            if uses_private(root)? {
                bail!("{why}");
            }
        }
        Ok(selection)
    }

    /// Prepare a selection for containment admission (#8787, #14578): the
    /// bounded walk tries each eligible seat at most once, and a candidate
    /// only wins when its OWN containment can be proven — so one busy seat
    /// never refuses a draw another idle seat could serve. Explicit profile
    /// pins keep binding: they never walk. The winning proof is carried on
    /// the returned selection (#14626): admission consumes it through
    /// [`Selection::proof_for_admission`] instead of re-proving the seat.
    ///
    /// `probe` is a read-only diagnostic reserving the seat to answer a
    /// question (`roles draw --explain`), never to begin a job: it takes no
    /// maintenance turn and spends none of its time on the lookup (#17486).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_contained(
        root: &Path,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        role: &str,
        need: ForgeNeed,
        probe: bool,
    ) -> Result<Option<Self>> {
        Self::prepare_contained_with_pin(root, model, kind, issue, owner, role, need, probe, None)
    }

    /// [`Self::prepare_contained`] with an optional recorded Codex profile.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_contained_with_pin(
        root: &Path,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        role: &str,
        need: ForgeNeed,
        probe: bool,
        pinned_profile: Option<&Path>,
    ) -> Result<Option<Self>> {
        Self::prepare_with(
            root,
            "codex",
            model,
            kind,
            issue,
            owner,
            SeatPolicy::Contained { role },
            need,
            probe,
            pinned_profile,
        )
    }

    /// Prepare only the account already resolved by transport (#14627).
    /// A busy named seat must retain its own refusal even when other seats
    /// are available.
    pub(super) fn prepare_named(
        root: &Path,
        config: &Config,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        need: ForgeNeed,
    ) -> Result<Option<Self>> {
        Self::prepare_with(
            root,
            "codex",
            None,
            kind,
            issue,
            owner,
            SeatPolicy::Named(config),
            need,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_with(
        root: &Path,
        runtime: &str,
        model: Option<&str>,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        policy: SeatPolicy<'_>,
        need: ForgeNeed,
        probe: bool,
        pinned_profile: Option<&Path>,
    ) -> Result<Option<Self>> {
        export::check_runtime(root, issue, runtime)?;
        if runtime == "codex" {
            adapter::check_environment()?;
        }
        let profile_name = std::env::var_os("LOOM_CODEX_PROFILE").filter(|v| !v.is_empty());
        let pinned = pinned_home(root, pinned_profile, profile_name.as_deref())?;
        if runtime == "codex"
            && ["LOOM_CODEX_NO_EXEC", "LOOM_SPAWN_NO_EXPORT"]
                .iter()
                .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
        {
            export::check_failover(root, issue, "skip-resolution")?;
            return Ok(None);
        }
        let host_only = match policy {
            SeatPolicy::Idle { host_only, .. } => host_only,
            _ => None,
        };
        if runtime == "codex" {
            if let Some(profile) = &pinned {
                let profile = profile.canonicalize()?;
                if host_only.is_none() && !state_dir(&profile)?.join("workspace.json").exists() {
                    export::check_failover(root, issue, "legacy-explicit-profile")?;
                    return Ok(None);
                }
            }
        }
        let contained = matches!(policy, SeatPolicy::Contained { .. });
        if runtime != "codex" || !uses_private(root)? {
            export::check_failover(root, issue, "unavailable")?;
            // A contained draw still diagnoses a pool made up entirely of hosts.
            if !contained {
                return Ok(None);
            }
        }
        use super::super::account_registry::{account_inventory, AccountBinding, AccountProvider};
        use crate::runtime_preference::codex_guard;

        let try_idle_seats = matches!(policy, SeatPolicy::Idle { .. });
        // #17486: one bounded maintenance window for the whole admission,
        // however many seats it tries, resolved before any lease is taken. A
        // probe reserves a seat to answer a question, never to begin a job:
        // it takes no turn, and spends none of its time on the lookup.
        let maintenance = if probe {
            super::seat_reclaim::Maintenance::OFF
        } else {
            super::seat_reclaim::Maintenance::resolve(root)
        };
        let turn_deadline = Cell::new(None);
        let champion = match policy {
            SeatPolicy::Existing { role } => role.map(str::to_owned),
            SeatPolicy::Idle { role, .. } | SeatPolicy::Contained { role } => Some(role.to_owned()),
            SeatPolicy::Named(_) => std::env::var("LOOM_ROLE").ok(),
        }
        .is_some_and(|role| crate::runtime_admission::canonical_role(&role) == Some("champion"));
        let prepare = |name, profile: PathBuf| -> Result<Self> {
            // Explicit pins may confirm a named launch. A conflicting pin
            // cannot substitute a different account before we take a lease.
            if let SeatPolicy::Named(config) = policy {
                if config.account != name || config.profile != profile.canonicalize()? {
                    bail!("{WRONG_ACCOUNT}");
                }
            }
            let mut selection = Self::prepare_profile(
                root,
                name,
                profile,
                kind,
                issue,
                owner,
                need,
                champion,
                host_only,
                &maintenance,
                &turn_deadline,
            )?;
            match policy {
                // A guarded read-only reservation must already prove
                // containment for its own seat (#14481).
                SeatPolicy::Idle { role, .. }
                    if codex_guard::guarded(role) && selection.lease().is_some() =>
                {
                    selection.contain(root)?;
                }
                // Containment admission: an account with no private clone,
                // and a clone whose boundary cannot be re-proven, cannot win.
                // The walk reports each refusal with its own reason and tries
                // the next eligible seat (#14578). The proof captured here is
                // carried on the selection so the admission that consumes it
                // need not take the same proof twice (#14626).
                SeatPolicy::Contained { .. } => {
                    if selection.lease().is_none() {
                        bail!("selected Codex account holds no private-clone workspace");
                    }
                    selection.prove(root)?;
                }
                _ => {}
            }
            Ok(selection)
        };
        if let Some(profile) = pinned {
            let profile = profile.canonicalize()?;
            let account = account_inventory(root, AccountProvider::Codex)?
                .into_iter()
                .find(|a| a.credential_reference.canonicalize().ok().as_ref() == Some(&profile))
                .context("explicit Codex profile is not an inventoried account")?;
            return prepare(account.id.name, profile).map(Some);
        }
        if let Some(name) = profile_name.as_deref().and_then(std::ffi::OsStr::to_str) {
            let account = account(root, name)?;
            return prepare(account.id.name, account.credential_reference).map(Some);
        }
        let manifest = [
            root.join(".loom/runtimes/codex.json"),
            root.join("defaults/runtimes/codex.json"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let provider = manifest
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| value["accountProvider"].as_str().map(str::to_owned));
        if provider.as_deref() != Some("codex") {
            export::check_failover(root, issue, "other-provider")?;
            return Ok(None);
        }
        // The caller resolved one account by name and must launch on it
        // (#14627): prepare that seat and nothing else, so its own refusal
        // (a busy session) reaches the caller instead of another seat.
        let role = match policy {
            SeatPolicy::Named(config) => {
                return prepare(config.account.clone(), config.profile.clone()).map(Some);
            }
            SeatPolicy::Existing { role } => role,
            SeatPolicy::Idle { role, .. } | SeatPolicy::Contained { role } => Some(role),
        };

        let logical = logical_repository(root);
        let mut tried = std::collections::BTreeSet::new();
        let mut passed_over: Vec<(String, SeatOutcome)> = Vec::new();
        let mut unreadable = 0;
        // #18060: seats that refused this repository as dirty, set aside
        // until no other seat is left.
        let mut set_aside = std::collections::BTreeSet::new();
        let mut retry_set_aside = false;
        // For the log only: the identity's URL never carries a credential.
        let repository = logical
            .as_deref()
            .and_then(|url| identify(url).ok())
            .map_or_else(|| "an unidentified repository".to_owned(), |id| id.url);
        // Seats set aside and never tried are the ones this walk skipped.
        let skipped = |set_aside: &std::collections::BTreeSet<String>,
                       tried: &std::collections::BTreeSet<String>,
                       winner: Option<&str>| {
            let seats: Vec<&str> = set_aside
                .iter()
                .filter(|seat| !tried.contains(*seat) && winner != Some(seat.as_str()))
                .map(String::as_str)
                .collect();
            super::dirty_seats::note_skips(&repository, &seats);
        };
        loop {
            // A previous preparation establishes a match even if that
            // account disappears from a later selection snapshot. Unknown
            // routes also prevent a definite routing-miss diagnosis.
            let routing_miss = Cell::new(logical.is_some() && tried.is_empty());
            let host_mode = Cell::new(0);
            let account = codex_guard::select(root, model, role, |account| {
                if tried.contains(&account.id.name)
                    || (!retry_set_aside && set_aside.contains(&account.id.name))
                {
                    return false;
                }
                let route = repository_route(&account.credential_reference, logical.as_deref());
                if matches!(route, RepositoryRoute::Host) {
                    host_mode.set(host_mode.get() + 1);
                }
                if host_only.is_some() && !matches!(route, RepositoryRoute::Host) {
                    return false;
                }
                let eligible = route.serves(contained);
                if eligible != Some(false) {
                    routing_miss.set(false);
                }
                eligible == Some(true)
            });
            let account = match account {
                // No other seat is left: the remembered ones are still tried,
                // so a stale memory never parks a repository (#18060).
                Err(error)
                    if error.is::<super::super::health::NoHealthyAccountError>()
                        && !retry_set_aside
                        && !set_aside.is_empty() =>
                {
                    retry_set_aside = true;
                    continue;
                }
                Err(error) if error.is::<super::super::health::NoHealthyAccountError>() => {
                    // A routing miss (no eligible seat serves this repository)
                    // is neither "busy" nor a failed proof, so it keeps its
                    // own diagnosis on every policy. It is judged from the
                    // selector's snapshot, before health/model filtering, and
                    // can only hold while nothing has been tried yet.
                    if let Some(why) = host_only {
                        if passed_over.is_empty() {
                            bail!("{why}");
                        }
                    }
                    if contained && tried.is_empty() && (logical.is_none() || routing_miss.get()) {
                        return Err(
                            error.context(contained_refusal(logical.as_deref(), host_mode.get()))
                        );
                    }
                    if routing_miss.get() {
                        return Err(error.context(NO_SEAT_SERVES_REPOSITORY));
                    }
                    if try_idle_seats {
                        // #15397: an idle walk that actually tried seats
                        // reports each refusal with its own reason instead of
                        // masking them behind NO_IDLE_SEAT. Only "nothing was
                        // offered" and "every offered seat was busy"
                        // self-heal as seats free; a seat that failed its own
                        // containment or trust check is a configuration fact
                        // the role draw must fall through on, so the step is
                        // neither cooled as contention nor retried into the
                        // same unusable seat.
                        if passed_over.is_empty() {
                            return Err(error.context(NO_IDLE_SEAT));
                        }
                        let exhausted = exhausted_error(&passed_over);
                        if exhausted.all_busy {
                            return Err(error.context(NO_IDLE_SEAT));
                        }
                        return Err(exhausted.into());
                    }
                    if passed_over.is_empty() {
                        // Nothing eligible was ever offered: keep the pool's
                        // own diagnosis (no healthy account, no model match).
                        return Err(error);
                    }
                    return Err(exhausted_error(&passed_over).into());
                }
                other => other?,
            };
            // Checked only once another eligible seat is in hand, so a walk that
            // ran out of seats still reports an exhausted pool.
            if unreadable >= REPOSITORY_READ_FAILURES_MAX {
                skipped(&set_aside, &tried, None);
                return Err(unreadable_error(unreadable, &passed_over).into());
            }
            let AccountBinding::CodexHome { directory } = account.binding;
            let name = account.id.name;
            if !retry_set_aside
                && logical.as_deref().is_some_and(|logical| {
                    state_dir(&directory)
                        .is_ok_and(|dir| super::dirty_seats::remembered(&dir, logical))
                })
            {
                set_aside.insert(name);
                continue;
            }
            let started = Instant::now();
            let prepared = prepare(name.clone(), directory);
            let took = started.elapsed();
            let outcome = match prepared {
                Ok(selection) => {
                    if let Some(line) = slow_preparation(&name, &repository, took) {
                        log::info!("{line}");
                    }
                    skipped(&set_aside, &tried, Some(&name));
                    return Ok(Some(selection));
                }
                Err(error) if error.is::<super::AccountBusy>() => {
                    log::debug!("Codex seat {name} could not be prepared: {error}");
                    SeatOutcome::Busy
                }
                Err(error) => {
                    log::info!(
                        "Codex seat {name}: preparing {repository} failed after {:.1}s: {}",
                        took.as_secs_f64(),
                        one_line(&format!("{error:#}"))
                    );
                    let reason = one_line(&error.to_string());
                    unreadable += usize::from(repository_read_failed(&reason));
                    SeatOutcome::Failed(reason)
                }
            };
            passed_over.push((name.clone(), outcome));
            tried.insert(name);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_profile(
        root: &Path,
        name: String,
        profile: PathBuf,
        kind: JobKind,
        issue: Option<u64>,
        owner: &str,
        need: ForgeNeed,
        champion: bool,
        host_only: Option<&str>,
        maintenance: &super::seat_reclaim::Maintenance,
        turn_deadline: &Cell<Option<std::time::Instant>>,
    ) -> Result<Self> {
        let mut selection = Self {
            name,
            profile,
            prepared: None,
            proven: None,
        };
        let dir = state_dir(&selection.profile)?;
        if !dir.join("workspace.json").exists() {
            export::check_failover(root, issue, &selection.name)?;
            return Ok(selection);
        }
        // Recheck at preparation, including for an explicit profile pin
        // that did not go through the inventory filter.
        if let Some(why) = host_only {
            bail!("{why}");
        }
        adapter::check(Some(&selection.profile))?;
        let (config, resolved_dir) = lifecycle::resolve(root, &selection.name)?;
        if resolved_dir != dir {
            bail!("private dispatch account profile changed during preparation");
        }
        export::check_failover(root, issue, &selection.name)?;
        let target = select_target(root, &config)?;
        // Refuse BEFORE the lease, the container exec and the claim when the
        // forge credential this job needs is not there (#14435, #14936):
        // a provably expired one, and — for a job that pushes — a missing
        // one too. Preparing would `git fetch` with a dead or absent token,
        // exit 128 and strand a step the seat was already handed; refusing
        // here lets the draw fall through to a runtime that can serve it.
        // The two refusals are worded apart, so the cause reaches the
        // operator before any seat is reserved.
        if let Some(refusal) = forge_auth::ExecAuth::resolve(root, &target.repository)
            .refusal(&target.repository, need)
        {
            bail!("{refusal}");
        }
        let lease = lease::Lease::acquire(&dir)?;
        let state = docker::inspect(&config.container)?
            .context("private account session is unavailable (container stopped or missing)")?;
        lifecycle::validate_for_work(root, &config, &state)?;
        lease.recover(&config, Some(&state))?;
        if state["State"]["Running"] != true {
            bail!("private account session is not running; workspace was not claimed");
        }
        if !docker::idle(Some(&state), &config.container)? {
            return Err(
                AccountBusy("private account session is busy; workspace was not claimed").into()
            );
        }
        // Before any work in the seat, so a walk passes over it cheaply.
        if champion
            && !docker::supports_dispatched_standing_auth(
                state["Id"].as_str().context("container ID missing")?,
            )
        {
            bail!("{STALE_STANDING_AUTH_IMAGE}");
        }
        // One bounded maintenance turn before the job begins (#17486): the
        // seat is leased and idle, so nothing in flight is preempted. It
        // returns the seat's fresh idle state for the job, or refuses.
        let state = super::seat_reclaim::admission_turn(
            root,
            maintenance,
            &config,
            &dir,
            &state,
            turn_deadline,
        )?
        .unwrap_or(state);
        let id = state["Id"].as_str().context("container ID missing")?;
        let mut job = lease::Job {
            owner: owner.into(),
            kind,
            issue,
            branch: issue.map(|n| format!("feature/issue-{n}")),
            container_id: id.into(),
            base_revision: String::new(),
            host_pid: std::process::id(),
            control: String::new(),
            repository: job_repository(&target),
        };
        lease.begin(&job)?;
        docker::reclaim_legacy_uv_venv(&state, id)?;
        // The issue helper owns creation of its worktree/branch in the clone.
        job.base_revision =
            docker::prepare_target(&config, root, &target, id, None).inspect_err(|error| {
                // #18060: written under the lease this walk still holds.
                if super::dirty_seats::is_dirty_refusal(error) {
                    super::dirty_seats::remember(&dir, &target.repository);
                }
            })?;
        super::dirty_seats::forget(&dir, &target.repository);
        docker::setup(&config)?;
        // Bind the verified control boundary to this account/container/lease
        // BEFORE any mutable work is admitted. Spawn rechecks the same identity.
        job.control = docker::control(&config, id)?;
        lease.begin(&job)?;
        let record = export::record_prepared(root, &config, &job)?;
        selection.prepared = Some(Prepared {
            lease,
            target,
            record: Some(record),
            handed_off: std::cell::Cell::new(false),
        });
        Ok(selection)
    }

    /// Capture this selection's containment proof during the admission walk
    /// (#14626). The proof still comes from this selection's own [`contain`]
    /// — nothing is remembered from another seat or an earlier dispatch — it
    /// is simply kept for the admission that asked the walk to prove this
    /// candidate, instead of being dropped on the floor.
    fn prove(&mut self, root: &Path) -> Result<()> {
        let proof = self.contain(root)?;
        self.proven = Some(proof);
        Ok(())
    }

    /// The containment proof to admit against (#14626): the one this
    /// selection's own walk captured, or a fresh [`contain`] when none was.
    /// Single-use by design — the captured proof is spent here, so a later
    /// admission re-proves rather than reusing spent evidence.
    ///
    /// # Errors
    /// A fixed, secret-free obligation string naming what could not be proven.
    pub(super) fn proof_for_admission(
        &mut self,
        root: &Path,
    ) -> Result<containment::ContainmentProof> {
        match self.proven.take() {
            Some(proof) => Ok(proof),
            None => self.contain(root),
        }
    }

    /// Pin a ready shared seat before the step's forge claim. The dispatch
    /// preflight has already handled any needed private reservation.
    pub(crate) fn guarded_shared_step(
        root: &Path,
        role: &str,
        model: Option<&str>,
    ) -> Result<Self> {
        let selected =
            crate::runtime_preference::codex_guard::select_shared(root, model, Some(role))?;
        let crate::tokens_pool::AccountBinding::CodexHome { directory } = selected.binding;
        Ok(Self {
            name: selected.id.name,
            profile: directory,
            prepared: None,
            proven: None,
        })
    }

    pub fn rebind(&self, _root: &Path, owner: &str) -> Result<()> {
        if let Some(prepared) = &self.prepared {
            let mut job =
                lease::read(&prepared.lease.dir)?.context("prepared lease disappeared")?;
            job.owner = owner.into();
            prepared.lease.begin(&job)?;
            if let Some(record) = &prepared.record {
                record.rebind(owner)?;
            }
        }
        Ok(())
    }
    /// Re-verify this prepared selection as containment evidence (#8787).
    ///
    /// Everything is re-measured, nothing is remembered: the owned lease's
    /// durable job, the bound container re-inspected **by immutable ID** (not
    /// by its mutable Docker name) with its settings, mounts and exclusive
    /// volume/profile ownership re-validated, and the in-container
    /// `loom-private-control-v1` boundary re-observed and matched against the
    /// identity bound at preparation. Any drift since preparation — a
    /// replaced, renamed, stopped or peer-attached container, a changed mount
    /// topology, an altered guard bundle, registration or profile control
    /// file — fails closed here, before admission.
    ///
    /// # Errors
    /// A fixed, secret-free obligation string naming what could not be proven.
    pub fn contain(&self, root: &Path) -> Result<containment::ContainmentProof> {
        let prepared = self.prepared.as_ref().context(containment::UNPREPARED)?;
        let job = lease::read(&prepared.lease.dir)?.context(containment::UNPREPARED)?;
        let (config, dir) = lifecycle::resolve(root, &self.name)?;
        if dir != prepared.lease.dir || job.base_revision.is_empty() {
            bail!("{}", containment::UNPREPARED);
        }
        let state = docker::inspect_id(&job.container_id)?.context(containment::DRIFTED)?;
        lifecycle::validate_for_work(root, &config, &state)?;
        if state["Id"] != job.container_id.as_str() || state["State"]["Running"] != true {
            bail!("{}", containment::DRIFTED);
        }
        let report = docker::recheck_control(&config, &job.container_id, &job.control)?;
        // #15397: the sealed-trust capability is asked of the RUNNING
        // container, addressed by the immutable ID this proof is bound to.
        // The closure runs lazily, inside `enforcing`, only after recorded
        // trust is ruled out — a healthy `recorded` seat spends zero extra
        // Docker execs on it.
        containment::host_proof(&config, &report, &job, &prepared.target, || {
            docker::supports_sealed_trust(&job.container_id)
        })
    }

    /// The clone this selection was prepared in, when it holds a lease.
    pub(super) fn target(&self) -> Option<&Target> {
        self.prepared.as_ref().map(|p| &p.target)
    }

    /// Persist the secret-free containment provenance beside the durable job,
    /// so `session status` and post-session recovery can both see exactly what
    /// this admission relied on.
    ///
    /// # Errors
    /// When the selection holds no prepared lease, or the record cannot be
    /// written durably.
    pub fn record_admission(
        &self,
        admitted: &crate::runtime_admission::ResolvedRuntime,
    ) -> Result<()> {
        let prepared = self.prepared.as_ref().context(containment::UNPREPARED)?;
        save(
            &prepared.lease.dir.join(lease::ADMISSION),
            &serde_json::json!({
                "role": admitted.role,
                "runtime": admitted.runtime,
                "source": admitted.source,
                "execution": admitted.execution,
            }),
        )
    }

    pub(super) fn matches_profile(&self, path: &Path) -> bool {
        path.canonicalize()
            .is_ok_and(|profile| profile == self.profile)
    }

    pub(super) fn lease(&self) -> Option<&lease::Lease> {
        self.prepared.as_ref().map(|p| &p.lease)
    }
    pub fn spawned(&self) {
        if let Some(p) = &self.prepared {
            p.handed_off.set(true);
        }
    }

    pub fn apply(&self, command: &mut Command) {
        command
            .env("LOOM_CODEX_HOME", &self.profile)
            .env("LOOM_ACCOUNT_NAME", &self.name)
            .env("LOOM_ACCOUNT_PROVIDER", "codex");
        if let Some(prepared) = &self.prepared {
            let fd = prepared.lease.fd();
            command.env("LOOM_PRIVATE_LEASE_FD", LEASE_FD.to_string());
            // Runs after fork, before exec, on this Command only. The daemon's
            // descriptor remains CLOEXEC; unrelated launches cannot inherit it.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(fd, LEASE_FD) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(LEASE_FD, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
}

pub(super) fn inherited_lease(dir: &Path) -> Result<Option<lease::Lease>> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    let Some(value) = std::env::var_os("LOOM_PRIVATE_LEASE_FD") else {
        return Ok(None);
    };
    if value != LEASE_FD.to_string().as_str() {
        bail!("invalid private lease descriptor");
    }
    if unsafe { libc::fcntl(LEASE_FD, libc::F_GETFD) } < 0 {
        bail!("private lease descriptor is closed");
    }
    let file = unsafe { std::fs::File::from_raw_fd(LEASE_FD) };
    let expected = std::fs::symlink_metadata(dir.join("account.lock"))?;
    let actual = file.metadata()?;
    if !expected.is_file() || expected.dev() != actual.dev() || expected.ino() != actual.ino() {
        bail!("private lease descriptor does not own the selected account");
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("private lease descriptor is not exclusively owned");
    }
    // Only the supervisor keeps the descriptor; Docker clients cannot hold it.
    unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok(Some(lease::Lease::from_file(file, dir.to_owned())))
}

/// The workspace's logical repository: its `origin` URL, with an SSH
/// `git@host:path` remote written as `https://host/path` and any `.git`
/// suffix dropped. `None` when it cannot be read.
pub(super) fn logical_repository(root: &Path) -> Option<String> {
    // Bounded (#9715): a hung `git` must not stall the launch.
    let remote = crate::forge_cmd::get_remote_url(root)?;
    let remote = remote.as_str();
    let normalized = if let Some(ssh) = remote.strip_prefix("git@") {
        let (host, path) = ssh.split_once(':')?;
        format!("https://{host}/{path}")
    } else {
        remote.to_owned()
    };
    Some(normalized.trim_end_matches(".git").to_owned())
}

/// Distinguish a shared host profile from a registered private clone before
/// drawing the account. An unreadable private registration remains unknown.
enum RepositoryRoute {
    Host,
    Private(Option<bool>),
    UnresolvedProfile,
}

impl RepositoryRoute {
    fn serves(&self, contained: bool) -> Option<bool> {
        match self {
            Self::Host => Some(!contained),
            Self::Private(registered) => *registered,
            // Existing host-admitted launches accept a profile without resolved
            // state. Containment requires positive evidence of a registration.
            Self::UnresolvedProfile => (!contained).then_some(true),
        }
    }
}

fn repository_route(profile: &Path, logical: Option<&str>) -> RepositoryRoute {
    let Ok(dir) = state_dir(profile) else {
        return RepositoryRoute::UnresolvedProfile;
    };
    if !dir.join("workspace.json").exists() {
        return RepositoryRoute::Host;
    }
    let registered = logical.and_then(|repo| load(&dir).ok().map(|c| c.target(Some(repo)).is_ok()));
    RepositoryRoute::Private(registered)
}

/// Report the hosts from the same inventory snapshot as the failed draw.
fn contained_refusal(logical: Option<&str>, host_mode: usize) -> String {
    let host_note = if host_mode > 0 {
        format!("; {host_mode} host-mode account(s) cannot provide containment")
    } else {
        String::new()
    };
    match logical {
        Some(repository) => format!("no private-clone account registers {repository}{host_note}"),
        None => format!(
            "the workspace repository cannot be resolved, so no private-clone account is known to register it{host_note}"
        ),
    }
}

/// What a durable job records for `target`: the canonical repository of an
/// additional clone, empty for the legacy primary (the `run_job` convention).
pub(super) fn job_repository(target: &Target) -> String {
    if target.slug.is_some() {
        target.repository.clone()
    } else {
        String::new()
    }
}

/// The clone of the logical host repository this account holds: its primary or
/// a registered additional one. An account that holds neither is refused, never
/// registered implicitly, and a firewalled repository is refused before any
/// clone is touched.
fn select_target(root: &Path, config: &Config) -> Result<Target> {
    let target = logical_repository(root)
        .and_then(|logical| config.target(Some(&logical)).ok())
        .context("private workspace repository differs from the logical host repository")?;
    if target.slug.is_some() {
        lifecycle::check_firewall(root, &identify(&target.repository)?)?;
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_git_helpers::run as git;

    /// A workspace whose `origin` is `remote`.
    fn workspace_with_origin(remote: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["remote", "add", "origin", remote]);
        dir
    }

    /// Make `<root>/<name>` a private-clone account profile whose clone is of
    /// `repository` (the state `lifecycle::start` writes).
    fn private_profile(root: &Path, name: &str, repository: &str) -> PathBuf {
        let profile = root.join(name);
        std::fs::create_dir_all(&profile).unwrap();
        let dir = state_dir(&profile).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            schema_version: 1,
            account: name.into(),
            container: format!("loom-codex-session-{name}"),
            engine: "engine".into(),
            docker_desktop: false,
            repository: repository.into(),
            base: "main".into(),
            repositories: vec![],
            volume: workspace_volume_name(name),
            profile: profile.canonicalize().unwrap(),
            gh_config: None,
            gh_gateway: None,
            seat_secret: None,
            session_image: None,
            extra_mounts: Vec::new(),
            mirror_binds: Vec::new(),
            image_choice: None,
        };
        save(&dir.join("workspace.json"), &config).unwrap();
        profile
    }

    #[test]
    fn only_a_slow_successful_preparation_is_logged() {
        let line = |took| slow_preparation("agent-4", "https://forge.example/a/b", took);
        assert_eq!(line(Duration::from_millis(9_900)), None);
        assert_eq!(
            line(Duration::from_millis(12_340)).as_deref(),
            Some("Codex seat agent-4: preparing https://forge.example/a/b took 12.3s")
        );
    }

    #[test]
    fn logical_repository_normalizes_ssh_https_and_dot_git() {
        let _fork = super::super::tests::fork_guard();
        for remote in [
            "git@github.com:2AMLogic/gf180-parasynth.git",
            "https://github.com/2AMLogic/gf180-parasynth.git",
            "https://github.com/2AMLogic/gf180-parasynth",
        ] {
            let ws = workspace_with_origin(remote);
            assert_eq!(
                logical_repository(ws.path()).as_deref(),
                Some("https://github.com/2AMLogic/gf180-parasynth"),
                "{remote}"
            );
        }
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(logical_repository(bare.path()), None);
    }

    #[test]
    fn only_shared_accounts_and_private_clones_of_this_repository_serve_it() {
        let _fork = super::super::tests::fork_guard();
        let root = tempfile::tempdir().unwrap();
        let here = "https://github.com/2AMLogic/gf180-parasynth";
        let shared = root.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        let same = private_profile(root.path(), "same", &format!("{here}.git"));
        let other = private_profile(root.path(), "other", "https://github.com/2AMLogic/vibesql");
        assert_eq!(repository_route(&shared, Some(here)).serves(false), Some(true));
        assert_eq!(
            repository_route(&same, Some(here)).serves(false),
            Some(true),
            ".git suffix is not identity"
        );
        assert_eq!(repository_route(&other, Some(here)).serves(false), Some(false));
        // An unresolvable workspace repository matches no private clone, but
        // shared accounts still serve it.
        assert_eq!(repository_route(&shared, None).serves(false), Some(true));
        assert_eq!(repository_route(&same, None).serves(false), None);
        // Unreadable private state is left out, never guessed.
        let corrupt = private_profile(root.path(), "corrupt", here);
        std::fs::write(state_dir(&corrupt).unwrap().join("workspace.json"), "{not json").unwrap();
        assert_eq!(repository_route(&corrupt, Some(here)).serves(false), None);
    }

    /// A seat holding several private clones serves each of its repositories
    /// (#10796), and the target selected for a workspace is that repository's
    /// own clone, not the account's primary. An unregistered one is refused.
    #[test]
    fn a_multi_repository_seat_serves_and_selects_each_registered_clone() {
        let _fork = super::super::tests::fork_guard();
        let root = tempfile::tempdir().unwrap();
        let primary = "https://github.com/2AMLogic/gf180-parasynth";
        let second = "https://github.com/2AMLogic/vibesql";
        let profile = private_profile(root.path(), "seat", primary);
        let dir = state_dir(&profile).unwrap();
        let mut config = load(&dir).unwrap();
        let id = identify(second).unwrap();
        config.repositories.push(Registered {
            repository: id.url.clone(),
            base: "main".into(),
            slug: id.slug.clone(),
        });
        save(&dir.join("workspace.json"), &config).unwrap();

        assert_eq!(repository_route(&profile, Some(primary)).serves(false), Some(true));
        assert_eq!(
            repository_route(&profile, Some(&format!("{second}.git"))).serves(false),
            Some(true)
        );
        assert_eq!(
            repository_route(&profile, Some("https://github.com/2AMLogic/other")).serves(false),
            Some(false)
        );

        let ws = workspace_with_origin(&format!("{second}.git"));
        let target = select_target(ws.path(), &config).unwrap();
        assert_eq!(target.path, format!("{WORK_ROOT}/{}", id.slug));
        assert_eq!(job_repository(&target), id.url);
        let ws = workspace_with_origin(primary);
        let target = select_target(ws.path(), &config).unwrap();
        assert_eq!(target.path, REPO);
        assert_eq!(
            job_repository(&target),
            "",
            "the primary stays the legacy empty job repository"
        );
        let ws = workspace_with_origin("https://github.com/2AMLogic/other");
        assert!(select_target(ws.path(), &config).is_err());
    }

    /// The robb-studio failure (2026-10-02): with one account moved to a
    /// private clone of another repository, pool selection for this workspace
    /// drew it at random and the launch died on `verify_repository`. Selection
    /// now never offers it, and a pool with nothing that serves this
    /// repository fails as an empty pool rather than widening.
    #[test]
    #[serial_test::serial]
    fn pool_selection_never_draws_a_private_clone_of_another_repository() {
        use super::super::super::account_registry::select_codex_account_where;
        use super::super::super::paths::SHARED_ACCOUNTS_ROOT_ENV;
        let _fork = super::super::tests::fork_guard();
        let here = "https://github.com/2AMLogic/gf180-parasynth";
        let ws = workspace_with_origin(&format!("{here}.git"));
        let shared_root = tempfile::tempdir().unwrap();
        let profiles = tempfile::tempdir().unwrap();
        for name in ["agent-3", "agent-4"] {
            std::fs::create_dir_all(profiles.path().join(name)).unwrap();
        }
        private_profile(profiles.path(), "agent-1", "https://github.com/2AMLogic/vibesql");
        private_profile(profiles.path(), "agent-2", "https://github.com/2AMLogic/vibesql");
        let accounts = ["agent-1", "agent-2", "agent-3", "agent-4"]
            .iter()
            .map(|name| {
                format!(
                    r#"{{"provider":"codex","name":"{name}","credential_kind":"codex_home","credential_reference":"{name}","enabled":true}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        std::fs::create_dir_all(ws.path().join(".loom")).unwrap();
        std::fs::write(
            ws.path().join(".loom/accounts.json"),
            format!(r#"{{"version":1,"accounts":[{accounts}]}}"#),
        )
        .unwrap();
        std::env::set_var(SHARED_ACCOUNTS_ROOT_ENV, shared_root.path());
        let _profile_root =
            crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
        let logical = logical_repository(ws.path());
        let mut drawn = std::collections::BTreeSet::new();
        for _ in 0..40 {
            let account = select_codex_account_where(ws.path(), None, |account| {
                repository_route(&account.credential_reference, logical.as_deref()).serves(false)
                    == Some(true)
            })
            .unwrap();
            drawn.insert(account.id.name);
        }
        // Nothing but the private clones of another repository: empty pool.
        let none = select_codex_account_where(ws.path(), None, |account| {
            repository_route(&account.credential_reference, logical.as_deref()).serves(false)
                == Some(true)
                && account.id.name.starts_with("agent-1")
        });
        std::env::remove_var(SHARED_ACCOUNTS_ROOT_ENV);
        assert!(
            drawn
                .iter()
                .all(|name| name == "agent-3" || name == "agent-4"),
            "{drawn:?}"
        );
        assert!(none.is_err());
    }
    /// #14585: among equally healthy seats that serve this repository, the one
    /// with the most weekly headroom is drawn first and exclusions reveal the
    /// next-best seat. An account bound to another repository stays excluded.
    #[test]
    #[serial_test::serial]
    fn pool_selection_orders_weekly_headroom_within_repository() {
        use super::super::super::account_registry::select_codex_account_where;
        use super::super::super::paths::SHARED_ACCOUNTS_ROOT_ENV;
        let _fork = super::super::tests::fork_guard();
        let ws = workspace_with_origin("https://github.com/2AMLogic/gf180-parasynth.git");
        let shared_root = tempfile::tempdir().unwrap();
        let profiles = tempfile::tempdir().unwrap();
        let usage = [("agent-3", 10.0), ("agent-4", 30.0), ("agent-5", 49.0)];
        for (name, weekly) in usage {
            let sessions = profiles.path().join(name).join("sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            let line = serde_json::json!({"rate_limits": {"secondary": {
                "used_percent": weekly, "window_minutes": 10_080, "resets_in_seconds": 400_000,
            }}});
            std::fs::write(sessions.join("rollout-fixture.jsonl"), format!("{line}\n")).unwrap();
        }
        // The emptiest seat of all, but a private clone of another repository.
        private_profile(profiles.path(), "agent-1", "https://github.com/2AMLogic/vibesql");
        let sessions = profiles.path().join("agent-1").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-fixture.jsonl"),
            r#"{"rate_limits":{"secondary":{"used_percent":0,"window_minutes":10080,"resets_in_seconds":400000}}}
"#,
        )
        .unwrap();
        let accounts = ["agent-1", "agent-3", "agent-4", "agent-5"]
            .iter()
            .map(|name| {
                format!(
                    r#"{{"provider":"codex","name":"{name}","credential_kind":"codex_home","credential_reference":"{name}","enabled":true}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        std::fs::create_dir_all(ws.path().join(".loom")).unwrap();
        std::fs::write(
            ws.path().join(".loom/accounts.json"),
            format!(r#"{{"version":1,"accounts":[{accounts}]}}"#),
        )
        .unwrap();
        std::env::set_var(SHARED_ACCOUNTS_ROOT_ENV, shared_root.path());
        let _profile_root =
            crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
        let logical = logical_repository(ws.path());
        let mut tried = std::collections::BTreeSet::new();
        let mut order = Vec::new();
        while let Ok(account) = select_codex_account_where(ws.path(), None, |account| {
            !tried.contains(&account.id.name)
                && repository_route(&account.credential_reference, logical.as_deref()).serves(false)
                    == Some(true)
        }) {
            tried.insert(account.id.name.clone());
            order.push(account.id.name);
        }
        std::env::remove_var(SHARED_ACCOUNTS_ROOT_ENV);
        assert_eq!(order, ["agent-3", "agent-4", "agent-5"]);
    }
    /// The private-clone-only arm (#14110): a host-mode seat never registers
    /// a repository, a private seat of this repository does (a `.git` suffix
    /// is not identity), a seat bound elsewhere does not, a multi-repository
    /// seat registers through its additional registrations too, and
    /// unreadable private state is refused rather than guessed.
    #[test]
    fn only_private_clone_accounts_register_a_repository() {
        let _fork = super::super::tests::fork_guard();
        let root = tempfile::tempdir().unwrap();
        let here = "https://github.com/2AMLogic/gf180-parasynth";
        let registers_repository = |profile: &Path, logical: Option<&str>| {
            repository_route(profile, logical).serves(true) == Some(true)
        };
        let host = root.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        let same = private_profile(root.path(), "same", &format!("{here}.git"));
        let other = private_profile(root.path(), "other", "https://github.com/2AMLogic/vibesql");
        assert!(!registers_repository(&host, Some(here)));
        assert!(registers_repository(&same, Some(here)), ".git suffix is not identity");
        assert!(!registers_repository(&same, None));
        assert!(!registers_repository(&other, Some(here)));
        // Unreadable private state is left out, never guessed.
        let corrupt = private_profile(root.path(), "corrupt", here);
        std::fs::write(state_dir(&corrupt).unwrap().join("workspace.json"), "{not json").unwrap();
        assert!(!registers_repository(&corrupt, Some(here)));
        // A multi-repository seat registers each of its clones (#10796).
        let seat = private_profile(root.path(), "seat", here);
        let dir = state_dir(&seat).unwrap();
        let mut seat_config = load(&dir).unwrap();
        let id = identify("https://github.com/2AMLogic/vibesql").unwrap();
        seat_config.repositories.push(Registered {
            repository: id.url.clone(),
            base: "main".into(),
            slug: id.slug.clone(),
        });
        save(&dir.join("workspace.json"), &seat_config).unwrap();
        assert!(registers_repository(&seat, Some(here)));
        assert!(registers_repository(&seat, Some("https://github.com/2AMLogic/vibesql.git")));
        assert!(!registers_repository(&seat, Some("https://github.com/2AMLogic/other")));
    }

    /// The contained-launch refusal (#14110): one line, naming the
    /// repository and — when any exist — the host-mode seats that cannot
    /// provide containment.
    #[test]
    fn contained_refusal_names_the_repository_and_host_mode_seats() {
        let here = "https://github.com/2AMLogic/gf180-parasynth";
        let refusal = contained_refusal(Some(here), 1);
        assert_eq!(
            refusal,
            format!(
                "no private-clone account registers {here}; \
                 1 host-mode account(s) cannot provide containment"
            )
        );
        // Host-mode seats absent: the refusal names only the missing registration.
        let refusal = contained_refusal(Some(here), 0);
        assert_eq!(refusal, format!("no private-clone account registers {here}"));
        // An unresolvable workspace repository still refuses in one line.
        let refusal = contained_refusal(None, 1);
        assert!(!refusal.contains('\n'), "{refusal}");
        assert!(refusal.contains("cannot be resolved"), "{refusal}");
    }

    /// The contained draw (#14110): in a mixed inventory of host-mode seats
    /// and private clones, a contained launch only ever draws the private
    /// clone of this repository — never a host-mode seat and never a private
    /// clone of another repository. (The unchanged non-contained filter is
    /// covered by
    /// [`pool_selection_never_draws_a_private_clone_of_another_repository`].)
    #[test]
    #[serial_test::serial]
    fn a_contained_draw_never_picks_a_host_mode_account() {
        use super::super::super::account_registry::select_codex_account_where;
        use super::super::super::paths::SHARED_ACCOUNTS_ROOT_ENV;
        let _fork = super::super::tests::fork_guard();
        let here = "https://github.com/2AMLogic/gf180-parasynth";
        let ws = workspace_with_origin(&format!("{here}.git"));
        let shared_root = tempfile::tempdir().unwrap();
        let profiles = tempfile::tempdir().unwrap();
        for name in ["host-a", "host-b"] {
            std::fs::create_dir_all(profiles.path().join(name)).unwrap();
        }
        private_profile(profiles.path(), "clone-here", &format!("{here}.git"));
        private_profile(profiles.path(), "clone-other", "https://github.com/2AMLogic/vibesql");
        let names = ["clone-here", "clone-other", "host-a", "host-b"];
        let accounts = names
            .iter()
            .map(|name| {
                format!(
                    r#"{{"provider":"codex","name":"{name}","credential_kind":"codex_home","credential_reference":"{name}","enabled":true}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        std::fs::create_dir_all(ws.path().join(".loom")).unwrap();
        std::fs::write(
            ws.path().join(".loom/accounts.json"),
            format!(r#"{{"version":1,"accounts":[{accounts}]}}"#),
        )
        .unwrap();
        let _shared =
            crate::env_test_support::EnvGuard::set(SHARED_ACCOUNTS_ROOT_ENV, shared_root.path());
        let _pins = crate::env_test_support::EnvGuard::clear(&[
            "CODEX_HOME",
            "LOOM_CODEX_HOME",
            "LOOM_CODEX_PROFILE",
            "LOOM_CODEX_NO_EXEC",
            "LOOM_PRIVATE_LEASE_FD",
            "LOOM_SPAWN_NO_EXPORT",
        ]);
        let _profile_root =
            crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
        let logical = logical_repository(ws.path());
        let mut drawn = std::collections::BTreeSet::new();
        for _ in 0..40 {
            let account = select_codex_account_where(ws.path(), None, |account| {
                repository_route(&account.credential_reference, logical.as_deref()).serves(true)
                    == Some(true)
            })
            .unwrap();
            drawn.insert(account.id.name);
        }
        assert!(drawn.iter().all(|name| name == "clone-here"), "{drawn:?}");

        // Drive the production walk with no matching registration, then with
        // only host accounts. Both refusals count the hosts in the draw.
        let missing = "https://github.com/2AMLogic/missing";
        git(ws.path(), &["remote", "set-url", "origin", missing]);
        let manifests = ws.path().join(".loom/runtimes");
        std::fs::create_dir_all(&manifests).unwrap();
        std::fs::write(manifests.join("codex.json"), r#"{"accountProvider":"codex"}"#).unwrap();
        let refusal = || {
            Selection::prepare_contained(
                ws.path(),
                None,
                JobKind::Role,
                None,
                "fixture",
                "builder",
                ForgeNeed::of_role("builder"),
                false,
            )
            .err()
            .expect("containment requires a matching private clone")
            .to_string()
        };
        assert_eq!(refusal(), contained_refusal(Some(missing), 2));
        for name in ["clone-here", "clone-other"] {
            let dir = state_dir(&profiles.path().join(name)).unwrap();
            std::fs::remove_file(dir.join("workspace.json")).unwrap();
        }
        assert_eq!(refusal(), contained_refusal(Some(missing), 4));
    }

    /// The Docker fixture's bare-host shape (#15356): the registry names
    /// accounts, but none is provisioned under the acting profile root, so the
    /// inventory is empty. A `LOOM_CODEX_PROFILE` pin keeps binding and never
    /// walks, so it is refused for the pin itself; only an unpinned draw
    /// reaches the walk that names the pool's missing registration.
    #[test]
    #[serial_test::serial]
    fn a_contained_draw_on_an_unprovisioned_root_refuses_for_the_pin_or_the_pool() {
        use super::super::super::paths::SHARED_ACCOUNTS_ROOT_ENV;
        let _fork = super::super::tests::fork_guard();
        let here = "https://github.com/2AMLogic/gf180-parasynth";
        let ws = workspace_with_origin(&format!("{here}.git"));
        let shared_root = tempfile::tempdir().unwrap();
        let accounts = ["unprovisioned-a", "unprovisioned-b"]
            .iter()
            .map(|name| {
                format!(
                    r#"{{"provider":"codex","name":"{name}","credential_kind":"codex_home","credential_reference":"{name}","enabled":true}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        std::fs::create_dir_all(ws.path().join(".loom")).unwrap();
        std::fs::write(
            ws.path().join(".loom/accounts.json"),
            format!(r#"{{"version":1,"accounts":[{accounts}]}}"#),
        )
        .unwrap();
        let manifests = ws.path().join(".loom/runtimes");
        std::fs::create_dir_all(&manifests).unwrap();
        std::fs::write(manifests.join("codex.json"), r#"{"accountProvider":"codex"}"#).unwrap();
        let _shared =
            crate::env_test_support::EnvGuard::set(SHARED_ACCOUNTS_ROOT_ENV, shared_root.path());
        let _pins = crate::env_test_support::EnvGuard::clear(&[
            "CODEX_HOME",
            "LOOM_CODEX_HOME",
            "LOOM_CODEX_PROFILE",
            "LOOM_CODEX_NO_EXEC",
            "LOOM_PRIVATE_LEASE_FD",
            "LOOM_SPAWN_NO_EXPORT",
        ]);
        let empty = tempfile::tempdir().unwrap();
        let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(empty.path());
        let refusal = || {
            Selection::prepare_contained(
                ws.path(),
                None,
                JobKind::Role,
                None,
                "fixture",
                "builder",
                ForgeNeed::of_role("builder"),
                false,
            )
            .err()
            .expect("containment requires a provisioned private clone")
            .to_string()
        };
        // The pinned account is not provisioned under this root: the pin is
        // refused for itself, exactly as on a pool that does own clones.
        let _pin = crate::env_test_support::EnvGuard::set("LOOM_CODEX_PROFILE", "unprovisioned-a");
        assert_eq!(refusal(), "Codex account not found");
        drop(_pin);
        // Unpinned: the walk diagnoses the pool. Nothing registers the
        // repository, and no host-mode seat was offered to count either.
        assert_eq!(refusal(), contained_refusal(logical_repository(ws.path()).as_deref(), 0));
    }
    fn fixture_config() -> Config {
        Config {
            schema_version: 1,
            account: "fixture".into(),
            container: "c".into(),
            engine: "e".into(),
            docker_desktop: false,
            repository: "https://example.invalid/owner/repo".into(),
            base: "main".into(),
            repositories: vec![],
            volume: "v".into(),
            profile: PathBuf::from("/nonexistent"),
            gh_config: None,
            gh_gateway: None,
            seat_secret: None,
            session_image: None,
            extra_mounts: Vec::new(),
            mirror_binds: Vec::new(),
            image_choice: None,
        }
    }
    fn reservation(dir: &Path) -> Selection {
        let lease = lease::Lease::acquire(dir).unwrap();
        lease
            .begin(&lease::Job {
                owner: "test".into(),
                kind: JobKind::Sweep,
                issue: Some(7),
                branch: None,
                container_id: "a".repeat(64),
                base_revision: String::new(),
                host_pid: std::process::id(),
                control: "c".repeat(64),
                repository: String::new(),
            })
            .unwrap();
        Selection {
            name: "fixture".into(),
            profile: dir.join("profile"),
            prepared: Some(Prepared {
                lease,
                target: Config::primary(&fixture_config()),
                record: None,
                handed_off: std::cell::Cell::new(false),
            }),
            proven: None,
        }
    }
    #[test]
    #[serial_test::serial(private_workspace_fork)]
    fn failed_spawn_releases_prepared_reservation_without_a_child() {
        let _fork = super::super::tests::fork_guard();
        let dir = tempfile::tempdir().unwrap();
        let selection = reservation(dir.path());
        let mut command = Command::new("/nonexistent/loom-private-test");
        selection.apply(&mut command);
        assert!(command.spawn().is_err());
        drop(selection);
        // #10955: the child that failed to exec held fd 198 without
        // close-on-exec. On macOS such a child's `flock` can outlive its reap
        // by up to ~1 s under load (measured; a failed exec holding only
        // close-on-exec descriptors never does), and any other test's child
        // forked while the lease was held keeps a copy until it execs (#9409),
        // so the release is waited for, within a bound, rather than read once.
        drop(super::super::tests::reacquire(dir.path()));
        assert!(!dir.path().join("job.json").exists());
    }
    #[test]
    #[serial_test::serial(private_workspace_fork)]
    fn child_inherits_same_account_lock_after_dispatcher_drops_its_copy() {
        let _fork = super::super::tests::fork_guard();
        let dir = tempfile::tempdir().unwrap();
        let selection = reservation(dir.path());
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 2"]);
        selection.apply(&mut command);
        let mut child = command.spawn().unwrap();
        selection.spawned();
        drop(selection);
        assert!(lease::Lease::acquire(dir.path()).is_err());
        assert!(dir.path().join("job.json").exists());
        assert!(child.wait().unwrap().success());
        // Free once the child exits — modulo another test's fork still holding
        // a copy (#9409), which `reacquire` waits out within a bound.
        drop(super::super::tests::reacquire(dir.path()));
        // Process exit releases the flock, not the durable uncertainty fence.
        assert!(dir.path().join("job.json").exists());
    }
}
