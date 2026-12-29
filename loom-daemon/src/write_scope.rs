//! Loom writes only to repositories it manages (#9548).
//!
//! # Why
//!
//! Loom has to be able to work on any public repository, and GitHub lets any
//! account comment on any public issue. So an installation that resolves the
//! wrong repository does not fail: its label edits are refused, but its
//! comments land, carrying well-formed Loom control markers onto a repository
//! whose own control plane is somebody else's. That is what #9548 observed.
//!
//! The wrong repository comes from `gh`'s base-repo resolution, not from any
//! explicit choice (see [`target`]): every daemon pass runs `gh` in the
//! checkout without `--repo`, and the shell helpers use `{owner}/{repo}` or
//! `gh repo view`, all of which prefer an `upstream` remote over `origin`. A
//! fork checkout therefore reads and writes the upstream project. And nothing
//! asked whether the resolved repository was one this installation manages or
//! could write to.
//!
//! # The rule
//!
//! A write to `OWNER/REPO` is allowed only when all of these hold:
//!
//! 1. **The target is what the caller meant.** With no explicit repository,
//!    the one `gh` will resolve from the checkout must be that checkout's
//!    `origin`. A checkout whose `gh` target is an `upstream` (or a
//!    `gh repo set-default` pin elsewhere, or a foreign `GH_REPO`) is refused
//!    rather than silently redirected, because its *reads* go there too: a
//!    verdict computed from upstream PR #N must not be posted to origin #N.
//! 2. **The repository is managed.** It is the `origin` of a workspace in this
//!    daemon's registry, or of the Loom-installed checkout the call runs in.
//! 3. **The credential can write it.** The credential that would carry the
//!    write has WRITE or better ([`probe`]), probed once per repository per
//!    [`probe::ttl`].
//!
//! Anything unverifiable is a refusal. Reads are never gated.
//!
//! # Where it is enforced
//!
//! - [`gate_root`] at the top of every per-workspace daemon pass that writes
//!   (claim and quarantine reconciliation, star liveness, sweep dispatch, and
//!   every scheduled role tick), which is also where the refusal is logged,
//!   once per change of reason.
//! - [`repo_writable`] before the workspace resync (#10718) takes a repo's
//!   claim: its target is the workspace's `origin`, named explicitly.
//! - `loom-daemon forge may-write` for shell, wrapped by `loom_write_repo` in
//!   `defaults/scripts/lib/forge-helpers.sh`; the `forge issue|pr` write
//!   passthroughs and the auto-merge verbs vet with it before they run.
//! - `tests::daemon_write_paths_are_scoped` fails when a new daemon file
//!   issues a forge write without being reviewed into its list, and
//!   `tests::shell_write_paths_are_vetted` does the same for `defaults/scripts`.
//!
//! See `defaults/docs/comment-trust.md` § "Loom writes only to repos it
//! manages".

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub(crate) mod probe;
mod probe_snapshot;
pub(crate) mod target;

use probe::{Permission, PermissionProbe};
use target::GhTarget;

use crate::credential_preflight::GithubAppOutcome;
use crate::telemetry::kinds::write_scope_refused::{RefusalClass, WriteScopeRefusedRecord};

/// The answer to "may this installation write here?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Yes; the `owner/repo` the write must name explicitly.
    Allow(String),
    /// No; why, for the log line or stderr.
    Deny(String),
}

impl Verdict {
    #[must_use]
    pub fn is_allowed(&self) -> bool {
        matches!(self, Verdict::Allow(_))
    }
}

fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The inputs a decision needs, already gathered.
pub(crate) struct Inputs<'a> {
    /// The repository the write would land on.
    pub(crate) target: Option<GhTarget>,
    /// Whether the target was named explicitly (`--repo`) rather than resolved
    /// from the checkout.
    pub(crate) explicit: bool,
    /// Whether attended scope is available for an explicit selection (#17347).
    pub(crate) attended_explicit: bool,
    /// The checkout's `origin`, when it has one.
    pub(crate) origin: Option<&'a str>,
    /// Is this repository managed? Lazily evaluated: most calls never need
    /// the registry scan.
    pub(crate) managed: &'a dyn Fn(&str) -> bool,
}

/// A verdict with the closed refusal class behind a `Deny`, so telemetry never
/// parses the reason sentence (#12168).
pub(crate) struct Decision {
    pub(crate) verdict: Verdict,
    /// `Some` exactly when `verdict` is a `Deny`.
    pub(crate) class: Option<RefusalClass>,
    /// The `owner/repo` the decision was about, when known.
    pub(crate) repo: Option<String>,
}

impl Decision {
    fn deny(class: RefusalClass, repo: Option<&str>, why: String) -> Self {
        Decision {
            verdict: Verdict::Deny(why),
            class: Some(class),
            repo: repo.map(str::to_owned),
        }
    }
}

/// The pure decision (rules 1-3 in the module docs), for the tests; production
/// keeps the refusal class ([`decide_classified`]).
#[cfg(test)]
pub(crate) fn decide(inputs: &Inputs<'_>, probe: &dyn PermissionProbe) -> Verdict {
    decide_classified(inputs, probe).verdict
}

