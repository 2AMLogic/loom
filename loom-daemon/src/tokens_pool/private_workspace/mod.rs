//! Opt-in account-private clone lifecycle and supervised dispatch. Account
//! coordination stays outside repositories; bounded recovery metadata stays
//! with the logical host repository. Static runtime capability manifests are
//! unchanged; a verified clone whose `loom-private-control-v1` boundary is
//! intact can satisfy the repository-isolation requirement for ONE launch
//! through [`containment`] (#8787).
mod adapter;
pub mod bundle;
pub mod containment;
#[cfg(test)]
mod containment_tests;
mod control;
mod dirty_seats;
pub mod dispatch;
mod docker;
pub mod export;
mod forge_auth;
mod git_relay;
#[cfg(test)]
mod git_relay_tests;
mod image_roll;
pub(crate) mod job_token;
mod lease;
mod lifecycle;
mod mirror;
#[cfg(test)]
mod mirror_tests;
pub mod read_authority;
#[cfg(test)]
mod read_authority_tests;
#[cfg(test)]
mod recover_tests;
#[cfg(test)]
pub(crate) use recover_tests::with_mixed_codex_profiles;
mod repository;
pub(crate) mod seat_reclaim;
#[cfg(test)]
mod seat_secret_tests;
#[cfg(test)]
mod tests;
pub mod transport;
#[cfg(test)]
mod unbound_mirror_tests;
mod volume_usage;
mod worker_setup;

