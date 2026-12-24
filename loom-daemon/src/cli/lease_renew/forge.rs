//! The forge I/O of the native issue-lease renewal (#17629): GitHub through
//! the counted `gh` facade, on the credential ladder the shell loop ran
//! (`lease_gh` in `sweep-lease-renew.sh`, #10229), and Gitea through its API
//! on the connection the write scope approved (#14941). `gh` is never run on
//! a Gitea checkout.
//!
//! # The credential ladder
//!
//! Per call, an installation token is asked for (`forge token`: a reader App
//! for the GETs, the writer App for the PATCH), so a loop that outlives the
//! daemon which started it never trusts a token it inherited. The App attempt
//! runs `forge_cmd_perm_safe`'s rungs (#6074): on GitHub's installation-
//! permission 403, a freshly minted installation token, then a personal
//! credential (`LOOM_PERSONAL_GH_TOKEN`, else the ambient login with the App's
//! `GH_CONFIG_DIR` dropped — the rung that recovers a mismatched one). When
//! the App attempt fails outright the call re-runs on the caller's own
//! credential. Every rung is attributed per attempt, and the escalation is
//! visible on stderr exactly as the shell's was.

use std::cell::OnceCell;
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use serde_json::Value;

use super::{Comment, Listing, PatchFailure, RenewForge};
use crate::cli::forge_identity_cmd;
use crate::comment_trust::{self, TrustPolicy};
use crate::forge_call_stats::ops;
use crate::forge_call_stats::ForgeOp;
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::write_scope::probe::{gitea_get, gitea_get_counted};
use crate::write_scope::Verdict;

const READ_TIMEOUT: Duration = Duration::from_secs(20);
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const PERSONAL_TOKEN_ENV: &str = "LOOM_PERSONAL_GH_TOKEN";
const REPO_ENV: &str = "LOOM_REPO";
const GH_BIN_ENV: &str = "LOOM_GH_BIN";
/// The variables the personal rungs drop or replace: an App attempt is only
/// worth falling back from when one of them named a credential.
const CREDENTIAL_ENVS: [&str; 3] = ["GH_CONFIG_DIR", "GH_TOKEN", "GITHUB_TOKEN"];

/// How the Gitea credential is authenticated (`GET /user`): Gitea reports no
/// `author_association`, so the credential's own login is the identity a
/// lease record written with it is attributed to (#14941).
#[derive(Debug, Clone, PartialEq, Eq)]
enum GiteaLogin {
    Unasked,
    Login(String),
    Unauthenticated,
}

/// Which App a call asks a token of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

impl Access {
    fn word(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// The credential one attempt runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Credential {
    /// The caller's own environment, untouched.
    Ambient,
    /// `GH_TOKEN=<installation token>`, the only credential `gh` can see.
    Installation(String),
    /// `LOOM_PERSONAL_GH_TOKEN`, with the App's `GH_CONFIG_DIR` dropped.
    PersonalToken(String),
    /// No token and no `GH_CONFIG_DIR`: the personal login `gh` finds alone.
    PersonalAmbient,
}

/// One rung of the ladder, as the shell's `LEASE_GH_ATTEMPT` classified it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    credential: String,
    attribution: &'static str,
}

fn classify(n: usize, credential: &Credential, personal: Option<&str>) -> Attempt {
    let (credential, attribution): (String, &'static str) = match (n, credential) {
        (1, Credential::Ambient) => ("ambient".into(), "ambient"),
        (1, Credential::Installation(_)) => ("app".into(), "app"),
        (_, Credential::Installation(_)) => ("app-fresh-mint".into(), "app"),
        (_, Credential::PersonalToken(_)) if personal.is_some() => {
            ("personal-token".into(), "ambient")
        }
        _ => ("personal-ambient".into(), "ambient"),
    };
    Attempt {
        credential,
        attribution,
    }
}

/// One call's result: the last attempt's output, and the ladder's own
/// diagnostics (`forge: …`) in the order it printed them.
#[derive(Debug, Default)]
struct Call {
    output: Option<Output>,
    forge_lines: Vec<String>,
}

