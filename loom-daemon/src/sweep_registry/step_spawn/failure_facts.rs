//! What a failed step's `loom.sweep` close records about the failure
//! (#16734).
//!
//! A failed Builder step used to close with `loom.failure_class` and an exit
//! code and nothing else: 46% of Builder steps failed in one two-hour window
//! and the spans could not say which model ran, why the session stopped, or
//! whether it left work behind. An operator had to open the host's step log
//! per failure to tell a runtime failure from a session that built something
//! and never reported it.
//!
//! This module adds three bounded facts to a failure close, each read from
//! evidence the close already holds or can read locally:
//!
//! - [`failure_category`]: one value from the fixed set below, from the
//!   step's process end, its provider feedback, its launcher's rejection, the
//!   runtime's own terminal record and its outcome line.
//! - [`ArtifactFacts`]: whether the Builder committed, pushed and opened a
//!   PR — `commits_ahead` and `branch_pushed` from the issue worktree's git
//!   refs (no network), `pr_open` from the forge read that already names the
//!   PR. Each is absent when its read did not establish it, never `0` or
//!   `false` by default.
//! - the model and effort the launch resolved ([`launch_attributes`]), read
//!   off the run spans of the step's own trace: the launcher is the one that
//!   knows, for every runtime.
//!
//! The free text of a failure (the worker's stderr) never rides an attribute;
//! it belongs in a log record tied to the span, so attribute cardinality
//! stays bounded.

use std::path::Path;
use std::process::Command;

use chrono::{DateTime, Utc};

use super::capture::StepOutcomeClass;
use super::ended::ProviderRefusal;
use crate::observability::lifecycle::{self, git_facts};
use crate::observability::runtime_usage::cost::{
    Pricing, PLAN_CREDITS_ESTIMATE_KEY, PLAN_CREDITS_VERIFIED_ON_KEY, UNPRICED,
};
use crate::observability::runtime_usage::missing::UsageMissing;
use crate::observability::runtime_usage::spans::per_model;
use crate::observability::runtime_usage::TokenUsage;
use crate::script_helpers::sweep_experiment::ModelUsageTotals;
use crate::step_dispatch::outcome_ledger::{self, DispatchSection};
use crate::step_role::StepRole;
use crate::sweep_registry::SweepRegistry;
use crate::telemetry::kinds::step_stderr::{self, StepStderrRecord, REDACTION_POLICY};
use crate::telemetry::trace::journal::role_model::{self, LaunchFacts};
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::store::TraceStore;
use crate::telemetry::trace::{TraceAttributes, TraceContext};
use crate::telemetry::{RepoVisibility, TelemetryRecord};

/// `loom.step.failure_category`: why the step stopped, from the fixed set in
/// [`category`].
pub const FAILURE_CATEGORY: &str = "loom.step.failure_category";
/// `loom.step.artifact.commits_ahead`: commits on the issue branch that its
/// base does not have.
pub const ARTIFACT_COMMITS_AHEAD: &str = "loom.step.artifact.commits_ahead";
/// `loom.step.artifact.branch_pushed`: whether the issue branch's tip is on
/// the remote.
pub const ARTIFACT_BRANCH_PUSHED: &str = "loom.step.artifact.branch_pushed";
/// `loom.step.artifact.pr_open`: whether the issue's branch has an open PR.
pub const ARTIFACT_PR_OPEN: &str = "loom.step.artifact.pr_open";

/// Every attribute key this module adds to a close. Each must survive the
/// daemon export allowlist and the collector's span `keep_keys`
/// (contract-tested in `span_tests.rs`).
pub(crate) const KEYS: &[&str] = &[
    FAILURE_CATEGORY,
    ARTIFACT_COMMITS_AHEAD,
    ARTIFACT_BRANCH_PUSHED,
    ARTIFACT_PR_OPEN,
];