/// [`decide`] plus the refusal class and the repository the decision is about.
pub(crate) fn decide_classified(inputs: &Inputs<'_>, probe: &dyn PermissionProbe) -> Decision {
    let Some(target) = &inputs.target else {
        return Decision::deny(
            RefusalClass::NoTarget,
            None,
            "no target repository: the checkout has no GitHub remote and none was named".into(),
        );
    };
    let repo = Some(target.nwo.as_str());
    if !inputs.explicit {
        match inputs.origin {
            Some(o) if eq(o, &target.nwo) => {}
            Some(o) => {
                return Decision::deny(
                    RefusalClass::TargetMismatch,
                    repo,
                    format!(
                        "gh resolves this checkout to {} (via {}), not its origin {o}; Loom will \
                         not read from one repository and write to another. Pin it with \
                         `gh repo set-default {o}` if origin is the repository Loom manages",
                        target.nwo, target.via
                    ),
                )
            }
            None => {
                return Decision::deny(
                    RefusalClass::TargetMismatch,
                    repo,
                    format!(
                        "the checkout has no origin remote, so {} (via {}) cannot be confirmed \
                         as the repository it manages",
                        target.nwo, target.via
                    ),
                )
            }
        }
    }
    if !(inputs.attended_explicit && inputs.explicit) && !(inputs.managed)(&target.nwo) {
        return Decision::deny(
            RefusalClass::UnmanagedRepo,
            repo,
            format!(
                "{} is not a repository this installation manages (not the origin of a \
                 registered workspace or of this Loom checkout)",
                target.nwo
            ),
        );
    }
    // The waiver leaves the probe as the only repository check, so it must be
    // a current answer, not a cached or stale-graced WRITE (#17347).
    let answer = if inputs.attended_explicit && inputs.explicit {
        probe.current_permission(&target.nwo)
    } else {
        probe.permission(&target.nwo)
    };
    match answer {
        Permission::Write => Decision {
            verdict: Verdict::Allow(target.nwo.clone()),
            class: None,
            repo: Some(target.nwo.clone()),
        },
        Permission::Insufficient(what) => {
            let class = if what == probe::NOT_IN_INSTALLATION {
                RefusalClass::NotInInstallation
            } else {
                RefusalClass::InsufficientPermission
            };
            let hint = if class == RefusalClass::NotInInstallation {
                not_in_installation_hint(&target.nwo)
            } else {
                String::new()
            };
            Decision::deny(
                class,
                repo,
                format!(
                    "the credential in use cannot write to {} ({what}); Loom writes need \
                     WRITE{hint}",
                    target.nwo
                ),
            )
        }
        Permission::Unknown(why) => Decision::deny(
            RefusalClass::Unverifiable,
            repo,
            format!(
                "could not verify write permission on {} ({why}); refusing rather than guessing",
                target.nwo
            ),
        ),
    }
}

/// The sanctioned way forward when the refusal is [`RefusalClass::NotInInstallation`]
/// (#13978): the guard stays as it is, but an agent that only needs to *file an
/// issue* on a public repo the App is not installed on must not park the report
/// as "needs an operator". Interim, until the typed `github-write` operation with a
/// target-repo allowlist (2AMLogic/2am#7455) ships and this points there instead.
fn not_in_installation_hint(nwo: &str) -> String {
    format!(
        "; to file an issue there, run `gh issue create -R {nwo}` (the process `gh` \
         credential; interim route, see defaults/docs/gh-issue-create-rest-fallback.md) \
         instead of parking the report for an operator"
    )
}

enum RemoteLookup<'a> {
    /// Membership can reuse remotes for any dispatch writer.
    Membership,
    /// None means dispatch is using the process credential.
    Dispatch(Option<&'a Path>),
}

/// Reuse remotes across dispatch ticks while the checkout and its Git config
/// are current. Re-registering the same path can keep the same owner and writer.
fn remotes_cached(root: &Path, lookup: RemoteLookup<'_>) -> Vec<target::Remote> {
    use crate::git_utils::checkout_facts::ConfigWatch;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct Entry {
        remotes: Vec<target::Remote>,
        config: Arc<ConfigWatch>,
        writer: Option<PathBuf>,
        read_at: Instant,
    }

    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Entry>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let cached = cache.lock().ok().and_then(|m| m.get(root).cloned());
    let config = if let Some(entry) = cached.filter(|e| e.config.still_valid(root)) {
        let writer_changed =
            matches!(lookup, RemoteLookup::Dispatch(writer) if writer != entry.writer.as_deref());
        if !writer_changed && entry.read_at.elapsed() < Duration::from_secs(60) {
            return entry.remotes.clone();
        }
        // The writer or TTL changed, but the same config files still apply.
        Some(Arc::clone(&entry.config))
    } else {
        ConfigWatch::capture(root, Duration::from_secs(10)).map(Arc::new)
    };
    let remotes = target::read_remotes(root);
    if let (Some(config), Ok(mut map)) = (config, cache.lock()) {
        let writer = match lookup {
            RemoteLookup::Dispatch(writer) => writer.map(Path::to_path_buf),
            RemoteLookup::Membership => map.get(root).and_then(|entry| entry.writer.clone()),
        };
        map.insert(
            root.to_owned(),
            Arc::new(Entry {
                remotes: remotes.clone(),
                config,
                writer,
                read_at: Instant::now(),
            }),
        );
    }
    remotes
}