pub(crate) use dirty_seats::take_skips as take_dirty_seat_skips;
pub(crate) use docker::kept_checks;
pub(crate) use image_roll::{backup_id, RollAttempted};
pub use lease::AccountBusy;
pub use lifecycle::{
    check_binding, configured, converge, converge_batch, follow_all, rebind, recover,
    registered_repositories, registrations, roll, run_job, session_recover, start, status, stop,
    Converged, ImageUnavailable, Rolled, TargetRefused,
};
pub(crate) use lifecycle::{
    converge_batch_on_profile, follows_pin, ConfiguredSeatMissing, SeatRefused,
};
/// The read-authority proof contract for host mirror admission (#14716):
/// the stable grant a store pins, the verified credential a proof carries,
/// and the separate attach/publication decisions over them.
pub use read_authority::{
    Admission, AdmissionRefusal, AuthorityGap, BorrowerAuthority, Publication, PublicationRefusal,
    ReadGrant, ReadProof, Verification,
};
#[cfg(target_os = "linux")]
pub(crate) use repository::verify_alternates;
pub use repository::WorkerCommand;
pub(crate) use volume_usage::{
    reader_image, SeatVolumeSamples, SeatVolumeUsage, SEAT_VOLUME_PASS_BUDGET,
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::session_image::ExtraMount;

pub const ROOT: &str = "/workspace";
pub const REPO: &str = "/workspace/repo";
/// Parent of every additional repository clone an account holds beyond the
/// legacy primary at [`REPO`] (#10795). Lives on the account's own volume.
pub const WORK_ROOT: &str = "/workspace/work";
/// Root of the read-only origin object mirrors a seat container borrows
/// published objects through (#14680): one bind per authorized repository,
/// at `MIRRORS/<slug>/objects`, referenced by that clone's sole object
/// alternate. Lives on the container's read-only rootfs, so a worker cannot
/// create or alter a mount point there.
pub const MIRRORS: &str = "/mirrors";
/// Root of the seat volume's cache tree, `/workspace/cache`: where every
/// long-lived cache is pinned at container create (#14929), and where a step's
/// own scratch directory lives (#17174) so the in-volume pass can reach it.
pub const CACHE: &str = "/workspace/cache";
const UV_PROJECT_ENV: &str = "UV_PROJECT_ENVIRONMENT=/workspace/cache/uv-venv";
pub const MODE: &str = "private-clone";
const VOLUME_PREFIX: &str = "loom-codex-workspace-";

/// Whether this process runs inside a private-clone seat. The identity record
/// at the seat's root is the seat's own, so a shell that dropped its
/// environment is still recognised as being in one.
#[must_use]
pub fn in_seat() -> bool {
    std::env::var("LOOM_PRIVATE_WORKSPACE").as_deref() == Ok("1")
        || Path::new("/workspace/identity.json").exists()
}

/// Per-exec writer evidence. This is separate from LOOM_GITHUB_APP_SLUG,
/// which overrides the configured roster and could affect other clones.
pub(crate) const DISPATCHED_WRITER_SLUG: &str = "LOOM_DISPATCHED_WRITER_SLUG";

/// Is this lookup in the dispatched checkout or one of its linked worktrees?
/// A nested checkout has its own Git directory and ends the walk. Read the
/// worktree's on-disk common directory independently of any ambient Git env.
pub(crate) fn in_dispatched_clone(workspace: &Path) -> bool {
    let Some(clone) = std::env::var_os("LOOM_PRIVATE_CLONE").map(PathBuf::from) else {
        return false;
    };
    if !clone.is_absolute() {
        return false;
    }
    let Ok(dispatched_git) = clone.join(".git").canonicalize() else {
        return false;
    };
    let Ok(workspace) = workspace.canonicalize() else {
        return false;
    };
    workspace
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .and_then(crate::git_utils::checkout_git_dirs)
        .and_then(|(_, common)| common.canonicalize().ok())
        .is_some_and(|common| common == dispatched_git)
}

fn workspace_volume_name(account: &str) -> String {
    format!("{VOLUME_PREFIX}{account}")
}
pub const PROTOCOL: &str = "loom-private-workspace-v1";

/// Stamped on every `recover` reply by a worker that refuses in fixed text and
/// confirms absence and worktree ownership after inspecting the clone (#17868).
pub(super) const RECOVER_CHECKS: u64 = 1;
const PROFILE: &str = "/home/loom/.codex-profile";
const GH_CONFIG: &str = "/run/loom-gh";
/// Container destination for the host's published gateway read-profile
/// directory (`<root>/.loom/gh-config-gateway`, #17271). Keeps the
/// `.loom/gh-config-gateway` suffix required by
/// [`crate::forge_gateway::publish::safe_base`] and
/// [`crate::forge_gateway::owner_of_profile_dir`].
const GH_GATEWAY: &str = "/run/loom/.loom/gh-config-gateway";
// Keep preparation and supervised jobs on the same external auth context.
const FORGE_ENV: [&str; 6] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_HOST",
    "GITEA_TOKEN",
    "FORGE_TOKEN",
    "GITEA_USERNAME",
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    pub schema_version: u32,
    pub account: String,
    pub container: String,
    pub engine: String,
    #[serde(default)]
    pub docker_desktop: bool,
    /// The primary repository, cloned at [`REPO`]. Kept as-is so a volume,
    /// container label and credential scope created before multi-repository
    /// sessions (#10795) stay valid byte for byte.
    pub repository: String,
    pub base: String,
    /// Further repositories registered on this account, each cloned lazily at
    /// `WORK_ROOT/<slug>`. Absent in state written before #10795.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<Registered>,
    pub volume: String,
    pub profile: PathBuf,
    pub gh_config: Option<PathBuf>,
    /// The host's published gateway read-profile directory
    /// (`<root>/.loom/gh-config-gateway`) the container was last created with
    /// (#17271), bound read-only at [`GH_GATEWAY`] and exported as
    /// `LOOM_GH_GATEWAY_DIR`. Absent in state written before #17271 (and when
    /// the gateway was off at create time), so existing live containers pass
    /// `validate_settings` until recreated or rolled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh_gateway: Option<PathBuf>,
    /// The Codex seat class's secret file the container was last created
    /// with, from the host's `accounts.session.seatEnv`
    /// ([`crate::seat_env`]): bound read-only at
    /// [`crate::seat_env::IN_SEAT_PATH`], with its variable set to that path.
    /// Recorded so a recreation installs the same bind and
    /// `validate_settings` expects it. Absent in state written before it and
    /// when nothing was configured at create time, so an existing container
    /// keeps validating until it is recreated or rolled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_secret: Option<crate::seat_env::SecretBind>,
    /// The configured `accounts.session.image` the container was last created
    /// from by an operator `start` (#14451). `None` for the stock image or an
    /// explicit `--image` of another image. Recorded so an unattended
    /// [`recover`] recreates a missing container from — and re-verifies — the
    /// same pinned image, never the stock one and never whatever the config
    /// names by then. Whether a later pin may replace it is
    /// [`Config::image_choice`]'s to say (#17632): only for a seat that
    /// follows the pin, and then this becomes the pin it was moved onto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_image: Option<String>,
    /// The `accounts.session.extraMounts` resolved at the last operator `start`
    /// (#14451): bound read-only, and the exact set `validate_settings` expects.
    /// Absent in state written before it, which reads as none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_mounts: Vec<ExtraMount>,
    /// How the image of a seat created after #17632 was chosen, and whether
    /// an older seat has been marked as following the configured pin. `Pin`:
    /// inherited from `accounts.session.image` at the last create, or marked
    /// by `accounts session follow-pin` — the seat is moved onto the
    /// configured pin whenever that changes. `Explicit`: named with
    /// `--image`, even when that equalled the pin — never replaced while a
    /// pin is configured. `None`: no provenance (state written before
    /// #17632, or a stock seat created while no pin was configured) — today's
    /// behaviour, and never moved onto a pin until marked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_choice: Option<ImageChoice>,
    /// Repository slugs whose origin object mirror (#14680) the container was
    /// **last created** with, each bound read-only at `MIRRORS/<slug>/objects`.
    /// Docker binds are fixed at container creation, so this snapshot — not
    /// the current registrations — is what `validate_settings` expects and
    /// what preparation hands down. A repository registered after creation
    /// keeps its fully private clone until the next recreation installs and
    /// verifies the new bind. Empty when the container predates #14680 or
    /// `accounts.session.objectMirrors` is off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirror_binds: Vec<String>,
}

