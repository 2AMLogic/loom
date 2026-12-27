//! Renewing a seat job's GitHub token while the job runs (#17933).
//!
//! A job is launched with an installation token in `GH_TOKEN`, which lasts
//! about an hour. Nothing outside a process can change its environment, so a
//! renewed token travels through one file:
//!
//! - **Host** ([`supervise`]): while the job's exec runs, the process that
//!   holds the seat's lease watches the token the daemon's refresh ticks
//!   publish. When the job's own has under [`RENEW_BELOW`] left it hands the
//!   newer one to the container with a short `docker exec`, by the same bare
//!   `--env NAME` route the first token took.
//! - **Seat** ([`JobDir`], [`store`]): the job's supervisor creates one
//!   directory for this job on the container's `/tmp` tmpfs (`0700`) and
//!   removes it when the job's processes are gone. The token file is `0600`.
//!   [`store`] never creates the directory, so a late renewal has nowhere to
//!   land, and creating one removes whatever a killed supervisor left.
//! - **Use** ([`adopt`]): every `loom-daemon` process, which includes the
//!   `gh` front and git's credential helper, starts by replacing an outdated
//!   job token in its own environment with the file's. It replaces only the
//!   token this job was given ([`DIGEST_ENV`]), never one a caller chose.
//!
//! Only a token bound by its sidecar to the owner and App the job was admitted
//! with is delivered, so the writer login proved at launch (#17921) stays true.
//! The file is readable by the job's own user, as the job's environment
//! already is.
use super::*;
use crate::session_exec::HostArgs;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// Names this job's token directory inside the container.
pub(crate) const DIR_ENV: &str = "LOOM_JOB_TOKEN_DIR";
/// SHA-256 of the job token that `GH_TOKEN` holds.
const DIGEST_ENV: &str = "LOOM_JOB_TOKEN_SHA256";
/// Carries a renewed token into the `renew-token` exec, by bare name.
const VALUE_ENV: &str = "LOOM_RENEWED_GH_TOKEN";
/// The container's tmpfs, present in every seat already created.
pub(crate) const BASE: &str = "/tmp";
const PREFIX: &str = "loom-job-token-";
const FILE: &str = "token";

/// Renew once the job's token has less than this left.
const RENEW_BELOW: Duration = Duration::from_secs(30 * 60);
/// Report a token nobody has renewed once it has less than this left. Later
/// than the refresh ticks can leave it, even at the script's own 10 minutes.
const REPORT_BELOW: Duration = Duration::from_secs(5 * 60);
/// How often the host looks for a newer published token (a local read).
const POLL: Duration = Duration::from_secs(60);
const DELIVER_TIMEOUT: Duration = Duration::from_secs(15);

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn printable(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_graphic())
}

// --- In the seat ---

/// Put the job's current token in this process's environment. Called before
/// the binary does any work of its own, so nothing reads the environment
/// while it is set; the async runtime's idle threads already exist.
pub(crate) fn adopt() {
    if let Some((token, digest)) = newer(&|name| std::env::var(name).ok()) {
        std::env::set_var(forge_auth::TOKEN_ENV, token);
        std::env::set_var(DIGEST_ENV, digest);
    }
}

/// The renewed token and its digest, when `GH_TOKEN` still holds the one this
/// job was given and the file has another.
fn newer(env: &dyn Fn(&str) -> Option<String>) -> Option<(String, String)> {
    let dir = env(DIR_ENV)?;
    let given = env(DIGEST_ENV)?;
    if digest(&env(forge_auth::TOKEN_ENV)?) != given {
        return None;
    }
    let token = std::fs::read_to_string(Path::new(&dir).join(FILE)).ok()?;
    let renewed = digest(&token);
    (printable(&token) && renewed != given).then_some((token, renewed))
}

/// The running job's token directory; removed on drop.
pub(crate) struct JobDir(PathBuf);

