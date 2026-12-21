//! Tests for the reset-credit consume (#16348): recorded exchanges for the
//! backend's four answers, the unknown and unsupported cases, the pre-read's
//! refusals, the ownership rule, key validation, and the one telemetry point
//! per attempt.

use std::cell::RefCell;
use std::path::Path;

use anyhow::Result;
use chrono::{TimeZone, Utc};

use super::*;
use crate::observability::ops::capture::{self, Captured};
use crate::telemetry::ops::{MetricKind, MetricValue};
use crate::tokens_pool::session_lifecycle::{ExecOutput, SESSION_MARKER_FILE};

const KEY: &str = "0f1e2d3c-4b5a-4968-8777-66554433a211";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 18, 0, 0).unwrap()
}

/// One app-server exchange as the probe's tests capture it: the `initialize`
/// reply, a notification, then `replies` in order. Identity fields removed.
fn exchange(replies: &[String]) -> String {
    let mut out = String::from(
        "{\"id\":1,\"result\":{\"platformFamily\":\"unix\"}}\n\
         {\"method\":\"configWarning\",\"params\":{\"summary\":\"x\"}}\n\
         not json at all\n",
    );
    for reply in replies {
        out.push_str(reply);
        out.push('\n');
    }
    out
}

fn account_known() -> String {
    r#"{"id":2,"result":{"account":{"type":"chatgpt","planType":"pro"}}}"#.to_string()
}

