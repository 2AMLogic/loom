//! `loom-daemon branch-update` — `strategy` (#10771), the one answer to "may
//! this repository's PR branches be rebased?", and `apply` (#15913), which
//! then brings the branch up to date with that base check inside the verb.
//!
//! # Why this exists
//!
//! Every role that brings a PR branch up to date (Doctor, Judge, Builder, the
//! stacked-PR scripts) used to rebase onto the default branch and force-push.
//! In a repository that forbids rebase that is wrong three ways at once:
//!
//! - it deletes merge commits other agents already pushed, along with the
//!   record of how their conflicts were resolved (#9282);
//! - every commit gets a new SHA, so anything that cites a head (a reviewer's
//!   or ratification key's sign-off, an evidence record) now points at a
//!   commit the PR no longer contains (#10771's 2026-10-11 evidence);
//! - the author's next ordinary push is rejected as non-fast-forward.
//!
//! A pinned `--force-with-lease` (#9487) does not help: the lease is true, the
//! rewrite is still a rewrite.
//!
//! So the roles ask this subcommand first. `merge` means: `git merge` the
//! default branch in (a merge commit), resolve conflicts, and push **without
//! force**; a rejected push means fetch + merge again, never force. `rebase`
//! keeps the old behaviour, with #9487's pinned lease.
//!
//! # Precedence (first match wins)
//!
//! 1. `LOOM_BRANCH_UPDATE_STRATEGY` (`merge` | `rebase` | `auto`).
//! 2. `branchUpdateStrategy` in the effective `.loom/config.json` stack of the
//!    primary checkout (same tiers every other config key reads).
//! 3. `auto` (the default): the forge's own merge settings. `rebase` only when
//!    the repository is **known** to allow rebase merges
//!    (`allow_rebase_merge = true`); everything else — disabled, hidden from
//!    this credential, unreadable, Gitea (not probed natively), no resolvable
//!    `owner/repo` — is `merge`.
//!
//! An override that is set but not one of the three words is `merge`, not a
//! fall-through: the operator expressed an intent we cannot read, and merge is
//! the answer that can never destroy history.
//!
//! # Caching
//!
//! A forge answer is cached for [`CACHE_TTL`] in the git common dir (shared by
//! every linked worktree, so one role run's several calls cost one API read).
//! Only a successful read is cached: an unknown is retried next call.
//!
//! # Contract
//!
//! Always exits 0 and prints exactly `merge` or `rebase` on stdout; the reason
//! goes to stderr (suppressed by `--quiet`). There is no error outcome a caller
//! could mishandle into a rebase.
//!
//! # `apply`
//!
//! `strategy` answers *how*; `apply` does it (#15913). The Doctor's two update
//! recipes spelled fetch, verify, merge-or-rebase as three shell lines, and
//! every transcript read re-typed the first and the last while dropping the
//! check between them: a prompt-only gate nothing enforced. As one verb the
//! check cannot be skipped. [`apply`] fetches `refs/heads/<base>`, requires the
//! recorded base to be an ancestor of the fetched tip, and only then updates
//! the branch; a refusal leaves `HEAD` and the tree untouched. The exit codes
//! are those of [`ApplyOutcome::exit_code`].

use crate::script_helpers::now_epoch_secs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config_resolver::{get_path, resolve_effective_config};
use crate::forge_cmd::{canonical_repo_root, detect_forge, gh_bin, ForgeType, FORGE_CMD_TIMEOUT};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

/// Environment override, highest precedence.
pub const ENV_OVERRIDE: &str = "LOOM_BRANCH_UPDATE_STRATEGY";

/// `.loom/config.json` key, below the env override.
pub const CONFIG_KEY: &str = "branchUpdateStrategy";

/// How long a forge answer is reused. Long enough to cover one role run's
/// several calls, short enough that a settings change is seen the same hour.
pub const CACHE_TTL: Duration = Duration::from_secs(600);

/// Cache file name, inside `git rev-parse --git-common-dir`.
const CACHE_FILE: &str = "loom-branch-update-strategy.json";

