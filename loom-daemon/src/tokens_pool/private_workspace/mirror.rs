//! The host-owned per-repository object mirror (#14680, operator ruling
//! 2026-11-19, option b).
//!
//! One mirror per registered forge repository lives on the host and is
//! populated and refreshed SOLELY from that repository's canonical origin
//! through a proved read authority (#14716): the fetch runs against the
//! exact verified route with the exact verified credential
//! ([`forge_auth::ProvedReader`]), in a child environment stripped of every
//! ambient source — an inherited `GIT_CONFIG_PARAMETERS` included — and
//! against a mirror config verified to carry only the keys this module
//! itself wrote. Seat clones, seat refs and unpublished seat objects are
//! never inputs to the store.
//!
//! Retention is the contract, not an accident: the fetch never prunes, the
//! mirror disables automatic maintenance at the config level, and a failed
//! fetch leaves the previous object set — and every borrower record —
//! exactly as it was, so an object whose upstream ref moved or vanished
//! stays readable for every seat that may still reference it.
//!
//! Publication is a separate fail-closed decision from admission
//! ([`read_authority::publish`] / [`read_authority::admit_borrower`]): a
//! store pins the FIRST proved grant it was created under, a later
//! credential under the same authority rotates through freely, and a
//! different authority never inherits the store. A proof with no durable
//! expiry (Gitea) is in-flight only by construction here: the store never
//! persists a credential or a proof, so every publication starts from a
//! fresh verification against the forge.
//!
//! Seat-side borrowing — the read-only objects bind, the single verified
//! alternate in seat clones, and idle in-place migration — landed with
//! #14680's seat-side slice: [`MirrorStore::attach`] records the
//! borrowing seat, [`MirrorStore::objects_dir`] names the bind source,
//! and [`MirrorStore::detach`] retires a borrower record (still unwired;
//! see #15168). A clone with no alternate — the shape every seat had
//! before #14680 — stays supported and admitted.
use super::forge_auth::ProvedReader;
use super::read_authority::{
    self, Admission, BorrowerAuthority, Credential, LiveProviderHttp, Provider, Publication,
    ReadGrant, ReadProof, ScopedMinter, ScriptScopedMinter, Verification, VerificationRequest,
};
use super::*;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// The on-disk identity of one mirror directory.
pub(super) const PROTOCOL: &str = "loom-mirror-v1";
/// Env override for the host-wide mirror root. Production resolves
/// `~/.loom/mirrors` when unset; tests always pass roots explicitly.
pub(super) const MIRROR_ROOT_ENV: &str = "LOOM_MIRROR_ROOT";
/// Bound for one mirror fetch. Generous on purpose: the FIRST fetch of a
/// large repository is a full clone-equivalent, and a bound that is too
/// tight would make every first mirror useless while the store stays empty.
const FETCH_TIMEOUT: Duration = Duration::from_secs(1800);
/// Bound for store-local git plumbing (`init`, `config`): no network.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a refresh waits for another seat's concurrent refresh of the
/// SAME repository: two seats starting at once converge on one usable store
/// (the lock serializes them), and a refresh that cannot converge in time
/// is skipped — never fatal to the session.
const LOCK_WAIT: Duration = Duration::from_secs(300);
/// Bound for one authenticated provider probe of a verification.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

const GIT_DIR: &str = "objects.git";
const MARKER: &str = "mirror.json";
const GRANT: &str = "grant.json";
const BORROWERS: &str = "borrowers";
const LOCK: &str = "lock";

/// What one refresh did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refreshed {
    /// The store was created under this proof's grant and fetched.
    Created,
    /// An existing store was refreshed (or an interrupted creation was
    /// completed — the same completion path, under the store's lock).
    Fetched,
}

/// One host-owned mirror store: a bare mirror repository, the pinned read
/// grant it was proved under, and the borrower records the next publication
/// decision checks. All secrets stay in flight: only [`ReadGrant`]s —
/// secret-free by construction — are ever written.
pub(super) struct MirrorStore {
    dir: PathBuf,
    id: RepoId,
}

#[derive(Serialize, Deserialize)]
struct Marker {
    protocol: String,
    key: String,
}

#[derive(Serialize, Deserialize)]
struct PinnedGrant {
    grant: ReadGrant,
}

