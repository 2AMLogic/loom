//! Harness-output failure classifier for API-key providers (issues #8401,
//! #8424), the API-key analogue of the per-provider pattern tables in
//! `.loom/scripts/lib/classify-error.sh` (`spawn-codex.sh`'s classifier table,
//! built from observed CLI output).
//!
//! # Three outcomes, not two — and only two of them bad-mark
//!
//! [`Classification::CredentialFailure`] exists because an auth failure and an
//! exhaustion look equally like "the run died on the credential" from the
//! outside, and treating them the same is the one mistake this module must not
//! make (#8424 item 5, handed off from #8438): on OpenCode 2.x a `401` is also
//! what a **correct** key looks like when the adapter forgets `--standalone`,
//! so bad-marking on it would take a perfectly healthy account out of
//! selection for a launch-configuration bug. So a credential failure carries
//! **no reset horizon at all** — [`Classification::default_cooldown_secs`]
//! returns `None` and [`Classification::marks_bad`] is `false`, which is what
//! makes "do not apply an exhaustion cooldown to an auth failure" a property of
//! the type rather than of each caller's discipline.
//!
//! # Pattern provenance is recorded per pattern, on purpose
//!
//! #8401 built the first table from Zhipu's/Z.ai's **publicly documented**
//! error shapes and said so in a module-level caveat. #8424 asks for real
//! captures instead. Rather than replace one blanket caveat with another, every
//! pattern now carries its own [`Provenance`]:
//!
//! * [`Provenance::LiveCapture`] — the exact bytes were observed coming out of
//!   a real harness run, cited inline, and are asserted verbatim by a test.
//! * [`Provenance::DocumentedShape`] — transcribed from provider documentation
//!   and **not yet** seen in live output. Still worth matching (a best-effort
//!   match beats no match), but an operator reading this table can see which
//!   rows are evidence and which are inference.
//!
//! ## Honest limits of this revision
//!
//! Real captures are folded in for the `provider.auth`/HTTP 401 event below
//! and, since 2026-11-16, for the three Z.ai coding-plan refusals the fleet
//! met in ordinary use (#12395): the weekly cap, the 5-hour window and the
//! plain request rate limit ([`CAPTURED_ZAI_WEEKLY_LIMIT_EVENT`],
//! [`CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT`], [`CAPTURED_ZAI_RATE_LIMIT_EVENT`]).
//! Before those captures the weekly and 5-hour refusals matched no
//! `Exhausted` row, fell through to the bare `statusCode: 429` and were
//! bad-marked `RateLimited` for 60 s, so an exhausted seat was relaunched
//! every minute for the rest of its window. The older generic exhaustion rows
//! (`insufficient balance`, `quota exceeded`, …) are still
//! [`Provenance::DocumentedShape`]: nothing has been observed emitting them.
//! Fold each new capture in as it is observed, replacing that row's
//! provenance. A test keeps the labelling honest.
//!
//! ## Google Gemini API rows (#14933) — documented shapes, no capture yet
//!
//! The Google rows below are [`Provenance::DocumentedShape`]: no Google
//! capture exists in this repo, so their fixtures (`SYNTHETIC_GOOGLE_*`) are
//! synthetic transcriptions of Google's documented error model wrapped in the
//! live-captured OpenCode event shape, and say so. Known honest gap: Google's
//! long per-minute refusal form (`Quota exceeded for quota metric …`) contains
//! the pre-existing `quota exceeded` needle and would classify `Exhausted`
//! (6 h) rather than `RateLimited` (60 s) — a mis-hold in the conservative
//! direction, left until a real capture settles Google's exact strings.
//!
//! ## Kimi (issue #8563), and a corrected premise
//!
//! #8563 assumed the Kimi Code CLI (`@moonshot-ai/kimi-code`) splits its exit
//! codes `0`/`1`/`75` (success/permanent/transient) the way some other
//! harnesses do. A credential-free probe of the real, pinned 2.0.2 binary
//! (`docs/experiments/kimi-harness-probe-2026-09-22.json`, observation
//! `"exit-codes-the-vendor-75-does-not-exist"`) found that premise **false**:
//! the bundle's own process-exit call sites are `0, 1, 2, 129, 143` — there is
//! no `75`. Kimi absorbs a rate limit in-process (a 10-attempt exponential
//! backoff over ~150s) and, on exhausting that ladder, exits plain `1` with a
//! prose line, the same exit code a missing credential also produces. So exit
//! code carries no signal here (unchanged from `classify`'s existing
//! `_exit_code` stance) and the only way to split "no credential" from
//! "rate-limited" is the two live-captured needles below — [`Pattern`]s,
//! exactly like every other provider in this table, not a new Kimi-specific
//! exit-code branch.
//!
//! No live Kimi/Moonshot **exhaustion** (a billing-period allowance actually
//! used up, as opposed to a transient 429) has been captured — the generic
//! `insufficient balance` / `quota exceeded` rows below are `DocumentedShape`
//! and apply here too (this table is provider-neutral), but no Kimi-specific
//! exhaustion row exists yet; fold one in once observed, same as the Z.ai gap
//! above.

use serde_json::Value;

/// Captured verbatim from Kimi Code CLI 2.0.2, `kimi -p <prompt>
/// --output-format stream-json` with `KIMI_CODE_HOME` pointed at a
/// config-free scratch directory (no credentials, no `config.toml`) —
/// observed 2026-09-22 (`docs/experiments/kimi-harness-probe-2026-09-22.json`,
/// observation `"no-credential-permanent-failure"`), folded in here for #8563:
///
/// ```text
/// error: failed to run prompt: No model configured. Run `kimi` and use /login to sign in, then retry; or set default_model in config.toml.
/// ```
pub const CAPTURED_KIMI_NO_MODEL_CONFIGURED: &str = "error: failed to run prompt: No model \
     configured. Run `kimi` and use /login to sign in, then retry; or set default_model in \
     config.toml.";

/// Citation used by every row taken from [`CAPTURED_KIMI_NO_MODEL_CONFIGURED`].
const KIMI_2_0_2_NO_CREDENTIAL: &str = "kimi 2.0.2 (@moonshot-ai/kimi-code) `-p --output-format \
     stream-json` with no credential/config, observed 2026-09-22 (#8561/#8563, \
     docs/experiments/kimi-harness-probe-2026-09-22.json)";

/// Captured verbatim from the same probe's rate-limit simulation — a local
/// HTTP stub answering `429 {"error":{"message":"rate limit
/// exceeded","type":"rate_limit_error"}}` as the `KIMI_MODEL_BASE_URL`
/// provider. Kimi 2.0.2 exhausts its own 10-attempt in-process retry ladder
/// (~150s, `APIProviderRateLimitError` on each attempt) before surfacing this
/// on stderr at exit `1`:
///
/// ```text
/// error: failed to run prompt: provider.rate_limit: 429 rate limit exceeded
/// ```
pub const CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED: &str =
    "error: failed to run prompt: provider.rate_limit: 429 rate limit exceeded";

/// Citation used by every row taken from [`CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED`].
const KIMI_2_0_2_RATE_LIMIT: &str = "kimi 2.0.2 (@moonshot-ai/kimi-code) rate-limit-stub probe, \
     observed 2026-09-22 (#8561/#8563, docs/experiments/kimi-harness-probe-2026-09-22.json)";

/// What a harness's error text was recognised as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Classification {
    /// The provider-side allowance for this billing period is used up — no
    /// point retrying before the account's own reset instant.
    Exhausted,
    /// A transient concurrency/rate ceiling — worth a short cooldown, not a
    /// long one.
    RateLimited,
    /// The credential was rejected, or no credential reached the provider at
    /// all (`provider.auth`, HTTP 401). A configuration/credential fault, not
    /// a quota signal: it gets **no** cooldown and **no** bad mark. See the
    /// module docs.
    CredentialFailure,
}

impl Classification {
    /// A conservative default cooldown when the caller has no better
    /// provider-reported reset instant to pass to
    /// [`super::bad_marks::mark_bad`] instead.
    ///
    /// `None` means "this classification has no exhaustion reset horizon" —
    /// i.e. it must not be turned into a bad mark at all. It is deliberately
    /// **not** the same `None` [`super::bad_marks::mark_bad`] accepts (which
    /// means "mark indefinitely"): a caller must branch on it, never forward
    /// it. [`Self::marks_bad`] is the readable form of the same test.
    #[must_use]
    pub fn default_cooldown_secs(self) -> Option<u64> {
        match self {
            // 6h: long enough to stay out of a tight retry loop, short enough
            // that a stale mark self-heals inside a day even with no operator
            // follow-up.
            Self::Exhausted => Some(6 * 3600),
            Self::RateLimited => Some(60),
            Self::CredentialFailure => None,
        }
    }

