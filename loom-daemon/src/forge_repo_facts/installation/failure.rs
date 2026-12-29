//! What a refused snapshot page does to the credential that asked (W8).
//!
//! The listing runs under one credential at a time, and the two kinds have
//! opposite blast radii:
//!
//! - A **reader** App is read-only and one of several. Its dry pool is its
//!   own problem: the reader is withdrawn for that `(app, owner)` bucket
//!   until the refusal's own reset ([`crate::forge_identity::withdraw_after`],
//!   the same withdrawal every routed read applies), and the lookup falls
//!   through to the writer's snapshot or to private. It is NEVER reported to
//!   the host-wide breaker: tripping that stops every forge call on the host,
//!   the writes included, for a budget none of them spend.
//! - The **writer** is the credential everything else runs on, so its
//!   refusal is the breaker's business — reported with the `GH_CONFIG_DIR`
//!   it ran under and the refused response's head, so the breaker's reset
//!   comes from the refused bucket and not from the host's ambient token.

use crate::forge_bucket_book::Resource;
use crate::forge_identity::{Evidence, Failure, IdentityRole, RoutingMode};
use crate::forge_listing::HttpResponse;
use crate::rate_limit_breaker::report::FailureContext;

use super::{Request, SNAPSHOT_CALLER};

/// GitHub's refusals of this endpoint to a credential that is not an App
/// installation (lowercase): an OAuth or classic token, and a fine-grained
/// personal access token.
const NOT_INSTALLATION_SIGNATURES: &[&str] = &[
    "authenticate with an installation access token",
    "not accessible by personal access token",
];

/// How much of a refusal's body the breaker's classifier is shown.
const BODY_EXCERPT_CHARS: usize = 512;

/// Whether the forge itself said "this is not an installation token" (in the
/// JSON body, or in `gh`'s stderr rendering of it).
pub(super) fn is_installation_token_refusal(body: &str, stderr: &str) -> bool {
    [body, stderr].iter().any(|text| {
        let text = text.to_ascii_lowercase();
        NOT_INSTALLATION_SIGNATURES
            .iter()
            .any(|sig| text.contains(sig))
    })
}

/// The status line and headers of `gh api --include` output: everything
/// before the first blank line.
pub(super) fn response_head(raw: &str) -> String {
    let end = ["\r\n\r\n", "\n\n"]
        .iter()
        .filter_map(|sep| raw.find(sep))
        .min()
        .unwrap_or(raw.len());
    raw[..end].to_string()
}

/// Why a page read failed (#18042): what it says about the listing already
/// held, and whether to back off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Cause {
    /// The read ran out of its own timeout. Retried once; then transient.
    TimedOut,
    /// Cut or never sent at the work-finder tick's deadline (or shed): says
    /// nothing about the forge, so it sets no backoff.
    Deadline,
    /// A 5xx or an identified transport failure.
    Transient,
    /// The forge refused the credential (401, 403, 404; a suspended
    /// installation): the listing held is no longer usable.
    Refused,
    /// A rate limit or anything else: no stand-in, the listing is kept.
    Other,
}

impl Cause {
    /// Whether a recently verified listing may stand in for this read.
    pub(super) fn is_transient(self) -> bool {
        matches!(self, Self::TimedOut | Self::Deadline | Self::Transient)
    }

    /// Classify the response or fall back to explicit evidence from the CLI.
    pub(super) fn of(
        response: Option<&HttpResponse>,
        stderr: &str,
        exit_code: Option<i32>,
    ) -> Self {
        match response {
            None => Self::of_stderr(stderr, exit_code),
            Some(r) => match r.status {
                500..=599 => Self::Transient,
                401 | 404 => Self::Refused,
                403 if !super::is_rate_limited(r, stderr) => Self::Refused,
                _ => Self::Other,
            },
        }
    }