impl MirrorStore {
    /// The store for `id` under `root`. Validates any existing directory's
    /// marker before anything is written; creates nothing.
    ///
    /// # Errors
    /// When the directory exists but is not this repository's mirror (a
    /// foreign or unrecognizable store is retained for recovery, never
    /// adopted or reset). A directory holding nothing but the lock file is
    /// an interrupted first refresh, not a foreign store.
    pub(super) fn open(root: &Path, id: &RepoId) -> Result<Self> {
        let dir = root.join(&id.slug);
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                bail!(
                    "mirror directory {} is not a real directory; retain it for recovery",
                    dir.display()
                );
            }
            match read_json::<Marker>(&dir.join(MARKER)) {
                Ok(Some(marker)) => {
                    if marker.protocol != PROTOCOL || marker.key != id.key {
                        bail!(
                            "mirror directory does not belong to repository {}; retain it for \
                             recovery",
                            id.key
                        );
                    }
                }
                Ok(None) => {
                    // No marker: fresh only when nothing but the lock file is
                    // there (the interrupted first refresh). Anything else is
                    // not ours to adopt.
                    let foreign = std::fs::read_dir(&dir)?
                        .filter_map(std::result::Result::ok)
                        .any(|entry| entry.file_name() != LOCK);
                    if foreign {
                        bail!(
                            "mirror directory holds no recognizable marker; retain it for \
                             recovery"
                        );
                    }
                }
                Err(error) => {
                    bail!("mirror marker is unreadable ({error}); retain it for recovery")
                }
            }
        }
        Ok(Self {
            dir,
            id: id.clone(),
        })
    }

    #[cfg(test)]
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Test support (#17218): write what a proof once established for this
    /// repository — the marker and the pinned grant — with no live proof,
    /// for a test that scripts the prove leg and needs the store a later
    /// failing refresh leaves behind.
    #[cfg(test)]
    pub(super) fn seed_proved(&self, grant: &ReadGrant) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        save(
            &self.dir.join(MARKER),
            &Marker {
                protocol: PROTOCOL.to_owned(),
                key: self.id.key.clone(),
            },
        )?;
        save(
            &self.dir.join(GRANT),
            &PinnedGrant {
                grant: grant.clone(),
            },
        )
    }

    pub(super) fn git_dir(&self) -> PathBuf {
        self.dir.join(GIT_DIR)
    }

    /// The objects directory a seat-side read-only bind mounts. Nothing
    /// in this module ever exposes it writable.
    pub(super) fn objects_dir(&self) -> PathBuf {
        self.git_dir().join("objects")
    }

    /// The pinned read grant, or `None` for a store that was never proved.
    pub(super) fn pinned_grant(&self) -> Result<Option<ReadGrant>> {
        Ok(read_json::<PinnedGrant>(&self.dir.join(GRANT))?.map(|pinned| pinned.grant))
    }

    /// Refresh the store from origin under `proof`: create it when absent
    /// (pinning the proof's grant), then fetch through the proved reader —
    /// but only when the publication decision allows it.
    ///
    /// # Errors
    /// Fail-closed on every refusal and every fetch failure. The previous
    /// object set and borrower records survive all of them: a mirror fetch
    /// is additive (nothing is pruned or repacked away).
    pub(super) fn refresh(&self, proof: &ReadProof, now: SystemTime) -> Result<Refreshed> {
        self.refresh_with(proof, now, &GitFetch)
    }

    /// [`MirrorStore::refresh`] with the fetch leg injected (tests).
    pub(super) fn refresh_with(
        &self,
        proof: &ReadProof,
        now: SystemTime,
        fetch: &dyn MirrorFetch,
    ) -> Result<Refreshed> {
        let _lock = StoreLock::acquire(&self.dir)?;
        let created = self.ensure(proof)?;
        let pinned = self
            .pinned_grant()?
            .context("mirror store pins no grant after creation; retain it for recovery")?;
        let borrowers = self.borrower_authorities()?;
        match read_authority::publish(Some(proof), &pinned, &borrowers, now) {
            Publication::Publish { .. } => {}
            Publication::Withheld { reason } => {
                bail!(
                    "mirror publication withheld ({reason:?}); the retained store and its \
                     borrowers are unchanged"
                );
            }
        }
        let reader = ProvedReader::new(proof, &self.id.url).context(
            "the proved route does not name this mirror's canonical origin; refusing to fetch",
        )?;
        fetch.fetch(&self.git_dir(), &reader)?;
        Ok(if created {
            Refreshed::Created
        } else {
            Refreshed::Fetched
        })
    }

    /// Make the store exist under `proof`'s grant: write the marker, create
    /// the bare mirror with retention-first config, pin the FIRST proved
    /// grant. Idempotent and self-healing — every step is ordered so an
    /// interrupted creation is completed (never half-kept) by a repeat under
    /// the store lock. An existing store is never re-pinned: a later
    /// authority does not inherit it; the publication decision refuses
    /// instead. `true` when this call created the store.
    fn ensure(&self, proof: &ReadProof) -> Result<bool> {
        let created = !self.dir.join(MARKER).exists();
        if created {
            std::fs::create_dir_all(&self.dir)?;
            if std::fs::symlink_metadata(&self.dir)?
                .file_type()
                .is_symlink()
            {
                bail!("mirror directory must not be a symlink");
            }
            save(
                &self.dir.join(MARKER),
                &Marker {
                    protocol: PROTOCOL.to_owned(),
                    key: self.id.key.clone(),
                },
            )?;
        }
        let git_dir = self.git_dir();
        // Git can leave a bare config before our retention writes finish.
        // Complete both steps before pinning the first grant.
        if !git_dir.join("config").exists() {
            store_git(&["init", "--bare", "--quiet", &git_dir.to_string_lossy()], LOCAL_TIMEOUT)?;
        }
        ensure_mirror_retention(&git_dir)?;
        if self.pinned_grant()?.is_none() {
            // A store that pins no grant has never been borrowed from; this
            // proof's grant is the first authority, or the completion of an
            // interrupted first refresh.
            save(
                &self.dir.join(GRANT),
                &PinnedGrant {
                    grant: proof.grant().clone(),
                },
            )?;
        }
        Ok(created)
    }

    /// Admit one seat as a borrower of this store under `proof`
    /// (`plan_one` calls this at bind time). A refused
    /// admission writes nothing and the seat stays on its private clone.
    ///
    /// # Errors
    /// [`read_authority::admit_borrower`]'s refusal, or a write failure.
    pub(super) fn attach(
        &self,
        account: &str,
        proof: &ReadProof,
        now: SystemTime,
    ) -> Result<ReadGrant> {
        let _lock = StoreLock::acquire(&self.dir)?;
        let pinned = self.pinned_grant()?;
        match read_authority::admit_borrower(Some(proof), pinned.as_ref(), now) {
            Admission::Admitted { grant } => {
                let dir = self.dir.join(BORROWERS);
                std::fs::create_dir_all(&dir)?;
                save(
                    &dir.join(format!("{}.json", borrower_name(account))),
                    &PinnedGrant {
                        grant: grant.clone(),
                    },
                )?;
                Ok(grant)
            }
            Admission::Refused { reason } => {
                bail!("mirror admission refused ({reason:?}); the seat stays on its private clone");
            }
        }
    }

    /// Retire one borrower's record (a seat that stopped borrowing). Absent
    /// is success: there is nothing to retire.
    #[allow(dead_code)] // no non-test caller yet; seat-side lifecycle follow-up #15168
    pub(super) fn detach(&self, account: &str) -> Result<()> {
        let path = self
            .dir
            .join(BORROWERS)
            .join(format!("{}.json", borrower_name(account)));
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Every attached borrower's pinned authority, as a publication decision
    /// needs it. A record that cannot be read counts as
    /// [`BorrowerAuthority::Unknown`] — never as fine.
    fn borrower_authorities(&self) -> Result<Vec<BorrowerAuthority>> {
        let dir = self.dir.join(BORROWERS);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                continue;
            }
            match read_json::<PinnedGrant>(&entry.path()) {
                Ok(Some(pinned)) => out.push(BorrowerAuthority::Pinned(pinned.grant)),
                Ok(None) | Err(_) => out.push(BorrowerAuthority::Unknown),
            }
        }
        Ok(out)
    }

    /// Bytes used by the mirror's object store — the number the one-host
    /// before/after comparison (#14680) and the recurring size metric
    /// (#14678) report, counted once per host per repository.
    #[allow(dead_code)] // consumed by #14680's measurement / #14678 telemetry
    pub(super) fn objects_bytes(&self) -> Result<u64> {
        dir_size(&self.objects_dir())
    }
}

