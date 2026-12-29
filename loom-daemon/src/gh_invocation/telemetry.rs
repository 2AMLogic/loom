//! Client-side telemetry for the `gh` facade (#9985 slice 3): one
//! `invoke github` span per invocation, plus a local completion record for
//! every invocation that did not succeed.
//!
//! # The span
//!
//! [`InvocationSpan::open`] fixes the invocation's own [`TraceContext`] before
//! the child is spawned, with IDs derived per `trace-identity.md` — never
//! random:
//!
//! - **With a parent** (an explicit [`ParentContext::Parent`], or the ambient
//!   `LOOM_TRACEPARENT` a sweep exports to its children): a child of that
//!   span, keyed by the span name, operation, start instant and
//!   `github.invocation`.
//! - **Without one** (an ad-hoc daemon tick): its own root, tag
//!   `loom.github.invoke.*`, keyed by the same facts. `context_source=missing`.
//!
//! Besides process truth (`github.outcome`, `github.exit_code`), the span
//! carries what GitHub billed — HTTP status, `304`, request count, billed
//! resource and credential identity ([`super::billing`], #10343). Since
//! #10752 it also carries `github.repo` (the repo the ledger booked
//! it under) and, on a write, `github.number` (the issue/PR it targets), and
//! since #17574 `github.write_class`: whether the call creates content
//! ([`super::route::WriteClass`]).
//!
//! `github.invocation` is `<pid>.<seq>` — the process id and a process-local
//! counter — so two invocations that start in the same clock tick under the
//! same parent never share a span ID. Every derivation input is an attribute
//! of the span, so any ID can be recomputed from the span's own data.
//!
//! The span is delivered by whichever path this process has: the daemon's
//! global ops sink (the OTLP exporters' queue), else — for a CLI process
//! spawned inside a traced sweep — that execution's trace journal
//! (`LOOM_TRACE_CONTEXT_FILE`), which the daemon drains and exports. With
//! neither, nothing is exported and the child is handed the caller's own
//! context rather than one naming a span that will never exist.
//!
//! Through the ops sink a clean successful read is exported 1 in
//! [`READ_SAMPLE_EVERY`] (#16167): the kind was 80% of the resident spans on
//! a fleet host, and its count is already kept per caller and outcome by the
//! per-host ledger. Failures, writes, and a span GitHub billed as anything
//! but `ok` / `not_modified` always are.
//!
//! # The local completion record
//!
//! Failures that never reach a gateway (spawn failure, timeout, a non-zero
//! exit, a launcher routing refusal) must still leave evidence on the host.
//! Each non-`ok` outcome appends one JSON line to a per-host, owner-only,
//! hourly-rotated sink: `${TMPDIR:-/tmp}/loom-gh-invocations/failures-<hour>.jsonl`
//! (`LOOM_GH_INVOCATION_RECORD_DIR` overrides; `off`/`0` disables). Recording
//! never fails, blocks on, or retries the invocation itself.

