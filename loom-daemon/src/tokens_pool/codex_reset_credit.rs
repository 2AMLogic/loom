//! Spend one Codex rate-limit reset credit through `codex app-server`
//! (issue #16348).
//!
//! `loom.codex_session.reset_credits` (#15292) says an account *holds* an
//! unused reset; spending one was a hand step in the Codex TUI, once per
//! account, so a seat at its weekly limit with days left on the window sat
//! idle until someone did. This module makes the call the TUI makes and
//! nothing more: spending stays an explicit `accounts reset-credit consume`,
//! never automatic.
//!
//! # One attempt, never retried here
//!
//! An invocation sends the consume **at most once**. The request carries an
//! idempotency key the caller prints and keeps; a retry after a lost reply is
//! the caller's, with the same key, and the backend answers `alreadyRedeemed`
//! for a key that already completed a reset. Nothing here retries, because a
//! second request under a *new* key could spend a second credit.
//!
//! # Ownership (ADR-0017 Decision 1)
//!
//! The probe's rule ([`super::codex_probe`]), through its seam
//! (`codex_probe::run_program`): a session-managed profile is read
//! and consumed **only inside its session container**; with none running the
//! outcome is `session_unavailable` and nothing is attempted. There is no
//! host-direct fallback for a session-managed profile, because the container
//! is that account's single `auth.json` owner. A host-managed profile is
//! consumed host-directly with `CODEX_HOME=<profile>`.
//!
//! # Wire (codex-cli 0.171, verified by hand 2026-12-01; 0.172's generated
//! schema agrees)
//!
//! - `account/rateLimitResetCredit/consume` `{"idempotencyKey": <key>}` →
//!   `{"outcome": "reset" | "nothingToReset" | "noCredit" | "alreadyRedeemed"}`.
//!   `creditId` is never sent: the backend picks the next available credit.
//! - `-32601` on the method is an older CLI: `unsupported`, not a failed spend.
//! - The pre-read and the re-probe are the probe's own program
//!   ([`codex_probe::probe_script`]). Of its reset-credit detail rows the
//!   daemon keeps only `availableCount` and the earliest expiry (#16308); a
//!   credit's `id` is never read.
//!
//! # Refusal before spending
//!
//! Unless the caller forces it, the pre-read refuses, sending nothing, when
//! `availableCount` is `0`, when the CLI reports no count at all, or when the
//! weekly window is missing or not at its limit ([`EXHAUSTED_THRESHOLD`], the
//! line `accounts check` calls `exhausted`). A credit is not spent on a seat
//! that does not need it.
//!
//! Nothing secret is read or emitted: no credit id, token, email or raw reply
//! body — in the report, or in the one `loom.codex_session.reset_credit_consumes`
//! point an invocation emits (`account` and `outcome` only).

use std::path::Path;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::check::EXHAUSTED_THRESHOLD;
use super::codex_probe::{self, ProbeOutcome, ProbeTransport, SeatReading};
use crate::telemetry::ops::{MetricName, MetricPoint};

/// The app-server method that spends a credit.
pub const CONSUME_METHOD: &str = "account/rateLimitResetCredit/consume";

/// Longest idempotency key accepted from a caller, in characters.
pub const MAX_IDEMPOTENCY_KEY_CHARS: usize = 128;

/// The backend's answer to one consume request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeVerdict {
    /// A credit was consumed and the eligible windows were reset.
    Reset,
    /// No current rate-limit window is eligible for a reset.
    NothingToReset,
    /// The account holds no available credit.
    NoCredit,
    /// This idempotency key already completed a reset.
    AlreadyRedeemed,
}

impl ConsumeVerdict {
    /// The wire string for one `outcome` value, or `None` for a value this
    /// daemon does not know (a newer CLI's).
    #[must_use]
    pub fn from_wire(outcome: &str) -> Option<Self> {
        match outcome {
            "reset" => Some(Self::Reset),
            "nothingToReset" => Some(Self::NothingToReset),
            "noCredit" => Some(Self::NoCredit),
            "alreadyRedeemed" => Some(Self::AlreadyRedeemed),
            _ => None,
        }
    }

