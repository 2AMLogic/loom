//! Automatic bad-marking from a **real** failed spawn, by ingesting the
//! launch's own retained log after the fact (#8424 item 1).
//!
//! # The design decision, and why it went this way
//!
//! #8424 item 1 names a genuine fork, and this module is the answer to it.
//!
//! A native harness spawn runs under Unix `exec` (`worker_spawn::exec`): the
//! process that resolved the credential **becomes** the harness, to preserve
//! PID/signal parity for the role runner and the sweep reaper (both of which
//! poll and signal that PID, and would lose a whole generation of liveness and
//! teardown fidelity if Loom inserted a supervisor). So at the moment the child
//! could first say "insufficient balance", no Loom code is running in that
//! process at all. Two ways out:
//!
//! 1. **In-process interception** — stop `exec`ing, `spawn` + pipe instead, and
//!    watch the stream live. Rejected. It buys promptness and costs the
//!    property every dispatch surface already depends on: the PID Loom tracks
//!    would be a Loom wrapper, not the harness, so `kill`-based cancellation,
//!    process-group teardown (#4980), zombie reaping (#3801) and
//!    crash-signal attribution would each need re-deriving through one more
//!    hop. That is a large, risky change to the dispatch core to make a
//!    6-hour cooldown start a few seconds sooner.
//! 2. **Post-hoc ingestion of the retained log** — classify the text the run
//!    already wrote, from whichever process *did* supervise the run and holds
//!    its log path. Chosen.
//!
//! Option 2 is also the shape this tree had already converged on twice, for
//! exactly the same reason:
//!
//! | Precedent | Reads | Feeds |
//! |---|---|---|
//! | [`crate::worker_spawn::launch_outcome`] (#8448) | the launch's native event stream | toolless-launch failure verdict |
//! | `role_runner::provider_health_feedback` (#8443) | the tick's `LOOM_TERMINAL_RESULT` | Codex account health |
//! | `sweep_registry::containment_signal` | the sweep log after its `sweep_id=` anchor | containment mode |
//!
//! This module is the fourth, and deliberately mirrors them: a pure function of
//! already-captured text ([`classify_launch_log`]), a thin filesystem wrapper
//! ([`ingest_launch_log_at`]), region-scoped by the caller's own anchor so one
//! tick can never be attributed another's failure.
//!
//! ## What it costs, stated plainly
//!
//! The mark lands when the supervising process next looks. For a
//! daemon-dispatched sweep that is now *while the run is live*: the reaper
//! tails the same retained log on every tick through [`super::live_watch`]
//! (#11286) and marks an exhaustion as soon as the provider's words reach the
//! log — still post-hoc reading of already-captured text, no supervisor in the
//! exec chain. Everywhere else (role ticks, hand launches) the mark still
//! lands after the run exits. A run whose log Loom never retains (no `--log`,
//! output discarded) is never ingested at all.
//!
//! # Five guards keep this from bad-marking a healthy account
//!
//! Bad-marking wrongly is worse than not marking at all — the pool is small,
//! and a 6h cooldown on a working key can idle a fleet. So:
//!
//! 1. **Pool-selected only.** The mark is applied only when Loom's own
//!    `# LOOM_LAUNCH` record says `credentialSource: "pool"`. A key exported by
//!    an operator for a one-off run (#8363's path) is never marked.
//! 2. **Loom's own record, not the harness's self-report.** Provider and
//!    account come from the line `worker_spawn::run` wrote itself, the same
//!    discipline `role_runner::provider_health_feedback` applies when it
//!    refuses a terminal record that names an account the tick did not use.
//! 3. **Exit-0 runs are never marked.** A run the harness completed is not
//!    evidence its allowance is gone, however many retry banners its log
//!    quotes.
//! 4. **Auth failures are not exhaustion.** A `provider.auth`/401
//!    ([`Classification::CredentialFailure`]) is surfaced and **not** marked —
//!    see [`super::classify`], and #8438 for the launch-configuration bug that
//!    makes a correct key produce one.
//! 5. **The agent's own words are not the provider's** (#8521). The anchored
//!    region is a whole run's transcript, and the exhaustion needles are
//!    ordinary English an agent emits routinely (`judge.md`'s own rate-limit
//!    signature table quotes three of them verbatim). So this path classifies
//!    only the [`provider_lines`] following the selected launch record.
//!    Guards 1-4 all held while the matched text came from the
//!    agent, which is why this one had to be its own guard rather than a
//!    tightening of another.
//!
//! # Model-class and account-wide marks
//!
//! The launch record carries the resolved model, so an automatic mark is
//! scoped to that model class (#8424 item 3) unless the provider reports
//! weekly/monthly exhaustion or the record lacks a usable model. In those
//! cases the mark is account-wide. That direction is chosen on purpose:
//! under-marking self-corrects (the next spawn on a genuinely dry account
//! fails once more and marks the second class too), while over-marking idles
//! an allowance that was never exhausted.