    /// Whether this classification may take an account out of selection.
    /// `false` only for [`Self::CredentialFailure`] — see the module docs.
    #[must_use]
    pub fn marks_bad(self) -> bool {
        self.default_cooldown_secs().is_some()
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
            Self::RateLimited => "rate-limited",
            Self::CredentialFailure => "credential-failure",
        }
    }
}

/// Where a [`Pattern`]'s bytes came from. See the module docs for why this is
/// recorded per pattern rather than as one blanket caveat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// Observed in real harness output. The string cites harness, version and
    /// date, the same way `classify-error.sh`'s table does.
    LiveCapture(&'static str),
    /// Transcribed from provider documentation; not yet seen live.
    DocumentedShape,
}

/// One substring the classifier recognises, plus its provenance.
#[derive(Clone, Copy, Debug)]
pub struct Pattern {
    /// Matched case-insensitively against the harness's combined output.
    /// Must itself be lowercase (asserted by a test).
    pub needle: &'static str,
    pub classification: Classification,
    pub provenance: Provenance,
}

/// Captured verbatim from OpenCode 2.0.10, `run --format json`, with the
/// provider key absent from the serving process — one line on stdout, exit 1
/// (observed 2026-09-20, #8438, folded in here by #8424 item 5):
///
/// ```json
/// {"type":"error","error":{"type":"provider.auth","message":"Provider request failed with HTTP 401","status":401}}
/// ```
///
/// This is the one real capture behind the table below, and it is asserted
/// byte-for-byte by a test, so an edit that breaks the shape breaks a test
/// rather than silently degrading the classifier.
pub const CAPTURED_OPENCODE_AUTH_EVENT: &str = r#"{"type":"error","error":{"type":"provider.auth","message":"Provider request failed with HTTP 401","status":401}}"#;

/// Citation used by every row taken from [`CAPTURED_OPENCODE_AUTH_EVENT`].
const OPENCODE_2_0_10: &str = "opencode 2.0.10 `run --format json`, observed 2026-09-20 (#8438)";

/// Captured from OpenCode 1.18.31 `run --format json` on the `zai-coding-plan`
/// provider (`api.z.ai/api/coding/paas/v4`), in a fleet Doctor step on
/// 2026-11-16T16:49:39Z: a seat whose **weekly** cap was spent (#12395). The
/// session id, trace id, request id, log-id suffix and cookie are redacted;
/// every other byte is as emitted. Provider error code `1310`.
///
/// Two facts the reset parser ([`super::reset`]) relies on are visible here:
/// the reset stamp carries no timezone, and the provider's own `x-log-id`
/// (`20261117004939…`) is the response's `date` header (`16:49:39 GMT`) in the
/// provider's wall clock, eight hours ahead of UTC.
pub const CAPTURED_ZAI_WEEKLY_LIMIT_EVENT: &str = r#"{"type":"error","timestamp":1794847779636,"sessionID":"ses_REDACTED","error":{"name":"APIError","data":{"message":"Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-11-17 01:52:07","statusCode":429,"isRetryable":true,"responseHeaders":{"alt-svc":"h3=\":443\"; ma=3600","connection":"keep-alive","date":"Mon, 16 Nov 2026 16:49:39 GMT","ga-traceid":"REDACTED","transfer-encoding":"chunked","vary":"Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Origin","x-log-id":"20261117004939REDACTED","x-request-id":"REDACTED","set-cookie":"REDACTED"},"responseBody":"{\"error\":{\"code\":\"1310\",\"message\":\"Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-11-17 01:52:07\"}}","metadata":{"url":"https://api.z.ai/api/coding/paas/v4/chat/completions"}}}}"#;

/// The same harness and provider on 2026-11-16T11:07:07Z: a seat whose
/// **5-hour** window was spent (provider error code `1308`). Redacted as
/// above. The stated reset, `19:09:58`, is 11:09:58Z: under three minutes
/// after the capture, and the last refusal this seat gave that day.
pub const CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT: &str = r#"{"type":"error","timestamp":1794827227912,"sessionID":"ses_REDACTED","error":{"name":"APIError","data":{"message":"Usage limit reached for 5 hour. Your limit will reset at 2026-11-16 19:09:58","statusCode":429,"isRetryable":true,"responseHeaders":{"alt-svc":"h3=\":443\"; ma=3600","connection":"keep-alive","date":"Mon, 16 Nov 2026 11:07:07 GMT","ga-traceid":"REDACTED","transfer-encoding":"chunked","vary":"Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Origin","x-log-id":"20261116190707REDACTED","x-request-id":"REDACTED","set-cookie":"REDACTED"},"responseBody":"{\"error\":{\"code\":\"1308\",\"message\":\"Usage limit reached for 5 hour. Your limit will reset at 2026-11-16 19:09:58\"}}","metadata":{"url":"https://api.z.ai/api/coding/paas/v4/chat/completions"}}}}"#;

/// The same harness and provider on 2026-11-16T11:33:36Z: the transient
/// request **rate limit** (provider error code `1302`), which names no reset.
/// Redacted as above.
pub const CAPTURED_ZAI_RATE_LIMIT_EVENT: &str = r#"{"type":"error","timestamp":1794828816841,"sessionID":"ses_REDACTED","error":{"name":"APIError","data":{"message":"Rate limit reached for requests","statusCode":429,"isRetryable":true,"responseHeaders":{"alt-svc":"h3=\":443\"; ma=3600","connection":"keep-alive","date":"Mon, 16 Nov 2026 11:33:36 GMT","ga-traceid":"REDACTED","transfer-encoding":"chunked","vary":"Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Origin","x-log-id":"20261116193336REDACTED","x-request-id":"REDACTED","set-cookie":"REDACTED"},"responseBody":"{\"error\":{\"code\":\"1302\",\"message\":\"Rate limit reached for requests\"}}","metadata":{"url":"https://api.z.ai/api/coding/paas/v4/chat/completions"}}}}"#;

/// Citation used by every row taken from the three Z.ai captures above.
const OPENCODE_1_18_31_ZAI: &str = "opencode 1.18.31 `run --format json`, provider \
     zai-coding-plan, observed 2026-11-16 in fleet Builder/Doctor steps (#12395, #11286)";

/// SYNTHETIC, **not** a capture (#14933): the documented shape of a Google
/// Gemini API per-minute quota refusal as OpenCode 1.x relays it. The event
/// wrapper is the live-captured Z.ai shape above; the inner Google body is
/// transcribed from Google's documented `RESOURCE_EXHAUSTED` error model
/// (cloud.google.com/apis/design/errors), whose canonical message is
/// `Resource has been exhausted (e.g. check quota).` — deliberately NOT the
/// long `Quota exceeded for quota metric …` form, which would collide with
/// the pre-existing `quota exceeded` `Exhausted` needle (see the module
/// docs). No Google capture exists in this repo; replace this fixture, and
/// the honest-gap note, the day one lands.
pub const SYNTHETIC_GOOGLE_PER_MINUTE_EVENT: &str = r#"{"type":"error","timestamp":1795300000000,"sessionID":"ses_REDACTED","error":{"name":"APIError","data":{"message":"Resource has been exhausted (e.g. check quota).","statusCode":429,"isRetryable":true,"responseBody":"{\"error\":{\"code\":429,\"message\":\"Resource has been exhausted (e.g. check quota).\",\"status\":\"RESOURCE_EXHAUSTED\"}}","metadata":{"url":"https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash:generateContent"}}}}"#;

/// SYNTHETIC, **not** a capture (#14933): a project whose monthly spend cap
/// is spent. Same wrapper and same disclosure as
/// [`SYNTHETIC_GOOGLE_PER_MINUTE_EVENT`]; the message text is the
/// distinguishing part the `Exhausted` needle reads (`spend cap`), because a
/// spend-cap refusal is also a `429 RESOURCE_EXHAUSTED` and must not take the
/// 60 s rate-limit path the bare status gives it — that is the defect #14933
/// was filed over.
pub const SYNTHETIC_GOOGLE_SPEND_CAP_EVENT: &str = r#"{"type":"error","timestamp":1795300002000,"sessionID":"ses_REDACTED","error":{"name":"APIError","data":{"message":"Monthly spend cap reached for this project.","statusCode":429,"isRetryable":false,"responseBody":"{\"error\":{\"code\":429,\"message\":\"Monthly spend cap reached for this project.\",\"status\":\"RESOURCE_EXHAUSTED\"}}","metadata":{"url":"https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash:generateContent"}}}}"#;