impl Call {
    fn ok(&self) -> bool {
        self.output.as_ref().is_some_and(|o| o.status.success())
    }

    fn text(&self) -> String {
        self.output
            .as_ref()
            .map(|o| {
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stderr),
                    String::from_utf8_lossy(&o.stdout)
                )
            })
            .unwrap_or_default()
    }

    fn stderr_lines(&self) -> Vec<String> {
        self.output
            .as_ref()
            .map(|o| {
                String::from_utf8_lossy(&o.stderr)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// GitHub's App-installation permission-scope rejection (`is_app_permission_error`).
fn is_app_permission_error(call: &Call) -> bool {
    !call.ok()
        && call
            .text()
            .to_ascii_lowercase()
            .contains("not accessible by integration")
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn emit_attempts(attempts: &[Attempt], notes: &mut Vec<String>) {
    // Steady state is a single, silent attempt; only a ladder that escalated
    // says so, once per rung.
    if attempts.len() < 2 {
        return;
    }
    for (n, attempt) in attempts.iter().enumerate() {
        notes.push(format!(
            "lease-credential-attempt: attempt={} credential={} attribution={}",
            n + 1,
            attempt.credential,
            attempt.attribution
        ));
    }
}

/// The issue on the checkout at `root`.
pub(crate) struct CheckoutForge {
    root: PathBuf,
    gh_bin: PathBuf,
    /// `LOOM_REPO`, when set non-empty: the repository every call names.
    repo: Option<String>,
    /// The `owner/repo` an installation token is asked for.
    nwo: String,
    /// Resolved on the first listing that has rows to filter: resolving it
    /// reads the fleet admin roster, which a cycle that lists nothing (and a
    /// loop still in its first sleep) must not pay.
    policy: OnceCell<TrustPolicy>,
    /// The Gitea connection and `owner/repo` of a Gitea checkout.
    gitea: Option<(crate::forge_cmd::GiteaConfig, String)>,
    self_login: GiteaLogin,
}

impl CheckoutForge {
    /// The forge of the checkout in the current directory.
    pub(crate) fn new() -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let repo = std::env::var(REPO_ENV).ok().filter(|r| !r.is_empty());
        let gitea = (crate::forge_cmd::detect_forge(Some(&root))
            == crate::forge_cmd::ForgeType::Gitea)
            .then(|| {
                let slug =
                    crate::forge_etag_store::resolve_target(Some(&root), repo.as_deref()).repo?;
                let connection = crate::write_scope::probe::gitea_connection(&root).ok()?;
                Some((connection, slug))
            })
            .flatten();
        let nwo = repo
            .clone()
            .or_else(|| {
                let remotes = crate::write_scope::target::read_remotes(&root);
                crate::write_scope::target::origin_nwo(&remotes)
            })
            .unwrap_or_default();
        Self {
            policy: OnceCell::new(),
            root,
            gh_bin: PathBuf::from(std::env::var(GH_BIN_ENV).unwrap_or_else(|_| "gh".into())),
            repo,
            nwo,
            gitea,
            self_login: GiteaLogin::Unasked,
        }
    }

    fn policy(&self) -> &TrustPolicy {
        self.policy
            .get_or_init(|| TrustPolicy::for_root(&forge_identity_cmd::workspace_of(&self.root)))
    }

    fn invocation(
        &self,
        op: &'static str,
        intent: AccessIntent,
        forge_op: ForgeOp,
        timeout: Duration,
    ) -> GhInvocation {
        GhInvocation::new(Operation::new(op), intent, GhTarget::None, timeout)
            .forge_op(forge_op)
            .program(&self.gh_bin)
            .current_dir(&self.root)
    }

    /// `lease_gh <access> …`: the App attempt on its ladder, then the caller's
    /// own credential when that failed. Every diagnostic goes to `notes`.
    fn call(&self, access: Access, base: &GhInvocation, notes: &mut Vec<String>) -> Call {
        let minted = (!self.nwo.is_empty())
            .then(|| forge_identity_cmd::minted_token(&self.nwo, access.word(), false))
            .flatten();
        if let Some(token) = minted {
            let mut attempts = Vec::new();
            let call = self.ladder(Credential::Installation(token), base, &mut attempts);
            emit_attempts(&attempts, notes);
            notes.extend(call.forge_lines.iter().cloned());
            if call.ok() {
                if let Some(last) = attempts.last().filter(|a| a.attribution == "ambient") {
                    notes.push(format!(
                        "lease-credential=ambient-recovered: the {} call was recovered on the \
                         personal credential ({}) after the App credential's permission 403 \
                         (#10229)",
                        access.word(),
                        last.credential
                    ));
                }
                return call;
            }
            // The App attempt's raw `gh` error is summarised by the tag below:
            // replaying it would let an App-only 404 read as the call's own.
            notes.push(format!(
                "lease-credential=ambient-fallback: the {} call failed on the App credential \
                 (#10229)",
                access.word()
            ));
        }
        let mut attempts = Vec::new();
        let call = self.ladder(Credential::Ambient, base, &mut attempts);
        notes.extend(call.forge_lines.iter().cloned());
        if !call.ok() {
            notes.extend(call.stderr_lines());
        }
        emit_attempts(&attempts, notes);
        call
    }

    /// `forge_cmd_perm_safe`'s ladder: the base credential, then on an
    /// installation-permission 403 a forced fresh mint (the checkout's own
    /// installation, as `_forge_nwo_from_remote` named it), then a personal
    /// rung. `attempts` records every rung for the attribution lines.
    fn ladder(&self, base: Credential, run: &GhInvocation, attempts: &mut Vec<Attempt>) -> Call {
        let personal = env_non_empty(PERSONAL_TOKEN_ENV);
        let mut call = attempt(base, run, attempts, personal.as_deref());
        if !is_app_permission_error(&call) {
            return call;
        }
        let mut forge_lines = Vec::new();
        let fresh = (!self.nwo.is_empty())
            .then(|| forge_identity_cmd::minted_token(&self.nwo, "write", true))
            .flatten();
        if let Some(fresh) = fresh {
            forge_lines.push(
                "forge: 403 'not accessible by integration' — retrying with a freshly minted \
                 installation token (#6074)"
                    .to_string(),
            );
            call = attempt(Credential::Installation(fresh), run, attempts, personal.as_deref());
        }
        if is_app_permission_error(&call) {
            if let Some(token) = personal.clone() {
                forge_lines.push(
                    "forge: still 403 after a fresh mint — falling back to LOOM_PERSONAL_GH_TOKEN \
                     (#6074)"
                        .to_string(),
                );
                call =
                    attempt(Credential::PersonalToken(token), run, attempts, personal.as_deref());
            } else if CREDENTIAL_ENVS
                .iter()
                .any(|key| env_non_empty(key).is_some())
            {
                forge_lines.push(
                    "forge: still 403 after a fresh mint — falling back to the ambient personal \
                     gh credential (#6074)"
                        .to_string(),
                );
                call = attempt(Credential::PersonalAmbient, run, attempts, personal.as_deref());
            }
        }
        call.forge_lines = forge_lines;
        call
    }

    /// The `owner/repo` a write from this checkout may name, vetted by the
    /// write scope (#9548), with the Gitea connection it approved.
    fn write_target(&self) -> Result<(String, Option<crate::forge_cmd::GiteaConfig>), ()> {
        match crate::write_scope::may_write_from_with_connection(&self.root, self.repo.as_deref()) {
            (Verdict::Allow(nwo), connection) => Ok((nwo, connection)),
            (Verdict::Deny(_), _) => Err(()),
        }
    }

    fn gitea_comments(
        &mut self,
        connection: &crate::forge_cmd::GiteaConfig,
        slug: &str,
        issue: u64,
        notes: &mut Vec<String>,
    ) -> Result<Listing, ()> {
        if self.self_login == GiteaLogin::Unasked {
            self.self_login = crate::cli::lease_publish::gitea_self_login(connection)
                .map_or(GiteaLogin::Unauthenticated, GiteaLogin::Login);
        }
        // Gitea's comment list has no `per_page` window: always the full listing.
        let listed =
            gitea_get_counted(connection, &format!("repos/{slug}/issues/{issue}/comments"))
                .ok()
                .filter(|(status, _, _)| *status == 200)
                .and_then(|(_, body, count)| {
                    Some((serde_json::from_str::<Vec<Value>>(body.trim()).ok()?, count))
                });
        let Some((rows, count)) = listed else {
            notes.push(format!("ERROR: Gitea comment listing for issue #{issue} failed"));
            return Err(());
        };
        // A server advertising a count and answering fewer rows answered a
        // truncated listing.
        if count.is_some_and(|count| count != rows.len()) {
            notes.push(format!("ERROR: Gitea comment listing for issue #{issue} failed"));
            return Err(());
        }
        let login = match &self.self_login {
            GiteaLogin::Login(login) => Some(login.clone()),
            _ => None,
        };
        let listed = rows.len();
        let trusted = self.policy().clone().with_self_login(login).filter(rows);
        Ok(Listing {
            comments: trusted.iter().filter_map(Comment::of).collect(),
            listed,
        })
    }
}

/// One rung: the same call under `credential`, attributed per attempt for
/// whatever `gh` front reads it (#10139).
fn attempt(
    credential: Credential,
    base: &GhInvocation,
    attempts: &mut Vec<Attempt>,
    personal: Option<&str>,
) -> Call {
    let attempt = classify(attempts.len() + 1, &credential, personal);
    let mut call = base.clone();
    match &credential {
        Credential::Ambient => {}
        Credential::Installation(token) => call = call.token(token),
        Credential::PersonalToken(token) => {
            call = call.token(token).strip_env("GH_CONFIG_DIR");
        }
        Credential::PersonalAmbient => {
            call = call.without_token_env().strip_env("GH_CONFIG_DIR");
        }
    }
    call = call.child_env("LOOM_LEASE_CREDENTIAL", Some(attempt.attribution.to_string().into()));
    attempts.push(attempt);
    Call {
        output: call.run().into_result().ok(),
        forge_lines: Vec::new(),
    }
}

/// `PATCH {base}/api/v1/repos/{owner}/{repo}/issues/comments/{id}` on the
/// connection the write scope approved; the house `curl` form of the shared
/// comment writer (#14940): the credential on stdin, the body in a private
/// file. `Ok(status)` for any answer, `Err` when nothing was sent.
fn gitea_patch(
    cfg: &crate::forge_cmd::GiteaConfig,
    nwo: &str,
    comment_id: u64,
    body: &str,
) -> Result<u16, String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let payload = serde_json::json!({ "body": body }).to_string();
    let mut input = tempfile::NamedTempFile::new()
        .map_err(|e| format!("could not create the Gitea request body file: {e}"))?;
    input
        .write_all(payload.as_bytes())
        .map_err(|e| format!("could not write the Gitea request body: {e}"))?;
    let auth = match &cfg.username {
        Some(user) => {
            use base64::engine::general_purpose;
            use base64::Engine as _;
            format!(
                "Authorization: Basic {}\n",
                general_purpose::STANDARD.encode(format!("{user}:{}", cfg.token))
            )
        }
        None => format!("Authorization: token {}\n", cfg.token),
    };
    let url = format!("{}/api/v1/repos/{nwo}/issues/comments/{comment_id}", cfg.base_url);
    let mut cmd = Command::new("curl");
    cmd.args(["-q", "--globoff", "--silent", "--show-error", "--max-time"])
        .arg(WRITE_TIMEOUT.as_secs().to_string())
        .arg("-X")
        .arg("PATCH")
        .arg("-o")
        .arg("-")
        .arg("-w")
        .arg("\n%{http_code}")
        .arg("-H")
        .arg("@-")
        .arg("-H")
        .arg("Content-Type: application/json")
        .arg("--data-binary")
        .arg(format!("@{}", input.path().display()))
        .arg(&url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| "could not exec curl".to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(auth.as_bytes());
    }
    let output = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !output.status.success() {
        return Err(format!("curl exit {}", output.status.code().unwrap_or(-1)));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    crate::write_scope::probe::split_body_and_status(&raw)
        .map(|(_, status)| status)
        .ok_or_else(|| "unparseable response from curl".to_string())
}

impl RenewForge for CheckoutForge {
    fn comments(
        &mut self,
        issue: u64,
        window: Option<&str>,
        notes: &mut Vec<String>,
    ) -> Result<Listing, ()> {
        if let Some((connection, slug)) = self.gitea.clone() {
            return self.gitea_comments(&connection, &slug, issue, notes);
        }
        let repo_path = self
            .repo
            .clone()
            .unwrap_or_else(|| "{owner}/{repo}".to_string());
        // Steady state is one non-paginated page of the comments updated
        // since the cursor (#10021); it always holds the lease comment itself
        // and every yield record posted after it.
        let endpoint = match window {
            Some(since) => {
                format!("repos/{repo_path}/issues/{issue}/comments?since={since}&per_page=100")
            }
            None => format!("repos/{repo_path}/issues/{issue}/comments"),
        };
        let mut base = self
            .invocation("lease.renew_comments", AccessIntent::Read, ops::COMMENT_LIST, READ_TIMEOUT)
            .arg("api")
            .arg(&endpoint);
        if window.is_none() {
            base = base.arg("--paginate");
        }
        let call = self.call(Access::Read, &base, notes);
        let Some(output) = call.output.filter(|o| o.status.success()) else {
            notes.push(format!(
                "ERROR: 'gh api .../issues/{issue}/comments{}' failed (escalation ladder \
                 exhausted)",
                if window.is_some() { "" } else { " --paginate" }
            ));
            return Err(());
        };
        let Some(batch) = comment_trust::parse_listing(&output.stdout) else {
            notes.push(format!(
                "ERROR: lease comments on issue #{issue} could not be authenticated \
                 (loom-daemon forge trusted-comments unavailable)"
            ));
            return Err(());
        };
        let listed = batch.len();
        let trusted = self.policy().filter(batch);
        Ok(Listing {
            comments: trusted.iter().filter_map(Comment::of).collect(),
            listed,
        })
    }

    fn issue_state(&mut self, issue: u64, notes: &mut Vec<String>) -> Option<String> {
        if let Some((connection, slug)) = self.gitea.clone() {
            let (status, body) =
                gitea_get(&connection, &format!("repos/{slug}/issues/{issue}")).ok()?;
            let state: Value = serde_json::from_str(body.trim()).ok()?;
            return (status == 200)
                .then(|| state.get("state")?.as_str().map(str::to_string))
                .flatten();
        }
        let repo_path = self
            .repo
            .clone()
            .unwrap_or_else(|| "{owner}/{repo}".to_string());
        let base = self
            .invocation(
                "lease.renew_issue_state",
                AccessIntent::Read,
                ops::ISSUE_VIEW_STATE,
                READ_TIMEOUT,
            )
            .args([
                "api",
                &format!("repos/{repo_path}/issues/{issue}"),
                "--jq",
                ".state",
            ]);
        let call = self.call(Access::Read, &base, notes);
        let output = call.output.filter(|o| o.status.success())?;
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!state.is_empty()).then_some(state)
    }

    fn patch(
        &mut self,
        issue: u64,
        comment_id: u64,
        body: &str,
        notes: &mut Vec<String>,
    ) -> Result<(), PatchFailure> {
        let (nwo, connection) = match self.write_target() {
            Ok(target) => target,
            Err(()) => {
                notes.push(format!(
                    "ERROR: not renewing lease comment {comment_id} on issue #{issue}: \
                     loom-daemon forge may-write refused the repo (#9548)"
                ));
                return Err(PatchFailure::Failed);
            }
        };
        if let Some(connection) = connection {
            return match gitea_patch(&connection, &nwo, comment_id, body) {
                Ok(status) if (200..300).contains(&status) => Ok(()),
                Ok(404) => Err(PatchFailure::NotFound),
                Ok(_) => Err(PatchFailure::Failed),
                Err(_) => Err(PatchFailure::Failed),
            };
        }
        // The renewed body travels a file (`-F body=@<path>`), never stdin:
        // a ladder rung re-runs this call, and a pipe is read only once.
        let Ok(mut file) = tempfile::NamedTempFile::new() else {
            return Err(PatchFailure::Failed);
        };
        if std::io::Write::write_all(&mut file, body.as_bytes()).is_err() {
            return Err(PatchFailure::Failed);
        }
        let base = self
            .invocation(
                "lease.renew_patch",
                AccessIntent::Write,
                ops::COMMENT_EDIT_DELETE,
                WRITE_TIMEOUT,
            )
            .args([
                "api",
                "--method",
                "PATCH",
                &format!("repos/{nwo}/issues/comments/{comment_id}"),
                "-F",
                &format!("body=@{}", file.path().display()),
            ]);
        let call = self.call(Access::Write, &base, notes);
        match &call.output {
            Some(output) if output.status.success() => Ok(()),
            Some(output) => {
                // The 404 is recognisable: the comment was deleted between
                // the read and the write, and a cached cycle re-lists.
                let err = String::from_utf8_lossy(&output.stderr).to_string();
                let gone = err.contains("HTTP 404");
                if !err.trim().is_empty() {
                    notes.push(err);
                }
                Err(if gone {
                    PatchFailure::NotFound
                } else {
                    PatchFailure::Failed
                })
            }
            None => Err(PatchFailure::Failed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ladder_classifies_every_rung_as_the_shell_did() {
        let personal = Some("ghp_personal");
        assert_eq!(
            classify(1, &Credential::Installation("ghs_a".into()), personal),
            Attempt {
                credential: "app".into(),
                attribution: "app"
            }
        );
        assert_eq!(
            classify(1, &Credential::Ambient, personal),
            Attempt {
                credential: "ambient".into(),
                attribution: "ambient"
            }
        );
        assert_eq!(
            classify(2, &Credential::Installation("ghs_fresh".into()), personal),
            Attempt {
                credential: "app-fresh-mint".into(),
                attribution: "app"
            }
        );
        assert_eq!(
            classify(3, &Credential::PersonalToken("ghp_personal".into()), personal),
            Attempt {
                credential: "personal-token".into(),
                attribution: "ambient"
            }
        );
        assert_eq!(
            classify(3, &Credential::PersonalAmbient, personal),
            Attempt {
                credential: "personal-ambient".into(),
                attribution: "ambient"
            }
        );
    }

    #[test]
    fn the_attempt_lines_report_only_an_escalated_ladder() {
        let mut notes = Vec::new();
        emit_attempts(
            &[Attempt {
                credential: "app".into(),
                attribution: "app",
            }],
            &mut notes,
        );
        assert!(notes.is_empty(), "steady state is silent");
        emit_attempts(
            &[
                Attempt {
                    credential: "app".into(),
                    attribution: "app",
                },
                Attempt {
                    credential: "app-fresh-mint".into(),
                    attribution: "app",
                },
                Attempt {
                    credential: "personal-ambient".into(),
                    attribution: "ambient",
                },
            ],
            &mut notes,
        );
        assert_eq!(
            notes,
            [
                "lease-credential-attempt: attempt=1 credential=app attribution=app",
                "lease-credential-attempt: attempt=2 credential=app-fresh-mint attribution=app",
                "lease-credential-attempt: attempt=3 credential=personal-ambient attribution=ambient",
            ]
        );
    }
}