/// Existing usage and pricing keys stamped onto a non-success Builder close
/// (#16734). All must survive the daemon export allowlist and collector
/// `keep_keys` (contract-tested).
pub(crate) const USAGE_CLOSE_KEYS: &[&str] = &[
    "loom.tokens.input",
    "loom.tokens.output",
    "loom.tokens.cache_read",
    "loom.tokens.cache_write",
    "loom.tokens.total",
    "loom.tokens.cache_write_5m",
    "loom.tokens.cache_write_1h",
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.cache_read_input_tokens",
    "gen_ai.usage.cache_creation_input_tokens",
    "loom.cost.usd_estimate",
    "gen_ai.cost.usd_estimate",
    "loom.pricing.verified_on",
    "loom.pricing.source",
    PLAN_CREDITS_ESTIMATE_KEY,
    PLAN_CREDITS_VERIFIED_ON_KEY,
    "loom.usage.missing_reason",
];

/// The fixed set of failure categories. A close carries exactly one.
pub mod category {
    /// The step was cancelled by an operator or a roll.
    pub const CANCELLED: &str = "cancelled";
    /// The reaper killed the step at its role timeout, or the adapter's own
    /// terminal record said `TIMEOUT`.
    pub const TIMEOUT: &str = "timeout";
    /// The scope's memory ceiling killed the step, or the adapter's terminal
    /// record said `FATAL` or `CWD_DELETED`.
    pub const CRASH: &str = "crash";
    /// Context, model or session turn limit ended the run (`model_limit_kill`
    /// or the adapter's `SESSION_LIMIT`).
    pub const SESSION_LIMIT: &str = "session-limit";
    /// The provider ended the run: exit-time feedback said the seat was
    /// exhausted or rate-limited, or the adapter's terminal record named an
    /// account, quota or model refusal.
    pub const PROVIDER_ERROR: &str = "provider-error";
    /// A sandbox, session container or hook check refused the run: the
    /// launcher's typed rejection, a sandbox that refused every tool call, or
    /// the adapter's `SANDBOX_UNAVAILABLE` / `SESSION_DOWN` /
    /// `SESSION_MOUNT_STALE` / `HOOKS_UNTRUSTED`.
    pub const SANDBOX_REFUSAL: &str = "sandbox-refusal";
    /// The preflight build/test gate failed (`build_gate.run` closed in error
    /// or the session reported `class=failed reason=preflight_unresolved`).
    pub const TEST_FAILURE: &str = "test-failure";
    /// The session reported its own failure (`class=failed`); its reason
    /// token rides `loom.step.outcome.reason` beside the category.
    pub const OUTCOME_FAILED: &str = "outcome-failed";
    /// The session wrote no outcome line at all — the missing completion
    /// report. The artifact attributes say whether it left work behind.
    pub const NO_REPORT: &str = "no-report";
    /// The session reported a no-op: a Builder that opened no PR.
    pub const NO_ARTIFACT: &str = "no-artifact";
    /// The failure fit none of the above: the explicit fallback, never an
    /// absent attribute.
    pub const UNKNOWN: &str = "unknown";

    /// Every category, for the contract tests and the schema document.
    pub const ALL: &[&str] = &[
        CANCELLED,
        TIMEOUT,
        CRASH,
        SESSION_LIMIT,
        PROVIDER_ERROR,
        SANDBOX_REFUSAL,
        TEST_FAILURE,
        OUTCOME_FAILED,
        NO_REPORT,
        NO_ARTIFACT,
        UNKNOWN,
    ];
}

