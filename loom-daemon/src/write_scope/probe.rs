//! "Can the credential this write would use actually write to OWNER/REPO?"
//! (#9548), as a cached forge probe.
//!
//! Two legs, because the two kinds of credential Loom runs under answer
//! different questions:
//!
//! 1. **`GET /repos/{owner}/{repo}` → `permissions`.** For a user token this
//!    is the viewer's own role; `push`, `maintain` or `admin` is WRITE.
//! 2. **`GET /installation/repositories`.** A GitHub App *installation* token
//!    gets an all-`false` `permissions` object from leg 1 even on a repository
//!    it writes to every day (checked against a live fleet installation), so
//!    leg 1 alone would refuse every App-driven write. An installation token
//!    can write only inside its installation, and this listing is exactly that
//!    set. A user token is refused this endpoint, which is how the two are
//!    told apart.
//!
//! Anything that is not a verified WRITE is a refusal: a probe that could not
//! run is `Unknown`, and the caller fails closed on it. Definitive answers are
//! cached per credential and repository for [`ttl`] (memory, plus a private
//! on-disk entry so short-lived `loom-daemon forge may-write` invocations from
//! shell share one probe); an `Unknown` is kept for a minute only.
//!
//! **The on-disk entry outlives the process.** It lives at the one temp root
//! every loom process of this user on the host shares, never under a
//! session's private `TMPDIR` ([`cache_dir`]): that is reclaimed with the
//! session, and a WRITE remembered only there could not carry the
//! stale-while-unverifiable grace into the next dispatch (#17002).
//!
//! **The two TTLs stack.** The installation leg is answered from the writer's
//! installation snapshot ([`crate::forge_repo_facts::installation`], W8),
//! which is itself up to an hour old when this probe reads it, and the
//! answer is then cached here for [`ttl`]. So a repository removed from the
//! installation can keep a cached WRITE for up to about two hours with the
//! defaults (snapshot TTL + probe TTL), not one. The write itself is still
//! refused by the forge; what lags is this pre-check. A repository the
//! snapshot does not list is the exception (#13152): the snapshot is
//! revalidated on such a miss (at most once a minute) and a cached
//! [`NOT_IN_INSTALLATION`] lives for only a minute, like an `Unknown`.
//!
//! A forced per-owner re-mint cuts both short (#9247): the stale-token write
//! retry forgets the credential's snapshot and expires every answer cached
//! here for it ([`expire_credential`]), since the key is the same before and
//! after a re-mint.
//!
//! **A transient listing failure** (#18042) is answered, for listed repos
//! only, from a listing verified within ten minutes
//! ([`crate::forge_repo_facts::installation::lookup_or_recent`]). That WRITE
//! is never cached here, so the bound holds and no grace starts from it.
//!
//! **Stale-while-unverifiable.** When an expired WRITE is re-probed and the
//! probe cannot answer (rate limit, outage), a WRITE verified within the last
//! [`STALE_WRITE_GRACE`] still answers WRITE. Without that, one GitHub blip at
//! the hourly re-probe would hold every write and every dispatch on the host
//! until it cleared. It never outlives a definitive answer: an `Insufficient`
//! from the forge drops the grace at once.
//!
//! Gitea (#9699) probes the same rule against its own API:
//! `GET /api/v1/repos/{owner}/{repo}` carries a `permissions` object
//! (`admin` / `push` / `pull`) computed for the authenticated user, and
//! `push` or `admin` is WRITE. The credential comes from the same places the
//! writes themselves do — `GITEA_TOKEN`, then `.loom/config.json`'s
//! `forge.gitea.token`, then `FORGE_TOKEN`; `GITEA_URL` and `GITEA_USERNAME`
//! beat their config keys — and a connection that cannot be resolved or
//! reached is `Unknown`, never WRITE.
//!
//! **Cache key space.** Every key names its forge and host ([`CacheScope`]),
//! so a GitHub answer can never stand in for a Gitea probe of the same
//! `owner/repo` slug, or the reverse. A Gitea connection that cannot resolve
//! has no key at all: it is never looked up, never stored, and never upgraded
//! by the stale-WRITE grace, so "no Gitea credential" always refuses.

use crate::script_helpers::now_epoch_secs;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The `Insufficient` detail for a repository outside the App installation.
/// Shared by the probes and by the refusal-class mapping, so the class is
/// derived from the typed verdict rather than parsed from a sentence.
pub(crate) const NOT_IN_INSTALLATION: &str = "not in this App installation";

/// What the probe established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Permission {
    /// Verified WRITE (or better).
    Write,
    /// Verified less than WRITE; the text names what it has.
    Insufficient(String),
    /// Could not verify; the text is the failure.
    Unknown(String),
}

/// A permission source, so decisions are testable without a forge.
pub(crate) trait PermissionProbe {
    fn permission(&self, repo: &str) -> Permission;

    /// [`Self::permission`], and whether [`Cached`] may keep the answer.
    /// `false` for one taken from an old listing (#18042): caching it would
    /// stretch its bound to the cache TTL and start a new stale-WRITE grace.
    fn cacheable_permission(&self, repo: &str) -> (Permission, bool) {
        (self.permission(repo), true)
    }