/// How a PR branch is brought up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// `git merge <remote>/<default>` with a merge commit, then a plain push.
    Merge,
    /// `git rebase <remote>/<default>`, then a pinned `--force-with-lease`.
    Rebase,
}

impl Strategy {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Strategy::Merge => "merge",
            Strategy::Rebase => "rebase",
        }
    }
}

/// An override's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    Merge,
    Rebase,
    Auto,
}

fn parse_setting(raw: &str) -> Option<Setting> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "merge" => Some(Setting::Merge),
        "rebase" => Some(Setting::Rebase),
        "auto" => Some(Setting::Auto),
        _ => None,
    }
}

/// The forge's merge flags. `Option` on purpose: a flag this credential cannot
/// see must read as "unknown", never as `false`-and-therefore-a-decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeSettings {
    #[serde(default)]
    pub allow_merge_commit: Option<bool>,
    #[serde(default)]
    pub allow_squash_merge: Option<bool>,
    #[serde(default)]
    pub allow_rebase_merge: Option<bool>,
}

/// What the forge probe produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The repository's settings, as read (or cached).
    Known(MergeSettings),
    /// The settings could not be read; the string says why.
    Unknown(String),
}

/// The answer plus the one-line reason printed to stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub strategy: Strategy,
    pub reason: String,
}

fn merge(reason: String) -> Decision {
    Decision {
        strategy: Strategy::Merge,
        reason,
    }
}

/// The pure decision. `env` and `config` are the raw override values (an
/// empty env string counts as unset); `probe` is only called in `auto` mode.
pub fn decide(
    env: Option<&str>,
    config: Option<&Value>,
    probe: impl FnOnce() -> Probe,
) -> Decision {
    let explicit = |source: &str, raw: &str| -> Result<Setting, Decision> {
        parse_setting(raw).ok_or_else(|| {
            merge(format!("{source} is '{raw}', not merge|rebase|auto — failing toward merge"))
        })
    };

    let setting = match env.filter(|v| !v.trim().is_empty()) {
        Some(raw) => match explicit(ENV_OVERRIDE, raw) {
            Ok(s) => Some((s, ENV_OVERRIDE)),
            Err(d) => return d,
        },
        None => match config {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => match explicit(CONFIG_KEY, raw) {
                Ok(s) => Some((s, CONFIG_KEY)),
                Err(d) => return d,
            },
            Some(other) => {
                return merge(format!(
                    "{CONFIG_KEY} is {other}, not a string — failing toward merge"
                ))
            }
        },
    };

    match setting {
        Some((Setting::Merge, source)) => merge(format!("{source}=merge")),
        Some((Setting::Rebase, source)) => Decision {
            strategy: Strategy::Rebase,
            reason: format!("{source}=rebase"),
        },
        Some((Setting::Auto, _)) | None => auto(probe()),
    }
}