    /// What output and telemetry call the answer.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::NothingToReset => "nothing_to_reset",
            Self::NoCredit => "no_credit",
            Self::AlreadyRedeemed => "already_redeemed",
        }
    }
}

/// Why the pre-read refused to spend. Nothing was sent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    /// `availableCount` was `0`.
    NoCredit,
    /// The CLI reported no `rateLimitResetCredits` at all.
    CreditsUnreported,
    /// The reading carried no live weekly window.
    WeeklyUnknown,
    /// The weekly window's used fraction is below [`EXHAUSTED_THRESHOLD`].
    WeeklyNotAtLimit(f64),
}

impl Refusal {
    /// What output calls the reason.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::NoCredit => "no_credit",
            Self::CreditsUnreported => "credits_unreported",
            Self::WeeklyUnknown => "weekly_unknown",
            Self::WeeklyNotAtLimit(_) => "weekly_not_at_limit",
        }
    }

    fn explain(self) -> String {
        match self {
            Self::NoCredit => "the account holds no available reset credit".to_string(),
            Self::CreditsUnreported => "this Codex CLI reports no reset-credit count".to_string(),
            Self::WeeklyUnknown => "no weekly window in the pre-read".to_string(),
            Self::WeeklyNotAtLimit(used) => format!(
                "the weekly window is at {}% used, below the {}% a reset is for",
                percent(used),
                percent(EXHAUSTED_THRESHOLD)
            ),
        }
    }
}

/// What one invocation established. Secret-free by construction.
#[derive(Debug, Clone, PartialEq)]
pub enum ConsumeOutcome {
    /// The backend answered.
    Answered(ConsumeVerdict),
    /// The request went out and nothing established whether a credit was
    /// spent — `no_reply` (no answer within the bound), `error_reply`,
    /// `unrecognized_outcome`, `exec_failed`. A retry under the same key is
    /// safe and settles it.
    Unknown(&'static str),
    /// The CLI has no such method: an older CLI. Nothing was spent.
    Unsupported,
    /// The pre-read refused; nothing was sent.
    Refused(Refusal),
    /// Nothing reached the app-server: the pre-read, or the consume's own
    /// launch, ended in this probe outcome.
    NotAttempted(ProbeOutcome),
}

impl ConsumeOutcome {
    /// The one word output and telemetry call this outcome.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match self {
            Self::Answered(verdict) => verdict.token(),
            Self::Unknown(_) => "unknown",
            Self::Unsupported => "unsupported",
            Self::Refused(_) => "refused",
            Self::NotAttempted(outcome) => outcome.detail().unwrap_or("measured"),
        }
    }

    /// Only a backend-answered `reset` spent a credit.
    #[must_use]
    pub fn spent(&self) -> bool {
        matches!(self, Self::Answered(ConsumeVerdict::Reset))
    }

    /// Why the outcome is not a plain one, when it carries a reason.
    #[must_use]
    pub fn detail(&self) -> Option<&'static str> {
        match self {
            Self::Unknown(reason) => Some(reason),
            Self::Refused(refusal) => Some(refusal.token()),
            Self::Answered(_) | Self::Unsupported | Self::NotAttempted(_) => None,
        }
    }

    /// The rest of the text line after the outcome's word. `key` is the key
    /// the consume went out under, repeated wherever a retry needs it.
    #[must_use]
    pub fn explain(&self, key: &str) -> String {
        match self {
            Self::Answered(ConsumeVerdict::Reset) => {
                "a reset credit was spent and the eligible windows were reset".to_string()
            }
            Self::Answered(ConsumeVerdict::NothingToReset) => {
                "no current rate-limit window is eligible for a reset; nothing was spent"
                    .to_string()
            }
            Self::Answered(ConsumeVerdict::NoCredit) => {
                "the account holds no available reset credit; nothing was spent".to_string()
            }
            Self::Answered(ConsumeVerdict::AlreadyRedeemed) => {
                "this idempotency key already completed a reset; nothing more was spent \
                 (the reading below is after that reset)"
                    .to_string()
            }
            Self::Unknown(reason) => format!(
                "the consume was sent and no answer established the result ({reason}); \
                 retry with --idempotency-key {key}"
            ),
            Self::Unsupported => {
                format!("this Codex CLI has no `{CONSUME_METHOD}`; nothing was spent")
            }
            Self::Refused(refusal) => {
                format!("{}; nothing was sent (pass --force to attempt anyway)", refusal.explain())
            }
            Self::NotAttempted(_) => "nothing was attempted".to_string(),
        }
    }
}