/// The fetch leg of a refresh, as a seam: production shells `git`; tests
/// script it so every publication decision is hermetic.
pub(super) trait MirrorFetch {
    fn fetch(&self, git_dir: &Path, reader: &ProvedReader) -> Result<()>;
}

/// The production fetch: `git fetch` inside the bare mirror, with the proved
/// route on the command line and the proved credential in the child's
/// ENVIRONMENT (never argv), against a config verified to be exactly what
/// this module wrote. The child's environment is cleared wholesale, so an
/// inherited `GIT_CONFIG_PARAMETERS` cannot inject `url.*.insteadOf`
/// rewriting (#14726 release review, item 1), and `GIT_ALLOW_PROTOCOL`
/// narrows the transport to HTTPS.
struct GitFetch;

impl MirrorFetch for GitFetch {
    fn fetch(&self, git_dir: &Path, reader: &ProvedReader) -> Result<()> {
        fetch_origin(git_dir, reader.url(), &reader.fetch_env(), Some("https"))
    }
}

/// A [`ScopedMinter`] for routes that never mint (a Gitea verification
/// never reaches it); answering `NotConfigured` keeps `verify` total.
struct NoMinter;

impl ScopedMinter for NoMinter {
    fn mint_scoped(&self, _owner_repo: &str) -> read_authority::ScopedOutcome {
        read_authority::ScopedOutcome::NotConfigured
    }
}

// ---------------------------------------------------------------------------
// Store plumbing.
// ---------------------------------------------------------------------------

/// The per-store exclusive lock: serializes creation and refresh across
/// every seat and account of one repository, so two seats starting
/// concurrently converge on one usable store. Bounded waiting — a refresh
/// that cannot converge in time is skipped by the caller, never fatal.
struct StoreLock {
    _file: std::fs::File,
}