use super::route::WriteClass;
use super::{GhInvocation, ParentContext};
use crate::forge_call_stats::sink::append_hourly;
use crate::proc_exec::{Completion, ExecError};
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::{
    instant, SpanId, SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Span attribute keys an `invoke github` span may carry, in addition to the
/// lifecycle allowlist in `trace::span::bounded_attributes`. The gateway
/// collector's span `keep_keys` must include every key (contract-tested).
pub const SPAN_ATTRIBUTE_KEYS: &[&str] = &[
    "github.operation",
    "github.access_intent",
    // #12310: what the call was for (discovery | gate | write | hygiene |
    // observability).
    "loom.forge.purpose",
    "github.target",
    "github.outcome",
    "github.exit_code",
    "github.invocation",
    "github.launcher",
    "github.api",
    "context_source",
    // #10343: what GitHub billed ([`super::billing::Billing`]).
    "github.http.status",
    "github.http.not_modified",
    "github.http.requests",
    "github.http.source",
    "github.billing",
    "github.resource",
    "github.account",
    "github.cred_owner",
    "github.role",
    // #10752: the repo the ledger booked the call under, and the number(s) a
    // write targets.
    "github.repo",
    "github.number",
    // #11407: the endpoint as a template, its method and the gh command
    // ([`super::route`]).
    "github.route",
    "github.command",
    "http.request.method",
    // #17574: what the call does to GitHub's content (`content_creating`,
    // `other_write`, `read`), from the same command and route.
    "github.write_class",
    // #13170: the pushed branch head on a `pr.create` write span of the agent
    // `gh` front. Optional: omitted, never guessed, when unknown.
    "loom.head_sha",
];

/// The keys of [`SPAN_ATTRIBUTE_KEYS`] only some spans carry.
pub const OPTIONAL_SPAN_ATTRIBUTE_KEYS: &[&str] = &["loom.head_sha"];

/// At most this many numbers in a write span's `github.number`.
const MAX_WRITE_NUMBERS: usize = 5;

/// The issue/PR number(s) a write targets, comma-joined in argv order: the
/// `repos/{o}/{r}/(issues|pulls)/{n}` path of a `gh api` write, or the
/// selectors of a `gh issue|pr` write ([`super::own_writes::written_targets`],
/// whose loose `gh issue|pr` parse can also pick up a numeric flag value).
/// `None` when the argv names none (GraphQL, a comment edited by id).
fn write_numbers(inv: &GhInvocation) -> Option<String> {
    if let Some(n) = inv.number {
        return Some(n.to_string());
    }
    let mut numbers: Vec<u32> = Vec::new();
    for (_, n) in super::own_writes::written_targets(&inv.args, inv.target.slug().as_deref()) {
        if !numbers.contains(&n) {
            numbers.push(n);
        }
    }
    numbers.truncate(MAX_WRITE_NUMBERS);
    (!numbers.is_empty()).then(|| {
        numbers
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    })
}

/// The stderr marker the managed launcher (C4, #9987) prints when it refuses
/// to route a request (`routing.denied`). Only a captured run can see it; a
/// passthrough refusal is recorded as [`Outcome::ExitNonzero`].
pub const ROUTING_REFUSAL_MARKER: &str = "routing.denied";

/// Hours of failure records kept on the host.
const RETAIN_HOURS: i64 = 24;

/// How one invocation ended — the closed `github.outcome` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Ran to completion and exited zero.
    Ok,
    /// Ran to completion and exited non-zero.
    ExitNonzero,
    /// Killed by a signal it was not sent by the facade.
    Signaled,
    /// The facade's deadline fired; the process group was killed.
    Timeout,
    /// `gh` could not be started. Nothing ran.
    SpawnFailed,
    /// `gh` started but its result could not be collected; it may have run.
    CollectFailed,
    /// The managed launcher refused to route the request.
    RoutingRefused,
    /// The managed launcher exited `78`: routing is blocked (#9987).
    RoutingBlocked,
    /// The managed launcher exited `69`: its adapter is down (#9987).
    AdapterUnavailable,
    /// `gh` exited non-zero on an HTTP `304 Not Modified` — the normal answer
    /// to an ETag'd conditional read, not a failure (#10755). Only ever
    /// derived from the billing evidence; see [`Outcome::reconcile`].
    NotModified,
    /// Killed at the work-finder tick's deadline, which had cut its own
    /// timeout short (#18027): not a slow server, unlike
    /// [`Outcome::Timeout`].
    Deadline,
}

/// The managed launcher's exit status for "routing blocked" (EX_CONFIG).
pub const EXIT_ROUTING_BLOCKED: i32 = 78;
/// The managed launcher's exit status for "adapter unavailable" (EX_UNAVAILABLE).
pub const EXIT_ADAPTER_UNAVAILABLE: i32 = 69;