    /// Absence of HTTP output is also common for a local CLI error. Require
    /// positive evidence of a server or transport failure to reuse a listing.
    fn of_stderr(stderr: &str, exit_code: Option<i32>) -> Self {
        let status = crate::gh_invocation::accounting::stderr_status(stderr);
        // The CLI reserves exit code 4 for missing authentication.
        if exit_code == Some(4) || matches!(status, Some(401 | 404)) {
            return Self::Refused;
        }
        if crate::rate_limit_breaker::indicates_rate_limit(stderr)
            || crate::rate_limit_breaker::evidence::is_secondary_limit(stderr)
        {
            return Self::Other;
        }
        let lower = stderr.to_ascii_lowercase();
        match status {
            Some(500..=599) => Self::Transient,
            Some(403) => Self::Refused,
            Some(_) => Self::Other,
            None if [
                "bad credentials",
                "suspended",
                "not accessible by",
                "gh auth login",
                "not logged in",
                "authentication required",
                "failed to read configuration",
            ]
            .iter()
            .any(|s| lower.contains(s)) =>
            {
                Self::Refused
            }
            None if exit_code == Some(1)
                && (lower.starts_with("error connecting to ")
                    || crate::forge_gateway::outage::is_transport_error(&lower)) =>
            {
                Self::Transient
            }
            None => Self::Other,
        }
    }
}

/// A read that produced no page.
#[derive(Debug)]
pub(super) struct ReadFailure {
    pub(super) cause: Cause,
    pub(super) why: String,
    pub(super) installation_confirmed: bool,
}

impl ReadFailure {
    pub(super) fn new(cause: Cause, why: impl Into<String>) -> Self {
        Self {
            cause,
            why: why.into(),
            installation_confirmed: false,
        }
    }

    pub(super) fn after_first_page(mut self) -> Self {
        self.installation_confirmed = true;
        self
    }
}

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

/// One failed page read.
pub(super) struct Refusal<'a> {
    pub(super) response: Option<&'a HttpResponse>,
    pub(super) stderr: &'a str,
    pub(super) head: Option<&'a str>,
}

/// Report `refusal` for the credential `req` ran under (see the module docs).
pub(super) fn report(req: &Request<'_>, refusal: &Refusal<'_>) {
    if req.cred.role == IdentityRole::Reader {
        withdraw_reader(req, refusal);
    } else {
        report_writer(req, refusal);
    }
}

/// The reader failure a refusal amounts to: a rate limit or a refused token.
/// A `403`/`404` that is neither (coverage, for a per-repo read) says nothing
/// about a listing, and a 5xx is not the credential's fault.
fn reader_failure(refusal: &Refusal<'_>) -> Option<Failure> {
    reader_failure_in(RoutingMode::current(), refusal)
}

fn reader_failure_in(mode: RoutingMode, refusal: &Refusal<'_>) -> Option<Failure> {
    let r = refusal.response;
    let classified = crate::forge_identity::classify_failure_in(
        mode,
        refusal.stderr,
        r.map(|r| r.status),
        r.map(|r| &r.ratelimit),
        Resource::Core,
    )
    .filter(Failure::is_app_wide);
    classified.or_else(|| {
        // A rate limit `classify_failure` did not name: said only by the
        // body, or by headers on a `403` under `RoutingMode::Legacy`.
        // Credible on a status the forge refuses on for quota alone, as the
        // classifier reads headers: a 5xx or a `404` carrying rate-limit
        // headers is not an empty pool (#15944). The status is the refusal's
        // own either way, so the WARN names it.
        let r = r.filter(|r| {
            matches!(r.status, 403 | 429) && super::is_rate_limited(r, refusal.stderr)
        })?;
        let reset = r
            .ratelimit
            .reset_epoch
            .and_then(crate::forge_identity::epoch_time);
        let evidence = if crate::rate_limit_breaker::indicates_rate_limit(&r.body) {
            Evidence::Body
        } else {
            Evidence::Unattributed
        };
        Some(
            Failure::rate_limited(Resource::Core)
                .with_reset(reset)
                .attributed(Some(r.status), evidence),
        )
    })
}

fn withdraw_reader(req: &Request<'_>, refusal: &Refusal<'_>) {
    let (Some(failure), Some(app_id)) = (reader_failure(refusal), req.cred.app_id.as_deref())
    else {
        return;
    };
    crate::forge_identity::withdraw_after(app_id, req.owner_repo, failure, SNAPSHOT_CALLER);
}

