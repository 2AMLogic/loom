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
//!    quotes. It is evidence the key works: the requests its log shows the
//!    provider admitted restart a Z.ai key's local backoff (#16600), and
//!    nothing else is written for it.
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

use super::bad_marks::{self, backoff, backoff::Logged, BadMark};
use super::classify::{
    classify, json_event_kind, mark_scope_class, provider_lines, rate_limit_is_terminal,
    Classification, EventKind,
};
use super::reset;

/// The line the egress proxy writes into a launch's log when the launch
/// ends: its presence is how the exit pass knows the proxy saw the launch.
const USAGE_MARKER_PREFIX: &str = crate::worker_spawn::egress_proxy::registry::USAGE_MARKER_PREFIX;

/// Prefix of the line `worker_spawn::run` writes before handing off to a
/// native harness. Everything after it is one JSON object.
pub const LAUNCH_RECORD_PREFIX: &str = "# LOOM_LAUNCH ";

/// The parts of a `# LOOM_LAUNCH` record this module acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRecord {
    /// Harness named by the selected launch record.
    pub runtime: Option<String>,
    /// `credentialSource`: `pool`, `env`, `gateway` (#9473) or `none`.
    pub credential_source: String,
    /// `credentialProvider` — the **pool namespace** (`zai`), not the
    /// harness-facing provider id (`zai-coding-plan`).
    pub provider: Option<String>,
    /// `credentialAccount` — an account name, never key material.
    pub account: Option<String>,
    /// The resolved model, used to scope a mark to one model class.
    pub model: Option<String>,
    /// `credentialPool` — which pool the account was selected from
    /// ([`super::fleet::ORIGIN_SHARED`] / [`super::fleet::ORIGIN_WORKSPACE`]).
    /// `None` on a record written before the field existed (#16597).
    pub pool_origin: Option<String>,
}

impl LaunchRecord {
    /// The pool this launch's account came from (#16597): the one its record
    /// names, never whichever pool holds the name today.
    fn site(&self, workspace: &Path) -> Result<super::fleet::Site, String> {
        super::fleet::Site::for_origin(
            workspace,
            self.provider.as_deref().unwrap_or_default(),
            self.account.as_deref().unwrap_or_default(),
            self.pool_origin.as_deref(),
        )
    }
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
        credential_source: string("credentialSource").unwrap_or_default(),
        provider: string("credentialProvider"),
        account: string("credentialAccount"),
        model: string("model"),
        pool_origin: string("credentialPool"),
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
    classify_launch_with_evidence(contents, anchor, exit_code)
        .map(|(record, classification, ..)| (record, classification))
}

/// The launch's classification with the two texts behind it: its provider
/// lines ([`provider_lines`], the reset-horizon evidence) and its raw output
/// in order, which [`classify::rate_limit_is_terminal`] reads.
fn classify_launch_with_evidence<'a>(
    contents: &'a str,
    anchor: &str,
    exit_code: Option<i32>,
) -> Option<(LaunchRecord, Classification, String, &'a str)> {
    // Guard 3: a completed run is not evidence about an allowance.
    if exit_code == Some(0) {
        return None;
    }
    let (record, output) = selected_launch(contents, anchor)?;
    // Guard 5: classification, reset and scope all use this launch's provider lines.
    let provider_text = provider_lines(output);
    let classification =
        super::classify::classify_provider_lines(&provider_text, exit_code.unwrap_or(1))?;
    Some((record, classification, provider_text, output))
}

/// The launch `anchor` selects, under guards 1, 2 and 5's anchoring only:
/// Loom's own last `# LOOM_LAUNCH` record in the region, when it names a
/// pool-selected credential, and the output that follows it. Guard 3 is the
/// caller's: a completed run is never marked, but its output is still read
/// ([`logged_events`]).
fn selected_launch<'a>(contents: &'a str, anchor: &str) -> Option<(LaunchRecord, &'a str)> {
    let region = region_after(contents, anchor)?;
    // Guard 2 + 1: Loom's own record, and only a pool-selected credential.
    let (body, output) = last_launch_record_and_output(region)?;
    let record = credential_fields(body)?;
    if !record.is_pool_selected() || record.provider.is_none() || record.account.is_none() {
        return None;
    }
    Some((record, output))
}