/// One additional repository of an account (registered, not necessarily cloned).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Registered {
    pub repository: String,
    pub base: String,
    pub slug: String,
}

/// The clone one operation acts on: where it lives and what it must be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub repository: String,
    pub base: String,
    pub path: String,
    /// `None` for the legacy primary at [`REPO`].
    pub slug: Option<String>,
}

/// How a seat's image was chosen (#17632), as `workspace.json` records it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ImageChoice {
    /// Inherited from the configured `accounts.session.image` at the last
    /// create, or marked as following it: the seat follows the pin.
    Pin,
    /// Chosen with `--image` at the last operator start, even when that
    /// equalled the pin: never replaced while a pin is configured.
    Explicit,
}

impl Config {
    /// Persisted state describes the bind, but cannot vouch for what a
    /// host path points at when the engine opens it again.
    fn check_seat_secret(&self) -> Result<()> {
        if let Some(bind) = &self.seat_secret {
            bind.revalidate()?;
        }
        Ok(())
    }

    /// Whether the seat follows the configured `accounts.session.image`: the
    /// unattended roll moves it onto the pin in place of its recorded one.
    pub(crate) fn follows_pin(&self) -> bool {
        self.image_choice == Some(ImageChoice::Pin)
    }

    pub(super) fn primary(&self) -> Target {
        Target {
            repository: self.repository.clone(),
            base: self.base.clone(),
            path: REPO.to_owned(),
            slug: None,
        }
    }