/// Is `repo` the origin of a registered workspace, or of `checkout` when that
/// checkout has Loom installed?
pub(crate) fn is_managed(checkout: &Path, checkout_origin: Option<&str>, repo: &str) -> bool {
    if checkout.join(".loom").is_dir() && checkout_origin.is_some_and(|o| eq(o, repo)) {
        return true;
    }
    let checkout = crate::workspace_registry::normalize_path(checkout);
    crate::workspace_registry::WorkspaceRegistry::load_effective_roots(&checkout)
        .iter()
        .any(|root| {
            if root == &checkout {
                checkout_origin.is_some_and(|origin| eq(origin, repo))
            } else {
                // Membership only needs the other checkout's remotes.
                target::origin_nwo(&remotes_cached(root, RemoteLookup::Membership))
                    .is_some_and(|origin| eq(&origin, repo))
            }
        })
}

/// Where a `gh pr merge` a command line would execute is aimed, as far as
/// this installation can say without a forge call (#17950).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeTarget {
    /// The `owner/repo`, which this installation manages ([`is_managed`]),
    /// and how the merge was aimed at it.
    Managed { nwo: String, via: String },
    /// The `owner/repo`, which it does not.
    Unmanaged { nwo: String, via: String },
    /// Could not be worked out: a non-literal `cd` or `--repo`, a directory
    /// with no readable remote, or a merge whose directory could not be
    /// followed.
    Unknown,
}

/// The [`MergeTarget`] of every `gh pr merge` in `command`, in source order;
/// empty when it executes none and the analysis finished. `cwd` is the
/// directory the command starts in.
///
/// The repository is what `gh` would resolve there ([`target::gh_target`]) or
/// what `--repo` names, and whether it is managed is [`is_managed`]: the rule
/// `merge-pr.sh` is held to. However the merge was aimed, it is managed if it
/// is from either the merge's checkout or the session's. No permission is
/// probed; only the message is chosen here, the merge is denied either way.
pub(crate) fn merge_targets(command: &str, cwd: &Path) -> Vec<MergeTarget> {
    use crate::role_tool_policy::command_match::MergeAim;
    let home = std::env::var("HOME").ok();
    let gh_repo = std::env::var("GH_REPO").ok();
    let session = Checkout::at(cwd);
    crate::role_tool_policy::command_match::merge_aims(command, home.as_deref(), cwd)
        .into_iter()
        .map(|aim| match aim {
            MergeAim::Repo(text, dir) => {
                let Some(nwo) = target::nwo_from_repo_arg(&text) else {
                    return MergeTarget::Unknown;
                };
                let via = format!("--repo {text}");
                // `merge-pr.sh` may be run where the merge would have run or
                // from the session: either checkout managing it is a route.
                let execution = dir.and_then(|d| d.canonicalize().ok());
                let execution = execution.map(|d| Checkout::at(&d));
                if session.manages(&nwo) || execution.as_ref().is_some_and(|c| c.manages(&nwo)) {
                    MergeTarget::Managed { nwo, via }
                } else if execution.is_some() {
                    MergeTarget::Unmanaged { nwo, via }
                } else {
                    // Where it runs is unresolved: that checkout may manage it.
                    MergeTarget::Unknown
                }
            }
            MergeAim::Dir(path) => {
                // The physical directory is the one `git` and `gh` see.
                let Ok(real) = path.canonicalize() else {
                    return MergeTarget::Unknown;
                };
                let remotes = target::read_remotes(&real);
                let Some(origin) = remotes.iter().find(|remote| remote.name == "origin") else {
                    return MergeTarget::Unknown;
                };
                // The local resolver approximates gh's host using origin.
                // With multiple hosts, that could discard the actual target.
                if remotes.iter().any(|remote| remote.host != origin.host) {
                    return MergeTarget::Unknown;
                }
                let Some(t) = target::gh_target(&remotes, gh_repo.as_deref()) else {
                    return MergeTarget::Unknown;
                };
                // A wrapper can drop an inherited `GH_REPO` (`env -i`,
                // `sudo`, `unset`): name a target only if it changes nothing.
                if !target::gh_target(&remotes, None)
                    .is_some_and(|own| own.nwo.eq_ignore_ascii_case(&t.nwo))
                {
                    return MergeTarget::Unknown;
                }
                let via = format!("from {} via {}", path.display(), t.via);
                let nwo = t.nwo;
                if session.manages(&nwo) || Checkout::at(&real).manages(&nwo) {
                    MergeTarget::Managed { nwo, via }
                } else {
                    MergeTarget::Unmanaged { nwo, via }
                }
            }
            MergeAim::Unknown => MergeTarget::Unknown,
        })
        .collect()
}

/// A checkout as [`is_managed`] is asked about it.
struct Checkout {
    root: PathBuf,
    origin: Option<String>,
}

