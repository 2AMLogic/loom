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
//! 3. **Pi can exit zero after a provider refusal.** The terminal assistant
//!    error identifies a specific Z.ai request. On a successful launch,
//!    generic retry banners can only refine an already recorded refusal.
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

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use super::bad_marks::{self, BadMark, RefusalObservation};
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
    /// Registration selected for the request. Name-only legacy logs belong to generation zero.
    pub generation: uuid::Uuid,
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
        launch_id: string("launchId"),
        generation: match value.get("credentialGeneration") {
            None => uuid::Uuid::nil(),
            Some(id) => uuid::Uuid::parse_str(id.as_str()?).ok()?,
        },
        credential_proxied: value["credentialProxied"].as_bool().unwrap_or(false),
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
    if exit_code == Some(0) {
        return None;
    }
    let (record, _, output) = pool_launch(region_after(contents, anchor)?)?;
    let class = super::classify::classify_provider_lines(
        &provider_lines(&decoded_log(&record, output)),
        exit_code.unwrap_or(1),
    )?;
    Some((record, class))
}

/// Select one pool launch and only the evidence following its record.
fn pool_launch(region: &str) -> Option<(LaunchRecord, &str, &str)> {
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
    ingest_launch_region(
        workspace,
        region_after(contents, anchor)?,
        anchor,
        exit_code,
        evidence_at,
        None,
        &[],
    )
}

pub(crate) fn ingest_launch_log_from_file(
    workspace: &Path,
    contents: &str,
    log_path: &Path,
    anchor: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    ingest_launch_region(
        workspace,
        region_after(contents, anchor)?,
        anchor,
        exit_code,
        evidence_at,
        Some(log_path),
        &[],
    )
}

/// Ingest an already bounded dispatch section. Its identity still distinguishes
/// older launch records even though their dispatch header is outside the section.
pub(crate) fn ingest_launch_region(
    workspace: &Path,
    region: &str,
    dispatch: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
    log_path: Option<&Path>,
    pending: &[Arc<ZaiLiveEvidence>],
) -> Option<LaunchFeedback> {
    ingest_with_site(region, dispatch, exit_code, evidence_at, log_path, pending, |record| {
        record.site(workspace)
    })
}

/// Ingest into the pool that the caller already resolved for this launch.
pub fn ingest_launch_log_in(
    site: &super::fleet::Site,
    contents: &str,
    anchor: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
) -> Option<LaunchFeedback> {
    ingest_with_site(
        region_after(contents, anchor)?,
        anchor,
        exit_code,
        evidence_at,
        None,
        &[],
        |_| Ok(site.clone()),
    )
}

