//! The production [`Transport`]: `gh api --include`, under the daemon's own
//! forge credentials.
//!
//! No new credential is introduced. For a store owned by `OWNER`:
//!
//! - **Reads run on a reader App, never the writer** (operator ruling #12394,
//!   #12584) — the reader the workspace's roster (`forge.identities`,
//!   [`crate::forge_identity`]) routes `OWNER/REPO` to
//!   ([`crate::forge_identity::read_credential_in`]). A rate limit or a
//!   refused token withdraws that reader ([`crate::forge_identity::withdraw_after`])
//!   and the next one serves the read; with none left the read fails as
//!   **shed** and the caller keeps its last copy. A `404` from a reader that
//!   can see the repository (it served the repository recently, or answers
//!   `GET repos/OWNER/REPO`) is the item's own answer — "this ref does not
//!   exist" — not a coverage gap (#10718's concern).
//! - **A pooled host with no published reader token** — a freshly provisioned
//!   one whose daemon has never refreshed one — mints a reader installation
//!   token for the store before the read is shed (#14730):
//!   [`crate::forge_identity::provision_bootstrap_reader`] through the
//!   workspace's own `github-app-token.sh`, published where the routing
//!   looks, so the standalone `fleet-config render` that must advance the
//!   cache past a stale `stopped` can. The read stays reader-only whatever
//!   happens: a mint that cannot be provisioned fails the read with the
//!   setup step named ([`GhTransport::bootstrap_failure`]), never the writer.
//! - **On a host with no reader pool at all** the writer is the only
//!   credential there is, and reads use it: the writer App (`forge.githubApp`)
//!   installation token for the store, minted through the workspace's
//!   `github-app-token.sh` ([`crate::credential_preflight::RealGithubAppMinter`],
//!   which reuses its own on-disk token cache) and published to the same
//!   per-owner `GH_CONFIG_DIR` the daemon uses for cross-owner repos
//!   ([`crate::credential_preflight::github_app_gh_config_dir_for_owner`]),
//!   else **ambient `gh` auth** when no GitHub App is configured at all (a
//!   standalone install). That is the one place this file pins the writer on
//!   a read (`tests/writer_read_guard.rs`).
//! - **A gateway-only host** — no reader in the roster, a gateway profile
//!   configured for the store's owner — is not such a host for a *cacheable*
//!   read (2AMLogic/loom#17514, decided 2026-12-21): the gateway is its read
//!   route, so a `fleet.json` read the gateway cannot answer (down,
//!   withdrawn for an outage, refusing, missing after key refresh) is **shed**
//!   and the caller keeps its last copy, never run on the writer. That is the break-glass decision of
//!   2AMLogic/2am#4581 (drop the direct fallback; "a gateway outage stops
//!   `fleet_store` until the gateway is back") and the #12394 ruling; the
//!   store still never *depends* on the gateway, since it serves its last
//!   copy, and the store-independent unset stays the host-local
//!   `.loom-local/local.json` (`"forge": {"gateway": null}`). In the 24 h to
//!   2026-12-21T04:57Z this fallback was 560 direct reads fleet-wide against
//!   12,293 through the gateway.
//! - **The fresh claim read stays on that no-pool leg** ([`GhTransport::get_fresh`]):
//!   it never uses the gateway (2am#15098, a claim must not be answered from
//!   a relay cache), so a gateway-only host has no reader route for it
//!   either, and shedding it would stop the workspace resync on every fleet
//!   host. It is the one store read that still reaches the writer there (at
//!   most 119 charged requests per 24 h fleet-wide in the same window: the
//!   72 failed and 47 charged direct rows, less any cacheable ones);
//!   whether that is acceptable, or the claim should go through the relay
//!   instead, is an operator call recorded on 2AMLogic/2am#4815.
//! - **Writes** always run on the writer.
//!
//! Every call runs through [`crate::gh_invocation::GhInvocation`] (#10089),
//! which records it in [`crate::forge_call_stats`] under `fleet_store` /
//! `fleet_store_write`, like the daemon's other conditional reads.

use std::cell::RefCell;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde_json::Value;

use super::fetch::{Reply, Transport};
use crate::credential_preflight::{self as cp, GithubAppMinter, GithubAppOutcome};
use crate::forge_bucket_book::Resource;
use crate::forge_call_stats::{ops, ForgeOp};
use crate::forge_etag_store::TickDeadlineReached;
use crate::forge_identity::{served, Failure, IdentityRole, RouteDecision, RouteRequest};
use crate::gh_invocation::{AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation};
use crate::proc_exec::Completion;