/// The step evidence a failure category is read from (#16734): the facts the
/// close already holds. No log text and no free-form reason reaches the
/// category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FailureEvidence<'a> {
    /// The step was cancelled.
    pub cancelled: bool,
    /// The reaper killed the step at its role timeout.
    pub timed_out: bool,
    /// The scope's memory facts say its ceiling killed the step.
    pub memory_ceiling: bool,
    /// The step died on a context or model limit (#13905).
    pub model_limit_kill: bool,
    /// Exit-time provider feedback said the seat refused the launch.
    pub provider_refusal: Option<ProviderRefusal>,
    /// The launcher reported a typed rejection.
    pub launch_rejected: bool,
    /// The runtime's sandbox refused every tool call.
    pub sandbox_unavailable: bool,
    /// The step's latest `build_gate.run` span closed in error.
    pub build_gate_failed: bool,
    /// The adapter's own terminal record in the step's dispatch section.
    pub terminal: Option<crate::tokens_pool::TerminalClassification>,
    /// The class of the session's own `LOOM_STEP_OUTCOME` line.
    pub outcome_class: Option<StepOutcomeClass>,
    /// The reason token of the session's own `LOOM_STEP_OUTCOME` line.
    pub outcome_reason: Option<&'a str>,
}

/// The one category a failed step closes with. The cause comes first — an
/// act (cancel), the clock, a kill, the provider, then a refusal — read from
/// whichever evidence names it; with no cause named, the shape of what the
/// session left: its own `failed` word, no line, or a no-op. `unknown` is
/// the explicit fallback for a shape that names none of these. Pure.
#[must_use]
pub(crate) fn failure_category(evidence: &FailureEvidence<'_>) -> &'static str {
    use crate::tokens_pool::TerminalClassification as Terminal;
    if evidence.cancelled {
        return category::CANCELLED;
    }
    if evidence.timed_out || evidence.terminal == Some(Terminal::Timeout) {
        return category::TIMEOUT;
    }
    if evidence.memory_ceiling
        || matches!(evidence.terminal, Some(Terminal::Fatal | Terminal::CwdDeleted))
    {
        return category::CRASH;
    }
    if evidence.model_limit_kill || evidence.terminal == Some(Terminal::SessionLimit) {
        return category::SESSION_LIMIT;
    }
    if evidence.provider_refusal.is_some()
        || matches!(
            evidence.terminal,
            Some(
                Terminal::TokenExpired
                    | Terminal::TokenExhausted
                    | Terminal::ModelCreditsExhausted
                    | Terminal::ModelRefusal
                    | Terminal::Recoverable
            )
        )
    {
        return category::PROVIDER_ERROR;
    }
    if evidence.sandbox_unavailable
        || evidence.launch_rejected
        || matches!(
            evidence.terminal,
            Some(
                Terminal::SandboxUnavailable
                    | Terminal::SessionDown
                    | Terminal::SessionMountStale
                    | Terminal::HooksUntrusted
            )
        )
    {
        return category::SANDBOX_REFUSAL;
    }
    if evidence.build_gate_failed
        || (evidence.outcome_class == Some(StepOutcomeClass::Failed)
            && evidence.outcome_reason == Some("preflight_unresolved"))
    {
        return category::TEST_FAILURE;
    }
    match evidence.outcome_class {
        Some(StepOutcomeClass::Failed) => category::OUTCOME_FAILED,
        Some(StepOutcomeClass::Noop) => category::NO_ARTIFACT,
        None => category::NO_REPORT,
        Some(StepOutcomeClass::Verdict | StepOutcomeClass::Refused) => category::UNKNOWN,
    }
}

/// The category attribute of a failure close.
#[must_use]
pub(crate) fn category_attributes(evidence: &FailureEvidence<'_>) -> TraceAttributes {
    let category = failure_category(evidence);
    debug_assert!(category::ALL.contains(&category), "{category} is outside the fixed set");
    let mut attrs = TraceAttributes::new();
    attrs.insert(FAILURE_CATEGORY.to_owned(), category.to_owned());
    attrs
}

/// What a Builder step left behind, each fact present only when its read
/// established it (#16734). Absent is "unknown", never zero or false.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ArtifactFacts {
    /// Commits on the issue branch that its base does not have.
    pub commits_ahead: Option<u32>,
    /// Whether the issue branch's tip is on the remote.
    pub branch_pushed: Option<bool>,
    /// Whether the issue's branch has an open PR.
    pub pr_open: Option<bool>,
}

