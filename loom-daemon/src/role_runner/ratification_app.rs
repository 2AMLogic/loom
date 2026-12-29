//! A key's finished review, sent to that key's review-posting endpoint
//! (#17858): the wire contract, and the one client that speaks it.
//!
//! # Why an endpoint
//!
//! Both ratification keys posted as comments from one shared fleet bot, so
//! the forge could not show which reviewer approved. A fleet that wants one
//! identity per reviewer gives each key a review-posting endpoint
//! (`ratificationLane.reviewApps.<key>`): a service that holds a GitHub
//! App's keys and submits the review as that App. No App key is ever on a
//! Loom host, and the lane never posts a review as the shared bot for a key
//! that has an endpoint: a post the endpoint fails is reported
//! ([`crate::role_runner::ratification_lane::WithheldClass::PostFailed`]),
//! never replaced by a comment.
//!
//! # The contract
//!
//! `POST <endpoint>` with a JSON body:
//!
//! | field     | value                                                        |
//! |-----------|--------------------------------------------------------------|
//! | `key`     | `ee` or `market`                                             |
//! | `verdict` | the review's verdict token (`approve`, `competitive`, …)     |
//! | `event`   | the review event to submit: `APPROVED`, `CHANGES_REQUESTED` or `COMMENTED` ([`event_for`]) |
//! | `repo`    | `owner/name` of the PR                                       |
//! | `pr`      | the PR number                                                |
//! | `commit`  | the 40-hex head the review is of (lowercase)                 |
//! | `session` | the lane session that ran the review, when it has one        |
//! | `body`    | the review body, whole: its first line is the `RATIFY-KEY` marker |
//!
//! The body is the text the lane would have posted as a comment, unsplit:
//! one review carries the whole text (at most
//! [`crate::role_runner::ratification_lane::MAX_VERDICT_PARTS`] ×
//! [`crate::role_runner::ratification_lane::MAX_VERDICT_CHARS`] escaped
//! characters plus its header, below the forge's 65 536-character review
//! limit). The endpoint submits it verbatim as the review's body, so the
//! marker the gate reads ([`crate::role_runner::ratification_lane::scan_markers`])
//! stands as the review's first line whoever renders it.
//!
//! The endpoint answers:
//!
//! - **2xx** — the review is submitted. The response body is not read.
//! - **409 Conflict** — the PR's head is no longer `commit`. The endpoint
//!   checked before submitting; the lane drops the review, counts nothing,
//!   and its next pass reviews the head the PR is at.
//! - **anything else** (another status, no answer, a malformed answer) — a
//!   failed post: the key is withheld as `post_failed`, the attempt counts
//!   toward the cap, and the next pass reviews the key again.
//!
//! # The credential
//!
//! `headersFile` names an owner-only file of `Name: value` lines
//! ([`crate::observability::request_headers`]): the endpoint's own
//! front-door credential (`Authorization: Bearer …`, an API-key header).
//! It is read when a post is made and sent as headers on that request
//! only — never in argv, never in a reviewer session's environment, never
//! in a log line, an error or a span. The file must sit outside every
//! repository and worktree (`.loom/docs/credential-storage.md`), be owned by
//! the daemon's user with no group or other permission, and the endpoint
//! must be `https` (or loopback) for the headers to be sent at all. A
//! refused credential fails the post: nothing is sent unauthenticated.
//!
//! # The event and merging
//!
//! Each verdict goes out as the review event that means what it says:
//! an approving verdict as `APPROVED`, the ee key's `request-changes` as
//! `CHANGES_REQUESTED`, every other token (`escalate`, `uncompetitive`,
//! `not-applicable`) as `COMMENTED`. `not-applicable` is no approval
//! (#17857), so it never counts toward a branch protection rule. An
//! outstanding `CHANGES_REQUESTED` review blocks the PR for
//! `defaults/scripts/check-review-feedback.sh` (#7647), which is what a head
//! the ee key rejected should do; a branch rule requiring an approval is
//! satisfied by an `APPROVED` review like any person's.

use serde::Serialize;

use super::ratification_lane::{App, Key};

/// How long one post waits for the endpoint's answer.
pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The event an approving verdict is submitted as.
pub const APPROVED: &str = "APPROVED";
/// The event the ee key's `request-changes` is submitted as.
pub const CHANGES_REQUESTED: &str = "CHANGES_REQUESTED";
/// The event every other verdict is submitted as.
pub const COMMENTED: &str = "COMMENTED";

