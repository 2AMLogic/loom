//! The locally resolved base repository and the fingerprint that bounds its
//! memo.
//!
//! Resolution is [`crate::write_scope::target::gh_target`] — the one port of
//! gh's own order (`GH_REPO` > `gh repo set-default` > `upstream` > `github` >
//! `origin`), shared with write scoping so a gh drift is fixed once. What this
//! file adds is (1) reading the remotes and the fingerprint from ONE
//! `git config --list --show-origin -z`, (2) the `ambiguous` marker for every
//! shape this port does not model exactly, and (3) [`ConfigFp`], which lets a
//! memo hit cost a few `stat`s instead of a fork.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::git_utils::checkout_facts::{stamp, FileStamp};
use crate::write_scope::target::{gh_target, nwo_from_repo_arg, parse_remote_config, Remote};

use super::{state, GhRepoEnv};

/// Deadline for one resolver `git` child.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// What a resolved base repo depends on: every config file git read (system,
/// global, includes, the repo's own `config` and `config.worktree`, present
/// or not), the SSH config files watched for alias resolution, and the
/// effective `GH_REPO`. A memo is valid only while all of it is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ConfigFp {
    files: Vec<(PathBuf, Option<FileStamp>)>,
    gh_repo: Option<String>,
}

impl ConfigFp {
    /// Re-stat every file (no fork) and compare.
    pub(crate) fn still_valid(&self, gh_repo: Option<&str>) -> bool {
        self.gh_repo.as_deref() == gh_repo && self.files.iter().all(|(p, s)| stamp(p) == *s)
    }
}

/// A transport alias that could not be placed is useful for separating
/// fallback caches, but may never be named as a forge or sent to the mirror.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Host {
    Api(String),
    UnresolvedSsh(String),
}

impl Host {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Api(name) | Self::UnresolvedSsh(name) => name,
        }
    }

    pub(super) fn api(&self) -> Option<&str> {
        match self {
            Self::Api(host) => Some(host),
            Self::UnresolvedSsh(_) => None,
        }
    }
}

/// Resolve the SSH transport locally, before ranking remotes or comparing
/// hosts. OpenSSH prints the input back for an unmatched Host. Keep a
/// qualified enterprise hostname and leave an unmatched short alias unverified.
fn api_host(remote: &Remote, fp: &mut ConfigFp) -> Host {
    let host = &remote.host;
    if !remote.ssh || host == "github.com" {
        return Host::Api(host.clone());
    }
    if host == "ssh.github.com" {
        return Host::Api("github.com".into());
    }
    // Keep the bounded, connection-free lookup under the same memo as git
    // config, including creation or replacement of the SSH configuration.
    #[cfg(test)]
    let config = Some(PathBuf::from(
        state::env_var("LOOM_TEST_SSH_CONFIG").unwrap_or_else(|| "/dev/null".into()),
    ));
    #[cfg(not(test))]
    let config: Option<PathBuf> = None;
    let mut track = |file: PathBuf| {
        let watched = stamp(&file);
        fp.files.push((file, watched));
    };
    if let Some(file) = &config {
        track(file.clone());
    } else {
        if let Some(home) = std::env::var_os("HOME") {
            track(PathBuf::from(home).join(".ssh/config"));
        }
        track("/etc/ssh/ssh_config".into());
    }
    let resolved = crate::remote_fleet_exec::roster::ssh_resolved_hostname(host, config.as_deref())
        .map(|h| h.to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    match resolved.as_deref() {
        Some("ssh.github.com") => Host::Api("github.com".into()),
        Some(name) if name != host => Host::Api(name.into()),
        _ if host.contains('.') => Host::Api(host.clone()),
        _ => Host::UnresolvedSsh(host.clone()),
    }
}

/// The repository `gh` would act on from a checkout, resolved locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseRepo {
    /// The forge host (lowercased).
    pub(crate) host: String,
    /// `owner/repo` as configured, `url.*.insteadOf` applied (pre-redirect).
    pub(crate) nwo: String,
    /// Why this repo: `remote \`origin\``, `GH_REPO`, `gh repo set-default`.
    pub(crate) via: String,
    /// The local answer may differ from gh's: several remotes, a set-default
    /// pin (other than the sole remote pinned to itself, which cannot change
    /// gh's answer), a non-`github.com` (alias or GHE) host, a `GH_REPO` that differs
    /// from origin, or a `url.*.insteadOf` rewrite. Such a root is
    /// cross-checked against gh before its fact is used.
    pub(crate) ambiguous: bool,
    /// `origin`'s `owner/repo`, when there is an origin.
    pub(crate) origin_nwo: Option<String>,
    /// Every remote's `(name, host, owner/repo)`, `url.*.insteadOf` applied.
    remotes: Vec<(String, Host, String)>,
    /// The remote a `gh repo set-default` pin chose, if one did.
    pinned: Option<String>,
    pub(crate) fp: ConfigFp,
}

