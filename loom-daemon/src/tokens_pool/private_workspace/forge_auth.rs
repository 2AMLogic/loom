//! The forge credential one private-session `docker exec` carries (#13916).
//!
//! The worker's git credential helper and its `gh` read `GH_TOKEN` from the
//! exec's own environment (`repository::credential`). Until #13916 that token
//! existed only when the daemon's own process had one, which an App-only
//! worker never does: its credential is a GitHub App installation token
//! published into a `GH_CONFIG_DIR`, so every private clone fetch failed.
//!
//! [`ExecAuth::resolve`] closes that gap. When the process carries neither
//! `GH_TOKEN` nor `GITHUB_TOKEN` and the target repository is on GitHub, it
//! reads the installation token for the repository's OWNER (`gh auth token`
//! under that owner's App `GH_CONFIG_DIR`, through the one `gh` choke point)
//! and hands it to the exec. The value is set only on the `docker` client
//! child's environment and named in argv as a bare `--env GH_TOKEN`, so it
//! never appears in argv, on the host's disk, in a log or in captured output.
//! It is resolved per exec, never cached per container.
//!
//! What a job gets is the token already published, not a new one. The refresh
//! ticks renew that token early enough that it normally has at least
//! [`JOB_START_MIN_LIFE`] (45 minutes) left (#17932); when renewal fails or
//! runs late, a job still starts on whatever valid token is published.
//! [`ExecAuth::job_start_life`] logs what each job really started with.
//!
//! During a leased job the host renews it ([`super::job_token`], #17933). A
//! renewed token is the one that does rest in the container: in a `0600` file
//! on its tmpfs, for as long as the job runs.
use super::FORGE_ENV;
use crate::credential_preflight::renewal::JOB_START_MIN_LIFE;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The variable a resolved token is exported as.
pub(super) const TOKEN_ENV: &str = "GH_TOKEN";

/// Bound on the local `gh auth token` read (no network request is sent).
const TOKEN_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Which directory a lookup reads the owner's token from, in lookup order
/// (#14936). A name and a path, never a token value, so a refusal or the
/// `roles draw --explain` view can say which source was consulted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// The daemon's per-owner registry.
    Registry,
    /// The owner's App directory under the daemon's primary root.
    PrimaryOwner,
    /// The owner's App directory under this workspace.
    WorkspaceOwner,
    /// The primary root's own `.loom/gh-config`, for the root owner.
    PrimaryRoot,
    /// This workspace's own `.loom/gh-config`, for the root owner.
    WorkspaceRoot,
}

impl Source {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Registry => "the daemon's per-owner registry",
            Self::PrimaryOwner => "the owner's App directory under the primary root",
            Self::WorkspaceOwner => "the owner's App directory under this workspace",
            Self::PrimaryRoot => "the primary root's own App directory (root owner)",
            Self::WorkspaceRoot => "this workspace's own App directory (root owner)",
        }
    }
}

/// What one exec forwards: the forge variable names for argv, and the values
/// this host resolved itself, for the `docker` child's environment only.
///
/// Deliberately not `Debug`/`Clone`/`Serialize`: the value must not be
/// printable or copied into state by accident.
pub(super) struct ExecAuth {
    names: Vec<&'static str>,
    secret: Option<String>,
    /// The repository is on GitHub and neither the process environment nor
    /// the owner's published App directory yielded a token (#14433).
    github_unresolved: bool,
    /// A credential directory matched to this repository's owner exists but
    /// its token is provably expired, and no usable directory was chosen (#14435);
    /// a fresh directory chosen after an expired one is not expired.
    expired: bool,
    /// The directory `secret` was read from (#14936).
    chosen: Option<(PathBuf, Source)>,
    /// Every matched directory a sidecar proved expired (#14936).
    expired_dirs: Vec<(PathBuf, Source)>,
    /// The primary root the lookup consulted, and which source named it
    /// (#14936).
    primary: Option<PathBuf>,
    primary_source: &'static str,
    /// The owner of the GitHub repository the lookup was made for, lowercased;
    /// `None` when no lookup applied (a forwarded token, another forge).
    owner: Option<String>,
    /// The process environment carries its own GitHub token, which the exec
    /// forwards unread.
    ambient: bool,
}

impl ExecAuth {
    /// The credential for an exec acting on `repository` from `workspace`.
    pub(super) fn resolve(workspace: &Path, repository: &str) -> Self {
        Self::resolve_with_lookup(
            workspace,
            repository,
            &|name| std::env::var_os(name),
            &|dir| read_token(dir, None),
            crate::credential_preflight::primary_workspace_root().as_deref(),
            &crate::cli::common::primary_workspace_root_from_daemon,
        )
    }

    /// [`Self::resolve`] over an injected process environment and token
    /// reader (tests). The daemon's registered root is read from the
    /// process-global registry, exactly as production does.
    #[cfg(test)]
    pub(super) fn resolve_with(
        workspace: &Path,
        repository: &str,
        env: &dyn Fn(&str) -> Option<OsString>,
        read: &dyn Fn(&Path) -> Option<String>,
    ) -> Self {
        Self::resolve_with_root(
            workspace,
            repository,
            env,
            read,
            crate::credential_preflight::primary_workspace_root().as_deref(),
        )
    }

    /// [`Self::resolve_with`] with the registered primary root injected too,
    /// so a test can pin the pristine-dispatch state — no
    /// `LOOM_MACHINE_CHECKOUT` in the process env, the daemon's registered
    /// root the only source (#13965) — without touching the set-once global.
    #[cfg(test)]
    fn resolve_with_root(
        workspace: &Path,
        repository: &str,
        env: &dyn Fn(&str) -> Option<OsString>,
        read: &dyn Fn(&Path) -> Option<String>,
        registered: Option<&Path>,
    ) -> Self {
        Self::resolve_with_lookup(workspace, repository, env, read, registered, &|| None)
    }

    /// [`Self::resolve_with_root`] with the daemon lookup injected too
    /// (#14534). `daemon_root` runs only when neither the process env nor the
    /// registered root names a primary root, i.e. in a CLI process launched
    /// outside the daemon's unit, and only for a GitHub repository that still
    /// needs a token.
    fn resolve_with_lookup(
        workspace: &Path,
        repository: &str,
        env: &dyn Fn(&str) -> Option<OsString>,
        read: &dyn Fn(&Path) -> Option<String>,
        registered: Option<&Path>,
        daemon_root: &dyn Fn() -> Option<PathBuf>,
    ) -> Self {
        let mut names: Vec<&'static str> = FORGE_ENV
            .iter()
            .copied()
            .filter(|name| env(name).is_some())
            .collect();
        let has_token = ["GH_TOKEN", "GITHUB_TOKEN"]
            .iter()
            .any(|name| env(name).is_some_and(|v| !v.is_empty()));
        if has_token {
            return Self {
                ambient: true,
                ..Self::forwarded(names)
            };
        }
        let gh_host = env("GH_HOST")
            .and_then(|v| v.into_string().ok())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "github.com".into());
        let Some(slug) = github_slug(repository, &gh_host) else {
            return Self::forwarded(names);
        };
        // No directory proven to hold THIS owner's installation token: read
        // nothing. The process `GH_CONFIG_DIR` is the workspace-root owner's
        // credential on a daemon host, and handing it to another owner's
        // repository would forward the wrong installation's token.
        let (primary, primary_source) = primary_root(env, registered, daemon_root);
        let choice =
            config_dir_for(workspace, primary.as_deref(), &slug, &gh_host, read, SystemTime::now());
        let secret = choice.token;
        if secret.is_some() && !names.contains(&TOKEN_ENV) {
            names.push(TOKEN_ENV);
        }
        let owner = crate::credential_preflight::owner_of_nwo(&slug).to_ascii_lowercase();
        Self {
            github_unresolved: secret.is_none(),
            expired: choice.dir.is_none() && !choice.expired.is_empty(),
            secret,
            chosen: choice.dir,
            expired_dirs: choice.expired,
            primary,
            primary_source,
            owner: Some(owner),
            ambient: false,
            names,
        }
    }

    /// An exec that forwards only what the process already carries: a token
    /// in the environment, or a repository no GitHub lookup applies to.
    fn forwarded(names: Vec<&'static str>) -> Self {
        Self {
            names,
            secret: None,
            github_unresolved: false,
            expired: false,
            chosen: None,
            expired_dirs: Vec::new(),
            primary: None,
            primary_source: NO_PRIMARY_ROOT,
            owner: None,
            ambient: false,
        }
    }

    /// The login for this job's captured token. A rotation may have changed
    /// the directory since resolution. Only a sidecar bound to these exact
    /// bytes can identify the mint for the roster lookup.
    pub(super) fn writer_login(&self, roster: &crate::forge_identity::Roster) -> Option<String> {
        let token = self.secret.as_deref()?;
        let (dir, _) = self.chosen.as_ref()?;
        let side = crate::forge_identity::sidecar::read_sidecar_for_token(dir, token)?;
        roster_writer_slug(roster, self.owner.as_deref()?, &side)
    }

    /// The resolved token as a renewable writer (#17933): `None` unless its
    /// sidecar binds these exact bytes to a writer App of the owner the lookup
    /// was made for, with a readable expiry.
    pub(super) fn writer(&self) -> Option<super::job_token::Writer> {
        let token = self.secret.clone()?;
        let owner = self.owner.clone()?;
        let (dir, _) = self.chosen.as_ref()?;
        let side = crate::forge_identity::sidecar::read_sidecar_for_token(dir, &token)?;
        if side.role != crate::forge_identity::SidecarRole::Writer
            || !side
                .owner
                .is_some_and(|published| published.eq_ignore_ascii_case(&owner))
        {
            return None;
        }
        let expires = chrono::DateTime::parse_from_rfc3339(&side.expires_at).ok()?;
        Some(super::job_token::Writer {
            token,
            owner,
            app_id: side.app_id,
            expires: expires.with_timezone(&chrono::Utc).into(),
        })
    }

    /// One log line with the remaining life, in whole minutes, of the token
    /// this job starts with (#17932); `None` when this host resolved none and
    /// forwards none. A token from the environment has no known expiry.
    /// Never the token, and "unknown" unless a sidecar bound to these exact
    /// bytes states the expiry.
    pub(super) fn job_start_life(&self, now: SystemTime) -> Option<String> {
        if self.ambient {
            return Some(
                "GitHub token forwarded from the environment at job start: \
                 an unknown remaining life"
                    .to_owned(),
            );
        }
        let token = self.secret.as_deref()?;
        let owner = self.owner.as_deref().unwrap_or("?");
        let left = self
            .chosen
            .as_ref()
            .and_then(|(dir, _)| crate::forge_identity::sidecar::read_sidecar_for_token(dir, token))
            .and_then(|side| life_left(&side, now));
        let life = match left {
            None => "an unknown remaining life".to_owned(),
            Some(left) => {
                let below = if left < JOB_START_MIN_LIFE {
                    format!(
                        ", below the {} min target: its renewal failed or is late",
                        JOB_START_MIN_LIFE.as_secs() / 60
                    )
                } else {
                    String::new()
                };
                format!("{} min left{below}", left.as_secs() / 60)
            }
        };
        Some(format!("GitHub token for {owner} at job start: {life}"))
    }

    /// `true` when this owner's only published credential is provably
    /// expired: the exec would carry a dead token (or none), so the caller
    /// should refuse before it claims anything (#14435).
    pub(super) fn expired(&self) -> bool {
        self.expired
    }

    /// Why preparing a seat for `repository` must stop BEFORE its lease, or
    /// `None` when this credential state admits the job (#14435, #14936).
    ///
    /// A job that needs the writer is refused on a missing credential too:
    /// before #14936 only a provably expired one stopped here, so a GitHub
    /// job with no published writer at all took the lease, began its job and
    /// only then failed on a credential-less `git fetch` — leaving a seat to
    /// recover. A job with no push of its own keeps the earlier rule. The two
    /// refusals are worded apart so the operator can tell an unpublished
    /// writer from one the refresh has not renewed.
    pub(super) fn refusal(
        &self,
        repository: &str,
        need: super::dispatch::ForgeNeed,
    ) -> Option<String> {
        if self.expired {
            return Some(format!(
                "private workspace forge credential for {repository} is expired and no fresher \
                 one is published; the credential refresh has not renewed it"
            ));
        }
        if need == super::dispatch::ForgeNeed::Writer && self.github_unresolved {
            return Some(format!(
                "no GitHub write credential for {repository}: no writer was published for the \
                 repository owner and no GH_TOKEN is in the environment; the seat was not leased"
            ));
        }
        None
    }

    /// The variable names to pass as bare `--env NAME` arguments.
    pub(super) fn names(&self) -> &[&'static str] {
        &self.names
    }

    /// The values to set on the `docker` client child (never argv).
    pub(super) fn child_env(&self) -> Vec<(String, String)> {
        self.secret
            .iter()
            .map(|value| (TOKEN_ENV.to_owned(), value.clone()))
            .collect()
    }

    /// `true` when this host resolved a token for the exec itself.
    #[cfg(test)]
    pub(super) fn resolved(&self) -> bool {
        self.secret.is_some()
    }

    /// `true` for a GitHub repository with no write credential at all: no
    /// `GH_TOKEN`/`GITHUB_TOKEN` in the process and no installation token read
    /// from the owner's published App directory. A non-GitHub forge is never
    /// unresolved here (it keeps its own `GITEA_TOKEN` path), and neither is a
    /// process that carries a token (#14433).
    pub(super) fn github_token_missing(&self) -> bool {
        self.github_unresolved
    }
}