/// The event `verdict` of `key` is submitted as.
#[must_use]
pub fn event_for(key: Key, verdict: &str) -> &'static str {
    if key.approving_tokens().contains(&verdict) {
        APPROVED
    } else if verdict == "request-changes" {
        CHANGES_REQUESTED
    } else {
        COMMENTED
    }
}

/// One finished review, as the lane hands it to the endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewPost<'a> {
    pub key: &'static str,
    pub verdict: &'a str,
    pub event: &'static str,
    pub repo: &'a str,
    pub pr: u64,
    pub commit: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<&'a str>,
    pub body: &'a str,
}

impl<'a> ReviewPost<'a> {
    /// The request for `key`'s review of `commit`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        key: Key,
        verdict: &'a str,
        repo: &'a str,
        pr: u64,
        commit: &'a str,
        session: Option<&'a str>,
        body: &'a str,
    ) -> Self {
        ReviewPost {
            key: key.wire(),
            verdict,
            event: event_for(key, verdict),
            repo,
            pr,
            commit,
            session,
            body,
        }
    }
}

/// What the endpoint answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    /// The review is submitted.
    Posted,
    /// The PR's head moved off `commit`: the endpoint submitted nothing.
    HeadMoved,
}

/// Bounded diagnostics safe to log and export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostError {
    Endpoint,
    Credential,
    WriteScope,
    Client,
    Transport,
    Http(u16),
}

impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Endpoint => "invalid_endpoint",
            Self::Credential => "credential_refused",
            Self::WriteScope => "write_scope_refused",
            Self::Client => "client_error",
            Self::Transport => "transport_error",
            Self::Http(status) => return write!(f, "http_{status}"),
        })
    }
}

/// Send `post` to `app`'s endpoint with `app`'s credential.
///
/// # Errors
///
/// The endpoint or the credential file is refused (nothing is sent), the
/// endpoint did not answer, or it answered with a status that is neither
/// 2xx nor 409. No message carries text read from the credential file, and
/// none carries the endpoint's URL userinfo (the URL is refused before any
/// request exists if it has any).
pub fn post(app: &App, post: &ReviewPost<'_>) -> Result<Posted, PostError> {
    let url = endpoint_url(&app.endpoint).map_err(|_| PostError::Endpoint)?;
    let headers = load_headers(app).map_err(|_| PostError::Credential)?;
    let timeout = TIMEOUT;
    let body = serde_json::to_vec(post).map_err(|_| PostError::Client)?;
    // A private current-thread runtime on its own thread, as the telemetry
    // reader does: callers are synchronous and must not depend on — or
    // block — whichever runtime they are in.
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| PostError::Client)?;
                runtime.block_on(async move {
                    // No redirects: a redirect could carry the credential
                    // somewhere other than the configured endpoint.
                    let client = reqwest::Client::builder()
                        .timeout(timeout)
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .map_err(|_| PostError::Client)?;
                    let request = client
                        .post(url)
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(body);
                    let request = match &headers {
                        Some(headers) => headers.apply(request, None),
                        None => request,
                    };
                    let response = request.send().await.map_err(|_| PostError::Transport)?;
                    let status = response.status();
                    if status.as_u16() == 409 {
                        return Ok(Posted::HeadMoved);
                    }
                    if status.is_success() {
                        return Ok(Posted::Posted);
                    }
                    Err(PostError::Http(status.as_u16()))
                })
            })
            .join()
            .unwrap_or(Err(PostError::Client))
    })
}