/// Deadline for one store request (#10089: they were unbounded).
const GH_TIMEOUT: Duration = Duration::from_secs(60);

/// Readers one read may try before it is shed.
const MAX_READERS_TRIED: usize = 8;

/// The next usable reader for the transport's repo: `(GH_CONFIG_DIR, app id)`.
type NextReader = dyn Fn() -> Option<(PathBuf, String)>;

/// The gateway's configured policy and published profile for an owner.
type GatewayLookup = dyn Fn(&str) -> crate::forge_gateway::ProfileStatus;

/// `(app id, owner/repo, failure, why)` → withdraw that reader.
type WithdrawReader = dyn Fn(&str, &str, Failure, &str);

/// Provision a bootstrap reader for the transport's repository (#14730):
/// mint-and-publish one through the workspace's own `github-app-token.sh`.
/// `Err(reason)` names the reader setup to fix before starting the daemon.
/// Wired only by the production constructor; test transports shed exactly as
/// they did before.
type BootstrapReader = dyn Fn() -> std::result::Result<(), String>;

/// Which credential a request ran under, for messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// A `GH_CONFIG_DIR` carrying an App installation token.
    ConfigDir {
        /// The directory.
        dir: PathBuf,
        /// `reader app <id>` / `writer app`.
        label: String,
    },
    /// Whatever `gh` resolves on its own.
    Ambient,
}

impl Credential {
    /// Human label.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Credential::ConfigDir { label, .. } => label,
            Credential::Ambient => "ambient gh auth",
        }
    }
}

/// Whether `reader_root` has a reader pool, and the lookup of the next usable
/// reader for `repo` there (`roster_of` is [`crate::forge_identity::resolve`]
/// in production).
fn reader_pool(
    reader_root: PathBuf,
    repo: &str,
    roster_of: fn(&Path) -> crate::forge_identity::Roster,
) -> (bool, Box<NextReader>) {
    let pooled = !roster_of(&reader_root).readers.is_empty();
    let nwo = repo.to_string();
    let next = move || {
        let roster = roster_of(&reader_root);
        crate::forge_identity::read_credential_in(&reader_root, &roster, &nwo, SystemTime::now())
    };
    (pooled, Box::new(next))
}

/// `gh api` transport for one store, resolving credentials against the
/// daemon workspace `workspace_root`.
pub struct GhTransport {
    gh_bin: String,
    workspace_root: PathBuf,
    repo: String,
    /// The workspace has a reader pool (#12584): its reads never run on the
    /// writer.
    pooled: bool,
    /// The reader the next read runs on.
    reader: RefCell<Option<(PathBuf, String)>>,
    next_reader: Box<NextReader>,
    withdraw: Box<WithdrawReader>,
    /// The production bootstrap attempt, including reporting missing mint helpers (#14730).
    bootstrap: Option<Box<BootstrapReader>>,
    /// Why the last bootstrap mint failed, for the caller's recovery message.
    bootstrap_error: RefCell<Option<String>>,
    writer: RefCell<Option<Credential>>,
    last_used: RefCell<Option<Credential>>,
    /// Looked up for each cacheable read so a transport follows its owner's
    /// configured policy and profile availability through refreshes.
    gateway: Box<GatewayLookup>,
    /// Deadline for each `gh api` request ([`GH_TIMEOUT`]; tests shorten it).
    timeout: Duration,
}

impl GhTransport {
    /// A transport for `repo` (`OWNER/REPO`) using the credentials configured
    /// for the daemon workspace at `workspace_root`.
    ///
    /// Callers pass a managed checkout's root (the workspace resync, the head
    /// check), but readers are published under the daemon's workspace root
    /// only, so the pool is resolved there
    /// ([`crate::forge_identity::reader_root`], #12630). The writer credential
    /// still resolves against `workspace_root`.
    #[must_use]
    pub fn new(workspace_root: &Path, repo: &str) -> Self {
        Self::new_with_reader_root(
            workspace_root,
            crate::forge_identity::published_reader_root(),
            repo,
            crate::forge_identity::resolve,
        )
    }