/// Carry the writer login an exec proved ([`ExecAuth::writer_login`]) into its
/// launch, against the roster at `root`: the variable's name, for argv as a
/// bare `--env NAME`, and its value, for the `docker` child alone. `None`
/// when nothing was proved, and then nothing is passed (#17921).
pub(super) fn writer_login_env(auth: &ExecAuth, root: &Path) -> Option<(&'static str, String)> {
    let slug = auth.writer_login(&crate::forge_identity::resolve_paired(root))?;
    Some((super::DISPATCHED_WRITER_SLUG, slug))
}

/// Resolve a verified mint to its configured writer slug for this owner.
fn roster_writer_slug(
    roster: &crate::forge_identity::Roster,
    owner: &str,
    side: &crate::forge_identity::Sidecar,
) -> Option<String> {
    if side.role != crate::forge_identity::SidecarRole::Writer
        || !side
            .owner
            .as_deref()
            .is_some_and(|o| o.eq_ignore_ascii_case(owner))
    {
        return None;
    }
    let writer = crate::forge_identity::writer_for_owner(roster, owner)?;
    (writer.app_id == side.app_id)
        .then(|| writer.slug.clone())
        .flatten()
}

/// The seat writer state of one workspace for one repository, in non-secret
/// terms (#14936): what `roles draw --explain` shows. Paths, sources, a
/// publish time and a sidecar expiry — never a token value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriterView {
    /// The repository a seat of this workspace acts on. `None` when the
    /// workspace's origin cannot be read, so no seat can be selected at all.
    pub repository: Option<String>,
    /// That repository's GitHub owner, when it is on the GitHub host.
    pub owner: Option<String>,
    /// The primary root a seat's lookup consults, and which source named it
    /// (`NO_PRIMARY_ROOT` when nothing does).
    pub primary_root: Option<PathBuf>,
    pub primary_root_source: &'static str,
    pub state: WriterState,
}

/// What a lookup found for the repository's owner (#14936).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriterState {
    /// The process environment already carries a token; its age is not
    /// measurable here.
    Ambient,
    /// Not a repository on the GitHub host: no writer is looked for.
    NotGithub,
    /// The workspace's origin could not be read.
    Unresolved,
    /// A matched directory yielded a token. `credential` is `None` only if
    /// the directory vanished between the read and the report.
    Published {
        dir: PathBuf,
        source: Source,
        credential: Option<crate::credential_preflight::PublishedCredential>,
    },
    /// A directory matched the owner but `gh auth token` yielded nothing
    /// from it: published, and still no writer for the seat.
    Unreadable {
        dir: PathBuf,
        source: Source,
        credential: Option<crate::credential_preflight::PublishedCredential>,
    },
    /// A matched directory's sidecar proves its token expired, and no token
    /// was read from any fresher one — the state a launch refuses as
    /// expired. Each directory carries its own credential, `None` only if
    /// `hosts.yml` vanished between the lookup and the report.
    Expired {
        passed_over:
            Vec<(PathBuf, Source, Option<crate::credential_preflight::PublishedCredential>)>,
    },
    /// No directory matched the owner: no writer was published for it.
    None,
}

type CredentialRef<'a> = Option<&'a crate::credential_preflight::PublishedCredential>;

impl WriterState {
    /// The stable name the JSON form carries.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Ambient => "ambient",
            Self::NotGithub => "not-github",
            Self::Unresolved => "unresolved",
            Self::Published { .. } => "published",
            Self::Unreadable { .. } => "unreadable",
            Self::Expired { .. } => "expired",
            Self::None => "missing",
        }
    }

    fn located(&self) -> Option<(&Path, Source, CredentialRef<'_>)> {
        let (dir, source, credential) = match self {
            Self::Published {
                dir,
                source,
                credential,
            }
            | Self::Unreadable {
                dir,
                source,
                credential,
            } => (dir, *source, credential.as_ref()),
            _ => return None,
        };
        Some((dir.as_path(), source, credential))
    }
}

impl WriterView {
    /// Whether a seat preparation for a job that needs the writer would be
    /// admitted: the same answer [`ExecAuth::refusal`] gives that launch.
    pub(crate) fn admitted(&self) -> bool {
        matches!(
            self.state,
            WriterState::Ambient | WriterState::NotGithub | WriterState::Published { .. }
        )
    }

    /// One line for the text view.
    pub(crate) fn describe(&self) -> String {
        let repository = self.repository.as_deref().unwrap_or("the repository");
        let owner = self.owner.as_deref().unwrap_or("?");
        let subject = match &self.owner {
            Some(owner) => format!(" for {repository} (owner {owner})"),
            None if self.repository.is_some() => format!(" for {repository}"),
            None => String::new(),
        };
        let state = match &self.state {
            WriterState::Ambient => {
                "a token is already in this process environment; its age is not measurable here"
                    .to_owned()
            }
            WriterState::NotGithub => "not on the GitHub host; no writer is looked for".to_owned(),
            WriterState::Unresolved => {
                "the workspace origin cannot be read; there is no repository to find a writer for"
                    .to_owned()
            }
            WriterState::Published { .. } | WriterState::Unreadable { .. } => {
                let (dir, source, credential) = self.state.located().expect("a located state");
                let read = if matches!(self.state, WriterState::Published { .. }) {
                    ""
                } else {
                    ", but no token could be read from it"
                };
                format!(
                    "published in {} ({}), {}{read}",
                    dir.display(),
                    source.as_str(),
                    credential
                        .map_or_else(|| "age and expiry unknown".to_owned(), |c| c.describe())
                )
            }
            WriterState::Expired { passed_over } => {
                let named: Vec<String> = passed_over
                    .iter()
                    .map(|(dir, _, _)| dir.display().to_string())
                    .collect();
                format!(
                    "every published writer is expired ({}); no fresher one was found",
                    named.join(", ")
                )
            }
            WriterState::None if self.primary_root.is_some() => format!(
                "no writer was published for owner {owner} under the primary root or this \
                 workspace, and no GH_TOKEN is in this process"
            ),
            WriterState::None => format!(
                "no writer was published for owner {owner} under this workspace, and no GH_TOKEN \
                 is in this process"
            ),
        };
        let root = self.primary_root.as_ref().map_or_else(String::new, |root| {
            format!("; primary root {} (from {})", root.display(), self.primary_root_source)
        });
        format!("writer{subject}: {state}{root}")
    }

    /// The JSON object the `--json` form carries.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        let located = self.state.located();
        let mut object = json!({
            "repository": self.repository,
            "owner": self.owner,
            "primaryRoot": self.primary_root,
            "primaryRootSource": self.primary_root_source,
            "state": self.state.name(),
            "admitted": self.admitted(),
            "detail": self.describe(),
        });
        if let Some((dir, source, credential)) = located {
            object["dir"] = json!(dir.display().to_string());
            object["source"] = json!(source.as_str());
            object["credential"] = credential.map_or(serde_json::Value::Null, credential_json);
        }
        if let WriterState::Expired { passed_over } = &self.state {
            object["passedOver"] = json!(passed_over
                .iter()
                .map(|(dir, source, credential)| json!({
                    "dir": dir.display().to_string(),
                    "source": source.as_str(),
                    "credential": credential.as_ref().map_or(serde_json::Value::Null, credential_json),
                }))
                .collect::<Vec<_>>());
        }
        object
    }
}

/// The measurable facts of one published credential, each `null` when it
/// cannot be measured (#14936).
fn credential_json(
    credential: &crate::credential_preflight::PublishedCredential,
) -> serde_json::Value {
    use crate::credential_preflight::CredentialLife;
    use serde_json::json;
    json!({
        "ageSeconds": credential.age.map(|age| age.as_secs()),
        "lifetime": match credential.life {
            CredentialLife::Live { remaining } => json!({"remainingSeconds": remaining.as_secs()}),
            CredentialLife::Expired { since } => json!({"expiredSecondsAgo": since.as_secs()}),
            CredentialLife::Unknown => serde_json::Value::Null,
        },
    })
}

/// The writer state of `workspace` for `repository` (#14936), by the same
/// lookup a seat preparation runs — so the view cannot say a launch is
/// admitted where the launch would refuse, or the reverse.
#[allow(clippy::too_many_arguments)]
pub(crate) fn writer_view(
    workspace: &Path,
    repository: Option<&str>,
    env: &dyn Fn(&str) -> Option<OsString>,
    read: &dyn Fn(&Path) -> Option<String>,
    registered: Option<&Path>,
    daemon_root: &dyn Fn() -> Option<PathBuf>,
    now: SystemTime,
) -> WriterView {
    use crate::credential_preflight as creds;
    let gh_host = env("GH_HOST")
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "github.com".into());
    let slug = repository.and_then(|r| github_slug(r, &gh_host));
    let owner = slug
        .as_deref()
        .map(|slug| creds::owner_of_nwo(slug).to_owned());
    let ambient = ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .any(|name| env(name).is_some_and(|v| !v.is_empty()));
    if repository.is_none() {
        return WriterView {
            repository: None,
            owner: None,
            primary_root: None,
            primary_root_source: NO_PRIMARY_ROOT,
            state: WriterState::Unresolved,
        };
    }
    if ambient || slug.is_none() {
        // Nothing is looked up, exactly as a launch looks nothing up here;
        // so no daemon is asked for a root either.
        let (primary_root, primary_root_source) =
            match env("LOOM_MACHINE_CHECKOUT").filter(|v| !v.is_empty()) {
                Some(root) => (Some(PathBuf::from(root)), "LOOM_MACHINE_CHECKOUT"),
                None => (
                    registered.map(Path::to_path_buf),
                    registered.map_or(NO_PRIMARY_ROOT, |_| "the daemon's registered root"),
                ),
            };
        return WriterView {
            repository: repository.map(str::to_owned),
            owner,
            primary_root,
            primary_root_source,
            state: if ambient {
                WriterState::Ambient
            } else {
                WriterState::NotGithub
            },
        };
    }
    let auth = ExecAuth::resolve_with_lookup(
        workspace,
        repository.unwrap_or_default(),
        env,
        read,
        registered,
        daemon_root,
    );
    let state = if auth.expired {
        WriterState::Expired {
            passed_over: auth
                .expired_dirs
                .iter()
                .map(|(dir, source)| (dir.clone(), *source, creds::published_credential(dir, now)))
                .collect(),
        }
    } else if let Some((dir, source)) = &auth.chosen {
        let credential = creds::published_credential(dir, now);
        if auth.secret.is_some() {
            WriterState::Published {
                dir: dir.clone(),
                source: *source,
                credential,
            }
        } else {
            WriterState::Unreadable {
                dir: dir.clone(),
                source: *source,
                credential,
            }
        }
    } else {
        WriterState::None
    };
    WriterView {
        repository: repository.map(str::to_owned),
        owner,
        primary_root: auth.primary.clone(),
        primary_root_source: auth.primary_source,
        state,
    }
}