    /// A live answer under the credential in use: never served from a cache
    /// and never upgraded by the stale-WRITE grace (#17347). Used where the
    /// permission probe is the *only* repository check. Probes with no cache
    /// are already live.
    fn current_permission(&self, repo: &str) -> Permission {
        self.permission(repo)
    }

    /// The forge, host and credential this probe answers for: the key space
    /// [`Cached`] files its answers under. Required, with no default, so a new
    /// probe cannot silently inherit another forge's cache entries.
    fn cache_scope(&self) -> CacheScope;
}

/// Which key space a probe's answers live in (#9699). The forge is always
/// part of the key, so a GitHub entry and a Gitea entry for the same
/// `owner/repo` never collide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CacheScope {
    /// `gh` against `GH_HOST` (default `github.com`), under the cache's
    /// `GH_CONFIG_DIR` and any `GH_TOKEN`/`GITHUB_TOKEN`.
    GitHub,
    /// A resolved Gitea connection: its base URL, and [`GiteaProbe::cache_id`]
    /// (the URL, token and username hashed together).
    Gitea { base_url: String, id: String },
    /// No resolved credential: nothing may be cached for it or read on its
    /// behalf, and the stale-WRITE grace never applies.
    Unresolved,
}

/// Seconds a definitive answer is reused. `LOOM_WRITE_SCOPE_TTL_SECS`
/// overrides; default one hour.
pub(crate) fn ttl() -> Duration {
    std::env::var("LOOM_WRITE_SCOPE_TTL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(Duration::from_secs(3600), Duration::from_secs)
}

const UNKNOWN_TTL: Duration = Duration::from_secs(60);
/// How long a verified WRITE may stand in for a probe that cannot answer.
pub(crate) const STALE_WRITE_GRACE: Duration = Duration::from_secs(24 * 3600);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The production probe: `gh api` under a given credential environment.
pub(crate) struct GhProbe {
    gh: PathBuf,
    /// `GH_CONFIG_DIR` to run under; `None` inherits the process's.
    config_dir: Option<PathBuf>,
}

impl GhProbe {
    pub(crate) fn new(gh: PathBuf, config_dir: Option<PathBuf>) -> Self {
        Self { gh, config_dir }
    }

    /// One probe read. A read-for-write: it must run on the credential of the
    /// write it gates (#12606), so it is pinned to that writer
    /// (`writer_identity`, the asker-dependent exception
    /// `tests/writer_read_guard.rs` lists for this file) and is never
    /// reader-only. A reader would answer for its own installation and refuse
    /// every repository it does not cover.
    pub(crate) fn invocation(&self, args: &[&str]) -> crate::gh_invocation::GhInvocation {
        use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
        GhInvocation::new(
            Operation::new("write_scope.probe"),
            AccessIntent::Read,
            GhTarget::None,
            PROBE_TIMEOUT,
        )
        .program(&self.gh)
        .gh_config_dir(self.config_dir.as_deref())
        // Asker-dependent: the probe measures THIS credential's write scope.
        .writer_identity()
        .arg("api")
        .args(args)
    }

    /// Counted through the `gh` facade as `write_scope.probe` (#10089). The
    /// explicit `config_dir` is the credential under test, so it overrides
    /// the facade's working-directory lookup; `None` inherits the process's.
    fn api(&self, args: &[&str]) -> Result<String, String> {
        match self.invocation(args).run() {
            crate::cmd_out::CmdOutcome::Ran(o) if o.status.success() => {
                Ok(String::from_utf8_lossy(&o.stdout).into_owned())
            }
            other => Err(other
                .failure_reason("gh api")
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()),
        }
    }
}

/// Leg 1's finding for a `permissions` object with no role set. It is what a
/// user with no access gets — and what an App installation token gets even on
/// a repository it writes to, so on its own it is no verdict about an App.
pub(crate) const NO_REPOSITORY_ROLE: &str = "repository role `none`";

/// Whether leg 1 named a real role below WRITE (`pull`, `triage`). Only a
/// user token is ever told one, and for a user token leg 1 is the whole
/// answer: definitive, whatever the installation listing would have said.
pub(crate) fn names_a_lesser_role(p: &Permission) -> bool {
    matches!(p, Permission::Insufficient(why) if why != NO_REPOSITORY_ROLE)
}

/// Classify leg 1's `permissions` object.
pub(crate) fn classify_repo_permissions(json: &str) -> Option<Permission> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    let p = v.as_object()?;
    let has = |k: &str| p.get(k).and_then(serde_json::Value::as_bool) == Some(true);
    if has("admin") || has("maintain") || has("push") {
        return Some(Permission::Write);
    }
    let role = ["triage", "pull"]
        .into_iter()
        .find(|k| has(k))
        .unwrap_or("none");
    Some(Permission::Insufficient(format!("repository role `{role}`")))
}

use crate::forge_repo_facts::installation;

impl PermissionProbe for GhProbe {
    fn permission(&self, repo: &str) -> Permission {
        self.cacheable_permission(repo).0
    }

    fn cacheable_permission(&self, repo: &str) -> (Permission, bool) {
        self.probe_permission(repo, installation::lookup_or_recent)
    }

    fn current_permission(&self, repo: &str) -> Permission {
        let live = |gh: &Path, cred: &installation::Credential, repo: &str| installation::Scoped {
            answer: installation::lookup_current(gh, cred, repo),
            old: false,
            installation: false,
        };
        self.probe_permission(repo, live).0
    }