/// The endpoint as a request URL: `https`, or `http` on loopback; no
/// userinfo (the credential is the headers file's, never the URL's).
fn endpoint_url(endpoint: &str) -> Result<reqwest::Url, String> {
    let bad = |why: &str| format!("invalid review endpoint: {why}");
    let url = reqwest::Url::parse(endpoint.trim()).map_err(|_| bad("not a URL"))?;
    let loopback = crate::observability::endpoint_policy::is_loopback_endpoint(endpoint);
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err(bad("not https (or loopback http)")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("carries userinfo; the endpoint takes its credential from headersFile"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(bad("names no host"));
    }
    Ok(url)
}

/// Load and vet the credential file; `None` when none is configured.
///
/// Everything is checked before a request exists, in an order that keeps
/// the file unopened for a bad endpoint or path: endpoint policy (https or
/// loopback, no reserved placeholder host), path confinement (outside every
/// repository), owner, then the file's own mode and syntax. Any failure is
/// an error: a broken credential never degrades to an unauthenticated post.
fn load_headers(
    app: &App,
) -> Result<Option<crate::observability::request_headers::RequestHeaders>, String> {
    use crate::observability::request_headers::RequestHeaders;
    let Some(path) = &app.headers_file else {
        return Ok(None);
    };
    let refuse = |why: String| format!("credential file refused: {why}");
    let endpoint = app.endpoint.trim();
    crate::observability::request_headers::entry_policy(endpoint, Some(&path.to_string_lossy()))
        .map_err(refuse)?;
    if let Some(host) = crate::observability::endpoint_policy::reserved_placeholder_host(endpoint) {
        return Err(refuse(format!("the endpoint is a placeholder host ({host})")));
    }
    crate::telemetry_join::ensure_external_path(path).map_err(|e| refuse(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).map_err(|e| {
            refuse(format!("could not read credential file {}: {e}", path.display()))
        })?;
        // SAFETY: geteuid only reads the caller's effective user id.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(refuse(format!(
                "credential file {} is not owned by the current user",
                path.display()
            )));
        }
    }
    let headers = RequestHeaders::load(path).map_err(|e| refuse(e.to_string()))?;
    // Config tiers merge field by field, so a tier can name an endpoint while
    // inheriting this file: only the file says where it may be sent.
    let origin = |url: &str| reqwest::Url::parse(url.trim()).ok().map(|u| u.origin());
    let bound = headers.value(ORIGIN_HEADER).and_then(origin);
    if bound.is_none() || bound != origin(endpoint) {
        return Err(refuse(format!(
            "{} must carry `{ORIGIN_HEADER}: <origin of the endpoint>`",
            path.display()
        )));
    }
    Ok(Some(headers))
}