fn ingest_with_site(
    region: &str,
    dispatch: &str,
    exit_code: Option<i32>,
    evidence_at: Option<u64>,
    log_path: Option<&Path>,
    pending: &[Arc<ZaiLiveEvidence>],
    resolve: impl FnOnce(&LaunchRecord) -> Result<super::fleet::Site, String>,
) -> Option<LaunchFeedback> {
    let (record, body, output) = pool_launch(region)?;
    let provider = record.provider.as_deref()?;
    let account = record.account.as_deref()?;
    let observation = match exit_code {
        Some(0) if provider != "zai" => return None,
        Some(0) => RefusalObservation::RefineOnly,
        _ => RefusalObservation::New,
    };
    let decoded = decoded_log(&record, output);
    let provider_text = provider_lines(&decoded);
    let classification = (exit_code != Some(0))
        .then(|| super::classify::classify_provider_lines(&provider_text, exit_code.unwrap_or(1)))
        .flatten();
    let proxy_at = proxy_observed_at(output);
    let observed_ms = proxy_at
        .or(evidence_at)
        .map_or_else(bad_marks::epoch_now_ms, |s| s.saturating_mul(1000));
    let terminal = classification == Some(Classification::RateLimited)
        && record.runtime.as_deref() == Some("opencode")
        && rate_limit_is_terminal(&decoded);
    let mut feedback = if provider == "zai" {
        // The final diagnosis determines the feedback. Each distinct
        // provider response contributes its own evidence to the key.
        let result = resolve(&record).and_then(|site| {
            super::fleet::replay_zai_responses(&site);
            bad_marks::check_zai_registration(&site.root, account, record.generation)?;
            if !record.credential_proxied
                && proxy_at.is_none()
                && !output
                    .lines()
                    .take_while(|line| launch_preamble_line(line))
                    .any(proxy_dispatch_line)
            {
                let mut parsed = zai_log_events(
                    output,
                    record.runtime.as_deref(),
                    observation,
                    observed_ms,
                    &mut OpenCodeTurns::default(),
                );
                let launch =
                    zai_launch_id(&record, body, dispatch, || first_zai_event(&record, output));
                // An exit can race a live write. Replay every observed batch
                // in poll order before the final scan fills in missing outcomes.
                parsed.events.splice(
                    ..0,
                    pending
                        .iter()
                        .filter(|batch| batch.launch == launch && batch.record == record)
                        .flat_map(|batch| batch.events.iter().cloned()),
                );
                persist_zai_events(&site, &record, &launch, log_path, &mut parsed.events)?;
            }
            if classification.is_some_and(|c| c.marks_bad()) {
                bad_marks::active_mark_for_class(
                    &site.root,
                    provider,
                    account,
                    record.model.as_deref(),
                    bad_marks::epoch_now(),
                )
            } else {
                Ok(None)
            }
        });
        if let Err(error) = &result {
            log::warn!("api-keys pool: could not record Z.ai launch observations: {error}");
        }
        let class = classification?;
        if let Some(fault) = credential_fault(&record, class, &provider_text) {
            return Some(fault);
        }
        let (detail, mark) = match result {
            Ok(Some(mark)) => (
                format!(
                    "api-keys pool: {provider}/{account} held after the launch log: {}",
                    mark.reason
                ),
                Some(mark),
            ),
            Ok(None) => (
                format!("api-keys pool: {provider}/{account} has no active hold — NOT re-marked"),
                None,
            ),
            Err(error) => {
                (format!("api-keys pool: could not bad-mark {provider}/{account}: {error}"), None)
            }
        };
        let mut feedback =
            unmarked(provider, account, mark_scope(&record, class, &provider_text), class, detail);
        feedback.mark = mark;
        feedback
    } else {
        apply_mark_resolving(
            resolve,
            record,
            classification?,
            &provider_text,
            "the launch log",
            observed_ms / 1000,
        )?
    };
    feedback.terminal_rate_limit = terminal;
    Some(feedback)
}

/// Commit each unproxied response and its cursor together at live and exit time.
fn persist_zai_events(
    site: &super::fleet::Site,
    record: &LaunchRecord,
    launch: &str,
    log_path: Option<&Path>,
    events: &mut [(usize, bad_marks::ZaiObservation)],
) -> Result<Vec<(Classification, bad_marks::MarkWrite)>, String> {
    let root = &site.root;
    let name = record
        .account
        .as_deref()
        .expect("pool_launch requires an account");
    let class = record
        .model
        .as_deref()
        .and_then(bad_marks::normalize_model_class);
    let window = std::cell::LazyCell::new(|| {
        reset::configured_window(
            root,
            "zai",
            name,
            &super::limits::ConfiguredLimits::from_workspace(&site.workspace),
        )
    });
    for (_, event) in &mut *events {
        if let bad_marks::ZaiObservation::LogResponse {
            class: Classification::Exhausted,
            window: configured,
            ..
        } = event
        {
            *configured = *window;
        }
    }
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let launch = bad_marks::LaunchSource {
        id: launch,
        file: log_path,
        retention_secs: crate::worktree_ops::clean::resolve_log_retention_days(&site.workspace)
            .saturating_mul(86400),
    };
    let pending = bad_marks::try_observe_zai_launch(
        root,
        name,
        record.generation,
        class.as_deref(),
        launch,
        events,
    );
    let writes = match pending {
        Ok(Some(writes)) => writes,
        deferred => {
            // Selection reads the same queue even while the writer lock is busy.
            // Keep the first observation time with each staged response.
            bad_marks::stage_launch_responses(
                site,
                name,
                record.generation,
                class.as_deref(),
                launch,
                events,
            )?;
            if let Err(error) = deferred {
                log::warn!("api-keys pool: queued Z.ai launch observations for retry: {error}");
            }
            return Ok(Vec::new());
        }
    };
    for (kind, mark) in &writes.reports {
        super::fleet::publish_mark(site, "zai", mark, *kind, super::fleet::Delivery::Detached);
    }
    Ok(writes.visible)
}