/// `auto`: rebase only when the forge positively allows rebase merges.
fn auto(probe: Probe) -> Decision {
    match probe {
        Probe::Known(MergeSettings {
            allow_rebase_merge: Some(true),
            ..
        }) => Decision {
            strategy: Strategy::Rebase,
            reason: "auto: the repository allows rebase merges (allow_rebase_merge=true)"
                .to_string(),
        },
        Probe::Known(MergeSettings {
            allow_rebase_merge: Some(false),
            ..
        }) => merge(
            "auto: the repository disables rebase merges (allow_rebase_merge=false)".to_string(),
        ),
        Probe::Known(_) => merge(
            "auto: allow_rebase_merge is not visible to this credential — failing toward merge"
                .to_string(),
        ),
        Probe::Unknown(why) => {
            merge(format!("auto: merge settings unknown ({why}) — failing toward merge"))
        }
    }
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct CacheEntry {
    nwo: String,
    fetched_at: u64,
    settings: MergeSettings,
}

/// A cached answer for `nwo`, if one younger than `ttl` exists at `path`.
fn read_cache(path: &Path, nwo: &str, now: u64, ttl: Duration) -> Option<MergeSettings> {
    let text = std::fs::read_to_string(path).ok()?;
    let entry: CacheEntry = serde_json::from_str(&text).ok()?;
    let fresh = now.saturating_sub(entry.fetched_at) < ttl.as_secs() && entry.fetched_at <= now;
    (entry.nwo == nwo && fresh).then_some(entry.settings)
}

/// Best-effort: a cache that cannot be written only costs a second API read.
fn write_cache(path: &Path, nwo: &str, now: u64, settings: MergeSettings) {
    let entry = CacheEntry {
        nwo: nwo.to_string(),
        fetched_at: now,
        settings,
    };
    let Ok(body) = serde_json::to_string(&entry) else {
        return;
    };
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------
// Probing the forge
// ---------------------------------------------------------------------------

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = crate::git_utils::git_run(dir, args).ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let raw = git_out(dir, &["rev-parse", "--git-common-dir"])?;
    let p = PathBuf::from(raw);
    Some(if p.is_absolute() { p } else { dir.join(p) })
}

/// `owner/repo` from `origin`'s URL — offline, no API call.
fn origin_nwo(dir: &Path) -> Option<String> {
    let url = git_out(dir, &["remote", "get-url", "origin"])?;
    crate::forge_cmd::parse_nwo_from_remote_url(&url)
}

/// One `GET repos/<nwo>` through the gh choke point.
fn github_settings(nwo: &str) -> Probe {
    let outcome = GhInvocation::new(
        Operation::new("branch_update.repo_settings"),
        AccessIntent::Read,
        GhTarget::None,
        FORGE_CMD_TIMEOUT,
    )
    .forge_op(crate::forge_call_stats::ops::REPO_VIEW)
    // The allow_*_merge flags may be hidden from a reader App (W4-C
    // writer_only), exactly as for `forge merge-method`.
    .writer_identity()
    .program(gh_bin())
    .args(["api", &format!("repos/{nwo}")])
    .run();
    match crate::cmd_out::decode_json::<MergeSettings, _>(outcome, |_| false) {
        crate::cmd_out::Query::Populated(s) => Probe::Known(s),
        crate::cmd_out::Query::Empty => Probe::Known(MergeSettings::default()),
        crate::cmd_out::Query::Malformed { error, .. } => {
            Probe::Unknown(format!("repos/{nwo} was unreadable: {error}"))
        }
        crate::cmd_out::Query::Failed { stderr, .. } => {
            Probe::Unknown(format!("repos/{nwo} failed: {}", stderr.trim()))
        }
        crate::cmd_out::Query::Unavailable(u) => {
            Probe::Unknown(format!("repos/{nwo} unavailable: {u}"))
        }
    }
}

/// The `auto` probe for the checkout at `dir`: cache, then forge.
fn probe_forge(dir: &Path, nwo_arg: Option<&str>, use_cache: bool) -> Probe {
    if detect_forge(Some(dir)) == ForgeType::Gitea {
        return Probe::Unknown("Gitea merge settings are not probed natively".to_string());
    }
    let Some(nwo) = nwo_arg.map(str::to_string).or_else(|| origin_nwo(dir)) else {
        return Probe::Unknown("no owner/repo resolvable from origin".to_string());
    };
    let cache = git_common_dir(dir).map(|d| d.join(CACHE_FILE));
    let now = now_epoch_secs();
    if use_cache {
        if let Some(settings) = cache
            .as_deref()
            .and_then(|p| read_cache(p, &nwo, now, CACHE_TTL))
        {
            return Probe::Known(settings);
        }
    }
    let probe = github_settings(&nwo);
    if let (Probe::Known(settings), Some(path)) = (&probe, cache.as_deref()) {
        write_cache(path, &nwo, now, *settings);
    }
    probe
}

/// The checkout `dir` names, or the current directory.
fn repo_dir(dir: Option<&Path>) -> PathBuf {
    dir.map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Resolve the strategy for the checkout at `dir` (default: the cwd).
#[must_use]
pub fn resolve(dir: Option<&Path>, nwo: Option<&str>, use_cache: bool) -> Decision {
    let dir = repo_dir(dir);
    let env = std::env::var(ENV_OVERRIDE).ok();
    let config = resolve_effective_config(&canonical_repo_root(Some(&dir)));
    decide(env.as_deref(), get_path(&config, CONFIG_KEY), || {
        probe_forge(&dir, nwo, use_cache)
    })
}

/// `loom-daemon branch-update strategy`: print `merge`/`rebase`, reason on
/// stderr unless `quiet`. Never fails.
pub fn handle_strategy(dir: Option<&Path>, nwo: Option<&str>, use_cache: bool, quiet: bool) {
    let d = resolve(dir, nwo, use_cache);
    if !quiet {
        eprintln!("branch-update: {} ({})", d.strategy.as_str(), d.reason);
    }
    println!("{}", d.strategy.as_str());
}

// ---------------------------------------------------------------------------
// apply — fetch, verify, update, as one invocation (#15913)
// ---------------------------------------------------------------------------

/// `branch-update apply`: the merge or rebase stopped on a conflict, and the
/// tree is left mid-merge or mid-rebase for the caller to resolve.
pub const EXIT_CONFLICT: i32 = 1;

/// `branch-update apply`: the guard refused — the fetched base tip does not
/// descend from the recorded base. Nothing was touched.
pub const EXIT_BASE_MOVED: i32 = 3;

/// `branch-update apply`: any other failure — an invalid `--base` or
/// `--base-sha`, a failed fetch, git refusing to start the update. Nothing was
/// merged.
pub const EXIT_FAILED: i32 = 4;

/// What `apply` fetched and checked, before it touched anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// `refs/heads/<base>`, as fetched from `origin`.
    pub base_ref: String,
    /// Its tip.
    pub tip: String,
    /// The recorded base the caller supplied (`--base-sha`).
    pub base_sha: String,
}

/// How the branch reached the fetched tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    /// A `--no-ff` merge commit was created.
    Merged,
    /// The branch's commits were replayed onto the tip.
    Rebased,
    /// The branch already contained the tip; git changed nothing.
    AlreadyUpToDate,
}