fn rate_limits(windows: &str, credits: &str) -> String {
    format!(r#"{{"id":3,"result":{{"rateLimits":{windows},"rateLimitResetCredits":{credits}}}}}"#)
}

/// The weekly window: `used`% used, started six days ago (so it is live).
fn weekly_window(used: u64) -> String {
    format!(
        r#"{{"primary":{{"usedPercent":{used}.0,"windowDurationMins":10080,"resetsAt":{}}},"secondary":null}}"#,
        (now() + chrono::Duration::days(1)).timestamp()
    )
}

/// A reading at `used`% of the weekly window holding `credits` reset credits
/// and no detail rows.
fn reading(used: u64, credits: u64) -> String {
    exchange(&[
        account_known(),
        rate_limits(
            &weekly_window(used),
            &format!(r#"{{"availableCount":{credits},"credits":null}}"#),
        ),
    ])
}

/// A seat at its weekly limit with one credit: the one worth spending on.
fn walled() -> String {
    reading(100, 1)
}

/// The same seat after a reset: nothing used, so the window has not started.
fn fresh() -> String {
    let not_started = (now() + chrono::Duration::minutes(10080)).timestamp();
    exchange(&[
        account_known(),
        rate_limits(
            &format!(
                r#"{{"primary":{{"usedPercent":0,"windowDurationMins":10080,"resetsAt":{not_started}}},"secondary":null}}"#
            ),
            r#"{"availableCount":0,"credits":null}"#,
        ),
    ])
}

fn output(text: &str) -> ExecOutput {
    ExecOutput {
        success: true,
        unavailable: false,
        timed_out: false,
        exit_code: Some(0),
        output: text.to_string(),
    }
}

fn answered(outcome: &str) -> ExecOutput {
    output(&exchange(&[format!(r#"{{"id":2,"result":{{"outcome":"{outcome}"}}}}"#)]))
}

fn timed_out() -> ExecOutput {
    ExecOutput {
        success: false,
        unavailable: false,
        timed_out: true,
        exit_code: None,
        output: String::new(),
    }
}

/// Answers probe programs with `reads` in order (the last repeats) and the
/// consume program with `consume`, recording every program it was given.
struct Fake {
    reads: Vec<ExecOutput>,
    consume: ExecOutput,
    /// How the consume program fails to answer, when it does: the runtime
    /// could not launch it (`Launch`), or inspect/exec failed around it
    /// (`Exec`).
    consume_failure: Option<ConsumeFailure>,
    programs: RefCell<Vec<String>>,
    container_running: bool,
    forbid_host: bool,
}

#[derive(Clone)]
enum ConsumeFailure {
    Launch(std::io::ErrorKind),
    Exec(String),
}

impl Fake {
    fn new(reads: &[ExecOutput], consume: ExecOutput) -> Self {
        Self {
            reads: reads.to_vec(),
            consume,
            consume_failure: None,
            programs: RefCell::new(Vec::new()),
            container_running: true,
            forbid_host: false,
        }
    }

    fn is_consume(program: &str) -> bool {
        program.contains(CONSUME_METHOD)
    }

    /// `"read"` or `"consume"`, in call order.
    fn calls(&self) -> Vec<&'static str> {
        self.programs
            .borrow()
            .iter()
            .map(|program| {
                if Self::is_consume(program) {
                    "consume"
                } else {
                    "read"
                }
            })
            .collect()
    }

    fn call(&self, program: &str) -> Result<ExecOutput> {
        if Self::is_consume(program) {
            self.programs.borrow_mut().push(program.to_string());
            match &self.consume_failure {
                Some(ConsumeFailure::Launch(kind)) => {
                    return Err(std::io::Error::from(*kind).into());
                }
                Some(ConsumeFailure::Exec(text)) => return Err(anyhow::anyhow!("{text}")),
                None => return Ok(self.consume.clone()),
            }
        }
        let mut programs = self.programs.borrow_mut();
        let index = programs.iter().filter(|p| !Self::is_consume(p)).count();
        programs.push(program.to_string());
        Ok(self.reads[index.min(self.reads.len() - 1)].clone())
    }
}

impl ProbeTransport for Fake {
    fn host_program(&self, profile: &Path, program: &str) -> Result<ExecOutput> {
        assert!(
            !self.forbid_host,
            "ADR-0017: a session-managed profile must never be consumed host-directly ({})",
            profile.display()
        );
        self.call(program)
    }

    fn container_program(&self, container: &str, program: &str) -> Result<Option<ExecOutput>> {
        assert_eq!(container, "loom-codex-session-agent-1");
        if !self.container_running {
            return Ok(None);
        }
        self.call(program).map(Some)
    }
}

fn session_profile() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(SESSION_MARKER_FILE), "{}").unwrap();
    dir
}

/// Run one consume against `fake`, recording what it emitted.
fn consume(
    fake: &Fake,
    profile: &Path,
    key: &str,
    force: bool,
) -> (Result<ConsumeReport>, Captured) {
    capture::capture(|| consume_reset_credit(fake, "agent-1", profile, key, force, now()))
}

#[test]
fn each_of_the_four_answers_is_reported_distinctly_and_only_reset_spent_a_credit() {
    let mut words = std::collections::BTreeSet::new();
    for (wire, verdict, token) in [
        ("reset", ConsumeVerdict::Reset, "reset"),
        ("nothingToReset", ConsumeVerdict::NothingToReset, "nothing_to_reset"),
        ("noCredit", ConsumeVerdict::NoCredit, "no_credit"),
        ("alreadyRedeemed", ConsumeVerdict::AlreadyRedeemed, "already_redeemed"),
    ] {
        let fake = Fake::new(&[output(&walled()), output(&fresh())], answered(wire));
        let profile = session_profile();
        let (result, _) = consume(&fake, profile.path(), KEY, false);
        let report = result.unwrap();
        assert_eq!(report.outcome, ConsumeOutcome::Answered(verdict), "{wire}");
        assert_eq!(report.outcome.token(), token);
        assert_eq!(report.outcome.spent(), verdict == ConsumeVerdict::Reset, "{wire}");
        assert!(report.sent, "{wire}: the backend answered, so it went out");
        assert_eq!(fake.calls(), ["read", "consume", "read"], "{wire}");
        assert_eq!(report.before.as_ref().map(|b| b.reset_credits), Some(Some(1)), "{wire}");
        assert_eq!(
            report.after.as_ref().map(|a| a.reset_credits),
            Some(Some(0)),
            "{wire}: the re-probe follows every answer"
        );
        assert!(report.after_error.is_none(), "{wire}");
        words.insert(report.outcome.token());
    }
    assert_eq!(words.len(), 4, "each answer has its own word");
}

#[test]
fn a_missing_consume_reply_is_unknown_and_names_the_key_to_retry_with() {
    let fake = Fake::new(&[output(&walled()), output(&fresh())], output(&exchange(&[])));
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Unknown("no_reply"));
    assert!(!report.outcome.spent());
    assert!(report.sent, "it went out once");
    assert_eq!(fake.calls(), ["read", "consume", "read"], "never retried here");
    let text = report.outcome.explain(KEY);
    assert!(text.contains("no_reply"), "{text}");
    assert!(
        text.contains(&format!("--idempotency-key {KEY}")),
        "the caller is told which key to retry with: {text}"
    );
    // The re-probe is the only evidence a lost reply leaves; it is kept.
    assert_eq!(report.after.as_ref().map(|a| a.weekly_used_fraction), Some(Some(0.0)));
    assert_eq!(report.to_json("agent-1")["detail"], "no_reply");
}

#[test]
fn a_consume_that_overruns_its_bound_is_unknown_not_a_failed_attempt() {
    let fake = Fake::new(&[output(&walled())], timed_out());
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Unknown("no_reply"));
    assert!(report.sent);
    assert_eq!(fake.calls(), ["read", "consume", "read"]);
}

#[test]
fn method_not_found_is_unsupported_and_any_other_error_reply_is_unknown() {
    let profile = session_profile();
    // An older CLI: not a failed spend, and nothing to re-probe.
    let unsupported =
        exchange(&[r#"{"id":2,"error":{"code":-32601,"message":"method not found"}}"#.to_string()]);
    let fake = Fake::new(&[output(&walled())], output(&unsupported));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Unsupported);
    assert_eq!(report.outcome.token(), "unsupported");
    assert!(!report.outcome.spent());
    assert_eq!(fake.calls(), ["read", "consume"], "no method, no re-probe");
    assert!(report.after.is_none() && report.after_error.is_none());
    assert_eq!(report.to_json("agent-1")["sent"], true);

    for code in [-32600, -32000] {
        let errored = exchange(&[format!(
            r#"{{"id":2,"error":{{"code":{code},"message":"internal"}}}}"#
        )]);
        let fake = Fake::new(&[output(&walled()), output(&fresh())], output(&errored));
        let (result, _) = consume(&fake, profile.path(), KEY, false);
        let report = result.unwrap();
        assert_eq!(report.outcome, ConsumeOutcome::Unknown("error_reply"), "{code}");
        assert!(report.sent, "{code}");
    }

    // An outcome this daemon does not know (a newer CLI's) is not a reset.
    let newer = exchange(&[r#"{"id":2,"result":{"outcome":"somethingNew"}}"#.to_string()]);
    let fake = Fake::new(&[output(&walled()), output(&fresh())], output(&newer));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    assert_eq!(result.unwrap().outcome, ConsumeOutcome::Unknown("unrecognized_outcome"));
}

#[test]
fn no_credit_in_the_pre_read_refuses_without_sending() {
    let fake = Fake::new(&[output(&reading(100, 0))], answered("reset"));
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Refused(Refusal::NoCredit));
    assert_eq!(report.outcome.token(), "refused");
    assert_eq!(report.outcome.detail(), Some("no_credit"));
    assert!(!report.sent);
    assert_eq!(fake.calls(), ["read"], "the consume program never ran");
    assert!(report.after.is_none() && report.after_error.is_none(), "nothing to re-probe");
    assert_eq!(report.before.as_ref().map(|b| b.reset_credits), Some(Some(0)));
    let text = report.outcome.explain(KEY);
    assert!(text.contains("no available reset credit") && text.contains("--force"), "{text}");
    assert_eq!(report.to_json("agent-1")["sent"], false);
}

#[test]
fn a_weekly_window_below_its_limit_refuses_without_sending() {
    let fake = Fake::new(&[output(&reading(43, 1))], answered("reset"));
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    let ConsumeOutcome::Refused(Refusal::WeeklyNotAtLimit(used)) = report.outcome else {
        panic!("expected the weekly-window refusal, got {:?}", report.outcome)
    };
    assert!((used - 0.43).abs() < 1e-9);
    assert!(!report.sent);
    assert_eq!(fake.calls(), ["read"]);
    let text = report.outcome.explain(KEY);
    assert!(text.contains("43.0% used") && text.contains("99.0%"), "{text}");
}

#[test]
fn the_weekly_limit_is_the_line_accounts_check_calls_exhausted() {
    let seat = |used: u64| codex_probe::parse_probe_replies(&reading(used, 1), now());
    assert_eq!(refusal_in(&seat(99), now()), None, "99% is at its limit");
    assert_eq!(refusal_in(&seat(100), now()), None);
    assert_eq!(refusal_in(&seat(98), now()), Some(Refusal::WeeklyNotAtLimit(0.98)));
}

#[test]
fn force_bypasses_both_refusals() {
    for pre_read in [reading(100, 0), reading(43, 1)] {
        let fake = Fake::new(&[output(&pre_read), output(&fresh())], answered("reset"));
        let profile = session_profile();
        let (result, _) = consume(&fake, profile.path(), KEY, true);
        let report = result.unwrap();
        assert_eq!(report.outcome, ConsumeOutcome::Answered(ConsumeVerdict::Reset));
        assert!(report.sent);
        assert_eq!(fake.calls(), ["read", "consume", "read"]);
    }
}

#[test]
fn an_unreported_credit_count_or_no_weekly_window_refuses() {
    let profile = session_profile();
    // An older CLI: the rate-limit reply with no reset-credit count at all.
    let no_count = exchange(&[
        account_known(),
        format!(r#"{{"id":3,"result":{{"rateLimits":{}}}}}"#, weekly_window(100)),
    ]);
    let fake = Fake::new(&[output(&no_count)], answered("reset"));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    assert_eq!(result.unwrap().outcome, ConsumeOutcome::Refused(Refusal::CreditsUnreported));
    assert_eq!(fake.calls(), ["read"]);

    // Only a 5h window: nothing says the seat is walled for the week.
    let resets = (now() + chrono::Duration::hours(1)).timestamp();
    let short_only = exchange(&[
        account_known(),
        rate_limits(
            &format!(
                r#"{{"primary":{{"usedPercent":100.0,"windowDurationMins":300,"resetsAt":{resets}}},"secondary":null}}"#
            ),
            r#"{"availableCount":1,"credits":null}"#,
        ),
    ]);
    let fake = Fake::new(&[output(&short_only)], answered("reset"));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    assert_eq!(result.unwrap().outcome, ConsumeOutcome::Refused(Refusal::WeeklyUnknown));
    assert_eq!(fake.calls(), ["read"]);
}

#[test]
fn a_pre_read_that_measures_nothing_sends_nothing() {
    let profile = session_profile();
    let signed_out = exchange(&[
        r#"{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}"#.to_string(),
        r#"{"id":3,"error":{"code":-32600,"message":"not logged in"}}"#.to_string(),
    ]);
    let fake = Fake::new(&[output(&signed_out)], answered("reset"));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::NotAttempted(ProbeOutcome::NotLoggedIn));
    assert_eq!(report.outcome.token(), "not_logged_in");
    assert_eq!(report.outcome.explain(KEY), "nothing was attempted");
    assert!(!report.sent);
    assert_eq!(fake.calls(), ["read"]);
    assert!(report.before.is_none() && report.after.is_none());

    for (replies, expected) in [
        (
            vec![
                account_known(),
                r#"{"id":3,"error":{"code":-32601,"message":"method not found"}}"#.to_string(),
            ],
            ProbeOutcome::CapabilityAbsent,
        ),
        (vec![], ProbeOutcome::Failed("no_rate_limit_reply")),
    ] {
        let fake = Fake::new(&[output(&exchange(&replies))], timed_out());
        let (result, _) = consume(&fake, profile.path(), KEY, true);
        let report = result.unwrap();
        assert_eq!(report.outcome, ConsumeOutcome::NotAttempted(expected.clone()), "{expected:?}");
        assert_eq!(fake.calls(), ["read"], "{expected:?}: even with --force");
    }

    // A pre-read that overruns its bound is not a seat to spend on either.
    let fake = Fake::new(&[timed_out()], answered("reset"));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    assert_eq!(
        result.unwrap().outcome,
        ConsumeOutcome::NotAttempted(ProbeOutcome::Failed("probe_timed_out"))
    );
    assert_eq!(fake.calls(), ["read"]);
}

#[test]
fn a_session_profile_with_no_running_container_is_session_unavailable_and_nothing_runs() {
    let mut fake = Fake::new(&[output(&walled())], answered("reset"));
    fake.container_running = false;
    fake.forbid_host = true;
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, true);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::NotAttempted(ProbeOutcome::SessionUnavailable));
    assert_eq!(report.outcome.token(), "session_unavailable");
    assert_eq!(report.outcome.explain(KEY), "nothing was attempted");
    assert!(!report.sent);
    assert!(fake.calls().is_empty(), "no program ran at all");
    assert!(report.before.is_none());
}

#[test]
fn a_host_managed_profile_is_consumed_host_directly() {
    let fake = Fake::new(&[output(&walled()), output(&fresh())], answered("reset"));
    let profile = tempfile::tempdir().unwrap();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Answered(ConsumeVerdict::Reset));
    assert_eq!(fake.calls(), ["read", "consume", "read"]);
}