fn first_zai_event<'a>(record: &LaunchRecord, output: &'a str) -> &'a str {
    output
        .lines()
        .find(|line| {
            legacy_success_line(record.runtime.as_deref(), line)
                || super::classify::classify_launch_region(line, 1).is_some()
        })
        .unwrap_or("")
}

fn zai_launch_id<'a, 'b>(
    record: &'a LaunchRecord,
    body: &str,
    anchor: &str,
    first_event: impl FnOnce() -> &'b str,
) -> Cow<'a, str> {
    use sha2::{Digest, Sha256};

    // Preserve the existing cursor identity for records predating launchId.
    record.launch_id.as_deref().map_or_else(
        || Cow::Owned(hex::encode(Sha256::digest(format!("{anchor}\n{body}\n{}", first_event())))),
        Cow::Borrowed,
    )
}

fn launch_preamble_line(line: &str) -> bool {
    line.starts_with("# LOOM_") || line.trim().is_empty()
}

fn proxy_dispatch_line(line: &str) -> bool {
    line.strip_prefix(crate::worker_spawn::egress_proxy::DISPATCH_MARKER_PREFIX)
        .and_then(|fields| fields.split_whitespace().next())
        .is_some_and(|launch| !launch.is_empty())
}

/// After each poll we keep only the response that can receive continuation
/// lines. First observation times live in the pool's saved cursor.
#[derive(Debug)]
pub(crate) struct ZaiLiveLog {
    body: String,
    lines: usize,
    first_event: String,
    pending: String,
    pending_line: usize,
    dirty: bool,
    proxied: bool,
    in_preamble: bool,
    turns: OpenCodeTurns,
}

impl ZaiLiveLog {
    pub(super) fn new(body: String, proxied: bool) -> Self {
        Self {
            body,
            lines: 0,
            first_event: String::new(),
            pending: String::new(),
            pending_line: 0,
            dirty: false,
            proxied,
            in_preamble: true,
            turns: OpenCodeTurns::default(),
        }
    }

    pub(super) fn push_line(&mut self, record: &LaunchRecord, line: &str) {
        self.lines += 1;
        self.in_preamble &= launch_preamble_line(line);
        if self.proxied
            || (self.in_preamble && proxy_dispatch_line(line))
            || proxy_observed_at(line).is_some()
        {
            self.proxied = true;
            self.pending.clear();
            return;
        }
        if record.launch_id.is_none() && self.first_event.is_empty() {
            self.first_event = first_zai_event(record, line).to_owned();
        }
        self.pending.push_str(line);
        self.dirty = true;
    }

    pub(super) fn take_evidence(
        &mut self,
        log_path: &Path,
        record: &LaunchRecord,
        anchor: &str,
    ) -> Option<ZaiLiveEvidence> {
        if self.proxied || !std::mem::take(&mut self.dirty) {
            return None;
        }
        let ZaiLogEvents { mut events, tail } = zai_log_events(
            &self.pending,
            record.runtime.as_deref(),
            RefusalObservation::LiveExhaustion,
            bad_marks::epoch_now_ms(),
            &mut self.turns,
        );
        for (line, _) in &mut events {
            *line += self.pending_line;
        }
        let keep = tail.and_then(|line| {
            let start: usize = self
                .pending
                .split_inclusive('\n')
                .take(line)
                .map(str::len)
                .sum();
            let response = &self.pending[start..];
            (response.len() <= super::live_watch::MAX_READ_PER_POLL as usize)
                .then(|| (self.pending_line + line, response.to_owned()))
        });
        (self.pending_line, self.pending) = keep.unwrap_or_else(|| (self.lines, String::new()));
        (!events.is_empty()).then(|| ZaiLiveEvidence {
            record: record.clone(),
            log_path: log_path.to_owned(),
            launch: zai_launch_id(record, &self.body, anchor, || &self.first_event).into_owned(),
            events,
        })
    }
}

pub(crate) struct ZaiLiveEvidence {
    log_path: std::path::PathBuf,
    record: LaunchRecord,
    launch: String,
    events: Vec<(usize, bad_marks::ZaiObservation)>,
}