impl Checkout {
    fn at(dir: &Path) -> Self {
        let root = checkout_root(dir);
        let origin = target::origin_nwo(&target::read_remotes(&root));
        Self { root, origin }
    }

    fn manages(&self, nwo: &str) -> bool {
        is_managed(&self.root, self.origin.as_deref(), nwo)
    }
}

/// The Loom checkout containing `dir` (a linked worktree resolves to its main
/// checkout, which carries the same remotes), or `dir` itself.
fn checkout_root(dir: &Path) -> PathBuf {
    crate::repo_root::find_repo_root(dir).unwrap_or_else(|| dir.to_path_buf())
}

/// The `gh` a write runs when its caller names none: `LOOM_GH_BIN`, else
/// `gh` on `PATH`. Callers that carry their own `gh` (a pass's `gh_bin`, a
/// sweep config's) use the `_with` gates, so the permission probe runs the
/// same binary, and so the same credential, as the writes it vets.
#[must_use]
pub fn default_gh() -> PathBuf {
    PathBuf::from(crate::gh_invocation::gh_bin())
}

/// `loom-daemon forge may-write`: may a write from `cwd` go to `repo` (or,
/// with no `repo`, to whatever `gh` would resolve there)?
///
/// The credential probed is the one a `gh` call run from `cwd` against
/// `repo` carries ([`crate::credential_preflight::gh_config_dir_for_call`],
/// the rule the `gh` facade applies to the write itself): the per-owner
/// writer registered for `cwd` or for `repo`'s owner, else this process's
/// own environment. In a CLI process nothing is registered, so that is the
/// process's credential, which is what the calling script's `gh` will use.
/// In the daemon it is the item owner's writer, never the workspace-root
/// owner's (#12606).
///
/// A refusal emits a `write_scope.refused` record (call site
/// `may_write_from`; a no-op without an ops sink, so CLI processes export
/// nothing). [`may_write_from_at`] names the call site.
///
/// The `loom-daemon forge may-write` *command* does not call this directly:
/// it layers the per-owner writer establishment on top
/// ([`may_write_decision_cli`], #13929).
#[must_use]
pub fn may_write_from(cwd: &Path, repo: Option<&str>) -> Verdict {
    may_write_from_at(cwd, repo, "may_write_from")
}

/// [`may_write_from`], naming the call site `what` on a refusal's
/// `write_scope.refused` record.
#[must_use]
pub fn may_write_from_at(cwd: &Path, repo: Option<&str>, what: &str) -> Verdict {
    let (decision, credential_dir) = may_write_decision(cwd, repo, &default_gh());
    if !decision.verdict.is_allowed() {
        emit_refused(cwd, credential_dir.as_deref(), &decision, what);
    }
    decision.verdict
}

/// `loom-daemon forge may-write` (#13929): the bare probe under #12606's
/// credential-selection rule **plus** the per-owner writer route. In a CLI
/// process nothing has registered a per-owner credential, so
/// [`may_write_from`] answers for the ambient credential alone — a false
/// "cannot write" whenever only a `forge.identities.writers[]` entry covers
/// the target owner, exactly the answer agents are told to trust before
/// writing. Before probing, this mints the owner's writer credential the way
/// `forge token` does (`mint`, given the roster identity and the target
/// `owner/repo`), publishes and registers it, so the existing probe (and the
/// credential-selection rule) run unchanged and vet the credential the
/// mintable write would carry. An owner only the default writer covers — or
/// one no writer covers — is never minted for: its answer stays today's
/// ambient probe, and a Gitea forge is untouched (`writers[]` is a GitHub
/// roster).
///
/// `workspace` is the roster and publication root (`forge token`'s
/// [`crate::cli::forge_identity_cmd::workspace`]: the main checkout of
/// `cwd`); `gh` the binary the probe runs. The daemon's own gates never call
/// this: their credential is already registered, so their
/// [`may_write_from`]-equivalent answers are unchanged.
///
/// When the covered owner's mint failed, the verdict is still computed
/// against the ambient credential (fail closed, unchanged) — but a `Deny`
/// names the mint failure instead of leaving the ambient credential's
/// "not in this App installation" as the whole answer.
pub(crate) fn may_write_decision_cli(
    cwd: &Path,
    repo: Option<&str>,
    gh: &Path,
    workspace: &Path,
    mint: &dyn Fn(&crate::forge_identity::Identity, &str) -> GithubAppOutcome,
) -> Verdict {
    let mint_failure = establish_owner_writer(cwd, repo, workspace, mint);
    let (decision, credential_dir) = may_write_decision(cwd, repo, gh);
    if !decision.verdict.is_allowed() {
        emit_refused(cwd, credential_dir.as_deref(), &decision, "may_write_from");
    }
    let mut verdict = decision.verdict;
    if let (Verdict::Deny(why), Some((owner, reason))) = (&mut verdict, mint_failure) {
        why.push_str(&format!(
            "; a per-owner writer covers {owner} but could not mint a credential ({reason})"
        ));
    }
    verdict
}