#[cfg(test)]
pub(super) fn publish_test_writer(dir: &Path, app_id: &str, token: &str) {
    let outcome = crate::credential_preflight::GithubAppOutcome::Minted {
        app_id: app_id.to_owned(),
        token: token.to_owned(),
        installation_id: "2".into(),
        expires_at: "2999-01-01T00:00:00Z".into(),
    };
    crate::credential_preflight::publish_outcome(dir, &outcome, "acme/widget")
        .expect("publish test writer");
}

/// A workspace whose `.loom/gh-config-by-owner/<owner>` holds a published
/// `hosts.yml`, so [`ExecAuth::resolve_with`] has a directory matched to
/// `owner` (tests).
#[cfg(test)]
pub(super) fn published_owner_workspace(owner: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(ws.path(), owner);
    std::fs::create_dir_all(&dir).expect("owner dir");
    std::fs::write(dir.join("hosts.yml"), "github.com: {}\n").expect("hosts.yml");
    ws
}

/// Pins the fixture publication time used to select between owner directories.
#[cfg(test)]
pub(super) fn stamp_hosts_yml(dir: &Path, at: SystemTime) {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("hosts.yml"))
        .expect("open fixture hosts.yml");
    file.set_modified(at).expect("stamp fixture hosts.yml");
}

/// The `owner/repo` of a GitHub repository URL, or `None` for any other forge
/// (a Gitea under a sub-path, a different host) or a non-HTTPS remote: the
/// shared parser, behind this module's HTTPS-only contract.
pub(super) fn github_slug(repository: &str, gh_host: &str) -> Option<String> {
    if !crate::forge_slug::is_https_url(repository) {
        return None;
    }
    crate::forge_slug::github_slug_from_url(repository, gh_host)
}

/// The daemon's primary workspace root, where the refresh tick publishes every
/// owner's App directory: `LOOM_MACHINE_CHECKOUT` when the process carries it,
/// else the root the daemon process registered at startup. A pristine
/// `fleet add-worker` unit does NOT set the variable — it renders only `PATH`
/// and `LOOM_DAEMON_SUPERVISOR` (`unit_env_tests::STRUCTURAL`) — so a
/// short-lived `session-exec host` sees it only because the daemon pins its
/// registered root into every dispatched child's environment
/// (`launch_env::apply_launch_env`, #13965). A unit re-rendered by
/// `loom-daemon-start.sh` in machine mode carries the same value directly
/// (#13937), as does any operator export. A CLI process launched from an
/// operator shell has none of these, so as a last resort it asks the running
/// daemon for the root it registered (#14534); an explicit root always wins.
/// The label names which of the three answered (#14936), so a view can say
/// where a lookup looked.
fn primary_root(
    env: &dyn Fn(&str) -> Option<OsString>,
    registered: Option<&Path>,
    daemon_root: &dyn Fn() -> Option<PathBuf>,
) -> (Option<PathBuf>, &'static str) {
    if let Some(root) = env("LOOM_MACHINE_CHECKOUT").filter(|v| !v.is_empty()) {
        return (Some(PathBuf::from(root)), "LOOM_MACHINE_CHECKOUT");
    }
    if let Some(root) = registered {
        return (Some(root.to_path_buf()), "the daemon's registered root");
    }
    (daemon_root(), "the running daemon's answer")
}

/// No primary root is known to this process: nothing names one.
pub(crate) const NO_PRIMARY_ROOT: &str = "none";

/// The `GH_CONFIG_DIR` proven to hold the installation token for `slug`'s
/// owner: the daemon's per-owner registry, else the owner's App directory
/// under the daemon's `primary` root's (then this workspace's) `.loom/`, else,
/// when the owner IS that root's own owner (read from an `origin` on the same
/// GitHub host), the root's `.loom/gh-config` — the root owner is
/// deliberately absent from `gh-config-by-owner`. `None` when no directory is
/// matched to the owner. There is deliberately no process-`GH_CONFIG_DIR`
/// fallback: on a daemon host that is the root owner's credential.
///
/// Of the two published owner dirs — the primary root's and the workspace's
/// own — the copy whose `hosts.yml` was written last wins, and the primary
/// root breaks ties: the daemon's refresh tick keeps the primary root's fresh,
/// while a managed repository's `.loom/gh-config-by-owner/<owner>` is
/// published once and never refreshed, so the pre-#13963 workspace-first order
/// handed the exec an expired installation token (`HTTP 401`) whenever the
/// process had no daemon registry to consult — every `session-exec host` and
/// hand-run `accounts session job`. A flat primary-first order repeats the
/// same failure in reverse for a hand-refreshed workspace whose own copy is
/// newer, so #13933 picks the newest write instead of a fixed winner.
///
/// The root-owner step is what a hand-run `accounts session job` from an SSH
/// shell needs: that shell has no `GH_CONFIG_DIR`, and the daemon's own
/// registry is not in its process.
///
/// A candidate whose `identity.json` proves its token expired is skipped, not
/// returned (#14435): on a daemon whose workspace root is itself the repository
/// owner, `gh-config-by-owner/<owner>/hosts.yml` is a leftover that nothing
/// refreshes (the reader pool's `<app-id>/` subdirectories keep the directory
/// itself looking live), while the live writer token sits in `.loom/gh-config`.
/// Returning the leftover first handed every exec for that owner a dead token.
///
/// A leftover that is merely short-lived must not win either (#17932): a later
/// candidate is chosen over the first readable one when its token was read and
/// its sidecar, bound to those bytes, proves [`JOB_START_MIN_LIFE`]. With
/// none, the first readable one stays. What a sidecar merely advertises never
/// displaces a token already read.
fn config_dir_for(
    workspace: &Path,
    primary: Option<&Path>,
    slug: &str,
    gh_host: &str,
    read: &dyn Fn(&Path) -> Option<String>,
    now: SystemTime,
) -> DirChoice {
    use crate::credential_preflight as creds;
    let owner = creds::owner_of_nwo(slug);
    let published = |root: &Path| {
        let dir = creds::github_app_gh_config_dir_for_owner(root, owner);
        dir.join("hosts.yml").is_file().then_some(dir)
    };
    let root_owned = |root: &Path| {
        let dir = creds::github_app_gh_config_dir(root);
        if !dir.join("hosts.yml").is_file() {
            return None;
        }
        root_github_owner(root, gh_host)?
            .eq_ignore_ascii_case(owner)
            .then_some(dir)
    };
    // Of the two published owner dirs, the copy whose `hosts.yml` was written
    // last is tried first and the primary root wins a tie (#13933).
    let mut owner_dirs: Vec<(Source, PathBuf)> = Vec::new();
    if let Some(dir) = primary.and_then(published) {
        owner_dirs.push((Source::PrimaryOwner, dir));
    }
    if let Some(dir) = published(workspace) {
        owner_dirs.push((Source::WorkspaceOwner, dir));
    }
    // Stable sort, newest first: the primary (pushed first) keeps a tie.
    owner_dirs.sort_by_key(|(_, dir)| std::cmp::Reverse(hosts_yml_mtime(dir)));
    let candidates = creds::gh_config_dir_for_owner_slug(slug)
        .filter(|dir| dir.join("hosts.yml").is_file())
        .map(|dir| (Source::Registry, dir))
        .into_iter()
        .chain(owner_dirs)
        .chain(
            primary
                .and_then(root_owned)
                .map(|d| (Source::PrimaryRoot, d)),
        )
        .chain(root_owned(workspace).map(|d| (Source::WorkspaceRoot, d)));
    // The first readable candidate whose token is not provably dead wins,
    // unless a later one is proven to live long enough. A directory
    // that is merely present is NOT enough (#14435): `gh-config-by-owner/
    // <owner>/hosts.yml` outlives its token whenever nothing refreshes it
    // (the workspace-root owner's live token is in `.loom/gh-config`), and
    // `gh auth token` hands back an expired value without complaint.
    let mut choice = DirChoice {
        dir: None,
        token: None,
        expired: Vec::new(),
    };
    for (source, dir) in candidates {
        let advertised = crate::forge_identity::read_sidecar(&dir).and_then(|s| life_left(&s, now));
        if advertised.is_some_and(|left| left < crate::forge_identity::READER_MIN_REMAINING) {
            choice.expired.push((dir, source));
            continue;
        }
        // Not worth a read: it could not displace the token already read.
        if choice.token.is_some() && advertised.is_none_or(|left| left < JOB_START_MIN_LIFE) {
            continue;
        }
        let Some(token) = read(&dir) else {
            // Named in the refusal if nothing else is readable (#14936).
            choice.dir.get_or_insert((dir, source));
            continue;
        };
        let lasts = crate::forge_identity::sidecar::read_sidecar_for_token(&dir, &token)
            .and_then(|side| life_left(&side, now))
            .is_some_and(|left| left >= JOB_START_MIN_LIFE);
        if lasts || choice.token.is_none() {
            choice.dir = Some((dir, source));
            choice.token = Some(token);
        }
        if lasts {
            break;
        }
    }
    choice
}

/// Which credential directory an exec reads and the token it yielded, and
/// which matched ones were passed over because their token is dead (#14936
/// names both by source). A `dir` with no `token` matched but was unreadable.
/// Not `Debug`, like [`ExecAuth`].
struct DirChoice {
    dir: Option<(PathBuf, Source)>,
    token: Option<String>,
    expired: Vec<(PathBuf, Source)>,
}

/// The life left in the token `side` describes, zero once past; `None` when
/// its expiry cannot be read: unknown, not expired.
fn life_left(side: &crate::forge_identity::Sidecar, now: SystemTime) -> Option<Duration> {
    let exp = chrono::DateTime::parse_from_rfc3339(&side.expires_at).ok()?;
    let exp: SystemTime = exp.with_timezone(&chrono::Utc).into();
    Some(exp.duration_since(now).unwrap_or_default())
}