impl ZaiLiveEvidence {
    pub(crate) fn try_persist(&self, workspace: &Path) -> Result<Vec<LaunchFeedback>, String> {
        let site = self.record.site(workspace)?;
        super::fleet::replay_zai_responses(&site);
        let mut events = self.events.clone();
        let writes = persist_zai_events(
            &site,
            &self.record,
            &self.launch,
            Some(&self.log_path),
            &mut events,
        )?;
        Ok(writes
            .into_iter()
            .filter_map(|(kind, write)| {
                let bad_marks::MarkWrite::Written(mark) = write else {
                    return None;
                };
                Some(LaunchFeedback {
                    provider: "zai".to_owned(),
                    account: mark.name.clone(),
                    model_class: mark.model_class.clone(),
                    classification: kind,
                    terminal_rate_limit: false,
                    detail: format!("api-keys pool: zai/{} held: {}", mark.name, mark.reason),
                    mark: Some(mark),
                })
            })
            .collect())
    }
}

/// Preserve the identity (and cursor) assigned to launch records predating
/// launchId, even when their first transcript event was a local tool result
/// or a completion with no confirmed provider.
fn legacy_success_line(runtime: Option<&str>, line: &str) -> bool {
    match runtime {
        Some("opencode") => super::classify::is_model_output(line),
        Some("pi") => pi_outcome(line).is_some(),
        _ => false,
    }
}

enum PiOutcome {
    Success { from_zai: bool },
    Error(String),
}

/// Pi repeats the assistant message inside turn_end and agent_end. Only
/// message_end owns the request's outcome. A failed response can contain
/// generated text, so classify only the harness's diagnostic field.
fn pi_outcome(line: &str) -> Option<PiOutcome> {
    let event: Value = serde_json::from_str(line).ok()?;
    let message = &event["message"];
    if event["type"] != "message_end" || message["role"] != "assistant" {
        return None;
    }
    let from_zai = message["provider"] == "zai";
    match message["stopReason"].as_str()? {
        "stop" | "length" | "toolUse" => Some(PiOutcome::Success { from_zai }),
        "error" if from_zai => {
            let error = message["errorMessage"].as_str()?;
            let (status, payload) = error
                .split_once(':')
                .filter(|(status, _)| status.trim().parse::<u16>().is_ok())
                .unwrap_or(("", error));
            // Give the reset parser a complete JSON body on its own line.
            // The status still contributes to refusal classification.
            let evidence = match serde_json::from_str::<Value>(payload) {
                Ok(body @ Value::Object(_)) => format!("Provider error: {status}\n{body}"),
                _ => format!("Provider error: {error}"),
            };
            Some(PiOutcome::Error(evidence))
        }
        _ => None,
    }
}

/// OpenCode emits several parts for one assistant response. Attribute success
/// to its first provider-produced part. A local tool result can arrive much
/// later, including after another launch on this key has been refused.
#[derive(Debug, Default)]
struct OpenCodeTurns {
    messages: std::collections::HashSet<String>,
    // A session's current response may start with a part lacking a message ID.
    // False means we've already observed that response, but lack its ID.
    identified_by_session: std::collections::HashMap<String, bool>,
}

impl OpenCodeTurns {
    fn first_response_part(&mut self, line: &str) -> bool {
        use super::classify::{json_event_kind, EventKind};
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            if !self.identified_by_session.is_empty()
                && (is_http_status_line(line)
                    || super::classify::classify_launch_region(line, 1).is_some())
            {
                self.identified_by_session.clear();
            }
            return false;
        };
        let session = event["sessionID"]
            .as_str()
            .or_else(|| event["part"]["sessionID"].as_str());
        let kind = json_event_kind(&event);
        let part = event["type"].as_str();
        if kind == Some(EventKind::Error) || matches!(part, Some("step_start" | "step-start")) {
            if let Some(id) = session {
                self.identified_by_session.remove(id);
            } else {
                self.identified_by_session.clear();
            }
            return false;
        }
        if kind != Some(EventKind::ModelOutput)
            || matches!(part, Some("tool_result" | "tool-result"))
        {
            return false;
        }
        let session = session.unwrap_or_default().to_owned();
        if let Some(id) = event["part"]["messageID"]
            .as_str()
            .or_else(|| event["messageID"].as_str())
        {
            if !self.messages.insert(id.to_owned()) {
                return false;
            }
            let previous = self.identified_by_session.insert(session, true);
            return previous != Some(false);
        }
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.identified_by_session.entry(session)
        {
            entry.insert(false);
            return true;
        }
        false
    }
}

/// Native event timestamps are epoch milliseconds.
fn native_response_ms(line: &str, runtime: Option<&str>) -> Option<u64> {
    let timestamp = serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|event| match runtime {
            Some("opencode") => event["timestamp"].as_u64(),
            Some("pi") => event["message"]["timestamp"].as_u64(),
            _ => None,
        });
    timestamp.filter(|&t| t > 0 && t <= bad_marks::epoch_now_ms())
}