    fn cache_scope(&self) -> CacheScope {
        CacheScope::GitHub
    }
}

impl GhProbe {
    /// `lookup` answers the snapshot; the second half of the result is whether
    /// the answer may be cached.
    fn probe_permission(
        &self,
        repo: &str,
        lookup: impl Fn(&Path, &installation::Credential, &str) -> installation::Scoped,
    ) -> (Permission, bool) {
        // W8: the writer's own installation snapshot answers the installation
        // leg; leg 1 runs only for a user token or when it cannot answer.
        let cred = installation::Credential::writer(self.config_dir.clone());
        let mut found = lookup(&self.gh, &cred, repo);
        if matches!(found.answer, installation::Answer::Listed(None))
            && remint_writer_token(repo, &cred)
        {
            found = lookup(&self.gh, &cred, repo);
        }
        if let Some(p) = super::probe_snapshot::from_scoped(&found, || self.repo_leg(repo)) {
            return (p, !found.old);
        }
        (self.legacy_permission(repo), true)
    }
}

/// A writer token's repository set is fixed when it is minted (#9247), so a
/// repo created after the mint is absent from its `installation/repositories`
/// listing no matter how often the snapshot is refreshed (#13306: a 16-repo
/// view of a 119-repo installation). When a miss refresh still lists the repo
/// absent, force one re-mint for the owner (debounced) and drop the stale
/// snapshot so the caller re-reads under the new token. `true` when a fresh
/// token is published and the lookup should be repeated.
fn remint_writer_token(repo: &str, cred: &installation::Credential) -> bool {
    static DEBOUNCE: std::sync::OnceLock<crate::stale_token_retry::Debounce> =
        std::sync::OnceLock::new();
    let owner = crate::credential_preflight::owner_of_nwo(repo);
    if !DEBOUNCE
        .get_or_init(Default::default)
        .admit(owner, std::time::Instant::now())
    {
        return false;
    }
    if force_remint(repo).is_none() {
        return false;
    }
    log::warn!(
        "write_scope: {repo} absent from the writer installation listing after a miss refresh; \
         re-minted the {owner} installation token (#13306)"
    );
    installation::forget(cred);
    true
}

#[cfg(not(test))]
fn force_remint(repo: &str) -> Option<PathBuf> {
    crate::credential_preflight::force_refresh_owner_credential_for_repo(repo)
}

#[cfg(test)]
fn force_remint(repo: &str) -> Option<PathBuf> {
    TEST_REMINT.with(|slot| slot.borrow().as_ref().and_then(|f| f(repo)))
}

#[cfg(test)]
pub(super) type TestRemint = Box<dyn Fn(&str) -> Option<PathBuf>>;

#[cfg(test)]
thread_local! {
    pub(super) static TEST_REMINT: std::cell::RefCell<Option<TestRemint>> =
        const { std::cell::RefCell::new(None) };
}

impl GhProbe {
    /// Leg 1 alone: `GET repos/{repo}` → `permissions`.
    fn repo_leg(&self, repo: &str) -> Result<Option<Permission>, String> {
        let path = format!("repos/{repo}");
        self.api(&[&path, "--jq", ".permissions // {}"])
            .map(|s| classify_repo_permissions(&s))
    }

    /// Both legs, as before W8 (the snapshot is switched off).
    fn legacy_permission(&self, repo: &str) -> Permission {
        let path = format!("repos/{repo}");
        let leg1 = self
            .api(&[&path, "--jq", ".permissions // {}"])
            .map(|s| classify_repo_permissions(&s));
        if let Ok(Some(Permission::Write)) = leg1 {
            return Permission::Write;
        }
        let leg2 = self.api(&[
            "installation/repositories",
            "--paginate",
            "--jq",
            ".repositories[].full_name",
        ]);
        match (leg1, leg2) {
            (_, Ok(list)) if list.lines().any(|l| l.trim().eq_ignore_ascii_case(repo)) => {
                Permission::Write
            }
            (_, Ok(_)) => Permission::Insufficient(NOT_IN_INSTALLATION.into()),
            (Ok(Some(p)), Err(_)) => p,
            (Ok(None), Err(e)) => Permission::Unknown(format!("unparseable permissions ({e})")),
            (Err(e), Err(_)) => Permission::Unknown(e),
        }
    }
}

/// Classify Gitea's `permissions` object from a `GET
/// /api/v1/repos/{owner}/{repo}` response body (#9699). Gitea computes it for
/// the authenticated user: `admin` / `push` / `pull`. `push` or `admin` is
/// WRITE; anything less is `Insufficient`, naming the role it does have.
/// `None` when the body is not a repo object with a `permissions` object —
/// the caller answers `Unknown` on it.
pub(crate) fn classify_gitea_permissions(body: &str) -> Option<Permission> {
    let v: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let p = v.get("permissions")?.as_object()?;
    let has = |k: &str| p.get(k).and_then(serde_json::Value::as_bool) == Some(true);
    if has("admin") || has("push") {
        return Some(Permission::Write);
    }
    let role = if has("pull") { "pull" } else { "none" };
    Some(Permission::Insufficient(format!("repository role `{role}`")))
}