/// The `owner/repo` a `forge may-write` call targets, resolved exactly as
/// [`may_write_decision`] resolves it: the explicit argument, else what `gh`
/// resolves from the checkout. The establishment step must name the same
/// repository the probe vets, or the credential it registers would cover a
/// different owner than the decision reads.
fn target_nwo_for(cwd: &Path, repo: Option<&str>) -> Option<String> {
    match repo.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => target::nwo_from_repo_arg(r),
        None => {
            let root = checkout_root(cwd);
            let remotes = target::read_remotes(&root);
            target::gh_target(&remotes, std::env::var("GH_REPO").ok().as_deref()).map(|t| t.nwo)
        }
    }
}

/// The `owner/repo` an unqualified `gh api repos/{owner}/{repo}` call from
/// `cwd` lands on: `LOOM_REPO` (the invocation facade hands it to `gh` as
/// `GH_REPO`), else `GH_REPO`, else the base repository `gh` picks from the
/// checkout ([`target::gh_target`]). No forge call. The fleet write route
/// names the same repository its read used (#14464).
pub(crate) fn read_target(cwd: &Path) -> Option<String> {
    let env = ["LOOM_REPO", "GH_REPO"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok())
        .filter(|v| !v.trim().is_empty());
    read_target_in(&checkout_root(cwd), env.as_deref())
}

fn read_target_in(root: &Path, gh_repo_env: Option<&str>) -> Option<String> {
    let remotes = target::read_remotes(root);
    target::gh_target(&remotes, gh_repo_env).map(|t| t.nwo)
}

/// Mint, publish and register the target owner's `forge.identities.writers[]`
/// credential in this process, the establishment behind
/// [`may_write_decision_cli`]. `Ok(())` when the credential is (or already
/// was) established — or when there is nothing to establish: no target, a
/// Gitea forge, or an owner no `writers[]` entry covers (mirroring
/// `cross_owner::register_plan`'s registration minus the refresh source,
/// which only a daemon's tick reads). `Some((owner, reason))` when a writer
/// covers the owner but the mint or the publish failed.
fn establish_owner_writer(
    cwd: &Path,
    repo: Option<&str>,
    workspace: &Path,
    mint: &dyn Fn(&crate::forge_identity::Identity, &str) -> GithubAppOutcome,
) -> Option<(String, String)> {
    if crate::forge_cmd::detect_forge(Some(&checkout_root(cwd)))
        == crate::forge_cmd::ForgeType::Gitea
    {
        return None;
    }
    let nwo = target_nwo_for(cwd, repo)?;
    let owner = crate::credential_preflight::owner_of_nwo(&nwo).to_string();
    if owner.is_empty() {
        return None;
    }
    // Already established in this process (a daemon, or an earlier
    // establishment in this one): the probe finds it through the normal
    // selection rule, and re-minting would only race it.
    if crate::credential_preflight::gh_config_dir_for_owner_slug(&nwo).is_some() {
        return None;
    }
    let roster = crate::forge_identity::resolve(workspace);
    let writer = crate::forge_identity::per_owner_writer_for(&roster, &owner)?;
    let owner_dir =
        crate::credential_preflight::github_app_gh_config_dir_for_owner(workspace, &owner);
    match mint(writer, &nwo) {
        ref outcome @ GithubAppOutcome::Minted {
            ref app_id,
            ref installation_id,
            ..
        } => match crate::credential_preflight::publish_outcome(&owner_dir, outcome, &nwo) {
            Ok(()) => {
                // The owner-slug key covers an explicit `--repo`; the root key
                // (what `gh_config_dir_for_call` checks first) also covers a
                // call with no `--repo`, whose target came from the checkout.
                crate::credential_preflight::register_owner_gh_config_dir(&owner, &owner_dir);
                crate::credential_preflight::register_root_gh_config_dir(cwd, &owner_dir);
                log::info!(
                    "write_scope: established the per-owner writer credential for {owner} \
                     (app {app_id} installation {installation_id}) for `forge may-write` — \
                     #13929"
                );
                None
            }
            Err(e) => Some((
                owner,
                format!("minted but could not publish to {}: {e}", owner_dir.display()),
            )),
        },
        GithubAppOutcome::NotConfigured => {
            Some((owner, "the writer App is not configured on this host".into()))
        }
        GithubAppOutcome::Error(reason) => Some((owner, reason)),
    }
}

/// [`may_write_from_at`] for an attended operator resolution (#17347).
/// `repo` pins the target used for I/O. `explicit` tracks whether the
/// operator named it, independently of how the forge receives the target.
/// The caller enforces its mode's attendance requirements (terminal
/// confirmation, signed attestation, or an explicit attended session), and
/// this function independently checks for dispatched-run markers.
///
/// Operator workstations do not clone or daemon-register every fleet
/// repository locally, so an explicit `OWNER/REPO` from an attended session
/// does not require local workspace-registry membership (rule 2); rule 3
/// (`Permission::Write` under the resolved credential) still vets the target,
/// so a third-party public repository without `WRITE` permission is still
/// refused. Whenever `repo` is omitted or any dispatched-run marker is set,
/// full [`may_write_from_at`] (including rule 1 `origin` match and rule 2
/// `is_managed`) applies unchanged.
#[must_use]
pub(crate) fn may_write_resolve_from_at(
    cwd: &Path,
    repo: Option<&str>,
    explicit: bool,
    what: &str,
) -> Verdict {
    let selection = RepoSelection::from_arg(repo, explicit);
    let attended = crate::operator_decision::resolve::attended_explicit_allowed(
        crate::operator_decision::resolve::dispatched_marker(),
    );
    let (decision, credential_dir, _) =
        may_write_decision_conn_mode(cwd, selection, &default_gh(), attended);
    if !decision.verdict.is_allowed() {
        emit_refused(cwd, credential_dir.as_deref(), &decision, what);
    }
    decision.verdict
}

