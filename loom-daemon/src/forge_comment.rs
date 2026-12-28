//! The one place the daemon posts an issue/PR comment — and the dashboard
//! link every posted comment therefore carries (#9772).
//!
//! # The contract
//!
//! Every comment the daemon posts ends with a small visible link to the
//! comment's own dashboard page:
//!
//! ```text
//! {body}\n\n[loom dashboard](https://dashboard.2amlogic.com/github.com/<owner>/<repo>/(issues|pull)/<N>)\n<!-- loom:dashboard-link -->\n
//! ```
//!
//! loom-ui resolves that URL shape to the right page (2AMLogic/loom-ui#632,
//! merged `3ad60e7`: `/issues/N` and `/pull/N` share one number sequence and
//! land on the issue page), so the link is the "always a small clickable
//! link in all text content" affordance: any comment is one click from its
//! fleet view. The base URL comes from `LOOM_DASHBOARD_URL` (default
//! [`DEFAULT_DASHBOARD_BASE_URL`], trailing slash(es) trimmed).
//!
//! # Why a chokepoint, not a per-site append
//!
//! Before this module ~a dozen modules composed a body and POSTed it to
//! `repos/{n}/issues/{n}/comments` ad hoc. Appending per site would be a
//! dozen chances to forget; the same reasoning that puts `loom:verdict-sha`
//! in `post-verdict.sh` puts the
//! footer here: a caller cannot post through this module *without* the
//! footer, so omission is structurally impossible instead of a matter of
//! remembering. The footer is idempotent on [`FOOTER_MARKER`], so a body
//! that already carries one (e.g. a re-posted verdict) is not double-linked.
//!
//! The shell twin (`forge_gh_comment_rl_safe` + `lib/dashboard-link.sh`,
//! #9774) pins itself to the format [`build_dashboard_footer`] produces —
//! if you change the format here, that test breaks on the shell side too.
//! Change both or neither.
//!
//! # Two transports, one chokepoint (#14940)
//!
//! The POST itself is selected per checkout at [`post_comment`]: a Gitea
//! workspace goes through its own API (`POST
//! /api/v1/repos/{owner}/{repo}/issues/{N}/comments`, with the connection the
//! write-scope probe resolves), everything else through `gh` as before. The
//! footer contract is identical either way — the body is footered before the
//! transport is chosen, so no caller can tell which one answered.
//!
//! # Why `--input <file>` JSON, not `-f body=…`
//!
//! Writes go to `gh api --input <file>` as `{"body": …}` JSON rather than
//! repeated `-f key=value` flags: every body here is multi-line markdown,
//! and `-f`'s shell-adjacent quoting has already corrupted comment bodies
//! elsewhere in this repo (`merge_pr/redate.rs` documents the same choice).
//! `serde_json` escaping is the only encoder in the path. The JSON goes
//! through a private (`0600`) temp file rather than `--input -` because the
//! `gh` facade (`crate::gh_invocation`, which counts every call — #10089)
//! owns the child's stdin. The Gitea transport follows the same discipline:
//! its credential rides curl's stdin (`-H @-`), never argv, and its JSON
//! body travels a private temp file (`--data-binary @file`).

use std::ffi::OsStr;
use std::fmt;
use std::io::{Read, Write};
use std::path::Path;

/// The production dashboard origin, used when `LOOM_DASHBOARD_URL` is unset.
pub const DEFAULT_DASHBOARD_BASE_URL: &str = "https://dashboard.2amlogic.com";

/// The hidden marker a footer is idempotent on — also what the shell twin
/// and the `loom:dashboard-link` grep-based acceptance checks match on.
pub const FOOTER_MARKER: &str = "<!-- loom:dashboard-link -->";

const ENV_DASHBOARD_BASE_URL: &str = "LOOM_DASHBOARD_URL";