fn report_writer(req: &Request<'_>, refusal: &Refusal<'_>) {
    // The classifier reads text: `gh`'s stderr, plus the start of the body
    // for a refusal whose stderr does not carry the forge's message.
    let body: String = refusal
        .response
        .map(|r| r.body.chars().take(BODY_EXCERPT_CHARS).collect())
        .unwrap_or_default();
    let text = format!("{}\n{body}", refusal.stderr);
    let ctx = FailureContext {
        root: None,
        program: Some(req.gh.to_string_lossy().into_owned()),
        config_dir: req.cred.config_dir.clone(),
        response_head: refusal.head.map(str::to_string),
    };
    crate::rate_limit_breaker::global_observe_failure_ctx(&text, SNAPSHOT_CALLER, ctx);
}

#[cfg(test)]
mod tests {
    //! A test that asserts a mode-dependent value passes the [`RoutingMode`]
    //! explicitly (`failure_of_in`), so no test reads `LOOM_READ_ROUTING`
    //! (#15955).
    #![allow(clippy::unwrap_used)]

    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::forge_identity::{scoped_note, ResetSource, RoutingMode};
    use crate::forge_listing::parse_http_response;

    /// [`reader_failure`] on one parsed `gh api --include` response.
    fn failure_of(raw: &str, stderr: &str) -> Option<Failure> {
        let response = parse_http_response(raw).expect("a parseable response");
        reader_failure(&Refusal {
            response: Some(&response),
            stderr,
            head: None,
        })
    }

    /// [`reader_failure_in`] under an explicit [`RoutingMode`].
    fn failure_of_in(mode: RoutingMode, raw: &str, stderr: &str) -> Option<Failure> {
        let response = parse_http_response(raw).expect("a parseable response");
        reader_failure_in(
            mode,
            &Refusal {
                response: Some(&response),
                stderr,
                head: None,
            },
        )
    }

    /// The scoped WARN's parenthesis, with nothing consultable for the end.
    fn note(failure: Failure) -> String {
        scoped_note(
            "940033",
            failure,
            "acme",
            ResetSource::Default,
            false,
            UNIX_EPOCH + Duration::from_secs(1_900_000_000),
        )
    }

    /// A 5xx is not the credential's fault, whatever headers ride on it: a
    /// forge incident's `503` + `Retry-After` or `500` + `X-Ratelimit-Remaining:
    /// 0` withdraws nothing (#15944), and neither does a bare `503`.
    #[test]
    fn a_server_error_with_rate_limit_headers_does_not_withdraw_the_reader() {
        assert_eq!(
            failure_of(
                "HTTP/2.0 503 Service Unavailable\r\nRetry-After: 60\r\n\r\n{}",
                "gh: Service Unavailable (HTTP 503)"
            ),
            None
        );
        assert_eq!(
            failure_of(
                "HTTP/2.0 500 Internal Server Error\r\nX-Ratelimit-Remaining: 0\r\n\r\n{}",
                "gh: Internal Server Error (HTTP 500)"
            ),
            None
        );
        assert_eq!(
            failure_of(
                "HTTP/2.0 503 Service Unavailable\r\n\r\n{}",
                "gh: Service Unavailable (HTTP 503)"
            ),
            None
        );
    }

    /// Headers alone make a rate limit only on a status the forge refuses on
    /// for quota: a `404` carrying them is coverage, not an empty pool.
    #[test]
    fn a_not_found_with_rate_limit_headers_does_not_withdraw_the_reader() {
        assert_eq!(
            failure_of(
                "HTTP/2.0 404 Not Found\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Reset: 1900000500\r\n\r\n{\"message\":\"Not Found\"}",
                "gh: Not Found (HTTP 404)"
            ),
            None
        );
        assert_eq!(
            failure_of(
                "HTTP/2.0 404 Not Found\r\nRetry-After: 60\r\n\r\n{\"message\":\"Not Found\"}",
                "gh: Not Found (HTTP 404)"
            ),
            None
        );
    }