impl StoreLock {
    fn acquire(dir: &Path) -> Result<Self> {
        std::fs::DirBuilder::new().recursive(true).create(dir)?;
        // Never unlink or replace the lock inode: two callers must lock the
        // same one. O_NOFOLLOW keeps the lock a real file of this directory.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(LOCK))?;
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { _file: file });
            }
            if std::time::Instant::now() >= deadline {
                bail!("another refresh holds this repository's mirror; skipping this one");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The filename of one borrower's record. An account name that is not a
/// single safe path segment is hashed, never used verbatim.
fn borrower_name(account: &str) -> String {
    if safe_segment(account) && !account.contains("..") {
        return account.to_owned();
    }
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(account.as_bytes()))[..16].to_owned()
}

/// Recursive size of a directory tree, following no symlinks.
fn dir_size(path: &Path) -> Result<u64> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        total += dir_size(&entry?.path())?;
    }
    Ok(total)
}

// ---------------------------------------------------------------------------
// The mirror's own git plumbing.
// ---------------------------------------------------------------------------

/// One store-local git invocation, bounded, with the daemon's ambient git
/// configuration masked (system and global config unread) so nothing outside
/// this module shapes the mirror.
fn store_git(args: &[&str], timeout: Duration) -> Result<()> {
    let mut command = Command::new("git");
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::null());
    let completion = crate::proc_exec::run_bounded(command, timeout)
        .map_err(|e| anyhow::anyhow!("mirror store git could not run: {e}"))?;
    if !completion.succeeded() {
        // Git's own stderr is never surfaced: it may echo the URL or a
        // credential a helper printed (#14433's rule, kept here).
        bail!("mirror store git {} failed", args.first().unwrap_or(&"operation"));
    }
    Ok(())
}

/// Disable automatic gc and fetch pruning, even for a hand-run fetch inside
/// the mirror (operator ruling 2026-11-19, condition 3).
const RETENTION: [(&str, &str, &str); 3] = [
    ("gc", "auto", "0"),
    ("fetch", "prune", "false"),
    ("fetch", "prunetags", "false"),
];

/// Called under the store lock. An ordinary or partially written bare config
/// can be completed, but an unfamiliar or conflicting config is left alone.
fn ensure_mirror_retention(git_dir: &Path) -> Result<()> {
    let present = inspect_mirror_config(git_dir)?;
    if present.iter().all(|&key| key) {
        return Ok(());
    }
    let config = git_dir.join("config");
    for ((section, key, value), present) in RETENTION.into_iter().zip(present) {
        if !present {
            let name = format!("{section}.{key}");
            store_git(
                &[
                    "config",
                    "--file",
                    &config.to_string_lossy(),
                    "--no-includes",
                    &name,
                    value,
                ],
                LOCAL_TIMEOUT,
            )?;
        }
    }
    verify_mirror_config(git_dir)
}