impl BaseRepo {
    /// The host gh reads this repo on: the pinned remote's, else that of the
    /// remotes naming it. `None` when those are on several hosts (gh's choice
    /// then depends on which it is logged in to) or there is none.
    pub(super) fn chosen_host(&self) -> Option<&Host> {
        self.only_host().or_else(|| {
            one_host(
                self.remotes
                    .iter()
                    .filter(|(.., nwo)| nwo.eq_ignore_ascii_case(&self.nwo)),
            )
        })
    }

    /// The host of whatever repo gh names from here, by any name: the pinned
    /// remote's, else the one host every remote is on.
    pub(super) fn only_host(&self) -> Option<&Host> {
        match &self.pinned {
            Some(pin) => one_host(self.remotes.iter().filter(|(name, ..)| name == pin)),
            None => one_host(self.remotes.iter()),
        }
    }
}

/// The host all of `remotes` are on; `None` for none or several.
fn one_host<'a>(mut remotes: impl Iterator<Item = &'a (String, Host, String)>) -> Option<&'a Host> {
    let (_, first, _) = remotes.next()?;
    remotes.all(|(_, host, _)| host == first).then_some(first)
}

/// One `git config` entry: `(origin, key, value)`.
type Entry = (String, String, String);

/// A checkout's config entries and their fingerprint.
pub(super) struct Snapshot {
    entries: Vec<Entry>,
    pub(super) fp: ConfigFp,
}

/// Run one resolver `git` child in `root`; its stdout on success.
pub(super) fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    state::count_git_fork();
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null());
    for (k, v) in state::git_env() {
        cmd.env(k, v);
    }
    match crate::cmd_out::run_command(cmd, GIT_TIMEOUT) {
        crate::cmd_out::CmdOutcome::Ran(o) if o.status.success() => Some(o.stdout),
        _ => None,
    }
}

/// Parse `git config --list --show-origin -z`: NUL-terminated pairs of
/// `origin` and `key\nvalue` (a valueless key has no newline).
pub(super) fn parse_config_z(raw: &[u8]) -> Vec<Entry> {
    let text = String::from_utf8_lossy(raw);
    let mut tokens = text.split('\0');
    let mut out = Vec::new();
    while let (Some(origin), Some(kv)) = (tokens.next(), tokens.next()) {
        if origin.is_empty() && kv.is_empty() {
            break;
        }
        let (key, value) = kv.split_once('\n').unwrap_or((kv, ""));
        out.push((origin.to_string(), key.to_string(), value.to_string()));
    }
    out
}

/// Resolve `p` (as git printed it, relative to `root` when not absolute).
fn absolute(root: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

/// The file an `include.path` / `includeIf.*.path` value names: `~/` is the
/// home directory, a relative path is relative to the including file.
fn include_target(including: &Path, value: &str) -> Option<PathBuf> {
    if let Some(rest) = value.strip_prefix("~/") {
        return std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest));
    }
    let p = Path::new(value);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        including.parent().map(|d| d.join(p))
    }
}