impl Outcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::ExitNonzero => "exit_nonzero",
            Outcome::Signaled => "signaled",
            Outcome::Timeout => "timeout",
            Outcome::SpawnFailed => "spawn_failed",
            Outcome::CollectFailed => "collect_failed",
            Outcome::RoutingRefused => "routing_refused",
            Outcome::RoutingBlocked => "routing_blocked",
            Outcome::AdapterUnavailable => "adapter_unavailable",
            Outcome::NotModified => "not_modified",
            Outcome::Deadline => "deadline",
        }
    }

    /// Whether this outcome is a failure: it is recorded as an error span
    /// and leaves a local completion record.
    #[must_use]
    pub fn is_failure(self) -> bool {
        !matches!(self, Outcome::Ok | Outcome::NotModified)
    }

    /// Fold the HTTP evidence into the process truth (#10755): a non-zero
    /// exit that the ledger billed as a confirmed `304` is `NotModified`.
    /// Anything else (including a 304 with no status evidence) is unchanged.
    #[must_use]
    pub fn reconcile(self, billing: &super::billing::Billing) -> Self {
        if self == Outcome::ExitNonzero
            && billing.class == super::billing::BillingClass::NotModified
        {
            Outcome::NotModified
        } else {
            self
        }
    }

    /// Every value, for vocabulary tests and docs.
    pub const ALL: [Outcome; 11] = [
        Outcome::Ok,
        Outcome::ExitNonzero,
        Outcome::Signaled,
        Outcome::Timeout,
        Outcome::SpawnFailed,
        Outcome::CollectFailed,
        Outcome::RoutingRefused,
        Outcome::RoutingBlocked,
        Outcome::AdapterUnavailable,
        Outcome::NotModified,
        Outcome::Deadline,
    ];
}

/// Which GitHub API surface an invocation uses (#10282): `rest`, `graphql`,
/// `mixed` (known to use both) or `unknown` — classified per subcommand by
/// [`super::api_kind::classify`].
#[must_use]
pub fn github_api_kind(inv: &GhInvocation) -> &'static str {
    super::api_kind::classify(&argv(inv)).as_str()
}

fn argv(inv: &GhInvocation) -> Vec<String> {
    inv.args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// The `(outcome, exit code)` of a captured run.
#[must_use]
pub fn classify_captured(result: &Result<Completion, ExecError>) -> (Outcome, Option<i32>) {
    match result {
        Ok(Completion::Exited(out)) => {
            let refused = !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains(ROUTING_REFUSAL_MARKER);
            classify_status(out.status, refused)
        }
        Ok(Completion::TimedOut { .. }) => (Outcome::Timeout, None),
        Err(e) => (exec_error_outcome(e), None),
    }
}

/// The `(outcome, exit code)` of a passthrough run (stderr is not ours to read).
#[must_use]
pub fn classify_passthrough(
    result: &Result<std::process::ExitStatus, ExecError>,
) -> (Outcome, Option<i32>) {
    match result {
        Ok(status) => classify_status(*status, false),
        Err(e) => (exec_error_outcome(e), None),
    }
}

fn classify_status(status: std::process::ExitStatus, refused: bool) -> (Outcome, Option<i32>) {
    match status.code() {
        Some(0) => (Outcome::Ok, Some(0)),
        Some(EXIT_ROUTING_BLOCKED) => (Outcome::RoutingBlocked, Some(EXIT_ROUTING_BLOCKED)),
        Some(EXIT_ADAPTER_UNAVAILABLE) => {
            (Outcome::AdapterUnavailable, Some(EXIT_ADAPTER_UNAVAILABLE))
        }
        Some(code) if refused => (Outcome::RoutingRefused, Some(code)),
        Some(code) => (Outcome::ExitNonzero, Some(code)),
        None => (Outcome::Signaled, None),
    }
}

fn exec_error_outcome(error: &ExecError) -> Outcome {
    match error {
        ExecError::Spawn(_) => Outcome::SpawnFailed,
        ExecError::Collect(_) => Outcome::CollectFailed,
    }
}

/// Where a finished span goes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Delivery {
    /// The daemon's global ops sink (or a test capture).
    OpsSink,
    /// The ambient execution's trace journal.
    Journal(PathBuf),
    /// Not exported.
    None,
}

fn delivery(parent: &ParentContext) -> Delivery {
    if crate::observability::ops::spans_exported() {
        return Delivery::OpsSink;
    }
    // A journal only accepts spans of its own execution's trace.
    let (ambient, journal) = ambient();
    match (parent, ambient, journal) {
        (ParentContext::Parent(ctx), Some(ambient), Some(file)) if *ctx == ambient => {
            Delivery::Journal(file)
        }
        _ => Delivery::None,
    }
}