/// The line of a credential file naming the one origin it may be sent to.
const ORIGIN_HEADER: &str = "x-loom-credential-origin";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::role_runner::ratification_lane::App;

    fn app(endpoint: String) -> App {
        App {
            endpoint,
            account_id: 7,
            headers_file: None,
        }
    }

    #[test]
    fn each_verdict_goes_out_as_the_event_that_means_what_it_says() {
        assert_eq!(event_for(Key::Ee, "approve"), APPROVED);
        assert_eq!(event_for(Key::Ee, "request-changes"), CHANGES_REQUESTED);
        assert_eq!(event_for(Key::Market, "competitive"), APPROVED);
        assert_eq!(event_for(Key::Market, "adequate-for-catalog"), APPROVED);
        assert_eq!(event_for(Key::Market, Key::NOT_APPLICABLE), COMMENTED);
        assert_eq!(event_for(Key::Market, "escalate"), COMMENTED);
        assert_eq!(event_for(Key::Market, "uncompetitive"), COMMENTED);
    }

    #[test]
    fn the_request_carries_every_field_and_omits_an_absent_session() {
        let commit = "a".repeat(40);
        let post = ReviewPost::new(Key::Ee, "approve", "o/n", 5, &commit, Some("s1"), "body");
        let json = serde_json::to_value(&post).unwrap();
        assert_eq!(json["key"], "ee");
        assert_eq!(json["verdict"], "approve");
        assert_eq!(json["event"], APPROVED);
        assert_eq!(json["repo"], "o/n");
        assert_eq!(json["pr"], 5);
        assert_eq!(json["commit"], "a".repeat(40));
        assert_eq!(json["session"], "s1");
        assert_eq!(json["body"], "body");
        let none = ReviewPost::new(Key::Market, "escalate", "o/n", 5, &commit, None, "body");
        let json = serde_json::to_value(&none).unwrap();
        assert!(json.get("session").is_none());
        assert_eq!(json["event"], COMMENTED);
    }

    #[test]
    fn an_endpoint_that_is_not_https_or_loopback_or_carries_a_credential_is_refused() {
        for bad in [
            "http://ratify.example.internal/v1/review",
            "ftp://ratify.example.internal/v1/review",
            "https://user:pw@ratify.example.internal/v1/review",
            "not a url",
        ] {
            assert!(endpoint_url(bad).is_err(), "{bad}");
        }
        for good in [
            "https://ratify.example.internal/v1/review",
            "http://127.0.0.1:8080/v1/review",
            "http://[::1]:8080/v1/review",
            "https://ratify.example.internal",
        ] {
            assert!(endpoint_url(good).is_ok(), "{good}");
        }
    }

    /// Answer one request with `status_line` and `body`, and hand back the
    /// raw request the endpoint received.
    fn serve(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/review", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut length = None;
            loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if length.is_none() {
                    if let Some(at) = text.find("\r\n\r\n") {
                        let len = text[..at]
                            .lines()
                            .find_map(|l| {
                                let lower = l.to_ascii_lowercase();
                                lower.strip_prefix("content-length:").map(str::to_owned)
                            })
                            .map(|v| v.trim().parse::<usize>().unwrap());
                        length = Some(at + 4 + len.unwrap_or(0));
                    }
                }
                if length.is_some_and(|end| raw.len() >= end) {
                    break;
                }
            }
            let response = format!(
                "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&raw).into_owned()
        });
        (url, handle)
    }

    #[test]
    fn a_twoxx_answer_is_posted_and_the_request_is_the_contract() {
        let (url, seen) = serve("HTTP/1.1 201 Created", "{\"id\":9}");
        let body = "<!-- RATIFY-KEY: ee verdict=approve block=o/n#5 sha=aaa -->\nVerdict:\n\nok";
        let commit = "a".repeat(40);
        let post = ReviewPost::new(Key::Ee, "approve", "o/n", 5, &commit, Some("s1"), body);
        assert_eq!(super::post(&app(url), &post).unwrap(), Posted::Posted);
        let raw = seen.join().unwrap();
        assert!(raw.starts_with("POST /v1/review HTTP/1.1\r\n"), "{raw}");
        assert!(raw.contains("\r\ncontent-type: application/json\r\n"), "{raw}");
        assert!(!raw.contains("\r\nauthorization:"), "{raw}");
        let json: serde_json::Value =
            serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(json["body"], body);
        assert_eq!(json["key"], "ee");
        assert_eq!(json["event"], APPROVED);
        assert_eq!(json["commit"], "a".repeat(40));
    }

    #[test]
    fn a_conflict_answer_means_the_head_moved_and_nothing_else_does() {
        let (url, seen) = serve("HTTP/1.1 409 Conflict", "head moved");
        let commit = "a".repeat(40);
        let post = ReviewPost::new(Key::Market, "escalate", "o/n", 5, &commit, None, "b");
        assert_eq!(super::post(&app(url), &post).unwrap(), Posted::HeadMoved);
        seen.join().unwrap();
        for status in [
            "HTTP/1.1 400 Bad Request",
            "HTTP/1.1 401 Unauthorized",
            "HTTP/1.1 500 Server Error",
            "HTTP/1.1 301 Moved",
        ] {
            let (url, seen) = serve(status, "nope");
            let err = super::post(&app(url), &post).unwrap_err();
            let code = status.split_whitespace().nth(1).unwrap().parse().unwrap();
            assert_eq!(err, PostError::Http(code));
            assert_eq!(err.to_string(), format!("http_{code}"));
            seen.join().unwrap();
        }
        let err = super::post(&app("http://127.0.0.1:9/v1/review".into()), &post).unwrap_err();
        assert_eq!(err, PostError::Transport);
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_file_is_sent_as_headers_and_a_refused_one_sends_nothing() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ratify.headers");
        {
            use std::os::unix::fs::PermissionsExt;
            let mut f = std::fs::File::create(&file).unwrap();
            f.write_all(b"Authorization: Bearer sekrit\n").unwrap();
            f.set_permissions(std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        let mut configured = app(String::new());
        configured.headers_file = Some(file.clone());
        let (url, seen) = serve("HTTP/1.1 200 OK", "");
        let origin = url.trim_end_matches("/v1/review");
        std::fs::write(
            &file,
            format!("Authorization: Bearer sekrit\nX-Loom-Credential-Origin: {origin}\n"),
        )
        .unwrap();
        configured.endpoint = url.clone();
        let commit = "a".repeat(40);
        let post = ReviewPost::new(Key::Ee, "approve", "o/n", 5, &commit, None, "b");
        assert_eq!(super::post(&configured, &post).unwrap(), Posted::Posted);
        let raw = seen.join().unwrap();
        assert!(raw.contains("\r\nauthorization: Bearer sekrit\r\n"), "{raw}");

        // A tier that moves the endpoint inherits this file, and nothing is
        // sent: the file names the origin it is for.
        let moved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        moved.set_nonblocking(true).unwrap();
        let mut inherited = app(format!("http://{}/v1/review", moved.local_addr().unwrap()));
        inherited.headers_file = Some(file.clone());
        let err = super::post(&inherited, &post).unwrap_err();
        assert_eq!(err, PostError::Credential);
        assert!(moved.accept().is_err(), "no request reached the new origin");

        // A file others can read is refused before any request exists.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = super::post(&configured, &post).unwrap_err();
        assert_eq!(err, PostError::Credential);

        // A credential for a non-loopback cleartext endpoint is refused
        // before the file is opened: the endpoint itself is refused first.
        let mut remote = app("http://ratify.example.internal/v1/review".into());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        remote.headers_file = Some(file);
        let err = super::post(&remote, &post).unwrap_err();
        assert_eq!(err, PostError::Endpoint);
    }
}