use std::path::Path;

use serde_json::Value;

use super::bad_marks::{self, BadMark};
use super::classify::{mark_scope_class, provider_lines, rate_limit_is_terminal, Classification};
use super::reset;

/// Prefix of the line `worker_spawn::run` writes before handing off to a
/// native harness. Everything after it is one JSON object.
pub const LAUNCH_RECORD_PREFIX: &str = "# LOOM_LAUNCH ";

/// The parts of a `# LOOM_LAUNCH` record this module acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRecord {
    /// Harness named by the selected launch record.
    pub runtime: Option<String>,
    /// Stable identity for replay of an unproxied launch's provider events.
    pub launch_id: Option<String>,
    /// The proxy observes each upstream request for this launch.
    pub credential_proxied: bool,
    /// `credentialSource`: `pool`, `env`, `gateway` (#9473) or `none`.
    pub credential_source: String,
    /// `credentialProvider` — the **pool namespace** (`zai`), not the
    /// harness-facing provider id (`zai-coding-plan`).
    pub provider: Option<String>,
    /// `credentialAccount` — an account name, never key material.
    pub account: Option<String>,
    /// The resolved model, used to scope a mark to one model class.
    pub model: Option<String>,
}

impl LaunchRecord {
    /// `true` when this launch's credential came from the pool — the only
    /// case in which an account may be marked (guard 1).
    #[must_use]
    pub fn is_pool_selected(&self) -> bool {
        self.credential_source == "pool"
    }
}

/// What an ingested launch log said, and what was done about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchFeedback {
    pub provider: String,
    pub account: String,
    /// The model class the mark was scoped to, or `None` for account-wide.
    pub model_class: Option<String>,
    pub classification: Classification,
    /// Whether the OpenCode launch **ended on** a rate limit it never recovered from
    /// (#16599): [`super::classify::rate_limit_is_terminal`] over the ordered
    /// lines after the selected record. `false` whenever `classification` is not
    /// [`Classification::RateLimited`], and always on the in-run watcher's
    /// feedback (`apply_mark`), which is handed filtered text and reads no
    /// ordering.
    pub terminal_rate_limit: bool,
    /// The mark recorded. `None` when the classification must not bad-mark
    /// (a credential failure) — the feedback is still returned so the caller
    /// can log it.
    pub mark: Option<BadMark>,
    /// One operator-facing line, safe to log: names only the provider, the
    /// account name and the classification.
    pub detail: String,
}

/// Everything from the last occurrence of `anchor` onward — one tick's or
/// sweep's own slice of a shared, append-only log.
///
/// `None` when the anchor is absent, so a previous run's output can never be
/// read as this one's. The same `rfind` anchoring
/// `role_runner::failure_sentinel::tick_region` uses. An empty anchor means
/// "the whole text" — for a caller holding a log that belongs to exactly one
/// launch.
#[must_use]
pub fn region_after<'a>(contents: &'a str, anchor: &str) -> Option<&'a str> {
    if anchor.is_empty() {
        return Some(contents);
    }
    contents.rfind(anchor).map(|at| &contents[at..])
}

