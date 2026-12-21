//! `loom-daemon operator-decision validate|apply` — the entry points.
//!
//! Stdout is `KEY=VALUE` lines (plus the composed body under `--dry-run`);
//! refusal reasons go to stderr, one `REASON=` line each. The exit code is the
//! contract callers branch on — see [`exit`].
//!
//! Forge access goes through the [`Forge`] trait so the ordering rules (no
//! forge call at all on a refusal; body before label; nothing mutated under
//! `--dry-run`) are tested against a recording fake, not a live repo. The real
//! implementation, [`GhForge`], uses REST (`gh api`) for every read and write
//! — the GraphQL pool exhausts first under fleet load (#5047) — and files new
//! issues through `.loom/scripts/create-issue.sh`, which carries the REST
//! fallback, the duplicate backstop and the filing lock.
//!
//! The two handlers' write is one [`Edit`] through [`Forge::apply_edit`], so
//! the route can differ without the handlers: the session's own `gh` writes it
//! a step at a time, and in fleet mode (`loom-tools`) the whole edit is one
//! scoped broker operation (loom#14464, operator ruling of 2026-12-06).

use super::render::{compose_body, render_section};
use super::validate::{parse, validate};
use super::{Decision, DECISION_LABEL, MALFORMED_LABEL};
use crate::cmd_out::{run_command, CmdOutcome};
use crate::fleet_curation_broker::{Broker, Transport};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::label_registry::is_loom_label;
use crate::telemetry::trace::journal::forge_output::record_labels;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Exit codes.
pub mod exit {
    /// Valid / applied (or would apply, under `--dry-run`).
    pub const OK: i32 = 0;
    /// The input fails the contract; nothing was touched. Reasons on stderr.
    pub const REFUSED: i32 = 1;
    /// Bad usage or unreadable input file.
    pub const USAGE: i32 = 2;
    /// A forge read or write failed. Under `--new`, `create-issue.sh`'s own
    /// 3 (duplicate backstop) and 75 (filing lock deferred) pass through
    /// unchanged instead, because callers already branch on them.
    pub const FORGE: i32 = 4;
}

/// What an existing issue looks like right before the write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssueState {
    pub body: String,
    pub labels: Vec<String>,
}

/// One edit of an existing issue or PR: the body, then the label adds, then
/// the label removals. Every route applies it in that order — a failed body
/// write leaves no label behind — and [`Forge::apply_edit`] is the one write
/// both the park and the decision handlers make.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edit {
    /// The new body; `None` leaves the body as it is.
    pub body: Option<String>,
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

/// What a route applied, as the route observed it: the step-by-step route's
/// own writes, or the scoped broker's read-back of the issue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedEdit {
    pub body_changed: bool,
    pub labels_added: Vec<String>,
    pub labels_removed: Vec<String>,
}

/// The write of an [`Edit`] that failed on the step-by-step route. The writes
/// before it are on the forge; the ones after it were never made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditStep {
    Body,
    AddLabels,
    RemoveLabel(String),
}

/// Why an [`Edit`] did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// The step-by-step route: `step` failed.
    Step { step: EditStep, message: String },
    /// The scoped broker route: the whole edit was one operation and it did
    /// not complete — `message` is the route's or the broker's reason.
    Scoped(String),
}

impl EditError {
    /// The failed write's reason, without its step.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Step { message, .. } | Self::Scoped(message) => message,
        }
    }
}