/// `hosts.yml`'s mtime under a published owner dir. A metadata error reads as
/// the oldest instant, so a dir whose mtime cannot be read loses to any
/// readable one.
fn hosts_yml_mtime(dir: &Path) -> SystemTime {
    std::fs::metadata(dir.join("hosts.yml"))
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The owner of `root`'s `origin`, only when that remote is on `gh_host`
/// (HTTPS, `ssh://` or scp-style `git@host:owner/repo`). A root cloned from
/// any other forge owns no GitHub installation, whatever its owner is named.
fn root_github_owner(root: &Path, gh_host: &str) -> Option<String> {
    let url = crate::forge_cmd::get_remote_url(root)?;
    remote_github_owner(url.trim(), gh_host)
}

fn remote_github_owner(url: &str, gh_host: &str) -> Option<String> {
    crate::forge_slug::github_slug_from_url(url, gh_host)
        .map(|slug| crate::credential_preflight::owner_of_nwo(&slug).to_owned())
}

/// `gh auth token` under `dir`, through the `gh` choke point. stdout is held
/// privately and returned only when it is a single printable token; it is
/// never logged, and a failure says nothing about its content.
pub(super) fn read_token(dir: &Path, program: Option<&Path>) -> Option<String> {
    use crate::gh_invocation::{AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation};
    use crate::proc_exec::Completion;
    let mut invocation = GhInvocation::new(
        Operation::new("auth.token"),
        AccessIntent::Read,
        GhTarget::None,
        TOKEN_READ_TIMEOUT,
    )
    .args(["auth", "token"])
    .gh_config_dir(Some(dir))
    // A local answer about THIS credential: never routed to a reader App.
    .writer_identity();
    if let Some(program) = program {
        invocation = invocation.program(program);
    }
    let output = match invocation.execute() {
        Ok(GhCompletion::Captured(Completion::Exited(output))) if output.status.success() => output,
        _ => {
            log::warn!(
                "private workspace: no GitHub App token could be read for this exec; \
                 the worker's forge access will fail"
            );
            return None;
        }
    };
    let token = String::from_utf8(output.stdout).ok()?;
    let token = token.trim();
    (!token.is_empty() && !token.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then(|| token.to_owned())
}

/// A mirror fetch's proved reader (#14716): the exact canonical route and
/// the exact credential one [`read_authority::ReadProof`] verified.
///
/// There is no ambient fallback BY CONSTRUCTION — a `ProvedReader` exists
/// only when a proof supplied the credential — and the fetch environment
/// disables every ambient source: credential helpers are cleared, URL
/// rewriting and system/global config are not read, and HTTP redirects are
/// refused, so the fetch cannot drift to another origin or credential. The
/// credential travels as a git config value in the CHILD'S ENVIRONMENT
/// (`GIT_CONFIG_*`, git ≥ 2.31), never in argv, never in a log.
///
/// Legacy private clones and seat writer selection keep
/// [`ExecAuth::resolve`] untouched: an unproved route never constructs one
/// of these and stays on the legacy path.
pub(super) struct ProvedReader {
    url: String,
    /// The full `Authorization` header value. Private on purpose: never
    /// argv, never logged, never serialized.
    header: String,
}

impl ProvedReader {
    /// The reader for `proof` fetching from the registered canonical `url`.
    /// `None` unless `url` names the exact repository the proof verified on
    /// the same forge base — a proof for another origin or another
    /// repository cannot authorize this fetch, and the caller stays on the
    /// legacy path.
    pub(super) fn new(proof: &super::read_authority::ReadProof, url: &str) -> Option<Self> {
        let base = super::read_authority::ForgeBase::of_repository_url(url)?;
        (proof.grant().identity.base == base && super::same_repository(proof.origin(), url)).then(
            || Self {
                url: url.to_owned(),
                header: auth_header(proof),
            },
        )
    }

    /// The credential-free canonical URL the fetch must use.
    pub(super) fn url(&self) -> &str {
        &self.url
    }

    /// Environment for the `git fetch` child: the proved credential rides
    /// as an `http.extraHeader` config value in the environment, and every
    /// ambient credential source is disabled (#14716).
    pub(super) fn fetch_env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
            ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
            ("GIT_CONFIG_GLOBAL".to_owned(), "/dev/null".to_owned()),
            ("GIT_CONFIG_COUNT".to_owned(), "3".to_owned()),
            ("GIT_CONFIG_KEY_0".to_owned(), "credential.helper".to_owned()),
            ("GIT_CONFIG_VALUE_0".to_owned(), String::new()),
            ("GIT_CONFIG_KEY_1".to_owned(), "http.followRedirects".to_owned()),
            ("GIT_CONFIG_VALUE_1".to_owned(), "false".to_owned()),
            ("GIT_CONFIG_KEY_2".to_owned(), "http.extraHeader".to_owned()),
        ];
        env.push(("GIT_CONFIG_VALUE_2".to_owned(), self.header.clone()));
        env
    }
}