#[test]
fn a_consume_launch_failure_is_not_attempted_and_an_exec_failure_is_unknown() {
    let profile = session_profile();
    let mut fake = Fake::new(&[output(&walled()), output(&fresh())], answered("reset"));
    fake.consume_failure = Some(ConsumeFailure::Launch(std::io::ErrorKind::NotFound));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(
        report.outcome,
        ConsumeOutcome::NotAttempted(ProbeOutcome::RuntimeUnavailable(
            std::io::ErrorKind::NotFound
        ))
    );
    assert_eq!(report.outcome.token(), "container_runtime_unavailable");
    assert!(!report.sent, "the runtime never started it");
    assert_eq!(fake.calls(), ["read", "consume"], "no re-probe");
    assert!(report.diagnostic.is_some(), "stderr gets the docker hint");

    let mut fake = Fake::new(&[output(&walled()), output(&fresh())], answered("reset"));
    fake.consume_failure =
        Some(ConsumeFailure::Exec("docker exec: private daemon response".to_string()));
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Unknown("exec_failed"));
    assert!(report.sent, "it may have reached the app-server");
    assert_eq!(fake.calls(), ["read", "consume", "read"], "the re-probe still runs");
    assert!(report.diagnostic.is_none(), "an unknown is not a host diagnostic");
    assert!(
        !format!("{report:?}").contains("private daemon response"),
        "the daemon's own text stays out of the report"
    );
}