#[derive(Default)]
struct ZaiLogEvents {
    events: Vec<(usize, bad_marks::ZaiObservation)>,
    tail: Option<usize>,
}

/// Resolve each response with its own continuation lines before moving its
/// launch cursor. A later response cannot inherit an earlier Retry-After.
fn zai_log_events(
    output: &str,
    runtime: Option<&str>,
    observation: RefusalObservation,
    observed_ms: u64,
    turns: &mut OpenCodeTurns,
) -> ZaiLogEvents {
    use bad_marks::ZaiObservation;
    let mut parsed = ZaiLogEvents::default();
    // Undated observations between native timestamps must stay in that
    // interval. Remember the dated positions as the records are decoded.
    let mut anchors = Vec::new();
    let live = observation == RefusalObservation::LiveExhaustion;
    let mut lines = zai_log_records(output)
        .filter(|record| !is_sse_line(&record.text))
        .map(|record| {
            let (native_success, pi_error) = match runtime {
                Some("opencode") => (turns.first_response_part(&record.text), None),
                Some("pi") => match pi_outcome(&record.text) {
                    Some(PiOutcome::Success { from_zai }) => (from_zai, None),
                    Some(PiOutcome::Error(error)) => (false, Some(error)),
                    None => (false, None),
                },
                _ => (false, None),
            };
            let success = record.completed_generation || native_success;
            (record, success, pi_error)
        })
        .peekable();
    while let Some((record, success, pi_error)) = lines.next() {
        let index = record.index;
        let line = &record.text;
        parsed.tail = None;
        let position = parsed.events.len();
        let mut at_ms = || {
            if let Some(native) = native_response_ms(line, runtime) {
                anchors.push((position, native));
                native
            } else {
                observed_ms
            }
        };
        if success {
            parsed.events.push((
                index + 1,
                ZaiObservation::LogSuccess {
                    at_ms: at_ms(),
                    live,
                },
            ));
            continue;
        }
        if record.successful_http {
            // Retain the status and partial body for the next poll. A 2xx
            // body is generation or metadata, never textual refusal evidence.
            if record.incomplete_http && lines.peek().is_none() {
                parsed.tail = Some(index);
                if live {
                    parsed
                        .events
                        .push((index + 1, ZaiObservation::LogSeen { at_ms: at_ms() }));
                }
            }
            continue;
        }
        if let Some(evidence) = pi_error {
            if let Some(class) = super::classify::classify_provider_lines(&evidence, 1)
                .filter(|class| class.marks_bad())
            {
                // Pi's assistant timestamp is when the request began. The
                // terminal error is first known when this event is read.
                anchors.push((position, observed_ms));
                parsed.events.push((
                    index + 1,
                    ZaiObservation::log_refusal(
                        if live {
                            observation
                        } else {
                            RefusalObservation::New
                        },
                        observed_ms,
                        class,
                        &evidence,
                    ),
                ));
            }
            continue;
        }
        let mut awaiting_http_body = is_http_status_line(line);
        if !awaiting_http_body
            && super::classify::event_kind(line) != Some(super::classify::EventKind::Error)
            && super::classify::classify_launch_region(line, 1).is_none()
        {
            continue;
        }
        let mut evidence = provider_lines(line);
        while let Some((next, success, pi_error)) = lines.peek() {
            let next = &next.text;
            if record.framed
                || pi_error.is_some()
                || *success
                || is_http_status_line(next)
                || super::classify::event_kind(next)
                    == Some(super::classify::EventKind::ModelOutput)
            {
                break;
            }
            // A raw JSON body belongs to the preceding HTTP status and headers.
            // A native harness error is a new response, including a 5xx that
            // has no pool classification of its own.
            if awaiting_http_body
                && next.trim_start().starts_with('{')
                && serde_json::from_str::<Value>(next)
                    .is_ok_and(|v| v.is_object() && v.get("type").is_none())
            {
                awaiting_http_body = false;
            } else if super::classify::event_kind(next) == Some(super::classify::EventKind::Error)
                || (!awaiting_http_body
                    && super::classify::classify_launch_region(next, 1).is_some())
            {
                break;
            }
            evidence.push('\n');
            evidence.push_str(&provider_lines(next));
            lines.next();
        }
        if lines.peek().is_none() {
            parsed.tail = Some(index);
        }
        let event = match super::classify::classify_provider_lines(&evidence, 1) {
            Some(Classification::CredentialFailure) => continue,
            Some(class) if !live || class == Classification::Exhausted => {
                ZaiObservation::log_refusal(observation, at_ms(), class, &evidence)
            }
            Some(Classification::RateLimited) if live => ZaiObservation::LogSeen { at_ms: at_ms() },
            None if live && record.incomplete_http => ZaiObservation::LogSeen { at_ms: at_ms() },
            _ => continue,
        };
        parsed.events.push((index + 1, event));
    }
    let mut start = 0;
    let mut lower = 0;
    for (end, upper) in anchors
        .into_iter()
        .chain(std::iter::once((parsed.events.len(), u64::MAX)))
    {
        let estimate = observed_ms.max(lower).min(upper);
        for (_, event) in &mut parsed.events[start..end] {
            match event {
                ZaiObservation::LogSeen { at_ms }
                | ZaiObservation::LogSuccess { at_ms, .. }
                | ZaiObservation::LogResponse { at_ms, .. } => *at_ms = estimate,
                ZaiObservation::Response(_) => unreachable!("only launch events are parsed"),
            }
        }
        lower = upper;
        start = end + 1;
    }
    parsed
}