/// The configured dashboard origin: `LOOM_DASHBOARD_URL` when set (and not
/// blank), else [`DEFAULT_DASHBOARD_BASE_URL`]. Trailing slash(es) trimmed so
/// a configured `https://d.example.com/` still builds `…/github.com/o/r/…`.
#[must_use]
pub fn dashboard_base_url() -> String {
    let raw = std::env::var(ENV_DASHBOARD_BASE_URL).unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return DEFAULT_DASHBOARD_BASE_URL.to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

/// `body` with the dashboard footer appended — the canonical format, pinned
/// by the shell twin's test (#9774). Idempotent: a body already carrying
/// [`FOOTER_MARKER`] is returned unchanged.
#[must_use]
pub fn build_dashboard_footer(
    base: &str,
    nwo: &str,
    number: impl fmt::Display,
    is_pr: bool,
    body: &str,
) -> String {
    if body.contains(FOOTER_MARKER) {
        return body.to_string();
    }
    let base = base.trim_end_matches('/');
    format!(
        "{body}\n\n[loom dashboard]({base}/github.com/{nwo}/{kind}/{number})\n{FOOTER_MARKER}\n",
        kind = if is_pr { "pull" } else { "issues" },
    )
}

/// [`build_dashboard_footer`] at the configured base URL — the form every
/// in-daemon caller uses.
#[must_use]
pub fn append_dashboard_footer(
    nwo: &str,
    number: impl fmt::Display,
    is_pr: bool,
    body: &str,
) -> String {
    build_dashboard_footer(&dashboard_base_url(), nwo, number, is_pr, body)
}

/// [`append_dashboard_footer`] when the `owner/repo` slug resolved, else the
/// body unchanged — for the sites whose `gh` invocation keeps bespoke
/// semantics (a dispatch-path timeout, a `LOOM_REPO` override) and only
/// shares the footer format: a link to nowhere is worse than no link, so an
/// unresolvable slug posts the caller's body untouched rather than a wrong
/// URL. The slug resolution to prefer is `LOOM_REPO` first, then a
/// `resolve_owner_repo` over the site's own root.
#[must_use]
pub fn footer_or_body(
    nwo: Option<&str>,
    number: impl fmt::Display,
    is_pr: bool,
    body: &str,
) -> String {
    match nwo {
        Some(nwo) => append_dashboard_footer(nwo, number, is_pr, body),
        None => body.to_string(),
    }
}

/// The one comment POST. Appends the dashboard footer (nothing can skip it)
/// and posts `{"body": …}` — a PR *is* an issue for comments, so one endpoint
/// serves both. The transport is selected from `root` (#14940): a Gitea
/// checkout posts through its own API with the connection the write-scope
/// probe resolves ([`CommentBackend`]); everything else goes through
/// `gh api --input <file>` as before, where `root`, when given, selects the
/// owner-partitioned `GH_CONFIG_DIR` for cross-owner managed repos (#5401 —
/// a no-op for single-owner fleets). Returns the response body (the comment
/// JSON, whose `html_url` is the new comment) on success.
///
/// When the REST POST is rate-limited, the same footered body is posted via
/// the GraphQL `addComment` mutation instead (#10025); see
/// [`post_comment_graphql`].
///
/// # Errors
///
/// When the selected transport cannot be spawned, cannot be written to,
/// exits non-zero, or produces undecodable output. The error text carries
/// the transport's stderr so a rate-limit message reaches the caller's log —
/// on a rate limit whose GraphQL fallback also failed, it is the original
/// REST error.
pub fn post_comment(
    gh_bin: impl AsRef<OsStr>,
    root: Option<&Path>,
    nwo: &str,
    number: impl fmt::Display,
    is_pr: bool,
    body: &str,
) -> Result<String, String> {
    let gh_bin = gh_bin.as_ref();
    let full_body = append_dashboard_footer(nwo, &number, is_pr, body);
    post_with_backend(gh_bin, root, nwo, &number, &full_body, comment_backend(root)?)
}

/// [`post_comment`] for a caller that already vetted the write: `connection`
/// is the Gitea connection the permission check approved (`None` for a
/// non-Gitea checkout). No forge detection or connection resolution runs
/// again, so the POST cannot land on an instance or credential the check
/// never saw (#14940).
///
/// # Errors
///
/// As [`post_comment`].
pub fn post_comment_authorized(
    gh_bin: impl AsRef<OsStr>,
    root: Option<&Path>,
    nwo: &str,
    number: impl fmt::Display,
    is_pr: bool,
    body: &str,
    connection: Option<crate::forge_cmd::GiteaConfig>,
) -> Result<String, String> {
    let full_body = append_dashboard_footer(nwo, &number, is_pr, body);
    let backend = connection.map_or(CommentBackend::GitHub, CommentBackend::Gitea);
    post_with_backend(gh_bin.as_ref(), root, nwo, &number, &full_body, backend)
}

fn post_with_backend(
    gh_bin: &OsStr,
    root: Option<&Path>,
    nwo: &str,
    number: &impl fmt::Display,
    full_body: &str,
    backend: CommentBackend,
) -> Result<String, String> {
    match backend {
        CommentBackend::Gitea(cfg) => post_comment_gitea(&cfg, nwo, number, full_body),
        CommentBackend::GitHub => post_comment_gh(gh_bin, root, nwo, number, full_body),
    }
}

/// The transport a comment POST uses, selected once here — the shared
/// comment-creation path (#14940) — so the `forge comment` CLI and every
/// in-daemon caller with a Gitea workspace post through the forge that
/// workspace actually uses.
enum CommentBackend {
    /// `gh api` REST (with the #10025 GraphQL fallback).
    GitHub,
    /// `POST {base}/api/v1/repos/{owner}/{repo}/issues/{N}/comments` with
    /// the connection the write-scope probe resolves.
    Gitea(crate::forge_cmd::GiteaConfig),
}

/// Resolve [`CommentBackend`] for a post made from `root`. A Gitea checkout
/// (`detect_forge`, the same detection the write-scope check selects its
/// probe with) resolves its connection exactly as `GiteaProbe` does — env
/// overrides, then config — so the write carries the instance and credential
/// the check approved. A Gitea checkout whose connection cannot resolve is an
/// error, never a silent fall-through to `gh`: its write was already refused
/// (or is about to be) by the same resolution failing in the probe, and a
/// GitHub POST against a Gitea repository is a write to the wrong forge.
///
/// # Errors
///
/// When `root` is a Gitea checkout whose connection cannot resolve; the text
/// names why (no credential configured, …) and never contains the credential.
fn comment_backend(root: Option<&Path>) -> Result<CommentBackend, String> {
    match root {
        Some(root) => backend_for_forge(root, crate::forge_cmd::detect_forge(Some(root))),
        None => Ok(CommentBackend::GitHub),
    }
}

fn backend_for_forge(
    root: &Path,
    forge: crate::forge_cmd::ForgeType,
) -> Result<CommentBackend, String> {
    match forge {
        crate::forge_cmd::ForgeType::GitHub => Ok(CommentBackend::GitHub),
        crate::forge_cmd::ForgeType::Gitea => {
            crate::write_scope::probe::GiteaProbe::writer_connection(root)
                .map(CommentBackend::Gitea)
        }
    }
}

/// The merge wrapper already selected the forge. Resolve its connection in
/// the target checkout even when the caller is running in another repository.
///
/// `source_url` is the Gitea base URL the caller fetched the PR from, when it
/// has one. The connection is resolved again here, so a config change since
/// that fetch could name another instance with the same slug and PR number;
/// nothing is posted unless the two still match.
pub(crate) fn post_pr_comment_on_forge(
    root: &Path,
    forge: crate::forge_cmd::ForgeType,
    source_url: Option<&str>,
    nwo: &str,
    number: &str,
    body: &str,
) -> Result<String, String> {
    let full_body = append_dashboard_footer(nwo, number, true, body);
    let backend = backend_for_forge(root, forge)?;
    if let (CommentBackend::Gitea(cfg), Some(source)) = (&backend, source_url) {
        if cfg.base_url.trim_end_matches('/') != source.trim_end_matches('/') {
            return Err("the configured Gitea URL no longer matches the instance that \
                        supplied the PR; nothing was posted"
                .to_owned());
        }
    }
    post_with_backend(OsStr::new("gh"), Some(root), nwo, &number, &full_body, backend)
}

/// The `gh` REST transport: POST `{"body": …}` to
/// `repos/{nwo}/issues/{number}/comments` via `gh api --input <file>`, with
/// the #10025 GraphQL `addComment` fallback on a REST rate limit. The body
/// arrives already footered, so what lands is byte-identical whichever
/// transport answers.
///
/// # Errors
///
/// When `gh` cannot be spawned, cannot be written to, exits non-zero, or
/// produces undecodable output. The error text carries `gh`'s stderr so a
/// rate-limit message reaches the caller's log — on a rate limit whose
/// GraphQL fallback also failed, it is the original REST error.
fn post_comment_gh(
    gh_bin: &OsStr,
    root: Option<&Path>,
    nwo: &str,
    number: &impl fmt::Display,
    full_body: &str,
) -> Result<String, String> {
    let payload = serde_json::json!({ "body": full_body }).to_string();

    let rest_error = match gh_api_json(
        gh_bin,
        root,
        "comment.post",
        crate::gh_invocation::AccessIntent::Write,
        crate::forge_call_stats::ops::COMMENT_CREATE,
        &format!("repos/{nwo}/issues/{number}/comments"),
        None,
        &payload,
        Some(nwo),
    ) {
        Ok(response) => return Ok(response),
        Err(e) => e.replace("{what}", &format!("comment on {nwo}#{number}")),
    };
    // #10025: REST core and GraphQL are separate quotas, so an exhausted REST
    // pool usually leaves GraphQL with budget to spare. Only a rate limit
    // earns the fallback — any other REST failure (404, auth) would fail the
    // same way over GraphQL and is reported as-is.
    if !crate::rate_limit_breaker::indicates_rate_limit(&rest_error) {
        return Err(rest_error);
    }
    match post_comment_graphql(gh_bin, root, nwo, number, full_body) {
        Ok(response) => {
            log::info!(
                "forge_comment: REST rate-limited on {nwo}#{number}; posted via GraphQL addComment (#10025)"
            );
            Ok(response)
        }
        Err(graphql_error) => {
            log::warn!(
                "forge_comment: GraphQL addComment fallback on {nwo}#{number} also failed: {graphql_error}"
            );
            // The REST error is the one the caller's log should carry: it
            // names the rate limit the operator has to wait out.
            Err(rest_error)
        }
    }
}

/// The Gitea transport (#14940): `POST
/// {base}/api/v1/repos/{owner}/{repo}/issues/{number}/comments` — a PR is an
/// issue for comments on Gitea too, so one endpoint serves both, exactly like
/// the GitHub REST path. House style is the write-scope probe's sync `curl`
/// subprocess: the `Authorization` header is written to curl's stdin
/// (`-H @-`), never argv, where it would be world-readable (#5982), and the
/// JSON body travels a private (`0600`) temp file (`--data-binary @file`) —
/// this module's no-`-f`, no-argv-body discipline, the same reason the `gh`
/// path uses `--input <file>`. Returns the response body (the created
/// comment's JSON, whose `html_url` the CLI prints) on any 2xx.
///
/// # Errors
///
/// When curl cannot be spawned or exits non-zero, or the API answers a
/// non-2xx status. Error text names the status and the response body, with
/// the credential redacted — a Gitea error body can quote the request.
fn post_comment_gitea(
    cfg: &crate::forge_cmd::GiteaConfig,
    nwo: &str,
    number: &impl fmt::Display,
    full_body: &str,
) -> Result<String, String> {
    use std::process::{Command, Stdio};
    let payload = serde_json::json!({ "body": full_body }).to_string();
    let mut input = tempfile::NamedTempFile::new()
        .map_err(|e| format!("could not create the Gitea request body file: {e}"))?;
    input
        .write_all(payload.as_bytes())
        .and_then(|()| input.flush())
        .map_err(|e| format!("could not write the Gitea request body: {e}"))?;
    // Every form the credential takes on the wire: the raw token, and for
    // Basic auth the `user:password` pair and its base64 header value. An
    // error that echoes any of them is redacted in both error paths.
    let mut secrets = vec![cfg.token.clone()];
    let auth = match &cfg.username {
        // base64 of `user:password`, computed here so the credential still
        // never reaches argv (curl's own `-u` would put it there).
        Some(u) => {
            use base64::engine::general_purpose;
            use base64::Engine as _;
            let pair = format!("{u}:{}", cfg.token);
            let encoded = general_purpose::STANDARD.encode(&pair);
            secrets.push(encoded.clone());
            secrets.push(pair);
            format!("Authorization: Basic {encoded}\n")
        }
        None => format!("Authorization: token {}\n", cfg.token),
    };
    // Longest first, so a form containing a shorter one is replaced whole.
    secrets.sort_by_key(|x| std::cmp::Reverse(x.len()));
    let redact = |text: String| {
        secrets
            .iter()
            .filter(|x| !x.is_empty())
            .fold(text, |t, x| t.replace(x.as_str(), "[redacted]"))
    };
    let url = format!("{}/api/v1/repos/{nwo}/issues/{number}/comments", cfg.base_url);
    let mut cmd = Command::new("curl");
    // `-q` must come first: it stops `~/.curlrc` adding `--location`, a proxy
    // or anything else to a credentialed request. `--globoff` keeps `{}`/`[]`
    // in the interpolated slug literal.
    cmd.args(["-q", "--globoff", "--silent", "--show-error", "--max-time"])
        .arg(WRITE_TIMEOUT.as_secs_f64().to_string())
        .arg("-X")
        .arg("POST")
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
        .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return Err(format!("Gitea comment on {nwo}#{number} failed: could not exec curl"));
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(auth.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return Err(format!("Gitea comment on {nwo}#{number} failed: curl: {e}")),
    };
    if !output.status.success() {
        return Err(format!(
            "Gitea comment on {nwo}#{number} failed: curl exit {}: {}",
            output.status.code().unwrap_or(-1),
            redact(String::from_utf8_lossy(&output.stderr).trim().to_string())
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let Some((body, status)) = crate::write_scope::probe::split_body_and_status(&raw) else {
        return Err(format!(
            "Gitea comment on {nwo}#{number} failed: unparseable response from curl"
        ));
    };
    // 201 Created is Gitea's success for a new comment; accept the 2xx class
    // so a mirrored API that answers 200 stays a success.
    if (200..300).contains(&status) {
        return Ok(body.to_string());
    }
    Err(format!(
        "Gitea comment on {nwo}#{number} failed: HTTP {status}: {}",
        redact(body.trim().to_string())
    ))
}

/// The GraphQL resolution of an issue-or-PR number to its node id.
const SUBJECT_ID_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){issueOrPullRequest(number:$number){... on Issue{id} ... on PullRequest{id}}}}";

/// The GraphQL `addComment` mutation, returning the new comment's URL.
const ADD_COMMENT_MUTATION: &str = "mutation($subjectId:ID!,$body:String!){addComment(input:{subjectId:$subjectId,body:$body}){commentEdge{node{id url}}}}";

/// [`post_comment`]'s REST-exhaustion fallback (#10025): resolve the subject's
/// node id, then `addComment` with `full_body` — the already-footered body, so
/// what lands is byte-identical to what the REST POST would have posted. Both
/// requests go as `{query, variables}` JSON through the facade's `--input
/// <file>` (the module's no-`-f` rule). The lookup is a read whose argv names
/// no repository, so it carries `nwo` as its reader route (#16870): without
/// one a reader-routed host sheds it (#12394) and the mutation is never
/// reached. Returns a REST-shaped `{"html_url", "node_id"}` JSON string so a
/// caller reading `html_url` cannot tell which transport answered.
fn post_comment_graphql(
    gh_bin: &OsStr,
    root: Option<&Path>,
    nwo: &str,
    number: &impl fmt::Display,
    full_body: &str,
) -> Result<String, String> {
    let (owner, name) = nwo
        .split_once('/')
        .ok_or_else(|| format!("not an owner/repo slug: {nwo:?}"))?;
    let number: i64 = number
        .to_string()
        .parse()
        .map_err(|e| format!("not an issue number: {number} ({e})"))?;
    let lookup = serde_json::json!({
        "query": SUBJECT_ID_QUERY,
        "variables": { "owner": owner, "name": name, "number": number },
    });
    let response = graphql(gh_bin, root, SUBJECT_ID_CALL, &lookup, Some(nwo))?;
    let subject_id = response
        .pointer("/data/repository/issueOrPullRequest/id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("GraphQL could not resolve {nwo}#{number} to a node id"))?
        .to_string();
    let mutation = serde_json::json!({
        "query": ADD_COMMENT_MUTATION,
        "variables": { "subjectId": subject_id, "body": full_body },
    });
    let response = graphql(gh_bin, root, ADD_COMMENT_CALL, &mutation, Some(nwo))?;
    let node = response
        .pointer("/data/addComment/commentEdge/node")
        .ok_or_else(|| format!("GraphQL addComment returned no comment: {response}"))?;
    Ok(serde_json::json!({ "html_url": node["url"], "node_id": node["id"] }).to_string())
}

/// One `gh api graphql` request with `request` as the JSON body, through the
/// counted `gh` facade ([`gh_api_json`], #10089) under `op`/`intent`/`forge_op`;
/// the decoded response, or an error when `gh` fails or the response carries
/// `errors`. The explicit repository scopes the reader lookup and the writer
/// credential even though a GraphQL argv names neither.
fn graphql(
    gh_bin: &OsStr,
    root: Option<&Path>,
    call: GraphqlCall,
    request: &serde_json::Value,
    target_repo: Option<&str>,
) -> Result<serde_json::Value, String> {
    let out = gh_api_json(
        gh_bin,
        root,
        call.op,
        call.intent,
        call.forge_op,
        "graphql",
        None,
        &request.to_string(),
        target_repo,
    )
    .map_err(|e| e.replace("{what}", "graphql"))?;
    let value: serde_json::Value = serde_json::from_str(out.trim())
        .map_err(|e| format!("gh api graphql output was not JSON: {e}"))?;
    if let Some(errors) = value.get("errors").filter(|e| !e.is_null()) {
        return Err(format!("gh api graphql returned errors: {errors}"));
    }
    Ok(value)
}

/// How one [`graphql`] request is booked by the facade.
#[derive(Clone, Copy)]
struct GraphqlCall {
    op: &'static str,
    intent: crate::gh_invocation::AccessIntent,
    forge_op: crate::forge_call_stats::ForgeOp,
}

/// The fallback's node-id lookup: a read, and no inventoried row names
/// "resolve an issue number to its GraphQL node id".
const SUBJECT_ID_CALL: GraphqlCall = GraphqlCall {
    op: "comment.graphql_subject_id",
    intent: crate::gh_invocation::AccessIntent::Read,
    forge_op: crate::forge_call_stats::ForgeOp::uninventoried(
        "node-id lookup for the #10025 addComment fallback has no inventory row",
    ),
};

/// The fallback's `addComment` mutation: the same comment create the REST
/// POST would have been, booked under the same inventoried operation.
const ADD_COMMENT_CALL: GraphqlCall = GraphqlCall {
    op: "comment.graphql_add",
    intent: crate::gh_invocation::AccessIntent::Write,
    forge_op: crate::forge_call_stats::ops::COMMENT_CREATE,
};

/// Parse a forge issue reference into `(owner/repo, number)`, where the slug
/// is `None` when the reference is a bare number against the ambient repo.
///
/// Accepts the shapes the daemon actually stores: `N`, `owner/repo#N`,
/// `owner/repo/issues/N`, and the full URL forms. `None` for anything else —
/// an unparseable reference cannot build a truthful dashboard link, so the
/// caller posts without a footer rather than a wrong one.
#[must_use]
pub fn parse_issue_ref(issue_ref: &str) -> Option<(Option<String>, u64)> {
    let reference = issue_ref.trim();
    if reference.is_empty() {
        return None;
    }
    // A bare number: the ambient repo's own issue.
    if let Ok(number) = reference.parse::<u64>() {
        return Some((None, number));
    }
    // Strip a scheme/host prefix so `https://github.com/o/r/issues/3`,
    // `github.com/o/r/issues/3`, and `o/r/issues/3` share one tail parse.
    let tail = reference
        .split_once("github.com/")
        .map_or(reference, |(_, tail)| tail);
    let segments: Vec<&str> = tail.split(['#', '/']).filter(|s| !s.is_empty()).collect();
    if segments.len() < 3 {
        return None;
    }
    // `o/r#N`, `o/r/issues/N`, `o/r/pull/N`: the number is the final segment.
    let number = segments[segments.len() - 1].parse::<u64>().ok()?;
    Some((Some(format!("{}/{}", segments[0], segments[1])), number))
}

/// Arguments for the `forge comment` verb ([`cli_entrypoint`]).
pub struct CommentArgs {
    /// Issue/PR number for the post path; `None` when `patch_created` is set.
    pub number: Option<u64>,
    /// `owner/repo`; `None` resolves from the current checkout's origin remote.
    pub repo: Option<String>,
    /// The `owner/repo` the CLI's write-scope check authorized (#14940): the
    /// repository the vetting resolution approved, handed in so the post
    /// lands on exactly the target the check vetted. On Gitea this is the
    /// only resolvable source — `gh`'s repository resolution cannot read a
    /// Gitea remote. `None` for callers that vet through their own gate;
    /// resolution then falls back to `--repo` and the checkout.
    pub authorized: Option<String>,
    /// The Gitea connection the same check approved (#14940), carried to the
    /// POST unchanged; `None` on a non-Gitea checkout. Only meaningful with
    /// `authorized`.
    pub authorized_connection: Option<crate::forge_cmd::GiteaConfig>,
    pub body: Option<String>,
    /// Path to read the body from; `-` means stdin.
    pub body_file: Option<std::path::PathBuf>,
    /// The number names a pull request (link says `/pull/N`).
    pub is_pr: bool,
    /// `--patch-created <URL|owner/repo#N>`: instead of posting a new comment,
    /// append the footer to the CREATED object's existing body (idempotent) —
    /// the post-create step for create-issue.sh / create-pr.sh (#9774), where
    /// the number exists only after the create. Best-effort by contract: the
    /// caller warns and moves on when this fails.
    pub patch_created: Option<String>,
}

/// Refuse an inline `--body` that is a lone `@`-token (`@path`, `@-`) before
/// anything is posted (#14286). `--body` takes the literal text — it never
/// expands `@path` the way `curl -d` does — so such a body would publish the
/// literal string. Only this one rule is applied: the verdict-body length
/// floor and the `-`/empty rules would break legitimate short comments
/// (`LGTM`). The `--body-file` path never reaches here.
///
/// # Errors
///
/// When `text` is a lone `@`-token.
fn reject_lone_at_body(text: &str) -> anyhow::Result<()> {
    if crate::verdict_body::is_lone_at_token(text) {
        anyhow::bail!(
            "refusing to post: --body {:?} is a lone '@' token, which posts the \
             literal string and reads nothing — use --body-file <path> (or \
             --body-file - for stdin)",
            text.trim()
        );
    }
    Ok(())
}

/// The `loom-daemon forge comment` verb (#9772): the same chokepoint the
/// daemon's internal sites use, exposed so shell callers and agents
/// (#9774's `post-comment.sh`) post through it instead of around it.
///
/// # Errors
///
/// When the body is missing or double-specified, the repo cannot be
/// resolved, or the POST fails.
pub fn cli_entrypoint(args: CommentArgs) -> anyhow::Result<()> {
    if let Some(created_ref) = &args.patch_created {
        return patch_created_entrypoint(created_ref);
    }
    let number = args.number.ok_or_else(|| {
        anyhow::anyhow!("a NUMBER is required (or --patch-created <URL|owner/repo#N>)")
    })?;
    let body = match (&args.body, &args.body_file) {
        (Some(text), None) => {
            reject_lone_at_body(text)?;
            text.clone()
        }
        (None, Some(path)) => {
            if path.as_os_str() == "-" {
                let mut buffer = String::new();
                std::io::stdin()
                    .read_to_string(&mut buffer)
                    .map_err(|e| anyhow::anyhow!("could not read the body from stdin: {e}"))?;
                buffer
            } else {
                std::fs::read_to_string(path).map_err(|e| {
                    anyhow::anyhow!("could not read the body from {}: {e}", path.display())
                })?
            }
        }
        (Some(_), Some(_)) => {
            anyhow::bail!("--body and --body-file are mutually exclusive");
        }
        (None, None) => {
            anyhow::bail!("one of --body TEXT or --body-file PATH (- = stdin) is required");
        }
    };
    // #14940: the authorized repository (what the CLI's write-scope check
    // approved) wins; it is the normalized form of `--repo` when one was
    // given, and of the checkout's target when not. Only without it does the
    // GitHub-side resolution run — which cannot read a Gitea remote, exactly
    // the failure the authorized target exists to bypass.
    let nwo = match args.authorized.as_deref().or(args.repo.as_deref()) {
        Some(nwo) => nwo.to_string(),
        None => crate::worktree_ops::gh::resolve_owner_repo(Path::new("."))
            .map(|(owner, name)| format!("{owner}/{name}"))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot resolve owner/repo from the origin remote of the working directory — pass --repo OWNER/REPO"
                )
            })?,
    };
    // #17593: an ordinary comment is offered to the github-write Worker
    // first. A comment carrying a control marker, a Gitea checkout, and
    // every install with the route off (the default) take the direct post
    // below, unchanged.
    if args.authorized_connection.is_none()
        && args
            .repo
            .as_deref()
            .is_none_or(crate::forge_slug::valid_slug)
    {
        use crate::forge_write_worker::{self as worker, Outcome};
        let sent = append_dashboard_footer(&nwo, number, args.is_pr, &body);
        match worker::try_comment(Path::new("."), &nwo, number, args.is_pr, &body, &sent) {
            Outcome::Done(posted) => {
                crate::telemetry::trace::journal::forge_output::record_ambient(
                    &crate::telemetry::trace::journal::forge_output::ForgeOutput::Comment(number),
                );
                println!("{}", posted.url);
                return Ok(());
            }
            Outcome::Direct(why) => {
                if let Some(note) = why.note() {
                    eprintln!("loom-daemon forge comment: {note}");
                }
            }
            Outcome::Retryable {
                retry_after_s,
                detail,
                ..
            } => {
                eprintln!(
                    "loom-daemon forge comment: {}",
                    worker::retryable_message("the comment", retry_after_s, &detail)
                );
                std::process::exit(worker::EX_TEMPFAIL);
            }
            Outcome::MayExist(why) | Outcome::Failed(why) => anyhow::bail!("github-write: {why}"),
        }
    }
    let posted = if args.authorized.is_some() {
        post_comment_authorized(
            crate::forge_cmd::gh_bin(),
            Some(Path::new(".")),
            &nwo,
            number,
            args.is_pr,
            &body,
            args.authorized_connection,
        )
    } else {
        post_comment(
            crate::forge_cmd::gh_bin(),
            Some(Path::new(".")),
            &nwo,
            number,
            args.is_pr,
            &body,
        )
    };
    // #17578: the captain's budget said to wait — nothing was posted. Exit
    // 75 (`EX_TEMPFAIL`), the callers' "retry later" (post-verdict.sh
    // re-queues the verdict on it), never a failure.
    if let Err(e) = &posted {
        if crate::fleet_dispatch::write_permit::Settled::is_deferral(e) {
            eprintln!("loom-daemon forge comment: {e}");
            std::process::exit(crate::fleet_dispatch::write_permit::EXIT_DEFERRED);
        }
    }
    let response = posted.map_err(anyhow::Error::msg)?;
    // #12027: journal the markers the comment opens with (a no-op outside a
    // journaled role run; best-effort, never the exit code or output).
    crate::observability::pick_journal::record_marker(number, args.is_pr, &body);
    // #16653: record the commented item number (never body text) on the attempt span.
    crate::telemetry::trace::journal::forge_output::record_ambient(
        &crate::telemetry::trace::journal::forge_output::ForgeOutput::Comment(number),
    );
    // The response is the new comment's JSON; `html_url` is the friendliest
    // one-line confirmation. A shape change must never fail the POST, so a
    // parse miss just echoes the raw response.
    match serde_json::from_str::<serde_json::Value>(response.trim()) {
        Ok(value) => {
            if args.is_pr {
                crate::observability::pick_journal::record_doctor_proof(
                    &nwo,
                    number,
                    &value,
                    Path::new("."),
                );
            }
            if let Some(url) = value["html_url"].as_str() {
                println!("{url}");
            } else {
                println!("{response}");
            }
        }
        Err(_) => println!("{response}"),
    }
    Ok(())
}