/// [`may_write_from`]'s decision, run through `gh`, and the per-owner
/// credential directory it probed (`None`: the process's own).
pub(crate) fn may_write_decision(
    cwd: &Path,
    repo: Option<&str>,
    gh: &Path,
) -> (Decision, Option<PathBuf>) {
    let (decision, credential_dir, _) = may_write_decision_conn(cwd, repo, gh);
    (decision, credential_dir)
}

/// [`may_write_decision`] plus the Gitea connection the probe resolved and
/// vetted (`None` off Gitea or when it could not resolve) — the one a vetted
/// write must carry (#14940).
pub(crate) fn may_write_decision_conn(
    cwd: &Path,
    repo: Option<&str>,
    gh: &Path,
) -> (Decision, Option<PathBuf>, Option<crate::forge_cmd::GiteaConfig>) {
    may_write_decision_conn_mode(cwd, RepoSelection::from_arg(repo, true), gh, false)
}

enum RepoSelection<'a> {
    Unpinned,
    Explicit(&'a str),
    Inferred(&'a str),
}

impl<'a> RepoSelection<'a> {
    fn from_arg(repo: Option<&'a str>, explicit: bool) -> Self {
        match repo.map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) if explicit => Self::Explicit(r),
            Some(r) => Self::Inferred(r),
            None => Self::Unpinned,
        }
    }
}

fn may_write_decision_conn_mode(
    cwd: &Path,
    selection: RepoSelection<'_>,
    gh: &Path,
    attended_explicit_allowed: bool,
) -> (Decision, Option<PathBuf>, Option<crate::forge_cmd::GiteaConfig>) {
    let root = checkout_root(cwd);
    let remotes = target::read_remotes(&root);
    let origin = target::origin_nwo(&remotes);
    let explicit = matches!(selection, RepoSelection::Explicit(_));
    let target = match selection {
        RepoSelection::Explicit(r) | RepoSelection::Inferred(r) => {
            match target::nwo_from_repo_arg(r) {
                Some(nwo) => Some(GhTarget {
                    nwo,
                    via: if explicit {
                        "--repo"
                    } else {
                        "resolved checkout"
                    }
                    .into(),
                }),
                None => {
                    return (
                        Decision::deny(
                            RefusalClass::NoTarget,
                            None,
                            format!("`{r}` is not an OWNER/REPO"),
                        ),
                        None,
                        None,
                    )
                }
            }
        }
        RepoSelection::Unpinned => {
            target::gh_target(&remotes, std::env::var("GH_REPO").ok().as_deref())
        }
    };
    // #12606: the write carries the credential the facade resolves for its
    // cwd and its explicit target; vet that one, not the process's.
    // A pinned slug is passed to the forge as the request target even if
    // policy must treat the selection as implicit.
    let pinned_nwo = match selection {
        RepoSelection::Unpinned => None,
        _ => target.as_ref().map(|t| t.nwo.as_str()),
    };
    let credential_dir = crate::credential_preflight::gh_config_dir_for_call(Some(cwd), pinned_nwo);
    let managed = |r: &str| is_managed(&root, origin.as_deref(), r);
    let (probe, connection) = probe_for_conn(&root, credential_dir.clone(), gh);
    let decision = decide_classified(
        &Inputs {
            target,
            explicit,
            attended_explicit: attended_explicit_allowed,
            origin: origin.as_deref(),
            managed: &managed,
        },
        probe.as_ref(),
    );
    (decision, credential_dir, connection)
}

/// [`may_write_from`] plus the Gitea connection its probe vetted (#14940), so
/// the write that follows carries exactly that connection.
#[must_use]
pub fn may_write_from_with_connection(
    cwd: &Path,
    repo: Option<&str>,
) -> (Verdict, Option<crate::forge_cmd::GiteaConfig>) {
    let (decision, credential_dir, connection) = may_write_decision_conn(cwd, repo, &default_gh());
    if !decision.verdict.is_allowed() {
        emit_refused(cwd, credential_dir.as_deref(), &decision, "may_write_from");
    }
    (decision.verdict, connection)
}

/// The production probe for writes made from `root` under `config_dir` (a
/// per-owner `GH_CONFIG_DIR`; `None` is this process's own credential). On
/// Gitea the same cache wraps a [`probe::GiteaProbe`] (rule 3 against Gitea's
/// own API, #9699); when its connection cannot even resolve, the probe
/// answers `Unknown` and the decision refuses — the fail-closed rule.
fn probe_for(root: &Path, config_dir: Option<PathBuf>, gh: &Path) -> Box<dyn PermissionProbe> {
    probe_for_conn(root, config_dir, gh).0
}