struct ZaiLogRecord<'a> {
    index: usize,
    text: Cow<'a, str>,
    framed: bool,
    successful_http: bool,
    completed_generation: bool,
    incomplete_http: bool,
}

struct HttpPayload {
    len: usize,
    decoded: Option<String>,
    complete: bool,
    generation: bool,
}

impl HttpPayload {
    fn partial(len: usize) -> Self {
        Self {
            len,
            decoded: None,
            complete: false,
            generation: false,
        }
    }
}

/// Keep a framed HTTP body with its headers, before the harness
/// event parser sees any of its lines. Preserve the status line's cursor when
/// a log is read again after the headers or body have been appended.
fn zai_log_records(mut log: &str) -> impl Iterator<Item = ZaiLogRecord<'_>> {
    let mut line_index = 0;
    std::iter::from_fn(move || {
        let line = log.split_inclusive('\n').next()?;
        let status = http_status(line);
        let payload = status.and_then(|status| http_payload(log, line.len(), status));
        let framed = payload.is_some();
        let successful_http = status.is_some_and(|status| (200..300).contains(&status));
        let HttpPayload {
            len,
            decoded,
            complete,
            generation,
        } = payload.unwrap_or_else(|| {
            // An isolated status can still gain headers in a later poll.
            let mut payload = HttpPayload::partial(line.len());
            payload.complete = line.len() != log.len();
            payload
        });
        let (record, rest) = log.split_at(len);
        log = rest;
        let index = line_index;
        line_index += record.lines().count();
        let text = decoded
            .map_or_else(|| Cow::Borrowed(record.trim_end_matches(['\r', '\n'])), Cow::Owned);
        Some(ZaiLogRecord {
            index,
            text,
            framed,
            successful_http,
            completed_generation: generation,
            incomplete_http: status.is_some() && !complete,
        })
    })
}