    /// Resolve the requested repository (default: the primary) to its clone.
    /// An unregistered repository is refused, never registered implicitly.
    pub(super) fn target(&self, requested: Option<&str>) -> Result<Target> {
        let Some(requested) = requested else {
            return Ok(self.primary());
        };
        if same_repository(&self.repository, requested) {
            return Ok(self.primary());
        }
        let registered = self
            .repositories
            .iter()
            .find(|r| same_repository(&r.repository, requested))
            .context("repository is not registered on this private account; run session start --private-clone URL for it while the account is idle")?;
        Ok(Target {
            repository: registered.repository.clone(),
            base: registered.base.clone(),
            path: format!("{WORK_ROOT}/{}", registered.slug),
            slug: Some(registered.slug.clone()),
        })
    }
}

/// The in-container objects path that is the ONLY object alternate a clone of
/// `repository` may carry (#14680): `MIRRORS/<slug>/objects`, with the slug
/// derived from the repository's own canonical identity. `None` for a
/// repository [`identify`] cannot parse (a legacy or test-only local path):
/// those clones stay fully private, and any alternate on them is refused.
pub(super) fn mirror_alternate(repository: &str) -> Option<String> {
    identify(repository)
        .ok()
        .map(|id| format!("{MIRRORS}/{}/objects", id.slug))
}

/// Canonical identity of a forge repository: the key two spellings of one
/// repository share, and the collision-safe directory name derived from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RepoId {
    /// Credential-free clone URL, without a trailing `.git`.
    pub url: String,
    /// The final two path components, even on a forge hosted under a prefix.
    pub owner_name: String,
    /// Lowercase `host[:port]/owner/name`.
    pub key: String,
    /// `owner-name-<8 hex of sha256(key)>`: one path component, the same
    /// basename under different owners (or hosts) never shares it.
    pub slug: String,
}

fn safe_segment(segment: &str) -> bool {
    segment
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

pub(super) fn identify(value: &str) -> Result<RepoId> {
    use sha2::{Digest, Sha256};
    let url = reqwest::Url::parse(&repository_url(value)?)?;
    let authority = match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or("")),
        None => url.host_str().unwrap_or("").to_owned(),
    };
    let segments: Vec<&str> = url.path().trim_matches('/').split('/').collect();
    // A forge may sit under a path prefix (a Gitea sub-path install), so the
    // whole path is the identity and the last two segments name the directory.
    let [.., owner, name] = segments[..] else {
        bail!("private clones need an https://host/owner/name repository URL");
    };
    let name_segment = name.strip_suffix(".git").unwrap_or(name);
    if !segments.iter().all(|s| safe_segment(s)) || name_segment.is_empty() {
        bail!("repository path contains characters that are unsafe as a path component");
    }
    let path = segments[..segments.len() - 1].join("/");
    let key = format!("{authority}/{path}/{name_segment}").to_ascii_lowercase();
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    Ok(RepoId {
        url: format!("https://{authority}/{path}/{name_segment}"),
        owner_name: format!("{owner}/{name_segment}"),
        slug: format!(
            "{}-{}-{}",
            owner.to_ascii_lowercase(),
            name_segment.to_ascii_lowercase(),
            &digest[..8]
        ),
        key,
    })
}

/// Whether two spellings name one repository. An unparseable one only matches
/// itself byte for byte (a legacy URL shape is never reinterpreted).
pub(super) fn same_repository(a: &str, b: &str) -> bool {
    match (identify(a), identify(b)) {
        (Ok(a), Ok(b)) => a.key == b.key,
        _ => a == b,
    }
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub workspace_mode: &'static str,
    pub private_root: &'static str,
    pub config: Config,
    pub container_id: Option<String>,
    /// The image the session container was created from, as Docker reports it
    /// (#14451); `None` while there is no container.
    pub image: Option<String>,
    /// The image this daemon expects the seat to run (#14112): the configured
    /// `accounts.session.image` for a seat that follows the pin (#17632),
    /// else the override recorded at its last operator `start`, else the
    /// release image for a seat in either stock repository, else the running
    /// image. With neither a container nor a recorded override the expected
    /// image is unknown.
    pub expected_image: Option<String>,
    /// Whether the seat follows the configured `accounts.session.image`
    /// (#17632): inherited from it at the last create, or marked with
    /// `accounts session follow-pin`.
    pub follows_pin: bool,
    /// The read-only extra mounts the session is validated against (#14451).
    /// Also under `config.extra_mounts`; empty without the setting.
    pub extra_mounts: Vec<ExtraMount>,
    pub running: bool,
    /// An operator hold on this seat's private profile, even if still running.
    pub held: bool,
    pub lease: Option<lease::Job>,
    /// Secret-free containment-admission provenance for the CURRENT job
    /// (#8787), so `session status` reports what an execution-specific
    /// admission actually relied on. Absent on every ordinary session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission: Option<serde_json::Value>,
}