/// The Authorization header a proved fetch carries: HTTP Basic for git's
/// smart protocol, the username carrying the credential per provider
/// convention (GitHub: `x-access-token:<token>`; Gitea: `<token>:`).
fn auth_header(proof: &super::read_authority::ReadProof) -> String {
    use base64::Engine as _;
    let pair = match proof.grant().identity.provider {
        super::read_authority::Provider::GitHub => {
            format!("x-access-token:{}", proof.credential().value())
        }
        super::read_authority::Provider::Gitea => format!("{}:", proof.credential().value()),
    };
    format!(
        "Authorization: Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::collections::HashMap;

    const SECRET: &str = "ghs_0123456789abcdefTESTONLY";

    /// Explicit mtimes for the precedence tests: pinned so the freshest-wins
    /// selection never leans on write order or filesystem stamp granularity.
    fn t0() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }
    fn t1() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_060)
    }

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).map(OsString::from)
    }

    #[test]
    fn an_app_only_host_resolves_a_token_for_the_child_and_names_it_bare() {
        let ws = published_owner_workspace("acme");
        let env = env_of(&[]);
        let auth =
            ExecAuth::resolve_with(ws.path(), "https://github.com/acme/widget", &env, &|_| {
                Some(SECRET.into())
            });
        assert!(auth.resolved());
        assert_eq!(auth.names(), &["GH_TOKEN"]);
        assert_eq!(auth.child_env(), vec![("GH_TOKEN".into(), SECRET.into())]);
    }

    /// #14433: a GitHub repository is "missing" its write token only when the
    /// process has none AND no owner App directory yields one; a published
    /// directory (the operator-shell root fallback), a process token and a
    /// non-GitHub forge are all not missing.
    #[test]
    fn github_token_missing_only_when_no_route_yields_a_credential() {
        let repo = "https://github.com/acme/widget";
        let empty = tempfile::tempdir().unwrap();
        let none = env_of(&[]);
        let unread = |_: &Path| -> Option<String> { None };
        let auth = ExecAuth::resolve_with_root(empty.path(), repo, &none, &unread, None);
        assert!(auth.github_token_missing());
        assert!(auth.names().is_empty() && auth.child_env().is_empty());

        // The owner's App dir is published under the daemon root, and the
        // process (an operator shell) has no env token and no registry.
        let root = published_owner_workspace("acme");
        let read = |_: &Path| Some(SECRET.to_owned());
        let auth = ExecAuth::resolve_with_root(empty.path(), repo, &none, &read, Some(root.path()));
        assert!(!auth.github_token_missing());
        assert!(auth.resolved());

        // Published, but the token read yields nothing: still missing.
        let auth =
            ExecAuth::resolve_with_root(empty.path(), repo, &none, &unread, Some(root.path()));
        assert!(auth.github_token_missing());

        let with_env = env_of(&[("GITHUB_TOKEN", "from-process")]);
        let auth = ExecAuth::resolve_with_root(empty.path(), repo, &with_env, &unread, None);
        assert!(!auth.github_token_missing());

        let gitea = ExecAuth::resolve_with_root(
            empty.path(),
            "https://forge.example/acme/widget",
            &none,
            &unread,
            None,
        );
        assert!(!gitea.github_token_missing());
    }

    #[test]
    fn a_token_already_in_the_process_env_adds_nothing() {
        let ws = tempfile::tempdir().unwrap();
        for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
            let env = env_of(&[(var, "from-process")]);
            let read = |_: &Path| -> Option<String> {
                panic!("must not read a token when the process has one")
            };
            let auth =
                ExecAuth::resolve_with(ws.path(), "https://github.com/acme/widget", &env, &read);
            assert!(!auth.resolved());
            assert_eq!(auth.names(), &[var]);
            assert!(auth.child_env().is_empty());
        }
    }

    #[test]
    fn a_non_github_forge_never_reads_a_github_token() {
        let ws = tempfile::tempdir().unwrap();
        let env = env_of(&[("GITEA_TOKEN", "x")]);
        let read = |_: &Path| -> Option<String> { panic!("not a GitHub repository") };
        let auth = ExecAuth::resolve_with(ws.path(), "https://forge.example/o/r", &env, &read);
        assert!(!auth.resolved());
        assert_eq!(auth.names(), &["GITEA_TOKEN"]);
    }

    #[test]
    fn the_owner_app_dir_is_read_and_an_unmatched_owner_reads_nothing() {
        let ws = tempfile::tempdir().unwrap();
        let owner_dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(
            ws.path(),
            "acme-unregistered-13916",
        );
        std::fs::create_dir_all(&owner_dir).unwrap();
        std::fs::write(owner_dir.join("hosts.yml"), "github.com: {}\n").unwrap();
        let env = env_of(&[("GH_CONFIG_DIR", "/process/gh")]);
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        ExecAuth::resolve_with(
            ws.path(),
            "https://github.com/acme-unregistered-13916/widget.git",
            &env,
            &read,
        );
        assert_eq!(seen.borrow().as_deref(), Some(owner_dir.as_path()));
        // No directory matched to this owner: nothing is read, nothing is
        // forwarded. The process `GH_CONFIG_DIR` (the root owner's credential
        // on a daemon host) is never a fallback.
        let never = |_: &Path| -> Option<String> { panic!("read a token for an unmatched owner") };
        let auth = ExecAuth::resolve_with(
            ws.path(),
            "https://github.com/other-unregistered-13916/widget",
            &env,
            &never,
        );
        assert!(!auth.resolved());
        assert!(auth.names().is_empty());
        assert!(auth.child_env().is_empty());
    }

    /// The workspace-root owner has no `gh-config-by-owner` entry: its token
    /// lives in the root's `.loom/gh-config` (a hand-run `accounts session
    /// job` from an SSH shell). Another owner, or a root whose origin is on a
    /// different host, never borrows it.
    #[test]
    fn the_root_owner_reads_the_root_app_dir_and_no_one_else_does() {
        let ws = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(ws.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/RootOwner13916/primary.git",
        ]);
        let root_dir = crate::credential_preflight::github_app_gh_config_dir(ws.path());
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::write(root_dir.join("hosts.yml"), "github.com: {}\n").unwrap();
        let env = env_of(&[("GH_CONFIG_DIR", "/process/gh")]);
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        let auth = ExecAuth::resolve_with(
            ws.path(),
            "https://github.com/rootowner13916/second",
            &env,
            &read,
        );
        assert!(auth.resolved());
        assert_eq!(seen.borrow().as_deref(), Some(root_dir.as_path()));
        // Another owner never borrows the root owner's installation token.
        let never = |_: &Path| -> Option<String> { panic!("borrowed the root owner's token") };
        let other = ExecAuth::resolve_with(
            ws.path(),
            "https://github.com/someone-else-13916/repo",
            &env,
            &never,
        );
        assert!(!other.resolved());
        assert!(other.names().is_empty());
        assert!(other.child_env().is_empty());
        // Same owner name, but the root was cloned from another host.
        git(&[
            "remote",
            "set-url",
            "origin",
            "https://ghe.example/RootOwner13916/primary.git",
        ]);
        let elsewhere = ExecAuth::resolve_with(
            ws.path(),
            "https://github.com/rootowner13916/second",
            &env,
            &never,
        );
        assert!(!elsewhere.resolved());
    }

    /// #13933 / #13937: a process with no daemon registry (a `session-exec
    /// host`, a hand-run job) reads the owner dir the daemon's refresh tick
    /// keeps fresh under `LOOM_MACHINE_CHECKOUT`, never the stale copy a
    /// managed repository's own `.loom/` holds. The workspace copy is only a
    /// fallback when the primary root has none for this owner.
    #[test]
    fn the_primary_roots_refreshed_owner_dir_wins_over_a_stale_workspace_copy() {
        let owner = "acme-precedence-13937";
        let stale = published_owner_workspace(owner);
        let fresh = published_owner_workspace(owner);
        let fresh_dir =
            crate::credential_preflight::github_app_gh_config_dir_for_owner(fresh.path(), owner);
        let stale_dir =
            crate::credential_preflight::github_app_gh_config_dir_for_owner(stale.path(), owner);
        stamp_hosts_yml(&stale_dir, t0());
        stamp_hosts_yml(&fresh_dir, t1());
        let checkout = fresh.path().to_str().unwrap().to_owned();
        let env = env_of(&[("LOOM_MACHINE_CHECKOUT", &checkout)]);
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        let repo = format!("https://github.com/{owner}/widget");
        let auth = ExecAuth::resolve_with(stale.path(), &repo, &env, &read);
        assert!(auth.resolved());
        assert_eq!(seen.borrow().as_deref(), Some(fresh_dir.as_path()));
        // A primary root with nothing for this owner falls back to the
        // workspace copy rather than reading nothing.
        let empty = tempfile::tempdir().unwrap();
        let elsewhere = empty.path().to_str().unwrap().to_owned();
        let env = env_of(&[("LOOM_MACHINE_CHECKOUT", &elsewhere)]);
        ExecAuth::resolve_with(stale.path(), &repo, &env, &read);
        assert_eq!(seen.borrow().as_deref(), Some(stale_dir.as_path()));
    }

    /// #13933: among the owner-matched published dirs, the copy whose
    /// `hosts.yml` was written last is the one forwarded — the primary root's
    /// when it is fresher, but the workspace's own when a hand-refresh has
    /// made it newer than the primary's. Equal mtimes tie to the primary
    /// root, and a workspace copy with no primary configured is unchanged.
    #[test]
    fn the_freshest_hosts_yml_wins_between_workspace_and_primary() {
        let owner = "acme-mtime-13933";
        let older = published_owner_workspace(owner);
        let newer = published_owner_workspace(owner);
        let dir_of = |root: &tempfile::TempDir| {
            crate::credential_preflight::github_app_gh_config_dir_for_owner(root.path(), owner)
        };
        stamp_hosts_yml(&dir_of(&older), t0());
        stamp_hosts_yml(&dir_of(&newer), t1());
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        let repo = format!("https://github.com/{owner}/widget");

        // The primary root's copy is fresher: it wins.
        let checkout = newer.path().to_str().unwrap().to_owned();
        let env = env_of(&[("LOOM_MACHINE_CHECKOUT", &checkout)]);
        ExecAuth::resolve_with(older.path(), &repo, &env, &read);
        assert_eq!(seen.borrow().as_deref(), Some(dir_of(&newer).as_path()));

        // The workspace copy is fresher (a hand-refresh): it wins over a
        // stale primary root — the flat primary-first order #13963 shipped
        // would have forwarded the primary's stale token here.
        let checkout = older.path().to_str().unwrap().to_owned();
        let env = env_of(&[("LOOM_MACHINE_CHECKOUT", &checkout)]);
        ExecAuth::resolve_with(newer.path(), &repo, &env, &read);
        assert_eq!(seen.borrow().as_deref(), Some(dir_of(&newer).as_path()));

        // Equal mtimes tie to the primary root.
        stamp_hosts_yml(&dir_of(&older), t1());
        ExecAuth::resolve_with(newer.path(), &repo, &env, &read);
        assert_eq!(seen.borrow().as_deref(), Some(dir_of(&older).as_path()));

        // The newer primary copy is skipped when its sidecar proves expiry.
        stamp_hosts_yml(&dir_of(&newer), t0());
        write_sidecar(&dir_of(&older), "2020-01-01T00:00:00Z");
        seen.replace(None);
        let auth = ExecAuth::resolve_with(newer.path(), &repo, &env, &read);
        assert_eq!(seen.borrow().as_deref(), Some(dir_of(&newer).as_path()));
        assert!(!auth.expired());
    }

    /// #13965: the dispatch pin is the only source on a pristine fleet worker.
    /// The unit carries no `LOOM_MACHINE_CHECKOUT` (`unit_env_tests::STRUCTURAL`)
    /// and a short-lived `session-exec host` has no registered root of its
    /// own, so the root the daemon pins into the dispatched child's env must
    /// select the refreshed owner dir over the stale workspace copy with the
    /// variable absent from the process env.
    #[test]
    fn a_dispatched_primary_root_wins_when_the_env_carries_no_checkout_var() {
        let owner = "acme-dispatch-13965";
        let stale = published_owner_workspace(owner);
        let fresh = published_owner_workspace(owner);
        let fresh_dir =
            crate::credential_preflight::github_app_gh_config_dir_for_owner(fresh.path(), owner);
        stamp_hosts_yml(
            &crate::credential_preflight::github_app_gh_config_dir_for_owner(stale.path(), owner),
            t0(),
        );
        stamp_hosts_yml(&fresh_dir, t1());
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        let repo = format!("https://github.com/{owner}/widget");
        // The pristine unit's env: no `LOOM_MACHINE_CHECKOUT` anywhere.
        let env = env_of(&[]);
        let auth =
            ExecAuth::resolve_with_root(stale.path(), &repo, &env, &read, Some(fresh.path()));
        assert!(auth.resolved());
        assert_eq!(seen.borrow().as_deref(), Some(fresh_dir.as_path()));
    }

    /// The primary root holds other owners' dirs too: an owner with no dir of
    /// its own there (or in the workspace) still gets nothing, never a
    /// neighbour's installation token.
    #[test]
    fn a_primary_root_never_forwards_another_owners_token() {
        let primary = published_owner_workspace("acme-owner-13937");
        let checkout = primary.path().to_str().unwrap().to_owned();
        let env = env_of(&[("LOOM_MACHINE_CHECKOUT", &checkout)]);
        let ws = published_owner_workspace("acme-owner-13937");
        let never = |_: &Path| -> Option<String> { panic!("read another owner's token") };
        let auth = ExecAuth::resolve_with(
            ws.path(),
            "https://github.com/other-owner-13937/widget",
            &env,
            &never,
        );
        assert!(!auth.resolved());
        assert!(auth.names().is_empty());
        assert!(auth.child_env().is_empty());
    }

    #[test]
    fn a_reaped_registration_falls_back_only_to_a_matching_root() {
        use crate::credential_preflight as creds;
        use crate::test_git_helpers::run;

        let owner = "registered-owner-14523";
        let repo = format!("https://github.com/{owner}/widget");
        let ws = tempfile::tempdir().unwrap();
        run(ws.path(), &["init", "-q"]);
        run(ws.path(), &["remote", "add", "origin", &repo]);
        let published = published_owner_workspace(owner);
        let registered = creds::github_app_gh_config_dir_for_owner(published.path(), owner);
        creds::register_owner_gh_config_dir(owner, &registered);
        let root = creds::github_app_gh_config_dir(ws.path());
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("hosts.yml"), "github.com: {}\n").unwrap();

        let env = env_of(&[("GH_CONFIG_DIR", root.to_str().unwrap())]);
        let expect_read = |expected: &Path| {
            let auth = ExecAuth::resolve_with_root(
                ws.path(),
                &repo,
                &env,
                &|dir| {
                    assert_eq!(dir, expected);
                    Some(SECRET.into())
                },
                None,
            );
            assert!(auth.resolved());
            assert!(!auth.expired());
        };
        expect_read(&registered);
        std::fs::remove_file(registered.join("hosts.yml")).unwrap();
        expect_read(&root);
        std::fs::remove_dir(&registered).unwrap();
        expect_read(&root);

        for origin in [
            "https://github.com/other-owner-14523/widget",
            "https://ghe.example/registered-owner-14523/widget",
        ] {
            run(ws.path(), &["remote", "set-url", "origin", origin]);
            let auth = ExecAuth::resolve_with_root(
                ws.path(),
                &repo,
                &env,
                &|_| panic!("read a credential without a matching owner and host"),
                None,
            );
            assert!(auth.child_env().is_empty());
            assert!(!auth.expired());
        }
    }

    /// Publish an `identity.json` sidecar beside `dir`'s `hosts.yml`.
    fn write_sidecar(dir: &Path, expires_at: &str) {
        std::fs::write(
            dir.join("identity.json"),
            format!(
                r#"{{"appId":"1","slug":null,"installationId":"2","owner":"acme","role":"writer","expiresAt":"{expires_at}"}}"#
            ),
        )
        .unwrap();
    }

    /// #14435: on a daemon whose root IS the repository owner, a leftover
    /// `gh-config-by-owner/<owner>` with an expired token must not shadow the
    /// root's live `.loom/gh-config` (the layout measured on a fleet worker:
    /// stale per-owner writer file, fresh root writer file). Judge and Builder
    /// execs alike would otherwise carry a dead token (`401` / git `128`).
    #[test]
    fn an_expired_owner_dir_never_shadows_the_live_root_owner_dir() {
        let ws = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(ws.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/RootOwner14435/primary.git",
        ]);
        let stale = crate::credential_preflight::github_app_gh_config_dir_for_owner(
            ws.path(),
            "rootowner14435",
        );
        let live = crate::credential_preflight::github_app_gh_config_dir(ws.path());
        for dir in [&stale, &live] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("hosts.yml"), "github.com: {}\n").unwrap();
        }
        write_sidecar(&stale, "2020-01-01T00:00:00Z");
        write_sidecar(&live, "2999-01-01T00:00:00Z");
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        let auth = ExecAuth::resolve_with_root(
            ws.path(),
            "https://github.com/rootowner14435/second",
            &env_of(&[]),
            &read,
            Some(ws.path()),
        );
        assert!(auth.resolved());
        assert!(!auth.expired());
        assert_eq!(seen.borrow().as_deref(), Some(live.as_path()));

        // #17932: both live, but the leftover is about to expire. Each
        // directory: whether its token can be read, and its sidecar's life.
        let publish = |dir: &Path, token: &str, left: Option<u64>| {
            publish_test_writer(dir, "1", token);
            let path = dir.join("identity.json");
            let Some(left) = left else {
                return std::fs::remove_file(path).unwrap();
            };
            let at: chrono::DateTime<chrono::Utc> =
                (SystemTime::now() + Duration::from_secs(left)).into();
            let side = std::fs::read_to_string(&path).unwrap();
            assert!(side.contains("2999-01-01T00:00:00Z"));
            std::fs::write(&path, side.replace("2999-01-01T00:00:00Z", &at.to_rfc3339())).unwrap();
        };
        let chosen = |first: (bool, Option<u64>), second: (bool, Option<u64>)| {
            publish(&stale, "ghs_first", first.1);
            publish(&live, "ghs_second", second.1);
            let auth = ExecAuth::resolve_with_root(
                ws.path(),
                "https://github.com/rootowner14435/second",
                &env_of(&[]),
                &|dir| {
                    let (readable, token) = if dir == stale {
                        (first.0, "ghs_first")
                    } else {
                        (second.0, "ghs_second")
                    };
                    readable.then(|| token.to_owned())
                },
                Some(ws.path()),
            );
            assert!(!auth.expired());
            // The job carries the chosen directory's own token.
            let dir = auth.chosen.as_ref().unwrap().0.clone();
            if let Some(token) = &auth.secret {
                assert_eq!(token == "ghs_first", dir == stale);
            }
            (dir == stale, auth.resolved())
        };
        let (first, second) = ((true, true), (false, true));
        let ok = |left| (true, Some(left));
        assert_eq!(chosen(ok(599), ok(3299)), second, "the long-lived writer wins");
        assert_eq!(chosen(ok(3000), ok(3299)), first, "enough life keeps the order");
        // Renewal failed: the usable short-lived token is still forwarded.
        assert_eq!(chosen(ok(599), ok(1200)), first, "both short keeps the order");
        assert_eq!(chosen(ok(599), ok(0)), first, "nothing else is usable");
        // An advertised life is not a token: the readable one is kept.
        assert_eq!(chosen(ok(599), (false, Some(3299))), first, "unreadable replacement");
        assert_eq!(chosen((false, Some(3299)), ok(599)), second, "unreadable first");
        // A first candidate of unknown life is a fallback, not an answer.
        assert_eq!(chosen((true, None), ok(3299)), second, "unknown life first");
        assert_eq!(chosen((true, None), ok(1200)), first, "unknown life, short second");
        assert_eq!(chosen((true, None), (false, Some(3299))), first, "unknown, unreadable");
        // Nothing readable: still a published writer, named by the first.
        assert_eq!(chosen((false, Some(599)), (false, Some(3299))), (true, false));
    }

    /// #14936 review: an expired `PrimaryOwner` directory AHEAD of a fresh but
    /// unreadable `PrimaryRoot` directory (the fleet's real layout) is an
    /// unreadable writer, not an expired one: the fresh directory was chosen,
    /// so neither the refusal nor the view may blame the refresh.
    #[test]
    fn an_expired_sibling_does_not_mask_a_fresh_but_unreadable_writer() {
        use super::super::dispatch::ForgeNeed;
        let ws = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(ws.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/RootOwner14435/primary.git",
        ]);
        let stale = crate::credential_preflight::github_app_gh_config_dir_for_owner(
            ws.path(),
            "rootowner14435",
        );
        let live = crate::credential_preflight::github_app_gh_config_dir(ws.path());
        for dir in [&stale, &live] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("hosts.yml"), "github.com: {}\n").unwrap();
        }
        write_sidecar(&stale, "2020-01-01T00:00:00Z");
        write_sidecar(&live, "2999-01-01T00:00:00Z");
        let repo = "https://github.com/rootowner14435/second";
        let unread = |_: &Path| -> Option<String> { None };

        let auth =
            ExecAuth::resolve_with_root(ws.path(), repo, &env_of(&[]), &unread, Some(ws.path()));
        assert!(!auth.expired(), "a fresh directory was chosen");
        let refusal = auth
            .refusal(repo, ForgeNeed::Writer)
            .expect("an unreadable writer is refused for a writer job");
        assert!(!refusal.contains("expired"), "{refusal}");
        assert_eq!(auth.refusal(repo, ForgeNeed::Any), None);

        let down = || None;
        let view = writer_view(
            ws.path(),
            Some(repo),
            &env_of(&[]),
            &unread,
            Some(ws.path()),
            &down,
            SystemTime::now(),
        );
        assert_eq!(view.state.name(), "unreadable");
        let text = view.describe();
        assert!(text.contains(&live.display().to_string()), "{text}");
        assert!(!text.contains("every published writer is expired"), "{text}");
    }

    /// #14435: with nothing fresher, an expired credential is neither read nor
    /// forwarded, and the exec says so, so admission can refuse up front.
    #[test]
    fn an_owner_whose_only_credential_is_expired_reads_nothing_and_reports_it() {
        let ws = published_owner_workspace("acme-expired-14435");
        let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(
            ws.path(),
            "acme-expired-14435",
        );
        write_sidecar(&dir, "2020-01-01T00:00:00Z");
        let never = |_: &Path| -> Option<String> { panic!("read an expired token") };
        let auth = ExecAuth::resolve_with_root(
            ws.path(),
            "https://github.com/acme-expired-14435/widget",
            &env_of(&[]),
            &never,
            None,
        );
        assert!(!auth.resolved());
        assert!(auth.expired());
        assert!(auth.names().is_empty());
        assert!(auth.child_env().is_empty());
        // A sidecar-less directory is unknown, not expired: still read.
        std::fs::remove_file(dir.join("identity.json")).unwrap();
        let auth = ExecAuth::resolve_with_root(
            ws.path(),
            "https://github.com/acme-expired-14435/widget",
            &env_of(&[]),
            &|_| Some(SECRET.into()),
            None,
        );
        assert!(auth.resolved());
        assert!(!auth.expired());
        // An owner with no directory at all is unmatched, not expired
        // (a public repository needs no credential).
        let none = ExecAuth::resolve_with_root(
            ws.path(),
            "https://github.com/nobody-14435/widget",
            &env_of(&[]),
            &never,
            None,
        );
        assert!(!none.expired());
    }

    #[test]
    fn remote_github_owner_requires_the_github_host() {
        for url in [
            "https://github.com/Own/repo.git",
            "git@github.com:Own/repo.git",
            "ssh://git@github.com/Own/repo",
            // The shared parser's forms: a mixed-case host, the default port.
            "https://GitHub.com:443/Own/repo.git",
            "git@GitHub.com:Own/repo.git",
            "ssh://git@GitHub.com:22/Own/repo",
        ] {
            assert_eq!(remote_github_owner(url, "github.com").as_deref(), Some("Own"), "{url}");
        }
        for url in [
            "https://ghe.example/Own/repo",
            "git@ghe.example:Own/repo.git",
            "ssh://git@ghe.example/Own/repo",
            "git@github.com:Own/a/b",
            "ssh://git@github.com:2222/Own/repo",
            "git@github.com:Own/..",
        ] {
            assert_eq!(remote_github_owner(url, "github.com"), None, "{url}");
        }
    }

    #[test]
    fn github_slug_accepts_only_owner_repo_on_the_github_host() {
        assert_eq!(github_slug("https://github.com/o/r.git", "github.com").as_deref(), Some("o/r"));
        assert_eq!(
            github_slug("https://GitHub.com:443/o/r.git", "github.com").as_deref(),
            Some("o/r")
        );
        // The scheme is case-insensitive, as it was before the shared parser.
        assert_eq!(
            github_slug("HTTPS://github.com/team/project", "github.com").as_deref(),
            Some("team/project")
        );
        assert_eq!(github_slug("https://github.com/a/b/c", "github.com"), None);
        assert_eq!(github_slug("https://forge.example/o/r", "github.com"), None);
        assert_eq!(github_slug("https://ghe.example/o/r", "ghe.example").as_deref(), Some("o/r"));
        // HTTPS only: the other remote forms name no repository here.
        assert_eq!(github_slug("git@github.com:o/r.git", "github.com"), None);
        assert_eq!(github_slug("ssh://git@github.com/o/r", "github.com"), None);
        // The slug is validated, not just split.
        assert_eq!(github_slug("https://github.com/o/..", "github.com"), None);
        assert_eq!(github_slug("https://github.com/o/-r", "github.com"), None);
        assert_eq!(github_slug("https://github.com/team/./project", "github.com"), None);
        assert_eq!(github_slug("https://github.com/o/r.git?x=1", "github.com"), None);
    }

    /// #14534: a CLI process outside the daemon's unit has neither the env var
    /// nor an in-process registration, so the daemon's own answer is the only
    /// source of the primary root. The owner's credential published ONLY under
    /// that root (the seat's workspace holds nothing) is then found and read.
    #[test]
    fn the_daemons_answer_supplies_the_primary_root_when_no_other_source_exists() {
        let daemon_root = published_owner_workspace("acme");
        let seat = tempfile::tempdir().unwrap();
        let repo = "https://github.com/acme/widget";
        let none = env_of(&[]);
        let read = |dir: &Path| {
            dir.starts_with(daemon_root.path())
                .then(|| SECRET.to_owned())
        };
        let asked = std::cell::Cell::new(0);
        let lookup = || {
            asked.set(asked.get() + 1);
            Some(daemon_root.path().to_path_buf())
        };
        let auth = ExecAuth::resolve_with_lookup(seat.path(), repo, &none, &read, None, &lookup);
        assert!(auth.resolved() && !auth.github_token_missing());
        assert_eq!(auth.child_env(), [(TOKEN_ENV.to_owned(), SECRET.to_owned())]);
        assert_eq!(auth.names(), [TOKEN_ENV]);
        assert_eq!(asked.get(), 1);
    }

    /// The daemon lookup is the LAST resort: an explicit export or the
    /// in-process registration wins, and neither pays for a socket round trip.
    /// A token already in the environment never asks either.
    #[test]
    fn the_daemon_lookup_is_consulted_only_when_nothing_else_names_a_root() {
        let daemon_root = published_owner_workspace("acme");
        let other = published_owner_workspace("acme");
        let seat = tempfile::tempdir().unwrap();
        let repo = "https://github.com/acme/widget";
        let read = |dir: &Path| {
            dir.starts_with(other.path())
                .then(|| "from-other".to_owned())
        };
        let asked = std::cell::Cell::new(0);
        let lookup = || {
            asked.set(asked.get() + 1);
            Some(daemon_root.path().to_path_buf())
        };
        let checkout = other.path().display().to_string();
        let exported = env_of(&[("LOOM_MACHINE_CHECKOUT", &checkout)]);
        let auth =
            ExecAuth::resolve_with_lookup(seat.path(), repo, &exported, &read, None, &lookup);
        assert_eq!(auth.child_env(), [(TOKEN_ENV.to_owned(), "from-other".to_owned())]);
        let none = env_of(&[]);
        let auth = ExecAuth::resolve_with_lookup(
            seat.path(),
            repo,
            &none,
            &read,
            Some(other.path()),
            &lookup,
        );
        assert!(auth.resolved());
        let with_token = env_of(&[("GH_TOKEN", "x")]);
        let _ = ExecAuth::resolve_with_lookup(seat.path(), repo, &with_token, &read, None, &lookup);
        let gitea = ExecAuth::resolve_with_lookup(
            seat.path(),
            "https://git.example.com/acme/widget",
            &none,
            &read,
            None,
            &lookup,
        );
        assert!(!gitea.github_token_missing());
        assert_eq!(asked.get(), 0, "no daemon round trip when it cannot matter");
    }

    /// An unavailable daemon changes nothing: the workspace copy still serves,
    /// and with no credential anywhere the result is the same refusal state.
    #[test]
    fn an_unavailable_daemon_leaves_existing_routes_and_the_refusal_intact() {
        let ws = published_owner_workspace("acme");
        let repo = "https://github.com/acme/widget";
        let none = env_of(&[]);
        let read = |_: &Path| Some(SECRET.to_owned());
        let down = || None;
        let auth = ExecAuth::resolve_with_lookup(ws.path(), repo, &none, &read, None, &down);
        assert!(auth.resolved());
        let bare = tempfile::tempdir().unwrap();
        let auth = ExecAuth::resolve_with_lookup(bare.path(), repo, &none, &read, None, &down);
        assert!(auth.github_token_missing() && !auth.expired() && auth.child_env().is_empty());
    }

    /// The daemon's root holds only ANOTHER owner's credential: it is never
    /// forwarded for this repository, and nothing resolves.
    #[test]
    fn the_daemons_root_never_forwards_another_owners_token() {
        let daemon_root = published_owner_workspace("someone-else");
        let seat = tempfile::tempdir().unwrap();
        let none = env_of(&[]);
        let read = |_: &Path| Some(SECRET.to_owned());
        let lookup = || Some(daemon_root.path().to_path_buf());
        let auth = ExecAuth::resolve_with_lookup(
            seat.path(),
            "https://github.com/acme/widget",
            &none,
            &read,
            None,
            &lookup,
        );
        assert!(auth.github_token_missing() && auth.child_env().is_empty());
    }

    /// #14534 across the real boundaries: a separate "operator shell" state
    /// (no token, no config dir, no checkout export, no in-process root) with
    /// a seat workspace distinct from the daemon's root. The daemon answers
    /// over a real Unix socket (found through `LOOM_SOCKET_PATH`), the owner's
    /// credential exists only under the daemon's root, and the real
    /// `gh auth token` read runs against a stub that answers only for that
    /// directory. The token reaches only the child env, never argv names.
    #[test]
    #[serial_test::serial]
    fn a_bare_shell_resolves_the_owner_credential_through_the_daemons_socket() {
        use std::io::{BufRead, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let daemon_root = published_owner_workspace("acme");
        let seat = tempfile::tempdir().unwrap();
        let sock_dir = tempfile::tempdir().unwrap();
        let socket = sock_dir.path().join("loom-daemon.sock");
        let stub = sock_dir.path().join("gh");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"auth token\" ] || exit 2\n\
                 case \"$GH_CONFIG_DIR\" in {}/*) echo {SECRET} ;; *) exit 3 ;; esac\n",
                daemon_root.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let reply = serde_json::to_string(&crate::types::Response::PrimaryWorkspaceRoot {
            path: daemon_root.path().display().to_string(),
        })
        .unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert!(line.contains("GetPrimaryWorkspaceRoot"), "{line}");
            let mut stream = stream;
            writeln!(stream, "{reply}").unwrap();
        });
        let _env = crate::env_test_support::EnvGuard::set("LOOM_SOCKET_PATH", &socket);
        let none = env_of(&[]);
        let read = |dir: &Path| read_token(dir, Some(&stub));
        let auth = ExecAuth::resolve_with_lookup(
            seat.path(),
            "https://github.com/acme/widget",
            &none,
            &read,
            None,
            &crate::cli::common::primary_workspace_root_from_daemon,
        );
        server.join().unwrap();
        assert!(auth.resolved() && !auth.github_token_missing());
        assert_eq!(auth.child_env(), [(TOKEN_ENV.to_owned(), SECRET.to_owned())]);
        assert_eq!(auth.names(), [TOKEN_ENV], "the value is never an argv name");
    }

    /// The real read, through the facade, against a stub `gh`: the token is
    /// read under the chosen `GH_CONFIG_DIR` and returned trimmed.
    #[test]
    fn read_token_runs_gh_auth_token_under_the_chosen_config_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("gh");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"auth token\" ] || exit 2\n\
                 [ \"$GH_CONFIG_DIR\" = \"{}\" ] || exit 3\necho {SECRET}\n",
                dir.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(read_token(dir.path(), Some(&stub)).as_deref(), Some(SECRET));
        assert_eq!(read_token(Path::new("/elsewhere"), Some(&stub)), None);
    }

    // ---- #14936: the pre-lease refusal and the writer view ----

    const WRITER_REPO: &str = "https://github.com/acme-14936/widget";

    /// Publish `expires_at` beside an owner directory under `root`.
    fn owner_dir(root: &Path, owner: &str, expires_at: Option<&str>) -> PathBuf {
        let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(root, owner);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hosts.yml"), "github.com: {}\n").unwrap();
        if let Some(expires_at) = expires_at {
            write_sidecar(&dir, expires_at);
        }
        dir
    }

    /// #14936: the refusal a seat preparation stops on, over the states the
    /// issue's test plan names. A writer job with NO writer was the gap: only
    /// a provably expired credential stopped it, so it leased a seat and
    /// failed on a credential-less fetch.
    #[test]
    fn a_writer_job_is_refused_on_a_missing_writer_apart_from_an_expired_one() {
        use super::super::dispatch::ForgeNeed;
        let repo = WRITER_REPO;
        let none = env_of(&[]);
        let unread = |_: &Path| -> Option<String> { None };
        let seat = tempfile::tempdir().unwrap();

        // No writer anywhere.
        let auth = ExecAuth::resolve_with_root(seat.path(), repo, &none, &unread, None);
        let missing = auth
            .refusal(repo, ForgeNeed::Writer)
            .expect("a writer job is refused");
        assert!(
            missing.starts_with(&format!("no GitHub write credential for {repo}:")),
            "{missing}"
        );
        assert!(missing.contains("the seat was not leased"), "{missing}");
        assert!(!missing.contains("expired"), "{missing}");
        // A job with no push of its own keeps its earlier path.
        assert_eq!(auth.refusal(repo, ForgeNeed::Any), None);

        // Expired-only candidates: both needs refuse, as expired.
        let stale = tempfile::tempdir().unwrap();
        owner_dir(stale.path(), "acme-14936", Some("2020-01-01T00:00:00Z"));
        let auth = ExecAuth::resolve_with_root(stale.path(), repo, &none, &unread, None);
        for need in [ForgeNeed::Writer, ForgeNeed::Any] {
            let refused = auth
                .refusal(repo, need)
                .expect("an expired credential is refused");
            assert!(
                refused.starts_with(&format!(
                    "private workspace forge credential for {repo} is expired and no fresher one \
                     is published"
                )),
                "{refused}"
            );
            assert!(!refused.contains("no GitHub write credential"), "{refused}");
        }

        // A fresh writer under the primary root, with an EMPTY managed
        // checkout: admitted, and read from the primary root alone.
        let primary = tempfile::tempdir().unwrap();
        let fresh = owner_dir(primary.path(), "acme-14936", Some("2999-01-01T00:00:00Z"));
        let seen = std::cell::RefCell::new(None);
        let read = |dir: &Path| {
            *seen.borrow_mut() = Some(dir.to_path_buf());
            Some(SECRET.to_owned())
        };
        let auth =
            ExecAuth::resolve_with_root(seat.path(), repo, &none, &read, Some(primary.path()));
        assert_eq!(auth.refusal(repo, ForgeNeed::Writer), None);
        assert_eq!(seen.borrow().as_deref(), Some(fresh.as_path()));
        assert!(!seat.path().join(".loom").exists(), "the managed checkout stays empty");

        // The managed checkout's own copy has no sidecar (its age is
        // unknown): the primary root's fresh, dated writer still wins.
        let undated_copy = owner_dir(seat.path(), "acme-14936", None);
        // Pin both publication times: the winner must not depend on write
        // order or filesystem mtime granularity.
        stamp_hosts_yml(&undated_copy, t0());
        stamp_hosts_yml(&fresh, t1());
        *seen.borrow_mut() = None;
        let auth =
            ExecAuth::resolve_with_root(seat.path(), repo, &none, &read, Some(primary.path()));
        assert_eq!(auth.refusal(repo, ForgeNeed::Writer), None);
        assert_eq!(seen.borrow().as_deref(), Some(fresh.as_path()));
        std::fs::remove_dir_all(&undated_copy).unwrap();

        // Unknown age with nothing fresher: unknown is not expired, so the
        // token is still read and the job admitted (the pre-sidecar rule).
        let undated = tempfile::tempdir().unwrap();
        owner_dir(undated.path(), "acme-14936", None);
        let auth =
            ExecAuth::resolve_with_root(undated.path(), repo, &none, &read, Some(undated.path()));
        assert_eq!(auth.refusal(repo, ForgeNeed::Writer), None);
        assert!(auth.resolved());

        // An ambient writer.
        let ambient = env_of(&[("GITHUB_TOKEN", "from-process")]);
        let auth = ExecAuth::resolve_with_root(seat.path(), repo, &ambient, &unread, None);
        assert_eq!(auth.refusal(repo, ForgeNeed::Writer), None);

        // A non-GitHub forge follows its existing path.
        let gitea = ExecAuth::resolve_with_root(
            seat.path(),
            "https://forge.example/acme-14936/widget",
            &none,
            &unread,
            None,
        );
        assert_eq!(
            gitea.refusal("https://forge.example/acme-14936/widget", ForgeNeed::Writer),
            None
        );

        // A healthy read relay alone: fresh READER tokens under the owner,
        // and no writer. The fetch could be served; the writer job cannot.
        let relayed = tempfile::tempdir().unwrap();
        let owner = crate::credential_preflight::github_app_gh_config_dir_for_owner(
            relayed.path(),
            "acme-14936",
        );
        for app in ["5100879", "5101048"] {
            let reader = owner.join(app);
            std::fs::create_dir_all(&reader).unwrap();
            std::fs::write(reader.join("hosts.yml"), "github.com: {}\n").unwrap();
            std::fs::write(
                reader.join("identity.json"),
                r#"{"appId":"x","slug":null,"installationId":"2","owner":"acme-14936","role":"reader","expiresAt":"2999-01-01T00:00:00Z"}"#,
            )
            .unwrap();
        }
        let auth = ExecAuth::resolve_with_root(relayed.path(), repo, &none, &unread, None);
        assert!(auth.refusal(repo, ForgeNeed::Writer).is_some(), "a reader is not a writer");

        // A healthy sibling workspace stays eligible while this one is
        // refused: the lookup is per workspace. Neither can lean on the
        // daemon root here, which publishes nothing for this owner.
        let bare = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let sibling_dir = owner_dir(sibling.path(), "acme-14936", Some("2999-01-01T00:00:00Z"));
        let empty = tempfile::tempdir().unwrap();
        let refused =
            ExecAuth::resolve_with_root(empty.path(), repo, &none, &read, Some(bare.path()));
        assert!(refused.refusal(repo, ForgeNeed::Writer).is_some());
        *seen.borrow_mut() = None;
        let eligible =
            ExecAuth::resolve_with_root(sibling.path(), repo, &none, &read, Some(bare.path()));
        assert_eq!(eligible.refusal(repo, ForgeNeed::Writer), None);
        assert_eq!(seen.borrow().as_deref(), Some(sibling_dir.as_path()));
    }

    fn minutes(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    /// #14936: the view names the workspace, the source a writer was read
    /// from, its age when measurable, and says when the age or the writer is
    /// unknown — in paths and times, never a token.
    #[test]
    fn the_writer_view_names_the_source_and_measures_the_age_against_a_fixed_clock() {
        let repo = WRITER_REPO;
        let none = env_of(&[]);
        let down = || None;
        let seat = tempfile::tempdir().unwrap();
        let unread = |_: &Path| -> Option<String> { None };
        let primary = tempfile::tempdir().unwrap();
        let checkout = primary.path().to_str().unwrap().to_owned();

        // Published and read: the age is the token file's, measured against
        // the injected clock; the lifetime is the sidecar's.
        let dir = owner_dir(primary.path(), "acme-14936", Some("2999-01-01T00:00:00Z"));
        let published = std::fs::metadata(dir.join("hosts.yml"))
            .unwrap()
            .modified()
            .unwrap();
        let read = |_: &Path| Some(SECRET.to_owned());
        let view = writer_view(
            seat.path(),
            Some(repo),
            &env_of(&[("LOOM_MACHINE_CHECKOUT", &checkout)]),
            &read,
            None,
            &down,
            published + minutes(12),
        );
        assert_eq!(view.repository.as_deref(), Some(repo));
        assert_eq!(view.owner.as_deref(), Some("acme-14936"));
        assert_eq!(view.primary_root.as_deref(), Some(primary.path()));
        assert_eq!(view.primary_root_source, "LOOM_MACHINE_CHECKOUT");
        assert!(view.admitted());
        let WriterState::Published {
            dir: chosen,
            source,
            credential: Some(credential),
        } = &view.state
        else {
            panic!("a published, read writer: {:?}", view.state);
        };
        assert_eq!(chosen, &dir);
        assert_eq!(*source, Source::PrimaryOwner);
        assert_eq!(credential.age, Some(minutes(12)));
        assert!(matches!(
            credential.life,
            crate::credential_preflight::CredentialLife::Live { .. }
        ));
        let text = view.describe();
        assert!(
            text.contains("for https://github.com/acme-14936/widget (owner acme-14936)"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "published in {} (the owner's App directory under the primary root), age 12m, ",
                dir.display()
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "primary root {} (from LOOM_MACHINE_CHECKOUT)",
                primary.path().display()
            )),
            "{text}"
        );
        assert!(!text.contains(SECRET), "a token value never reaches the view");
        let json = view.to_json();
        assert_eq!(json["state"], "published");
        assert_eq!(json["admitted"], true);
        assert_eq!(json["dir"], dir.display().to_string());
        assert_eq!(json["source"], "the owner's App directory under the primary root");
        assert_eq!(json["credential"]["ageSeconds"], 720);
        assert!(json["credential"]["lifetime"]["remainingSeconds"]
            .as_u64()
            .is_some());
        assert!(json.to_string().find(SECRET).is_none(), "a token value never reaches the JSON");

        // No sidecar: the age still measures, the expiry is unknown.
        std::fs::remove_file(dir.join("identity.json")).unwrap();
        let view = writer_view(
            seat.path(),
            Some(repo),
            &none,
            &read,
            Some(primary.path()),
            &down,
            published + minutes(30),
        );
        let text = view.describe();
        assert!(text.contains("age 30m, expiry unknown (no identity sidecar)"), "{text}");
        assert_eq!(view.to_json()["credential"]["lifetime"], serde_json::Value::Null);

        // Published but unreadable: `gh auth token` yields nothing.
        let view = writer_view(
            seat.path(),
            Some(repo),
            &none,
            &unread,
            Some(primary.path()),
            &down,
            published + minutes(30),
        );
        assert_eq!(view.state.name(), "unreadable");
        assert!(!view.admitted());
        assert!(
            view.describe()
                .contains(", but no token could be read from it"),
            "{}",
            view.describe()
        );

        // Expired: named with how long ago, and the directories passed over.
        std::fs::remove_dir_all(&dir).unwrap();
        let expired = owner_dir(primary.path(), "acme-14936", Some("2020-01-01T00:00:00Z"));
        let view = writer_view(
            seat.path(),
            Some(repo),
            &none,
            &read,
            Some(primary.path()),
            &down,
            SystemTime::now(),
        );
        assert_eq!(view.state.name(), "expired");
        assert!(!view.admitted());
        let text = view.describe();
        assert!(
            text.contains(&format!("every published writer is expired ({})", expired.display())),
            "{text}"
        );
        assert!(
            view.to_json()["passedOver"][0]["credential"]["lifetime"]["expiredSecondsAgo"]
                .as_u64()
                .is_some(),
            "{}",
            view.to_json()
        );
        assert_eq!(
            view.to_json()["passedOver"][0]["source"],
            "the owner's App directory under the primary root"
        );

        // Two expired candidates: each entry carries its own directory's
        // credential, never its neighbour's (#15124). The workspace copy was
        // published last, so it is passed over first.
        let newer = owner_dir(seat.path(), "acme-14936", Some("2020-01-01T00:00:00Z"));
        stamp_hosts_yml(&expired, published + minutes(10));
        stamp_hosts_yml(&newer, published + minutes(20));
        let view = writer_view(
            seat.path(),
            Some(repo),
            &none,
            &read,
            Some(primary.path()),
            &down,
            published + minutes(30),
        );
        let WriterState::Expired { passed_over } = &view.state else {
            panic!("every published writer expired: {:?}", view.state);
        };
        assert_eq!(passed_over.len(), 2, "{view:?}");
        let json = view.to_json();
        assert_eq!(json["passedOver"][0]["dir"], newer.display().to_string());
        assert_eq!(
            json["passedOver"][0]["source"],
            "the owner's App directory under this workspace"
        );
        assert_eq!(json["passedOver"][0]["credential"]["ageSeconds"], 600);
        assert_eq!(json["passedOver"][1]["dir"], expired.display().to_string());
        assert_eq!(
            json["passedOver"][1]["source"],
            "the owner's App directory under the primary root"
        );
        assert_eq!(json["passedOver"][1]["credential"]["ageSeconds"], 1200);

        // The first candidate's `hosts.yml` vanished between the lookup and
        // the report (a concurrent refresh replacing the directory), so its
        // credential is unreadable: the entry stays, paired with `null`, and
        // the second entry keeps its own credential (#15124).
        let kept =
            crate::credential_preflight::published_credential(&expired, published + minutes(30))
                .unwrap();
        let view = WriterView {
            repository: Some(repo.to_owned()),
            owner: Some("acme-14936".to_owned()),
            primary_root: Some(primary.path().to_path_buf()),
            primary_root_source: "LOOM_MACHINE_CHECKOUT",
            state: WriterState::Expired {
                passed_over: vec![
                    (newer.clone(), Source::WorkspaceOwner, None),
                    (expired.clone(), Source::PrimaryOwner, Some(kept)),
                ],
            },
        };
        let json = view.to_json();
        assert_eq!(json["passedOver"].as_array().map(Vec::len), Some(2), "{json}");
        assert_eq!(json["passedOver"][0]["dir"], newer.display().to_string());
        assert_eq!(json["passedOver"][0]["credential"], serde_json::Value::Null);
        assert_eq!(json["passedOver"][1]["dir"], expired.display().to_string());
        assert_eq!(json["passedOver"][1]["credential"]["ageSeconds"], 1200);
        std::fs::remove_dir_all(&newer).unwrap();

        // No writer published: the owner and the root looked under are named.
        std::fs::remove_dir_all(&expired).unwrap();
        let view = writer_view(
            seat.path(),
            Some(repo),
            &none,
            &read,
            Some(primary.path()),
            &down,
            published,
        );
        assert_eq!(view.state, WriterState::None);
        assert!(!view.admitted());
        let text = view.describe();
        assert_eq!(
            text,
            format!(
                "writer for {repo} (owner acme-14936): no writer was published for owner \
                 acme-14936 under the primary root or this workspace, and no GH_TOKEN is in this \
                 process; primary root {} (from the daemon's registered root)",
                primary.path().display()
            )
        );
        assert_eq!(view.to_json()["state"], "missing");
        assert_eq!(view.to_json()["dir"], serde_json::Value::Null);
        assert_eq!(view.to_json()["passedOver"], serde_json::Value::Null);

        // No repository to find a writer for, an ambient token, and a
        // non-GitHub forge each say so.
        let unresolved = writer_view(seat.path(), None, &none, &unread, None, &down, published);
        assert_eq!(unresolved.state, WriterState::Unresolved);
        assert_eq!(unresolved.primary_root_source, NO_PRIMARY_ROOT);
        assert!(unresolved
            .describe()
            .contains("the workspace origin cannot be read"));
        let ambient = writer_view(
            seat.path(),
            Some(repo),
            &env_of(&[("GH_TOKEN", "from-process")]),
            &unread,
            None,
            &down,
            published,
        );
        assert_eq!(ambient.state, WriterState::Ambient);
        assert_eq!(ambient.primary_root, None);
        assert_eq!(ambient.primary_root_source, NO_PRIMARY_ROOT);
        assert!(
            ambient
                .describe()
                .contains("its age is not measurable here"),
            "{}",
            ambient.describe()
        );
        let gitea = writer_view(
            seat.path(),
            Some("https://forge.example/acme-14936/widget"),
            &none,
            &unread,
            None,
            &down,
            published,
        );
        assert_eq!(gitea.state, WriterState::NotGithub);
        assert!(gitea.admitted());
    }

    // ---- #17921: the writer login a seat job is told -----------------------

    fn identity(
        app_id: &str,
        slug: Option<&str>,
        owners: &[&str],
    ) -> crate::forge_identity::Identity {
        crate::forge_identity::Identity {
            app_id: app_id.into(),
            slug: slug.map(str::to_owned),
            private_key_path: "/keys/app.pem".into(),
            owners: Some(owners.iter().map(|o| (*o).to_string()).collect()),
        }
    }

    fn sidecar(
        app_id: &str,
        role: crate::forge_identity::SidecarRole,
    ) -> crate::forge_identity::Sidecar {
        crate::forge_identity::Sidecar {
            app_id: app_id.into(),
            // The writer mint never learns its slug (#10571 leaves it null):
            // only the roster names it.
            slug: None,
            installation_id: "2".into(),
            owner: Some("acme".into()),
            role,
            expires_at: "2999-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn the_writer_login_is_the_rosters_slug_for_the_app_the_token_was_minted_as() {
        use crate::forge_identity::SidecarRole::{Reader, Writer};
        let roster = crate::forge_identity::Roster {
            writer: Some(identity("4486636", Some("loom-fleet-dispatch"), &[])),
            writers: vec![identity("77", Some("acme-org-writer"), &["acme"])],
            ..Default::default()
        };
        // A per-owner writer covers `acme`; the default writer covers the rest.
        assert_eq!(
            roster_writer_slug(&roster, "Acme", &sidecar("77", Writer)).as_deref(),
            Some("acme-org-writer")
        );
        assert_eq!(
            roster_writer_slug(
                &roster,
                "other",
                &crate::forge_identity::Sidecar {
                    owner: Some("other".into()),
                    ..sidecar("4486636", Writer)
                }
            )
            .as_deref(),
            Some("loom-fleet-dispatch")
        );
        // Another App's token under the owner's directory is not the writer.
        assert_eq!(roster_writer_slug(&roster, "acme", &sidecar("4486636", Writer)), None);
        assert_eq!(
            roster_writer_slug(&roster, "other", &sidecar("4486636", Writer)),
            None,
            "a token minted for a different owner"
        );
        // A reader's sidecar — what every pre-#10571 one reads as — proves no writer.
        assert_eq!(roster_writer_slug(&roster, "acme", &sidecar("77", Reader)), None);
        // A writer the roster gives no slug, or no roster at all.
        let mute = crate::forge_identity::Roster {
            writer: Some(identity("77", None, &["acme"])),
            ..Default::default()
        };
        assert_eq!(roster_writer_slug(&mute, "acme", &sidecar("77", Writer)), None);
        assert_eq!(
            roster_writer_slug(
                &crate::forge_identity::Roster::default(),
                "acme",
                &sidecar("77", Writer)
            ),
            None
        );
    }

    #[test]
    fn an_exec_is_told_its_writer_login_only_by_the_directory_its_token_was_read_from() {
        use crate::forge_identity::SidecarRole::Writer;
        let ws = published_owner_workspace("acme");
        let dir =
            crate::credential_preflight::github_app_gh_config_dir_for_owner(ws.path(), "acme");
        let side_path = dir.join(crate::forge_identity::SIDECAR);
        publish_test_writer(&dir, "1", SECRET);
        let roster = crate::forge_identity::Roster {
            writer: Some(identity("1", Some("loom-fleet-dispatch"), &[])),
            ..Default::default()
        };
        let repo = "https://github.com/acme/widget";
        let env = env_of(&[]);
        let read = |_: &Path| Some(SECRET.to_owned());
        let auth = ExecAuth::resolve_with(ws.path(), repo, &env, &read);
        assert_eq!(auth.writer_login(&roster).as_deref(), Some("loom-fleet-dispatch"));
        // The token could not be read: a matching directory proves nothing.
        let unreadable = ExecAuth::resolve_with(ws.path(), repo, &env, &|_| None);
        assert_eq!(unreadable.writer_login(&roster), None);
        // A token the process already carried names no App.
        let forwarded = ExecAuth::resolve_with(
            ws.path(),
            repo,
            &env_of(&[("GH_TOKEN", "ghs_from_process")]),
            &|_| panic!("read a token the process already carries"),
        );
        assert_eq!(forwarded.writer_login(&roster), None);
        // In the other half of a rotation, gh can already return the new
        // token while the directory still carries the old App's sidecar.
        let rotated_read = |_: &Path| Some("ghs_test_rotated".to_owned());
        let next = ExecAuth::resolve_with(ws.path(), repo, &env, &rotated_read);
        assert_eq!(next.writer_login(&roster), None);
        // Rotation after capture: both the roster and the directory now say
        // App 2, but this job still holds App 1's token.
        publish_test_writer(&dir, "2", "ghs_test_rotated");
        let next_roster = crate::forge_identity::Roster {
            writer: Some(identity("2", Some("next-writer"), &[])),
            ..Default::default()
        };
        assert_eq!(auth.writer_login(&next_roster), None);
        assert_eq!(next.writer_login(&next_roster).as_deref(), Some("next-writer"));

        // A pre-binding writer sidecar still describes an accounting bucket.
        crate::forge_identity::sidecar::write_sidecar(&dir, &sidecar("1", Writer)).unwrap();
        assert_eq!(auth.writer_login(&roster), None);
        // No sidecar beside the token: unknown, never assumed.
        std::fs::remove_file(&side_path).unwrap();
        let bare = ExecAuth::resolve_with(ws.path(), repo, &env, &read);
        assert!(bare.resolved(), "the token itself is still forwarded");
        assert_eq!(bare.writer_login(&roster), None);
    }

    /// #17932: the launch line states whole minutes, flags a short start, and
    /// never carries the token.
    #[test]
    fn job_start_life_states_minutes_and_never_the_token() {
        const TOKEN: &str = "ghs_lifeTESTONLY17932";
        let owner = "acme-life-17932";
        let ws = published_owner_workspace(owner);
        let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(ws.path(), owner);
        publish_test_writer(&dir, "1", TOKEN);
        let repo = format!("https://github.com/{owner}/widget");
        let auth = ExecAuth::resolve_with(ws.path(), &repo, &|_| None, &|_| Some(TOKEN.into()));
        let expiry: SystemTime = chrono::DateTime::parse_from_rfc3339("2999-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc)
            .into();
        let line = |left: u64| {
            auth.job_start_life(expiry - Duration::from_secs(left))
                .unwrap()
        };
        assert!(line(45 * 60).ends_with("45 min left"), "{}", line(45 * 60));
        assert!(line(45 * 60 - 1).contains("44 min left, below the 45 min target"));
        assert!(!line(60).contains(TOKEN));
        // Bytes the sidecar does not describe have no known expiry.
        let other = ExecAuth::resolve_with(ws.path(), &repo, &|_| None, &|_| Some("ghs_x".into()));
        assert!(other.job_start_life(expiry).unwrap().contains("unknown"));
        // A token from the environment is forwarded unread, its life unknown.
        for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
            let env = env_of(&[(name, TOKEN)]);
            let never = |_: &Path| -> Option<String> { panic!("read a credential") };
            let ambient = ExecAuth::resolve_with(ws.path(), &repo, &env, &never);
            let line = ambient.job_start_life(expiry).unwrap();
            assert!(line.contains("unknown") && !line.contains(TOKEN), "{line}");
        }
        // Nothing resolved here, nothing to state.
        let none = ExecAuth::resolve_with(ws.path(), &repo, &|_| None, &|_| None);
        assert_eq!(none.job_start_life(expiry), None);
    }
}