// Use the same response boundaries for the whole-launch diagnosis. In
// particular, body text in a successful HTTP response is never a refusal.
fn decoded_log<'a>(record: &LaunchRecord, log: &'a str) -> Cow<'a, str> {
    if record.provider.as_deref() != Some("zai")
        || (record.runtime.as_deref() != Some("pi")
            && !log
                .lines()
                .any(|line| is_http_status_line(line) || is_sse_line(line)))
    {
        return Cow::Borrowed(log);
    }
    Cow::Owned(
        zai_log_records(log)
            .filter(|record| !record.successful_http && !is_sse_line(&record.text))
            .map(|entry| {
                if record.runtime.as_deref() == Some("pi") {
                    if let Some(PiOutcome::Error(error)) = pi_outcome(&entry.text) {
                        return Cow::Owned(error);
                    }
                }
                entry.text
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Bytes belonging to the response, including its status line. Consume exactly
/// Content-Length bytes (or the prefix yet logged). With no declared length,
/// a JSON content type and a complete value identify the body.
fn http_payload(log: &str, status_len: usize, status: u16) -> Option<HttpPayload> {
    let mut body = &log[status_len..];
    let mut length: Option<usize> = None;
    let mut json_body = false;
    let mut event_stream = false;
    let mut chunked = false;
    loop {
        let Some((line, rest)) = body.split_once('\n') else {
            // A poll may stop between any two headers. Keep the entire
            // prefix so the next body is still tied to this status.
            let tail = body.trim_end_matches('\r');
            let name = tail.split_once(':').map_or(tail, |(name, _)| name);
            return (tail.is_empty() || http_header_name(name))
                .then(|| HttpPayload::partial(log.len()));
        };
        body = rest;
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        if !http_header_name(name) {
            return None;
        }
        if name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return None;
            }
            length = Some(value.trim().parse().ok()?);
        } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
            chunked = value
                .rsplit(',')
                .next()?
                .trim()
                .eq_ignore_ascii_case("chunked");
        } else if name.eq_ignore_ascii_case("Content-Type") {
            let media_type = value.split(';').next()?.trim();
            event_stream = media_type.eq_ignore_ascii_case("text/event-stream");
            json_body = media_type.eq_ignore_ascii_case("application/json")
                || media_type
                    .rsplit_once('+')
                    .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("json"));
        }
    }
    if chunked {
        let body_start = log.len() - body.len();
        let mut evidence = log[..body_start].to_owned();
        let (rest, body_end) = decode_logged_chunks(body, &mut evidence);
        let success = body_end.is_some_and(|end| {
            completed_http_generation(status, &evidence[body_start..end], event_stream)
        });
        return Some(HttpPayload {
            len: log.len() - rest.len(),
            decoded: Some(evidence),
            complete: body_end.is_some(),
            generation: success,
        });
    }
    let (body_len, complete) = match length {
        Some(len) => (len.min(body.len()), len <= body.len()),
        None if json_body && body.trim().is_empty() => {
            return Some(HttpPayload::partial(log.len()));
        }
        None if json_body && body.trim_start().starts_with('{') => {
            let mut json =
                serde_json::Deserializer::from_str(body).into_iter::<serde::de::IgnoredAny>();
            match json.next()? {
                Ok(_) => (json.byte_offset(), true),
                Err(err) if err.is_eof() => (body.len(), false),
                Err(_) => return None,
            }
        }
        None if event_stream => {
            let (len, complete) = chat_stream_end(body);
            return Some(HttpPayload {
                len: log.len() - body.len() + len,
                decoded: None,
                complete,
                generation: (200..300).contains(&status) && complete,
            });
        }
        None => return None,
    };
    let rest = body.get(body_len..)?;
    // A harness commonly terminates a logged body with its own newline.
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest);
    Some(HttpPayload {
        len: log.len() - rest.len(),
        decoded: None,
        complete,
        generation: complete && completed_http_generation(status, &body[..body_len], event_stream),
    })
}

fn http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&b))
}

/// A 2xx health or metadata response carries no evidence of a generation.
fn completed_http_generation(status: u16, body: &str, event_stream: bool) -> bool {
    if !(200..300).contains(&status) {
        return false;
    }
    if event_stream {
        return chat_stream_end(body).1;
    }
    serde_json::from_str::<Value>(body).is_ok_and(|response| {
        response["choices"].as_array().is_some_and(|choices| {
            choices
                .iter()
                .any(|choice| choice["message"]["role"] == "assistant" && finished_choice(choice))
        })
    })
}

fn finished_choice(choice: &Value) -> bool {
    matches!(
        choice["finish_reason"].as_str(),
        Some("stop" | "length" | "tool_calls" | "function_call")
    )
}

/// Return the end of the SSE response and whether any assistant choice finished.
/// A choice's role, content and finish reason can arrive in separate events.
fn chat_stream_end(body: &str) -> (usize, bool) {
    let mut assistants = std::collections::HashSet::new();
    let mut complete = false;
    let mut valid = true;
    let mut offset = 0;
    let mut data = String::new();
    for line in body.split_inclusive('\n').chain(std::iter::once("")) {
        let next = offset + line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.trim_start());
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            if data.trim_end() == "[DONE]" {
                return (next, complete && valid);
            }
            let chunk = serde_json::from_str::<Value>(&data).unwrap_or(Value::Null);
            data.clear();
            let Some(choices) = chunk["choices"].as_array() else {
                valid = false;
                offset = next;
                continue;
            };
            for choice in choices {
                let index = choice["index"].as_u64().unwrap_or(0);
                let delta = &choice["delta"];
                if delta["role"] == "assistant"
                    || (delta["role"].is_null()
                        && (delta["content"].is_string()
                            || delta["tool_calls"].is_array()
                            || delta["function_call"].is_object()))
                {
                    assistants.insert(index);
                }
                complete |= assistants.contains(&index) && finished_choice(choice);
            }
        } else if !line.is_empty() && !is_sse_line(line) {
            // End a partial frame at the next non-SSE log record.
            return (offset, false);
        }
        offset = next;
    }
    (offset, false)
}