/// Split curl's `-o - -w "\n%{http_code}"` output into the response body and
/// the numeric status. The marker is the *last* newline: a JSON body never
/// contains a raw one. Shared with the Gitea comment transport (#14940), so
/// the two curl callers cannot drift on the convention.
pub(crate) fn split_body_and_status(raw: &str) -> Option<(&str, u16)> {
    let (body, code) = raw.rsplit_once('\n')?;
    Some((body, code.trim().parse().ok()?))
}

/// The Gitea production probe (#9699): `GET {base}/api/v1/repos/{owner}/{repo}`
/// with the resolved credential, classified by
/// [`classify_gitea_permissions`]. House style is the sync `curl` subprocess
/// (`tokens_pool::check`, `script_helpers::usage`): the probe runs deep inside
/// sync daemon passes, and — as there — the credential is never placed in
/// argv, where it would be world-readable via `/proc/<pid>/cmdline` and `ps`
/// (#5982); the `Authorization` header is written to curl's stdin (`-H @-`).
///
/// Anything that is not a 200 carrying a parseable `permissions` object is
/// `Unknown`, which the caller fails closed on: a wrong URL, a refused
/// credential or an outage refuses the write rather than guessing.
pub(crate) struct GiteaProbe {
    /// The resolved connection; `Err` carries why it could not resolve (no
    /// credential configured, Basic auth over `http://`, …) and answers
    /// `Unknown`.
    resolved: Result<crate::forge_cmd::GiteaConfig, String>,
    /// The resolved connection hashed once (digest only — the token is never
    /// stored), for [`cache_key`]; empty when unresolved.
    id: String,
}

impl GiteaProbe {
    /// The Gitea connection a write from `root` carries (#14940): the same
    /// resolution this probe authenticates with (env overrides, then config),
    /// so a vetted write uses the instance, repository and credential the
    /// permission check approved — never a second, differently-resolved one.
    /// `Err` carries why it could not resolve (no credential, a malformed
    /// config, …), which the caller fails closed on.
    pub(crate) fn writer_connection(root: &Path) -> Result<crate::forge_cmd::GiteaConfig, String> {
        Self::resolve(root)
    }

    /// Resolve the credential writes from `root` will carry. `GITEA_URL`
    /// beats `.loom/config.json`'s `forge.gitea.url`; the token falls back
    /// `GITEA_TOKEN`, then config, then `FORGE_TOKEN` (the generic fallback
    /// `defaults/docs/forge-authentication.md` documents — a repository's own
    /// config should outrank a machine-wide generic token); `GITEA_USERNAME`
    /// beats config. Validation (no `:` in a Basic-auth username, HTTPS for
    /// Basic auth) is `gitea_config_from_forge`'s, not duplicated here.
    pub(crate) fn for_root(root: &Path) -> Self {
        use sha2::{Digest, Sha256};
        let resolved = Self::resolve(root);
        let id = resolved
            .as_ref()
            .ok()
            .map(|c| {
                hex::encode(
                    &Sha256::digest(format!(
                        "{}\0{}\0{}",
                        c.base_url,
                        c.token,
                        c.username.as_deref().unwrap_or_default()
                    ))[..16],
                )
            })
            .unwrap_or_default();
        Self { resolved, id }
    }

    /// The connection this probe resolved and authenticates with, for a caller
    /// that must write with exactly it (#14940); `None` when unresolved.
    pub(crate) fn connection(&self) -> Option<crate::forge_cmd::GiteaConfig> {
        self.resolved.as_ref().ok().cloned()
    }

    /// The resolved connection's digest; empty when the connection could not
    /// resolve. Production reads it through [`PermissionProbe::cache_scope`].
    #[cfg(test)]
    pub(crate) fn cache_id(&self) -> &str {
        &self.id
    }

    fn resolve(root: &Path) -> Result<crate::forge_cmd::GiteaConfig, String> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let mut forge = crate::forge_cmd::resolve_forge_config(Some(root));
        if !forge.is_object() {
            forge = serde_json::Value::Object(serde_json::Map::new());
        }
        let obj = forge.as_object_mut().ok_or("forge is not an object")?;
        let gitea = obj
            .entry("gitea")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let Some(o) = gitea.as_object_mut() else {
            return Err("`forge.gitea` is not an object".into());
        };
        // The config's own token, read before the env overrides land: the
        // fallback order is GITEA_TOKEN, then config, then FORGE_TOKEN.
        let config_token = o
            .get("token")
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string);
        let mut set = |key: &str, value: Option<String>| {
            if let Some(v) = value {
                o.insert(key.to_string(), serde_json::Value::String(v));
            }
        };
        set("url", env("GITEA_URL"));
        set(
            "token",
            env("GITEA_TOKEN")
                .or(config_token)
                .or_else(|| env("FORGE_TOKEN")),
        );
        set("username", env("GITEA_USERNAME"));
        let cfg = crate::forge_cmd::gitea_config_from_forge(&forge).map_err(|e| e.to_string())?;
        // The header goes to curl's stdin (`-H @-`), one header per line: a
        // CR or LF in the credential would smuggle extra header lines in.
        let has_break = |v: &str| v.contains(['\r', '\n']);
        if has_break(&cfg.token) || cfg.username.as_deref().is_some_and(has_break) {
            return Err("the Gitea credential contains a line break".into());
        }
        Ok(cfg)
    }

    fn probe(&self, cfg: &crate::forge_cmd::GiteaConfig, repo: &str) -> Permission {
        let (status, body) = match gitea_get(cfg, &format!("repos/{repo}")) {
            Ok(answer) => answer,
            Err(why) => return Permission::Unknown(why),
        };
        // A 200 with a parseable `permissions` object is the only definitive
        // answer; every other status (a wrong URL 404s, a refused credential
        // 401/403s) is `Unknown` — the issue's fail-closed rule.
        if status != 200 {
            return Permission::Unknown(format!("the Gitea API answered {status}"));
        }
        classify_gitea_permissions(&body)
            .unwrap_or_else(|| Permission::Unknown("unparseable repo payload".into()))
    }
}