/// One write of the step-by-step route.
pub(crate) enum StepWrite<'a> {
    Body(&'a str),
    Add(&'a [String]),
    Remove(&'a str),
}

/// [`Forge::apply_edit`]'s step-by-step route: each write its own forge call,
/// in the contract order — body, label adds, label removals — and each label
/// write journalled as it lands. A failed write is reported with its step;
/// nothing after it is attempted.
pub(crate) fn apply_in_steps(
    mut write: impl FnMut(StepWrite<'_>) -> Result<(), String>,
    number: u64,
    edit: &Edit,
) -> Result<AppliedEdit, EditError> {
    if let Some(body) = &edit.body {
        write(StepWrite::Body(body)).map_err(|message| EditError::Step {
            step: EditStep::Body,
            message,
        })?;
    }
    if !edit.add.is_empty() {
        write(StepWrite::Add(&edit.add)).map_err(|message| EditError::Step {
            step: EditStep::AddLabels,
            message,
        })?;
        record_labels(number, edit.add.clone(), vec![]);
    }
    for label in &edit.remove {
        write(StepWrite::Remove(label)).map_err(|message| EditError::Step {
            step: EditStep::RemoveLabel(label.clone()),
            message,
        })?;
        record_labels(number, vec![], vec![label.clone()]);
    }
    Ok(AppliedEdit {
        body_changed: edit.body.is_some(),
        labels_added: edit.add.clone(),
        labels_removed: edit.remove.clone(),
    })
}

/// The fleet route of an [`Edit`] (loom#14464): the whole edit is one scoped
/// broker operation on `repo`'s issue `number`, and the result is the
/// broker's read-back. An edit that changes nothing sends nothing. An edit the
/// operation cannot carry — a label outside `loom:` — is refused here, before
/// the broker is contacted; the broker checks the repository, the target and
/// the body's marker scope itself before its first mutation. Nothing here
/// ever falls back to a local `gh` write.
///
/// A marker edit the broker could not finish is the one failure after which
/// something may be on the issue: its answer names the steps it confirmed,
/// and those label writes are journalled as the step-by-step route journals
/// each label as it lands ([`apply_in_steps`]), so the role journal never
/// omits a write the broker confirmed.
fn edit_through_broker<T: Transport>(
    broker: &Broker<T>,
    repo: &str,
    number: u64,
    edit: &Edit,
) -> Result<AppliedEdit, String> {
    if edit.body.is_none() && edit.add.is_empty() && edit.remove.is_empty() {
        return Ok(AppliedEdit::default());
    }
    if let Some(label) = edit
        .add
        .iter()
        .chain(&edit.remove)
        .find(|l| !is_loom_label(l))
    {
        return Err(format!(
            "the scoped fleet write carries loom: labels only, not `{label}`; nothing was sent"
        ));
    }
    let outcome = broker
        .apply_marker_edit(repo, number, edit.body.as_deref(), &edit.add, &edit.remove)
        .map_err(|e| {
            if let Some(applied) = e.applied() {
                record_labels(number, applied.labels_added.clone(), applied.labels_removed.clone());
            }
            e.to_string()
        })?;
    // A replay is the recorded result of an earlier call: this one wrote nothing.
    if !outcome.replayed {
        record_labels(number, outcome.labels_added.clone(), outcome.labels_removed.clone());
    }
    Ok(AppliedEdit {
        body_changed: outcome.body_changed,
        labels_added: outcome.labels_added,
        labels_removed: outcome.labels_removed,
    })
}

/// The forge operations `apply` needs. Errors carry a message for stderr.
pub trait Forge {
    fn view(&mut self, issue: u64) -> Result<IssueState, String>;
    fn set_body(&mut self, issue: u64, body: &str) -> Result<(), String>;
    fn add_labels(&mut self, issue: u64, labels: &[String]) -> Result<(), String>;
    fn remove_label(&mut self, issue: u64, label: &str) -> Result<(), String>;
    /// File a new issue; `Ok(url)`, or `Err((exit_code, message))`.
    fn create(
        &mut self,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<String, (i32, String)>;
    /// Apply `edit` to the existing `issue` in contract order. The default is
    /// the step-by-step route over the three writes above, so a fake that
    /// implements them is already on it; [`GhForge`] adds the fleet route.
    fn apply_edit(&mut self, issue: u64, edit: &Edit) -> Result<AppliedEdit, EditError> {
        apply_in_steps(
            |write| match write {
                StepWrite::Body(body) => self.set_body(issue, body),
                StepWrite::Add(labels) => self.add_labels(issue, labels),
                StepWrite::Remove(label) => self.remove_label(issue, label),
            },
            issue,
            edit,
        )
    }
    /// Whether `issue` carries a trusted `loom:premise-check` record whose
    /// latest marker declares `deliberate=yes reversal=yes` (#17347). The
    /// default checks `state.body` alone with **no trust check**, so it is for
    /// in-memory fakes only; a real forge must apply `TrustPolicy`.
    ///
    /// # Errors
    ///
    /// The premise record could not be read. Callers must treat that as
    /// "unknown", never as "not a reversal" (fail closed).
    fn deliberate_reversal(&mut self, _issue: u64, state: &IssueState) -> Result<bool, String> {
        has_deliberate_reversal_premise(&[state.body.as_str()])
    }
}

/// Whether the latest `loom:premise-check` marker across `chunks` (oldest
/// first: trusted body, then trusted comments) parses as
/// `deliberate=yes reversal=yes` (#17347).
///
/// # Errors
///
/// The latest marker is malformed: that is "unknown", never "not a reversal",
/// matching the premise gate's own `RECORD_MALFORMED` handling.
pub fn has_deliberate_reversal_premise(chunks: &[&str]) -> Result<bool, String> {
    let Some(chunk) = crate::premise_check::record::last_chunk_with_marker(chunks) else {
        return Ok(false);
    };
    crate::premise_check::record::parse(chunk)
        .map(|rec| rec.deliberate && rec.reversal)
        .map_err(|why| format!("latest loom:premise-check record is malformed: {why}"))
}

/// Where `apply` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Relabel mode: rewrite this issue's body and label it.
    Existing(u64),
    /// Filing mode: open a new issue with this title.
    New { title: String },
}

/// Everything `apply` needs besides the input and the forge.
#[derive(Debug, Clone)]
pub struct ApplyRequest {
    pub target: Target,
    pub also_labels: Vec<String>,
    pub remove_labels: Vec<String>,
    pub dry_run: bool,
}

/// Parse + validate `input`, reporting every reason on `err`. `Ok` only for a
/// contract-valid decision.
pub fn check(input: &str, err: &mut dyn Write) -> Result<Decision, i32> {
    let reasons = match parse(input) {
        Ok(d) => {
            let r = validate(&d);
            if r.is_empty() {
                return Ok(d);
            }
            r
        }
        Err(r) => vec![r],
    };
    let _ = writeln!(
        err,
        "operator-decision: REFUSED - the input fails the ranked-options contract \
         (see .loom/docs/operator-decision.md); nothing was changed"
    );
    for r in &reasons {
        let _ = writeln!(err, "REASON={r}");
    }
    Err(exit::REFUSED)
}

/// `validate`: exit 0 and a summary when valid, 1 with every reason otherwise.
pub fn validate_cmd(input: &str, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match check(input, err) {
        Ok(d) => {
            let _ = writeln!(out, "VALID=true");
            let _ = writeln!(out, "OPTIONS={}", d.options.len());
            let _ = writeln!(out, "RECOMMENDED={}", d.recommended.unwrap_or_default());
            if d.reversal == Some(true) {
                let _ = writeln!(out, "REVERSAL=true");
            }
            exit::OK
        }
        Err(code) => {
            let _ = writeln!(out, "VALID=false");
            code
        }
    }
}

fn push_unique(v: &mut Vec<String>, s: &str) {
    let s = s.trim();
    if !s.is_empty() && !v.iter().any(|x| x == s) {
        v.push(s.to_string());
    }
}

/// `label` with a retired name read as its replacement (#11795): an
/// `--also-label loom:operator-only` from a not-yet-updated caller adds
/// `loom:operator`, never a retired name. A retired label with no replacement
/// maps to `""`, which `push_unique` drops.
fn current_name(label: &str) -> &str {
    match crate::label_registry::Registry::embedded().get_retired(label) {
        Some(r) => r.replaced_by.as_deref().unwrap_or(""),
        None => label,
    }
}

/// `apply`. Refuses before ANY forge call when the input is invalid; writes
/// the body before applying any label, so a failed body edit never leaves a
/// `loom:operator` decision label on a free-prose body.
pub fn apply(
    forge: &mut dyn Forge,
    input: &str,
    req: &ApplyRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut d = match check(input, err) {
        Ok(d) => d,
        Err(code) => return code,
    };
    let mut wanted = vec![DECISION_LABEL.to_string()];
    for l in &req.also_labels {
        push_unique(&mut wanted, current_name(l.trim()));
    }

    match &req.target {
        Target::New { title } => {
            let body = render_section(&d);
            if req.dry_run {
                let _ = writeln!(out, "DRY_RUN=true");
                let _ = writeln!(out, "ACTION=create");
                let _ = writeln!(out, "LABELS_ADD={}", wanted.join(","));
                let _ = writeln!(out, "BODY<<EOF\n{body}EOF");
                return exit::OK;
            }
            match forge.create(title, &body, &wanted) {
                Ok(url) => {
                    let _ = writeln!(out, "CREATED={url}");
                    let _ = writeln!(out, "LABELS_ADD={}", wanted.join(","));
                    exit::OK
                }
                Err((code, msg)) => {
                    let _ = writeln!(err, "operator-decision: could not file the issue: {msg}");
                    code
                }
            }
        }
        Target::Existing(issue) => {
            let issue = *issue;
            // Fresh read immediately before the write: concurrent curators
            // clobber each other's body edits.
            let state = match forge.view(issue) {
                Ok(s) => s,
                Err(e) => {
                    let _ = writeln!(err, "operator-decision: could not read issue #{issue}: {e}");
                    return exit::FORGE;
                }
            };
            let reversal_premise = if d.reversal == Some(true) {
                false
            } else {
                match forge.deliberate_reversal(issue, &state) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = writeln!(
                            err,
                            "operator-decision: could not read the premise record on issue \
                             #{issue}: {e}; nothing was changed"
                        );
                        return exit::FORGE;
                    }
                }
            };
            if reversal_premise {
                if d.reversal == Some(false) {
                    let _ = writeln!(
                        err,
                        "operator-decision: REFUSED - issue #{issue} carries a deliberate=yes \
                         reversal=yes premise record, so `reversal` cannot be false; nothing was \
                         changed"
                    );
                    let _ = writeln!(
                        err,
                        "REASON=reversal_mismatch: issue carries a deliberate=yes reversal=yes \
                         premise record"
                    );
                    return exit::REFUSED;
                }
                d.reversal = Some(true);
            }
            let body = compose_body(&state.body, &d);
            let has = |l: &str| state.labels.iter().any(|x| x == l);
            let add: Vec<String> = wanted.iter().filter(|l| !has(l)).cloned().collect();
            let mut remove = Vec::new();
            for l in &req.remove_labels {
                push_unique(&mut remove, l);
            }
            // A valid body is the repair for a loom-ui bounce.
            push_unique(&mut remove, MALFORMED_LABEL);
            remove.retain(|l| has(l) && !wanted.contains(l));
            let body_changed = body != state.body;

            if req.dry_run {
                let _ = writeln!(out, "DRY_RUN=true");
                let _ = writeln!(out, "ACTION=relabel");
                let _ = writeln!(out, "ISSUE={issue}");
                let _ = writeln!(out, "BODY_CHANGED={body_changed}");
                let _ = writeln!(out, "LABELS_ADD={}", add.join(","));
                let _ = writeln!(out, "LABELS_REMOVE={}", remove.join(","));
                let _ = writeln!(out, "BODY<<EOF\n{body}EOF");
                return exit::OK;
            }
            let edit = Edit {
                body: body_changed.then_some(body),
                add,
                remove,
            };
            let applied = match forge.apply_edit(issue, &edit) {
                Ok(applied) => applied,
                Err(EditError::Step { step, message }) => {
                    match step {
                        EditStep::Body => {
                            let _ = writeln!(
                                err,
                                "operator-decision: body write to #{issue} failed, no label \
                                 applied: {message}"
                            );
                        }
                        EditStep::AddLabels => {
                            let _ = writeln!(
                                err,
                                "operator-decision: labeling #{issue} failed: {message}\n\
                                 operator-decision: the decision record is in the body but the hold \
                                 label is not on the issue; if the label is missing on the forge, \
                                 run ./.loom/scripts/sync-labels.sh --check (then without \
                                 --check) and re-apply"
                            );
                        }
                        EditStep::RemoveLabel(label) => {
                            let _ = writeln!(
                                err,
                                "operator-decision: removing {label} from #{issue} failed: {message}"
                            );
                        }
                    }
                    return exit::FORGE;
                }
                Err(EditError::Scoped(message)) => {
                    let _ = writeln!(
                        err,
                        "operator-decision: the fleet write to #{issue} failed: {message}"
                    );
                    return exit::FORGE;
                }
            };
            let _ = writeln!(out, "APPLIED=true");
            let _ = writeln!(out, "ISSUE={issue}");
            let _ = writeln!(out, "BODY_CHANGED={}", applied.body_changed);
            let _ = writeln!(out, "LABELS_ADD={}", applied.labels_added.join(","));
            let _ = writeln!(out, "LABELS_REMOVE={}", applied.labels_removed.join(","));
            exit::OK
        }
    }
}

/// Journal a decision [`apply`] filed on an existing issue (exit `0`, not a
/// dry run) for the role run's verdict record (#12027). Best-effort and a
/// no-op outside a journaled run: it never changes output or exit.
pub fn journal_applied(req: &ApplyRequest, code: i32) {
    if let (exit::OK, false, Target::Existing(issue)) = (code, req.dry_run, &req.target) {
        crate::observability::pick_journal::record_applied(
            *issue,
            false,
            "escalated",
            "operator_decision",
        );
    }
}

/// Read `--input`: a path, or `-` for stdin.
pub fn read_input(path: &Path) -> Result<String, String> {
    if path.as_os_str() == "-" {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| format!("--input -: {e}"))?;
        return Ok(s);
    }
    std::fs::read_to_string(path).map_err(|e| format!("--input {}: {e}", path.display()))
}