impl ArtifactFacts {
    /// The artifact attributes of a failure close; a fact that was not
    /// established adds no attribute.
    #[must_use]
    pub(crate) fn attributes(&self) -> TraceAttributes {
        let mut attrs = TraceAttributes::new();
        if let Some(commits) = self.commits_ahead {
            attrs.insert(ARTIFACT_COMMITS_AHEAD.to_owned(), commits.to_string());
        }
        if let Some(pushed) = self.branch_pushed {
            attrs.insert(ARTIFACT_BRANCH_PUSHED.to_owned(), pushed.to_string());
        }
        if let Some(open) = self.pr_open {
            attrs.insert(ARTIFACT_PR_OPEN.to_owned(), open.to_string());
        }
        attrs
    }
}

/// The forge's answer to the Builder PR read: the newest PR on the issue's
/// `feature/issue-N` branch and whether it is open (#16734). A PR number
/// alone cannot say a PR is open, so the one read `builder_pr` already made
/// now carries the state too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrRead {
    /// The forge answered and holds no PR on the branch.
    None,
    /// The forge answered: its newest PR on the branch.
    Pr { number: u32, open: bool },
}

impl PrRead {
    /// The newest PR's number, when there is one.
    #[must_use]
    pub(crate) fn number(self) -> Option<u32> {
        match self {
            Self::None => None,
            Self::Pr { number, .. } => Some(number),
        }
    }

    /// Whether an open PR exists on the branch, as the forge reported it.
    #[must_use]
    pub(crate) fn open(self) -> bool {
        matches!(self, Self::Pr { open: true, .. })
    }
}

/// Read `gh api …/pulls?head=…&state=all`'s `--jq` output: `none`, or the
/// PR's number and state. An output that is neither is no answer (`None`),
/// so a failed read never reads as "no PR". Pure.
#[must_use]
pub(crate) fn pr_read_of(out: &str) -> Option<PrRead> {
    let out = out.trim();
    if out == "none" {
        return Some(PrRead::None);
    }
    let mut fields = out.split_whitespace();
    let number = fields.next()?.parse().ok()?;
    let state = fields.next()?;
    let open = match state {
        "open" => true,
        "closed" => false,
        _ => return None,
    };
    Some(PrRead::Pr { number, open })
}

/// The `--jq` filter [`pr_read_of`] reads: one line, `none` or
/// `<number> <state>`.
pub(crate) const PR_READ_JQ: &str =
    r#".[0] | if . == null then "none" else "\(.number) \(.state)" end"#;

/// The issue branch of a Builder step.
#[must_use]
pub(crate) fn issue_branch(item: u32) -> String {
    format!("feature/issue-{item}")
}

/// One `git` read in `dir`: its trimmed stdout when git exited 0, else
/// `None`.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The git facts of `branch` as the step left it in its `worktree` (#16734):
/// `commits_ahead` counts the branch's commits that `base` does not have;
/// `branch_pushed` compares the branch's tip with its remote-tracking ref.
/// Each is `None` when its read did not establish it: no worktree, no such
/// branch, no base, or a git that did not answer. A remote-tracking ref that
/// is absent once the local branch read is an established `false` — every
/// issue worktree of a checkout shares its remote refs, so a push from any
/// of them is visible here.
#[must_use]
pub(crate) fn git_artifact(worktree: &Path, branch: &str, base: Option<&str>) -> ArtifactFacts {
    let head = git(
        worktree,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    );
    let Some(head) = head.filter(|h| !h.is_empty()) else {
        return ArtifactFacts::default();
    };
    let commits_ahead = base
        .filter(|b| !b.is_empty())
        .and_then(|base| {
            git(
                worktree,
                &[
                    "rev-list",
                    "--count",
                    &format!("{base}..refs/heads/{branch}"),
                ],
            )
        })
        .and_then(|n| n.parse().ok());
    let remote = git(
        worktree,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{branch}^{{commit}}"),
        ],
    );
    ArtifactFacts {
        commits_ahead,
        branch_pushed: Some(remote.as_deref() == Some(head.as_str())),
        pr_open: None,
    }
}