/// How `apply` ended. Every variant but `Applied` is a non-zero exit, and the
/// codes are distinct ([`ApplyOutcome::exit_code`]) so a caller can tell a
/// stop it may resume from — a conflict it resolves — from a refusal that
/// touched nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// `HEAD` now contains the fetched tip; `head` is the new `HEAD`.
    Applied {
        fetched: Fetched,
        branch: String,
        head: String,
        update: Update,
    },
    /// git stopped on a conflict and left the tree mid-merge (`mode` is
    /// `Merge`) or mid-rebase (`Rebase`). The tip is still handed back: the
    /// caller resolves, then resumes onto it.
    Conflict { fetched: Fetched, mode: Strategy },
    /// The guard refused: the recorded base is not an ancestor of the fetched
    /// tip. Nothing was touched.
    BaseMoved { fetched: Fetched },
    /// Anything else; the string says what. Nothing was merged.
    Failed(String),
}

impl ApplyOutcome {
    /// The process exit code: 0 applied, else [`EXIT_CONFLICT`],
    /// [`EXIT_BASE_MOVED`] or [`EXIT_FAILED`].
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            ApplyOutcome::Applied { .. } => 0,
            ApplyOutcome::Conflict { .. } => EXIT_CONFLICT,
            ApplyOutcome::BaseMoved { .. } => EXIT_BASE_MOVED,
            ApplyOutcome::Failed(_) => EXIT_FAILED,
        }
    }

    /// The tip for stdout — the verb's only stdout line — when there is one.
    /// A refusal prints none: a caller that ignored the exit code must not be
    /// handed a tip to update onto.
    #[must_use]
    pub fn stdout_tip(&self) -> Option<&str> {
        match self {
            ApplyOutcome::Applied { fetched, .. } | ApplyOutcome::Conflict { fetched, .. } => {
                Some(&fetched.tip)
            }
            ApplyOutcome::BaseMoved { .. } | ApplyOutcome::Failed(_) => None,
        }
    }

    /// The `branch-update:` lines for stderr.
    #[must_use]
    fn report(&self) -> Vec<String> {
        let checked = |f: &Fetched| {
            format!(
                "branch-update: {} fetched at {}; recorded base {} is an ancestor",
                f.base_ref, f.tip, f.base_sha
            )
        };
        let tip_line = |f: &Fetched| format!("branch-update: BASE_TIP={}", f.tip);
        match self {
            ApplyOutcome::Applied {
                fetched,
                branch,
                head,
                update,
            } => {
                let did = match update {
                    Update::Merged => format!("merged into {branch} (HEAD {head})"),
                    Update::Rebased => format!("{branch} rebased onto it (HEAD {head})"),
                    Update::AlreadyUpToDate => {
                        format!("{branch} already contains it; nothing to do")
                    }
                };
                vec![format!("{} — {did}", checked(fetched)), tip_line(fetched)]
            }
            ApplyOutcome::Conflict { fetched, mode } => {
                let (verb, finish) = match mode {
                    Strategy::Merge => ("merge", "`git commit --no-edit`"),
                    Strategy::Rebase => ("rebase", "`git rebase --continue`"),
                };
                vec![
                    checked(fetched),
                    format!(
                        "branch-update: the {verb} stopped on a conflict; the tree is left \
                         mid-{verb}. Resolve each file, `git add` it, then {finish}."
                    ),
                    tip_line(fetched),
                ]
            }
            ApplyOutcome::BaseMoved { fetched } => vec![format!(
                "branch-update: PR base moved during fetch. Stop and recheck. — recorded base \
                 {} is not an ancestor of {} (fetched at {}); nothing was touched",
                fetched.base_sha, fetched.base_ref, fetched.tip
            )],
            ApplyOutcome::Failed(why) => vec![format!("branch-update: {why}")],
        }
    }
}