/// The numbers one probe reading lends a report: no account payload, no
/// credit detail row, no raw reply text.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reading {
    /// `rateLimitResetCredits.availableCount`, when the CLI reports it.
    pub reset_credits: Option<u64>,
    /// The short (~5h) window's used fraction, when measured.
    pub five_hour_used_fraction: Option<f64>,
    /// The long (~weekly) window's used fraction, when measured.
    pub weekly_used_fraction: Option<f64>,
    /// When the weekly window rolls over, when it reports an instant.
    pub weekly_resets_at: Option<DateTime<Utc>>,
}

impl Reading {
    fn from_seat(seat: &SeatReading) -> Self {
        let ProbeOutcome::Measured(snapshot) = &seat.outcome else {
            return Self {
                reset_credits: seat.reset_credits,
                five_hour_used_fraction: None,
                weekly_used_fraction: None,
                weekly_resets_at: None,
            };
        };
        Self {
            reset_credits: seat.reset_credits,
            five_hour_used_fraction: snapshot.primary.map(|w| w.used_fraction),
            weekly_used_fraction: snapshot.secondary.map(|w| w.used_fraction),
            weekly_resets_at: snapshot.secondary.and_then(|w| w.resets_at),
        }
    }

    /// The text line: the weekly window first, since it is the one a reset is
    /// for.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = match (self.weekly_used_fraction, self.weekly_resets_at) {
            (Some(used), Some(resets_at)) => {
                format!("weekly {}% used (resets {})", percent(used), resets_at.to_rfc3339())
            }
            (Some(used), None) => format!("weekly {}% used", percent(used)),
            (None, _) => "weekly window not reported".to_string(),
        };
        if let Some(used) = self.five_hour_used_fraction {
            line.push_str(&format!(", 5h {}% used", percent(used)));
        }
        match self.reset_credits {
            Some(0) => line.push_str(", no reset credit available"),
            Some(1) => line.push_str(", 1 reset credit available"),
            Some(count) => line.push_str(&format!(", {count} reset credits available")),
            None => line.push_str(", reset-credit count not reported"),
        }
        line
    }
}

fn percent(fraction: f64) -> String {
    format!("{:.1}", fraction * 100.0)
}

/// Everything one invocation established.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsumeReport {
    pub outcome: ConsumeOutcome,
    /// The key the consume went out under — the one a retry must reuse.
    pub idempotency_key: String,
    /// `true` once the consume program was launched: the request reached, or
    /// may have reached, the app-server.
    pub sent: bool,
    /// The pre-read, when it measured.
    pub before: Option<Reading>,
    /// The re-probe after the consume went out, when it measured.
    pub after: Option<Reading>,
    /// Why the re-probe measured nothing, when it did not.
    pub after_error: Option<ProbeOutcome>,
    /// The host diagnostic for a [`ProbeOutcome`] that has one (a runtime
    /// that could not start, an exec that failed), for stderr.
    pub diagnostic: Option<String>,
}

impl ConsumeReport {
    fn not_sent(key: &str, outcome: ConsumeOutcome) -> Self {
        let diagnostic = match &outcome {
            ConsumeOutcome::NotAttempted(probe) => probe.diagnostic(),
            _ => None,
        };
        Self {
            outcome,
            idempotency_key: key.to_string(),
            sent: false,
            before: None,
            after: None,
            after_error: None,
            diagnostic,
        }
    }

    fn with_before(mut self, before: Reading) -> Self {
        self.before = Some(before);
        self
    }

    /// The `--json` document: the report's facts, field for field, and
    /// nothing else.
    #[must_use]
    pub fn to_json(&self, account: &str) -> serde_json::Value {
        let after_error = self.after_error.as_ref().and_then(ProbeOutcome::detail);
        serde_json::json!({
            "provider": "codex",
            "account": account,
            "outcome": self.outcome.token(),
            "detail": self.outcome.detail(),
            "sent": self.sent,
            "idempotency_key": self.idempotency_key,
            "before": self.before,
            "after": self.after,
            "after_error": after_error,
        })
    }
}