/// The JSON body of the last `# LOOM_LAUNCH` record in `region` — the shared
/// line-scan every reader of the record sits on (issues #8541, #8612).
///
/// Three properties, all deliberate and all relied on by callers that read
/// *different* keys off the same record ([`parse_launch_record`] for the
/// credential half, `launch_record::parse_launch_runtime` for #8507's runtime
/// fields, `launch_record::parse_launch_tap` for #8556's tap):
///
/// * **Line-anchored.** A candidate must *start with* [`LAUNCH_RECORD_PREFIX`]
///   after trim, so a line that merely *mentions* the marker mid-line (an
///   agent transcript echoing it, a `git grep` of these files landing in the
///   transcript) is not mistaken for the record. An unanchored substring
///   search would take everything after the mention as the "body", fail to
///   parse it, and silently drop attribution of a launch that really happened.
/// * **Last wins.** A region may hold more than one launch (a re-dispatch
///   inside one sweep, a containment re-exec writing its own record inside the
///   container) and the outcome at the end of the region belongs to the launch
///   that most recently started.
/// * **Stops at the last line that parses as JSON.** A line-start candidate
///   whose JSON is malformed is skipped in favour of an earlier one, but a
///   candidate whose JSON is *valid* ends the scan even if it lacks the key
///   the caller wanted — reaching further back would attribute an older
///   launch's keys to this one. Callers express "this record says nothing
///   about my keys" as `None` of their own (see [`LaunchRecord`]'s empty
///   `credential_source`), never as a fallback to an earlier record.
#[must_use]
pub fn last_launch_record_body(region: &str) -> Option<&str> {
    last_launch_record_and_output(region).map(|(body, _)| body)
}

/// Pair the last valid record with the output following its line. A retry
/// under the same sweep anchor must never inherit an earlier launch's refusal.
fn last_launch_record_and_output(region: &str) -> Option<(&str, &str)> {
    let mut end = region.len();
    region.split_inclusive('\n').rev().find_map(|line| {
        let output = &region[end..];
        end -= line.len();
        let json = line.trim().strip_prefix(LAUNCH_RECORD_PREFIX)?;
        serde_json::from_str::<Value>(json).ok()?;
        Some((json, output))
    })
}

/// The last `# LOOM_LAUNCH` record in `region`, if any, as the credential
/// fields this module acts on.
///
/// Scan semantics (line-anchored, last-wins, stops at the last valid JSON) are
/// [`last_launch_record_body`]'s.
#[must_use]
pub fn parse_launch_record(region: &str) -> Option<LaunchRecord> {
    credential_fields(last_launch_record_body(region)?)
}

fn credential_fields(body: &str) -> Option<LaunchRecord> {
    let value: Value = serde_json::from_str(body).ok()?;
    let string = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Some(LaunchRecord {
        runtime: string("runtime"),
        launch_id: string("launchId"),
        credential_proxied: value["credentialProxied"].as_bool().unwrap_or(false),
        credential_source: string("credentialSource").unwrap_or_default(),
        provider: string("credentialProvider"),
        account: string("credentialAccount"),
        model: string("model"),
    })
}

/// Pure half: what `contents` says about the launch anchored at `anchor`,
/// with no filesystem writes. `None` means "no opinion" — the ordinary case.
///
/// Applies guards 1-3 and 5 from the module docs (pool-selected, Loom's own
/// record, never an exit-0 run, and never the agent's own transcript). Guard 4
/// is a property of the returned [`Classification`] and is applied by
/// [`ingest_launch_log`].
#[must_use]
pub fn classify_launch_log(
    contents: &str,
    anchor: &str,
    exit_code: Option<i32>,
) -> Option<(LaunchRecord, Classification)> {
    if exit_code == Some(0) {
        return None;
    }
    let (record, _, output) = pool_launch(contents, anchor)?;
    let class =
        super::classify::classify_provider_lines(&provider_lines(output), exit_code.unwrap_or(1))?;
    Some((record, class))
}