impl Status {
    /// The running and expected references to display when the seat's image differs.
    pub(crate) fn image_difference(&self) -> Option<(&str, &str)> {
        let running = self.image.as_deref()?;
        let expected = self.expected_image.as_deref()?;
        // Docker can append a digest to a requested tag, which is still the
        // tag's image; two digests of one repository are two images (#17632).
        (running != expected && !super::session_lifecycle::same_image(running, expected))
            .then_some((running, expected))
    }

    pub(crate) fn state_label(&self) -> &'static str {
        if self.running {
            "running"
        } else if self.held {
            "stopped, held (operator stop)"
        } else {
            "stopped"
        }
    }
}

#[derive(Clone, Debug, clap::Args)]
pub struct JobArgs {
    pub name: String,
    /// One exclusion domain for standalone roles, full sweeps and manual jobs.
    #[arg(long, value_enum)]
    pub kind: JobKind,
    #[arg(long)]
    pub owner: String,
    #[arg(long)]
    pub issue: Option<u64>,
    /// Repository the job acts on; defaults to the account's primary. Must
    /// already be registered with `session start --private-clone`.
    #[arg(long)]
    pub repository: Option<String>,
    /// Existing issue helpers may create a worktree inside the private clone.
    #[arg(long)]
    pub branch: Option<String>,
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum JobKind {
    Role,
    Sweep,
    Interactive,
}

/// What `accounts session recover` does with the unpublished branches it
/// finds (#14030). `List` only reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverAction {
    List,
    Publish,
    Discard,
    #[doc(hidden)]
    ValidateWorktrees,
}

/// The form of `accounts session recover` a report answers (#17918): what
/// the operator asked of the clones. The failure advice names this action
/// and never another one's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecoverRequest {
    /// The listing: each clone is only asked for its report.
    #[default]
    List,
    /// `--publish`.
    Publish,
    /// `--discard --branch BRANCH` or `--discard --issue N`.
    BranchDiscard,
    /// `--discard --worktree PATH`.
    WorktreeDiscard,
}

/// One branch whose tip is not reachable from `origin`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct UnpublishedBranch {
    pub branch: String,
    /// Commits on the branch no remote-tracking ref of `origin` reaches.
    pub ahead: u64,
}

/// Unpublished commits stranded on a detached HEAD, here or in a linked
/// worktree: no branch names them, so only a human (or the recover verb's
/// publish/discard of a named branch) can make them safe again.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DetachedWork {
    pub path: String,
    pub revision: String,
    pub ahead: u64,
}

/// The step-outcome reason of a preparation the seat's own dirty worktree
/// refused (#14458). The refusal message carries it verbatim so the step's
/// end can classify the failure by it instead of `unclassified`.
pub const SEAT_DIRTY_REASON: &str = "seat_dirty";

/// The step-outcome reason of a preparation refused because the seat's
/// resolved temp directory is unwritable (#14929): a full 512 MB `/tmp`
/// previously surfaced downstream as a misleading `workspace Git fetch
/// failed` and dirty-clone refusals. The refusal message carries it verbatim
/// so the failure names its cause.
pub const SEAT_TEMP_UNWRITABLE_REASON: &str = "seat_temp_unwritable";