impl JobDir {
    /// Create the directory the host named, directly under `base` and nowhere
    /// else, after removing any an earlier job's killed supervisor left: the
    /// seat's lease admits one job at a time. `None` when none was named or it
    /// cannot be made; the job then keeps its first token.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn create(base: &Path, named: Option<&str>) -> Option<Self> {
        let dir = PathBuf::from(named?);
        let ours = |name: &std::ffi::OsStr| name.to_str().is_some_and(|n| n.starts_with(PREFIX));
        if dir.parent() != Some(base) || !dir.file_name().is_some_and(ours) {
            return None;
        }
        for entry in std::fs::read_dir(base).ok()?.flatten() {
            if ours(&entry.file_name()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        use std::os::unix::fs::DirBuilderExt as _;
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => Some(Self(dir)),
            Err(error) => {
                eprintln!("session-exec: no job token directory, so no renewals: {error}");
                None
            }
        }
    }
}

impl Drop for JobDir {
    fn drop(&mut self) {
        // Renamed first, so a `store` running now cannot put the file back.
        let gone = self.0.with_extension("ended");
        let dir = std::fs::rename(&self.0, &gone).map_or(&self.0, |()| &gone);
        // A second try covers a staging file that `store` was just creating.
        if std::fs::remove_dir_all(dir).is_err() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// `private-workspace renew-token`: write the token the host sent to the
/// running job's directory.
pub(super) fn receive(dir: &Path) -> Result<()> {
    let token = std::env::var(VALUE_ENV).context("no renewed token was sent")?;
    store(dir, &token)
}

/// Replace the token file in `dir`: any existing directory private to this
/// user. Where it is, is not checked here, only by [`JobDir::create`]; the
/// job's user can write its own directories anyway.
fn store(dir: &Path, token: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    if !printable(token) {
        bail!("the renewed token is not one printable value");
    }
    let meta = std::fs::symlink_metadata(dir).context("the job has ended")?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        bail!("the job token directory is not private to this user");
    }
    crate::fs_util::write_atomic_in_existing_dir(
        &dir.join(FILE),
        token.as_bytes(),
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: false,
        },
    )?;
    Ok(())
}

// --- On the host ---

/// A published token and what its sidecar proves about it. Not `Debug`: the
/// value must not be printable by accident.
pub(super) struct Writer {
    pub(super) token: String,
    pub(super) owner: String,
    pub(super) app_id: String,
    pub(super) expires: SystemTime,
}

impl Writer {
    fn left(&self, now: SystemTime) -> Duration {
        self.expires.duration_since(now).unwrap_or_default()
    }
}

/// The seat's image predates `renew-token`.
#[derive(Debug)]
struct Unsupported;

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the seat's image predates token renewal; recreate the seat to get it")
    }
}

impl std::error::Error for Unsupported {}

/// Where renewals come from and go to; tests supply their own.
struct Channel<'a> {
    /// The token published for the job's repository now.
    published: &'a (dyn Fn() -> Option<Writer> + Sync),
    /// Hand a token to the job's directory in the container.
    deliver: &'a (dyn Fn(&str, &str) -> Result<()> + Sync),
    /// Whether this process's job still holds the seat's lease.
    leased: &'a (dyn Fn() -> bool + Sync),
    now: &'a (dyn Fn() -> SystemTime + Sync),
    poll: Duration,
}

/// Run a leased job's exec through `run`, renewing its token until it returns.
/// `repository` is what the job was admitted for, `lease_dir` and `job` its
/// lease. A job whose token this host did not resolve, or cannot prove, runs
/// exactly as before.
pub(super) fn supervise(
    args: HostArgs,
    auth: &forge_auth::ExecAuth,
    root: &Path,
    repository: &str,
    lease_dir: &Path,
    job: &lease::Job,
    run: impl FnOnce(HostArgs) -> Result<i32>,
) -> Result<i32> {
    let mine = serde_json::to_value(job)?;
    let channel = Channel {
        published: &|| forge_auth::ExecAuth::resolve(root, repository).writer(),
        deliver: &|dir, token| deliver(&job.container_id, dir, token),
        leased: &|| {
            let current = lease::read(lease_dir).ok().flatten();
            current.is_some_and(|job| serde_json::to_value(job).is_ok_and(|job| job == mine))
        },
        now: &SystemTime::now,
        poll: POLL,
    };
    supervise_with(args, auth.writer(), &channel, run)
}