/// What one launch's log says the provider did with the requests it made on
/// the launch's pool key, for the key's local backoff (#16600): the log is
/// the only observer of a launch the egress proxy did not cover.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LoggedEvents {
    /// In the log's order, which is the order they happened in.
    events: Vec<Logged>,
    /// Rate-limit evidence that names no instant: an error event with no
    /// `timestamp`, a raw error body, a retry banner in prose.
    unstamped: usize,
}

impl LoggedEvents {
    /// The log's last refusal, when every rate-limit signal in the log is a
    /// refusal the harness stamped: the ladder counts what it can tell apart.
    pub(crate) fn identifiable(&self) -> Option<u64> {
        if self.unstamped > 0 {
            return None;
        }
        self.events.iter().rev().find_map(|event| match *event {
            Logged::Refused { at_ms } => Some(at_ms),
            Logged::Admitted { .. } => None,
        })
    }

    pub(crate) fn events(&self) -> &[Logged] {
        &self.events
    }

    /// The requests the provider admitted, in the log's order.
    pub(crate) fn admissions(&self) -> Vec<Logged> {
        self.events
            .iter()
            .copied()
            .filter(|event| matches!(event, Logged::Admitted { .. }))
            .collect()
    }
}

/// [`LoggedEvents`] for a launch the egress proxy did not cover. A launch it
/// did cover reports nothing: the proxy saw each response once and records
/// the launch itself, so the log's copy of its events would count twice.
pub(crate) fn launch_events(output: &str) -> LoggedEvents {
    let proxied = output
        .lines()
        .any(|line| line.trim_start().starts_with(USAGE_MARKER_PREFIX));
    if proxied {
        LoggedEvents::default()
    } else {
        logged_events(output)
    }
}

/// Read a launch's output for the events its harness stamped, in order.
/// Only what the provider or the harness wrote is read, never the agent's:
/// an admission is an event that is itself the model's output — OpenCode's
/// text, reasoning, tool and completed-step events, the ones that show the
/// model resumed (#16599) — or Pi's completed assistant message; its payload
/// is not read. A refusal is a rate-limit error event, which classifies
/// [`Classification::RateLimited`] on its own. Each is placed by the
/// harness's own `timestamp`, Unix milliseconds; one without it cannot be
/// told from a replay and leaves the ladder alone.
fn logged_events(output: &str) -> LoggedEvents {
    let mut logged = LoggedEvents::default();
    for line in output.lines() {
        let line = line.trim();
        if line.starts_with(USAGE_MARKER_PREFIX) {
            continue;
        }
        let event = line
            .starts_with('{')
            .then_some(line)
            .and_then(|line| serde_json::from_str::<Value>(line).ok());
        let stamp = || event.as_ref().and_then(|event| stamped(event, "timestamp"));
        match event.as_ref().and_then(json_event_kind) {
            Some(EventKind::ModelOutput) => {
                if let Some(at_ms) = stamp() {
                    logged.events.push(Logged::Admitted { at_ms });
                }
            }
            Some(EventKind::Metadata) => {
                if let Some(at_ms) = event.as_ref().and_then(pi_admission) {
                    logged.events.push(Logged::Admitted { at_ms });
                }
            }
            _ if classify(line, 1) == Some(Classification::RateLimited) => {
                // Guard 5: only an event, never prose or a raw body, is the
                // harness's record of one response.
                match (event.as_ref(), stamp()) {
                    (Some(event), Some(at_ms))
                        if event.get("type").and_then(Value::as_str) == Some("error") =>
                    {
                        logged.events.push(Logged::Refused { at_ms });
                    }
                    _ => logged.unstamped += 1,
                }
            }
            _ => {}
        }
    }
    logged
}