/// The git facts of a Builder step's issue worktree under `root`, with the
/// default-branch tip the close's own `loom.base_sha` read names as the base.
#[must_use]
pub(crate) fn worktree_artifact(root: &Path, item: u32) -> ArtifactFacts {
    let worktree = crate::worktree_root::worktree_root_readable(root).join(format!("issue-{item}"));
    git_artifact(&worktree, &issue_branch(item), git_facts::base_sha(root).as_deref())
}

/// The model and effort the step's launch resolved (#16734): `loom.model`
/// when the run spans agreed on one, and `loom.effort` when they did and the
/// close does not already carry one. A launch that named neither adds
/// nothing, so the close never carries a guessed model. Pure.
#[must_use]
pub(crate) fn launch_attributes(launch: &LaunchFacts, close: &TraceAttributes) -> TraceAttributes {
    let mut attrs = TraceAttributes::new();
    if let Some(model) = launch
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        attrs.insert(role_model::MODEL.to_owned(), model.to_owned());
    }
    if let Some(effort) = launch
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        if !close.contains_key(role_model::EFFORT) {
            attrs.insert(role_model::EFFORT.to_owned(), effort.to_owned());
        }
    }
    attrs
}

/// Merge the trace journal's run-span launch facts with `# LOOM_LAUNCH` in
/// the step's own dispatch section when a run span was not recorded.
#[must_use]
pub(crate) fn resolve_launch_facts(
    from_journal: Option<LaunchFacts>,
    log: &Path,
    sweep_id: &str,
) -> Option<LaunchFacts> {
    let mut facts = from_journal.unwrap_or_default();
    if facts.model.is_none() || facts.effort.is_none() {
        if let Ok(text) = std::fs::read_to_string(log) {
            if let DispatchSection::Section(section) =
                outcome_ledger::dispatch_section(&text, sweep_id)
            {
                let (m, e) = crate::launch_record::parse_launch_model_effort_in_section(section);
                if facts.model.is_none() {
                    facts.model = m;
                }
                if facts.effort.is_none() {
                    facts.effort = e;
                }
            }
        }
    }
    (!facts.is_empty()).then_some(facts)
}

fn row_has_tokens(row: &ModelUsageTotals) -> bool {
    row.input != 0
        || row.output != 0
        || row.cache_read != 0
        || row.cache_write_5m != 0
        || row.cache_write_1h != 0
}