/// The Gitea connection a read or a write from `root` carries: the one
/// resolver for the write-scope probe and for the native reads
/// ([`crate::gitea_read`]), so a read never runs under a credential a write
/// would not carry.
pub(crate) fn gitea_connection(root: &Path) -> Result<crate::forge_cmd::GiteaConfig, String> {
    GiteaProbe::resolve(root)
}

/// One authenticated `GET {base}/api/v1/{path}` on a resolved connection.
/// House style is the sync `curl` subprocess (`tokens_pool::check`,
/// `script_helpers::usage`): the credential is never placed in argv, where it
/// would be world-readable via `/proc/<pid>/cmdline` and `ps` (#5982); the
/// `Authorization` header is written to curl's stdin (`-H @-`).
///
/// `Err` is why nothing was read: curl could not run, or answered no status
/// line. A refusal from the server is `Ok` with its status and body, which
/// every caller fails closed on.
pub(crate) fn gitea_get(
    cfg: &crate::forge_cmd::GiteaConfig,
    path: &str,
) -> Result<(u16, String), String> {
    gitea_get_formatted(cfg, path, false)
}

/// Include Gitea's optional advertised listing size so a reader can detect a
/// truncated listing even when the server answers the next page with HTTP 200.
pub(crate) fn gitea_get_counted(
    cfg: &crate::forge_cmd::GiteaConfig,
    path: &str,
) -> Result<(u16, String, Option<usize>), String> {
    // The headers are dumped ahead of the body (`-D -`), which every curl
    // writes; curl's `--write-out` header selector needs 7.84 (#15161).
    let (status, dumped) = gitea_get_formatted(cfg, path, true)?;
    let (body, total) = split_counted(&dumped)?;
    Ok((status, body.to_owned(), total))
}

/// Split what `curl -D - -o -` wrote ahead of the status marker into the
/// body and the advertised listing size. The header block ends at the first
/// blank line, so a body holding one — or the text `X-Total-Count` — is never
/// read as headers; `-q` and no `--location` keep curl to a single block.
///
/// A response that closes no header block is `Err`, never `Ok(.., None)`: an
/// unreadable count must not pass for an answer that carries none.
fn split_counted(dumped: &str) -> Result<(&str, Option<usize>), String> {
    let end = header_block_end(dumped).ok_or("the Gitea API answered no header block")?;
    let (headers, body) = dumped.split_at(end);
    Ok((body, x_total_count(headers)?))
}

/// The byte offset just past the first blank line, which ends a dumped
/// header block; `None` when the dump never closes one. Either line ending
/// counts: a server may answer with bare LF.
fn header_block_end(dumped: &str) -> Option<usize> {
    let mut end = 0;
    for line in dumped.split_inclusive('\n') {
        end += line.len();
        if line == "\n" || line == "\r\n" {
            return Some(end);
        }
    }
    None
}

/// Gitea's advertised listing size from a dumped header block: `None` when
/// the answer carries none (a single-object answer never does), exactly one
/// readable count as `Some`, and `Err` for a count that is present but is not
/// exactly one number.
fn x_total_count(headers: &str) -> Result<Option<usize>, String> {
    const INVALID: &str = "invalid Gitea X-Total-Count";
    let mut total: Option<usize> = None;
    for line in headers.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("x-total-count") {
            continue;
        }
        if total.is_some() {
            return Err(INVALID.into());
        }
        total = Some(value.trim().parse().map_err(|_| INVALID)?);
    }
    Ok(total)
}

fn gitea_get_formatted(
    cfg: &crate::forge_cmd::GiteaConfig,
    path: &str,
    dump_headers: bool,
) -> Result<(u16, String), String> {
    let auth = match &cfg.username {
        // base64 of `user:password`, computed here so the credential
        // still never reaches argv (curl's own `-u` would put it there).
        Some(u) => {
            use base64::engine::general_purpose;
            use base64::Engine as _;
            format!(
                "Authorization: Basic {}\n",
                general_purpose::STANDARD.encode(format!("{u}:{}", cfg.token))
            )
        }
        None => format!("Authorization: token {}\n", cfg.token),
    };
    let mut cmd = Command::new("curl");
    // `-q` must come first: it stops `~/.curlrc` adding `--location`, a
    // proxy or anything else to a credentialed request. `--globoff` keeps
    // `{}`/`[]` in the interpolated repo slug literal.
    cmd.args(["-q", "--globoff", "--silent", "--show-error", "--max-time"])
        .arg(PROBE_TIMEOUT.as_secs_f64().to_string())
        .arg("-o")
        .arg("-")
        .arg("-w")
        .arg("\n%{http_code}");
    if dump_headers {
        cmd.args(["-D", "-"]);
    }
    cmd.arg("-H")
        .arg("@-")
        .arg(format!("{}/api/v1/{path}", cfg.base_url))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return Err("could not spawn curl".into());
    };
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        let _ = stdin.write_all(auth.as_bytes());
    }
    let output = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "curl exit {}: {}",
            output.status.code().unwrap_or(-1),
            why.trim().lines().next().unwrap_or_default()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let Some((body, status)) = split_body_and_status(&raw) else {
        return Err("the Gitea API answered nothing parseable".into());
    };
    Ok((status, body.to_string()))
}