/// One worktree of a clone (the main checkout included) with uncommitted or
/// untracked files, as the recover listing reports it (#14458). Counted over
/// the same `git status` preparation refuses on, so the two cannot disagree.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DirtyWorktree {
    pub path: String,
    /// The checked-out branch; `None` on a detached HEAD.
    pub branch: Option<String>,
    /// Paths with tracked changes (modified, staged, merge state).
    pub tracked: usize,
    /// Untracked paths.
    pub untracked: usize,
    /// Commits at this worktree's HEAD that no ref of `origin` reaches.
    pub unpublished: u64,
    /// An in-volume linked worktree with no unpublished commits. Older
    /// workers may omit this proof, so default to in-place advice.
    #[serde(default)]
    pub discardable: bool,
}

impl DirtyWorktree {
    pub(crate) fn recovery_guidance(&self, account: &str) -> String {
        recovery_guidance(account, &self.path, self.discardable)
    }
}

fn recovery_guidance(account: &str, path: &str, discardable: bool) -> String {
    if discardable {
        let account = crate::shell_quote::shell_quote(account);
        let path = crate::shell_quote::shell_quote(path);
        format!("if the local changes can be discarded, run `loom-daemon accounts session recover {account} --discard --worktree {path}`")
    } else {
        "save or resolve its changes in place".into()
    }
}

/// A linked worktree this clone still registers, whose checkout can no longer
/// be read (#17224): its directory is gone, or Git no longer resolves it to
/// the clone's registration of it. Nothing was inspected inside it, so it is
/// neither dirty nor clean; the commits its registration records are reported
/// like any other, on their branch or as detached work.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BrokenWorktree {
    pub path: String,
    /// A fixed cause, never Git's own wording.
    pub reason: String,
    /// The branch the registration puts the checkout on. Git still refuses
    /// that branch elsewhere until the registration is gone; `None` when the
    /// registered HEAD is detached.
    pub branch: Option<String>,
}

/// One clone's recover outcome, as the in-container
/// `private-workspace recover` verb reports it (#14030).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RecoverOutcome {
    pub repository: String,
    pub cloned: bool,
    /// Branches still carrying unpublished commits after the action.
    pub branches: Vec<UnpublishedBranch>,
    /// Branches this call pushed to origin.
    pub published: Vec<String>,
    /// Branches this call deleted, with their unpublished commits.
    pub discarded: Vec<String>,
    /// Scoped branches this clone did not act on (absent, or nothing
    /// unpublished to discard).
    pub ignored: Vec<String>,
    /// Detached HEADs still holding unreferenced unpublished work
    /// (report-only: recover never touches them).
    pub detached: Vec<DetachedWork>,
    /// Worktrees still dirty after the action, whether or not anything is
    /// unpublished (#14458).
    #[serde(default)]
    pub dirty_worktrees: Vec<DirtyWorktree>,
    /// Registered worktrees whose checkout can no longer be read (#17224).
    /// Report-only: recover neither repairs nor prunes them.
    #[serde(default)]
    pub broken_worktrees: Vec<BrokenWorktree>,
    /// Worktrees this call removed (`--discard --worktree`, #14458).
    #[serde(default)]
    pub removed_worktrees: Vec<String>,
}

/// A clone the recover walk could not read or act on (#17868): the worker's
/// refusal, or the exec's own failure, beside the clone it belongs to. It
/// never counts as clean or done. The command reports the other clones and
/// exits non-zero.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FailedClone {
    pub repository: String,
    /// The clone's path inside the session container.
    pub path: String,
    /// A fixed cause in the host's or the worker's own words. Never Git's
    /// stderr (#17224).
    pub error: String,
}

impl FailedClone {
    /// The clone and its failure on one line.
    pub fn describe(&self) -> String {
        format!("clone {} at {}: {}", self.repository, self.path, self.error)
    }
}