/// Select one pool launch and only the evidence following its record.
fn pool_launch<'a>(contents: &'a str, anchor: &str) -> Option<(LaunchRecord, &'a str, &'a str)> {
    let region = region_after(contents, anchor)?;
    // Guard 2 + 1: Loom's own record, and only a pool-selected credential.
    let (body, output) = last_launch_record_and_output(region)?;
    let record = credential_fields(body)?;
    if !record.is_pool_selected() || record.provider.is_none() || record.account.is_none() {
        return None;
    }
    Some((record, body, output))
}

/// The hook: classify `contents` and, when it names a pool account that ran
/// out, record the bad mark. Returns what happened, or `None` for no opinion.
///
/// `workspace` is the workspace whose effective pool the launch selected from
/// — the same path `select_api_key` was given, resolved here through
/// [`super::paths::resolve_provider_root`] so the mark lands in the pool the
/// spawn actually used (per-repo pool first, then the shared machine pool).
///
/// Errors are swallowed into `mark: None` rather than propagated: this runs on
/// a reaper/role-tick path where nothing can usefully react, and a failed
/// bookkeeping write must never change a run's reported outcome. The caller
/// logs [`LaunchFeedback::detail`].
#[must_use]
pub fn ingest_launch_log(
    workspace: &Path,
    contents: &str,
    anchor: &str,
    exit_code: Option<i32>,
) -> Option<LaunchFeedback> {
    ingest_launch_log_since(workspace, contents, anchor, exit_code, None)
}

/// [`ingest_launch_log`], anchoring the reset horizon on `evidence_at` when
/// the evidence was already seen earlier (#11286) — the in-run watcher's
/// instant, so the exit-time pass over the same launch asks for the deadline
/// the watcher already wrote rather than one pushed out by the run's exit
/// latency. `None` anchors on now.
#[must_use]
pub fn ingest_launch_log_since(
    workspace: &Path,
    contents: &str,
    anchor: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    let (record, body, output) = pool_launch(contents, anchor)?;
    if exit_code == Some(0) && record.provider.as_deref() != Some("zai") {
        return None;
    }
    let observed_ms = evidence_at.map_or_else(bad_marks::epoch_now_ms, |s| s.saturating_mul(1000));
    let evidence_at = observed_ms / 1000;
    let provider_text = provider_lines(output);
    let classification = (exit_code != Some(0))
        .then(|| super::classify::classify_provider_lines(&provider_text, exit_code.unwrap_or(1)))
        .flatten();
    // At the proxy, rate limits have already been observed for the actual key.
    // Keep exit-time escalation when a proxied log supplies richer exhaustion evidence.
    let zai_mark = if record.provider.as_deref() == Some("zai")
        && (!record.credential_proxied || classification == Some(Classification::RateLimited))
    {
        let result =
            observe_zai_log(workspace, &record, body, anchor, output, observed_ms, classification);
        if let Err(error) = &result {
            log::warn!("api-keys pool: could not record Z.ai launch observations: {error}");
        }
        Some(result)
    } else {
        None
    };
    let classification = classification?;
    // Only OpenCode's stream has the event shapes the ordered scan understands.
    let terminal_rate_limit = classification == Classification::RateLimited
        && record.runtime.as_deref() == Some("opencode")
        && rate_limit_is_terminal(output);
    let mut feedback = apply_resolved_mark(
        workspace,
        record,
        classification,
        &provider_text,
        "the launch log",
        evidence_at,
        zai_mark,
    )?;
    feedback.terminal_rate_limit = terminal_rate_limit;
    Some(feedback)
}