#[test]
fn a_re_probe_that_measures_nothing_is_reported_not_hidden() {
    let fake = Fake::new(&[output(&walled()), timed_out()], answered("reset"));
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Answered(ConsumeVerdict::Reset));
    assert!(report.after.is_none());
    assert_eq!(report.after_error, Some(ProbeOutcome::Failed("probe_timed_out")));
    assert_eq!(report.to_json("agent-1")["after_error"], "probe_timed_out");
}

#[test]
fn an_invalid_idempotency_key_is_refused_before_any_exec_and_emits_nothing() {
    let fake = Fake::new(&[output(&walled())], answered("reset"));
    let profile = session_profile();
    for key in [
        "",
        "a'b",
        "a b",
        "$(id)",
        "`id`",
        "a\"b",
        "a\\b",
        "a;b",
        " clé",
        "line\nbreak",
    ] {
        let (result, captured) = consume(&fake, profile.path(), key, false);
        let error = result.expect_err("an invalid key is an error, not an attempt");
        assert!(error.to_string().contains("idempotency key"), "{key:?}: {error}");
        assert!(fake.calls().is_empty(), "{key:?}: nothing ran");
        assert!(captured.metrics.is_empty(), "{key:?}: nothing emitted");
    }
    let too_long = "k".repeat(MAX_IDEMPOTENCY_KEY_CHARS + 1);
    assert!(idempotency_key_error(&too_long).is_some());
    assert_eq!(idempotency_key_error(&"k".repeat(MAX_IDEMPOTENCY_KEY_CHARS)), None);
    assert_eq!(idempotency_key_error("A-z_0"), None);
    assert_eq!(idempotency_key_error(&new_idempotency_key()), None);
    assert_eq!(
        parse_idempotency_key("a'b").unwrap_err(),
        "an idempotency key may contain only ASCII letters, digits, `_` and `-`"
    );
    assert_eq!(
        parse_idempotency_key(""),
        Err("an idempotency key must be 1 to 128 characters long".to_string())
    );
    assert_eq!(parse_idempotency_key(KEY).unwrap(), KEY);
}