/// Token and cost attributes for a non-success Builder `loom.sweep` close
/// (#16734). Measured zero (`"0"` / `"0.000000"`) is kept distinct from both
/// missing usage (`loom.usage.missing_reason`, no token/cost keys) and
/// unpriced tokens (`loom.pricing.source=unpriced`, no USD key). Pure.
#[must_use]
pub(crate) fn usage_close_attributes(
    rows: Option<&[ModelUsageTotals]>,
    missing: Option<UsageMissing>,
    runtime: Option<&str>,
    pricing: &Pricing<'_>,
) -> TraceAttributes {
    let mut attrs = TraceAttributes::new();
    let Some(rows) = rows.filter(|r| !r.is_empty()) else {
        if let Some(reason) = missing {
            attrs.insert("loom.usage.missing_reason".into(), reason.as_str().into());
        }
        return attrs;
    };
    let folded = per_model(rows);
    let usage = TokenUsage::from_models(&folded);
    for (key, value) in [
        ("loom.tokens.input", usage.input),
        ("loom.tokens.output", usage.output),
        ("loom.tokens.cache_read", usage.cache_read),
        ("loom.tokens.total", usage.total()),
        ("gen_ai.usage.input_tokens", usage.input),
        ("gen_ai.usage.output_tokens", usage.output),
        ("gen_ai.usage.cache_read_input_tokens", usage.cache_read),
    ] {
        attrs.insert(key.into(), value.to_string());
    }
    let (w5, w1) = folded.iter().fold((0_i64, 0_i64), |(a5, a1), r| {
        (a5.saturating_add(r.cache_write_5m), a1.saturating_add(r.cache_write_1h))
    });
    if runtime != Some("codex") || w5 != 0 || w1 != 0 {
        for (key, value) in [
            ("loom.tokens.cache_write", usage.cache_write),
            ("loom.tokens.cache_write_5m", w5),
            ("loom.tokens.cache_write_1h", w1),
            ("gen_ai.usage.cache_creation_input_tokens", usage.cache_write),
        ] {
            attrs.insert(key.into(), value.to_string());
        }
    }
    let any_unpriced_with_tokens = folded
        .iter()
        .any(|r| row_has_tokens(r) && pricing.usd(r).is_none());
    if any_unpriced_with_tokens {
        attrs.insert("loom.pricing.source".into(), UNPRICED.into());
    } else if folded.iter().all(|r| pricing.usd(r).is_some()) {
        let total_usd: f64 = folded.iter().filter_map(|r| pricing.usd(r)).sum();
        let usd = format!("{total_usd:.6}");
        attrs.insert("loom.cost.usd_estimate".into(), usd.clone());
        attrs.insert("gen_ai.cost.usd_estimate".into(), usd);
        attrs.insert("loom.pricing.verified_on".into(), pricing.verified_on());
        attrs.insert("loom.pricing.source".into(), pricing.source().into());
    }
    let any_uncredited_with_tokens = folded
        .iter()
        .any(|r| row_has_tokens(r) && pricing.plan_credits(r).is_none());
    if !any_uncredited_with_tokens && folded.iter().all(|r| pricing.plan_credits(r).is_some()) {
        let total_credits: f64 = folded.iter().filter_map(|r| pricing.plan_credits(r)).sum();
        attrs.insert(PLAN_CREDITS_ESTIMATE_KEY.into(), format!("{total_credits:.4}"));
        attrs.insert(
            PLAN_CREDITS_VERIFIED_ON_KEY.into(),
            crate::activity::resource_usage::PLAN_CREDITS_VERIFIED_ON.into(),
        );
    }
    attrs
}

/// The adapter's own terminal classification in the step's dispatch section
/// of `log` (#16734), when it wrote one. An unreadable log, a section with no
/// record, or a record that fails closed is `None`: the category then comes
/// from the rest of the evidence.
#[must_use]
pub(crate) fn terminal_category(
    log: &Path,
    sweep_id: &str,
) -> Option<crate::tokens_pool::TerminalClassification> {
    let text = std::fs::read_to_string(log).ok()?;
    crate::sweep_registry::dispatch_terminal_result(&text, sweep_id)
        .map(|(result, _)| result.category)
}

impl SweepRegistry {
    /// Read `(launch_facts, build_gate_failed)` from the step's trace journal
    /// when tracing is enabled.
    pub(crate) fn step_journal_failure_facts(&self, sweep_id: &str) -> (Option<LaunchFacts>, bool) {
        let root = &self.config.workspace_root;
        if !crate::observability::tracing::enabled(root) {
            return (None, false);
        }
        let journal = Journal::for_context(&TraceStore::new(root).path(root, sweep_id));
        journal.step_failure_facts().unwrap_or((None, false))
    }