/// What one `accounts session recover` call did across the account's clones.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RecoverReport {
    pub account: String,
    /// The form that was run (#17918); a report written before it carries
    /// one decodes as a listing.
    #[serde(default)]
    pub request: RecoverRequest,
    /// Every clone that answered.
    pub clones: Vec<RecoverOutcome>,
    /// Every clone that refused or failed (#17868), in walk order.
    #[serde(default)]
    pub failed: Vec<FailedClone>,
    /// Named worktrees whose removal was never issued because a clone earlier
    /// in the walk failed (#17868).
    #[serde(default)]
    pub withheld: Vec<String>,
    /// Repositories listed after a failure when the host could not confirm
    /// the worker's identity checks or that the seat was running and idle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld_branch_actions: Vec<String>,
}

impl RecoverReport {
    /// Why the command exits non-zero (#17868): `None` when every clone
    /// answered, else the line the command fails with after the whole report
    /// is printed (each failed clone is a line of its own above). The retry
    /// advice names the form that ran (#17918): a listing asks for no
    /// removal, and only a worktree discard names paths.
    pub fn failure_summary(&self) -> Option<String> {
        (!self.failed.is_empty()).then(|| {
            let failed =
                format!("{} clone(s) could not be recovered (see above)", self.failed.len());
            let listing = format!("`accounts session recover {}`", self.account);
            let retry = match self.request {
                RecoverRequest::Publish => "the publish",
                RecoverRequest::BranchDiscard => "the discard with the same branch scope",
                _ => "the branch action",
            };
            if !self.withheld_branch_actions.is_empty() {
                return format!(
                    "{failed}. Later clones were only listed. Check the session image, wait for \
                     the seat to be idle and run the listing form again ({listing}) before \
                     retrying {retry}."
                );
            }
            let rest = if self.withheld.is_empty() {
                "the other clones were still reported and acted on as asked"
            } else {
                "the other clones were still reported, but no worktree removal was issued \
                 after the first failure"
            };
            let advice = match self.request {
                RecoverRequest::List => {
                    format!("inspect each failed clone above, then retry the listing ({listing})")
                }
                RecoverRequest::Publish | RecoverRequest::BranchDiscard => format!(
                    "inspect each failed clone above and run the listing form again \
                     ({listing}) to see what is still unpublished, then retry {retry}"
                ),
                RecoverRequest::WorktreeDiscard => format!(
                    "before retrying, run the listing form again ({listing}), inspect each \
                     failed clone and the paths not removed, and name with --worktree only \
                     paths that still exist and should be removed"
                ),
            };
            format!("{failed}; {rest} — {advice}")
        })
    }
}

/// What one clone looked like to a rebind (#14357): enough to prove a move
/// kept every branch, dirty file and unpublished commit.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CloneState {
    pub path: String,
    pub populated: bool,
    pub branches: Vec<UnpublishedBranch>,
    /// Uncommitted or untracked files in the main checkout.
    pub dirty: bool,
    /// Detached HEADs carrying unpublished commits.
    pub detached: usize,
}

/// How a rebind ended. `BothPopulated` is a refusal: nothing was changed.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RebindStatus {
    /// The old clone was moved to the canonical location and re-pointed.
    Moved,
    /// Already bound to the canonical repository; verified (and any
    /// interrupted step finished) without moving anything.
    AlreadyBound,
    /// Neither location holds a clone yet: only the registration changed.
    NotCloned,
    /// `--dry-run`: the move was verified possible and not made.
    DryRun,
    /// Both locations hold a populated clone; both were left intact.
    BothPopulated,
}

/// The in-volume half of a rebind, as `private-workspace rebind` reports it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RebindOutcome {
    pub status: RebindStatus,
    pub from: CloneState,
    pub to: CloneState,
}

/// What `accounts session rebind` did.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RebindReport {
    pub account: String,
    pub from: String,
    pub to: String,
    pub base: String,
    pub status: RebindStatus,
    /// Whether `workspace.json` was (or, under `--dry-run`, would be) changed.
    pub registration_changed: bool,
    pub clone_path: String,
    pub before: CloneState,
    pub after: CloneState,
}