    /// [`GhTransport::new`] with the root readers are published under
    /// (`published`: the daemon's workspace root, else the agent front's;
    /// `None` in a process with neither) and the roster resolver injected.
    /// The reader pool is resolved at `published`, falling back to
    /// `workspace_root`; the writer credential always resolves at
    /// `workspace_root` (#12630).
    fn new_with_reader_root(
        workspace_root: &Path,
        published: Option<&Path>,
        repo: &str,
        roster_of: fn(&Path) -> crate::forge_identity::Roster,
    ) -> Self {
        let reader_root = crate::forge_identity::reader_root_with(workspace_root, published);
        let (pooled, next_reader) = reader_pool(reader_root.clone(), repo, roster_of);
        // #14730: a pooled host whose daemon never published a reader token
        // mints one through the workspace's own minting seam, at the same
        // root the pool resolves against, before its first store read sheds.
        let factory = crate::forge_identity::real_minter_factory(&reader_root);
        let nwo = repo.to_string();
        let bootstrap = Box::new(move || {
            let roster = roster_of(&reader_root);
            crate::forge_identity::provision_bootstrap_reader(
                &reader_root,
                &roster,
                &nwo,
                factory.as_ref(),
            )
        });
        Self::with_readers(
            workspace_root,
            repo,
            pooled,
            next_reader,
            Some(bootstrap),
            Box::new(crate::forge_identity::withdraw_after),
        )
    }

    /// [`GhTransport::new`] with the reader pool injected: whether there is
    /// one (`pooled`), the reader lookup, and the withdrawal.
    #[allow(clippy::type_complexity)]
    fn with_readers(
        workspace_root: &Path,
        repo: &str,
        pooled: bool,
        next_reader: Box<NextReader>,
        bootstrap: Option<Box<BootstrapReader>>,
        withdraw: Box<WithdrawReader>,
    ) -> Self {
        let reader = if pooled { next_reader() } else { None };
        Self {
            gh_bin: std::env::var("LOOM_GH_BIN").unwrap_or_else(|_| "gh".to_string()),
            workspace_root: workspace_root.to_path_buf(),
            repo: repo.to_string(),
            pooled,
            reader: RefCell::new(reader),
            next_reader,
            bootstrap,
            bootstrap_error: RefCell::new(None),
            withdraw,
            writer: RefCell::new(None),
            last_used: RefCell::new(None),
            gateway: Box::new(crate::forge_gateway::profile_status),
            timeout: GH_TIMEOUT,
        }
    }

    /// A transport whose reader pool is a test's (see
    /// [`GhTransport::with_readers`]) and which ignores host gateway profiles,
    /// including withdrawn ones (2am#15098). The gateway tests inject their own.
    #[cfg(test)]
    pub(crate) fn with_test_readers(
        workspace_root: &Path,
        repo: &str,
        pooled: bool,
        next_reader: Box<NextReader>,
        withdraw: Box<WithdrawReader>,
    ) -> Self {
        let mut t = Self::with_readers(workspace_root, repo, pooled, next_reader, None, withdraw);
        t.gateway = Box::new(|_| crate::forge_gateway::ProfileStatus::Unconfigured);
        t
    }

    /// The credential the most recent request ran under.
    #[must_use]
    pub fn last_credential(&self) -> Option<Credential> {
        self.last_used.borrow().clone()
    }

    /// Why the #14730 bootstrap mint last failed, when it was tried and did
    /// not succeed: the recovery step a standalone `fleet-config` command
    /// reports to the operator. `None` when it was never needed, or it
    /// succeeded and the read was served.
    #[must_use]
    pub fn bootstrap_failure(&self) -> Option<String> {
        self.bootstrap_error.borrow().clone()
    }

    fn writer(&self) -> Credential {
        if let Some(c) = self.writer.borrow().as_ref() {
            return c.clone();
        }
        let c = writer_credential(&self.workspace_root, &self.repo);
        *self.writer.borrow_mut() = Some(c.clone());
        c
    }