/// [`probe_for`] plus the Gitea connection the probe resolved (`None` off
/// Gitea), so a caller can write with the connection that was vetted.
fn probe_for_conn(
    root: &Path,
    config_dir: Option<PathBuf>,
    gh: &Path,
) -> (Box<dyn PermissionProbe>, Option<crate::forge_cmd::GiteaConfig>) {
    if crate::forge_cmd::detect_forge(Some(root)) == crate::forge_cmd::ForgeType::Gitea {
        // The Gitea probe names its own key space (forge + base URL +
        // connection digest); an unresolved connection has none and is never
        // cached or graced.
        let inner = probe::GiteaProbe::for_root(root);
        let connection = inner.connection();
        return (
            Box::new(probe::Cached {
                inner,
                key_dir: config_dir,
            }),
            connection,
        );
    }
    (
        Box::new(probe::Cached {
            inner: probe::GhProbe::new(gh.to_path_buf(), config_dir.clone()),
            key_dir: config_dir,
        }),
        None,
    )
}

/// Resolve the target remotes and permission probe under the same writer.
fn root_remotes_and_probe(
    root: &Path,
    gh: &Path,
) -> (Vec<target::Remote>, Box<dyn PermissionProbe>) {
    let writer = crate::credential_preflight::gh_config_dir_for_root(root);
    (
        remotes_cached(root, RemoteLookup::Dispatch(writer.as_deref())),
        probe_for(root, writer, gh),
    )
}

/// May the daemon's per-workspace passes write from `root`? The target is
/// what their `gh` calls resolve (never an explicit repo), under `root`'s own
/// credential; a machine-wide `LOOM_REPO` override, which their `gh api`
/// calls honour, must pass on its own too. The probe runs [`default_gh`].
#[must_use]
pub fn root_writable(root: &Path) -> Verdict {
    root_writable_with(root, &default_gh())
}

/// [`root_writable`] with the permission probe run through `gh`, the binary
/// the caller's own writes use.
#[must_use]
pub fn root_writable_with(root: &Path, gh: &Path) -> Verdict {
    root_writable_with_at(root, gh, "root_writable")
}

/// [`root_writable_with`], naming the call site `what` on a refusal's
/// `write_scope.refused` record.
#[must_use]
pub fn root_writable_with_at(root: &Path, gh: &Path, what: &str) -> Verdict {
    let decision = root_decision_with(root, gh);
    if !decision.verdict.is_allowed() {
        let dir = crate::credential_preflight::gh_config_dir_for_root(root);
        emit_refused(root, dir.as_deref(), &decision, what);
    }
    decision.verdict
}

/// [`root_writable_with`], keeping the refusal class for [`gate`].
fn root_decision_with(root: &Path, gh: &Path) -> Decision {
    let (remotes, probe) = root_remotes_and_probe(root, gh);
    let origin = target::origin_nwo(&remotes);
    let managed = |r: &str| is_managed(root, origin.as_deref(), r);
    let gh_repo = std::env::var("GH_REPO").ok();
    let decision = decide_classified(
        &Inputs {
            target: target::gh_target(&remotes, gh_repo.as_deref()),
            explicit: false,
            attended_explicit: false,
            origin: origin.as_deref(),
            managed: &managed,
        },
        probe.as_ref(),
    );
    match (&decision.verdict, std::env::var("LOOM_REPO").ok()) {
        (Verdict::Allow(t), Some(o)) if !o.trim().is_empty() && !eq(t, o.trim()) => {
            repo_decision_with(root, &o, gh)
        }
        _ => decision,
    }
}

/// May the daemon write to the explicitly named `repo` (a configured roster
/// issue, a `--repo` argument) on behalf of workspace `root`, under `root`'s
/// credential? No origin match is required, since nothing was resolved from
/// remotes; the repository must still be managed and writable.
#[must_use]
pub fn repo_writable(root: &Path, repo: &str) -> Verdict {
    repo_writable_with(root, repo, &default_gh())
}

/// [`repo_writable`] with the permission probe run through `gh`.
#[must_use]
pub fn repo_writable_with(root: &Path, repo: &str, gh: &Path) -> Verdict {
    repo_writable_with_at(root, repo, gh, "repo_writable")
}

/// [`repo_writable_with`], naming the call site `what` on a refusal's
/// `write_scope.refused` record.
#[must_use]
pub fn repo_writable_with_at(root: &Path, repo: &str, gh: &Path, what: &str) -> Verdict {
    let decision = repo_decision_with(root, repo, gh);
    if !decision.verdict.is_allowed() {
        let dir = crate::credential_preflight::gh_config_dir_for_root(root);
        emit_refused(root, dir.as_deref(), &decision, what);
    }
    decision.verdict
}