/// A top-level field of `event` read as the harness's clock: a whole number
/// of Unix milliseconds.
fn stamped(event: &Value, field: &str) -> Option<u64> {
    event.get(field).and_then(Value::as_u64)
}

/// Pi's `--mode json` stream: a completed assistant message is a
/// `message_end` event whose `message` carries the role, the usage and its
/// own `timestamp` (Unix milliseconds) — the shape `pi_usage` reads. An
/// aborted or errored request can end the same way having used nothing, so
/// only a message that reports usage is an admission.
fn pi_admission(event: &Value) -> Option<u64> {
    if !matches!(event.get("type").and_then(Value::as_str), Some("message_end" | "message-end")) {
        return None;
    }
    let message = event.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let used = ["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .any(|counter| {
            message
                .get("usage")
                .and_then(|usage| usage.get(counter))
                .and_then(Value::as_f64)
                .is_some_and(|tokens| tokens > 0.0)
        });
    used.then(|| stamped(message, "timestamp")).flatten()
}

/// The hook: classify `contents` and, when it names a pool account that ran
/// out, record the bad mark. Returns what happened, or `None` for no opinion.
///
/// `workspace` is the workspace whose effective pool the launch selected from
/// — the same path `select_api_key` was given, resolved here through
/// [`super::fleet::Site::resolve`] so the mark lands in the pool the spawn
/// actually used (per-repo pool first, then the shared machine pool).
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
///
/// A proxied launch's own refusal outranks both (#16597): when its egress
/// proxy bad-marked, the usage marker it wrote at launch end carries the
/// instant the provider answered, and that is the instant used — exact where
/// the watcher's is a tick late and `None` is the exit time. The mark is then
/// ordered against the release of its scope by when the failure really
/// happened, so a success the proxy saw after it is not undone by this pass.
#[must_use]
pub fn ingest_launch_log_since(
    workspace: &Path,
    contents: &str,
    anchor: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    // Guard 3: a completed run is never marked — and is evidence the key
    // works (#16600).
    if exit_code == Some(0) {
        if let Some((record, admissions)) = completed_admissions(contents, anchor) {
            if let Ok(site) = record.site(workspace) {
                note_admissions(&site, &record, &admissions);
            }
        }
        return None;
    }
    let (record, classification, provider_text, output) =
        classify_launch_with_evidence(contents, anchor, exit_code)?;
    // `classify_launch_with_evidence` returned a pool-selected record, which
    // always names its provider and account.
    let provider = record.provider.clone()?;
    let account = record.account.clone()?;
    // Guard 4 reads no pool, so it is answered before the pool is.
    if let Some(feedback) = credential_fault(&record, classification, &provider_text) {
        return Some(feedback);
    }
    match record.site(workspace) {
        Ok(site) => {
            ingest_classified(&site, record, classification, &provider_text, output, evidence_at)
        }
        Err(error) => Some(unmarked(
            &provider,
            &account,
            mark_scope(&record, classification, &provider_text),
            classification,
            format!(
                "api-keys pool: could not bad-mark {provider}/{account} ({}) as {}: {error}",
                scope_text(mark_scope(&record, classification, &provider_text).as_deref()),
                classification.label()
            ),
        )),
    }
}

/// [`ingest_launch_log_since`] over an already-resolved [`super::fleet::Site`].
#[must_use]
pub fn ingest_launch_log_in(
    site: &super::fleet::Site,
    contents: &str,
    anchor: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    // Guard 3, as [`ingest_launch_log_since`] keeps it.
    if exit_code == Some(0) {
        if let Some((record, admissions)) = completed_admissions(contents, anchor) {
            note_admissions(site, &record, &admissions);
        }
        return None;
    }
    let (record, classification, provider_text, output) =
        classify_launch_with_evidence(contents, anchor, exit_code)?;
    ingest_classified(site, record, classification, &provider_text, output, evidence_at)
}