/// The real forge: `gh api` (REST) for reads and writes, `create-issue.sh`
/// for filing.
///
/// Every REST write (body, label add, label remove) is first vetted by
/// [`crate::write_scope::may_write_from`] (#9548): `--repo OWNER/REPO`
/// accepts any repository, so a write must target a managed repo the
/// credential can write. The verdict is computed once per `GhForge`. Filing
/// (`create`) is vetted by `create-issue.sh` itself (`loom_write_repo`).
///
/// On the fleet route (the tools binary's fleet mode) reads still go through
/// the fleet reader, but no write ever reaches a `gh` credential: an [`Edit`]
/// is one scoped broker operation, and every other write refuses. There is no
/// write-scope probe on that route — it would consult the reader for a
/// credential that never carries the write.
pub struct GhForge {
    repo_root: PathBuf,
    /// `owner/repo`; `None` lets `gh` resolve `{owner}/{repo}` from the
    /// checkout's remote.
    repo: Option<String>,
    /// Memoized write-scope verdict: `Err(reason)` refuses every write.
    write_ok: Option<Result<(), String>>,
    /// `Some(gh)`: vet writes under the workspace's own per-owner credential
    /// with this `gh` (#11437), as the tick's gate does. `None` (the default,
    /// CLI callers) vets under the credential the write carries.
    root_credential_gh: Option<PathBuf>,
    /// The call site a refusal's `write_scope.refused` record names.
    call_site: &'static str,
    /// Set on the fleet route (loom#14464): no write reaches a `gh`
    /// credential. An [`Edit`] is one scoped broker operation; every other
    /// write refuses.
    fleet: bool,
    /// The scoped write broker an [`Edit`] goes to on the fleet route. `None`
    /// off it, and for a fleet invocation that only previews. Never printed —
    /// it carries the caller key.
    broker: Option<Broker>,
    /// On `resolve`, whether the operator explicitly selected the pinned repo.
    /// Other commands use their ordinary scope gate.
    resolve_repo_explicit: Option<bool>,
    /// `(issue, body_trusted, comment_count)` from the latest `Forge::view`
    /// call, reused by `Forge::deliberate_reversal` to avoid a second issue GET
    /// and skip comment listing when `comment_count == 0` (#17347).
    last_view_meta: Option<(u64, bool, u64)>,
}