/// SYNTHETIC, **not** a capture (#14933): an empty prepay balance, answered
/// `402 Payment Required`. Same wrapper and disclosure as
/// [`SYNTHETIC_GOOGLE_PER_MINUTE_EVENT`]. `402` arrives as `data.statusCode`
/// in the wrapper (not the structural `error.status`), which
/// `classify_error_event` reads for `402` since #15984; the `prepay
/// balance` needle stays for the shape relayed as prose.
pub const SYNTHETIC_GOOGLE_PREPAY_EVENT: &str = r#"{"type":"error","timestamp":1795300003000,"sessionID":"ses_REDACTED","error":{"name":"APIError","data":{"message":"Prepay balance is 0. Please top up your account.","statusCode":402,"isRetryable":false,"responseBody":"{\"error\":{\"code\":402,\"message\":\"Prepay balance is 0. Please top up your account.\",\"status\":\"PAYMENT_REQUIRED\"}}","metadata":{"url":"https://generativelanguage.googleapis.com/v1beta/models/gemini-3.5-flash:generateContent"}}}}"#;

/// The distinguishing text of a monthly spend-cap refusal (#14933): the one
/// `Exhausted` row whose cooldown `super::reset::resolve_cooldown` resolves
/// to the next UTC month start. Kept a named const (not an inline literal in
/// [`PATTERNS`]) so the row and [`is_monthly_spend_cap`] cannot drift apart —
/// a test pins that.
pub const GOOGLE_SPEND_CAP_NEEDLE: &str = "spend cap";

/// `true` when `text` carries the monthly spend-cap refusal's distinguishing
/// text ([`GOOGLE_SPEND_CAP_NEEDLE`] — the same needle the `Exhausted` row
/// uses). `super::reset::resolve_cooldown` keys the next-UTC-month-start
/// horizon on this predicate, and nothing else may.
#[must_use]
pub fn is_monthly_spend_cap(text: &str) -> bool {
    text.to_ascii_lowercase().contains(GOOGLE_SPEND_CAP_NEEDLE)
}

/// The distinguishing text of a Z.ai weekly/monthly refusal (code `1310`,
/// #15572): a long-horizon allowance that belongs to the **account**, not to
/// the model class of the launch that happened to hit it. Kept a named const
/// (not an inline literal in [`PATTERNS`]) so the row and
/// [`exhaustion_is_account_wide`] cannot drift apart — a test pins that.
pub const WEEKLY_MONTHLY_EXHAUSTION_NEEDLE: &str = "weekly/monthly limit exhausted";

/// `true` when `provider_text` carries a weekly/monthly exhaustion refusal
/// ([`WEEKLY_MONTHLY_EXHAUSTION_NEEDLE`]), i.e. the whole account is out until
/// its reset whatever model it is asked for. The 5-hour refusal
/// (`usage limit reached for`) is deliberately **not** matched: it keeps the
/// launch's class scope.
#[must_use]
pub fn exhaustion_is_account_wide(provider_text: &str) -> bool {
    provider_text
        .to_ascii_lowercase()
        .contains(WEEKLY_MONTHLY_EXHAUSTION_NEEDLE)
}

/// The model class a bad mark for `classification` should be scoped to
/// (#15572): `None` (account-wide) for an `Exhausted` weekly/monthly refusal,
/// else the launch's own `launch_class`, unchanged.
///
/// Both mark writers — the egress proxy and the launch-log ingest — decide
/// scope through this one function so they cannot disagree. `None` is already
/// honoured by selection (`bad_marks`: an account-wide mark covers every
/// class), so no select-side change is needed.
#[must_use]
pub fn mark_scope_class<'a>(
    classification: Classification,
    provider_text: &str,
    launch_class: Option<&'a str>,
) -> Option<&'a str> {
    if classification == Classification::Exhausted && exhaustion_is_account_wide(provider_text) {
        None
    } else {
        launch_class
    }
}

/// The whole pattern table, grouped for readability only — precedence is
/// decided by [`classify`], not by position (see its docs).
pub const PATTERNS: &[Pattern] = &[
    // ---- Credential / configuration faults (never bad-marked) ----
    Pattern {
        // The `error.type` of the captured OpenCode event above. Matched as
        // text too, not only structurally, so a run whose event stream is
        // wrapped in adapter prose still classifies.
        needle: "provider.auth",
        classification: Classification::CredentialFailure,
        provenance: Provenance::LiveCapture(OPENCODE_2_0_10),
    },
    Pattern {
        needle: "provider request failed with http 401",
        classification: Classification::CredentialFailure,
        provenance: Provenance::LiveCapture(OPENCODE_2_0_10),
    },
    Pattern {
        needle: "invalid api key",
        classification: Classification::CredentialFailure,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "invalid_api_key",
        classification: Classification::CredentialFailure,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "authentication_error",
        classification: Classification::CredentialFailure,
        provenance: Provenance::DocumentedShape,
    },
    // Kimi Code CLI 2.0.2's own no-credential shape (#8563) — see
    // `CAPTURED_KIMI_NO_MODEL_CONFIGURED`. Two needles from the one capture,
    // so either half of the sentence still classifies if an adapter wraps or
    // truncates the line.
    Pattern {
        needle: "no model configured",
        classification: Classification::CredentialFailure,
        provenance: Provenance::LiveCapture(KIMI_2_0_2_NO_CREDENTIAL),
    },
    Pattern {
        needle: "use /login to sign in",
        classification: Classification::CredentialFailure,
        provenance: Provenance::LiveCapture(KIMI_2_0_2_NO_CREDENTIAL),
    },
    // ---- Allowance exhausted ----
    Pattern {
        needle: "insufficient balance",
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "insufficient_quota",
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "quota exceeded",
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "coding plan quota",
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        // Zhipu API's documented error code for an exhausted balance/allowance.
        needle: "\"code\":\"1113\"",
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    // Z.ai coding plan, live (#12395). Both name their own reset instant,
    // which `super::reset` reads; neither says "rate limit", so before these
    // rows they fell through to the bare 429 and a 60 s cooldown.
    Pattern {
        needle: WEEKLY_MONTHLY_EXHAUSTION_NEEDLE,
        classification: Classification::Exhausted,
        provenance: Provenance::LiveCapture(OPENCODE_1_18_31_ZAI),
    },
    Pattern {
        needle: "usage limit reached for",
        classification: Classification::Exhausted,
        provenance: Provenance::LiveCapture(OPENCODE_1_18_31_ZAI),
    },
    // Google Gemini API (#14933): documented shapes, no capture yet — the
    // SYNTHETIC_GOOGLE_* fixtures say so and the module docs record the gap.
    // The per-minute 429 needs no row: the bare-429 fallback already reads it
    // as RateLimited (a test pins that, and that the Exhausted needles do NOT
    // match it). The spend-cap row is the one whose cooldown resolves to the
    // next UTC month start (`super::reset`).
    Pattern {
        needle: GOOGLE_SPEND_CAP_NEEDLE,
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "prepay balance",
        classification: Classification::Exhausted,
        provenance: Provenance::DocumentedShape,
    },
    // ---- Rate / concurrency ceiling ----
    Pattern {
        // Z.ai's transient request ceiling, live (#12395). The generic
        // `rate limit` row below matches it too; this row carries the
        // capture's provenance.
        needle: "rate limit reached for requests",
        classification: Classification::RateLimited,
        provenance: Provenance::LiveCapture(OPENCODE_1_18_31_ZAI),
    },
    Pattern {
        needle: "rate limit",
        classification: Classification::RateLimited,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "rate_limit",
        classification: Classification::RateLimited,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "too many requests",
        classification: Classification::RateLimited,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        needle: "concurrency limit",
        classification: Classification::RateLimited,
        provenance: Provenance::DocumentedShape,
    },
    Pattern {
        // Kimi Code CLI 2.0.2's own error-code prefix for a provider rate
        // limit, surfaced only after its in-process retry ladder gives up
        // (#8563) — see `CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED`. The generic
        // `rate_limit` row above already matches this text too; this entry
        // exists so the row's own provenance can honestly say `LiveCapture`
        // rather than borrowing another pattern's `DocumentedShape` one.
        needle: "provider.rate_limit",
        classification: Classification::RateLimited,
        provenance: Provenance::LiveCapture(KIMI_2_0_2_RATE_LIMIT),
    },
];

/// Words that make a nearby HTTP status number a status rather than a line
/// number, a token count (`14290 tokens`) or a port. A bare `"429"` substring
/// matched all of those.
const STATUS_CONTEXT: &[&str] = &["http", "status", "code", "error"];

/// `true` when `lowered` holds `status` as a standalone number — not part of a
/// longer word or number such as `14290`, `1.429` or `429,000` — with one of
/// [`STATUS_CONTEXT`] shortly before it on the same line.
fn mentions_http_status(lowered: &str, status: &str) -> bool {
    let bytes = lowered.as_bytes();
    let byte = |i: Option<usize>| i.and_then(|i| bytes.get(i)).copied();
    let digit = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_digit());
    let separator = |b: Option<u8>| matches!(b, Some(b'.' | b','));
    lowered.match_indices(status).any(|(at, _)| {
        let (prev, prev2) = (byte(at.checked_sub(1)), byte(at.checked_sub(2)));
        let (next, next2) = (byte(Some(at + status.len())), byte(Some(at + status.len() + 1)));
        let joined_before =
            prev.is_some_and(|b| b.is_ascii_alphanumeric()) || (separator(prev) && digit(prev2));
        let joined_after =
            next.is_some_and(|b| b.is_ascii_alphanumeric()) || (separator(next) && digit(next2));
        // `get`, not slicing at a computed offset: `at - 24` need not be a
        // char boundary in non-ASCII harness output.
        let window = (at.saturating_sub(24)..=at)
            .find_map(|start| lowered.get(start..at))
            .unwrap_or("");
        let same_line = window.rsplit('\n').next().unwrap_or("");
        !joined_before
            && !joined_after
            && STATUS_CONTEXT.iter().any(|word| same_line.contains(word))
    })
}