#[test]
fn the_pre_read_is_the_probe_program_and_the_consume_sends_one_request_under_the_key() {
    let fake = Fake::new(&[output(&walled()), output(&fresh())], answered("reset"));
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    result.unwrap();
    let programs = fake.programs.borrow();
    let reads: Vec<&String> = programs.iter().filter(|p| !Fake::is_consume(p)).collect();
    let consumes: Vec<&String> = programs.iter().filter(|p| Fake::is_consume(p)).collect();
    // Pre-read and re-probe are the probe's own program, unchanged.
    assert_eq!(reads.len(), 2);
    assert!(reads.iter().all(|p| *p == &codex_probe::probe_script()));
    // The consume is one request: no credit id (the backend picks), nothing
    // else read in the same program.
    assert_eq!(consumes.len(), 1);
    let request = format!(
        r#"'{{"jsonrpc":"2.0","id":2,"method":"{CONSUME_METHOD}","params":{{"idempotencyKey":"{KEY}"}}}}'"#
    );
    assert!(consumes[0].contains(&request), "{}", consumes[0]);
    assert!(!consumes[0].contains("creditId"));
    assert!(!consumes[0].contains("account/rateLimits/read"), "{}", consumes[0]);
    assert_ne!(consumes[0], &codex_probe::probe_script());
}