/// Count each response in an unproxied launch, even when the provider used
/// identical error text. A proxied launch has already observed the actual
/// requests (and any account rotation) at the socket.
fn observe_zai_log(
    workspace: &Path,
    record: &LaunchRecord,
    body: &str,
    anchor: &str,
    output: &str,
    observed_ms: u64,
    classification: Option<Classification>,
) -> Result<Option<BadMark>, String> {
    use sha2::{Digest, Sha256};

    let root = super::paths::resolve_provider_root(workspace, "zai").map_err(|e| e.to_string())?;
    let name = record
        .account
        .as_deref()
        .expect("pool_launch requires an account");
    let class = record
        .model
        .as_deref()
        .and_then(bad_marks::normalize_model_class);
    if !record.credential_proxied {
        // Older records lack a launch ID. Their dispatch anchor, record and
        // first provider event (normally timestamped) identify a retained run.
        let legacy_id;
        let launch = match record.launch_id.as_deref() {
            Some(id) => id,
            None => {
                let first_event = output
                    .lines()
                    .find(|line| {
                        is_zai_success(record.runtime.as_deref(), line)
                            || super::classify::classify_launch_region(line, 1).is_some()
                    })
                    .unwrap_or("");
                legacy_id = hex::encode(Sha256::digest(format!("{anchor}\n{body}\n{first_event}")));
                &legacy_id
            }
        };
        let window = if classification == Some(Classification::Exhausted) {
            reset::configured_window(
                &root,
                "zai",
                name,
                &super::limits::ConfiguredLimits::from_workspace(workspace),
            )
        } else {
            None
        };
        let observations =
            zai_log_events(output, record.runtime.as_deref(), classification, observed_ms, window);
        bad_marks::observe_zai_launch(&root, name, class.as_deref(), launch, &observations)?;
    }
    bad_marks::active_mark_for_class(&root, "zai", name, class.as_deref(), bad_marks::epoch_now())
}

/// A completed assistant message is Pi's response boundary. Its user, tool,
/// aborted and error messages can all appear in the same retained stream.
fn is_zai_success(runtime: Option<&str>, line: &str) -> bool {
    match runtime {
        Some("opencode") => super::classify::is_model_output(line),
        Some("pi") => serde_json::from_str::<Value>(line).is_ok_and(|event| {
            let message = &event["message"];
            event["type"] == "message_end"
                && message["role"] == "assistant"
                && matches!(message["stopReason"].as_str(), Some("stop" | "length" | "toolUse"))
        }),
        _ => false,
    }
}

/// Native event timestamps are epoch milliseconds. Plain stderr and older
/// records use the caller's evidence time (the live watcher's when supplied).
fn response_time_ms(line: &str, runtime: Option<&str>, observed_ms: u64) -> u64 {
    let timestamp = serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|event| match runtime {
            Some("opencode") => event["timestamp"].as_u64(),
            Some("pi") => event["message"]["timestamp"].as_u64(),
            _ => None,
        });
    timestamp
        .filter(|&t| t > 0 && t <= bad_marks::epoch_now_ms())
        .unwrap_or(observed_ms)
}

/// Resolve each response with its own continuation lines before moving its
/// launch cursor. A later response cannot inherit an earlier Retry-After.
fn zai_log_events(
    output: &str,
    runtime: Option<&str>,
    classification: Option<Classification>,
    observed_ms: u64,
    window: Option<u64>,
) -> Vec<(usize, bad_marks::ZaiObservation)> {
    use bad_marks::ZaiObservation;
    let allow_refusal = classification.is_some_and(|c| c.marks_bad());
    let mut events = Vec::new();
    let mut lines = output.lines().enumerate().peekable();
    while let Some((index, line)) = lines.next() {
        if is_zai_success(runtime, line) {
            let at_ms = response_time_ms(line, runtime, observed_ms);
            events.push((index + 1, ZaiObservation::Success { at_ms }));
            continue;
        }
        if !allow_refusal {
            continue;
        }
        let Some(class) = super::classify::classify_launch_region(line, 1) else {
            continue;
        };
        let at_ms = response_time_ms(line, runtime, observed_ms);
        let mut evidence = line.to_owned();
        while let Some((_, next)) = lines.peek() {
            if is_zai_success(runtime, next)
                || super::classify::classify_launch_region(next, 1).is_some()
            {
                break;
            }
            evidence.push('\n');
            evidence.push_str(&provider_lines(next));
            lines.next();
        }
        let at = at_ms / 1000;
        if let Some((cooldown, source)) = reset::resolve_cooldown(class, &evidence, at, window) {
            let observation = if source.uses_zai_backoff("zai", class) {
                ZaiObservation::Refusal { at_ms }
            } else {
                ZaiObservation::Cooldown {
                    until: at.saturating_add(cooldown),
                    classification: class,
                    source,
                    account_wide: class == Classification::Exhausted
                        && super::classify::exhaustion_is_account_wide(&evidence),
                }
            };
            events.push((index + 1, observation));
        }
    }
    events
}