/// A fresh idempotency key: a UUID, which [`idempotency_key_error`] accepts.
#[must_use]
pub fn new_idempotency_key() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Why a caller-supplied idempotency key is refused. The key is interpolated
/// into a JSON string inside a single-quoted shell word (`consume_script`);
/// `[A-Za-z0-9_-]{1,128}` is the charset that cannot alter either.
#[must_use]
pub fn idempotency_key_error(key: &str) -> Option<&'static str> {
    if key.is_empty() || key.chars().count() > MAX_IDEMPOTENCY_KEY_CHARS {
        return Some("must be 1 to 128 characters long");
    }
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Some("may contain only ASCII letters, digits, `_` and `-`");
    }
    None
}

/// The parser for `--idempotency-key`, so clap rejects a key outside the
/// charset before the command runs anything.
pub(crate) fn parse_idempotency_key(key: &str) -> Result<String, String> {
    match idempotency_key_error(key) {
        Some(reason) => Err(format!("an idempotency key {reason}")),
        None => Ok(key.to_string()),
    }
}

/// The consume as one `sh -c` program: the probe's framing around a single
/// request under `key`, which must already have passed
/// [`idempotency_key_error`].
fn consume_script(key: &str) -> String {
    debug_assert!(
        idempotency_key_error(key).is_none(),
        "an unvalidated idempotency key reached the consume script"
    );
    codex_probe::framed(&[&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"{CONSUME_METHOD}","params":{{"idempotencyKey":"{key}"}}}}"#
    )])
}

/// Interpret the app-server's replies to the consume. Pure, for the tests.
/// Only `id: 2` is read; the `initialize` reply and notifications are skipped,
/// as in the probe. Anything but a known outcome is [`ConsumeOutcome::Unknown`]:
/// whether a credit was spent is then not established, and a retry under the
/// same key settles it.
#[must_use]
pub fn parse_consume_reply(text: &str) -> ConsumeOutcome {
    for line in text.lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if message.get("id").and_then(serde_json::Value::as_i64) != Some(2) {
            continue;
        }
        if let Some(code) = message
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(serde_json::Value::as_i64)
        {
            return if code == -32601 {
                ConsumeOutcome::Unsupported
            } else {
                ConsumeOutcome::Unknown("error_reply")
            };
        }
        let outcome = message
            .get("result")
            .and_then(|result| result.get("outcome"))
            .and_then(serde_json::Value::as_str);
        return match outcome.and_then(ConsumeVerdict::from_wire) {
            Some(verdict) => ConsumeOutcome::Answered(verdict),
            None => ConsumeOutcome::Unknown("unrecognized_outcome"),
        };
    }
    ConsumeOutcome::Unknown("no_reply")
}

/// The pre-read's refusal, if it has one. A reading that measured windows but
/// reports no credit count, or no live weekly window, cannot show the seat
/// needs a credit, so it refuses too.
#[must_use]
pub fn refusal_in(seat: &SeatReading, now: DateTime<Utc>) -> Option<Refusal> {
    match seat.reset_credits {
        Some(0) => return Some(Refusal::NoCredit),
        None => return Some(Refusal::CreditsUnreported),
        Some(_) => {}
    }
    let ProbeOutcome::Measured(snapshot) = &seat.outcome else {
        return Some(Refusal::WeeklyUnknown);
    };
    let Some(weekly) = snapshot.secondary.filter(|window| window.is_live_at(now)) else {
        return Some(Refusal::WeeklyUnknown);
    };
    if weekly.used_fraction < EXHAUSTED_THRESHOLD {
        return Some(Refusal::WeeklyNotAtLimit(weekly.used_fraction));
    }
    None
}