#[test]
fn the_consume_script_keeps_the_probe_s_framing() {
    let script = consume_script(KEY);
    for needle in [
        "\"method\":\"initialize\"",
        "\"method\":\"initialized\"",
        "loom-daemon-probe",
        "codex -s read-only -a never app-server",
    ] {
        assert!(script.contains(needle), "consume script is missing {needle}");
    }
    // The program's three lines (initialize, initialized, the consume) are
    // each one single-quoted word, beside the two quotes around printf's own
    // format: the quotes pair up and the key sits inside them, so nothing in
    // it can end a word early.
    assert_eq!(script.matches('\'').count(), 8, "{script}");
    assert!(!script.contains("account/read"), "the consume program sends one request");
    assert_eq!(consume_script(KEY), consume_script(KEY), "deterministic");
}

#[test]
fn one_telemetry_point_per_attempt_with_account_and_outcome_only() {
    let profile = session_profile();
    let unsupported =
        exchange(&[r#"{"id":2,"error":{"code":-32601,"message":"method not found"}}"#.to_string()]);
    let cases: Vec<(Fake, &str)> = vec![
        (Fake::new(&[output(&walled())], answered("reset")), "reset"),
        (Fake::new(&[output(&walled())], answered("noCredit")), "no_credit"),
        (Fake::new(&[output(&reading(100, 0))], answered("reset")), "refused"),
        (Fake::new(&[output(&reading(43, 1))], answered("reset")), "refused"),
        (Fake::new(&[output(&walled())], output(&exchange(&[]))), "unknown"),
        (Fake::new(&[output(&walled())], output(&unsupported)), "unsupported"),
        (Fake::new(&[output(&reading(100, 1)), timed_out()], answered("reset")), "reset"),
    ];
    for (fake, outcome) in &cases {
        let (result, captured) = consume(fake, profile.path(), KEY, false);
        result.unwrap();
        assert_eq!(captured.metrics.len(), 1, "{outcome}: one point per attempt");
        assert_eq!(captured.spans.len(), 0);
        assert_eq!(captured.records.len(), 0);
        let point = &captured.metrics[0];
        assert_eq!(point.name, MetricName::CodexSessionResetCreditConsumes, "{outcome}");
        assert_eq!(point.name.as_str(), "loom.codex_session.reset_credit_consumes");
        assert_eq!(point.name.kind(), MetricKind::DeltaCounter);
        assert_eq!(point.value, MetricValue::Int(1));
        assert_eq!(point.name.unit(), "{attempt}");
        let labels: std::collections::BTreeMap<String, String> = point.labels.clone();
        assert_eq!(labels.keys().collect::<Vec<_>>(), vec!["account", "outcome"], "{outcome}");
        assert_eq!(labels["account"], "agent-1");
        assert_eq!(labels["outcome"], *outcome);
    }
    // A refused or unavailable attempt is still one attempt, recorded as such.
    let mut fake = Fake::new(&[output(&walled())], answered("reset"));
    fake.container_running = false;
    let (result, captured) = consume(&fake, profile.path(), KEY, false);
    result.unwrap();
    assert_eq!(captured.metrics.len(), 1);
    assert_eq!(captured.metrics[0].labels["outcome"], "session_unavailable");
}

#[test]
fn no_credit_id_token_or_email_reaches_the_report_or_the_record() {
    const CREDIT: &str = "cred_SECRET111";
    const EMAIL: &str = "ops_SECRET222@example.com";
    const TOKEN: &str = "tok_SECRET333";
    // A reply carrying all three where a careless reader might keep them: the
    // backend's own account object, and the detail rows the pre-read asked to
    // leave out.
    let leaky_read = exchange(&[
        format!(
            r#"{{"id":2,"result":{{"account":{{"type":"chatgpt","email":"{EMAIL}"}},"requiresOpenaiAuth":true}}}}"#
        ),
        rate_limits(
            &weekly_window(100),
            &format!(
                r#"{{"availableCount":1,"credits":[{{"id":"{CREDIT}","title":"t","description":"d","grantedAt":1,"expiresAt":2,"resetType":"codexRateLimits","status":"available"}}]}}"#
            ),
        ),
    ]);
    let leaky_consume = exchange(&[format!(
        r#"{{"id":2,"result":{{"outcome":"reset","creditId":"{CREDIT}","account":{{"email":"{EMAIL}","accessToken":"{TOKEN}"}}}}}}"#
    )]);
    let fake = Fake::new(&[output(&leaky_read), output(&leaky_read)], output(&leaky_consume));
    let profile = session_profile();
    let (result, captured) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    assert_eq!(report.outcome, ConsumeOutcome::Answered(ConsumeVerdict::Reset));

    let json = report.to_json("agent-1").to_string();
    let text = format!(
        "{} {:?} {:?} {:?} {:?}",
        report.outcome.explain(KEY),
        report.before.as_ref().map(|r| r.line()),
        report.after.as_ref().map(|r| r.line()),
        report.diagnostic,
        report,
    );
    let record = format!("{:?}", captured.metrics);
    for (surface, name) in [
        (json.as_str(), "json"),
        (text.as_str(), "text"),
        (record.as_str(), "record"),
    ] {
        for secret in [CREDIT, EMAIL, TOKEN, "SECRET"] {
            assert!(!surface.contains(secret), "{name} leaked {secret}: {surface}");
        }
    }
    assert_eq!(captured.metrics.len(), 1);
}

#[test]
fn the_json_document_carries_the_outcome_the_key_and_the_readings() {
    let fake = Fake::new(&[output(&walled()), output(&fresh())], answered("reset"));
    let profile = session_profile();
    let (result, _) = consume(&fake, profile.path(), KEY, false);
    let report = result.unwrap();
    let json = report.to_json("agent-1");
    assert_eq!(json["provider"], "codex");
    assert_eq!(json["account"], "agent-1");
    assert_eq!(json["outcome"], "reset");
    assert!(json["detail"].is_null());
    assert_eq!(json["sent"], true);
    assert_eq!(json["idempotency_key"], KEY);
    assert_eq!(json["before"]["reset_credits"], 1);
    assert_eq!(json["before"]["weekly_used_fraction"], 1.0);
    assert!(json["before"]["weekly_resets_at"].is_string());
    assert_eq!(json["after"]["reset_credits"], 0);
    assert_eq!(json["after"]["weekly_used_fraction"], 0.0);
    assert!(json["after"]["weekly_resets_at"].is_null(), "a window not yet started");
    assert!(json["after_error"].is_null());

    let before = report.before.as_ref().map(|r| r.line()).unwrap();
    assert!(
        before.starts_with("weekly 100.0% used (resets 2026-12-02T18:00:00+00:00)"),
        "{before}"
    );
    assert!(before.ends_with(", 1 reset credit available"), "{before}");
    let after = report.after.as_ref().map(|r| r.line()).unwrap();
    assert_eq!(after, "weekly 0.0% used, no reset credit available");
}

#[test]
fn a_reading_s_line_names_what_is_missing_rather_than_inventing_a_number() {
    let unknown = Reading {
        reset_credits: None,
        five_hour_used_fraction: None,
        weekly_used_fraction: None,
        weekly_resets_at: None,
    };
    assert_eq!(unknown.line(), "weekly window not reported, reset-credit count not reported");
    let zero = Reading {
        reset_credits: Some(0),
        five_hour_used_fraction: Some(0.12),
        weekly_used_fraction: Some(0.0),
        weekly_resets_at: None,
    };
    assert_eq!(zero.line(), "weekly 0.0% used, 5h 12.0% used, no reset credit available");
}