/// Record the bad mark `classification` implies for a pool-selected
/// `record` — the shared second half of [`ingest_launch_log`] and the in-run
/// watcher ([`super::live_watch`], #11286), so both apply guard 4 and resolve
/// the horizon identically. `origin` names the evidence in the mark's reason
/// and the operator detail (`"the launch log"`, `"the live launch log"`).
///
/// The cooldown is [`reset::resolve_cooldown`]'s: a reset instant the
/// provider printed in `provider_text`, else the account's configured plan
/// window (`Exhausted` only), else the classification's default.
#[must_use]
pub fn apply_mark(
    workspace: &Path,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    origin: &str,
) -> Option<LaunchFeedback> {
    apply_mark_at(workspace, record, classification, provider_text, origin, bad_marks::epoch_now())
}

/// [`apply_mark`] with the horizon anchored on `evidence_at` — the instant
/// the evidence was first seen — rather than now (#11286). The mark's reset
/// is the absolute `evidence_at + cooldown`, so the same evidence re-read
/// later resolves the same deadline (covered, not rewritten) while stronger
/// evidence still escalates it. A deadline already in the past writes
/// nothing: replaying lapsed evidence never opens a fresh hold.
#[must_use]
pub fn apply_mark_at(
    workspace: &Path,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    origin: &str,
    evidence_at: u64,
) -> Option<LaunchFeedback> {
    apply_resolved_mark(workspace, record, classification, provider_text, origin, evidence_at, None)
}