/// Writer available to the shared park and decision handlers. Session and
/// local-daemon modes write through the session's own `gh`. In fleet mode the
/// reads go through the fleet reader, and a park or decision body-and-label
/// edit is one scoped broker operation (loom#14464); every other write — a
/// resolution comment, a nested filing — has no fleet route and refuses
/// before its first side effect.
#[derive(Clone)]
pub(crate) enum WorkflowWriter {
    Gh,
    /// `broker` is resolved for an invocation that edits a marker record, and
    /// is `None` for a preview, which needs only the reader.
    Fleet {
        broker: Option<Broker>,
    },
}

impl WorkflowWriter {
    pub(crate) fn for_tools(reaches_forge: bool, edits: bool) -> anyhow::Result<Self> {
        if reaches_forge {
            let mode = crate::tools_mode::configure_forge_read_route(&default_repo_root())
                .map_err(anyhow::Error::msg)?;
            if mode == "fleet" {
                crate::forge_gateway::require_cli_read_route();
                // The caller key resolves here, before any forge read: an
                // edit that cannot reach the broker fails with the actionable
                // error and nothing else runs.
                let broker = if edits {
                    Some(Broker::resolve_from_env().map_err(anyhow::Error::msg)?)
                } else {
                    None
                };
                return Ok(Self::Fleet { broker });
            }
        }
        Ok(Self::Gh)
    }

    pub(crate) fn forge(self, root: PathBuf, repo: Option<String>) -> GhForge {
        let (fleet, broker) = match self {
            Self::Gh => (false, None),
            Self::Fleet { broker } => (true, broker),
        };
        GhForge {
            fleet,
            broker,
            ..GhForge::new(root, repo)
        }
    }
}

const GH_TIMEOUT: Duration = Duration::from_secs(60);
/// `create-issue.sh` may wait on the machine-wide filing lock and run the
/// duplicate scan, so it gets a longer deadline.
const CREATE_TIMEOUT: Duration = Duration::from_secs(300);