/// One probe program, read under the ownership rule; `Err` when it measured
/// nothing, carrying why.
fn read<T: ProbeTransport + ?Sized>(
    transport: &T,
    name: &str,
    profile: &Path,
    now: DateTime<Utc>,
) -> Result<SeatReading, ProbeOutcome> {
    let run = codex_probe::run_program(transport, name, profile, &codex_probe::probe_script())?;
    if run.unavailable {
        return Err(ProbeOutcome::Failed("codex_cli_unavailable"));
    }
    if run.timed_out {
        return Err(ProbeOutcome::Failed("probe_timed_out"));
    }
    let seat = codex_probe::parse_probe_replies(&run.output, now);
    match &seat.outcome {
        ProbeOutcome::Measured(_) => Ok(seat),
        other => Err(other.clone()),
    }
}

/// Send the consume exactly once: `(outcome, sent)`. `sent` is `true` once
/// the program was launched, so the request reached — or may have reached —
/// the app-server; a failure to launch is [`ConsumeOutcome::NotAttempted`].
fn send<T: ProbeTransport + ?Sized>(
    transport: &T,
    name: &str,
    profile: &Path,
    key: &str,
) -> (ConsumeOutcome, bool) {
    match codex_probe::run_program(transport, name, profile, &consume_script(key)) {
        Ok(run) if run.unavailable => (
            ConsumeOutcome::NotAttempted(ProbeOutcome::Failed("codex_cli_unavailable")),
            false,
        ),
        Ok(run) if run.timed_out => (ConsumeOutcome::Unknown("no_reply"), true),
        Ok(run) => (parse_consume_reply(&run.output), true),
        // inspect/exec failed after the pre-read saw the container running:
        // whether the request reached the app-server cannot be known.
        Err(ProbeOutcome::SessionProbeError(_)) => (ConsumeOutcome::Unknown("exec_failed"), true),
        Err(outcome) => (ConsumeOutcome::NotAttempted(outcome), false),
    }
}

fn attempt<T: ProbeTransport + ?Sized>(
    transport: &T,
    name: &str,
    profile: &Path,
    key: &str,
    force: bool,
    now: DateTime<Utc>,
) -> ConsumeReport {
    let seat = match read(transport, name, profile, now) {
        Ok(seat) => seat,
        Err(outcome) => {
            return ConsumeReport::not_sent(key, ConsumeOutcome::NotAttempted(outcome));
        }
    };
    let before = Reading::from_seat(&seat);
    if !force {
        if let Some(refusal) = refusal_in(&seat, now) {
            return ConsumeReport::not_sent(key, ConsumeOutcome::Refused(refusal))
                .with_before(before);
        }
    }
    let (outcome, sent) = send(transport, name, profile, key);
    let (after, after_error) =
        if matches!(outcome, ConsumeOutcome::Answered(_) | ConsumeOutcome::Unknown(_)) {
            match read(transport, name, profile, now) {
                Ok(seat) => (Some(Reading::from_seat(&seat)), None),
                Err(outcome) => (None, Some(outcome)),
            }
        } else {
            (None, None)
        };
    let diagnostic = match &outcome {
        ConsumeOutcome::NotAttempted(probe) => probe.diagnostic(),
        _ => None,
    };
    ConsumeReport {
        outcome,
        idempotency_key: key.to_string(),
        sent,
        before: Some(before),
        after,
        after_error,
        diagnostic,
    }
}

/// Spend one reset credit on `name`'s profile: pre-read, refuse or send the
/// consume once, then re-probe.
///
/// `key` is refused before any exec unless it is in `[A-Za-z0-9_-]{1,128}`:
/// an `Err`, not an attempt, so nothing runs and nothing is emitted. Every
/// attempt emits exactly one `loom.codex_session.reset_credit_consumes` point
/// labelled `account` and `outcome`.
pub fn consume_reset_credit<T: ProbeTransport + ?Sized>(
    transport: &T,
    name: &str,
    profile: &Path,
    key: &str,
    force: bool,
    now: DateTime<Utc>,
) -> Result<ConsumeReport> {
    if let Some(reason) = idempotency_key_error(key) {
        return Err(anyhow!("idempotency key {reason}"));
    }
    let report = attempt(transport, name, profile, key, force, now);
    crate::observability::ops::emit_metrics(vec![MetricPoint::int(
        MetricName::CodexSessionResetCreditConsumes,
        1,
    )
    .label("account", name)
    .label("outcome", report.outcome.token())]);
    Ok(report)
}

#[cfg(test)]
mod tests;