/// The only configuration keys a mirror may carry: what `git init --bare`
/// writes plus the retention keys this module sets. Anything else — an
/// `url.*.insteadOf` rewrite, an `http.*` proxy or credential route, an
/// unknown `remote.*` — refuses the fetch: repo-local config is a separate
/// injection channel the proved environment does not mask (#14726 release
/// review, item 2). A retention setting counts only in the plain section,
/// with the exact module-written value, and without a duplicate. Key values
/// are never surfaced.
fn inspect_mirror_config(git_dir: &Path) -> Result<[bool; RETENTION.len()]> {
    let config = git_dir.join("config");
    if !std::fs::symlink_metadata(&config)
        .with_context(|| format!("mirror config unreadable at {}", git_dir.display()))?
        .is_file()
    {
        bail!("mirror config must be a regular file");
    }
    let bytes = std::fs::read(config)
        .with_context(|| format!("mirror config unreadable at {}", git_dir.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut section = String::new();
    let mut plain_section = false;
    let mut present = [false; RETENTION.len()];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.ends_with('\\') {
            bail!("mirror config has a continued setting, which this module never wrote");
        }
        if let Some(header) = line.strip_prefix('[') {
            let closed = header.strip_suffix(']');
            let header = closed.unwrap_or(header);
            let (base, _) = header.split_once(" \"").unwrap_or((header, ""));
            section = base.to_ascii_lowercase();
            plain_section = closed.is_some() && base == header;
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let key = key.trim().to_ascii_lowercase();
        if let Some(index) = RETENTION
            .iter()
            .position(|&(s, k, _)| s == section && k == key)
        {
            if !plain_section || present[index] || value.trim() != RETENTION[index].2 {
                bail!("mirror retention setting {section}.{key} is invalid");
            }
            present[index] = true;
        } else if !allowed_core_config_key(&section, &key) {
            bail!(
                "mirror config carries {section}.{key}, which this module never wrote; refusing \
                 to fetch through it"
            );
        }
    }
    Ok(present)
}

fn verify_mirror_config(git_dir: &Path) -> Result<()> {
    let present = inspect_mirror_config(git_dir)?;
    for ((section, key, _), present) in RETENTION.into_iter().zip(present) {
        if !present {
            bail!("mirror config is missing retention setting {section}.{key}");
        }
    }
    Ok(())
}

fn allowed_core_config_key(section: &str, key: &str) -> bool {
    matches!(
        (section, key),
        ("core", "repositoryformatversion")
            | ("core", "filemode")
            | ("core", "bare")
            | ("core", "logallrefupdates")
    )
}

/// Run one origin fetch into the bare mirror, after verifying the mirror's
/// config carries only what this module wrote (the gate lives here so no
/// caller can bypass it). `env` — together with `PATH` — REPLACES the
/// child's entire environment (so no inherited `GIT_CONFIG_PARAMETERS`
/// survives); `allow_protocol` narrows the transport. A failing fetch leaves
/// the store additive-intact: nothing here prunes, repacks or deletes.
pub(super) fn fetch_origin(
    git_dir: &Path,
    url: &str,
    env: &[(String, String)],
    allow_protocol: Option<&str>,
) -> Result<()> {
    verify_mirror_config(git_dir)?;
    let mut env = env.to_vec();
    if let Some(only) = allow_protocol {
        env.push(("GIT_ALLOW_PROTOCOL".to_owned(), only.to_owned()));
    }
    let mut command = Command::new("git");
    command
        .arg("--git-dir")
        .arg(git_dir)
        .args([
            "fetch",
            "--no-prune",
            "--no-tags",
            "--",
            url,
            "+refs/*:refs/*",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null());
    let completion = crate::proc_exec::run_bounded(command, FETCH_TIMEOUT)
        .map_err(|e| anyhow::anyhow!("mirror fetch could not run: {e}"))?;
    if !completion.succeeded() {
        // Git's stderr stays unread: it may carry the URL or credential
        // material. The store keeps its previous object set either way.
        bail!("mirror fetch from the proved origin failed; the retained object set is unchanged");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Production verification and session wiring.
// ---------------------------------------------------------------------------

/// The host-wide mirror root: one store per repository per host (operator
/// ruling 2026-11-19, condition 1), machine-level beside the shared profile
/// root. `LOOM_MIRROR_ROOT` overrides it; under test the override is the
/// only source, so a test can never touch an operator's real mirrors.
pub(super) fn mirror_root() -> Result<PathBuf> {
    if let Ok(value) = std::env::var(MIRROR_ROOT_ENV) {
        if !value.trim().is_empty() {
            return Ok(PathBuf::from(value.trim()));
        }
    }
    #[cfg(test)]
    {
        bail!("no {MIRROR_ROOT_ENV} in a test; mirror tests pass roots explicitly")
    }
    #[cfg(not(test))]
    {
        let home = dirs::home_dir()
            .context("no home directory available for the repository mirror root")?;
        Ok(home.join(".loom").join("mirrors"))
    }
}

/// The GitHub host a mirror proof may be proved against: the configured
/// `GH_HOST` when it is the default public host (or unset) — never a GitHub
/// Enterprise host. The narrow mint script talks to `api.github.com` while
/// an Enterprise probe reads `<host>/api/v3`, and #14726's release review
/// requires refusing that split end to end rather than proving half a route.
/// `None` skips mirror verification entirely.
fn github_host_for_mirror() -> Option<String> {
    match std::env::var("GH_HOST") {
        Ok(host) if host.trim().eq_ignore_ascii_case("github.com") => Some(host.trim().to_owned()),
        Ok(_) => {
            log::debug!(
                "private workspace mirror: GH_HOST names a GitHub Enterprise host; mirror \
                 verification stays unsupported until the scoped mint serves it (#14726 review)"
            );
            None
        }
        Err(_) => Some("github.com".to_owned()),
    }
}

/// The exact credential selected for a Gitea route, BY NAME, from the daemon
/// process environment — never an ambient fallback: no selected credential
/// and no issuer is `NoCredential`, and the mirror is skipped (#14716).
fn selected_gitea_credential() -> Option<Credential> {
    ["GITEA_TOKEN", "FORGE_TOKEN"].into_iter().find_map(|name| {
        std::env::var(name).ok().and_then(|value| {
            (!value.is_empty() && !value.chars().any(char::is_control))
                .then(|| Credential::new(value))
        })
    })
}

/// Verify the read authority of one registered origin for a mirror refresh
/// (#14716 → #14680). GitHub needs the authorized App issuer's narrow mint
/// plus the live provider transport; Gitea needs a selected credential.
/// `None` means unproved: the caller skips the mirror and stays on the
/// legacy private-clone path.
pub(super) fn prove_for_mirror(workspace: &Path, id: &RepoId) -> Option<ReadProof> {
    let github_host = github_host_for_mirror()?;
    let base = read_authority::ForgeBase::of_repository_url(&id.url)?;
    let request = VerificationRequest {
        url: id.url.clone(),
        github_host: Some(github_host.clone()),
        gitea_credential: selected_gitea_credential(),
    };
    let minter: Box<dyn ScopedMinter> = match Provider::of_base(&base, &github_host) {
        Provider::GitHub => {
            let script = crate::credential_preflight::resolve_github_app_script(workspace)?;
            Box::new(ScriptScopedMinter {
                script_path: script,
                cwd: workspace.to_owned(),
                timeout: crate::credential_preflight::resolve_github_app_mint_timeout(workspace),
            })
        }
        Provider::Gitea => Box::new(NoMinter),
    };
    let http = LiveProviderHttp {
        timeout: PROBE_TIMEOUT,
    };
    match read_authority::verify(&request, &http, minter.as_ref(), SystemTime::now()) {
        Verification::Proved(proof) => Some(proof),
        Verification::Unproved(reason) => {
            log::debug!(
                "private workspace mirror {}: read authority unproved ({reason:?}); staying on \
                 the legacy path",
                id.key
            );
            None
        }
    }
}

/// Host mirrors already refreshed in one reconcile pass, keyed by
/// `(workspace root, repository key)`. A later seat of the same pass skips a
/// repository whose shared host store a sibling seat just refreshed (#16550).
pub(crate) type RefreshedMirrors = std::collections::HashSet<(PathBuf, String)>;

/// What one [`refresh_targets`] call did, for the registration cost log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct RefreshCounts {
    /// Host stores refreshed from origin by this call.
    pub(super) refreshed: usize,
    /// Targets skipped because this pass already refreshed their store.
    pub(super) deduplicated: usize,
}

/// Refresh every registered repository's mirror for one account's session
/// (#14680). Runs on the host under the caller's account lease. A mirror
/// that cannot be proved, converged or fetched is skipped with a log line:
/// the session and its private clones are never refused for a mirror's sake.
pub(super) fn refresh_session_mirrors(workspace: &Path, config: &Config) -> RefreshCounts {
    let mut targets = vec![config.primary()];
    for registered in &config.repositories {
        if let Ok(target) = config.target(Some(&registered.repository)) {
            targets.push(target);
        }
    }
    refresh_targets(workspace, &config.account, &targets, None)
}

/// [`refresh_session_mirrors`] over an explicit target list (#16550): an
/// unattended registration refreshes only the repositories it just added, so
/// the sweep over every previously registered repository is not repeated per
/// registration. `refreshed_in_pass` dedups a repository across the seats of
/// one reconcile pass; only a refresh that succeeded is recorded.
pub(super) fn refresh_targets(
    workspace: &Path,
    account: &str,
    targets: &[Target],
    mut refreshed_in_pass: Option<&mut RefreshedMirrors>,
) -> RefreshCounts {
    let mut counts = RefreshCounts::default();
    let root = match mirror_root() {
        Ok(root) => root,
        Err(error) => {
            log::debug!(
                "private session {account}: no mirror root configured; mirrors not refreshed \
                 ({error})"
            );
            return counts;
        }
    };
    for target in targets {
        let id = match identify(&target.repository) {
            Ok(id) => id,
            Err(error) => {
                log::warn!(
                    "private session {account}: mirror skipped for an unidentifiable repository \
                     ({error})"
                );
                continue;
            }
        };
        if let Err(error) = super::lifecycle::check_firewall(workspace, &id) {
            log::debug!("private session {account}: mirror skipped for {} ({error})", id.key);
            continue;
        }
        let pass_key = (workspace.to_path_buf(), id.key.clone());
        if refreshed_in_pass
            .as_deref()
            .is_some_and(|done| done.contains(&pass_key))
        {
            counts.deduplicated += 1;
            continue;
        }
        // A fake installed on this thread (`fake`, tests only) stands in for
        // the whole prove+refresh leg, so call counts are hermetic.
        #[cfg(test)]
        if let Some(scripted) = fake::dispatch(&id) {
            match scripted {
                Ok(()) => {
                    counts.refreshed += 1;
                    if let Some(done) = refreshed_in_pass.as_deref_mut() {
                        done.insert(pass_key);
                    }
                }
                Err(error) => {
                    log::warn!(
                        "private session {account}: mirror refresh for {} failed: {error}",
                        id.key
                    );
                }
            }
            continue;
        }
        let store = match MirrorStore::open(&root, &id) {
            Ok(store) => store,
            Err(error) => {
                log::warn!(
                    "private session {account}: mirror for {} is unusable ({error})",
                    id.key
                );
                continue;
            }
        };
        let Some(proof) = prove_for_mirror(workspace, &id) else {
            continue;
        };
        match store.refresh(&proof, SystemTime::now()) {
            Ok(outcome) => {
                log::debug!("private session {account}: mirror {} ({outcome:?})", id.key);
                counts.refreshed += 1;
                if let Some(done) = refreshed_in_pass.as_deref_mut() {
                    done.insert(pass_key);
                }
            }
            Err(error) => log::warn!(
                "private session {account}: mirror refresh for {} failed: {error}",
                id.key
            ),
        }
    }
    counts
}

// ---------------------------------------------------------------------------
// Seat-side borrowing (#14680): the binds a container is created with.
// ---------------------------------------------------------------------------

/// The host objects directory one bind exposes: `<root>/<slug>/objects.git/objects`,
/// the same layout [`MirrorStore`] owns.
pub(super) fn objects_dir(root: &Path, slug: &str) -> PathBuf {
    root.join(slug).join(GIT_DIR).join("objects")
}

/// The in-container destination of that bind: `MIRRORS/<slug>/objects`,
/// which is also the only alternate a clone of that repository may name.
pub(super) fn in_container_objects(slug: &str) -> String {
    format!("{MIRRORS}/{slug}/objects")
}

/// Prove, refresh and attach one repository's mirror store: everything a
/// container creation needs before Docker can expose `objects_dir()`. The
/// store lock serializes concurrent seats; the FIRST proved grant is pinned
/// by the store, and this seat is recorded as a borrower while its container
/// can read the bind (#14680).
fn plan_one(workspace: &Path, root: &Path, id: &RepoId, account: &str) -> Result<()> {
    // A fake installed on this thread (`fake`, tests only) stands in for the
    // whole prove+refresh+attach leg.
    #[cfg(test)]
    if let Some(scripted) = fake::dispatch(id) {
        return scripted;
    }
    let store = MirrorStore::open(root, id)?;
    let proof = prove_for_mirror(workspace, id).context("read authority could not be proved")?;
    store.refresh(&proof, SystemTime::now())?;
    store.attach(account, &proof, SystemTime::now())?;
    Ok(())
}

/// Whether `objects` can be bound to a seat as it stands: a real directory —
/// never a link, which `docker::create`'s `is_dir()` follows — that borrows
/// from nothing itself. These are the refusals `repository::borrow_published`
/// makes of the bind from inside the seat; a store failing them here is not
/// bound, so that refusal never strands a clone.
fn bindable_objects_dir(objects: &Path) -> bool {
    std::fs::symlink_metadata(objects).is_ok_and(|meta| meta.is_dir())
        && !objects.join("info/alternates").exists()
}

/// The objects directory a repository whose prove, refresh or attach just
/// failed can still be bound to (#17218): that of a store this repository
/// was PROVED for once — it pins a grant, so only its own origin ever
/// populated it — which still holds a bindable objects directory. Objects
/// are immutable and a refresh is additive, so the retained set serves every
/// object a clone already shed into it; only newer objects are missing until
/// a refresh succeeds. A store never proved, unreadable, or without a usable
/// objects directory answers `None`, and that repository is not bound.
fn retained_objects(root: &Path, id: &RepoId) -> Option<PathBuf> {
    let store = MirrorStore::open(root, id).ok()?;
    store.pinned_grant().ok()??;
    let objects = store.objects_dir();
    bindable_objects_dir(&objects).then_some(objects)
}

/// The mirror binds a NEW container of this account is created with (#14680):
/// the slugs of every registered repository whose store could be proved,
/// refreshed and attached — plus, when that failed, every repository whose
/// proved store the host still holds (#17218): its clone may already borrow
/// through it, and a recreation without the bind would refuse to prepare.
/// Any other failure skips that repository — its clone stays fully private
/// — and none is ever fatal to the session. The returned [`RefreshCounts`]
/// is what this planning pass really fetched, so a new seat's registration
/// cost log reports it instead of zero (#16550).
pub(super) fn plan_binds(
    workspace: &Path,
    config: &Config,
    mut refreshed_in_pass: Option<&mut RefreshedMirrors>,
) -> (Vec<String>, RefreshCounts) {
    let mut counts = RefreshCounts::default();
    let root = match mirror_root() {
        Ok(root) => root,
        Err(error) => {
            log::debug!(
                "private session {}: no mirror root configured; every clone stays private \
                 ({error})",
                config.account
            );
            return (Vec::new(), counts);
        }
    };
    let mut targets = vec![config.primary()];
    for registered in &config.repositories {
        if let Ok(target) = config.target(Some(&registered.repository)) {
            targets.push(target);
        }
    }
    let mut binds = Vec::new();
    for target in targets {
        let Ok(id) = identify(&target.repository) else {
            continue;
        };
        if binds.iter().any(|slug| slug == &id.slug) {
            continue;
        }
        if let Err(error) = super::lifecycle::check_firewall(workspace, &id) {
            log::debug!(
                "private session {}: mirror bind for {} skipped ({error})",
                config.account,
                id.key
            );
            continue;
        }
        match plan_one(workspace, &root, &id, &config.account) {
            Ok(()) => {
                // plan_one refreshed this store: a later seat of the pass
                // need not fetch it again (it still proves and attaches).
                counts.refreshed += 1;
                if let Some(done) = refreshed_in_pass.as_deref_mut() {
                    done.insert((workspace.to_path_buf(), id.key.clone()));
                }
                binds.push(id.slug.clone());
            }
            // The prove, refresh or attach failed, but a store this
            // repository was proved for once still holds every object a
            // clone shed into it (#17218): bound read-only, a seat that
            // already borrows keeps preparing instead of being refused over
            // a stale mirror. The seat is not recorded as a borrower — that
            // admission needs the proof which just failed; the next
            // successful plan records it.
            Err(error) => match retained_objects(&root, &id) {
                Some(objects) => {
                    log::warn!(
                        "private session {}: mirror bind for {} kept on the retained store {}; \
                         re-establishing it failed ({error}), so the store serves the objects it \
                         already holds and stays stale until a refresh succeeds",
                        config.account,
                        id.key,
                        objects.display()
                    );
                    binds.push(id.slug.clone());
                }
                None => log::warn!(
                    "private session {}: mirror bind for {} not established and no proved store \
                     is retained; that clone stays fully private unless it already borrows, in \
                     which case preparation makes it self-owned from origin (#17459) or, when \
                     origin no longer serves every object it references, refuses with the \
                     remedy ({error})",
                    config.account,
                    id.key
                ),
            },
        }
    }
    (binds, counts)
}

/// The in-container objects path preparation of `target` borrows through:
/// the mirror path of exactly that repository, and only when the container
/// was created with that bind recorded (#14680). A repository registered
/// after creation — or an unidentifiable one — prepares fully private.
pub(super) fn bound_objects(config: &Config, target: &Target) -> Option<String> {
    let alternate = mirror_alternate(&target.repository)?;
    let slug = alternate
        .strip_prefix(MIRRORS)?
        .strip_prefix('/')?
        .strip_suffix("/objects")?;
    config
        .mirror_binds
        .iter()
        .any(|bound| bound == slug)
        .then_some(alternate)
}

/// Every recorded bind's store must be usable before a container is
/// recreated with that bind (#14680): a clone that shed published objects
/// into its mirror dangles without them, so a missing store is re-fetched
/// from origin here and a store that cannot be re-established refuses the
/// recreation — the volume and its work are preserved untouched.
///
/// # Errors
/// A recorded slug belongs to no repository of this account, or its store
/// is absent and cannot be re-created and fetched from origin.
pub(super) fn ensure_bound(workspace: &Path, config: &Config) -> Result<()> {
    if config.mirror_binds.is_empty() {
        return Ok(());
    }
    let root = mirror_root().context(
        "no mirror root configured for a session whose clones borrow mirrors; refusing to \
         recreate it without them",
    )?;
    let mut targets = vec![config.primary()];
    for registered in &config.repositories {
        if let Ok(target) = config.target(Some(&registered.repository)) {
            targets.push(target);
        }
    }
    for slug in &config.mirror_binds {
        let target = targets
            .iter()
            .find(|target| identify(&target.repository).is_ok_and(|id| &id.slug == slug))
            .with_context(|| {
                format!("origin object mirror bind {slug} is not a repository of this account")
            })?;
        let id = identify(&target.repository).expect("identify checked while resolving the target");
        if objects_dir(&root, slug).is_dir() {
            continue;
        }
        plan_one(workspace, &root, &id, &config.account).with_context(|| {
            format!(
                "origin object mirror {slug} is not usable; refusing to recreate the session \
                 without the objects its clones borrow — restore {MIRROR_ROOT_ENV} or the \
                 origin, or clear the bind record"
            )
        })?;
    }
    Ok(())
}

/// The plan-one-bind seam: production verifies against the live forge,
/// lifecycle tests script it so a planned bind never touches a network or a
/// credential in a test. Mirrors [`super::docker::fake`].
#[cfg(test)]
pub(super) mod fake {
    use super::super::RepoId;
    use anyhow::Result;
    use std::cell::RefCell;

    pub(in super::super) type Handler = Box<dyn Fn(&RepoId) -> Result<()>>;

    thread_local! {
        static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
    }

    /// Route this thread's bind planning to `handler` until the guard drops.
    pub(in super::super) fn install(handler: Handler) -> Guard {
        HANDLER.with(|h| *h.borrow_mut() = Some(handler));
        Guard
    }

    pub(in super::super) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            HANDLER.with(|h| *h.borrow_mut() = None);
        }
    }

    pub(super) fn dispatch(id: &RepoId) -> Option<Result<()>> {
        HANDLER.with(|h| h.borrow_mut().as_mut().map(|handler| handler(id)))
    }
}