/// Read a native harness error **event** rather than prose: any line that
/// parses as a JSON object with `"type":"error"` is inspected for its
/// `error.type` / `error.status`, the shape of
/// [`CAPTURED_OPENCODE_AUTH_EVENT`] — and, for `402` only, for the
/// `error.data.statusCode` OpenCode's Google wrapper reports the status as
/// instead (#15984).
///
/// Deliberately narrow on status codes: `401` is a credential fault, `402`
/// (payment required) and `429` are allowance/rate signals, and **everything
/// else — `403` included — is left unclassified**. A `403` is "forbidden" on
/// some providers and "quota gone" on others; guessing would either strand a
/// real exhaustion or bad-mark a healthy account, so an unrecognised status
/// falls through to the text patterns like any other prose. The nested
/// lookup stays `402`-only for the same reason: a nested `429` is also how
/// the Z.ai weekly/5-hour refusals arrive, and the prose table — not this
/// pass, which runs first — is what reads them as `Exhausted`.
fn classify_error_event(text: &str) -> Option<Classification> {
    let mut seen: Option<Classification> = None;
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("error") {
            continue;
        }
        let error = event.get("error").unwrap_or(&Value::Null);
        let kind = error.get("type").and_then(Value::as_str).unwrap_or("");
        let status = error.get("status").and_then(Value::as_i64);
        let payment_required = status == Some(402)
            || error
                .get("data")
                .and_then(|data| data.get("statusCode"))
                .and_then(Value::as_i64)
                == Some(402);
        let found = if kind.starts_with("provider.auth") || status == Some(401) {
            Some(Classification::CredentialFailure)
        } else if payment_required {
            Some(Classification::Exhausted)
        } else if status == Some(429) {
            Some(Classification::RateLimited)
        } else {
            None
        };
        // A credential failure anywhere in the region wins outright — see
        // `classify`'s precedence note.
        match found {
            Some(Classification::CredentialFailure) => {
                return Some(Classification::CredentialFailure)
            }
            Some(other) => seen = seen.or(Some(other)),
            None => {}
        }
    }
    seen
}

/// Best-effort classification of a harness's combined stdout+stderr. Returns
/// `None` when nothing recognisable matched — the ordinary "this failure is
/// something else entirely" case, which must never be treated as exhaustion.
///
/// # Precedence, and why it leans away from bad-marking
///
/// Structured error **events** are read first (they are the harness's own
/// machine-readable statement of what went wrong; prose may merely quote a
/// retry banner), then the text table. Within both,
/// [`Classification::CredentialFailure`] outranks `Exhausted`/`RateLimited`,
/// so output carrying both signals produces **no bad mark**. That asymmetry is
/// deliberate: the cost of missing an exhaustion mark is one wasted retry that
/// the round-robin ladder spreads over the other accounts, while the cost of a
/// wrong exhaustion mark is a healthy account removed from the pool for hours
/// because of a launch-configuration bug (#8438's `--standalone` shape).
///
/// `_exit_code` is accepted but not consulted: a process exit status is 0-255,
/// so an HTTP status can never arrive through it (an earlier `== 429` check was
/// unreachable). The parameter stays so a future harness-specific exit code can
/// be keyed on without changing every caller.
#[must_use]
pub fn classify(output: &str, _exit_code: i32) -> Option<Classification> {
    if let Some(from_event) = classify_error_event(output) {
        return Some(from_event);
    }
    let lowered = output.to_ascii_lowercase();
    let matched = |wanted: Classification| {
        PATTERNS
            .iter()
            .any(|p| p.classification == wanted && lowered.contains(p.needle))
    };
    if matched(Classification::CredentialFailure) || mentions_http_status(&lowered, "401") {
        return Some(Classification::CredentialFailure);
    }
    if matched(Classification::Exhausted) {
        return Some(Classification::Exhausted);
    }
    if matched(Classification::RateLimited) || mentions_http_status(&lowered, "429") {
        return Some(Classification::RateLimited);
    }
    None
}