fn apply_resolved_mark(
    workspace: &Path,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    origin: &str,
    evidence_at: u64,
    zai_mark: Option<Result<Option<BadMark>, String>>,
) -> Option<LaunchFeedback> {
    let provider = record.provider?;
    let account = record.account?;
    let launch_class = record
        .model
        .as_deref()
        .and_then(bad_marks::normalize_model_class);
    // #15572: a weekly/monthly exhaustion belongs to the account, so it is
    // marked account-wide whatever class this launch ran; everything else
    // keeps the launch's class. Same decision as the egress proxy's.
    let model_class = mark_scope_class(classification, provider_text, launch_class.as_deref())
        .map(str::to_string);
    let scope = model_class
        .as_deref()
        .map_or_else(|| "account-wide".to_string(), |class| format!("model class {class}"));

    // Guard 4: a credential/config failure gets no exhaustion horizon.
    if !classification.marks_bad() {
        return Some(LaunchFeedback {
            detail: format!(
                "api-keys pool: {provider}/{account} reported a {} — NOT bad-marked (a \
                 credential/configuration fault is not an exhaustion signal; check the \
                 provider key and the launch flags, e.g. #8438's missing --standalone)",
                classification.label()
            ),
            provider,
            account,
            model_class,
            classification,
            terminal_rate_limit: false,
            mark: None,
        });
    }

    if let Some(result) = zai_mark {
        let (detail, mark) = match result {
            Ok(Some(mark)) => (
                format!("api-keys pool: {provider}/{account} ({scope}) held after {origin}: {}", mark.reason),
                Some(mark),
            ),
            Ok(None) => (
                format!("api-keys pool: {provider}/{account} ({scope}) has no active hold after {origin}"),
                None,
            ),
            Err(error) => (
                format!("api-keys pool: could not bad-mark {provider}/{account}: {error}"),
                None,
            ),
        };
        return Some(LaunchFeedback {
            provider,
            account,
            model_class,
            classification,
            terminal_rate_limit: false,
            mark,
            detail,
        });
    }

    let root = match super::paths::resolve_provider_root(workspace, &provider)
        .map_err(|e| e.to_string())
    {
        Ok(root) => root,
        Err(error) => {
            return Some(LaunchFeedback {
                detail: format!(
                    "api-keys pool: could not bad-mark {provider}/{account} ({scope}) as {}: {error}",
                    classification.label()
                ),
                provider,
                account,
                model_class,
                classification,
                terminal_rate_limit: false,
                mark: None,
            });
        }
    };
    let window = reset::configured_window(
        &root,
        &provider,
        &account,
        &super::limits::ConfiguredLimits::from_workspace(workspace),
    );
    let (cooldown, source) =
        reset::resolve_cooldown(classification, provider_text, evidence_at, window)?;
    let resets_at = evidence_at.saturating_add(cooldown);
    if resets_at <= bad_marks::epoch_now() {
        return Some(LaunchFeedback {
            detail: format!(
                "api-keys pool: {provider}/{account} ({scope}) {} evidence from {origin} implies \
                 a hold that already lapsed — NOT re-marked",
                classification.label()
            ),
            provider,
            account,
            model_class,
            classification,
            terminal_rate_limit: false,
            mark: None,
        });
    }
    let reason =
        format!("{} (classified from {origin}; {})", classification.label(), source.label());
    // #8699 AC2's double-mark guard: the egress proxy (or a concurrent
    // launch on the same account) may already have bad-marked this
    // `(account, class)` pair. `escalate_bad_for_class` skips the write only
    // when that existing mark lasts at least as long as the one this log
    // implies, or is an equally strong duplicate written moments earlier
    // (#9847 — the proxy marks seconds to minutes before this pass runs), and
    // replaces it otherwise — so a proxy's 60s `rate-limited`
    // from a bare 429 is upgraded to the 6h `exhausted` the log proves, and a
    // weaker late signal never shortens a stronger mark. The check and the
    // write share one lock, on the proxied and unproxied paths alike.
    let marked = bad_marks::escalate_bad_until_for_class(
        &root,
        &provider,
        &account,
        &reason,
        resets_at,
        model_class.as_deref(),
    );
    let (detail, mark) = match marked {
        Ok(bad_marks::MarkWrite::Written(mark)) => (
            format!(
                "api-keys pool: bad-marked {provider}/{account} ({scope}) as {} for {cooldown}s \
                 ({}) from {origin}",
                classification.label(),
                source.label()
            ),
            Some(mark),
        ),
        Ok(bad_marks::MarkWrite::AlreadyCovered(existing)) => (
            format!(
                "api-keys pool: {provider}/{account} ({scope}) is already bad-marked ({}) at \
                 least as long as a {cooldown}s {} mark — skipping a duplicate mark from \
                 {origin} (likely already marked at the egress proxy, #8699, or in-run, #11286)",
                existing.reason,
                classification.label()
            ),
            Some(existing),
        ),
        Err(error) => (
            format!(
                "api-keys pool: could not bad-mark {provider}/{account} ({scope}) as {}: {error}",
                classification.label()
            ),
            None,
        ),
    };
    Some(LaunchFeedback {
        provider,
        account,
        model_class,
        classification,
        terminal_rate_limit: false,
        mark,
        detail,
    })
}

/// Filesystem wrapper over [`ingest_launch_log`] for a caller that holds a log
/// *path*. An unreadable log is "no opinion", never a failure.
#[must_use]
pub fn ingest_launch_log_at(
    workspace: &Path,
    log_path: &Path,
    anchor: &str,
    exit_code: Option<i32>,
) -> Option<LaunchFeedback> {
    ingest_launch_log_at_since(workspace, log_path, anchor, exit_code, None)
}

/// Filesystem wrapper over [`ingest_launch_log_since`].
#[must_use]
pub fn ingest_launch_log_at_since(
    workspace: &Path,
    log_path: &Path,
    anchor: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    let contents = std::fs::read_to_string(log_path).ok()?;
    ingest_launch_log_since(workspace, &contents, anchor, exit_code, evidence_at)
}

#[cfg(test)]
#[path = "ingest_tests.rs"]
mod tests;