/// The ambient execution context: this thread's daemon parent
/// ([`enter_parent`]), else the validated `LOOM_TRACEPARENT` a traced sweep
/// exports to its children. Loom's own namespaced variable only — a
/// third-party `TRACEPARENT` is never adopted as a Loom parent.
#[must_use]
pub fn ambient_parent() -> Option<TraceContext> {
    thread_parent().or_else(|| ambient().0)
}

thread_local! {
    static THREAD_PARENT: std::cell::RefCell<Option<TraceContext>> =
        const { std::cell::RefCell::new(None) };
}

/// This thread's daemon parent ([`enter_parent`]), if any.
#[must_use]
pub fn thread_parent() -> Option<TraceContext> {
    THREAD_PARENT.with(|p| p.borrow().clone())
}

/// Restores the previous thread parent when dropped. `!Send`: the parent is
/// this thread's, so holding it across an `.await` is a compile error.
#[must_use = "the parent ends when the guard is dropped"]
pub struct ParentGuard {
    previous: Option<TraceContext>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for ParentGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        THREAD_PARENT.with(|p| *p.borrow_mut() = previous);
    }
}

/// Parent every `invoke github` span this thread opens to `parent` until the
/// guard drops (#12256): the work-finder tick installs its own
/// `loom.dispatch.tick` context, so the forge calls a tick waited on are
/// children of its span rather than roots of their own traces. The daemon
/// has no process-wide parent ([`ParentContext::ambient`]), so the scope is
/// per thread; a worker thread the tick starts installs it again.
pub fn enter_parent(parent: Option<TraceContext>) -> ParentGuard {
    let previous = THREAD_PARENT.with(|p| p.replace(parent));
    ParentGuard {
        previous,
        _not_send: std::marker::PhantomData,
    }
}