/// What `accounts session follow-pin` did to one seat (#17632).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FollowOutcome {
    /// The seat had no provenance and now follows the pin; its record was
    /// rewritten with nothing else changed.
    Marked,
    /// The seat already followed the pin; nothing was written.
    AlreadyFollowed,
    /// The seat is recorded as started with `--image`: an explicitly chosen
    /// image is never converted.
    Explicit,
    /// A job or lifecycle command holds the account lease; nothing was
    /// written. Rerun the command once the seat is idle.
    Busy,
    /// The seat's record could not be read; nothing was written.
    Unreadable,
}

/// One seat's result of `accounts session follow-pin` (#17632).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeatFollow {
    /// The seat's account, as its record names it.
    pub account: String,
    pub outcome: FollowOutcome,
    /// Why an [`FollowOutcome::Unreadable`] seat could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A Codex account not found in the inventories used for convergence.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AccountAbsent {
    ActingRoots,
    SelectedRoot,
}

impl std::fmt::Display for AccountAbsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ActingRoots => "Codex account not found in any registered root",
            Self::SelectedRoot => "Codex account not found",
        })
    }
}

impl std::error::Error for AccountAbsent {}

/// Current evidence about the account or configured seat a binding is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingReadiness {
    Ready,
    Missing,
    Unverified,
}

#[cfg(test)]
thread_local! {
    static CONFIG_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Account resolutions on this thread (test-only read-count assertions).
    static ACCOUNT_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn account(workspace: &Path, name: &str) -> Result<super::account_registry::AccountDescriptor> {
    #[cfg(test)]
    ACCOUNT_LOOKUPS.with(|n| n.set(n.get() + 1));
    use super::account_registry::{account_inventory, account_matches_reference, AccountProvider};
    account_inventory(workspace, AccountProvider::Codex)?
        .into_iter()
        .find(|a| account_matches_reference(a, name))
        .ok_or_else(|| AccountAbsent::SelectedRoot.into())
}

fn state_dir(profile: &Path) -> Result<PathBuf> {
    let profile = profile.canonicalize().context("resolve account profile")?;
    // Never place even secret-free coordination state inside an agent checkout.
    for parent in profile.ancestors() {
        if parent.join(".git").exists() {
            bail!("private session profiles must be outside every repository/worktree");
        }
    }
    let parent = profile.parent().context("account profile has no parent")?;
    Ok(parent
        .join(".private-sessions")
        .join(profile.file_name().unwrap()))
}

fn load(dir: &Path) -> Result<Config> {
    #[cfg(test)]
    CONFIG_LOADS.with(|n| n.set(n.get() + 1));
    serde_json::from_slice(&std::fs::read(dir.join("workspace.json"))?)
        .context("invalid private workspace identity; preserve state for operator recovery")
}

fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .context("state parent")?;
    let meta = std::fs::metadata(parent)
        .with_context(|| format!("private workspace state directory {}", parent.display()))?;
    anyhow::ensure!(
        meta.is_dir(),
        "private workspace state parent is not a directory: {}",
        parent.display()
    );
    crate::fs_util::write_atomic(
        path,
        &serde_json::to_vec_pretty(value)?,
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: true,
        },
    )?;
    Ok(())
}

fn repository_url(value: &str) -> Result<String> {
    let url =
        reqwest::Url::parse(value).context("repository must be a credential-free HTTPS URL")?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
        || url.path().trim_matches('/').is_empty()
    {
        bail!("private clones require a credential-free HTTPS forge URL; local paths, SSH, URL credentials and URL parameters are unsupported");
    }
    Ok(url.to_string())
}

fn valid_base(base: &str) -> Result<()> {
    if base.is_empty()
        || base.starts_with('-')
        || base.contains("..")
        || base
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || "/._-".contains(c)))
    {
        bail!("base must be a remote branch name or commit revision");
    }
    Ok(())
}