impl PermissionProbe for GiteaProbe {
    fn permission(&self, repo: &str) -> Permission {
        match &self.resolved {
            Ok(cfg) => self.probe(cfg, repo),
            Err(why) => Permission::Unknown(why.clone()),
        }
    }

    fn cache_scope(&self) -> CacheScope {
        match &self.resolved {
            Ok(cfg) => CacheScope::Gitea {
                base_url: cfg.base_url.clone(),
                id: self.id.clone(),
            },
            Err(_) => CacheScope::Unresolved,
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DiskEntry {
    write: bool,
    detail: String,
    at: u64,
    /// [`credential_tag`] of the credential that was probed (empty on an
    /// entry written before #9247, which simply ages out).
    #[serde(default)]
    cred: String,
}

/// Where the on-disk entry lives: `LOOM_WRITE_SCOPE_CACHE_DIR`, else
/// `<host-wide temp root>/loom-write-scope`.
///
/// The default is the one directory every loom process of this user on the
/// host shares, whatever `TMPDIR` this process was launched with. Both
/// spawners hand a session a private `TMPDIR` ([`crate::agent_session::isolation`],
/// [`crate::native_tools::provision::state`]) that is reclaimed with the
/// session, so an entry kept under it died with the dispatch that verified
/// it and the stale-WRITE grace was empty for exactly the next dispatch that
/// needed it: a `create-pr.sh` that reached `forge may-write` during a REST
/// quota outage was refused on a host that had verified the same WRITE an
/// hour earlier (#17002). An entry is already bound to one credential and one
/// repository by its key, so processes sharing the directory is the same
/// trust as a daemon restart.
pub(crate) fn cache_dir() -> PathBuf {
    match std::env::var("LOOM_WRITE_SCOPE_CACHE_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => shared_tmp_root().join("loom-write-scope"),
    }
}

/// The temp root [`cache_dir`] is shared under: what a process with no
/// `TMPDIR` resolves to ([`crate::forge_etag_store::host_tmp_base_from`]),
/// never this process's own.
///
/// Test builds keep the `TMPDIR`-following base for a thread that pins no
/// root, so no existing test moves and none reaches the host's real cache
/// directory; a test of the default itself pins one with
/// `set_test_cache_root`.
fn shared_tmp_root() -> PathBuf {
    #[cfg(not(test))]
    {
        crate::forge_etag_store::host_tmp_base_from(None)
    }
    #[cfg(test)]
    {
        TEST_CACHE_ROOT
            .with(|root| root.borrow().clone())
            .unwrap_or_else(crate::forge_etag_store::host_tmp_base)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_CACHE_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Pin THIS test thread's stand-in for the host-wide temp root (`None` = the
/// base every other test already uses), so a test can drive the default
/// [`cache_dir`] without touching the host's real cache directory.
#[cfg(test)]
pub(super) fn set_test_cache_root(root: Option<PathBuf>) {
    TEST_CACHE_ROOT.with(|slot| *slot.borrow_mut() = root);
}

/// One remembered answer, and when WRITE was last actually verified.
#[derive(Clone)]
struct MemEntry {
    p: Permission,
    at: SystemTime,
    last_write: Option<SystemTime>,
    /// [`credential_tag`] of the credential that was probed.
    cred: String,
}

fn memory() -> &'static Mutex<HashMap<String, MemEntry>> {
    static M: OnceLock<Mutex<HashMap<String, MemEntry>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The cache key: which forge and host, which credential, which repository;
/// `None` for [`CacheScope::Unresolved`], which is never cached. The forge
/// name leads the key material, so the GitHub and Gitea key spaces cannot
/// overlap for the same `owner/repo` (#9699).
///
/// GitHub material is `GH_HOST`, the `GH_CONFIG_DIR` and `GH_TOKEN` /
/// `GITHUB_TOKEN` (a token is folded in as a digest, never stored). Gitea's is
/// the base URL plus [`GiteaProbe::cache_id`] — the resolved connection hashed
/// once when the probe was built, so the key always matches exactly the
/// credential a write would carry (a config-file token included).
pub(crate) fn cache_key(
    config_dir: Option<&Path>,
    scope: &CacheScope,
    repo: &str,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    let repo = repo.to_ascii_lowercase();
    let material = format!("{}\0{repo}", credential_material(config_dir, scope)?);
    Some(hex::encode(&Sha256::digest(material)[..16]))
}

/// The credential half of [`cache_key`], as a digest: what every answer
/// probed under one credential has in common, whichever repository it is
/// about ([`expire_credential`]). Never the token itself.
fn credential_tag(config_dir: Option<&Path>, scope: &CacheScope) -> Option<String> {
    use sha2::{Digest, Sha256};
    let material = credential_material(config_dir, scope)?;
    Some(hex::encode(&Sha256::digest(material)[..16]))
}

/// Forge, host and credential: [`cache_key`]'s material before the
/// repository is appended.
fn credential_material(config_dir: Option<&Path>, scope: &CacheScope) -> Option<String> {
    Some(match scope {
        CacheScope::Unresolved => return None,
        CacheScope::GitHub => {
            let token = ["GH_TOKEN", "GITHUB_TOKEN"]
                .iter()
                .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                .unwrap_or_default();
            let host = std::env::var("GH_HOST")
                .ok()
                .filter(|h| !h.trim().is_empty())
                .unwrap_or_else(|| "github.com".into())
                .to_ascii_lowercase();
            let env_dir = std::env::var("GH_CONFIG_DIR").unwrap_or_default();
            let dir = config_dir.map_or(env_dir, |d| d.display().to_string());
            format!("github\0{host}\0{dir}\0{token}")
        }
        CacheScope::Gitea { base_url, id } => {
            if id.is_empty() {
                return None;
            }
            format!("gitea\0{base_url}\0{id}")
        }
    })
}

/// Expire every answer cached for one credential, whichever repository it is
/// about (#9247): its token was just re-minted, so an answer probed under the
/// old one says nothing about the new. The next question re-probes.
///
/// A memory entry is expired, not removed, so a verified WRITE keeps its
/// stale-while-unverifiable grace across the re-probe; disk entries carrying
/// this credential's tag are deleted.
pub(crate) fn expire_credential(config_dir: Option<&Path>, scope: &CacheScope) {
    let Some(tag) = credential_tag(config_dir, scope) else {
        return;
    };
    if let Ok(mut m) = memory().lock() {
        for e in m.values_mut().filter(|e| e.cred == tag) {
            e.at = UNIX_EPOCH;
        }
    }
    let Ok(entries) = std::fs::read_dir(cache_dir()) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        let ours = path.extension().is_some_and(|x| x == "json")
            && std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<DiskEntry>(&s).ok())
                .is_some_and(|e| e.cred == tag);
        if ours {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// A probe with the memory + disk cache in front of it. The key space comes
/// from the probe itself ([`PermissionProbe::cache_scope`]), never from the
/// caller, so a probe cannot be filed under another forge's answers.
pub(crate) struct Cached<P> {
    pub(crate) inner: P,
    pub(crate) key_dir: Option<PathBuf>,
}

/// An `Unknown` becomes WRITE when WRITE was verified recently enough.
fn with_grace(p: Permission, last_write: Option<SystemTime>, now: SystemTime) -> Permission {
    let recent = last_write
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|age| age < STALE_WRITE_GRACE);
    match p {
        Permission::Unknown(why) if recent => {
            log::debug!(
                "write_scope: probe could not answer ({why}); using the WRITE verified <24h ago"
            );
            Permission::Write
        }
        other => other,
    }
}

impl<P: PermissionProbe> PermissionProbe for Cached<P> {
    fn cache_scope(&self) -> CacheScope {
        self.inner.cache_scope()
    }

    fn permission(&self, repo: &str) -> Permission {
        self.lookup(repo, false)
    }

    fn current_permission(&self, repo: &str) -> Permission {
        self.lookup(repo, true)
    }
}

impl<P: PermissionProbe> Cached<P> {
    /// `live`: skip every cached read and the stale-WRITE grace; the fresh
    /// answer is still filed so later cached reads benefit.
    fn lookup(&self, repo: &str, live: bool) -> Permission {
        let probe = || {
            if live {
                (self.inner.current_permission(repo), true)
            } else {
                self.inner.cacheable_permission(repo)
            }
        };
        let Some(key) = cache_key(self.key_dir.as_deref(), &self.inner.cache_scope(), repo) else {
            // No resolved credential: no cache entry may answer for it and no
            // grace may upgrade it. Even a WRITE from such a probe is a
            // contradiction, so it refuses too.
            return match probe().0 {
                Permission::Write => {
                    Permission::Unknown("no resolved credential to verify WRITE".into())
                }
                other => other,
            };
        };
        let cred =
            credential_tag(self.key_dir.as_deref(), &self.inner.cache_scope()).unwrap_or_default();
        let now = SystemTime::now();
        let fresh = |at: SystemTime, p: &Permission| {
            // A snapshot miss is short-lived too (#13152): a repo added to a
            // selected-repositories install later must be picked up quickly.
            let short = matches!(p, Permission::Unknown(_))
                || matches!(p, Permission::Insufficient(d) if d == NOT_IN_INSTALLATION);
            let limit = if short { UNKNOWN_TTL } else { ttl() };
            now.duration_since(at).is_ok_and(|age| age < limit)
        };
        let mem = memory().lock().ok().and_then(|m| m.get(&key).cloned());
        let mut last_write = mem.as_ref().and_then(|e| e.last_write);
        if let Some(e) = mem.as_ref().filter(|_| !live) {
            if fresh(e.at, &e.p) {
                return with_grace(e.p.clone(), last_write, now);
            }
        }
        let path = cache_dir().join(format!("{key}.json"));
        if !live && crate::forge_etag_store::private_dir(&cache_dir(), false) {
            if let Some(e) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str::<DiskEntry>(&s).ok())
            {
                let at = UNIX_EPOCH + Duration::from_secs(e.at);
                let p = if e.write {
                    last_write = last_write.max(Some(at));
                    Permission::Write
                } else {
                    Permission::Insufficient(e.detail)
                };
                if fresh(at, &p) {
                    return p;
                }
            }
        }
        let (p, keep) = probe();
        if !keep {
            return p;
        }
        // #12074: an Unknown because the work-finder tick's read deadline
        // passed says nothing about the credential; caching it would make
        // passes outside the tick read Deny for a minute.
        if matches!(p, Permission::Unknown(_)) && crate::gh_invocation::read_deadline::passed() {
            return if live {
                p
            } else {
                with_grace(p, last_write, now)
            };
        }
        match &p {
            Permission::Write => last_write = Some(now),
            Permission::Insufficient(_) => last_write = None,
            Permission::Unknown(_) => {}
        }
        if let Ok(mut m) = memory().lock() {
            m.insert(
                key,
                MemEntry {
                    p: p.clone(),
                    at: now,
                    last_write,
                    cred: cred.clone(),
                },
            );
        }
        let entry = match &p {
            Permission::Write => Some((true, String::new())),
            Permission::Insufficient(d) => Some((false, d.clone())),
            Permission::Unknown(_) => None,
        };
        if let Some((write, detail)) = entry {
            write_entry(
                &path,
                &DiskEntry {
                    write,
                    detail,
                    at: now_epoch_secs(),
                    cred,
                },
            );
        }
        if live {
            p
        } else {
            with_grace(p, last_write, now)
        }
    }
}

fn write_entry(path: &Path, entry: &DiskEntry) {
    crate::forge_etag_store::write_private_json(path, entry);
}

/// Forget every in-memory answer (tests).
#[cfg(test)]
pub(crate) fn clear_memory() {
    if let Ok(mut m) = memory().lock() {
        m.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_disk_write_leaves_no_temp_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        assert!(crate::forge_etag_store::private_dir(dir.path(), true));
        let path = dir.path().join("entry.json");
        std::fs::create_dir(&path).unwrap();
        let entry = DiskEntry {
            write: true,
            detail: String::new(),
            at: 0,
            cred: String::new(),
        };

        write_entry(&path, &entry);

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["entry.json"]);
    }

    /// What `curl -D - -o -` writes ahead of the status marker: a CRLF
    /// header block, then the body.
    fn dumped(headers: &str, body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\n{headers}\r\n{body}")
    }

    #[test]
    fn counted_read_takes_the_count_from_the_header_block_in_any_case() {
        let raw = dumped("Content-Type: application/json\r\nX-TOTAL-COUNT: 42\r\n", "[{}]");
        assert_eq!(split_counted(&raw), Ok(("[{}]", Some(42))));
        let raw = dumped("x-total-count: 7\r\n", "[]");
        assert_eq!(split_counted(&raw), Ok(("[]", Some(7))));
        let raw = dumped("X-Total-Count: 0\r\n", "");
        assert_eq!(split_counted(&raw), Ok(("", Some(0))));
    }

    #[test]
    fn counted_read_keeps_a_body_blank_line_and_header_text_for_the_body() {
        // The header block ends at the FIRST blank line: everything after it
        // is body, however it is shaped.
        let body = "[{\"body\":\"X-Total-Count: 9\"}]\n\nX-Total-Count: 9\n";
        let raw = dumped("X-Total-Count: 2\r\n", body);
        assert_eq!(split_counted(&raw), Ok((body, Some(2))));
    }

    #[test]
    fn counted_read_answers_none_when_the_response_carries_no_count() {
        // A single-object answer (`issues/{n}`) advertises no listing size;
        // a reader that needs one fails closed on `None` itself.
        let raw = dumped("Content-Type: application/json\r\n", "{\"number\":12}");
        assert_eq!(split_counted(&raw), Ok(("{\"number\":12}", None)));
    }

    #[test]
    fn counted_read_rejects_a_count_it_cannot_read() {
        for headers in [
            "X-Total-Count: many\r\n",
            "X-Total-Count: 42, 43\r\n",
            "X-Total-Count: 42\r\nX-Total-Count: 43\r\n",
        ] {
            let raw = dumped(headers, "[]");
            assert_eq!(split_counted(&raw), Err("invalid Gitea X-Total-Count".into()));
        }
    }

    #[test]
    fn counted_read_rejects_a_response_without_a_header_block() {
        // Never `Ok(.., None)`: a dump that closes no block is not an answer
        // without a count.
        for raw in ["[]", "HTTP/1.1 200 OK\r\nX-Total-Count: 42\r\n"] {
            assert_eq!(split_counted(raw), Err("the Gitea API answered no header block".into()));
        }
    }

    #[test]
    fn counted_read_accepts_bare_lf_line_endings() {
        let raw = "HTTP/1.1 200 OK\nX-Total-Count: 3\n\n[]";
        assert_eq!(split_counted(raw), Ok(("[]", Some(3))));
    }
}