/// Percent-encode one URL path segment (label names may carry spaces).
fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The write-scope verdict for `repo` (or the root's origin): under the
/// root's own credential when `gh` is given (#11437), else under the
/// credential the write itself will carry (#12606: the per-owner writer the
/// `gh` facade resolves for `root` and `repo`, else the process's). A refusal
/// is exported as `write_scope.refused` with call site `what`.
fn scope_verdict(
    root: &std::path::Path,
    repo: Option<&str>,
    gh: Option<&std::path::Path>,
    resolve_repo_explicit: Option<bool>,
    what: &str,
) -> crate::write_scope::Verdict {
    match (gh, repo.map(str::trim).filter(|r| !r.is_empty())) {
        (Some(gh), Some(r)) => crate::write_scope::repo_writable_with_at(root, r, gh, what),
        (Some(gh), None) => crate::write_scope::root_writable_with_at(root, gh, what),
        (None, _) => match resolve_repo_explicit {
            Some(explicit) => {
                crate::write_scope::may_write_resolve_from_at(root, repo, explicit, what)
            }
            None => crate::write_scope::may_write_from_at(root, repo, what),
        },
    }
}

impl GhForge {
    #[must_use]
    pub fn new(repo_root: PathBuf, repo: Option<String>) -> Self {
        Self {
            repo_root,
            repo,
            write_ok: None,
            root_credential_gh: None,
            call_site: "operator_decision.forge",
            fleet: false,
            broker: None,
            resolve_repo_explicit: None,
            last_view_meta: None,
        }
    }

    /// Name the call site a refused write's `write_scope.refused` record
    /// carries (#12606).
    #[must_use]
    pub fn with_call_site(mut self, what: &'static str) -> Self {
        self.call_site = what;
        self
    }

    /// Bind an attended resolution's repo selection to the scope check (#17347).
    #[must_use]
    pub(crate) fn with_resolve_repo_selection(mut self, explicit: bool) -> Self {
        self.resolve_repo_explicit = Some(explicit);
        self
    }

    /// Refuse a forge write the write scope denies (#9548).
    fn check_write(&mut self) -> Result<(), String> {
        if self.fleet {
            // Every other mutation on the fleet route — a resolution comment,
            // `create-issue.sh`, a bare write step — stops here, before its
            // first side effect. Previews and no-ops never ask.
            return Err(
                "the scoped fleet write broker carries only a park or decision body-and-label \
                 edit; this write has no fleet route"
                    .to_owned(),
            );
        }
        let (root, repo) = (&self.repo_root, self.repo.as_deref());
        let gh = self.root_credential_gh.as_deref();
        let resolve_repo_explicit = self.resolve_repo_explicit;
        let what = self.call_site;
        self.write_ok
            .get_or_insert_with(|| {
                match scope_verdict(root, repo, gh, resolve_repo_explicit, what) {
                    crate::write_scope::Verdict::Allow(_) => Ok(()),
                    crate::write_scope::Verdict::Deny(why) => {
                        Err(format!("refusing the write (#9548): {why}"))
                    }
                }
            })
            .clone()
    }

    /// Apply `edit` on this forge's route: the step-by-step `gh` writes, or
    /// on the fleet route one scoped broker operation naming the same
    /// repository an unqualified read of this checkout lands on.
    pub(crate) fn edit(&mut self, number: u64, edit: &Edit) -> Result<AppliedEdit, EditError> {
        if !self.fleet {
            return apply_in_steps(
                |write| match write {
                    StepWrite::Body(body) => Forge::set_body(self, number, body),
                    StepWrite::Add(labels) => Forge::add_labels(self, number, labels),
                    StepWrite::Remove(label) => Forge::remove_label(self, number, label),
                },
                number,
                edit,
            );
        }
        let Some(broker) = &self.broker else {
            return Err(EditError::Scoped(
                "the fleet route has no scoped broker for this edit".to_owned(),
            ));
        };
        let repo = self.write_target().ok_or_else(|| {
            EditError::Scoped(
                "could not determine the target repository for the fleet write; pass --repo \
                 OWNER/REPO"
                    .to_owned(),
            )
        })?;
        edit_through_broker(broker, &repo, number, edit).map_err(EditError::Scoped)
    }

    /// The repository a scoped write names: the invocation's own `--repo`,
    /// else the one its unqualified read lands on.
    fn write_target(&self) -> Option<String> {
        self.repo
            .clone()
            .filter(|r| !r.trim().is_empty())
            .or_else(|| crate::write_scope::read_target(&self.repo_root))
    }

    fn issue_path(&self, issue: u64) -> String {
        let slug = self.repo.as_deref().unwrap_or("{owner}/{repo}");
        format!("repos/{slug}/issues/{issue}")
    }

    /// Bodies of the issue's comments from trusted authors only (#9548).
    fn trusted_comment_bodies(&self, issue: u64) -> Result<Vec<String>, String> {
        Ok(crate::comment_trust::records::bodies(&self.trusted_comments(issue)?))
    }

    pub(crate) fn trusted_comments(&self, issue: u64) -> Result<Vec<serde_json::Value>, String> {
        let policy = crate::comment_trust::TrustPolicy::for_root(&self.repo_root);
        Ok(policy.filter(self.issue_comments(issue)?))
    }

    fn issue_comments(&self, issue: u64) -> Result<Vec<serde_json::Value>, String> {
        let path = format!("{}/comments", self.issue_path(issue));
        let r = self.gh(AccessIntent::Read, &["api", &path, "--paginate"]);
        let Some(o) = r.ok_output() else {
            return Err(r.failure_reason(&format!("gh api {path}")));
        };
        crate::comment_trust::parse_listing(&o.stdout)
            .ok_or_else(|| format!("gh api {path}: unparseable or empty listing"))
    }

    /// `open` / `closed` for issue (or PR) `n`, over REST — `park-record
    /// apply`'s closed-blocker refusal (#10152).
    pub fn issue_state(&self, n: u64) -> Result<String, String> {
        self.read_state(self.repo.as_deref(), &self.issue_path(n))
    }

    /// Like [`Self::issue_state`], for an issue/PR in another repository
    /// (`OWNER/REPO`) — a cross-repo park blocker is read in its own repo
    /// (#10443).
    pub fn issue_state_in(&self, repo: &str, n: u64) -> Result<String, String> {
        self.read_state(Some(repo), &format!("repos/{repo}/issues/{n}"))
    }

    fn read_state(&self, repo: Option<&str>, path: &str) -> Result<String, String> {
        #[derive(serde::Deserialize)]
        struct Raw {
            state: String,
        }
        let r = self.gh_for(repo, AccessIntent::Read, &["api", path]);
        let Some(o) = r.ok_output() else {
            return Err(r.failure_reason(&format!("gh api {path}")));
        };
        let raw: Raw = serde_json::from_slice(&o.stdout).map_err(|e| e.to_string())?;
        Ok(raw.state)
    }

    fn gh(&self, intent: AccessIntent, args: &[&str]) -> CmdOutcome {
        self.gh_for(self.repo.as_deref(), intent, args)
    }

    fn gh_for(&self, repo: Option<&str>, intent: AccessIntent, args: &[&str]) -> CmdOutcome {
        let target = repo
            .and_then(|r| GhTarget::repo(r).ok())
            .unwrap_or(GhTarget::None);
        GhInvocation::new(Operation::new("api.rest"), intent, target, GH_TIMEOUT)
            .args(args)
            .current_dir(&self.repo_root)
            .run()
    }

    /// `gh api -X <method> <path> --input <json file>`.
    fn send_json(
        &self,
        method: &str,
        path: &str,
        payload: &serde_json::Value,
    ) -> Result<(), String> {
        let mut f = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
        f.write_all(payload.to_string().as_bytes())
            .map_err(|e| e.to_string())?;
        let file = f.path().to_string_lossy().to_string();
        let r = self.gh(AccessIntent::Write, &["api", "-X", method, path, "--input", &file]);
        if r.succeeded() {
            Ok(())
        } else {
            Err(r.failure_reason(&format!("gh api -X {method} {path}")))
        }
    }
}

impl Forge for GhForge {
    fn apply_edit(&mut self, issue: u64, edit: &Edit) -> Result<AppliedEdit, EditError> {
        self.edit(issue, edit)
    }

    fn view(&mut self, issue: u64) -> Result<IssueState, String> {
        #[derive(serde::Deserialize)]
        struct Raw {
            #[serde(default)]
            body: Option<String>,
            #[serde(default)]
            labels: Vec<RawLabel>,
            #[serde(default)]
            comments: u64,
        }
        #[derive(serde::Deserialize)]
        struct RawLabel {
            name: String,
        }
        let path = self.issue_path(issue);
        let r = self.gh(AccessIntent::Read, &["api", &path]);
        let Some(o) = r.ok_output() else {
            return Err(r.failure_reason(&format!("gh api {path}")));
        };
        let val: serde_json::Value =
            serde_json::from_slice(&o.stdout).map_err(|e| e.to_string())?;
        let policy = crate::comment_trust::TrustPolicy::for_root(&self.repo_root);
        let body_trusted = policy.trusts_json(&val);
        let raw: Raw = serde_json::from_value(val).map_err(|e| e.to_string())?;
        self.last_view_meta = Some((issue, body_trusted, raw.comments));
        Ok(IssueState {
            body: raw.body.unwrap_or_default(),
            labels: raw.labels.into_iter().map(|l| l.name).collect(),
        })
    }

    fn deliberate_reversal(&mut self, issue: u64, state: &IssueState) -> Result<bool, String> {
        let Some((_, body_trusted, comment_count)) =
            self.last_view_meta.filter(|(seen, _, _)| *seen == issue)
        else {
            return Err(format!(
                "no trust metadata for issue #{issue}; cannot tell whether its body is trusted"
            ));
        };
        let comment_bodies = if comment_count == 0 {
            Vec::new()
        } else {
            self.trusted_comment_bodies(issue)?
        };
        let mut chunks: Vec<&str> = Vec::new();
        if body_trusted {
            chunks.push(state.body.as_str());
        }
        for c in &comment_bodies {
            chunks.push(c.as_str());
        }
        has_deliberate_reversal_premise(&chunks)
    }

    fn set_body(&mut self, issue: u64, body: &str) -> Result<(), String> {
        self.check_write()?;
        let path = self.issue_path(issue);
        self.send_json("PATCH", &path, &serde_json::json!({ "body": body }))
    }

    fn add_labels(&mut self, issue: u64, labels: &[String]) -> Result<(), String> {
        self.check_write()?;
        let path = format!("{}/labels", self.issue_path(issue));
        self.send_json("POST", &path, &serde_json::json!({ "labels": labels }))
    }

    fn remove_label(&mut self, issue: u64, label: &str) -> Result<(), String> {
        self.check_write()?;
        let path = format!("{}/labels/{}", self.issue_path(issue), encode_segment(label));
        let r = self.gh(AccessIntent::Write, &["api", "-X", "DELETE", &path]);
        if r.succeeded() {
            Ok(())
        } else {
            Err(r.failure_reason(&format!("gh api -X DELETE {path}")))
        }
    }

    fn create(
        &mut self,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> Result<String, (i32, String)> {
        // The target's write scope is checked here, before `create-issue.sh`
        // runs its duplicate scan and takes the filing lock (#14464): a denied
        // or unverifiable target is refused with no nested call at all.
        self.check_write().map_err(|e| (exit::FORGE, e))?;
        let script = self
            .repo_root
            .join(".loom")
            .join("scripts")
            .join("create-issue.sh");
        let mut f = tempfile::NamedTempFile::new().map_err(|e| (exit::FORGE, e.to_string()))?;
        f.write_all(body.as_bytes())
            .map_err(|e| (exit::FORGE, e.to_string()))?;
        let mut cmd = Command::new(&script);
        cmd.arg("--title")
            .arg(title)
            .arg("--body-file")
            .arg(f.path());
        for l in labels {
            cmd.arg("--label").arg(l);
        }
        if let Some(repo) = &self.repo {
            cmd.arg("--repo").arg(repo);
        }
        cmd.current_dir(&self.repo_root)
            .stdin(std::process::Stdio::null());
        match run_command(cmd, CREATE_TIMEOUT) {
            CmdOutcome::Ran(o) if o.status.success() => {
                Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
            }
            CmdOutcome::Ran(o) => {
                let code = match o.status.code() {
                    Some(c @ (3 | 75)) => c,
                    _ => exit::FORGE,
                };
                Err((code, String::from_utf8_lossy(&o.stderr).trim().to_string()))
            }
            other => Err((exit::FORGE, other.failure_reason("create-issue.sh"))),
        }
    }
}

impl super::resolve::ResolveForge for GhForge {
    fn repo(&mut self) -> Result<String, String> {
        if let Some(r) = self.repo.clone().filter(|r| !r.trim().is_empty()) {
            return Ok(r);
        }
        crate::premise_check::cli::resolve_repo(&self.repo_root)
            .ok_or_else(|| "pass --repo OWNER/REPO".to_string())
    }

    fn view(&mut self, issue: u64) -> Result<super::resolve::IssueView, String> {
        #[derive(serde::Deserialize)]
        struct Raw {
            #[serde(default)]
            title: Option<String>,
            #[serde(default)]
            body: Option<String>,
            #[serde(default)]
            labels: Vec<RawLabel>,
        }
        #[derive(serde::Deserialize)]
        struct RawLabel {
            name: String,
        }
        let path = self.issue_path(issue);
        let r = self.gh(AccessIntent::Read, &["api", &path]);
        let Some(o) = r.ok_output() else {
            return Err(r.failure_reason(&format!("gh api {path}")));
        };
        let raw: Raw = serde_json::from_slice(&o.stdout).map_err(|e| e.to_string())?;
        Ok(super::resolve::IssueView {
            title: raw.title.unwrap_or_default(),
            body: raw.body.unwrap_or_default(),
            labels: raw.labels.into_iter().map(|l| l.name).collect(),
        })
    }

    fn comments(&mut self, issue: u64) -> Result<Vec<serde_json::Value>, String> {
        self.issue_comments(issue)
    }

    fn body_history(&mut self, issue: u64) -> Result<Vec<super::resolution::BodyEdit>, String> {
        // GraphQL-only data (REST exposes no body versions), like the
        // comments fallback (#10025). Read on the #15108 fallback path only.
        let repo = super::resolve::ResolveForge::repo(self)?;
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| format!("repository `{repo}` is not owner/repo"))?;
        let query = super::resolution::body_history_query();
        let f_owner = format!("owner={owner}");
        let f_name = format!("name={name}");
        let f_number = format!("number={issue}");
        let args = [
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "-f",
            &f_owner,
            "-f",
            &f_name,
            "-F",
            &f_number,
        ];
        let r = self.gh_for(Some(&repo), AccessIntent::Read, &args);
        let Some(o) = r.ok_output() else {
            return Err(r.failure_reason("gh api graphql userContentEdits"));
        };
        super::resolution::parse_body_history(&o.stdout)
            .ok_or_else(|| "the userContentEdits response does not parse".to_string())
    }

    fn collaborator_permission(&mut self, repo: &str, login: &str) -> Option<String> {
        crate::cli::collaborator_permission(
            "operator_decision.permission",
            repo,
            login,
            &self.repo_root,
        )
    }

    fn post_comment(&mut self, issue: u64, body: &str) -> Result<(), String> {
        self.check_write()?;
        let path = format!("{}/comments", self.issue_path(issue));
        self.send_json("POST", &path, &serde_json::json!({ "body": body }))
    }

    fn remove_label(&mut self, issue: u64, label: &str) -> Result<(), String> {
        Forge::remove_label(self, issue, label)
    }
}

/// Resolve the checkout root `create-issue.sh` and `gh` run in.
#[must_use]
pub fn default_repo_root() -> PathBuf {
    crate::repo_root::find_repo_root_from_cwd().unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod journal_tests {
    use super::*;
    use crate::observability::pick_journal::{parse, set_test_journal, JournalEntry};

    fn journaled(req: &ApplyRequest, code: i32) -> Vec<JournalEntry> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        set_test_journal(Some(path.clone()));
        journal_applied(req, code);
        set_test_journal(None);
        parse(&std::fs::read_to_string(&path).unwrap_or_default())
    }

    #[test]
    fn a_landed_decision_on_an_issue_journals_one_escalated_write() {
        let req = ApplyRequest {
            target: Target::Existing(42),
            also_labels: Vec::new(),
            remove_labels: Vec::new(),
            dry_run: false,
        };
        assert!(matches!(
            journaled(&req, exit::OK).as_slice(),
            [JournalEntry::Applied { number: 42, action, by, .. }]
                if action == "escalated" && by == "operator_decision"
        ));
        assert!(journaled(&req, exit::FORGE).is_empty(), "a failed apply");
        assert!(journaled(&req, exit::REFUSED).is_empty(), "a refused apply");
        let dry = ApplyRequest {
            dry_run: true,
            ..req.clone()
        };
        assert!(journaled(&dry, exit::OK).is_empty(), "a dry run wrote nothing");
        let new = ApplyRequest {
            target: Target::New {
                title: "t".to_string(),
            },
            ..req
        };
        assert!(journaled(&new, exit::OK).is_empty(), "a new filing is no verdict");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod broker_route_tests {
    use super::*;
    use crate::fleet_curation_broker::{Broker, Transport};
    use std::cell::RefCell;

    /// Answers from a script and records every request body.
    struct Fake {
        seen: RefCell<Vec<serde_json::Value>>,
        answers: RefCell<std::collections::VecDeque<Result<(u16, String), String>>>,
    }

    impl Fake {
        fn new(answers: Vec<Result<(u16, String), String>>) -> Self {
            Self {
                seen: RefCell::new(Vec::new()),
                answers: RefCell::new(answers.into()),
            }
        }

        fn broker(&self) -> Broker<&Self> {
            Broker::with_transport("http://broker.test", "test-key", self)
        }

        fn requests(&self) -> Vec<serde_json::Value> {
            self.seen.borrow().clone()
        }
    }

    impl Transport for &Fake {
        fn post_json(&self, _url: &str, _key: &str, body: &str) -> Result<(u16, String), String> {
            self.seen
                .borrow_mut()
                .push(serde_json::from_str(body).unwrap());
            self.answers
                .borrow_mut()
                .pop_front()
                .expect("one answer per call")
        }
    }

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    fn read_back(
        body_changed: bool,
        added: &[&str],
        removed: &[&str],
    ) -> Result<(u16, String), String> {
        Ok((
            200,
            serde_json::json!({
                "number": 7,
                "body_changed": body_changed,
                "labels_added": added,
                "labels_removed": removed,
                "replayed": false,
            })
            .to_string(),
        ))
    }

    #[test]
    fn a_fleet_edit_is_one_scoped_call_and_reports_the_read_back() {
        let fake = Fake::new(vec![read_back(true, &["loom:blocked"], &["loom:building"])]);
        let edit = Edit {
            body: Some(
                "prose\n<!-- loom:park Blocked by: #5 by=builder at=2026-01-01T00:00:00Z -->\n"
                    .into(),
            ),
            add: labels(&["loom:blocked"]),
            remove: labels(&["loom:building"]),
        };
        let applied = edit_through_broker(&fake.broker(), "Acme/Widgets", 7, &edit).unwrap();
        assert_eq!(
            applied,
            AppliedEdit {
                body_changed: true,
                labels_added: labels(&["loom:blocked"]),
                labels_removed: labels(&["loom:building"]),
            }
        );
        let requests = fake.requests();
        assert_eq!(requests.len(), 1, "one operation carries the whole edit");
        assert_eq!(requests[0]["repo"], "acme/widgets", "lowercased, as every op sends it");
        assert_eq!(requests[0]["number"], 7);
        assert_eq!(requests[0]["body"], edit.body.as_deref().unwrap());
        assert_eq!(requests[0]["add_labels"], serde_json::json!(["loom:blocked"]));
        assert_eq!(requests[0]["remove_labels"], serde_json::json!(["loom:building"]));
    }

    #[test]
    fn a_fleet_edit_that_changes_nothing_contacts_nobody() {
        let fake = Fake::new(vec![]);
        let empty = Edit::default();
        assert_eq!(
            edit_through_broker(&fake.broker(), "acme/widgets", 7, &empty).unwrap(),
            AppliedEdit::default()
        );
        assert!(fake.requests().is_empty());
    }

    #[test]
    fn a_label_outside_loom_is_refused_before_the_broker_is_contacted() {
        let fake = Fake::new(vec![]);
        let edit = Edit {
            body: None,
            add: labels(&["loom:blocked"]),
            remove: labels(&["codex-pilot"]),
        };
        let err = edit_through_broker(&fake.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(err.contains("loom: labels only") && err.contains("codex-pilot"), "{err}");
        assert!(fake.requests().is_empty(), "nothing was sent");
    }

    #[test]
    fn a_broker_refusal_or_outage_is_the_edit_failure_with_no_retry() {
        let refused = Fake::new(vec![Ok((
            403,
            r#"{"error":"repo_not_allowed","detail":"acme/widgets is not in the marker edit op's repo list (marker-edit-policy.json repos)","status":403,"request_id":"6f1c2d0e-0000-4000-8000-000000000001"}"#
                .to_owned(),
        ))]);
        let edit = Edit {
            body: Some("b".into()),
            ..Edit::default()
        };
        let err = edit_through_broker(&refused.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(err.contains("fleet broker refused (403 repo_not_allowed)"), "{err}");
        assert!(
            err.contains("acme/widgets is not in the marker edit op's repo list"),
            "the broker's own reason reaches the person: {err}"
        );
        assert_eq!(refused.requests().len(), 1);

        let outage = Fake::new(vec![Err("connection refused".to_owned())]);
        let err = edit_through_broker(&outage.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(err.contains("fleet broker unreachable"), "{err}");
        assert_eq!(outage.requests().len(), 1);
    }

    /// The broker's one error shape (2am#9336): a 4xx carries its `detail`,
    /// a 5xx keeps that for its log and names it by `request_id`, and a
    /// marker edit that failed after a write says what it confirmed. The
    /// sketch's `message` was never the field's name, so it is not read.
    #[test]
    fn a_refusal_carries_the_brokers_detail_request_id_and_confirmed_steps() {
        let edit = Edit {
            body: Some("b".into()),
            add: labels(&["loom:blocked"]),
            remove: labels(&["loom:building"]),
        };

        let pr = Fake::new(vec![Ok((
            403,
            r#"{"error":"pr_target_rejected","detail":"acme/widgets#7 is a pull request; v1 writes to issues only","status":403,"request_id":"6f1c2d0e-0000-4000-8000-000000000002"}"#
                .to_owned(),
        ))]);
        let err = edit_through_broker(&pr.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(
            err.contains(
                "pr_target_rejected): acme/widgets#7 is a pull request; v1 writes to issues only"
            ),
            "{err}"
        );

        // A failure after the body write: the steps the broker confirmed are
        // named, with the way to finish the edit.
        let partial = Fake::new(vec![Ok((
            502,
            r#"{"error":"partially_applied","status":502,"request_id":"6f1c2d0e-0000-4000-8000-000000000003","applied":{"body":true,"labels_added":[],"labels_removed":[]}}"#
                .to_owned(),
        ))]);
        let err = edit_through_broker(&partial.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(err.contains("fleet broker refused (502 partially_applied)"), "{err}");
        assert!(
            err.contains("under request_id 6f1c2d0e-0000-4000-8000-000000000003"),
            "the operator's pointer to the broker's log: {err}"
        );
        assert!(
            err.contains(
                "confirmed on the issue before the failure: body written, labels added [], \
                 labels removed []; re-run the command to finish the edit"
            ),
            "{err}"
        );

        let half = Fake::new(vec![Ok((
            502,
            r#"{"error":"partially_applied","status":502,"request_id":"6f1c2d0e-0000-4000-8000-000000000004","applied":{"body":true,"labels_added":["loom:blocked"],"labels_removed":[]}}"#
                .to_owned(),
        ))]);
        let err = edit_through_broker(&half.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(
            err.contains("body written, labels added [loom:blocked], labels removed []"),
            "{err}"
        );

        // A 5xx without confirmed steps keeps its detail for the log: the
        // person gets the id that finds it.
        let opaque = Fake::new(vec![Ok((
            502,
            r#"{"error":"github_error","status":502,"request_id":"6f1c2d0e-0000-4000-8000-000000000005"}"#
                .to_owned(),
        ))]);
        let err = edit_through_broker(&opaque.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(
            err.contains(
                "fleet broker refused (502 github_error); the broker kept its reason for \
                          its log, under request_id 6f1c2d0e-0000-4000-8000-000000000005"
            ),
            "{err}"
        );

        // A 409 after a write carries both its reason and the confirmed steps.
        let conflict = Fake::new(vec![Ok((
            409,
            r#"{"error":"marker_edit_not_converged","detail":"label confirmation: not loom:blocked","status":409,"request_id":"6f1c2d0e-0000-4000-8000-000000000006","applied":{"body":true,"labels_added":[],"labels_removed":[]}}"#
                .to_owned(),
        ))]);
        let err = edit_through_broker(&conflict.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert!(
            err.contains("409 marker_edit_not_converged): label confirmation: not loom:blocked")
                && err.contains("body written"),
            "{err}"
        );

        // The sketch's `message` is not the broker's field: nothing is read
        // into the detail from it.
        let sketch = Fake::new(vec![Ok((
            403,
            r#"{"error":"label_refused","message":"codex-pilot is not a loom: label"}"#.to_owned(),
        ))]);
        let err = edit_through_broker(&sketch.broker(), "acme/widgets", 7, &edit).unwrap_err();
        assert_eq!(err, "fleet broker refused (403 label_refused)");
    }

    #[test]
    fn a_replayed_edit_reports_the_recorded_result() {
        let replayed = Fake::new(vec![Ok((
            200,
            r#"{"number":7,"body_changed":false,"labels_added":["loom:blocked"],
                "labels_removed":[],"replayed":true}"#
                .to_owned(),
        ))]);
        let edit = Edit {
            body: None,
            add: labels(&["loom:blocked"]),
            remove: Vec::new(),
        };
        let applied = edit_through_broker(&replayed.broker(), "acme/widgets", 7, &edit).unwrap();
        assert!(!applied.body_changed);
        assert_eq!(applied.labels_added, labels(&["loom:blocked"]));
    }
}