/// [`ingest_launch_log_since`] once the log is classified. `evidence_at` is
/// the caller's instant for the evidence, if it has one.
fn ingest_classified(
    site: &super::fleet::Site,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    output: &str,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    // Only OpenCode's stream has the event shapes the ordered scan understands.
    let terminal_rate_limit = classification == Classification::RateLimited
        && record.runtime.as_deref() == Some("opencode")
        && rate_limit_is_terminal(output);
    let proxy_at = proxy_observed_at(output);
    // #16600: a launch the proxy did not cover reports its own refusals and
    // admissions, which the ladder then sizes in event time.
    let logged = launch_events(output);
    let mut feedback = apply_mark_sized(
        site,
        record,
        classification,
        provider_text,
        "the launch log",
        proxy_at
            .or(evidence_at)
            .unwrap_or_else(bad_marks::epoch_now),
        proxy_at,
        &logged,
    )?;
    feedback.terminal_rate_limit = terminal_rate_limit;
    Some(feedback)
}

/// The launch a completed run leaves, when its log reports requests the
/// provider admitted on a Z.ai pool key: the record, and the admissions.
fn completed_admissions(contents: &str, anchor: &str) -> Option<(LaunchRecord, Vec<Logged>)> {
    let (record, output) = selected_launch(contents, anchor)?;
    if record.provider.as_deref() != Some(backoff::PROVIDER) {
        return None;
    }
    let admissions = launch_events(output).admissions();
    (!admissions.is_empty()).then_some((record, admissions))
}

/// #16600, the log-side half of "a successful provider request on the key
/// resets its streak": the admissions a completed run's log reports restart
/// the key's ladder ([`backoff::logged`]), as the proxy's 2xx does — on the
/// launch's class, the one its admitted requests ran on (#17764). Only the
/// streak and the ladder's own holds on that class: no mark of another
/// writer is touched, and the fleet hears nothing.
fn note_admissions(site: &super::fleet::Site, record: &LaunchRecord, admissions: &[Logged]) {
    let Some(account) = record.account.as_deref() else {
        return;
    };
    let class = record
        .model
        .as_deref()
        .and_then(bad_marks::normalize_model_class);
    let reason = format!(
        "{} (classified from the launch log; {})",
        Classification::RateLimited.label(),
        backoff::LABEL
    );
    if let Err(error) = backoff::logged(&site.root, account, class.as_deref(), admissions, &reason)
    {
        log::warn!(
            "api-keys pool: {}/{account} has no usable local backoff state ({error}); the \
             admissions of a completed run are not recorded",
            backoff::PROVIDER
        );
    }
}

/// When this launch's own egress proxy saw the provider refuse a request
/// (#16597): the `bad_marked_at` of the usage marker the proxy writes into
/// the launch log when the launch ends. `None` when the launch was not
/// proxied, or its proxy marked nothing.
#[must_use]
fn proxy_observed_at(output: &str) -> Option<u64> {
    let marker = output.lines().rev().find(|line| {
        line.starts_with(crate::worker_spawn::egress_proxy::registry::USAGE_MARKER_PREFIX)
    })?;
    marker
        .split_whitespace()
        .find_map(|token| token.strip_prefix("bad_marked_at="))
        .and_then(|at| at.parse().ok())
        .filter(|at| *at > 0)
}

/// The class a signal for `record` is scoped to: #15572's decision, that a
/// weekly/monthly exhaustion belongs to the account whatever class this launch
/// ran, and everything else keeps the launch's class. The egress proxy makes
/// the same call.
fn mark_scope(
    record: &LaunchRecord,
    classification: Classification,
    provider_text: &str,
) -> Option<String> {
    let launch_class = record
        .model
        .as_deref()
        .and_then(bad_marks::normalize_model_class);
    mark_scope_class(classification, provider_text, launch_class.as_deref()).map(str::to_string)
}