/// Is `sha` a full object id — 40 (SHA-1) or 64 (SHA-256) lowercase hex
/// digits, the only spelling git resolves as an id? The recorded base comes
/// from `baseRefOid`, always full length; a short id or a ref name could
/// resolve to something else tomorrow, so neither is accepted.
fn is_full_oid(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64)
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Did git exit 0 in `dir`? `false` when it could not run.
fn git_ok(dir: &Path, args: &[&str]) -> bool {
    crate::git_utils::git_run(dir, args).is_ok_and(|o| o.status.success())
}

/// Run git in `dir` and relay what it printed to stderr: the verb's stdout is
/// reserved for the tip. `Err` when git could not run at all.
fn git_relaid(dir: &Path, args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    let out = crate::git_utils::git_run(dir, args)?;
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    eprint!("{}", String::from_utf8_lossy(&out.stdout));
    Ok(out.status)
}

/// Is git mid-`mode` in `dir`: a merge waiting to be concluded, or a rebase
/// that stopped? Read from the git dir git itself names, which in a linked
/// worktree is the per-worktree one.
fn mid_operation(dir: &Path, mode: Strategy) -> bool {
    let Some(git_dir) = git_out(dir, &["rev-parse", "--absolute-git-dir"]) else {
        return false;
    };
    let markers: &[&str] = match mode {
        Strategy::Merge => &["MERGE_HEAD"],
        Strategy::Rebase => &["rebase-merge", "rebase-apply"],
    };
    markers.iter().any(|m| Path::new(&git_dir).join(m).exists())
}