/// `true` when `line` is one of the harness's **transcript** events — a JSON
/// object carrying a string `type` that is not `"error"`.
///
/// This is the same definition of "the harness's own error event"
/// [`classify_error_event`] already applies (`type == "error"`, exactly), read
/// the other way round: everything else in the event stream is the *model's*
/// output — assistant text, reasoning, tool calls and their results — not the
/// provider's. `tool_result`-shaped events are deliberately on the transcript
/// side of that line: a tool's output (an agent running `gh`, say) is the
/// agent's doing, not the API key's provider speaking.
///
/// Non-JSON prose and JSON objects with **no** `type` (a raw provider error
/// body echoed into the log, `{"error":{"code":"1113",…}}`) are not transcript
/// events and stay readable.
fn is_transcript_event(line: &str) -> bool {
    matches!(event_kind(line), Some(EventKind::ModelOutput | EventKind::Metadata))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventKind {
    Error,
    ModelOutput,
    Metadata,
}

pub(super) fn is_model_output(line: &str) -> bool {
    event_kind(line) == Some(EventKind::ModelOutput)
}

pub(super) fn event_kind(line: &str) -> Option<EventKind> {
    let line = line.trim();
    if !line.starts_with('{') {
        // An explicit stderr error supersedes an earlier 429 even if the
        // pool classifier has no category for the new failure.
        let (prefix, _) = line.split_once(':')?;
        return prefix
            .eq_ignore_ascii_case("error")
            .then_some(EventKind::Error);
    }
    json_event_kind(&serde_json::from_str::<Value>(line).ok()?)
}

/// Which native events can end a run, show the model recovered, or only
/// describe lifecycle activity. Shared by pool feedback and runtime spans.
pub(crate) fn json_event_kind(event: &Value) -> Option<EventKind> {
    match event.get("type").and_then(Value::as_str) {
        Some("error") => Some(EventKind::Error),
        Some(
            "text" | "reasoning" | "tool_use" | "tool-use" | "tool_call" | "tool-call"
            | "tool_result" | "tool-result" | "step_finish" | "step-finish",
        ) => Some(EventKind::ModelOutput),
        Some(_) => Some(EventKind::Metadata),
        None if matches!(event.get("error"), Some(Value::Object(_) | Value::String(_))) => {
            Some(EventKind::Error)
        }
        None => None,
    }
}

/// #8699: the egress proxy's own per-launch usage line carries provider
/// rate-limit header names and values verbatim; it is Loom's telemetry, not
/// the provider's error output, and must never be read as an exhaustion
/// signal on its own.
fn is_usage_marker_line(line: &str) -> bool {
    line.trim_start()
        .starts_with(crate::worker_spawn::egress_proxy::registry::USAGE_MARKER_PREFIX)
}

/// `region` with the harness's transcript events removed — see
/// [`is_transcript_event`]. Cheap and line-oriented, the same shape every
/// other reader of a retained log in this tree uses.
fn without_transcript(region: &str) -> String {
    region
        .lines()
        .filter(|line| !is_transcript_event(line) && !is_usage_marker_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether the launch **ended on** a rate limit it never recovered from
/// (#16599). `output` is the text after the selected `# LOOM_LAUNCH` record,
/// read **in order**.
///
/// [`classify`] over the joined provider lines ([`provider_lines`]) can say a
/// 429 occurred, not whether it killed the run: OpenCode retries a retryable
/// refusal in process, so a banner the harness recovered from and one it died
/// on read the same once the lines are joined. Here the last word wins:
///
/// * a provider line that classifies [`Classification::RateLimited`] — a
///   structured `error` event, a raw error body, the harness's own prose —
///   makes the rate limit the candidate;
/// * OpenCode text, reasoning, tool and completed-step events show that the model resumed.
///   Their payloads may quote any error and are never classified (#8521).
///   Lifecycle metadata such as `step_start` alone leaves the candidate intact;
/// * a later explicit failure (error event, raw error body or harness stderr
///   error) supersedes the candidate. Ordinary log noise leaves it intact.
///
///
/// Consult it only for an OpenCode launch classified as `RateLimited`. The
/// in-run watcher (`super::live_watch`) does not use this — a live 429 is
/// routinely followed by success, which is why it marks `Exhausted` only.
/// Pure.
#[must_use]
pub fn rate_limit_is_terminal(output: &str) -> bool {
    let mut candidate = false;
    for line in output.lines() {
        if is_usage_marker_line(line) {
            continue;
        }
        match event_kind(line) {
            Some(EventKind::ModelOutput) => candidate = false,
            Some(EventKind::Metadata) => {}
            Some(EventKind::Error) => {
                candidate = classify(line, 1) == Some(Classification::RateLimited)
            }
            None => {
                if let Some(class) = classify(line, 1) {
                    candidate = class == Classification::RateLimited;
                }
            }
        }
    }
    candidate
}

/// The lines of `region` the provider or harness wrote — the exact text
/// [`classify_launch_region`]'s prose table sees. Public so the reset-horizon
/// parser ([`super::reset`], #11286) reads the same filtered text and an agent
/// quoting a date can never *extend* a hold either.
#[must_use]
pub fn provider_lines(region: &str) -> String {
    without_transcript(region)
}

/// Classify a launch's provider lines (#16599) without letting a structured
/// 429 mask a stronger cause in the same launch, in either order.
///
/// [`classify`] returns on a recognised structured event before it looks at
/// the prose table, so `1310` + a later `error.status=429` reads
/// `RateLimited`, and a prose 401 + a structured 429 does too. Here each line
/// is classified on its own and the strongest wins:
/// `CredentialFailure` > `Exhausted` > `RateLimited` — the same precedence
/// [`classify`] applies within a single text. Whole-text [`classify`] still
/// contributes, for a signal that spans lines.
#[must_use]
pub fn classify_provider_lines(text: &str, exit_code: i32) -> Option<Classification> {
    let rank = |c: Classification| match c {
        Classification::RateLimited => 1,
        Classification::Exhausted => 2,
        Classification::CredentialFailure => 3,
    };
    std::iter::once(classify(text, exit_code))
        .chain(text.lines().map(|line| classify(line, exit_code)))
        .flatten()
        .max_by_key(|c| rank(*c))
}

/// [`classify`] for the **automatic** path: a region of a retained launch log,
/// which is a whole run's transcript rather than a provider's error output.
///
/// # Why this is not just [`classify`] (#8521)
///
/// `classify` assumes its input is the provider's/harness's own words — true
/// when an operator hands it captured error output. A retained launch log
/// also contains the **agent's entire transcript**. Both native harnesses run in a
/// JSON event mode — `pi --print --mode json`, `opencode run --format json`
/// (`super::super::worker_spawn::harness`) — so the model's prose arrives
/// inside event payloads that the substring table happily matched, because it
/// never re-parsed them.
///
/// The exhaustion needles are ordinary English an agent in this repo emits
/// routinely: `judge.md`'s own GraphQL rate-limit signature table holds
/// `quota exceeded`, `rate limit` and `too many requests` verbatim. Any failed
/// run that merely *quoted* it therefore satisfied a match and could bad-mark
/// a healthy account for 6h — the exact inversion of this subsystem's stated
/// lean ("under-marking self-corrects … over-marking idles an allowance that
/// was never exhausted").
///
/// So the prose table is shown only the lines the *provider or harness* wrote:
/// structured `{"type":"error",…}` events (read structurally first, as
/// before), raw provider error bodies, and the adapter's/CLI's own non-JSON
/// stderr prose. Nothing else changes — precedence, the pattern table and the
/// HTTP-status guards are `classify`'s, unmodified.
#[must_use]
pub fn classify_launch_region(region: &str, exit_code: i32) -> Option<Classification> {
    // `classify_error_event` ignores every non-`error` event, so running the
    // whole ladder over the filtered text is equivalent for the structured
    // pass and narrowed for the prose pass — which is the entire change.
    classify(&without_transcript(region), exit_code)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// #8699: the egress proxy's per-launch usage line names rate-limit
    /// headers verbatim; the automatic path must not read it as the
    /// provider's own rate-limit error and bad-mark a healthy account.
    #[test]
    fn the_egress_usage_marker_line_is_never_an_exhaustion_signal() {
        let usage_line = "# LOOM_EGRESS_USAGE launch=abc provider=anthropic account=alpha \
                          request_bytes=13 response_bytes=11 bad_marked=false \
                          x-ratelimit-error-kind=rate_limit retry-after=30";
        // Sanity: the same text, read raw, WOULD classify — so the filter is
        // what keeps it out, not an accident of the wording.
        assert_eq!(classify(usage_line, 1), Some(Classification::RateLimited));
        let region = format!("# LOOM_LAUNCH {{\"schema\":1}}\n{usage_line}\n");
        assert_eq!(classify_launch_region(&region, 1), None);
    }

    #[test]
    fn recognises_the_documented_exhaustion_and_rate_limit_shapes() {
        assert_eq!(
            classify("Error: insufficient balance for this account", 1),
            Some(Classification::Exhausted)
        );
        assert_eq!(
            classify("{\"error\":{\"code\":\"1113\",\"message\":\"...\"}}", 1),
            Some(Classification::Exhausted)
        );
        assert_eq!(classify("HTTP 429 Too Many Requests", 1), Some(Classification::RateLimited));
        assert_eq!(classify("connection reset by peer", 1), None);
    }

    /// #8424 items 2/5: the one real captured string, asserted verbatim. The
    /// constant is what the table's `LiveCapture` rows cite, so this test is
    /// what keeps that citation true.
    #[test]
    fn the_real_captured_opencode_auth_event_classifies_as_a_credential_failure() {
        assert_eq!(
            CAPTURED_OPENCODE_AUTH_EVENT,
            r#"{"type":"error","error":{"type":"provider.auth","message":"Provider request failed with HTTP 401","status":401}}"#
        );
        assert_eq!(
            classify(CAPTURED_OPENCODE_AUTH_EVENT, 1),
            Some(Classification::CredentialFailure)
        );
        // Interleaved in a real `--log` file, among Loom's own marker lines.
        let log = format!(
            "# LOOM_LAUNCH {{\"schema\":1}}\n# LOOM_CLI_START runtime=opencode\n{CAPTURED_OPENCODE_AUTH_EVENT}\n"
        );
        assert_eq!(classify(&log, 1), Some(Classification::CredentialFailure));
    }

    /// #8424 item 5's core requirement: an auth failure carries no exhaustion
    /// reset horizon, and cannot become a bad mark.
    #[test]
    fn a_credential_failure_has_no_reset_horizon_and_never_bad_marks() {
        assert_eq!(Classification::CredentialFailure.default_cooldown_secs(), None);
        assert!(!Classification::CredentialFailure.marks_bad());
        for markable in [Classification::Exhausted, Classification::RateLimited] {
            assert!(
                markable
                    .default_cooldown_secs()
                    .is_some_and(|secs| secs > 0),
                "{markable:?}"
            );
            assert!(markable.marks_bad(), "{markable:?}");
        }
    }

    /// A launch-configuration bug (#8438's missing `--standalone`) emits a 401
    /// from a perfectly good key. Even alongside quota-ish prose, the verdict
    /// must stay "credential failure" so the account is not bad-marked.
    #[test]
    fn a_credential_failure_outranks_an_exhaustion_signal_in_the_same_output() {
        let mixed = format!("Error: insufficient balance\n{CAPTURED_OPENCODE_AUTH_EVENT}\n");
        assert_eq!(classify(&mixed, 1), Some(Classification::CredentialFailure));
        let mixed_text = "provider.auth failed; rate limit also mentioned";
        assert_eq!(classify(mixed_text, 1), Some(Classification::CredentialFailure));
    }

    /// #8563: both real Kimi Code CLI 2.0.2 captures classify correctly, and
    /// — the point of the whole exercise — exit code carries no signal: both
    /// captures were observed at exit `1`, exactly like a healthy exit-0 run
    /// exits `0`, and the vendor never emits the `75` #8563 was filed
    /// expecting (see the module docs' "corrected premise" section).
    #[test]
    fn the_real_captured_kimi_events_classify_and_exit_code_is_not_the_signal() {
        assert_eq!(
            classify(CAPTURED_KIMI_NO_MODEL_CONFIGURED, 1),
            Some(Classification::CredentialFailure)
        );
        assert_eq!(
            classify(CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED, 1),
            Some(Classification::RateLimited)
        );
        // Interleaved in a real retained log, among Loom's own marker lines.
        let log = format!(
            "# LOOM_LAUNCH {{\"schema\":1}}\n# LOOM_CLI_START runtime=kimi\n\
             {CAPTURED_KIMI_NO_MODEL_CONFIGURED}\n"
        );
        assert_eq!(classify(&log, 1), Some(Classification::CredentialFailure));
        // Neither capture depends on the exit code the harness happened to
        // return: 75, which #8563 assumed existed, never occurs on the
        // pinned 2.0.2 binary (bundle exit sites are 0, 1, 2, 129, 143).
        assert_eq!(
            classify(CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED, 75),
            Some(Classification::RateLimited)
        );
    }

    /// #8563's own scope: "exit 1 must be split by output into
    /// `CredentialFailure` ... vs exhaustion". Kimi returns plain `1` for
    /// both, so the split has to come entirely from the two needles above —
    /// this pins that a credential failure still outranks a rate-limit signal
    /// even though both are real Kimi output, not a fabricated mix.
    #[test]
    fn a_kimi_credential_failure_outranks_a_kimi_rate_limit_signal_at_the_same_exit_code() {
        let mixed =
            format!("{CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED}\n{CAPTURED_KIMI_NO_MODEL_CONFIGURED}\n");
        assert_eq!(classify(&mixed, 1), Some(Classification::CredentialFailure));
    }

    #[test]
    fn structured_error_events_are_read_before_prose() {
        assert_eq!(
            classify(r#"{"type":"error","error":{"type":"provider.http","status":402}}"#, 1),
            Some(Classification::Exhausted)
        );
        assert_eq!(
            classify(r#"{"type":"error","error":{"type":"provider.http","status":429}}"#, 1),
            Some(Classification::RateLimited)
        );
        // 403 is deliberately NOT classified — see `classify_error_event`.
        assert_eq!(
            classify(r#"{"type":"error","error":{"type":"provider.http","status":403}}"#, 1),
            None
        );
        // A non-error event, and a non-JSON line, are both ignored.
        assert_eq!(classify(r#"{"type":"step_finish","tool":"loom_read"}"#, 1), None);
        assert_eq!(classify("{not json at all", 1), None);
    }

    /// Judge nit (#8428): a bare `"429"` substring matched any output that
    /// merely contained those digits. The same guard now covers `401`.
    #[test]
    fn a_429_counts_only_as_an_http_status() {
        for rate_limited in [
            "HTTP 429",
            "request failed with status code 429",
            "{\"error\":{\"code\":429}}",
            "Error: 429",
            "the provider answered with status 429.",
            "upstream returned HTTP/1.1 429\nretrying",
        ] {
            assert_eq!(
                classify(rate_limited, 1),
                Some(Classification::RateLimited),
                "{rate_limited:?}"
            );
        }
        for unrelated in [
            "panicked at src/main.rs:429:13",
            "used 14290 tokens",
            "error: listening on port 4290",
            "wrote 429 lines",
            "status ok\n429 files changed",
            "error code 1429",
            "error: latency 1.429s",
            "error: 429,000 rows",
            "ünïcödé ünïcödé ünïcödé 429",
        ] {
            assert_eq!(classify(unrelated, 1), None, "{unrelated:?}");
        }
    }

    #[test]
    fn a_401_counts_only_as_an_http_status() {
        for credential in [
            "HTTP 401",
            "error: status 401",
            "upstream returned HTTP/1.1 401",
        ] {
            assert_eq!(
                classify(credential, 1),
                Some(Classification::CredentialFailure),
                "{credential:?}"
            );
        }
        for unrelated in [
            "panicked at src/main.rs:401:2",
            "used 4010 tokens",
            "wrote 401 lines",
        ] {
            assert_eq!(classify(unrelated, 1), None, "{unrelated:?}");
        }
    }

    #[test]
    fn is_case_insensitive_and_never_panics_on_empty_output() {
        assert_eq!(classify("", 0), None);
        assert_eq!(classify("INSUFFICIENT BALANCE", 1), Some(Classification::Exhausted));
        assert_eq!(classify("PROVIDER.AUTH", 1), Some(Classification::CredentialFailure));
    }

    /// The table's own hygiene: every needle is lowercase (it is matched
    /// against lowercased output, so an upper-case needle would be dead), and
    /// the provenance labelling stays honest — at least one row is a real
    /// capture, every row *claiming* one is present in it, and the exhaustion
    /// rows are still the documented-shape gap #8424 item 2 records.
    #[test]
    fn the_pattern_table_is_lowercase_and_honestly_labelled() {
        // Every capture any `LiveCapture` row may cite. A new capture is
        // added here, not by relaxing this check to skip it.
        let live_captures = [
            CAPTURED_OPENCODE_AUTH_EVENT,
            CAPTURED_KIMI_NO_MODEL_CONFIGURED,
            CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED,
            CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
            CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT,
            CAPTURED_ZAI_RATE_LIMIT_EVENT,
        ];
        for pattern in PATTERNS {
            assert_eq!(
                pattern.needle,
                pattern.needle.to_ascii_lowercase(),
                "needle {:?} would never match",
                pattern.needle
            );
            assert!(!pattern.needle.is_empty());
            if let Provenance::LiveCapture(citation) = pattern.provenance {
                assert!(
                    live_captures
                        .iter()
                        .any(|capture| capture.to_ascii_lowercase().contains(pattern.needle)),
                    "{:?} claims a live capture but does not appear in any of {live_captures:?}",
                    pattern.needle
                );
                assert!(
                    citation.contains("observed"),
                    "citation {citation:?} names no observation"
                );
            }
        }
        assert!(
            PATTERNS
                .iter()
                .any(|p| matches!(p.provenance, Provenance::LiveCapture(_))),
            "the table must hold at least one real capture"
        );
        // #12395: the exhaustion rows are no longer all inference. The two
        // Z.ai rows are live; the generic ones stay documented shapes.
        let live_exhaustion: Vec<&str> = PATTERNS
            .iter()
            .filter(|p| p.classification == Classification::Exhausted)
            .filter(|p| matches!(p.provenance, Provenance::LiveCapture(_)))
            .map(|p| p.needle)
            .collect();
        assert_eq!(live_exhaustion, ["weekly/monthly limit exhausted", "usage limit reached for"]);
    }

    /// #12395: the three refusals a Z.ai coding-plan seat gave the fleet on
    /// 2026-11-16. The weekly cap and the 5-hour window are exhaustion, not a
    /// 60 s rate limit: read as a rate limit, an exhausted seat was relaunched
    /// every minute until its window reset.
    #[test]
    fn the_real_captured_zai_limit_events_classify_as_exhaustion_not_rate_limit() {
        for exhausted in [
            CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
            CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT,
        ] {
            assert_eq!(classify(exhausted, 1), Some(Classification::Exhausted), "{exhausted}");
            // The automatic path reads a retained launch log, where the event
            // sits among Loom's markers and the agent's transcript.
            let log = format!(
                "# LOOM_LAUNCH {{\"schema\":1}}\n# LOOM_CLI_START runtime=opencode\n\
                 {{\"type\":\"text\",\"text\":\"working\"}}\n{exhausted}\n"
            );
            assert_eq!(classify_launch_region(&log, 1), Some(Classification::Exhausted));
        }
        assert_eq!(classify(CAPTURED_ZAI_RATE_LIMIT_EVENT, 1), Some(Classification::RateLimited));
        assert_eq!(
            classify_launch_region(CAPTURED_ZAI_RATE_LIMIT_EVENT, 1),
            Some(Classification::RateLimited)
        );
        // An agent that merely quotes the refusal does not mark a seat.
        assert_eq!(
            classify_launch_region(
                r#"{"type":"text","text":"Weekly/Monthly Limit Exhausted. Usage limit reached for 5 hour."}"#,
                1
            ),
            None
        );
    }

    /// #11286: the committed fixtures and the tested constants are the same
    /// bytes. Each fixture header claims its JSON lines are "byte-for-byte
    /// identical" to their `CAPTURED_ZAI_*` source; this test is what keeps
    /// that claim true, so neither side can drift from the other silently.
    #[test]
    fn the_committed_zai_capture_fixtures_are_the_tested_constants() {
        fn payloads(text: &str) -> Vec<&str> {
            text.lines()
                .filter(|line| !line.trim_start().starts_with('#'))
                .filter(|line| !line.trim().is_empty())
                .collect()
        }
        let fixture = |name: &str| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../docs/experiments")
                .join(name);
            std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        };
        // Observation order, as the fixture header states it.
        assert_eq!(
            payloads(&fixture("zai-exhaustion-capture-opencode-exhausted-2026-11-16.txt")),
            [
                CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT,
                CAPTURED_ZAI_WEEKLY_LIMIT_EVENT
            ],
        );
        assert_eq!(
            payloads(&fixture("zai-exhaustion-capture-opencode-rate-limited-2026-11-16.txt")),
            [CAPTURED_ZAI_RATE_LIMIT_EVENT],
        );
    }

    /// #14933: the three Google Gemini API shapes. All fixtures are SYNTHETIC
    /// (documented shapes — no Google capture exists yet), so no row claims
    /// `LiveCapture`.
    #[test]
    fn the_documented_google_shapes_classify_as_the_issue_requires() {
        // Per-minute 429: the bare-429 fallback already catches it, so no row
        // was added — and, the negative check the issue insists on, it is NOT
        // read as Exhausted: the existing `quota exceeded` /
        // `insufficient_quota` needles must not match a per-minute message.
        let per_minute = SYNTHETIC_GOOGLE_PER_MINUTE_EVENT.to_ascii_lowercase();
        assert!(!per_minute.contains("quota exceeded"), "{per_minute}");
        assert!(!per_minute.contains("insufficient_quota"), "{per_minute}");
        assert_eq!(
            classify(SYNTHETIC_GOOGLE_PER_MINUTE_EVENT, 1),
            Some(Classification::RateLimited)
        );
        // Spend cap: `Exhausted`, not the 60 s rate limit the bare 429 gave
        // it before this row existed — the defect #14933 was filed over.
        assert_eq!(classify(SYNTHETIC_GOOGLE_SPEND_CAP_EVENT, 1), Some(Classification::Exhausted));
        // Prepay balance 0 / HTTP 402: `Exhausted`.
        assert_eq!(classify(SYNTHETIC_GOOGLE_PREPAY_EVENT, 1), Some(Classification::Exhausted));
    }

    /// #14933: the same three shapes in a retained launch log, among Loom's
    /// own markers and the agent's transcript — and an agent that merely
    /// quotes the spend-cap wording does not mark a seat.
    #[test]
    fn the_documented_google_shapes_classify_in_a_launch_region() {
        for exhausted in [
            SYNTHETIC_GOOGLE_SPEND_CAP_EVENT,
            SYNTHETIC_GOOGLE_PREPAY_EVENT,
        ] {
            let log = format!(
                "# LOOM_LAUNCH {{\"schema\":1}}\n# LOOM_CLI_START runtime=opencode\n\
                 {{\"type\":\"text\",\"text\":\"working\"}}\n{exhausted}\n"
            );
            assert_eq!(classify_launch_region(&log, 1), Some(Classification::Exhausted));
        }
        let log = format!(
            "# LOOM_LAUNCH {{\"schema\":1}}\n# LOOM_CLI_START runtime=opencode\n\
             {{\"type\":\"text\",\"text\":\"working\"}}\n{SYNTHETIC_GOOGLE_PER_MINUTE_EVENT}\n"
        );
        assert_eq!(classify_launch_region(&log, 1), Some(Classification::RateLimited));
        assert_eq!(
            classify_launch_region(
                r#"{"type":"text","text":"the monthly spend cap resets soon"}"#,
                1
            ),
            None
        );
    }

    /// #15984: OpenCode's Google wrapper reports a spent balance as HTTP 402
    /// at `error.data.statusCode`, under whatever wording the provider used
    /// that day. Three Judge leases ended without a verdict because the
    /// structural reader looked only at `error.status` and the prose table
    /// had no needle for `Payment requires credits.`. The control is the
    /// issue's anonymised one; the classification is structural, not a needle.
    #[test]
    fn a_nested_402_in_an_error_event_classifies_as_exhausted_in_a_launch_region() {
        let control = r#"{"type":"error","error":{"name":"APIError","data":{"message":"Payment requires credits.","statusCode":402,"isRetryable":false}}}"#;
        assert_eq!(classify_launch_region(control, 1), Some(Classification::Exhausted));
        // The structural pass is what classifies it — not a prose needle.
        assert_eq!(classify_error_event(control), Some(Classification::Exhausted));
        // Among Loom's markers and the agent's transcript, like a retained log.
        let log = format!(
            "# LOOM_LAUNCH {{\"schema\":1}}\n# LOOM_CLI_START runtime=opencode\n\
             {{\"type\":\"text\",\"text\":\"working\"}}\n{control}\n"
        );
        assert_eq!(classify_launch_region(&log, 1), Some(Classification::Exhausted));
        // A nested 403 stays unclassified, exactly like an outer one.
        assert_eq!(
            classify_launch_region(
                r#"{"type":"error","error":{"name":"APIError","data":{"message":"Forbidden.","statusCode":403,"isRetryable":false}}}"#,
                1
            ),
            None
        );
        // The same `error` payload inside a transcript event — the agent's
        // output, not the provider's — marks nothing.
        assert_eq!(
            classify_launch_region(
                r#"{"type":"tool_result","output":"done","error":{"name":"APIError","data":{"message":"Payment requires credits.","statusCode":402,"isRetryable":false}}}"#,
                1
            ),
            None
        );
        assert_eq!(
            classify_launch_region(
                r#"{"type":"text","text":"the provider said \"statusCode\":402"}"#,
                1
            ),
            None
        );
        // A credential failure still outranks the nested 402, in either order.
        for region in [
            format!("{control}\n{CAPTURED_OPENCODE_AUTH_EVENT}\n"),
            format!("{CAPTURED_OPENCODE_AUTH_EVENT}\n{control}\n"),
        ] {
            assert_eq!(
                classify_launch_region(&region, 1),
                Some(Classification::CredentialFailure),
                "{region}"
            );
        }
    }

    /// #15984: the nested lookup is 402-only. A nested 429 is how the Z.ai
    /// weekly/5-hour refusals and the Google spend cap all arrive, and it is
    /// the prose table — not the bare status — that tells an exhausted seat
    /// from a transient rate limit; the structural pass must keep declining
    /// them, and keep keying 401 on the outer `error.status` alone.
    #[test]
    fn a_nested_429_or_401_is_left_to_the_prose_table() {
        for exhausted in [
            CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
            CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT,
            SYNTHETIC_GOOGLE_SPEND_CAP_EVENT,
        ] {
            assert_eq!(classify_error_event(exhausted), None, "{exhausted}");
            assert_eq!(
                classify_launch_region(exhausted, 1),
                Some(Classification::Exhausted),
                "{exhausted}"
            );
        }
        assert_eq!(
            classify_launch_region(CAPTURED_ZAI_RATE_LIMIT_EVENT, 1),
            Some(Classification::RateLimited)
        );
        assert_eq!(
            classify_error_event(r#"{"type":"error","error":{"data":{"statusCode":429}}}"#),
            None
        );
        assert_eq!(
            classify_error_event(r#"{"type":"error","error":{"data":{"statusCode":401}}}"#),
            None
        );
    }

    /// The spend-cap row and the month-start cooldown trigger
    /// (`is_monthly_spend_cap`) must stay the same text: if the row's needle
    /// drifted, a spend-cap refusal would classify `Exhausted` but keep the
    /// default 6 h horizon instead of the next month start.
    #[test]
    fn the_spend_cap_row_and_the_month_start_trigger_are_the_same_needle() {
        let row = PATTERNS
            .iter()
            .find(|p| p.needle == GOOGLE_SPEND_CAP_NEEDLE)
            .expect("the spend-cap Exhausted row must exist");
        assert_eq!(row.classification, Classification::Exhausted);
        assert!(is_monthly_spend_cap(SYNTHETIC_GOOGLE_SPEND_CAP_EVENT));
        assert!(!is_monthly_spend_cap(SYNTHETIC_GOOGLE_PER_MINUTE_EVENT));
        assert!(!is_monthly_spend_cap(SYNTHETIC_GOOGLE_PREPAY_EVENT));
        assert!(!is_monthly_spend_cap("Error: insufficient balance"));
    }

    /// #15572: a weekly/monthly refusal is account-wide and a 5-hour one is
    /// not; the row and the predicate share one needle, and
    /// [`mark_scope_class`] drops the class only for `Exhausted` + weekly.
    #[test]
    fn a_weekly_refusal_is_account_wide_and_a_five_hour_refusal_is_not() {
        let row = PATTERNS
            .iter()
            .find(|p| p.needle == WEEKLY_MONTHLY_EXHAUSTION_NEEDLE)
            .expect("the weekly/monthly Exhausted row must exist");
        assert_eq!(row.classification, Classification::Exhausted);

        assert!(exhaustion_is_account_wide(CAPTURED_ZAI_WEEKLY_LIMIT_EVENT));
        assert!(!exhaustion_is_account_wide(CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT));
        assert!(!exhaustion_is_account_wide(CAPTURED_ZAI_RATE_LIMIT_EVENT));
        assert!(!exhaustion_is_account_wide("Error: insufficient balance"));
        // Case-insensitive, like the classifier itself.
        assert!(exhaustion_is_account_wide("WEEKLY/MONTHLY LIMIT EXHAUSTED"));

        let class = Some("glm-5.3-flash");
        assert_eq!(
            mark_scope_class(Classification::Exhausted, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT, class),
            None
        );
        // Weekly text with no parsable reset is still account-wide.
        assert_eq!(
            mark_scope_class(Classification::Exhausted, "Weekly/Monthly Limit Exhausted.", class),
            None
        );
        // Everything else keeps the launch's class scope.
        assert_eq!(
            mark_scope_class(Classification::Exhausted, CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT, class),
            class
        );
        assert_eq!(
            mark_scope_class(Classification::RateLimited, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT, class),
            class
        );
        assert_eq!(
            mark_scope_class(Classification::Exhausted, "insufficient balance", class),
            class
        );
        assert_eq!(
            mark_scope_class(Classification::Exhausted, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT, None),
            None
        );
    }

    /// #8521: the automatic path's prose table must not read the model's own
    /// output. Every needle here is inside a non-`error` event — exactly the
    /// shape `opencode run --format json` / `pi --print --mode json` produce.
    #[test]
    fn the_launch_region_classifier_ignores_needles_in_the_agents_own_events() {
        for transcript in [
            r#"{"type":"text","text":"the table lists quota exceeded and rate limit"}"#,
            r#"{"type":"message","content":"HTTP 429 too many requests is the signature"}"#,
            r#"{"type":"reasoning","text":"insufficient balance would mean the plan ran dry"}"#,
            r#"{"type":"tool_result","output":"gh: API rate limit exceeded"}"#,
            r#"{"type":"step_finish","tool":"loom_read","text":"concurrency limit"}"#,
            // A whole plausible transcript, plus an unclassified 403.
            "{\"type\":\"text\",\"text\":\"quota exceeded\"}\n{\"type\":\"error\",\"error\":{\"type\":\"provider.http\",\"status\":403}}",
        ] {
            assert_eq!(classify_launch_region(transcript, 1), None, "{transcript:?}");
            // The un-narrowed classifier is what made this a false positive.
            assert!(classify(transcript, 1).is_some(), "{transcript:?}");
        }
    }

    /// The narrowing must not cost a true positive: the provider and the
    /// harness both still get heard, in every shape they speak in.
    #[test]
    fn the_launch_region_classifier_still_hears_the_provider_and_the_harness() {
        // Structured events — unchanged, read before any prose.
        assert_eq!(
            classify_launch_region(CAPTURED_OPENCODE_AUTH_EVENT, 1),
            Some(Classification::CredentialFailure)
        );
        assert_eq!(
            classify_launch_region(r#"{"type":"error","error":{"status":402}}"#, 1),
            Some(Classification::Exhausted)
        );
        assert_eq!(
            classify_launch_region(r#"{"type":"error","error":{"status":429}}"#, 1),
            Some(Classification::RateLimited)
        );
        // An error event's own prose, when its status is unrecognised.
        assert_eq!(
            classify_launch_region(
                r#"{"type":"error","error":{"message":"insufficient balance","status":400}}"#,
                1
            ),
            Some(Classification::Exhausted)
        );
        // Adapter/CLI stderr prose — never part of an event stream.
        assert_eq!(
            classify_launch_region("Error: insufficient balance for this account", 1),
            Some(Classification::Exhausted)
        );
        // A raw provider error body: JSON, but no `type`, so not a transcript
        // event.
        assert_eq!(
            classify_launch_region(r#"{"error":{"code":"1113","message":"…"}}"#, 1),
            Some(Classification::Exhausted)
        );
        // Interleaved in a real retained log, among Loom's own marker lines
        // and the agent's transcript: the provider's line is still found.
        let log = "==== loom-daemon dispatch: sweep_id=sweep-issue-8521-1 ====\n\
                   # LOOM_LAUNCH {\"schema\":1}\n\
                   # LOOM_CLI_START runtime=opencode\n\
                   {\"type\":\"text\",\"text\":\"working\"}\n\
                   Error: insufficient balance\n";
        assert_eq!(classify_launch_region(log, 1), Some(Classification::Exhausted));
        // A credential failure still outranks an exhaustion in the same region.
        assert_eq!(
            classify_launch_region(
                &format!("Error: insufficient balance\n{CAPTURED_OPENCODE_AUTH_EVENT}\n"),
                1
            ),
            Some(Classification::CredentialFailure)
        );
    }

    #[test]
    fn only_a_typed_non_error_json_object_counts_as_a_transcript_event() {
        for transcript in [
            r#"{"type":"text","text":"hi"}"#,
            r#"  {"type":"step_finish"}  "#,
            r#"{"type":"tool_use","tool":"loom_read"}"#,
        ] {
            assert!(is_transcript_event(transcript), "{transcript:?}");
        }
        for kept in [
            r#"{"type":"error","error":{"status":402}}"#,
            r#"{"error":{"code":"1113"}}"#, // no `type` at all
            r#"{"type":429}"#,              // `type` is not a string
            "Error: insufficient balance",  // not JSON
            "{not json at all",
            "",
            r#"["type","error"]"#, // not an object
        ] {
            assert!(!is_transcript_event(kept), "{kept:?}");
        }
    }

    #[test]
    fn default_cooldowns_are_ordered_rate_limit_shorter_than_exhaustion() {
        assert!(
            Classification::RateLimited.default_cooldown_secs()
                < Classification::Exhausted.default_cooldown_secs()
        );
    }

    /// #16599: the ordered read. The whole-region classification says only
    /// that a 429 occurred — every row below classifies `RateLimited` alike;
    /// whether it ended the launch is a question of what came last.
    #[test]
    fn a_rate_limit_is_terminal_only_when_nothing_recovered_after_it() {
        let step = [
            r#"{"type":"text","text":"Editing capture.rs"}"#,
            r#"{"type":"tool_use","tool":"loom_edit","input":{"path":"capture.rs"}}"#,
            r#"{"type":"tool_result","tool":"loom_edit","output":"ok"}"#,
            r#"{"type":"step_finish","tool":"loom_edit"}"#,
        ]
        .join("\n");
        let structured_429 = r#"{"type":"error","error":{"type":"provider.http","status":429}}"#;
        let unrelated = r#"{"type":"error","error":{"type":"provider.http","status":500}}"#;
        let banner = "Error: provider.rate_limit: 429 rate limit exceeded";
        let all = [
            &step,
            CAPTURED_ZAI_RATE_LIMIT_EVENT,
            structured_429,
            unrelated,
            banner,
        ]
        .join("\n");
        assert_eq!(classify(&all, 1), Some(Classification::RateLimited));

        // Terminal: the first provider response, or after useful work, and
        // with Loom's own trailing noise after it.
        for terminal in [
            format!("# LOOM_CLI_START runtime=opencode\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n"),
            format!("{step}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n"),
            format!("{step}\n{structured_429}\n"),
            format!("{step}\n{banner}\n"),
            format!(
                "{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n\n# LOOM_EGRESS_USAGE launch=x x-ratelimit-remaining=0\n"
            ),
            format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{structured_429}\n"),
            format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{{\"type\":\"step_start\"}}"),
            // Recovered once, then refused again and never recovered.
            format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{step}\n{structured_429}\n"),
        ] {
            assert!(rate_limit_is_terminal(&terminal), "{terminal}");
        }
        // Not terminal: a model step after the error (the harness recovered),
        // or a later error event that says something else went wrong.
        for recovered in [
            format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{step}"),
            format!("{structured_429}\n{step}\n{unrelated}"),
            format!("{structured_429}\n{}", r#"{"type":"step_finish","part":{"reason":"stop"}}"#),
            format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{unrelated}"),
            format!(
                "{structured_429}\nError: provider.auth: Provider request failed with HTTP 401"
            ),
            format!("{structured_429}\nError: connection reset by peer"),
            format!(
                "{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}",
                r#"{"error":{"status":500,"message":"Internal Server Error"}}"#
            ),
            // The 429 is the agent's, inside a tool result: never the cause.
            format!(
                "{}\n{step}",
                serde_json::json!({"type": "tool_result", "output": CAPTURED_ZAI_RATE_LIMIT_EVENT})
            ),
            step.clone(),
            String::new(),
        ] {
            assert!(!rate_limit_is_terminal(&recovered), "{recovered}");
        }
    }
}