    /// The attributes a non-success step's `loom.sweep` close adds (#16734):
    /// the failure category (for a genuine failure, never a planned roll
    /// interruption); for a Builder, the work it left behind and its reported
    /// tokens and cost; and the model and effort its launch resolved. Local
    /// reads only — the step's worktree, log and local usage stores — so
    /// nothing here holds the registry lock on the network.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn failure_close_attributes(
        &self,
        sweep_id: &str,
        role: StepRole,
        item: u32,
        log_path: &Path,
        window: (DateTime<Utc>, DateTime<Utc>),
        step_runtime: Option<&str>,
        evidence: Option<&FailureEvidence<'_>>,
        pr_read: Option<PrRead>,
        journal_launch: Option<LaunchFacts>,
        close: &TraceAttributes,
    ) -> TraceAttributes {
        let mut attrs = evidence.map_or_else(TraceAttributes::new, category_attributes);
        let root = &self.config.workspace_root;
        let traced = crate::observability::tracing::enabled(root);
        if role == StepRole::Builder {
            let mut artifact = worktree_artifact(root, item);
            artifact.pr_open = pr_read.map(PrRead::open);
            attrs.extend(artifact.attributes());
            if traced {
                let usage = crate::role_tick_telemetry::read_step_usage(
                    root,
                    role.role_name(),
                    (item, role.acts_on_pr()),
                    sweep_id,
                    log_path,
                    window,
                    step_runtime,
                    self.config.skip_label_flip,
                );
                attrs.extend(usage_close_attributes(
                    usage.rows.as_deref(),
                    usage.missing_reason,
                    usage.runtime_name.as_deref().or(step_runtime),
                    &Pricing::active(),
                ));
            }
        }
        if traced {
            if let Some(launch) = resolve_launch_facts(journal_launch, log_path, sweep_id) {
                attrs.extend(launch_attributes(&launch, close));
            }
        }
        debug_assert!(
            attrs.keys().all(|key| KEYS.contains(&key.as_str())
                || USAGE_CLOSE_KEYS.contains(&key.as_str())
                || key == role_model::MODEL
                || key == role_model::EFFORT),
            "a failure close attribute is missing from KEYS / USAGE_CLOSE_KEYS"
        );
        attrs
    }

    /// Emit `step.stderr` (#16734) tied to the failing `loom.sweep` span when
    /// an OTLP sink (or test capture) is listening and the step's own dispatch
    /// section recorded diagnostic stderr. Local reads only; no forge call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_step_stderr(
        &self,
        sweep_id: &str,
        role: StepRole,
        item: u32,
        pr_number: Option<u32>,
        log_path: &Path,
        close: &TraceAttributes,
        trace_context: Option<TraceContext>,
    ) {
        if !crate::observability::ops::records_exported() {
            return;
        }
        let Ok(raw) = std::fs::read_to_string(log_path) else {
            return;
        };
        let DispatchSection::Section(section) = outcome_ledger::dispatch_section(&raw, sweep_id)
        else {
            return;
        };
        let Some((text, truncated_bytes)) = step_stderr::extract_stderr_tail(section) else {
            return;
        };
        let repo = crate::release_resolve::host::repo_slug(&self.config.workspace_root)
            .filter(|slug| crate::forge_slug::valid_slug(slug));
        let failure_class = close
            .get(lifecycle::FAILURE_CLASS)
            .cloned()
            .unwrap_or_else(|| "unclassified".to_owned());
        let failure_category = close
            .get(FAILURE_CATEGORY)
            .cloned()
            .unwrap_or_else(|| category::UNKNOWN.to_owned());
        let runtime = close
            .get(lifecycle::role_runtime::RUNTIME)
            .filter(|r| !r.is_empty() && r.as_str() != "unknown")
            .cloned();
        let (issue, pr_number) = if role.acts_on_pr() {
            (None, Some(item))
        } else {
            (Some(item), pr_number)
        };
        let record = StepStderrRecord {
            repo,
            visibility: RepoVisibility::Private,
            sweep_id: sweep_id.to_owned(),
            role: role.role_name().to_owned(),
            stage: role.as_str().to_owned(),
            issue,
            pr_number,
            runtime,
            failure_class,
            failure_category,
            redaction: REDACTION_POLICY.to_owned(),
            truncated_bytes,
            text,
            observed_at: Utc::now(),
        };
        crate::observability::ops::emit_record_in(
            TelemetryRecord::StepStderr(record),
            trace_context,
        );
    }
}

#[cfg(test)]
#[path = "failure_facts_tests.rs"]
mod tests;