/// `loom-daemon branch-update apply`: fetch `refs/heads/<base>` from `origin`,
/// verify the recorded `base_sha` against the fetched tip, and bring the
/// current branch onto that tip — in that order (#15913).
///
/// The order is the contract. A tip that does not descend from `base_sha`
/// ends the run with [`ApplyOutcome::BaseMoved`] before git is asked to touch
/// the branch, so a rewound, diverged or unknown recorded base is never merged
/// in. On a conflict git's own state is left in place for the caller to
/// resolve ([`ApplyOutcome::Conflict`]), and the tip is still returned so the
/// caller can resume onto it.
pub fn apply(
    dir: &Path,
    base: &str,
    base_sha: &str,
    mode: Strategy,
    message: Option<&str>,
) -> ApplyOutcome {
    if !is_full_oid(base_sha) {
        return ApplyOutcome::Failed(format!(
            "--base-sha {base_sha:?} is not a full object id (40 or 64 lowercase hex digits); \
             refusing to guess the recorded base"
        ));
    }
    // `check-ref-format` before `git fetch` sees the name: a base holding a
    // `:` would make the fetch a refspec that writes a local ref, and a `*`
    // or `?` would fetch several refs, leaving `FETCH_HEAD` no single tip.
    let base_ref = format!("refs/heads/{base}");
    if !git_ok(dir, &["check-ref-format", &base_ref]) {
        return ApplyOutcome::Failed(format!("--base {base:?} is not a valid branch name"));
    }
    match git_relaid(dir, &["fetch", "--no-tags", "origin", "--", &base_ref]) {
        Ok(status) if status.success() => {}
        Ok(status) => {
            return ApplyOutcome::Failed(format!(
                "git fetch of {base_ref} did not succeed ({status}); the branch was not updated"
            ));
        }
        Err(e) => return ApplyOutcome::Failed(format!("could not run git fetch: {e}")),
    }
    let Some(tip) = git_out(dir, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"]) else {
        return ApplyOutcome::Failed(format!(
            "{base_ref} was fetched but has no commit to update onto"
        ));
    };
    let fetched = Fetched {
        base_ref,
        tip,
        base_sha: base_sha.to_string(),
    };
    // The guard (#15878, #15885). Any non-zero answer refuses: a recorded base
    // that is not an ancestor of the fetched tip — rewound, diverged, or one
    // this checkout does not even hold — ends the run here.
    match crate::git_utils::git_run(dir, &["merge-base", "--is-ancestor", base_sha, &fetched.tip]) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
            return ApplyOutcome::BaseMoved { fetched };
        }
        Err(e) => return ApplyOutcome::Failed(format!("could not run the base check: {e}")),
    }

    // A branch that already contains the tip (a resumed run: the caller
    // resolved the conflict and concluded the merge or rebase) gets git's own
    // no-op, reported as such. Mid-operation is not "already": git refuses
    // there, and the refusal reads as the conflict it is.
    let already = git_ok(dir, &["merge-base", "--is-ancestor", &fetched.tip, "HEAD"])
        && !mid_operation(dir, mode);
    let (update, args): (Update, Vec<&str>) = match mode {
        Strategy::Merge => {
            let mut a = vec!["merge", "--no-ff", "--no-edit"];
            if let Some(m) = message {
                a.extend(["-m", m]);
            }
            a.extend(["--", fetched.tip.as_str()]);
            (Update::Merged, a)
        }
        Strategy::Rebase => (Update::Rebased, vec!["rebase", "--", fetched.tip.as_str()]),
    };
    let update = if already {
        Update::AlreadyUpToDate
    } else {
        update
    };
    match git_relaid(dir, &args) {
        Ok(status) if status.success() => ApplyOutcome::Applied {
            branch: git_out(dir, &["branch", "--show-current"])
                .unwrap_or_else(|| "HEAD".to_string()),
            head: git_out(dir, &["rev-parse", "HEAD"]).unwrap_or_default(),
            fetched,
            update,
        },
        Ok(_) if mid_operation(dir, mode) => ApplyOutcome::Conflict { fetched, mode },
        Ok(status) => ApplyOutcome::Failed(format!(
            "git {} did not succeed ({status}) and left no conflict to resolve; the branch was \
             not updated",
            args[0]
        )),
        Err(e) => ApplyOutcome::Failed(format!("could not run git {}: {e}", args[0])),
    }
}

/// `loom-daemon branch-update apply`: run [`apply`] for the checkout at `dir`
/// (default: the cwd), print the outcome and return the exit code.
pub fn handle_apply(
    dir: Option<&Path>,
    base: &str,
    base_sha: &str,
    mode: Strategy,
    message: Option<&str>,
) -> i32 {
    let outcome = apply(&repo_dir(dir), base, base_sha, mode, message);
    let code = outcome.exit_code();
    if let Some(tip) = outcome.stdout_tip() {
        println!("{tip}");
    }
    for line in outcome.report() {
        eprintln!("{line}");
    }
    code
}

#[cfg(test)]
#[path = "branch_update_tests.rs"]
mod tests;