    /// One GET under `cred`: a reader's (`reader_app` = its app id), else
    /// the writer's — which only a host with no reader pool reaches.
    fn run(
        &self,
        cred: &Credential,
        reader_app: Option<&str>,
        api_path: &str,
        accept: Option<&str>,
        etag: Option<&str>,
    ) -> Result<(Option<crate::forge_listing::HttpResponse>, String, bool)> {
        let inv = self.invocation("fleet_store", ops::GIT_READ_OBJECTS, AccessIntent::Read, cred);
        let inv = match reader_app {
            // A reader the transport routed itself: declared, so the facade
            // keeps it, and no env token can outrank it (#9872).
            Some(app_id) => inv
                .identity_role(IdentityRole::Reader)
                .identity_bucket(&crate::forge_identity::reader_bucket(app_id, &self.repo))
                .without_token_env(),
            // No reader pool on this host: the writer is the only credential
            // there is (#12394's one exception).
            None => inv.writer_identity(),
        };
        let mut inv = inv.args(["api", "--include", "--method", "GET"]);
        if let Some(a) = accept {
            inv = inv.arg("-H").arg(format!("Accept: {a}"));
        }
        if let Some(e) = etag {
            inv = inv.arg("-H").arg(format!("If-None-Match: {e}"));
        }
        let out = self.output(inv.arg(api_path))?;
        let response =
            crate::forge_listing::parse_http_response(&String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        *self.last_used.borrow_mut() = Some(cred.clone());
        Ok((response, stderr, out.status.success()))
    }

    /// A facade invocation of this transport's `gh` in the workspace, under
    /// `cred` (`Ambient` = the facade's own lookup, which is the process's
    /// credential when no App — hence no per-owner config dir — is set up).
    ///
    /// Accounted under `forge_op` against the store repository (#9831). The
    /// target stays [`GhTarget::None`] — the credential is chosen here, not by
    /// the facade's owner lookup — so the repo is named for accounting only.
    fn invocation(
        &self,
        op: &'static str,
        forge_op: ForgeOp,
        intent: AccessIntent,
        cred: &Credential,
    ) -> GhInvocation {
        self.invocation_within(op, forge_op, intent, cred, self.timeout)
    }

    /// [`Self::invocation`] with its own deadline.
    fn invocation_within(
        &self,
        op: &'static str,
        forge_op: ForgeOp,
        intent: AccessIntent,
        cred: &Credential,
        timeout: Duration,
    ) -> GhInvocation {
        let dir = match cred {
            Credential::ConfigDir { dir, .. } => Some(dir.as_path()),
            Credential::Ambient => None,
        };
        GhInvocation::new(Operation::new(op), intent, GhTarget::None, timeout)
            .forge_op(forge_op)
            .identity_scope(None, Some(&self.repo))
            .program(&self.gh_bin)
            .current_dir(&self.workspace_root)
            .gh_config_dir(dir)
            // 2am#4367 P4 break-glass: the facade never routes a store
            // request through the gateway itself. The cacheable reads ask for
            // it explicitly ([`GhTransport::gateway_read`]) and fall back to
            // the readers; every other request (a fresh claim read, a
            // write, the repo probe) stays off it, so `fleet.json` can always
            // be read to unset a broken gateway.
            .gateway_exempt()
    }

    /// Run `inv` to an exit (any status); a spawn failure or timeout is `Err`.
    /// A timed-out write may still have been applied — the error says so.
    /// A read the tick deadline stopped is [`TickDeadlineReached`] (#18027).
    fn output(&self, inv: GhInvocation) -> Result<Output> {
        match inv.execute() {
            Ok(GhCompletion::Captured(Completion::Exited(out))) => Ok(out),
            Ok(GhCompletion::DeadlineReached | GhCompletion::DeadlineCut { .. }) => {
                Err(TickDeadlineReached.into())
            }
            // #18046: nothing was sent. Keep the deferral's words, so a
            // writer can tell a held write from a timeout.
            Ok(GhCompletion::WriteDeferred {
                reason,
                retry_after_s,
            }) => Err(anyhow::Error::msg(
                crate::cmd_out::Unavailable::WriteDeferred {
                    reason,
                    retry_after_s,
                }
                .to_string(),
            )),
            Ok(_) => anyhow::bail!(
                "{} timed out after {}s (a write may still have been applied)",
                self.gh_bin,
                self.timeout.as_secs()
            ),
            Err(e) => Err(e).with_context(|| format!("failed to invoke {}", self.gh_bin)),
        }
    }

    /// One read with no cache validator, on the read path: for a ref this
    /// transport itself wrote and is about to write again (the resync claim).
    ///
    /// Reader-only, like every store read (#12394, #12584). #10718 kept this
    /// on the writer because a reader App not installed on the repo answers
    /// `404`, which would read as "the ref is gone": a reader's `404` is now
    /// taken as the answer only when that reader can see the repository
    /// ([`GhTransport::reader_sees_repo`]); otherwise the next reader is
    /// asked, and with none left the read is shed (an error, never "absent").
    ///
    /// # Errors
    /// `gh` could not complete the request at all, or no reader can serve
    /// it; any HTTP status is `Ok`.
    ///
    /// Never through the gateway: a claim read must not be answered from a
    /// relay cache (2am#15098). So on a gateway-only host it keeps the
    /// no-pool leg above (the writer): a shed here would stop the resync
    /// claim on every fleet host (#17514, decided 2026-12-21).
    pub(crate) fn get_fresh(&self, api_path: &str) -> Result<Reply> {
        self.read_direct(api_path, None, None)
    }

    /// One cacheable store read (see the module docs): the github-read
    /// gateway first when one is live for the store's owner, else (or when it
    /// cannot answer) [`Self::read_direct`]. On a gateway-only host there is
    /// no direct route to fall back to: the read is shed (#17514).
    fn read(&self, api_path: &str, accept: Option<&str>, etag: Option<&str>) -> Result<Reply> {
        let host = crate::forge_etag_store::effective_host(None);
        let request = RouteRequest::gate(&self.repo, host.as_deref(), Resource::Core);
        let now = SystemTime::now();
        match crate::forge_gateway::gateway_decision(&request, now, &*self.gateway) {
            RouteDecision::NoPool => return self.read_direct(api_path, accept, etag),
            RouteDecision::Reader { dir, .. } => {
                if let Some(reply) = self.gateway_read(dir, api_path, accept, etag, now)? {
                    return Ok(reply);
                }
            }
            RouteDecision::Exhausted { .. } => {}
        }
        if !self.pooled {
            anyhow::bail!(
                "gh api {api_path} was shed: the gateway did not answer and no reader is behind \
                 it for {} (the writer is never used for reads, #12394; 2am#4581)",
                self.repo
            );
        }
        self.read_direct(api_path, accept, etag)
    }

    /// The cacheable read on the gateway profile, with its `If-None-Match`
    /// intact so the relay answers an unchanged file from its ETag cache.
    ///
    /// `Err` only when the tick deadline stopped the attempt (#18027): no
    /// fault of the gateway's, and a reader could not be asked either.
    /// `Ok(None)` leaves the read to any available readers. The gateway returns
    /// an answer here for `2xx` or `304`. The readers judge coverage on a
    /// `404`. A fault the gateway signals itself withdraws it.
    ///
    /// The serving route is the attempt's accounting row: `route=gateway`
    /// for this attempt, `route=direct_read` for a fallback's, each its own
    /// `fleet_store` span; the fallback reason is logged and, when it
    /// withdraws the gateway, recorded with the withdrawal.
    fn gateway_read(
        &self,
        dir: PathBuf,
        api_path: &str,
        accept: Option<&str>,
        etag: Option<&str>,
        now: SystemTime,
    ) -> Result<Option<Reply>> {
        use crate::forge_gateway::{outage, GATEWAY_APP_ID};
        let cred = Credential::ConfigDir {
            dir,
            label: format!("gateway app {GATEWAY_APP_ID}"),
        };
        let why = format!("fleet_store {api_path}");
        let (response, stderr) = match self.run(&cred, Some(GATEWAY_APP_ID), api_path, accept, etag)
        {
            Ok((response, stderr, _)) => (response, stderr),
            Err(e) if e.is::<TickDeadlineReached>() => return Err(e),
            Err(e) => {
                // A timeout or a spawn failure: the gateway did not answer.
                log::info!("fleet_store: gateway read of {api_path} failed ({e}); using readers");
                if outage::escalate(outage::Fault::Rerun) == outage::Fault::Withdraw {
                    outage::withdraw_for_outage("fleet_store");
                }
                return Ok(None);
            }
        };
        let status = response.as_ref().map(|r| r.status);
        if matches!(status, Some(200..=299 | 304)) {
            served::note_reader_served(
                GATEWAY_APP_ID,
                &self.repo,
                served::endpoint_family(api_path),
                now,
            );
            return Ok(reply_of(api_path, response, &stderr).ok());
        }
        let fault = outage::escalate(outage::fault(response.as_ref(), "", &stderr));
        if fault.reruns() {
            if fault == outage::Fault::Withdraw {
                outage::withdraw_for_outage("fleet_store");
            }
        } else if let Some(mut failure) = crate::forge_identity::classify_failure(
            &stderr,
            status,
            response.as_ref().map(|r| &r.ratelimit),
            Resource::Core,
        ) {
            let refusal = (failure == Failure::Coverage).then(|| {
                served::judge_coverage(
                    GATEWAY_APP_ID,
                    &self.repo,
                    served::endpoint_family(api_path),
                    served::is_item_path(api_path),
                    status,
                    &stderr,
                    now,
                )
            });
            match refusal {
                // The gateway sees the repository (or this is one item's
                // answer): leave it in place; the readers decide.
                Some(served::CoverageRefusal::Answer | served::CoverageRefusal::Shed) => {}
                Some(served::CoverageRefusal::WithdrawUnproven) => {
                    failure = Failure::CoverageUnproven;
                    (self.withdraw)(GATEWAY_APP_ID, &self.repo, failure, &why);
                }
                Some(served::CoverageRefusal::Withdraw) | None => {
                    (self.withdraw)(GATEWAY_APP_ID, &self.repo, failure, &why);
                }
            }
        }
        log::info!(
            "fleet_store: gateway did not answer {api_path} (status {status:?}, fault {fault:?}); \
             using readers"
        );
        Ok(None)
    }

    /// One store read on the direct route (see the module docs): a reader's
    /// answer, the writer's on a host with no reader pool, or an error when
    /// it was shed.
    fn read_direct(
        &self,
        api_path: &str,
        accept: Option<&str>,
        etag: Option<&str>,
    ) -> Result<Reply> {
        if !self.pooled {
            let (response, stderr, _) = self.run(&self.writer(), None, api_path, accept, etag)?;
            return reply_of(api_path, response, &stderr);
        }
        let family = served::endpoint_family(api_path);
        let mut tried: Vec<String> = Vec::new();
        let mut bootstrapped = false;
        loop {
            let Some((dir, app_id)) = self.reader.borrow().clone() else {
                // A reader withdrawn during this request must shed
                // normally. Bootstrap serves the initial unpublished pool.
                if bootstrapped || !tried.is_empty() {
                    break;
                }
                bootstrapped = true;
                let Some(bootstrap) = &self.bootstrap else {
                    break;
                };
                match bootstrap() {
                    Ok(()) => {
                        *self.bootstrap_error.borrow_mut() = None;
                        *self.reader.borrow_mut() = (self.next_reader)();
                        continue;
                    }
                    Err(reason) => {
                        *self.bootstrap_error.borrow_mut() = Some(reason.clone());
                        anyhow::bail!(
                            "gh api {api_path} was shed: no reader can serve {} and minting a \
                             bootstrap reader failed: {reason} — fix the reader setup (a reader \
                             GitHub App installed on the store with contents: read, its private \
                             key readable at the configured path, and the workspace's \
                             github-app-token.sh able to mint) before starting the daemon; the \
                             writer is never used for reads, #12394 (#14730)",
                            self.repo
                        );
                    }
                }
            };
            if tried.contains(&app_id) || tried.len() >= MAX_READERS_TRIED {
                break;
            }
            let cred = Credential::ConfigDir {
                dir,
                label: format!("reader app {app_id}"),
            };
            let (response, stderr, _) = self.run(&cred, Some(&app_id), api_path, accept, etag)?;
            let status = response.as_ref().map(|r| r.status);
            if matches!(status, Some(200..=299 | 304)) {
                served::note_reader_served(&app_id, &self.repo, family, SystemTime::now());
                return reply_of(api_path, response, &stderr);
            }
            let headers = response.as_ref().map(|r| &r.ratelimit);
            let resource = crate::forge_bucket_book::Resource::Core;
            let Some(failure) =
                crate::forge_identity::classify_failure(&stderr, status, headers, resource)
            else {
                // Not the credential's fault (a 5xx, a network error):
                // another reader would not help.
                return reply_of(api_path, response, &stderr);
            };
            if failure == Failure::Coverage
                && status == Some(404)
                && !names_blindness(&stderr)
                && self.reader_sees_repo(&cred, &app_id)?
            {
                // The reader sees the repository: the item is missing.
                return reply_of(api_path, response, &stderr);
            }
            (self.withdraw)(&app_id, &self.repo, failure, &format!("fleet_store {api_path}"));
            tried.push(app_id);
            *self.reader.borrow_mut() = (self.next_reader)();
        }
        anyhow::bail!(
            "gh api {api_path} was shed: no reader can serve {} (the writer is never used for \
             reads, #12394)",
            self.repo
        )
    }

    /// Whether reader `app_id` can see this transport's repository: it
    /// answered one of the repository's reads recently, or it answers
    /// `GET repos/OWNER/REPO` now (one extra request, only on a `404` with no
    /// such evidence).
    fn reader_sees_repo(&self, cred: &Credential, app_id: &str) -> Result<bool> {
        if served::reader_recently_served_repo(app_id, &self.repo, SystemTime::now()) {
            return Ok(true);
        }
        let path = format!("repos/{}", self.repo);
        let (response, _, _) = self.run(cred, Some(app_id), &path, None, None)?;
        Ok(response.is_some_and(|r| r.status == 200))
    }

    /// One GraphQL read on the read path (#10987, #12389): the workspace
    /// resync's batched default-branch head query, one request for every repo
    /// of one owner, through the facade's gateway-then-reader chain, targeted
    /// at this transport's repo so the route is the owner's. Booked as
    /// `fleet_store_graphql`. Not gateway-exempt: it is not the `fleet.json`
    /// fetch.
    ///
    /// **Reader-only** (operator ruling #12394): it never falls back to the
    /// writer. With no gateway or reader to serve it, the read is shed and
    /// this returns an error, so the owner's repos go unanswered and the pass
    /// asks their remotes (`git ls-remote`) instead. A reader that is not
    /// installed on one of the repos answers `NOT_FOUND` for it, so the
    /// caller must not take a fault from this answer as final.
    ///
    /// Returns the response body. `gh` exits non-zero when the answer carries
    /// any `errors` entry and still prints the partial `data`, so the caller
    /// parses the body and judges each alias. A failed request is shown to
    /// the rate-limit breaker; one with no body at all is an error.
    ///
    /// # Errors
    /// `gh` could not run, timed out, was shed, or printed no body.
    pub(crate) fn graphql_read(
        &self,
        forge_op: ForgeOp,
        query: &str,
        timeout: Duration,
    ) -> Result<String> {
        let field = format!("query={query}");
        let target = GhTarget::repo(&self.repo).map_err(|e| anyhow::anyhow!(e))?;
        let inv = GhInvocation::new(
            Operation::new("fleet_store_graphql"),
            AccessIntent::Read,
            target,
            timeout,
        )
        .forge_op(forge_op)
        .identity_scope(None, Some(&self.repo))
        .program(&self.gh_bin)
        .current_dir(&self.workspace_root)
        .args(["api", "graphql", "-f", field.as_str()]);
        self.graphql_body(inv, timeout)
    }

    /// Run a GraphQL query invocation and return its body (see
    /// [`Self::graphql_read`]).
    fn graphql_body(&self, inv: GhInvocation, timeout: Duration) -> Result<String> {
        let out = match inv.execute() {
            Ok(GhCompletion::Captured(Completion::Exited(out))) => out,
            Ok(GhCompletion::Shed { .. }) => {
                anyhow::bail!("the GraphQL query was shed: no gateway or reader can serve it")
            }
            Ok(_) => anyhow::bail!("the GraphQL query timed out after {}s", timeout.as_secs()),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to invoke {}", self.gh_bin));
            }
        };
        let body = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            // A GraphQL rate limit is a `200` whose body says so: the breaker
            // reads both. A per-alias `NOT_FOUND` does not trip it.
            crate::rate_limit_breaker::global_observe_failure(
                &format!("{stderr}\n{body}"),
                "fleet_store",
            );
        }
        if body.is_empty() {
            anyhow::bail!(
                "the GraphQL query got no answer: {}",
                if stderr.is_empty() {
                    "no output"
                } else {
                    &stderr
                }
            );
        }
        Ok(body)
    }

    /// One write call (`gh api --method POST/PUT … --input <file>`), always
    /// under the writer credential — never the reader, which is never granted
    /// write scope on the store (see the module docs). Any HTTP status,
    /// including a 403/404 that means the writer app's installation lacks
    /// `contents: write` / `pull_requests: write`, comes back as `Ok`; only a
    /// request `gh` itself could not complete at all is `Err`.
    pub(crate) fn write_raw(&self, method: &str, api_path: &str, body: &Value) -> Result<Reply> {
        let cred = self.writer();
        // The facade owns the child's stdin, so the body goes through a
        // private (`0600`) temp file rather than `--input -`.
        let mut input = tempfile::NamedTempFile::new().context("creating the gh api body file")?;
        let payload = serde_json::to_string(body).context("encoding the gh api request body")?;
        input
            .write_all(payload.as_bytes())
            .and_then(|()| input.flush())
            .context("writing the gh api request body")?;
        let mut inv = self
            .invocation(
                "fleet_store_write",
                ops::GIT_WRITE_REFS_AND_CONTENTS,
                AccessIntent::Write,
                &cred,
            )
            .args(["api", "--include", "--method", method, api_path]);
        // A DELETE carries no body (#10718: deleting the resync claim ref).
        if method != "DELETE" {
            inv = inv.arg("--input").arg(input.path());
        }
        let out = self.output(inv)?;
        let response =
            crate::forge_listing::parse_http_response(&String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        *self.last_used.borrow_mut() = Some(cred.clone());
        let response = response.ok_or_else(|| {
            anyhow::anyhow!(
                "gh api {method} {api_path} failed before an HTTP response: {}",
                if stderr.is_empty() {
                    "no output"
                } else {
                    &stderr
                }
            )
        })?;
        Ok(Reply {
            status: response.status,
            etag: response.etag,
            body: response.body,
        })
    }
}