/// [`repo_writable_with`], keeping the refusal class for [`gate`].
fn repo_decision_with(root: &Path, repo: &str, gh: &Path) -> Decision {
    let Some(nwo) = target::nwo_from_repo_arg(repo) else {
        return Decision::deny(
            RefusalClass::NoTarget,
            None,
            format!("`{repo}` is not an OWNER/REPO"),
        );
    };
    let (remotes, probe) = root_remotes_and_probe(root, gh);
    let origin = target::origin_nwo(&remotes);
    let managed = |r: &str| is_managed(root, origin.as_deref(), r);
    decide_classified(
        &Inputs {
            target: Some(GhTarget {
                nwo,
                via: "an explicit repository".into(),
            }),
            explicit: true,
            attended_explicit: false,
            origin: origin.as_deref(),
            managed: &managed,
        },
        probe.as_ref(),
    )
}

/// A non-secret identity for the credential a refused write was vetted
/// under: its kind, or the per-owner config directory's name. Never a token
/// or any part of one (#12168).
fn credential_identity(root: &Path, credential_dir: Option<&Path>) -> String {
    if crate::forge_cmd::detect_forge(Some(root)) == crate::forge_cmd::ForgeType::Gitea {
        return "gitea".into();
    }
    match credential_dir.and_then(Path::file_name) {
        Some(dir) => format!("gh-config:{}", dir.to_string_lossy()),
        None => "gh-process-default".into(),
    }
}

/// The owner whose writer installation `credential_dir` holds, when an owner
/// registered it; `process` for this process's own credential (the
/// workspace-root owner's writer in the daemon). `None` for a directory no
/// owner registered (a root-only registration, Gitea).
fn credential_owner(root: &Path, credential_dir: Option<&Path>) -> Option<String> {
    if crate::forge_cmd::detect_forge(Some(root)) == crate::forge_cmd::ForgeType::Gitea {
        return None;
    }
    match credential_dir {
        Some(dir) => crate::credential_preflight::owner_for_gh_config_dir(dir),
        None => Some("process".into()),
    }
}

/// Emit one `write_scope.refused` record for a refused write (#12168), from
/// the daemon gates ([`gate`]) and the per-call checks ([`may_write_from_at`],
/// [`root_writable_with`], [`repo_writable_with`]: the `GhForge` writes,
/// #12606). Not deduplicated: the record is the count. A no-op without a
/// registered ops sink, and skipped when the build provenance is not valid.
fn emit_refused(root: &Path, credential_dir: Option<&Path>, decision: &Decision, what: &str) {
    let Some(reason) = decision.class else {
        return;
    };
    let loom = crate::telemetry::provenance::Provenance::current();
    if !loom.is_valid() {
        return;
    }
    crate::observability::ops::emit_record(crate::telemetry::TelemetryRecord::WriteScopeRefused(
        WriteScopeRefusedRecord {
            repo: decision.repo.clone(),
            repo_owner: decision
                .repo
                .as_deref()
                .map(|r| crate::credential_preflight::owner_of_nwo(r).to_owned()),
            credential: credential_identity(root, credential_dir),
            credential_owner: credential_owner(root, credential_dir),
            call_site: what.to_owned(),
            reason,
            refused_at: chrono::Utc::now(),
            loom,
        },
    ));
}

/// Log a refusal at `warn` once per change of reason per `key`, and its
/// clearing at `info`, so a denied workspace costs one log line, not one per
/// tick. Every refusal, however, emits a `write_scope.refused` record (#12168).
/// Returns whether to proceed.
fn gate(key: String, root: &Path, decision: &Decision, what: &str) -> bool {
    let verdict = &decision.verdict;
    if !verdict.is_allowed() {
        // The gates probe the root's own credential (`root_remotes_and_probe`).
        let dir = crate::credential_preflight::gh_config_dir_for_root(root);
        emit_refused(root, dir.as_deref(), decision, what);
    }
    static LAST: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let last = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut last) = last.lock() else {
        return verdict.is_allowed();
    };
    match verdict {
        Verdict::Allow(_) => {
            if last.remove(&key).is_some() {
                log::info!("write_scope: {what} for {key} may write again (#9548)");
            }
            true
        }
        Verdict::Deny(why) => {
            if last.get(&key) != Some(why) {
                log::warn!(
                    "write_scope: skipping {what} for {key}: {why} (#9548; reads are unaffected)"
                );
                last.insert(key, why.clone());
            }
            false
        }
    }
}

/// [`root_writable`] as a gate: `true` to proceed with `what` (a short pass
/// name for the log).
pub fn gate_root(root: &Path, what: &str) -> bool {
    gate_root_with(root, &default_gh(), what)
}

/// [`root_writable_with`] as a gate, for a pass that writes through `gh`.
pub fn gate_root_with(root: &Path, gh: &Path, what: &str) -> bool {
    gate(root.display().to_string(), root, &root_decision_with(root, gh), what)
}

/// [`repo_writable_with`] as a gate, for a pass that writes through `gh`.
pub fn gate_repo_with(root: &Path, repo: &str, gh: &Path, what: &str) -> bool {
    gate(
        format!("{} -> {repo}", root.display()),
        root,
        &repo_decision_with(root, repo, gh),
        what,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod gitea_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod cross_owner_tests;