/// A mark scope as an operator reads it: `model class glm-5.3-flash`, or
/// `account-wide`.
fn scope_text(model_class: Option<&str>) -> String {
    model_class.map_or_else(|| "account-wide".to_string(), |class| format!("model class {class}"))
}

/// Guard 4 from the module docs, ahead of any pool read: a credential or
/// configuration fault is reported and **never** marked, whether or not the
/// pool can be read. `None` when `classification` is a quota signal.
#[must_use]
fn credential_fault(
    record: &LaunchRecord,
    classification: Classification,
    provider_text: &str,
) -> Option<LaunchFeedback> {
    if classification.marks_bad() {
        return None;
    }
    let provider = record.provider.as_deref()?;
    let account = record.account.as_deref()?;
    Some(unmarked(
        provider,
        account,
        mark_scope(record, classification, provider_text),
        classification,
        format!(
            "api-keys pool: {provider}/{account} reported a {} — NOT bad-marked (a \
             credential/configuration fault is not an exhaustion signal; check the provider key \
             and the launch flags, e.g. #8438's missing --standalone)",
            classification.label()
        ),
    ))
}

/// A feedback that marks nothing: the classification is still reported, so the
/// caller can log why.
fn unmarked(
    provider: &str,
    account: &str,
    model_class: Option<String>,
    classification: Classification,
    detail: String,
) -> LaunchFeedback {
    LaunchFeedback {
        detail,
        provider: provider.to_string(),
        account: account.to_string(),
        model_class,
        classification,
        terminal_rate_limit: false,
        mark: None,
    }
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
///
/// `evidence_at` is also the instant the mark is ordered by against a later
/// release of its scope (#16597, [`apply_mark_in`]).
#[must_use]
pub fn apply_mark_at(
    workspace: &Path,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    origin: &str,
    evidence_at: u64,
) -> Option<LaunchFeedback> {
    // The record names its provider and account: `classify_launch_with_evidence`
    // and the in-run watcher only hand over pool-selected records.
    let provider = record.provider.clone()?;
    let account = record.account.clone()?;
    if let Some(feedback) = credential_fault(&record, classification, provider_text) {
        return Some(feedback);
    }
    match record.site(workspace) {
        Ok(site) => {
            apply_mark_in(&site, record, classification, provider_text, origin, evidence_at)
        }
        Err(error) => Some(unmarked(
            &provider,
            &account,
            mark_scope(&record, classification, provider_text),
            classification,
            format!(
                "api-keys pool: could not bad-mark {provider}/{account} ({}) as {}: {error}",
                scope_text(mark_scope(&record, classification, provider_text).as_deref()),
                classification.label()
            ),
        )),
    }
}

/// [`apply_mark_at`] over an already-resolved [`super::fleet::Site`].
///
/// What this does with the evidence, in order: apply guard 4 (a credential
/// fault is never an exhaustion signal), resolve the deadline, write the mark
/// unless an active one already covers it or the scope has been released
/// since the evidence was seen (#16597), and — for a fleet-shared pool — tell
/// the captain, so the next host skips the key without a failed launch of its
/// own. The publication is handed off ([`super::fleet::Delivery::Detached`]):
/// this runs on the daemon's reaper and role ticks, which must not wait on the
/// captain, and the mark is this host's whether or not the captain hears of it.
#[must_use]
pub fn apply_mark_in(
    site: &super::fleet::Site,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    origin: &str,
    evidence_at: u64,
) -> Option<LaunchFeedback> {
    apply_mark_sized(
        site,
        record,
        classification,
        provider_text,
        origin,
        evidence_at,
        None,
        &LoggedEvents::default(),
    )
}

/// [`apply_mark_in`], and — when the evidence is a proxied launch's Z.ai rate
/// limit, last seen by its proxy at `proxy_at` — the hold is the one the
/// proxy recorded for that response ([`backoff::replay`], #16600): the
/// refusal is counted once, and a hold that lapsed, was proved over, or was
/// let go is not brought back.
///
/// For a launch no proxy covered, `logged` is what its log says the provider
/// did ([`launch_events`]): an unproxied Z.ai rate limit is sized by the
/// ladder from those events ([`log_ladder`], #16600).
#[allow(clippy::too_many_arguments)]
fn apply_mark_sized(
    site: &super::fleet::Site,
    record: LaunchRecord,
    classification: Classification,
    provider_text: &str,
    origin: &str,
    evidence_at: u64,
    proxy_at: Option<u64>,
    logged: &LoggedEvents,
) -> Option<LaunchFeedback> {
    // Guard 4: a credential/config failure gets no exhaustion horizon.
    if let Some(feedback) = credential_fault(&record, classification, provider_text) {
        return Some(feedback);
    }
    let model_class = mark_scope(&record, classification, provider_text);
    let scope = scope_text(model_class.as_deref());
    let provider = record.provider?;
    let account = record.account?;

    let root = &site.root;
    let reason =
        |label: &str| format!("{} (classified from {origin}; {label})", classification.label());
    let not_remarked = |why: String| {
        Some(unmarked(
            &provider,
            &account,
            model_class.clone(),
            classification,
            format!(
                "api-keys pool: {provider}/{account} ({scope}) {} evidence from {origin} {why} — \
                 NOT re-marked",
                classification.label()
            ),
        ))
    };
    // #16600: a proxied launch's Z.ai rate limit was seen, and sized, by its
    // proxy, one response at a time. This pass knows only the last of those
    // responses' second, and the whole launch's text — which may carry a
    // directive from an earlier response. So the proxy's record of that
    // response is what this pass asks for again, never a horizon resolved
    // from the rest of the launch.
    let mut ladder_held = None;
    if let Some(at) = proxy_at
        .filter(|_| provider == backoff::PROVIDER && classification == Classification::RateLimited)
    {
        match backoff::replay(root, &account, at, &reason(backoff::LABEL)).map(|r| r.outcome) {
            Ok(backoff::Outcome::Held { mark, cooldown }) => ladder_held = Some((mark, cooldown)),
            Ok(backoff::Outcome::Lapsed { cooldown }) => {
                return not_remarked(format!(
                    "replays a refusal the egress proxy held for {cooldown}s ({}), a hold that \
                     already lapsed",
                    backoff::LABEL
                ));
            }
            Ok(backoff::Outcome::ProvedOver) => {
                return not_remarked(format!(
                    "replays a refusal seen at {at}, before the provider admitted a request on \
                     the key (#16597)"
                ));
            }
            Ok(backoff::Outcome::Evicted) => {
                return not_remarked(
                    "replays a refusal older than every one the key's backoff streak still \
                     counts, which hold it at least as long"
                        .to_string(),
                );
            }
            Ok(backoff::Outcome::Uninvolved) => {
                match backoff::marked_elsewhere(root, &account, at) {
                    Ok(true) => {
                        return not_remarked(format!(
                            "replays a response the egress proxy already marked at {at} with \
                             that response's own horizon"
                        ));
                    }
                    Ok(false) => {}
                    Err(error) => log::warn!(
                        "api-keys pool: {provider}/{account} ({scope}) marks unreadable \
                         ({error}); holding for the default cooldown"
                    ),
                }
            }
            Err(error) => log::warn!(
                "api-keys pool: {provider}/{account} ({scope}) has no usable local backoff \
                 state ({error}); holding for the default cooldown instead"
            ),
        }
    }
    let held = match ladder_held {
        Some((mark, cooldown)) => Some((Ok(mark), cooldown, backoff::LABEL)),
        None => {
            let configured = super::limits::ConfiguredLimits::from_workspace(&site.workspace);
            let window = reset::configured_window(root, &provider, &account, &configured);
            let (cooldown, source) =
                reset::resolve_cooldown(classification, provider_text, evidence_at, window)?;
            // #16600: what the launch's own log told the ladder, for a launch
            // no proxy covered.
            match log_ladder(
                site,
                &provider,
                &account,
                model_class.as_deref(),
                classification,
                source,
                logged,
                &reason(backoff::LABEL),
            ) {
                LogLadder::Held {
                    mark,
                    cooldown,
                    resized,
                } => {
                    // Other classes' refusals a late one moved up a step hold
                    // longer now, as at the proxy.
                    for write in &resized {
                        if let bad_marks::MarkWrite::Written(moved) = write {
                            super::fleet::publish_mark(
                                site,
                                &provider,
                                moved,
                                classification,
                                super::fleet::Delivery::Detached,
                            );
                        }
                    }
                    Some((mark, cooldown, backoff::LABEL))
                }
                LogLadder::NotHeld(why) => return not_remarked(why),
                LogLadder::Flat => {
                    // The flat hold, as it was asked for before the ladder: anchored
                    // on the evidence, and not at all once it has lapsed.
                    //
                    // #8699 AC2's double-mark guard: the egress proxy (or a
                    // concurrent launch on the same account) may already have
                    // bad-marked this `(account, class)` pair.
                    // `escalate_bad_until_for_class` skips the write only when that
                    // existing mark lasts at least as long as the one this log
                    // implies, or is an equally strong duplicate written moments
                    // earlier (#9847 — the proxy marks seconds to minutes before this
                    // pass runs), and replaces it otherwise — so a proxy's 60s
                    // `rate-limited` from a bare 429 is upgraded to the 6h
                    // `exhausted` the log proves, and a weaker late signal never
                    // shortens a stronger mark. The check and the write share one
                    // lock, on the proxied and unproxied paths alike.
                    let resets_at = evidence_at.saturating_add(cooldown);
                    (resets_at > bad_marks::epoch_now()).then(|| {
                        (
                            bad_marks::escalate_bad_until_for_class(
                                root,
                                &provider,
                                &account,
                                &reason(source.label()),
                                resets_at,
                                model_class.as_deref(),
                                evidence_at,
                            ),
                            cooldown,
                            source.label(),
                        )
                    })
                }
            }
        }
    };
    let Some((marked, cooldown, source_label)) = held else {
        return not_remarked("implies a hold that already lapsed".to_string());
    };
    let (detail, mark) = match &marked {
        Ok(bad_marks::MarkWrite::Written(mark)) => (
            format!(
                "api-keys pool: bad-marked {provider}/{account} ({scope}) as {} for {cooldown}s \
                 ({source_label}) from {origin}",
                classification.label()
            ),
            Some(mark.clone()),
        ),
        Ok(bad_marks::MarkWrite::AlreadyCovered(existing)) => (
            format!(
                "api-keys pool: {provider}/{account} ({scope}) is already bad-marked ({}) at \
                 least as long as a {cooldown}s {} mark — skipping a duplicate mark from \
                 {origin} (likely already marked at the egress proxy, #8699, or in-run, #11286)",
                existing.reason,
                classification.label()
            ),
            Some(existing.clone()),
        ),
        Ok(bad_marks::MarkWrite::Superseded(release)) => (
            format!(
                "api-keys pool: {provider}/{account} ({scope}) {} evidence from {origin} was \
                 seen at {evidence_at}, before this host released the key at {} — NOT \
                 re-marked (#16597)",
                classification.label(),
                release.released_at
            ),
            None,
        ),
        Err(error) => (
            format!(
                "api-keys pool: could not bad-mark {provider}/{account} ({scope}) as {}: {error}",
                classification.label()
            ),
            None,
        ),
    };
    // #16597: a mark this host has just written is news for the fleet; one an
    // active mark already covered was news when that mark was written.
    if let Ok(bad_marks::MarkWrite::Written(written)) = &marked {
        super::fleet::publish_mark(
            site,
            &provider,
            written,
            classification,
            super::fleet::Delivery::Detached,
        );
    }
    Some(LaunchFeedback {
        detail,
        provider,
        account,
        model_class,
        classification,
        terminal_rate_limit: false,
        mark,
    })
}

/// What the local backoff says about a launch log the egress proxy did not
/// cover (#16600).
enum LogLadder {
    /// The hold for the log's last refusal: the store's answer for its
    /// class, the refusal's own hold, and other classes' holds a late
    /// refusal moved up a step.
    Held {
        mark: Result<bad_marks::MarkWrite, String>,
        cooldown: u64,
        resized: Vec<bad_marks::MarkWrite>,
    },
    /// Nothing is held for that refusal; why, for the operator's line.
    NotHeld(String),
    /// The ladder did not size it: the flat hold is asked for as before.
    Flat,
}

/// #16600, the launch-log ingest path: an unproxied launch's plain Z.ai rate
/// limit is sized by the key's ladder from what its log reports, in one pool
/// update ([`backoff::logged`]).
///
/// The ladder sizes the refusal when [`backoff::applies`] says so and every
/// rate-limit signal in the log is a refusal the harness stamped
/// ([`LoggedEvents::identifiable`]); what is reported is then the log's last
/// refusal's hold. Otherwise the refusals are not the ladder's — a provider
/// deadline keeps its own length, and evidence that names no instant cannot
/// be told from a replay — but the admissions are still news for the streak
/// whatever the log classifies as: a request the provider admitted starts
/// its class's ladder again. A backoff state that cannot be read or written
/// costs the ladder, never the hold: the flat default stands in.
#[allow(clippy::too_many_arguments)]
fn log_ladder(
    site: &super::fleet::Site,
    provider: &str,
    account: &str,
    model_class: Option<&str>,
    classification: Classification,
    source: reset::CooldownSource,
    logged: &LoggedEvents,
    reason: &str,
) -> LogLadder {
    if provider != backoff::PROVIDER {
        return LogLadder::Flat;
    }
    let Some(last) = logged
        .identifiable()
        .filter(|_| backoff::applies(provider, classification, source))
    else {
        let admissions = logged.admissions();
        if !admissions.is_empty() {
            if let Err(error) =
                backoff::logged(&site.root, account, model_class, &admissions, reason)
            {
                log::warn!(
                    "api-keys pool: {provider}/{account} has no usable local backoff state \
                     ({error}); the admissions its launch log reports are not recorded"
                );
            }
        }
        return LogLadder::Flat;
    };
    let unusable = |what: &str| {
        log::warn!(
            "api-keys pool: {provider}/{account} {what}; holding for the default cooldown instead"
        );
        LogLadder::Flat
    };
    match backoff::logged(&site.root, account, model_class, logged.events(), reason) {
        Ok(Some(refused)) => match refused.outcome {
            backoff::Outcome::Held { mark, cooldown } => LogLadder::Held {
                mark: Ok(mark),
                cooldown,
                resized: refused.resized,
            },
            backoff::Outcome::Lapsed { cooldown } => LogLadder::NotHeld(format!(
                "quotes a refusal seen at {}, held for {cooldown}s ({}) — a hold that already \
                 lapsed",
                last / 1000,
                backoff::LABEL
            )),
            backoff::Outcome::ProvedOver => LogLadder::NotHeld(format!(
                "quotes a refusal seen at {}, before the provider admitted a request on the key",
                last / 1000
            )),
            backoff::Outcome::Evicted => LogLadder::NotHeld(
                "quotes a refusal older than every one the key's backoff streak still counts, \
                 which hold it at least as long"
                    .to_string(),
            ),
            backoff::Outcome::Uninvolved => {
                unusable("has no local backoff record of the refusal its launch log quotes")
            }
        },
        // An account no longer registered: the flat write reports that.
        Ok(None) => LogLadder::Flat,
        Err(error) => unusable(&format!("has no usable local backoff state ({error})")),
    }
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
