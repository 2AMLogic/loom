//! Which `rm` the enforcing guard denies: the crate's `rm-protected-path` and
//! `rm-scope-outside-repo`, less the paths the bash guard admits (#17242). The crate knows the session's primary checkout and
//! the temp roots. The bash guard also admits a worktree kept outside the
//! primary checkout, a Claude scratchpad and the session's own scratch dir,
//! and it judges a session that is in no checkout at all.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use loom_guard::config::{Config, Family};
use loom_guard::{RepoInfo, RepoProbe, Request, Verdict};
use regex::Regex;

use crate::{cargo_target_guard, config_resolver, session_scratch};

/// The "checkout" of a session in none: no path lies in it.
const NOWHERE: &str = "/\0";

/// `ssh` as a command word, not a path such as `~/.ssh`.
static SSH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(^|[\s;&|(`'"/])ssh(\s)"#).expect("static regex"));

struct Admitting<'a> {
    inner: &'a dyn RepoProbe,
    primary: String,
    roots: Vec<PathBuf>,
    /// The scratch root and the session id whose directory there is admitted.
    scratch: Option<(PathBuf, String)>,
}

impl Admitting<'_> {
    fn admits(&self, path: &str) -> bool {
        let p = Path::new(path);
        // The bash guard's `*/claude-*/*/scratchpad/*`.
        let scratchpad = path
            .split_once("/claude-")
            .and_then(|(_, rest)| rest.split_once('/'))
            .is_some_and(|(_, rest)| rest.contains("/scratchpad/"));
        scratchpad
            || self.roots.iter().any(|r| p.starts_with(r))
            || self
                .scratch
                .as_ref()
                .is_some_and(|(root, sid)| cargo_target_guard::session_scratch_admits(p, root, sid))
    }
}

impl RepoProbe for Admitting<'_> {
    fn repo_of(&self, path: &str) -> Option<RepoInfo> {
        self.inner.repo_of(path).or_else(|| {
            (self.primary == NOWHERE).then(|| RepoInfo {
                toplevel: NOWHERE.into(),
                primary: NOWHERE.into(),
                is_primary: true,
                managed_worktrees: false,
                branch: None,
                default_branch: None,
            })
        })
    }
    fn exists(&self, path: &str) -> bool {
        self.inner.exists(path)
    }
    fn enterable(&self, path: &str) -> bool {
        self.inner.enterable(path)
    }
    /// The crate asks where an `rm` target lands to tell whether it is in the
    /// checkout, so an admitted path answers "in the checkout".
    fn physical(&self, path: &str) -> String {
        let real = self.inner.physical(path);
        if self.admits(path) || self.admits(&real) {
            return self.primary.clone();
        }
        real
    }
}

/// The `rm` rule that denies the command, if it deletes a path, spelled out in
/// it, that the bash guard would refuse: a top-level directory, or anything
/// outside the repo. `v` is the crate's verdict on `req`; `info` is the
/// checkout the session is in.
pub(super) fn denied_by(
    req: &Request,
    cfg: &Config,
    probe: &dyn RepoProbe,
    info: Option<&RepoInfo>,
    session_id: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    v: &Verdict,
) -> Option<&'static str> {
    // The crate has no scope to check outside a checkout, so nothing fired.
    if fired(v, true).is_none() && !(info.is_none() && req.command.contains("rm")) {
        return None;
    }
    let scoped = cfg.enabled(Family::RmScope) && !opted_out(info, env);
    let mut roots = Vec::new();
    if let Some(info) = info {
        roots.push(PathBuf::from(&info.toplevel));
        // The bash guard's `resolve_worktree_root`; the default is in the repo.
        let primary = Path::new(&info.primary);
        let root = env("LOOM_WORKTREE_ROOT").or_else(|| config(primary, "worktree.root"));
        if let (Some(root), Some(name)) = (root, primary.file_name()) {
            if root.starts_with('/') {
                roots.push(Path::new(&root).join(name));
            }
        }
    }
    // A `..` is resolved here by its spelling and by the kernel through any
    // symlink, so the scratch dir is not admitted next to one.
    let scratch = session_id
        .filter(|_| !req.command.contains(".."))
        .and_then(|sid| {
            let top = info.map(|i| Path::new(&i.toplevel));
            let home = req.home.as_deref().map(Path::new);
            let root = env(session_scratch::ROOT_ENV)
                .or_else(|| config(top?, session_scratch::ROOT_CONFIG_KEY))
                .map(PathBuf::from)
                .or_else(|| home.map(session_scratch::default_root))?;
            Some((session_scratch::screen_root(&root, home, top).ok()?, sid.to_owned()))
        });
    let probe = Admitting {
        inner: probe,
        primary: info.map_or_else(|| NOWHERE.to_owned(), |i| i.primary.clone()),
        roots,
        scratch,
    };
    let rule = fired(&loom_guard::evaluate_with(req, cfg, &probe), scoped)?;
    // The crate reads what `ssh host '...'` runs as if it ran here. Judge
    // again with `ssh` turned into a word that runs nothing.
    let command = SSH.replace_all(&req.command, "${1}xssh${2}");
    if command != req.command {
        let local = Request {
            command: command.into_owned(),
            ..req.clone()
        };
        fired(&loom_guard::evaluate_with(&local, cfg, &probe), scoped)?;
    }
    Some(rule)
}

/// The `rm` rule in `v`: outside the repo only when `scoped`.
fn fired(v: &Verdict, scoped: bool) -> Option<&'static str> {
    v.matches
        .iter()
        .map(|m| m.rule)
        .find(|r| *r == "rm-protected-path" || scoped && *r == "rm-scope-outside-repo")
}

/// The crate reads `guards.rmScope` from `.loom/config.json` only; the opt-out
/// may be in another config tier.
fn opted_out(info: Option<&RepoInfo>, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let Some(info) = info else { return false };
    if env("LOOM_RM_SCOPE").is_some() || env("REPO_RM_SCOPE").is_some() {
        return false;
    }
    config(Path::new(&info.toplevel), "guards.rmScope")
        .is_some_and(|s| matches!(s.as_str(), "off" | "permissive"))
}

/// A string setting from the first config tier on disk that has it. The full
/// resolver runs `git` several times, which does not fit the hook's deadline.
fn config(repo: &Path, key: &str) -> Option<String> {
    config_resolver::tier_paths_by_precedence(repo)
        .iter()
        .find_map(|file| {
            let tier = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
            Some(config_resolver::get_path(&tier, key)?.as_str()?.to_owned())
        })
}