fn is_sse_line(line: &str) -> bool {
    line.starts_with(':')
        || matches!(
            line.split_once(':').map(|(field, _)| field),
            Some("data" | "event" | "id" | "retry")
        )
}

/// Consume a chunked response through its trailers. A retained log can end
/// anywhere in the frame. Report the end of the decoded body once the frame
/// is complete, so a generation check can ignore the trailers.
fn decode_logged_chunks<'a>(mut body: &'a str, evidence: &mut String) -> (&'a str, Option<usize>) {
    while let Some((line, data)) = body.split_once('\n') {
        let size = line.split(';').next().unwrap_or_default().trim();
        let Ok(size) = usize::from_str_radix(size, 16) else {
            return (body, None);
        };
        if size == 0 {
            let body_end = evidence.len();
            body = data;
            while let Some((trailer, rest)) = body.split_once('\n') {
                if trailer.trim_end_matches('\r').is_empty() {
                    return (rest, Some(body_end));
                }
                if !trailer.contains(':') {
                    return (body, None);
                }
                evidence.push('\n');
                evidence.push_str(trailer);
                body = rest;
            }
            break;
        }
        let Some((chunk, rest)) = data.split_at_checked(size) else {
            evidence.push_str(data);
            break;
        };
        evidence.push_str(chunk);
        let Some(next) = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
        else {
            return (rest.trim_start_matches('\r'), None);
        };
        body = next;
    }
    ("", None)
}

fn is_http_status_line(line: &str) -> bool {
    http_status(line).is_some()
}

fn http_status(line: &str) -> Option<u16> {
    let mut fields = line.split_ascii_whitespace();
    let version = fields.next()?;
    let status = fields.next()?;
    if (version == "HTTP" || version.starts_with("HTTP/"))
        && status.len() == 3
        && status.bytes().all(|b| b.is_ascii_digit())
    {
        return status.parse().ok();
    }
    None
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
    apply_mark_resolving(
        |record| record.site(workspace),
        record,
        classification,
        provider_text,
        origin,
        evidence_at,
    )
}

fn apply_mark_resolving(
    resolve: impl FnOnce(&LaunchRecord) -> Result<super::fleet::Site, String>,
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
    match resolve(&record) {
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
    // Guard 4: a credential/config failure gets no exhaustion horizon.
    if let Some(feedback) = credential_fault(&record, classification, provider_text) {
        return Some(feedback);
    }
    let model_class = mark_scope(&record, classification, provider_text);
    let scope = scope_text(model_class.as_deref());
    let provider = record.provider?;
    let account = record.account?;

    let root = &site.root;
    let configured = super::limits::ConfiguredLimits::from_workspace(&site.workspace);
    let window = reset::configured_window(root, &provider, &account, &configured);
    let (cooldown, source) =
        reset::resolve_cooldown(classification, provider_text, evidence_at, window)?;
    let resets_at = evidence_at.saturating_add(cooldown);
    if resets_at <= bad_marks::epoch_now() {
        return Some(unmarked(
            &provider,
            &account,
            model_class,
            classification,
            format!(
                "api-keys pool: {provider}/{account} ({scope}) {} evidence from {origin} implies \
                 a hold that already lapsed — NOT re-marked",
                classification.label()
            ),
        ));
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
        root,
        &provider,
        &account,
        &reason,
        resets_at,
        model_class.as_deref(),
        evidence_at,
    );
    let (detail, mark) = match &marked {
        Ok(bad_marks::MarkWrite::Written(mark)) => (
            format!(
                "api-keys pool: bad-marked {provider}/{account} ({scope}) as {} for {cooldown}s \
                 ({}) from {origin}",
                classification.label(),
                source.label()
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
    ingest_launch_log_from_file(workspace, &contents, log_path, anchor, exit_code, evidence_at)
}

#[cfg(test)]
#[path = "ingest_tests.rs"]
mod tests;