fn supervise_with(
    mut args: HostArgs,
    held: Option<Writer>,
    channel: &Channel,
    run: impl FnOnce(HostArgs) -> Result<i32>,
) -> Result<i32> {
    let Some(held) = held else {
        return run(args);
    };
    let dir = format!("{BASE}/{PREFIX}{}", uuid::Uuid::new_v4().simple());
    for (name, value) in [(DIR_ENV, dir.clone()), (DIGEST_ENV, digest(&held.token))] {
        args.env.push(name.to_owned());
        args.child_env.push((name.to_owned(), value));
    }
    let mut renewal = Renewal {
        channel,
        dir,
        held,
        reported: None,
    };
    let ended = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Set on every way out of this scope, a panic in `run` included.
        let _end = SetOnDrop(&ended);
        scope.spawn(|| {
            let step = Duration::from_millis(100).min(channel.poll);
            'watch: loop {
                let mut waited = Duration::ZERO;
                while waited < channel.poll {
                    std::thread::sleep(step);
                    waited += step;
                    if ended.load(Ordering::Acquire) {
                        break 'watch;
                    }
                }
                if !renewal.tick() {
                    break;
                }
            }
        });
        run(args)
    })
}

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct Renewal<'a> {
    channel: &'a Channel<'a>,
    dir: String,
    /// The newest token the job has.
    held: Writer,
    /// The last failure reported, so a lasting one is reported once.
    reported: Option<String>,
}

impl Renewal<'_> {
    /// Renew if it is time. `false` once this job can get no more renewals.
    fn tick(&mut self) -> bool {
        let now = (self.channel.now)();
        if self.held.left(now) >= RENEW_BELOW {
            return true;
        }
        if !(self.channel.leased)() {
            return false;
        }
        let Err(error) = self.renew(now) else {
            return true;
        };
        let reason = format!("{error:#}");
        if self.reported.as_ref() != Some(&reason) {
            eprintln!(
                "private session: GitHub token for {} not renewed ({reason}); the job keeps its \
                 current one, {} min left",
                self.held.owner,
                self.held.left(now).as_secs() / 60
            );
            self.reported = Some(reason);
        }
        !error.is::<Unsupported>()
    }

    fn renew(&mut self, now: SystemTime) -> Result<()> {
        let held = &self.held;
        let next = (self.channel.published)();
        if let Some(next) = &next {
            if !next.owner.eq_ignore_ascii_case(&held.owner) || next.app_id != held.app_id {
                bail!("the published token is for another owner or App");
            }
        }
        let Some(next) = next.filter(|next| next.expires > held.expires) else {
            if held.left(now) >= REPORT_BELOW {
                return Ok(());
            }
            bail!("no newer token is published");
        };
        (self.channel.deliver)(&self.dir, &next.token)?;
        eprintln!(
            "private session: GitHub token for {} renewed, {} min left",
            next.owner,
            next.left(now).as_secs() / 60
        );
        self.held = next;
        self.reported = None;
        Ok(())
    }
}

/// Send `token` to the job's directory in container `id`.
fn deliver(id: &str, dir: &str, token: &str) -> Result<()> {
    let sent = docker::command_env(
        &[
            "exec",
            "--env",
            VALUE_ENV,
            id,
            "loom-daemon",
            "private-workspace",
            "renew-token",
            "--dir",
            dir,
        ],
        &[(VALUE_ENV.to_owned(), token.to_owned())],
        DELIVER_TIMEOUT,
    );
    match sent {
        Ok(_) => Ok(()),
        Err(_) if docker::lacks_job_token_renewal(id) => Err(Unsupported.into()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "job_token_tests.rs"]
mod tests;