impl super::propose::WriteTransport for GhTransport {
    fn write(&self, method: &str, api_path: &str, body: &Value) -> Result<Reply> {
        self.write_raw(method, api_path, body)
    }
}

impl Transport for GhTransport {
    fn get(&self, api_path: &str, accept: Option<&str>, etag: Option<&str>) -> Result<Reply> {
        self.read(api_path, accept, etag)
    }
}

/// A store reply from one `gh api --include` run, or why it has none.
fn reply_of(
    api_path: &str,
    response: Option<crate::forge_listing::HttpResponse>,
    stderr: &str,
) -> Result<Reply> {
    let response = response.ok_or_else(|| {
        anyhow::anyhow!(
            "gh api {api_path} failed before an HTTP response: {}",
            if stderr.is_empty() {
                "no output"
            } else {
                stderr
            }
        )
    })?;
    Ok(Reply {
        status: response.status,
        etag: response.etag,
        body: response.body,
    })
}

/// GitHub's own words for a credential that cannot see the repository at
/// all, as opposed to a missing item (`forge_identity::served`).
fn names_blindness(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("resource not accessible by integration")
        || s.contains("could not resolve to a repository")
}

/// The writer credential for `repo`: an App token minted and published to
/// the per-owner `GH_CONFIG_DIR`, or ambient auth when no App is configured.
fn writer_credential(workspace_root: &Path, repo: &str) -> Credential {
    let Some(script_path) = cp::resolve_github_app_script(workspace_root) else {
        return Credential::Ambient;
    };
    let minter = cp::RealGithubAppMinter {
        script_path,
        cwd: workspace_root.to_path_buf(),
    };
    match minter.mint(repo) {
        ref outcome @ GithubAppOutcome::Minted { .. } => {
            let dir =
                cp::github_app_gh_config_dir_for_owner(workspace_root, cp::owner_of_nwo(repo));
            match cp::publish_outcome(&dir, outcome, repo) {
                Ok(()) => Credential::ConfigDir {
                    dir,
                    label: "writer app".to_string(),
                },
                Err(e) => {
                    eprintln!(
                        "warning: minted a GitHub App token for {repo} but could not publish it \
                         to {} ({e}); falling back to ambient gh auth",
                        dir.display()
                    );
                    Credential::Ambient
                }
            }
        }
        GithubAppOutcome::NotConfigured => Credential::Ambient,
        GithubAppOutcome::Error(reason) => {
            eprintln!(
                "warning: GitHub App token mint for {repo} failed ({reason}); falling back to \
                 ambient gh auth"
            );
            Credential::Ambient
        }
    }
}

#[cfg(test)]
#[path = "gh_gateway_tests.rs"]
mod gateway_tests;

#[cfg(test)]
#[path = "gh_reader_tests.rs"]
mod reader_tests;