/// Read `root`'s config entries and fingerprint (two forks). `None` when
/// `root` is not a checkout.
pub(super) fn snapshot(root: &Path, gh_repo: Option<String>) -> Option<Snapshot> {
    let raw = git(root, &["config", "--list", "--show-origin", "-z"])?;
    let entries = parse_config_z(&raw);
    let dirs = git(root, &["rev-parse", "--git-common-dir", "--git-dir"])?;
    let dirs = String::from_utf8_lossy(&dirs);
    let mut lines = dirs.lines().map(str::trim).filter(|l| !l.is_empty());
    let (common, own) = (lines.next()?, lines.next()?);
    let mut files: BTreeSet<PathBuf> = BTreeSet::new();
    files.insert(absolute(root, common).join("config"));
    files.insert(absolute(root, own).join("config.worktree"));
    for (origin, key, value) in &entries {
        let Some(path) = origin.strip_prefix("file:") else {
            continue;
        };
        let file = absolute(root, path);
        let is_include =
            key == "include.path" || (key.starts_with("includeif.") && key.ends_with(".path"));
        if is_include {
            if let Some(target) = include_target(&file, value) {
                files.insert(target);
            }
        }
        files.insert(file);
    }
    let files = files.into_iter().map(|p| {
        let s = stamp(&p);
        (p, s)
    });
    Some(Snapshot {
        entries,
        fp: ConfigFp {
            files: files.collect(),
            gh_repo,
        },
    })
}

/// The host of the repo `gh` picked: the `HOST/` of a three-segment
/// `GH_REPO`, else the remote naming that repo, else origin's, else
/// `github.com`.
fn host_for(nwo: &str, remotes: &[Remote], gh_repo: Option<&str>, via_env: bool) -> String {
    if via_env {
        let segs: Vec<&str> = gh_repo
            .unwrap_or("")
            .trim()
            .trim_matches('/')
            .split('/')
            .collect();
        if let [host, _, _] = segs.as_slice() {
            return host.to_ascii_lowercase();
        }
    }
    remotes
        .iter()
        .find(|r| r.nwo.eq_ignore_ascii_case(nwo))
        .or_else(|| remotes.iter().find(|r| r.name == "origin"))
        .map_or_else(|| "github.com".to_string(), |r| r.host.clone())
}

/// Whether a `remote.<name>.gh-resolved = value` pin names the one repository
/// gh could pick anyway: the checkout's **sole** remote, pinned to itself
/// (`base`, which `gh repo set-default` writes for a remote it chose, or that
/// remote's own `owner/repo`). Such a pin cannot change gh's answer, so it is
/// no ambiguity. Running `gh repo set-default` once in a single-remote
/// checkout writes exactly this, and counting it as a pin made every
/// untargeted read there unroutable, so it was shed (#12630).
fn names_itself(name: &str, value: &str, remotes: &[Remote], remote_count: usize) -> bool {
    if remote_count != 1 {
        return false;
    }
    let Some(remote) = remotes.iter().find(|r| r.name == name) else {
        return false;
    };
    let value = value.trim();
    value.eq_ignore_ascii_case("base") || value.eq_ignore_ascii_case(&remote.nwo)
}