    /// A rate limit only the body names reaches the fallback with the
    /// refusal's status in hand: on a `403` the classifier says coverage, so
    /// the fallback reads the body and the WARN prints `http=403` (#15932).
    #[test]
    fn a_body_only_rate_limit_is_withdrawn_with_its_status() {
        let failure = failure_of(
            "HTTP/2.0 403 Forbidden\r\n\r\n{\"message\":\"API rate limit exceeded for installation ID 1.\"}",
            "gh: Forbidden (HTTP 403)",
        )
        .unwrap();
        assert_eq!(
            failure,
            Failure::rate_limited(Resource::Core).attributed(Some(403), Evidence::Body)
        );
        assert_eq!(
            note(failure),
            "end from default; refusal reported remaining=- reset=-; http=403 evidence=body"
        );
    }

    /// Under `RoutingMode::Legacy`, `classify_failure_in` ignores rate-limit
    /// headers on a `403`, so the fallback's header branches still carry the
    /// status; with no body text to attribute, the failure stays `unattributed`
    /// rather than claiming the body's word.
    #[test]
    fn a_header_only_fallback_carries_the_status_without_claiming_the_body() {
        let reset = 1_900_000_500_i64;
        let exhausted = format!(
            "HTTP/2.0 403 Forbidden\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Reset: {reset}\r\n\r\n{{\"message\":\"Forbidden\"}}"
        );
        let failure =
            failure_of_in(RoutingMode::Legacy, &exhausted, "gh: Forbidden (HTTP 403)").unwrap();
        assert!(
            matches!(
                failure,
                Failure::RateLimited {
                    http_status: Some(403),
                    evidence: Evidence::Unattributed,
                    reset: Some(_),
                    ..
                }
            ),
            "{failure:?}"
        );
        assert_eq!(
            note(failure),
            format!(
                "end from default; refusal reported remaining=- reset={reset}; \
                 http=403 evidence=unattributed"
            )
        );
        let failure = failure_of_in(
            RoutingMode::Legacy,
            "HTTP/2.0 403 Forbidden\r\nRetry-After: 60\r\n\r\n{\"message\":\"Forbidden\"}",
            "gh: Forbidden (HTTP 403)",
        )
        .unwrap();
        let retry_note = note(failure);
        assert!(retry_note.ends_with("; http=403 evidence=unattributed"), "{retry_note}");
    }

    /// A rate limit the stderr names never reaches the fallback: the failure
    /// is the classifier's own value, unchanged. The mode is pinned to scoped
    /// (#15955), whose value keeps the refusal's `403` and names the text as
    /// its evidence; the fallback would claim nothing (`Unattributed`).
    #[test]
    fn a_stderr_named_rate_limit_is_the_classifiers_value_not_the_fallbacks() {
        let failure = failure_of_in(
            RoutingMode::Scoped,
            "HTTP/2.0 403 Forbidden\r\n\r\n{}",
            "gh: API rate limit exceeded for installation ID 1 (HTTP 403)",
        )
        .unwrap();
        assert!(
            matches!(
                failure,
                Failure::RateLimited {
                    http_status: Some(403),
                    evidence: Evidence::Text,
                    ..
                }
            ),
            "{failure:?}"
        );
    }

    /// The classifier's own verdicts — a `401`, a `403` it reads from its
    /// headers, a `429`, a rate limit the stderr names — are untouched by
    /// the fallback's status gate.
    #[test]
    fn the_classifiers_own_verdicts_are_untouched_by_the_gate() {
        let refused =
            failure_of("HTTP/2.0 401 Unauthorized\r\n\r\n{}", "gh: Bad credentials (HTTP 401)");
        assert_eq!(refused, Some(Failure::Credential));
        for (raw, stderr) in [
            (
                "HTTP/2.0 403 Forbidden\r\nX-Ratelimit-Remaining: 0\r\n\r\n{}",
                "gh: Forbidden (HTTP 403)",
            ),
            (
                "HTTP/2.0 403 Forbidden\r\nRetry-After: 60\r\n\r\n{}",
                "gh: Forbidden (HTTP 403)",
            ),
            ("HTTP/2.0 429 Too Many Requests\r\n\r\n{}", "gh: Too Many Requests (HTTP 429)"),
            (
                "HTTP/2.0 403 Forbidden\r\n\r\n{}",
                "gh: API rate limit exceeded for installation ID 1 (HTTP 403)",
            ),
        ] {
            let failure = failure_of(raw, stderr);
            assert!(matches!(failure, Some(Failure::RateLimited { .. })), "{raw}: {failure:?}");
        }
    }
}