thread_local! {
    static THREAD_SWEEP: std::cell::RefCell<Option<(String, Option<String>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous thread sweep identity when dropped. `!Send`.
#[must_use = "the sweep identity ends when the guard is dropped"]
pub struct SweepGuard {
    previous: Option<(String, Option<String>)>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for SweepGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        THREAD_SWEEP.with(|p| *p.borrow_mut() = previous);
    }
}

/// Stamp every `invoke github` span this thread opens with `loom.sweep_id`
/// (and `loom.role`) until the guard drops (#13171) — for daemon-side forge
/// calls made on behalf of a known sweep/step.
pub fn enter_sweep(sweep_id: &str, role: Option<&str>) -> SweepGuard {
    let value = Some((sweep_id.to_string(), role.map(str::to_string)));
    let previous = THREAD_SWEEP.with(|p| p.replace(value));
    SweepGuard {
        previous,
        _not_send: std::marker::PhantomData,
    }
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// A raw `(sweep id, role)` pair: no (or blank) sweep id means no identity at
/// all — never an empty-string attribute, never a role without a sweep.
#[must_use]
pub fn sweep_identity(
    id: Option<String>,
    role: Option<String>,
) -> (Option<String>, Option<String>) {
    match non_empty(id) {
        Some(id) => (Some(id), non_empty(role)),
        None => (None, None),
    }
}

/// `(sweep_id, role)` for this call: the thread identity ([`enter_sweep`]),
/// else `LOOM_SWEEP_ID` / `LOOM_ROLE` (CLI-side calls; not read in test
/// builds). Empty values are absent.
#[must_use]
pub fn ambient_sweep() -> (Option<String>, Option<String>) {
    if let Some((id, role)) = THREAD_SWEEP.with(|p| p.borrow().clone()) {
        let found = sweep_identity(Some(id), role);
        if found.0.is_some() {
            return found;
        }
    }
    #[cfg(not(test))]
    {
        sweep_identity(std::env::var("LOOM_SWEEP_ID").ok(), std::env::var("LOOM_ROLE").ok())
    }
    #[cfg(test)]
    {
        (None, None)
    }
}

/// The ambient execution's `(parent, trace journal)` — what a short-lived CLI
/// span delivers through when no ops sink is registered (#11690). Test builds
/// read the per-thread [`set_test_ambient`] value, never the real environment.
#[must_use]
pub fn ambient_journal() -> (Option<TraceContext>, Option<PathBuf>) {
    ambient()
}

/// `(LOOM_TRACEPARENT, LOOM_TRACE_CONTEXT_FILE)` of this process.
#[cfg(not(test))]
fn ambient() -> (Option<TraceContext>, Option<PathBuf>) {
    use crate::telemetry::trace::store::{CONTEXT_FILE_ENV, TRACEPARENT_ENV};
    parse_ambient(
        std::env::var(TRACEPARENT_ENV).ok().as_deref(),
        std::env::var_os(CONTEXT_FILE_ENV).map(PathBuf::from),
    )
}

/// Test builds never read the real environment — a `cargo test` run inside a
/// traced sweep must not journal fixture spans into that sweep's trace. A test
/// thread opts in with [`set_test_ambient`].
#[cfg(test)]
fn ambient() -> (Option<TraceContext>, Option<PathBuf>) {
    TEST_AMBIENT.with(|a| a.borrow().clone())
}

#[cfg(test)]
thread_local! {
    static TEST_AMBIENT: std::cell::RefCell<(Option<TraceContext>, Option<PathBuf>)> =
        const { std::cell::RefCell::new((None, None)) };
}

/// Set THIS test thread's ambient `(LOOM_TRACEPARENT, context file)`.
#[cfg(test)]
pub(crate) fn set_test_ambient(traceparent: Option<&str>, context_file: Option<PathBuf>) {
    let parsed = parse_ambient(traceparent, context_file);
    TEST_AMBIENT.with(|a| *a.borrow_mut() = parsed);
}

/// Validate a raw ambient pair: an unparseable traceparent is no parent, and
/// an empty context-file path is no journal.
#[must_use]
pub fn parse_ambient(
    traceparent: Option<&str>,
    context_file: Option<PathBuf>,
) -> (Option<TraceContext>, Option<PathBuf>) {
    (
        traceparent.and_then(|v| TraceContext::parse(v.trim()).ok()),
        context_file.filter(|p| !p.as_os_str().is_empty()),
    )
}

fn next_invocation_key() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("{}.{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

/// One successful read span in this many is exported through the ops sink
/// (#16167). Everything else — a failure, a write, a span GitHub billed as
/// anything but a clean answer — always is ([`exported`]).
///
/// Measured on loom-crew-2, 2026-12-01: ~37k facade calls an hour, 85% of
/// them successful reads, and 80% of the resident spans in a queue snapshot.
/// At 10 the kind falls below `pick.decision`'s ~900 chunks a work-finder
/// tick; the per-host ledger (`forge_call_stats`) and the `loom.forge.calls`
/// series still count every call, so a sampled-out read stays countable —
/// only its span, not its cost, is left out.
pub const READ_SAMPLE_EVERY: u64 = 10;

/// The period in effect: [`READ_SAMPLE_EVERY`], or the one the current test
/// thread set. Test builds default to `1` (every read exported) so a test's
/// result never depends on the hash of a `Utc::now()` start instant.
fn read_sample_every() -> u64 {
    #[cfg(not(test))]
    {
        READ_SAMPLE_EVERY
    }
    #[cfg(test)]
    {
        TEST_READ_SAMPLE_EVERY.with(|n| n.borrow().filter(|n| *n > 0).unwrap_or(1))
    }
}

/// Whether a successful read's span, keyed by its own span ID, is in the
/// 1-in-`N` sample. The ID is a SHA-256 truncation derived from the
/// invocation's own facts, so the decision is uniform and the same
/// invocation always decides the same way — a replay agrees. An ID that does
/// not parse (impossible for a validated [`SpanId`]) exports rather than
/// drops.
fn read_sampled(span_id: &SpanId) -> bool {
    u64::from_str_radix(span_id.as_str(), 16)
        .unwrap_or(0)
        .is_multiple_of(read_sample_every())
}

/// Whether a finished span is exported through the ops sink (#16167).
///
/// Always a failure (the error spans a trace is queried for), a write, and a
/// span whose billing is anything but `ok` / `not_modified` — which covers
/// the rate-limit outcomes `rate_limited` and `secondary_limited`, billable
/// to an `ok` process outcome when the status evidence and the exit code
/// disagree. Only a clean successful read is sampled ([`read_sampled`]).
/// Just the ops-sink export: the local failure record, the journal delivery
/// and the per-host ledger are not sampled.
fn exported(
    inv: &GhInvocation,
    outcome: Outcome,
    billing: &super::billing::Billing,
    span_id: &SpanId,
) -> bool {
    // #17574: a content creation is counted from these spans, so one is
    // never sampled, whatever its site declared.
    let clean_read = !outcome.is_failure()
        && inv.intent == super::AccessIntent::Read
        && write_class_of(inv) != WriteClass::ContentCreating
        && matches!(
            billing.class,
            super::billing::BillingClass::Ok | super::billing::BillingClass::NotModified
        );
    !clean_read || read_sampled(span_id)
}

/// `github.write_class` of `inv` (#17574), from its argv, declared intent and
/// inventoried forge operation ([`super::route::write_class`]).
fn write_class_of(inv: &GhInvocation) -> WriteClass {
    super::route::write_class(&argv(inv), inv.intent, inv.identity.operation.as_deref())
}

#[cfg(test)]
thread_local! {
    static TEST_READ_SAMPLE_EVERY:std::cell::RefCell<Option<u64>> =
        const { std::cell::RefCell::new(None) };
}

/// Set THIS test thread's read-sample period (`None` = every read exported).
#[cfg(test)]
pub(crate) fn set_test_read_sample_every(every: Option<u64>) {
    TEST_READ_SAMPLE_EVERY.with(|n| *n.borrow_mut() = every);
}

/// One invocation's span, opened before spawn and finished after.
#[derive(Debug, Clone)]
pub struct InvocationSpan {
    pub context: TraceContext,
    pub parent_span_id: Option<SpanId>,
    pub started_at: DateTime<Utc>,
    pub invocation: String,
    delivery: Delivery,
    /// `loom.head_sha` (#13170); set only by [`Self::with_head_sha`].
    head_sha: Option<String>,
    /// #17574: a facade caller's own span already counts this call's content
    /// creation; set only by [`Self::with_creation_counted_by_caller`].
    creation_counted_by_caller: bool,
}

impl InvocationSpan {
    /// Open the span for `inv`, starting now.
    #[must_use]
    pub fn open(inv: &GhInvocation) -> Self {
        Self::open_at(inv, Utc::now(), next_invocation_key())
    }

    /// [`Self::open`] with the start instant and invocation key supplied.
    #[must_use]
    pub fn open_at(inv: &GhInvocation, started_at: DateTime<Utc>, invocation: String) -> Self {
        let name = SpanName::GithubInvoke.as_str();
        let started = instant(started_at);
        let key = [
            name,
            inv.operation.as_str(),
            started.as_str(),
            invocation.as_str(),
        ];
        let (context, parent_span_id) = match &inv.parent {
            ParentContext::Parent(parent) => {
                (parent.derived_child(&key), Some(parent.span_id.clone()))
            }
            ParentContext::Missing => (TraceContext::derived("github.invoke", &key[1..]), None),
        };
        Self {
            context,
            parent_span_id,
            started_at,
            invocation,
            delivery: delivery(&inv.parent),
            head_sha: None,
            creation_counted_by_caller: false,
        }
    }

    /// Mark the agent `gh` front's span of a call a facade invocation spawned
    /// (its child carries [`super::BOOKED_ENV`]) (#17574): that caller's span
    /// is the same GitHub call and already carries `content_creating`, so
    /// this one records `other_write` and the creation is counted once —
    /// the same rule by which the front skips its ledger row for such a call.
    #[must_use]
    pub fn with_creation_counted_by_caller(mut self, counted: bool) -> Self {
        self.creation_counted_by_caller = counted;
        self
    }

    /// Record the commit a `pr.create` call published as `loom.head_sha`
    /// (#13170). Anything but a full 40-hex SHA is dropped, never exported.
    #[must_use]
    pub fn with_head_sha(mut self, sha: Option<&str>) -> Self {
        self.head_sha = sha
            .map(str::trim)
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase);
        self
    }

    /// The context to hand the child as its `traceparent`: this span's own
    /// when it will be exported, else the caller's parent (or none). A read
    /// the sample leaves out still hands out its own context — membership is
    /// known only at [`Self::finish`] — so such a child names a parent the
    /// exporter never received, as under any tail sampling.
    #[must_use]
    pub fn child_context<'a>(&'a self, parent: &'a ParentContext) -> Option<&'a TraceContext> {
        if self.delivery == Delivery::None {
            match parent {
                ParentContext::Parent(ctx) => Some(ctx),
                ParentContext::Missing => None,
            }
        } else {
            Some(&self.context)
        }
    }

    /// The completed span record.
    #[must_use]
    pub fn record(
        &self,
        inv: &GhInvocation,
        launcher: super::GhBinSource,
        outcome: Outcome,
        exit_code: Option<i32>,
        ended_at: DateTime<Utc>,
        billing: &super::billing::Billing,
    ) -> SpanRecord {
        let outcome = outcome.reconcile(billing);
        let mut attributes: TraceAttributes = [
            ("github.operation", inv.operation.as_str().to_string()),
            ("github.access_intent", inv.intent.as_str().to_string()),
            ("loom.forge.purpose", inv.purpose().as_str().to_string()),
            ("github.target", inv.target.bounded()),
            ("github.outcome", outcome.as_str().to_string()),
            ("github.invocation", self.invocation.clone()),
            ("github.launcher", launcher_str(launcher).to_string()),
            ("github.api", github_api_kind(inv).to_string()),
            ("context_source", inv.context_source().to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(code) = exit_code {
            attributes.insert("github.exit_code".into(), code.to_string());
        }
        for (key, value) in billing.attributes() {
            attributes.insert(key.to_string(), value);
        }
        if let Some(reason) = billing.fallback_reason {
            attributes.insert("loom.discovery.fallback_reason".into(), reason.to_string());
        }
        for (key, value) in super::route::classify(&argv(inv)).attributes() {
            attributes.insert(key.to_string(), value.to_string());
        }
        if let Some(command) = super::route::front_command() {
            attributes.insert("github.command".into(), command.to_string());
        }
        // #17574: what the call does to GitHub's content, counted once per
        // creation: the front's span of a call its facade caller spawned
        // defers the creation to the caller's span.
        let class = match write_class_of(inv) {
            WriteClass::ContentCreating if self.creation_counted_by_caller => {
                WriteClass::OtherWrite
            }
            class => class,
        };
        attributes.insert("github.write_class".into(), class.as_str().to_string());
        // #10752: the repo the call was booked under, and what a write touched.
        if let Some(repo) = &billing.repo {
            attributes.insert("github.repo".into(), repo.clone());
        }
        if inv.intent == super::AccessIntent::Write {
            if let Some(numbers) = write_numbers(inv) {
                attributes.insert("github.number".into(), numbers);
            }
        }
        if let Some(sha) = &self.head_sha {
            attributes.insert("loom.head_sha".into(), sha.clone());
        }
        let (sweep_id, role) = ambient_sweep();
        if let Some(id) = sweep_id {
            attributes.insert("loom.sweep_id".into(), id);
            if let Some(role) = role {
                attributes.insert("loom.role".into(), role);
            }
        }
        crate::telemetry::trace::provenance::stamp(&mut attributes);
        SpanRecord {
            context: self.context.clone(),
            parent_span_id: self.parent_span_id.clone(),
            name: SpanName::GithubInvoke,
            started_at: self.started_at,
            ended_at: ended_at.max(self.started_at),
            status: if outcome.is_failure() {
                SpanStatus::Error
            } else {
                SpanStatus::Ok
            },
            attributes,
            events: Vec::new(),
            links: Vec::new(),
        }
    }

    /// Emit the span (with `billing`'s HTTP truth and identity, #10343) and,
    /// for a failed outcome, the local completion record. Through the ops
    /// sink a clean successful read is exported 1 in [`READ_SAMPLE_EVERY`]
    /// (#16167); the journal delivery never samples.
    pub fn finish(
        self,
        inv: &GhInvocation,
        launcher: super::GhBinSource,
        outcome: Outcome,
        exit_code: Option<i32>,
        billing: &super::billing::Billing,
    ) {
        let ended_at = Utc::now();
        let outcome = outcome.reconcile(billing);
        let span = self.record(inv, launcher, outcome, exit_code, ended_at, billing);
        if outcome.is_failure() {
            record_failure(&FailureRecord::from_span(&span, inv, outcome, exit_code));
        }
        match &self.delivery {
            Delivery::OpsSink => {
                if exported(inv, outcome, billing, &self.context.span_id) {
                    crate::observability::ops::emit_span(span);
                } else {
                    log::debug!(
                        "gh_invocation: {} read {} not exported (1 in {} successful reads)",
                        inv.operation.as_str(),
                        self.invocation,
                        read_sample_every()
                    );
                }
            }
            Delivery::Journal(file) => {
                if let Err(e) = Journal::for_context(file).append_completed(span) {
                    log::debug!("gh_invocation: span not journalled: {e}");
                }
            }
            Delivery::None => {}
        }
    }
}

fn launcher_str(source: super::GhBinSource) -> &'static str {
    source.as_str()
}

/// One local completion record (a failed invocation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    /// Completion time, Unix seconds.
    pub t: i64,
    pub operation: String,
    pub access_intent: String,
    pub target: String,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    pub context_source: String,
    pub trace_id: String,
    pub span_id: String,
}

impl FailureRecord {
    fn from_span(
        span: &SpanRecord,
        inv: &GhInvocation,
        outcome: Outcome,
        exit_code: Option<i32>,
    ) -> Self {
        Self {
            t: span.ended_at.timestamp(),
            operation: inv.operation.as_str().to_string(),
            access_intent: inv.intent.as_str().to_string(),
            target: inv.target.bounded(),
            outcome,
            exit_code,
            duration_ms: (span.ended_at - span.started_at).num_milliseconds(),
            context_source: inv.context_source().to_string(),
            trace_id: span.context.trace_id.as_str().to_string(),
            span_id: span.context.span_id.as_str().to_string(),
        }
    }
}

/// Append `record` to the host sink. Never fails the caller.
pub fn record_failure(record: &FailureRecord) {
    if let Some(dir) = record_dir() {
        if let Err(e) = append_hourly(&dir, "failures-", RETAIN_HOURS, record.t, record) {
            log::debug!("gh_invocation: failure record to {} not written: {e}", dir.display());
        }
    }
}

#[cfg(not(test))]
fn record_dir() -> Option<PathBuf> {
    match std::env::var("LOOM_GH_INVOCATION_RECORD_DIR") {
        Ok(d) if d == "off" || d == "0" => None,
        Ok(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => Some(crate::forge_etag_store::host_tmp_base().join("loom-gh-invocations")),
    }
}

/// Test builds: no sink unless the current test thread opts in.
#[cfg(test)]
fn record_dir() -> Option<PathBuf> {
    TEST_RECORD_DIR.with(|d| d.borrow().clone())
}

#[cfg(test)]
thread_local! {
    static TEST_RECORD_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Point THIS test thread's failure-record sink at `dir` (`None` = off).
#[cfg(test)]
pub(crate) fn set_test_record_dir(dir: Option<PathBuf>) {
    TEST_RECORD_DIR.with(|d| *d.borrow_mut() = dir);
}

/// Read every failure record in `dir` (tests and future views).
#[must_use]
pub fn read_records(dir: &Path) -> Vec<FailureRecord> {
    let mut records = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return records;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if let Ok(text) = std::fs::read_to_string(&path) {
            records.extend(text.lines().filter_map(|l| serde_json::from_str(l).ok()));
        }
    }
    records
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