/// Resolve the base repo from `root`'s snapshot.
pub(super) fn resolve(root: &Path, snap: &mut Snapshot, gh_repo: Option<&str>) -> Option<BaseRepo> {
    let rewrites = snap.entries.iter().any(|(_, k, _)| {
        k.starts_with("url.") && (k.ends_with(".insteadof") || k.ends_with(".pushinsteadof"))
    });
    let remote_names: BTreeSet<&str> = snap
        .entries
        .iter()
        .filter_map(|(_, k, _)| k.strip_prefix("remote.")?.strip_suffix(".url"))
        .collect();
    // gh reads each remote as git rewrites it, so the slug and the host both
    // come from that URL: the configured one may name another repo (#18139).
    let remote_text: String = snap
        .entries
        .iter()
        .filter(|(_, k, _)| k.starts_with("remote."))
        .filter_map(|(_, k, v)| {
            let name = k.strip_prefix("remote.")?.strip_suffix(".url");
            let Some(name) = name.filter(|_| rewrites) else {
                return Some(format!("{k} {v}\n"));
            };
            let url = git(root, &["remote", "get-url", name])?;
            Some(format!("{k} {}\n", String::from_utf8_lossy(&url).trim()))
        })
        .collect();
    let mut remotes = parse_remote_config(&remote_text);
    let foreign_host = remotes.iter().any(|r| r.host != "github.com");
    let named = remotes
        .iter_mut()
        .map(|r| {
            let host = api_host(r, &mut snap.fp);
            if let Some(api) = host.api() {
                api.clone_into(&mut r.host);
            }
            (r.name.clone(), host, r.nwo.clone())
        })
        .collect();
    let target = gh_target(&remotes, gh_repo)?;
    let origin_nwo = remotes
        .iter()
        .find(|r| r.name == "origin")
        .map(|r| r.nwo.clone());
    let pinned = snap.entries.iter().any(|(_, k, v)| {
        k.strip_prefix("remote.")
            .and_then(|k| k.strip_suffix(".gh-resolved"))
            .is_some_and(|name| !names_itself(name, v, &remotes, remote_names.len()))
    });
    let env_nwo = gh_repo
        .filter(|v| !v.trim().is_empty())
        .and_then(nwo_from_repo_arg);
    let env_differs = env_nwo.as_deref().is_some_and(|e| {
        origin_nwo
            .as_deref()
            .is_none_or(|o| !o.eq_ignore_ascii_case(e))
    });
    let via_env = env_nwo.is_some();
    let pinned_to = remotes
        .iter()
        .find(|r| {
            r.gh_resolved
                .as_deref()
                .is_some_and(|v| v == "base" || (v.contains('/') && nwo_from_repo_arg(v).is_some()))
        })
        .map(|r| r.name.clone());
    let mut base = BaseRepo {
        host: host_for(&target.nwo, &remotes, gh_repo, via_env),
        nwo: target.nwo,
        via: target.via,
        ambiguous: remote_names.len() > 1 || pinned || rewrites || foreign_host || env_differs,
        origin_nwo,
        remotes: named,
        pinned: pinned_to,
        fp: snap.fp.clone(),
    };
    // A pin names its remote's repo, not the first remote of that name: the
    // record is verified and looked up on the host the slug came from (#18139).
    if !via_env {
        if let Some(host) = base.chosen_host() {
            base.host = host.name().to_owned();
        }
    }
    Some(base)
}

/// The base repo `gh` resolves from `root` under `env`, memoised per
/// `(root, env)` until its fingerprint changes. A hit forks nothing.
pub(crate) fn base_repo(root: &Path, env: GhRepoEnv) -> Option<BaseRepo> {
    // An unresolved SSH alias has no API for record verification. Keep
    // the legacy repo lookup and let discovery list that slug directly.
    checkout(root, env).filter(|base| {
        !base
            .remotes
            .iter()
            .any(|(_, host, _)| matches!(host, Host::UnresolvedSsh(alias) if alias == &base.host))
    })
}

pub(super) fn checkout(root: &Path, env: GhRepoEnv) -> Option<BaseRepo> {
    let gh_repo = env.effective_gh_repo();
    let key = (root.to_path_buf(), env);
    let hit = state::with(|s| s.base_memo.get(&key).cloned());
    if let Some((fp, base)) = hit {
        if fp.still_valid(gh_repo.as_deref()) {
            return base;
        }
    }
    let mut snap = snapshot(root, gh_repo.clone())?;
    let base = resolve(root, &mut snap, gh_repo.as_deref());
    state::with(|s| s.base_memo.insert(key, (snap.fp.clone(), base.clone())));
    base
}

/// `origin`'s `(host, owner/repo)` as `git remote get-url origin` reports it
/// (insteadOf applied). The effective URL is the shared per-checkout one
/// (#16638) — cached there on the config files it was read from, so an
/// origin moved with `git remote set-url` is seen without a restart — and
/// SSH aliases use the same configuration-bound resolution as the base repo.
pub(crate) fn origin_identity(root: &Path) -> Option<(String, String)> {
    let url = crate::git_utils::origin_url_bounded(root, GIT_TIMEOUT)?;
    origin_from_url(root, &url)
}

/// Resolve a conditional read's own origin through the same SSH mapping as
/// discovery. The selected upstream may be a different repo entirely.
pub(crate) fn origin_from_url(root: &Path, url: &str) -> Option<(String, String)> {
    let (host, nwo) = crate::forge_cmd::parse_remote_url(url)?;
    if !crate::forge_cmd::uses_ssh(url) || host == "github.com" {
        return Some((host, nwo));
    }
    let base = checkout(root, GhRepoEnv::Ignore)?;
    let (_, host, _) = base
        .remotes
        .iter()
        .find(|(name, _, slug)| name == "origin" && slug == &nwo)?;
    Some((host.api()?.to_owned(), nwo))
}