/// `forge comment --patch-created <URL|owner/repo#N>` (#9774): fetch the
/// created object's body, append the dashboard footer (idempotent), PATCH it
/// back. The create scripts call this right after a successful create — the
/// number exists only then — and treat failure as a logged note, never as a
/// reason to un-file.
///
/// # Errors
///
/// When the reference does not parse as a created GitHub object, or the fetch
/// or PATCH fails.
fn patch_created_entrypoint(created_ref: &str) -> anyhow::Result<()> {
    let trimmed = created_ref.trim();
    // A GitHub URL is the shape `gh`/`forge dashboard-link` emit; a bare
    // `owner/repo#N` is accepted for tests.
    let (nwo, number, is_pr) = if let Some((Some(nwo), number)) = parse_issue_ref(trimmed) {
        let is_pr = trimmed.contains("/pull/");
        (nwo, number, is_pr)
    } else {
        anyhow::bail!(
            "--patch-created expects a GitHub object URL or owner/repo#N, got {trimmed:?}"
        );
    };
    let gh = crate::forge_cmd::gh_bin();
    let current = gh_api_get(gh.as_str(), &format!("repos/{nwo}/issues/{number}"))
        .map_err(anyhow::Error::msg)?;
    let body = serde_json::from_str::<serde_json::Value>(current.trim())
        .map_err(|e| anyhow::anyhow!("could not parse the created object's JSON: {e}"))?["body"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let updated = build_dashboard_footer(&dashboard_base_url(), &nwo, number, is_pr, &body);
    if updated == body {
        // Already carries the marker: nothing to do, and re-POSTing an
        // unchanged body would burn the PATCH for nothing.
        return Ok(());
    }
    gh_api_patch(
        gh.as_str(),
        &format!("repos/{nwo}/issues/{number}"),
        &serde_json::json!({ "body": updated }).to_string(),
    )
    .map_err(anyhow::Error::msg)?;
    Ok(())
}

/// `gh api <path>` (GET) — the raw response body on success, `gh`'s stderr on
/// failure. Same no-cache plain-`gh` semantics `forge_get_pr_nocache` uses.
fn gh_api_get(gh_bin: &str, path: &str) -> Result<String, String> {
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
    let outcome = GhInvocation::new(
        Operation::new("comment.api_get"),
        AccessIntent::Read,
        GhTarget::None,
        std::time::Duration::from_secs(60),
    )
    // Reads back an object this process just created, then patches it. A
    // reader serves it (#12394, #12584: the writer is never used for reads);
    // the gateway revalidates every cached answer, and a reader that cannot
    // see the new object yet fails this best-effort footer edit, which is
    // all it decides.
    .program(gh_bin)
    .arg("api")
    .arg(path)
    .run();
    let out = match outcome {
        crate::cmd_out::CmdOutcome::Ran(o) => o,
        crate::cmd_out::CmdOutcome::Unavailable(u) => {
            return Err(format!("could not exec gh api: {u}"));
        }
    };
    if !out.status.success() {
        return Err(format!(
            "gh api {path} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("gh api {path} output was not UTF-8: {e}"))
}

/// `gh api <path> -X PATCH --input <file>` with a JSON request body — the
/// same JSON-body discipline as [`post_comment`] (multi-line markdown never
/// goes through `-f`).
fn gh_api_patch(gh_bin: &str, path: &str, json: &str) -> Result<String, String> {
    // Its one caller PATCHes `repos/{o}/{r}/issues/{n}`: an issue-body edit.
    let op = crate::forge_call_stats::ops::ISSUE_EDIT_BODY;
    gh_api_write_json(OsStr::new(gh_bin), None, "comment.patch", op, path, Some("PATCH"), json)
        .map_err(|e| e.replace("{what}", &format!("PATCH {path}")))
}

/// Deadline for a comment write (#10089: the facade bounds every child; these
/// writes were unbounded). Generous so only a wedged forge — not a slow one —
/// trips it; a write that times out may still have landed, so callers treat
/// the error as "unknown", exactly as a mid-flight transport death before.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// One counted `gh api <path> [-X <method>] --input <file>` write through the
/// `gh` facade, booked under `op` and the inventoried `forge_op` (#10089).
/// The JSON body goes through a private (`0600`) temp file because the facade
/// owns the child's stdin.
/// `root`, when given, selects the cross-owner `GH_CONFIG_DIR` (#5401).
///
/// Error strings carry a `{what}` placeholder the caller fills in, so each
/// public entry point keeps its existing error wording.
pub(crate) fn gh_api_write_json(
    gh_bin: &OsStr,
    root: Option<&Path>,
    op: &'static str,
    forge_op: crate::forge_call_stats::ForgeOp,
    path: &str,
    method: Option<&str>,
    json: &str,
) -> Result<String, String> {
    let write = crate::gh_invocation::AccessIntent::Write;
    gh_api_json(gh_bin, root, op, write, forge_op, path, method, json, None)
}

/// [`gh_api_write_json`] with an explicit access intent — the GraphQL
/// fallback's node-id lookup (#10025) is a read even though its request body
/// travels the same `--input <file>` way. A known repository supplies the
/// credential target on writes and the reader route on GraphQL lookups.
#[allow(clippy::too_many_arguments)]
fn gh_api_json(
    gh_bin: &OsStr,
    root: Option<&Path>,
    op: &'static str,
    intent: crate::gh_invocation::AccessIntent,
    forge_op: crate::forge_call_stats::ForgeOp,
    path: &str,
    method: Option<&str>,
    json: &str,
    target_repo: Option<&str>,
) -> Result<String, String> {
    use crate::cmd_out::CmdOutcome;
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
    let mut input = tempfile::NamedTempFile::new()
        .map_err(|e| format!("could not create the gh api request body file: {e}"))?;
    input
        .write_all(json.as_bytes())
        .and_then(|()| input.flush())
        .map_err(|e| format!("could not write the gh api request body: {e}"))?;
    let target = match (intent, target_repo) {
        (AccessIntent::Write, Some(nwo)) => GhTarget::repo(nwo)?,
        _ => GhTarget::None,
    };
    let mut inv = GhInvocation::new(Operation::new(op), intent, target, WRITE_TIMEOUT)
        .forge_op(forge_op)
        .program(gh_bin)
        .arg("api")
        .arg(path);
    if let (crate::gh_invocation::AccessIntent::Read, Some(slug)) = (intent, target_repo) {
        inv = inv.reader_repo(slug);
    }
    if let Some(method) = method {
        inv = inv.arg("-X").arg(method);
    }
    inv = inv.arg("--input").arg(input.path());
    if let Some(root) = root {
        inv = inv.current_dir(root);
    }
    let out = match inv.run() {
        CmdOutcome::Ran(out) => out,
        CmdOutcome::Unavailable(u) => return Err(format!("gh api ({{what}}) failed: {u}")),
    };
    if !out.status.success() {
        return Err(format!(
            "gh api ({{what}}) failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    String::from_utf8(out.stdout)
        .map_err(|e| format!("gh api ({{what}}) output was not UTF-8: {e}"))
}

#[cfg(test)]
mod tests;
