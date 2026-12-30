//! `loom-daemon guide create-docs-pr --docs-worktree <DIR>` — Guide Step 5
//! as one command (issue #15851).
//!
//! Step 5 used to be a 274-line inline bash function in the role prompt
//! (`create_docs_pr()` and five helpers). A runtime that pastes a block
//! verbatim ran it. The Codex runtime read it as a specification and
//! hand-wrote the tail instead: its own commit subject, and a `gh pr create`
//! body reduced to the fast-path marker plus free prose — no
//! `WORK_PLAN check` receipt line, no footer. The receipt producer #14204
//! added therefore did not exist on that runtime, and the #15220 gate it
//! feeds sent every WORK_PLAN-touching docs PR to a full review. No wording
//! makes an agent execute a 274-line function; what the prompt can do is
//! name one command, and make that command the only way to get the tail
//! right. The commit, the body, the receipt line and every side effect are
//! produced here, mechanically, or the verb exits non-zero.
//!
//! # What it does, in the retired function's order
//!
//! Every step is ported; none is dropped.
//!
//! 1. Verify the marked worktree is registered in this workspace’s Guide docs slot.
//! 2. Stage `WORK_LOG.md`, `WORK_PLAN.md`, `README.md` minus the repo's
//!    evidence-pinned paths (#13897), then `work_log/WORK_LOG_YYYY-MM.md`
//!    archives by exact pattern (#12634), pinned ones skipped.
//! 3. Run the repo's `.loom/docs-post-stage.sh` hook (#13892) and stage the
//!    worktree-relative paths it prints; any hook failure is fail-closed.
//! 4. Nothing staged: release the lock and stop.
//! 5. Step 3 bypass check (#16079): if `WORK_PLAN.md` is staged and its
//!    `guide:plan-body` region changed without a matching `written` receipt
//!    or made a stamp-only edit to the region (#15220), fail closed
//!    (discard the diff, release the lock, open no PR) naming Step 3's
//!    `update_work_plan()`.
//! 6. Pool pressure (#6135, #14162): at or above the threshold inside the
//!    max-defer ceiling, discard the diff, release the lock and defer.
//! 7. Commit, re-run Step 1's paged, fail-closed open-docs-PR check (#5615, #7354,
//!    #15841), push.
//! 8. `gh pr create` with the title, the label, the template body, the
//!    #14204 receipt line read from the receipt file, and the footer.
//! 9. Record telemetry before the lock goes (#6136), run the #14176
//!    closing-reference backstop, release the lock.
//!
//! The docs-guide lock is released on every exit, including the ones where
//! the shell fell through a failed `git push` or `gh pr create` and still
//! returned 0. Those failures are errors here.
//!
//! # Deliberate divergences from the shell
//!
//! - The three fixed paths are staged one at a time, and a path the repo
//!   does not have is skipped. One `git add -- A B C` stages nothing at all
//!   when one of the three is absent (git rejects the whole pathspec list),
//!   so a repo without a `README.md` could never get a docs PR.
//! - The receipt is read from the receipt file only. The shell preferred a
//!   process-global when Step 3 and Step 5 shared one shell; a subprocess
//!   cannot see it, and `record_work_plan_receipt()` mirrors every outcome
//!   into the file (#14259) anyway.
//! - Pool pressure is read in-process (`capacity::read_ranking`, the same
//!   rows `loom-daemon tokens pressure` prints from), not by spawning the
//!   daemon. A reading that is not a bare decimal is still pressure-unknown
//!   and still fails closed, as #14162 requires.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::guide_work_plan::{read_field, DocsWorktreeArgs, BODY_END, BODY_START, RECEIPT_FILE};
use crate::cmd_out::{self, decode_json, CmdOutcome, Query};
use crate::forge_call_stats::{ops, ForgeOp};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};

/// The title of every Guide docs PR. One half of the role prompt's
/// `GUIDE_DOCS_PR_EXCLUDE` predicate (#5454);
/// `the_predicate_matches_the_role_prompt` keeps the two from drifting.
pub(crate) const DOCS_PR_TITLE: &str = "docs: Guide document maintenance update";
/// The head-branch prefix `docs-worktree.sh` gives a docs branch: the other
/// half of that predicate, and what both open-docs-PR checks filter on.
pub(crate) const DOCS_BRANCH_PREFIX: &str = "docs/guide-update";
const DOCS_PR_LABEL: &str = "loom:review-requested";

const COMMIT_SUBJECT: &str = "docs: update WORK_LOG, WORK_PLAN, and README";
const COMMIT_BODY: &str = "Automated document maintenance by Guide triage agent.";

pub(crate) const SENTINEL: &str = ".loom-managed";
const POST_STAGE_HOOK: &str = ".loom/docs-post-stage.sh";
const ARCHIVE_DIR: &str = "work_log";
const WORK_PLAN_PATH: &str = "WORK_PLAN.md";
const FIXED_DOC_PATHS: [&str; 3] = ["WORK_LOG.md", WORK_PLAN_PATH, "README.md"];
const PLAN_STAMP_PREFIX: &str = "_Generated: ";
const PLAN_STAMP_SUFFIX: &str = " (snapshot; compare against live labels)_";
const LOCK_SCRIPT: &str = ".loom/scripts/docs-guide-lock.sh";
const TELEMETRY_SCRIPT: &str = ".loom/scripts/guide-docs-telemetry.sh";

const ENV_PINNED_PATHS: &str = "LOOM_GUIDE_DOCS_PINNED_PATHS";
const ENV_POOL_PRESSURE_THRESHOLD: &str = "LOOM_GUIDE_POOL_PRESSURE_THRESHOLD";
const ENV_POOL_PRESSURE_MAX_DEFER_SECS: &str = "LOOM_GUIDE_POOL_PRESSURE_MAX_DEFER_SECS";
const ENV_POOL_PRESSURE_NOW: &str = "LOOM_GUIDE_POOL_PRESSURE_NOW";

/// `guide.docsMaintenance.poolPressureThreshold` when neither config nor
/// the environment names one.
pub(crate) const DEFAULT_POOL_PRESSURE_THRESHOLD: f64 = 0.7;
/// `guide.docsMaintenance.poolPressureMaxDeferSecs` when neither config nor
/// the environment names one: four hours.
pub(crate) const DEFAULT_POOL_PRESSURE_MAX_DEFER_SECS: i64 = 14400;

/// A hang ceiling for a `git` command that touches only this machine.
const GIT_LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
/// A hang ceiling for `git commit` (repo hooks) and `git push` (network).
const GIT_REMOTE_TIMEOUT: Duration = Duration::from_secs(600);
const GH_READ_TIMEOUT: Duration = Duration::from_secs(60);
const GH_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(30);
/// A repo-provided hook has no contract on runtime; bound it anyway.
const HOOK_TIMEOUT: Duration = Duration::from_secs(600);

/// `gh pr list --state merged`: no inventory row lists a repository's merged
/// PRs; this read only anchors Step 4b's max-defer ceiling.
const MERGED_PR_LIST: ForgeOp = ForgeOp::uninventoried(
    "no inventory row lists a repository's merged PRs; anchors Step 4b's max-defer ceiling",
);
/// `gh pr close`: no inventory row; the #14176 backstop is its only caller.
const PR_CLOSE: ForgeOp = ForgeOp::uninventoried(
    "no inventory row for gh pr close; the #14176 backstop is its only caller",
);

/// Where the #14204 receipt line is spliced into [`PR_BODY_TEMPLATE`].
pub(crate) const RECEIPT_PLACEHOLDER: &str = "@@WORK_PLAN_RECEIPT_LINE@@";

/// The docs PR body. `gh pr create` receives it without a trailing newline,
/// as the shell's `$(cat <<'PRBODY' …)` command substitution produced it.
///
/// The `### Changes` note is posted verbatim, so it must stay free of a
/// closing keyword next to a reference (#14176);
/// `the_body_never_puts_a_closing_keyword_before_a_reference` pins that for
/// the whole body, the note included.
pub(crate) const PR_BODY_TEMPLATE: &str = r##"<!-- loom:docs-only-fast-path -->
## Summary

Automated document maintenance by the Guide triage agent.

### Changes
<!-- Keyword safety (#14176): never put a closing keyword (close, closes, or the fix/resolve families in any tense) immediately before an issue or PR reference — GitHub parses `<keyword> #N` as a closing link, and merging this docs-only PR would then close the referenced issue. Describe dropped or merged items as "drops completed <refs>" or "drops <refs>"; the intervening word breaks the link. -->
- **WORK_LOG.md**: Appended entries for recently merged PRs and closed issues
@@WORK_PLAN_RECEIPT_LINE@@
- **README.md**: Updated if architectural changes were detected
- Plus any files reported by the repo's `.loom/docs-post-stage.sh` hook, if installed (e.g. a regenerated freshness envelope)

### Context
This PR is generated automatically by the Guide role as part of its triage cycle.
See 2AMLogic/loom#1784 for the feature specification (this template ships to every Loom-managed repo, so the reference must be fully qualified).

This PR normally stages only `WORK_LOG.md`/`WORK_PLAN.md`/`README.md` (see
`loom-daemon guide create-docs-pr`), so it qualifies for the docs-only fast
path (2AMLogic/loom#6134) Judge and Champion apply to any PR whose
changed-file list matches that exact set — EXCEPT when the repo's
`.loom/docs-post-stage.sh` hook (2AMLogic/loom#13892) reported additional
files (e.g. a regenerated integrity envelope): those land in the same PR,
which simply falls off the fast path to a full review. The
`<!-- loom:docs-only-fast-path -->` marker above is informational only —
Judge and Champion never trust it (or this section's prose) and always
re-derive the changed-file list themselves from the paginated files API
before taking the fast path.

---
*Automated by Guide role - document maintenance phase*"##;

#[derive(clap::Args)]
pub(crate) struct CreateDocsPrArgs {
    #[command(flatten)]
    wt: DocsWorktreeArgs,
}

impl CreateDocsPrArgs {
    pub(crate) fn run(self) -> Result<()> {
        let root =
            crate::repo_root::find_repo_root_from_cwd().context("locate the Guide workspace")?;
        with_lock_release(&root, &mut std::io::stdout().lock(), |log| {
            let config = DocsMaintenanceConfig::load(&root);
            let knobs = Knobs::resolve(|key| std::env::var(key).ok(), &config)?;
            let docs_worktree = self.wt.docs_worktree.canonicalize().with_context(|| {
                format!("resolve --docs-worktree {}", self.wt.docs_worktree.display())
            })?;
            let env = DocsPrEnv {
                root: root.clone(),
                docs_worktree,
                gh_program: crate::write_scope::default_gh(),
                knobs,
                read_pressure: pool_pressure,
            };
            run_steps(&env, log)
        })
    }
}

/// Everything the verb needs from its surroundings. The CLI fills it from
/// argv, the working directory and the environment; tests fill it from a
/// fixture so nothing here reads process-global state.
#[derive(Debug, Clone)]
pub(crate) struct DocsPrEnv {
    /// The owning workspace root holding
    /// `.loom/config.json` and the `.loom/scripts/` the verb calls.
    pub(crate) root: PathBuf,
    /// `--docs-worktree`: the Guide docs worktree.
    pub(crate) docs_worktree: PathBuf,
    /// The same executable probes write permission and performs the forge calls.
    pub(crate) gh_program: PathBuf,
    pub(crate) knobs: Knobs,
    /// Read the workspace's ranking only after staging finds a change.
    pub(crate) read_pressure: fn(&Path) -> PoolPressure,
}

/// The `guide.docsMaintenance` settings and test seams the verb honours,
/// each resolved environment > config > default.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Knobs {
    /// Paths a repo pins into committed evidence records; never staged.
    pub(crate) pinned_paths: Vec<String>,
    pub(crate) pool_pressure_threshold: f64,
    pub(crate) pool_pressure_max_defer_secs: i64,
    /// `LOOM_GUIDE_POOL_PRESSURE_NOW` (a test seam), else now.
    pub(crate) now_secs: i64,
}

impl Knobs {
    /// # Errors
    ///
    /// When an environment override is set but is not the number it names.
    pub(crate) fn resolve(
        env: impl Fn(&str) -> Option<String>,
        config: &DocsMaintenanceConfig,
    ) -> Result<Self> {
        // `${VAR:-…}`: an empty override is no override and falls through to
        // the config value.
        let env = |key: &str| env(key).filter(|value| !value.trim().is_empty());
        let number = |key: &str, configured: Option<f64>, default: f64| match env(key) {
            Some(raw) => raw
                .trim()
                .parse::<f64>()
                .with_context(|| format!("{key} is not a number: {raw:?}")),
            None => Ok(configured.unwrap_or(default)),
        };
        let integer = |key: &str, configured: Option<i64>, default: i64| match env(key) {
            Some(raw) => raw
                .trim()
                .parse::<i64>()
                .with_context(|| format!("{key} is not an integer: {raw:?}")),
            None => Ok(configured.unwrap_or(default)),
        };
        Ok(Self {
            pinned_paths: match env(ENV_PINNED_PATHS) {
                Some(raw) => raw.split_whitespace().map(str::to_owned).collect(),
                None => config.pinned_paths.clone(),
            },
            pool_pressure_threshold: number(
                ENV_POOL_PRESSURE_THRESHOLD,
                config.pool_pressure_threshold,
                DEFAULT_POOL_PRESSURE_THRESHOLD,
            )?,
            pool_pressure_max_defer_secs: integer(
                ENV_POOL_PRESSURE_MAX_DEFER_SECS,
                config.pool_pressure_max_defer_secs,
                DEFAULT_POOL_PRESSURE_MAX_DEFER_SECS,
            )?,
            now_secs: match env(ENV_POOL_PRESSURE_NOW) {
                Some(raw) => raw.trim().parse::<i64>().with_context(|| {
                    format!("{ENV_POOL_PRESSURE_NOW} is not an integer: {raw:?}")
                })?,
                None => Utc::now().timestamp(),
            },
        })
    }
}

/// The `guide.docsMaintenance` block of `.loom/config.json`.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct DocsMaintenanceConfig {
    pub(crate) pinned_paths: Vec<String>,
    pub(crate) pool_pressure_threshold: Option<f64>,
    pub(crate) pool_pressure_max_defer_secs: Option<i64>,
}

impl DocsMaintenanceConfig {
    /// A missing or unreadable file is the empty block, exactly as the
    /// shell's `jq … 2>/dev/null` defaulted.
    pub(crate) fn load(root: &Path) -> Self {
        fs::read_to_string(root.join(".loom/config.json"))
            .map_or_else(|_| Self::default(), |text| Self::parse(&text))
    }

    /// Anything that is not the documented shape falls back to its default:
    /// `pinnedPaths` must be an array of strings (so nothing is ever wrongly
    /// excluded from staging), the two pressure knobs must be numbers.
    pub(crate) fn parse(text: &str) -> Self {
        let value: serde_json::Value =
            serde_json::from_str(text).unwrap_or(serde_json::Value::Null);
        let docs = value.pointer("/guide/docsMaintenance");
        let key = |name: &str| docs.and_then(|block| block.get(name));
        let pinned_paths = key("pinnedPaths")
            .and_then(serde_json::Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
        Self {
            pinned_paths,
            pool_pressure_threshold: key("poolPressureThreshold")
                .and_then(serde_json::Value::as_f64),
            pool_pressure_max_defer_secs: key("poolPressureMaxDeferSecs")
                .and_then(serde_json::Value::as_i64),
        }
    }
}

/// The pool-pressure reading. A read that produces no number is not "no
/// pressure" (#14162): it is [`PoolPressure::Unknown`] and defers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PoolPressure {
    /// The fraction of pool accounts that are not `available`.
    At(f64),
    /// No reading at all.
    Unknown,
}

impl PoolPressure {
    /// Classify what `loom-daemon tokens pressure` would have printed. A
    /// reading is a bare decimal number (`0`, `0.7500`); anything else —
    /// empty output, a stray line, `0.7.5`, `.5`, `5.` — is not one.
    #[must_use]
    pub(crate) fn of(reading: &str) -> Self {
        let reading = reading.trim();
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        let mut parts = reading.split('.');
        let is_reading = match (parts.next(), parts.next(), parts.next()) {
            (Some(whole), None, None) => digits(whole),
            (Some(whole), Some(frac), None) => digits(whole) && digits(frac),
            _ => false,
        };
        if is_reading {
            reading.parse().ok().map_or(Self::Unknown, Self::At)
        } else {
            Self::Unknown
        }
    }
}

/// The pool pressure for the workspace at `root`: the fraction
/// `loom-daemon tokens pressure` prints, from the same ranking rows.
#[must_use]
pub(crate) fn pool_pressure(root: &Path) -> PoolPressure {
    PoolPressure::of(&crate::cli::tokens::format_pressure(crate::capacity::read_ranking(root)))
}

/// Why a tick sits at or above the pool-pressure threshold, as the line to
/// print. `None` below it: nothing to decide, and the merge clock is never
/// read, so a cheap tick stays cheap (#6135 AC4).
#[must_use]
pub(crate) fn pressure_reason(pressure: PoolPressure, threshold: f64) -> Option<String> {
    match pressure {
        PoolPressure::At(fraction) if fraction < threshold => None,
        PoolPressure::At(fraction) => {
            Some(format!("Token pool pressure {fraction:.4} >= threshold {threshold}"))
        }
        PoolPressure::Unknown => Some(
            "Pool pressure UNAVAILABLE (the pool-pressure reading produced no number) \
             -- treating the unknown as pressure (#14162)"
                .to_string(),
        ),
    }
}

/// What the pool-pressure gate (#6135) decides for a tick at or above the
/// threshold that has a real delta to file. Both variants carry the line to
/// print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PressureVerdict {
    /// The max-defer ceiling elapsed (or no docs PR ever merged), so doc
    /// maintenance does not starve.
    FileAnyway(String),
    /// Inside the ceiling.
    Defer(String),
}

#[must_use]
pub(crate) fn pressure_verdict(
    reason: String,
    last_merged_epoch: i64,
    now_epoch: i64,
    max_defer_secs: i64,
) -> PressureVerdict {
    let elapsed = now_epoch - last_merged_epoch;
    if last_merged_epoch > 0 && elapsed < max_defer_secs {
        PressureVerdict::Defer(format!(
            "{reason}, and only {elapsed}s since the last docs-maintenance PR merged \
             (< {max_defer_secs}s max-defer ceiling) -- deferring document maintenance \
             to a later tick."
        ))
    } else {
        PressureVerdict::FileAnyway(format!(
            "{reason}, but the {max_defer_secs}s max-defer ceiling has elapsed \
             (or no prior docs-maintenance PR ever merged) -- filing anyway."
        ))
    }
}

/// The #14204 receipt `update_work_plan()` (Step 3) machine-recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkPlanReceipt {
    pub(crate) outcome: String,
    /// `None` when the file carries no hash or an empty one: the body then
    /// says `none`, as the shell's `${wp_hash:-none}` did.
    pub(crate) render_hash: Option<String>,
}

/// Read the receipt from the docs worktree’s Git directory. `None`
/// when there is no file, no `receipt=` line, or an empty one: the body then
/// says `NOT RUN`, visible rather than silent. An unreadable receipt never
/// fails the tick.
#[must_use]
pub(crate) fn read_work_plan_receipt(docs_worktree: &Path) -> Option<WorkPlanReceipt> {
    let outcome = read_field(docs_worktree, "receipt")
        .ok()
        .flatten()
        .filter(|value| !value.is_empty())?;
    let render_hash = read_field(docs_worktree, "render_hash")
        .ok()
        .flatten()
        .filter(|hash| !hash.is_empty());
    Some(WorkPlanReceipt {
        outcome,
        render_hash,
    })
}

/// The docs PR body with the receipt line in place of the placeholder.
#[must_use]
pub(crate) fn render_pr_body(receipt: Option<&WorkPlanReceipt>, now_utc: &str) -> String {
    let line = match receipt {
        Some(receipt) => format!(
            "- **WORK_PLAN check**: {} (render-hash {}, {now_utc})",
            receipt.outcome,
            receipt.render_hash.as_deref().unwrap_or("none")
        ),
        None => format!("- **WORK_PLAN check**: NOT RUN (render-hash none, {now_utc})"),
    };
    PR_BODY_TEMPLATE.replace(RECEIPT_PLACEHOLDER, &line)
}

/// The docs PR the role prompt's `GUIDE_DOCS_PR_EXCLUDE` predicate matches
/// (#5454): a `docs/guide-update` head, or the exact docs title.
#[must_use]
pub(crate) fn is_docs_maintenance_pr(head_ref_name: &str, title: &str) -> bool {
    head_ref_name.starts_with(DOCS_BRANCH_PREFIX) || title == DOCS_PR_TITLE
}

/// Epoch seconds of the most recently merged docs-maintenance PR, or 0 when
/// none ever merged (or none is readable): the #6135 max-defer anchor.
#[must_use]
fn newest_docs_merge_epoch(rows: &[PrRow]) -> i64 {
    rows.iter()
        .filter(|row| is_docs_maintenance_pr(&row.head_ref_name, &row.title))
        .filter_map(|row| row.merged_at.as_deref())
        .filter_map(|merged_at| DateTime::parse_from_rfc3339(merged_at).ok())
        .map(|merged_at| merged_at.timestamp())
        .max()
        .unwrap_or(0)
}

/// Run Guide Step 5 and release the docs-guide lock on every exit.
///
/// The lock the tick acquired in Step 1 is this verb's to let go of from
/// the moment it is entered: no later step of the prompt does it, so a
/// refusal, a fail-closed hook or a failed push all release it here rather
/// than leave it to the stale-lock reaper.
///
/// # Errors
///
/// When the worktree is not a Loom-managed one, the post-stage hook fails
/// closed, or a `git`/`gh` step fails. The lock is released first.
fn with_lock_release(
    root: &Path,
    log: &mut dyn Write,
    tick: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let outcome = tick(log);
    release_lock(root, log);
    outcome
}

fn run_steps(env: &DocsPrEnv, log: &mut dyn Write) -> Result<()> {
    ensure_docs_worktree(&env.root, &env.docs_worktree)?;
    let branch = current_branch(env)?;
    stage_fixed_paths(env, log)?;
    stage_archives(env)?;
    post_stage_hook(env)?;
    let changed = staged_paths(env)?;
    if changed.is_empty() {
        writeln!(log, "No document changes to commit.")?;
        return Ok(());
    }
    let receipt = read_work_plan_receipt(&env.docs_worktree);
    verify_work_plan_region_receipt(env, &changed, receipt.as_ref())?;

    // Below the threshold there is nothing to decide and the merge clock is
    // never read.
    let pressure = (env.read_pressure)(&env.root);
    if let Some(reason) = pressure_reason(pressure, env.knobs.pool_pressure_threshold) {
        match pressure_verdict(
            reason,
            last_docs_merge_epoch(env),
            env.knobs.now_secs,
            env.knobs.pool_pressure_max_defer_secs,
        ) {
            PressureVerdict::FileAnyway(line) => writeln!(log, "{line}")?,
            PressureVerdict::Defer(line) => {
                writeln!(log, "{line}")?;
                discard_worktree_changes(env);
                return Ok(());
            }
        }
    }

    // Vet the checkout git will push from. Pin the recheck, create and
    // closing-reference backstop to that same repository.
    let (decision, _) =
        crate::write_scope::may_write_decision(&env.docs_worktree, None, &env.gh_program);
    let target = match decision.verdict {
        crate::write_scope::Verdict::Allow(repo) => {
            GhTarget::repo(&repo).map_err(anyhow::Error::msg)?
        }
        crate::write_scope::Verdict::Deny(reason) => bail!("guide create-docs-pr: {reason}"),
    };
    let body = render_pr_body(receipt.as_ref(), &utc_stamp(Utc::now()));
    commit(env, log)?;
    match open_docs_pr(env, &target) {
        OpenDocsPr::None => {}
        OpenDocsPr::Found(number) => {
            writeln!(
                log,
                "Docs PR #{number} appeared (likely another fleet host's tick) since Step 1's \
                 check. Discarding this tick's local commit instead of opening a duplicate PR."
            )?;
            return Ok(());
        }
        OpenDocsPr::Unread(why) => {
            writeln!(
                log,
                "Could not re-read the whole open-PR listing before pushing ({why}). \
                 Discarding this tick's local commit instead of pushing or opening a PR on an \
                 unverified check (#15841)."
            )?;
            return Ok(());
        }
    }
    push(env, log, &branch)?;
    let pr_number = create_pr(env, &target, log, &branch, &body)?;
    record_telemetry(env, log, pr_number, &changed)?;
    closing_reference_backstop(env, &target, log, pr_number)
}

/// `date -u '+%Y-%m-%dT%H:%M:%SZ'`: the receipt line's timestamp, in the
/// shape the Judge/Champion gates accept (`[0-9TZ:-]+`).
#[must_use]
pub(crate) fn utc_stamp(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn ensure_docs_worktree(root: &Path, docs_worktree: &Path) -> Result<()> {
    let managed = fs::metadata(docs_worktree.join(SENTINEL)).is_ok_and(|meta| meta.is_file());
    if !managed {
        bail!(
            "refusing to run: {} is not a Loom-managed worktree (no {SENTINEL} sentinel); \
             pass the path .loom/scripts/docs-worktree.sh printed as --docs-worktree",
            docs_worktree.display()
        );
    }
    let worktrees = crate::worktree_root::worktree_root_readable(root);
    // Resolve the parent only: a docs-guide symlink to a sibling is not the slot.
    let slot = worktrees
        .canonicalize()
        .context("resolve the workspace worktree root")?
        .join("docs-guide");
    if docs_worktree != slot
        || !docs_worktree.join(".git").is_file()
        || !crate::worktree_ops::clean::registered_worktree_paths(root)
            .is_some_and(|paths| paths.contains(docs_worktree))
    {
        bail!(
            "refusing --docs-worktree {}: expected the registered Guide worktree at {}",
            docs_worktree.display(),
            slot.display()
        );
    }
    Ok(())
}

fn current_branch(env: &DocsPrEnv) -> Result<String> {
    let out = checked(env.git_local(&["branch", "--show-current"])?, "git branch --show-current")?;
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if branch.is_empty() {
        bail!(
            "{} is in detached HEAD state; docs-worktree.sh checks out a docs branch — \
             refusing to push it",
            env.docs_worktree.display()
        );
    }
    Ok(branch)
}

/// Stage the three fixed doc paths minus the evidence-pinned ones (#13897).
/// A pinned path with edits this tick is announced, never staged: the repo
/// that pins it owns its regeneration.
fn stage_fixed_paths(env: &DocsPrEnv, log: &mut dyn Write) -> Result<()> {
    for path in FIXED_DOC_PATHS {
        if is_pinned(&env.knobs.pinned_paths, path) {
            if has_worktree_edits(env, path) {
                writeln!(
                    log,
                    "WARNING: {path} is evidence-pinned (guide.docsMaintenance.pinnedPaths) \
                     and has document-maintenance edits this tick — NOT staging it into the \
                     docs PR. Regenerate it via this repo's own evidence regeneration recipe; \
                     Guide will not author a change to a pinned path (a PR that edits one can \
                     never pass CI)."
                )?;
            }
        } else {
            // A path can be absent on disk and still need its deletion staged.
            let files = checked(
                env.git_local(&["ls-files", "--cached", "--others", "--", path])?,
                "git ls-files for fixed document",
            )?;
            if !files.stdout.is_empty() {
                stage(env, path)?;
            }
        }
    }
    Ok(())
}

/// The pinned set is whitespace-separated, so a pinned path containing a
/// space can never match one of the fixed names: it fails safe, staging
/// everything.
#[must_use]
pub(crate) fn is_pinned(pinned_paths: &[String], path: &str) -> bool {
    pinned_paths.iter().any(|pinned| pinned == path)
}

fn has_worktree_edits(env: &DocsPrEnv, path: &str) -> bool {
    // `git diff --quiet -- <path>` exits 0 only when the worktree copy
    // equals the index; any other answer, including no answer at all, reads
    // as "has edits" so the WARNING is never silently skipped.
    !matches!(env.git_local(&["diff", "--quiet", "--", path]), Ok(out) if out.status.success())
}

/// Stage `work_log/WORK_LOG_YYYY-MM.md` archives by exact pattern, one file
/// at a time (#12634): never the directory, so an unrelated file placed
/// there is not swept into the docs PR.
fn stage_archives(env: &DocsPrEnv) -> Result<()> {
    let Ok(entries) = fs::read_dir(env.docs_worktree.join(ARCHIVE_DIR)) else {
        return Ok(());
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_archive_name(name))
        .collect();
    names.sort();
    for name in names {
        let archive = format!("{ARCHIVE_DIR}/{name}");
        if is_pinned(&env.knobs.pinned_paths, &archive) {
            continue;
        }
        stage(env, &archive)?;
    }
    Ok(())
}

/// `work_log/WORK_LOG_[0-9][0-9][0-9][0-9]-[0-9][0-9].md`, digit for digit.
#[must_use]
pub(crate) fn is_archive_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix("WORK_LOG_")
        .and_then(|rest| rest.strip_suffix(".md"))
    else {
        return false;
    };
    let mut parts = stem.split('-');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(year), Some(month), None) => all_digits(year, 4) && all_digits(month, 2),
        _ => false,
    }
}

fn all_digits(part: &str, len: usize) -> bool {
    part.len() == len && part.bytes().all(|b| b.is_ascii_digit())
}

/// `git add -- <path>`: exact-path staging, never `git add -A`. A failed
/// add is reported and the tick goes on, as it did in the shell: the
/// nothing-staged check decides what that means.
fn stage(env: &DocsPrEnv, path: &str) -> Result<()> {
    let out = env.git_local(&["add", "--", path])?;
    if !out.status.success() {
        eprintln!("guide: WARNING — could not stage {path}: {}", failure_detail(&out));
    }
    Ok(())
}

/// Run the repo's `.loom/docs-post-stage.sh` (#13892) and stage the paths it
/// prints. Any failure is fail-closed: the staged diff is discarded and no
/// PR is opened, because the PR would just fail the repo's integrity check.
fn post_stage_hook(env: &DocsPrEnv) -> Result<()> {
    let hook = env.docs_worktree.join(POST_STAGE_HOOK);
    let Ok(meta) = fs::metadata(&hook) else {
        return Ok(());
    };
    if !meta.is_file() || !is_executable(&meta) {
        return fail_closed(
            env,
            "Docs post-stage hook .loom/docs-post-stage.sh exists but is not an executable \
             regular file — failing closed: no docs PR this tick. chmod +x it or remove it; \
             the next tick retries."
                .to_string(),
        );
    }
    // `$PWD` is set to the path the hook is given, as the shell's
    // `cd "$DOCS_WT"` left it, so a hook comparing the two sees one spelling.
    let mut cmd = Command::new(&hook);
    cmd.current_dir(&env.docs_worktree)
        .env("DOCS_WT", &env.docs_worktree)
        .env("PWD", &env.docs_worktree)
        .stdin(Stdio::null());
    let out = match run_bounded(cmd, HOOK_TIMEOUT) {
        Ok(out) => out,
        Err(e) => {
            return fail_closed(
                env,
                format!(
                    "Docs post-stage hook .loom/docs-post-stage.sh could not be run ({e}) — \
                     failing closed: discarding this tick's staged docs diff, no docs PR. Fix \
                     .loom/docs-post-stage.sh; the next tick retries."
                ),
            );
        }
    };
    echo_stderr(&out);
    if !out.status.success() {
        return fail_closed(
            env,
            format!(
                "Docs post-stage hook exited {} — failing closed: discarding this tick's \
                 staged docs diff, no docs PR. Fix .loom/docs-post-stage.sh; the next tick \
                 retries.",
                exit_text(&out)
            ),
        );
    }
    for path in stdout_lines(&out.stdout) {
        if path.starts_with('/') || path.contains("..") {
            return fail_closed(
                env,
                format!(
                    "Docs post-stage hook printed an unsafe path ('{path}') — only \
                     worktree-relative paths without '..' are staged. Failing closed: no docs \
                     PR this tick."
                ),
            );
        }
        let staged = env.git_local(&["add", "--", &path]);
        if !matches!(&staged, Ok(out) if out.status.success()) {
            let detail = match &staged {
                Ok(out) => failure_detail(out),
                Err(e) => e.to_string(),
            };
            return fail_closed(
                env,
                format!(
                    "Docs post-stage hook printed '{path}' but it could not be staged \
                     (missing? outside the worktree?). Failing closed: no docs PR this tick. \
                     {detail}"
                ),
            );
        }
    }
    Ok(())
}

/// The hook's fail-closed exit: discard this tick's staged diff, then hand
/// the caller the error. The lock is released by [`create_docs_pr`].
fn fail_closed(env: &DocsPrEnv, message: String) -> Result<()> {
    discard_worktree_changes(env);
    bail!("{message}")
}

/// `git -C "$DOCS_WT" reset --hard HEAD`: what the shell ran on every
/// fail-closed hook path and on the pressure deferral. Steps 2-4 recompute
/// the same delta on the next tick.
fn discard_worktree_changes(env: &DocsPrEnv) {
    match env.git_local(&["reset", "--hard", "HEAD"]) {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "guide: WARNING — could not discard this tick's docs diff in {}: {}",
            env.docs_worktree.display(),
            failure_detail(&out)
        ),
        Err(e) => eprintln!(
            "guide: WARNING — could not discard this tick's docs diff in {}: {e}",
            env.docs_worktree.display()
        ),
    }
}

/// `git diff --cached --name-only`: what this tick staged, in the order git
/// lists it.
fn staged_paths(env: &DocsPrEnv) -> Result<Vec<String>> {
    let out = checked(
        env.git_local(&["diff", "--cached", "--name-only"])?,
        "git diff --cached --name-only",
    )?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Extracted `guide:plan-body` region of a `WORK_PLAN.md` blob, mirroring
/// #15220's `docs_only_fast_path_plan_region`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlanRegion {
    /// Neither marker line appears in the file.
    Absent,
    /// Exactly one `BODY_START` followed by one `BODY_END`, each alone on its
    /// line; trailing empty lines trimmed to match bash `$()` normalization.
    Present(Vec<String>),
    /// Missing one marker, duplicated either marker, or end before start.
    Malformed,
}

#[must_use]
pub(crate) fn extract_plan_region(text: &str) -> PlanRegion {
    extract_plan_region_lines(text.lines())
}

/// Judge splits on LF only. Let the receipt producer pass those lines
/// directly while keeping the staged-diff check's existing line handling.
pub(super) fn extract_plan_region_lines<'a>(lines: impl Iterator<Item = &'a str>) -> PlanRegion {
    let mut start_seen = false;
    let mut end_seen = false;
    let mut region = Vec::new();
    for line in lines {
        if line == BODY_START {
            if start_seen {
                return PlanRegion::Malformed;
            }
            start_seen = true;
        } else if line == BODY_END {
            if !start_seen || end_seen {
                return PlanRegion::Malformed;
            }
            end_seen = true;
        } else if start_seen && !end_seen {
            region.push(line.to_owned());
        }
    }
    if !start_seen && !end_seen {
        PlanRegion::Absent
    } else if start_seen && end_seen {
        while region.last().is_some_and(String::is_empty) {
            region.pop();
        }
        PlanRegion::Present(region)
    } else {
        PlanRegion::Malformed
    }
}

/// True when `line` matches `strip_plan_stamp()`'s exact pattern (#13909):
/// `^_Generated: .* \(snapshot; compare against live labels\)_$`.
#[must_use]
fn is_plan_stamp_line(line: &str) -> bool {
    line.strip_prefix(PLAN_STAMP_PREFIX)
        .is_some_and(|rest| rest.ends_with(PLAN_STAMP_SUFFIX))
}

/// Drop line 1 when it is the `_Generated: ...` stamp (#13909 / #15220).
/// Shared with the `written` receipt's hash derivation
/// ([`super::guide_work_plan::written_render_hash`], #17358), so the
/// producer and this check strip the same line.
#[must_use]
pub(super) fn strip_plan_stamp(region: &[String]) -> &[String] {
    match region.first() {
        Some(first) if is_plan_stamp_line(first) => &region[1..],
        _ => region,
    }
}

/// How a staged `WORK_PLAN.md` diff affects the `guide:plan-body` region,
/// mirroring #15220's `docs_only_fast_path_plan_check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanRegionChange {
    /// First creation, deletion, no markers on either side, or byte-identical
    /// region between markers (edit confined outside the region).
    Unchanged,
    /// Raw region changed, but the stamp-stripped body is unchanged (#15220
    /// rejects stamp-only edits because `update_work_plan()` records `'current'`
    /// and never writes one).
    StampOnly,
    /// The stamp-stripped body inside the `guide:plan-body` region changed.
    BodyChanged,
    /// Both `HEAD` and staged `WORK_PLAN.md` exist and at least one side has
    /// markers, but markers were added, removed, or malformed.
    MarkersChangedOrMalformed,
}

#[must_use]
pub(crate) fn classify_plan_region_change(
    base: Option<&str>,
    staged: Option<&str>,
) -> PlanRegionChange {
    let (Some(base), Some(staged)) = (base, staged) else {
        // First-ever creation (#14009) or deletion: not an in-place edit to an
        // existing `guide:plan-body` region.
        return PlanRegionChange::Unchanged;
    };
    match (extract_plan_region(base), extract_plan_region(staged)) {
        (PlanRegion::Absent, PlanRegion::Absent) => PlanRegionChange::Unchanged,
        (PlanRegion::Present(base_lines), PlanRegion::Present(staged_lines)) => {
            if base_lines == staged_lines {
                PlanRegionChange::Unchanged
            } else if strip_plan_stamp(&base_lines) == strip_plan_stamp(&staged_lines) {
                PlanRegionChange::StampOnly
            } else {
                PlanRegionChange::BodyChanged
            }
        }
        _ => PlanRegionChange::MarkersChangedOrMalformed,
    }
}

enum GitBlob<'a> {
    Head(&'a str),
    Index(&'a str),
}

fn git_read_optional_blob(env: &DocsPrEnv, blob: GitBlob<'_>) -> Result<Option<String>> {
    let (exists_args, spec) = match blob {
        GitBlob::Head(path) => (vec!["ls-tree", "-z", "HEAD", "--", path], format!("HEAD:{path}")),
        GitBlob::Index(path) => {
            (vec!["ls-files", "--cached", "-z", "--", path], format!(":{path}"))
        }
    };
    let listed = checked(env.git_local(&exists_args)?, "git list WORK_PLAN.md")?;
    if listed.stdout.is_empty() {
        return Ok(None);
    }
    let shown = checked(env.git_local(&["show", &spec])?, &format!("git show {spec}"))?;
    Ok(Some(String::from_utf8_lossy(&shown.stdout).into_owned()))
}

/// Step 3 bypass check (#16079): refuse to open a docs PR when the staged diff
/// changes `WORK_PLAN.md`'s `guide:plan-body` region without a matching
/// `written` receipt, or makes a stamp-only region edit (#15220).
fn verify_work_plan_region_receipt(
    env: &DocsPrEnv,
    changed: &[String],
    receipt: Option<&WorkPlanReceipt>,
) -> Result<()> {
    if !changed.iter().any(|path| path == WORK_PLAN_PATH) {
        return Ok(());
    }
    let base = git_read_optional_blob(env, GitBlob::Head(WORK_PLAN_PATH))?;
    let staged = git_read_optional_blob(env, GitBlob::Index(WORK_PLAN_PATH))?;
    match classify_plan_region_change(base.as_deref(), staged.as_deref()) {
        PlanRegionChange::Unchanged => Ok(()),
        PlanRegionChange::StampOnly => fail_closed(
            env,
            format!(
                "refusing to open docs PR: staged {WORK_PLAN_PATH} makes a stamp-only edit to \
                 the `guide:plan-body` region — update_work_plan() (Step 3) records 'current' \
                 and never writes a stamp-only update (#15220, #16079). Failing closed: \
                 discarding this tick's staged docs diff, no docs PR. Run Step 3's \
                 update_work_plan() instead of hand-editing {WORK_PLAN_PATH}."
            ),
        ),
        PlanRegionChange::BodyChanged if receipt.is_none() => fail_closed(
            env,
            format!(
                "refusing to open docs PR: staged {WORK_PLAN_PATH} changes the `guide:plan-body` \
                 region but {RECEIPT_FILE} is absent (#16079). Failing closed: discarding this \
                 tick's staged docs diff, no docs PR. Run Step 3's update_work_plan() (never \
                 hand-edit the region or call `loom-daemon guide work-plan-splice` directly) so \
                 the render-hash receipt is recorded before running `loom-daemon guide \
                 create-docs-pr`."
            ),
        ),
        PlanRegionChange::MarkersChangedOrMalformed if receipt.is_none() => fail_closed(
            env,
            format!(
                "refusing to open docs PR: staged {WORK_PLAN_PATH} adds, removes, or malforms \
                 the `guide:plan-body` markers with no {RECEIPT_FILE} (#15220, #16079). Failing \
                 closed: discarding this tick's staged docs diff, no docs PR. Run Step 3's \
                 update_work_plan() instead of hand-editing {WORK_PLAN_PATH}."
            ),
        ),
        PlanRegionChange::BodyChanged | PlanRegionChange::MarkersChangedOrMalformed => {
            verify_written_receipt_hash(env, receipt, staged.as_deref())
        }
    }
}

/// #17358: a `written` receipt is the splice's claim about the plan it wrote.
/// Step 5 stages the files again (clean filters, the post-stage hook), so
/// compare the receipt with the stamp-free hash of the blob that will be
/// published and refuse a mismatch: Judge's #15220 gate recomputes exactly
/// that hash from the committed head region.
fn verify_written_receipt_hash(
    env: &DocsPrEnv,
    receipt: Option<&WorkPlanReceipt>,
    staged: Option<&str>,
) -> Result<()> {
    let Some(receipt) = receipt.filter(|r| r.outcome == super::guide_work_plan::WRITTEN) else {
        return fail_closed(
            env,
            format!(
                "refusing to open docs PR: staged {WORK_PLAN_PATH} changed the `guide:plan-body` \
                 region without a `written` {RECEIPT_FILE}. Failing closed: discarding this tick's \
                 staged docs diff, no docs PR. Run Step 3's update_work_plan() to regenerate the region."
            ),
        );
    };
    let actual = staged.map(super::guide_work_plan::written_render_hash);
    let claimed = receipt.render_hash.as_deref().unwrap_or("none");
    match actual {
        Some(Ok(hash)) if hash == claimed => Ok(()),
        other => {
            let found = match other {
                Some(Ok(hash)) => hash,
                Some(Err(err)) => format!("underivable ({err})"),
                None => "no staged plan".to_string(),
            };
            fail_closed(
                env,
                format!(
                    "refusing to open docs PR: the `written` {RECEIPT_FILE} claims render-hash \
                     {claimed} but the staged {WORK_PLAN_PATH} region hashes to {found}, so \
                     Step 5's staging (a clean filter or the post-stage hook) changed the plan \
                     after the splice hashed it (#17358). Failing closed: discarding this \
                     tick's staged docs diff, no docs PR."
                ),
            )
        }
    }
}

fn last_docs_merge_epoch(env: &DocsPrEnv) -> i64 {
    let remotes = crate::write_scope::target::read_remotes(&env.docs_worktree);
    let Some(target) = crate::write_scope::target::origin_nwo(&remotes)
        .and_then(|repo| GhTarget::repo(&repo).ok())
    else {
        return 0; // No repository for the clock: take the existing file-anyway path.
    };
    let outcome = env.gh(
        "pr.list",
        MERGED_PR_LIST,
        AccessIntent::Read,
        &[
            "pr",
            "list",
            "--state",
            "merged",
            "--limit",
            "30",
            "--json",
            "title,mergedAt,headRefName",
        ],
        &target,
    );
    match decode_json::<Vec<PrRow>, _>(forwarded(outcome), |rows| rows.is_empty()) {
        // No docs PR ever merged, or the listing could not be read: file
        // anyway, so doc maintenance never starves over an unreadable clock.
        Query::Populated(rows) => newest_docs_merge_epoch(&rows),
        _ => 0,
    }
}

/// What the #5615 recheck concluded.
#[derive(Debug, PartialEq, Eq)]
enum OpenDocsPr {
    /// No open docs PR, every page read.
    None,
    Found(u64),
    /// A page could not be read: "unknown", never "absent" (#15841).
    Unread(String),
}

/// Rows per page of the open-pulls listing; a shorter page is the last one.
const PULLS_PAGE_SIZE: usize = 100;

/// The #5615 cross-host recheck, paged and fail-closed like Step 1's
/// `find_open_docs_pr()` (#15841): walk `repos/{owner}/{repo}/pulls?state=open`
/// 100 rows at a time until a `docs/guide-update` head or a last short page.
/// The same-host lock cannot see another host's tick; this narrows the
/// window to the gap before `gh pr create`. Plain `gh`, never a cached read,
/// and never `--search` (#7354): the search index lags the Pulls List API
/// that `gh pr create` writes to. A page that fails to load, prints nothing,
/// or is not a JSON array is [`OpenDocsPr::Unread`], never "no docs PR".
fn open_docs_pr(env: &DocsPrEnv, target: &GhTarget) -> OpenDocsPr {
    let mut page = 1_usize;
    loop {
        let endpoint = format!(
            "repos/{{owner}}/{{repo}}/pulls?state=open&per_page={PULLS_PAGE_SIZE}&page={page}"
        );
        let outcome =
            env.gh("pr.list", ops::PR_LIST_OPEN, AccessIntent::Read, &["api", &endpoint], target);
        let rows = match decode_json::<Vec<PullRow>, _>(forwarded(outcome), |_| false) {
            Query::Populated(rows) => rows,
            unreadable => {
                return OpenDocsPr::Unread(format!("page {page}: {}", unanswered(&unreadable)))
            }
        };
        if let Some(row) = rows
            .iter()
            .find(|row| row.head.ref_name.starts_with(DOCS_BRANCH_PREFIX))
        {
            return OpenDocsPr::Found(row.number);
        }
        if rows.len() < PULLS_PAGE_SIZE {
            return OpenDocsPr::None;
        }
        page += 1;
    }
}

fn commit(env: &DocsPrEnv, log: &mut dyn Write) -> Result<()> {
    let message = format!("{COMMIT_SUBJECT}\n\n{COMMIT_BODY}");
    let out = env.git(&["commit", "-m", &message], GIT_REMOTE_TIMEOUT)?;
    echo(&out, log);
    checked(out, "git commit:").map(|_| ())
}

fn push(env: &DocsPrEnv, log: &mut dyn Write, branch: &str) -> Result<()> {
    let out = env.git(&["push", "-u", "origin", branch], GIT_REMOTE_TIMEOUT)?;
    echo(&out, log);
    checked(out, "git push:").map(|_| ())
}

/// `gh pr create` from inside the docs worktree, so `gh` infers the head
/// branch from the working directory. Prints the PR URL, as the shell did.
fn create_pr(
    env: &DocsPrEnv,
    target: &GhTarget,
    log: &mut dyn Write,
    branch: &str,
    body: &str,
) -> Result<u64> {
    let outcome = env.gh(
        "pr.create",
        ops::PR_CREATE,
        AccessIntent::Write,
        &[
            "pr",
            "create",
            "--title",
            DOCS_PR_TITLE,
            "--label",
            DOCS_PR_LABEL,
            "--body",
            body,
        ],
        target,
    );
    let out = outcome
        .into_result()
        .map_err(|unavailable| anyhow!("gh pr create {unavailable}"))?;
    echo_stderr(&out);
    let out = checked(out, "gh pr create:")?;
    let output = String::from_utf8_lossy(&out.stdout);
    let url = output.trim();
    let host = crate::forge_etag_store::host_scope(&Default::default());
    if let Some(number) = target
        .slug()
        .and_then(|repo| created_pr_number(url, &host, &repo))
    {
        writeln!(log, "{url}")?;
        return Ok(number);
    }

    // Creation may have succeeded. Recover the PR from this branch before
    // running the closing-reference check, without issuing a second create.
    let outcome = env.gh(
        "pr.list",
        ops::PR_LIST_BY_HEAD,
        AccessIntent::Read,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--limit",
            "2",
            "--json",
            "number,headRefName,isCrossRepository",
        ],
        target,
    );
    let rows = match decode_json::<Vec<CreatedPr>, _>(forwarded(outcome), Vec::is_empty) {
        Query::Populated(rows) => rows,
        other => bail!("could not identify the docs PR for pushed branch {branch} ({}). The closing-reference check could not run", unanswered(&other)),
    };
    match rows.as_slice() {
        [pr] if pr.number > 0 && !pr.is_cross_repository && pr.head_ref_name == branch => {
            writeln!(log, "Found docs PR #{} for pushed branch {branch}", pr.number)?;
            Ok(pr.number)
        }
        _ => bail!("no unique same-repository docs PR for pushed branch {branch}. The closing-reference check could not run"),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedPr {
    number: u64,
    head_ref_name: String,
    is_cross_repository: bool,
}

/// Accept only the create command's PR URL for the repository it targeted.
fn created_pr_number(url: &str, host: &str, repo: &str) -> Option<u64> {
    let location = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (repository, number) = location.rsplit_once("/pull/")?;
    if !repository.eq_ignore_ascii_case(&format!("{host}/{repo}"))
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    number.parse::<u64>().ok().filter(|&n| n > 0)
}

/// #6136: record the doc-maintenance telemetry BEFORE the lock is released,
/// so `docs-guide-lock.sh age` still reports this tick's elapsed phase time.
/// Best-effort: the PR already exists, so a failure here is reported and
/// never blocks it.
fn record_telemetry(
    env: &DocsPrEnv,
    log: &mut dyn Write,
    pr_number: u64,
    changed: &[String],
) -> Result<()> {
    let duration = run_script(&env.root, LOCK_SCRIPT, &["age"])
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .unwrap_or_default();
    let recorded = run_script(
        &env.root,
        TELEMETRY_SCRIPT,
        &[
            "record",
            "--pr",
            &pr_number.to_string(),
            "--duration-sec",
            &duration,
            "--files",
            &changed.join(","),
        ],
    );
    match &recorded {
        Ok(out) => echo(out, log),
        Err(e) => eprintln!("guide: {TELEMETRY_SCRIPT} record failed — {e}"),
    }
    if !matches!(&recorded, Ok(out) if out.status.success()) {
        writeln!(
            log,
            "guide-docs-telemetry.sh record failed — non-fatal, PR #{pr_number} already exists"
        )?;
    }
    Ok(())
}

/// The #14176 backstop: a docs-only PR must never close an issue. When
/// GitHub reports closing references, comment naming them and close the PR;
/// the next tick regenerates it. A failed read is reported, never treated
/// as clean.
fn closing_reference_backstop(
    env: &DocsPrEnv,
    target: &GhTarget,
    log: &mut dyn Write,
    pr_number: u64,
) -> Result<()> {
    let number = pr_number.to_string();
    let outcome = env.gh(
        "pr.view",
        ops::PR_CLOSING_ISSUE_REFERENCES,
        AccessIntent::Read,
        &["pr", "view", &number, "--json", "closingIssuesReferences"],
        target,
    );
    let refs = match decode_json::<ClosingReferences, _>(forwarded(outcome), |_| false) {
        Query::Populated(refs) => refs.numbers(),
        unreadable => {
            writeln!(
                log,
                "guide: WARNING (#14176) — could not read closingIssuesReferences for PR \
                 #{pr_number}; closing-link check inconclusive, not treated as clean. ({})",
                unanswered(&unreadable)
            )?;
            return Ok(());
        }
    };
    if refs.is_empty() {
        return Ok(());
    }
    let listed = format!(
        "[{}]",
        refs.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    );
    writeln!(
        log,
        "guide: WARNING (#14176) — docs PR #{pr_number} would close issue(s) {listed} via a \
         closing keyword in its body. Commenting and closing it; the next tick regenerates."
    )?;
    let comment = format!(
        "Closing this docs-only PR: its body has a closing keyword directly before an issue \
         reference, so merging it would close unrelated issue(s) {listed}. The next Guide tick \
         regenerates it with reworded `### Changes` bullets (no closing keyword immediately \
         before a reference)."
    );
    if !env.gh_succeeds(
        "pr.comment",
        ops::COMMENT_CREATE,
        &["pr", "comment", &number, "--body", &comment],
        target,
    ) {
        writeln!(log, "guide: comment on PR #{pr_number} failed — non-fatal")?;
    }
    if !env.gh_succeeds("pr.close", PR_CLOSE, &["pr", "close", &number], target) {
        writeln!(log, "guide: closing PR #{pr_number} failed — non-fatal")?;
    }
    Ok(())
}

fn release_lock(root: &Path, log: &mut dyn Write) {
    match run_script(root, LOCK_SCRIPT, &["release"]) {
        Ok(out) => {
            echo(&out, log);
            if !out.status.success() {
                eprintln!(
                    "guide: WARNING — {LOCK_SCRIPT} release {}; a held lock is reaped once it \
                     is older than LOOM_DOCS_GUIDE_LOCK_STALE_SECS (default 30 min)",
                    exit_text(&out)
                );
            }
        }
        Err(e) => eprintln!(
            "guide: WARNING — could not release the docs-guide lock ({e}); a held lock is \
             reaped once it is older than LOOM_DOCS_GUIDE_LOCK_STALE_SECS (default 30 min)"
        ),
    }
}

impl DocsPrEnv {
    fn git(&self, args: &[&str], timeout: Duration) -> Result<Output> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.docs_worktree).args(args);
        run_bounded(cmd, timeout)
    }

    fn git_local(&self, args: &[&str]) -> Result<Output> {
        self.git(args, GIT_LOCAL_TIMEOUT)
    }

    /// One `gh` call through the facade: the daemon's resolver unless a
    /// program was injected.
    fn gh(
        &self,
        operation: &'static str,
        forge_op: ForgeOp,
        intent: AccessIntent,
        args: &[&str],
        target: &GhTarget,
    ) -> CmdOutcome {
        let timeout = if intent == AccessIntent::Write {
            GH_WRITE_TIMEOUT
        } else {
            GH_READ_TIMEOUT
        };
        GhInvocation::new(Operation::new(operation), intent, target.clone(), timeout)
            .forge_op(forge_op)
            .current_dir(&self.docs_worktree)
            .program(&self.gh_program)
            .args(args)
            .run()
    }

    /// A `gh` write the shell silenced: only its success is wanted.
    fn gh_succeeds(
        &self,
        operation: &'static str,
        forge_op: ForgeOp,
        args: &[&str],
        target: &GhTarget,
    ) -> bool {
        matches!(
            self.gh(operation, forge_op, AccessIntent::Write, args, target),
            CmdOutcome::Ran(out) if out.status.success()
        )
    }
}

/// Run one of the workspace's scripts from the workspace root.
fn run_script(root: &Path, name: &str, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(root.join(name));
    cmd.current_dir(root).args(args);
    run_bounded(cmd, SCRIPT_TIMEOUT)
}

/// One row of `GET repos/{owner}/{repo}/pulls`: the REST shape, not `gh pr
/// list`'s `headRefName`.
#[derive(Debug, Deserialize)]
struct PullRow {
    number: u64,
    head: PullHead,
}

#[derive(Debug, Deserialize)]
struct PullHead {
    #[serde(rename = "ref")]
    ref_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrRow {
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    merged_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingReferences {
    closing_issues_references: Vec<IssueRef>,
}

impl ClosingReferences {
    fn numbers(&self) -> Vec<u64> {
        self.closing_issues_references
            .iter()
            .map(|reference| reference.number)
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct IssueRef {
    number: u64,
}

fn run_bounded(mut cmd: Command, timeout: Duration) -> Result<Output> {
    cmd.stdin(Stdio::null());
    cmd_out::run_command(cmd, timeout)
        .into_result()
        .map_err(|unavailable| anyhow!("{unavailable}"))
}

/// Hand a ran-to-completion outcome back with its stderr shown, as the
/// shell's uncaptured call would have printed it.
fn forwarded(outcome: CmdOutcome) -> CmdOutcome {
    if let CmdOutcome::Ran(out) = &outcome {
        echo_stderr(out);
    }
    outcome
}

fn echo(out: &Output, log: &mut dyn Write) {
    let _ = log.write_all(&out.stdout);
    echo_stderr(out);
}

fn echo_stderr(out: &Output) {
    if !out.stderr.is_empty() {
        let _ = std::io::stderr().write_all(&out.stderr);
    }
}

fn checked(out: Output, what: &str) -> Result<Output> {
    if out.status.success() {
        Ok(out)
    } else {
        bail!("{what} {}", failure_detail(&out))
    }
}

fn failure_detail(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        exit_text(out)
    } else {
        stderr.to_string()
    }
}

fn exit_text(out: &Output) -> String {
    out.status
        .code()
        .map_or_else(|| out.status.to_string(), |code| format!("exited {code}"))
}

fn stdout_lines(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn unanswered<T>(query: &Query<T>) -> String {
    match query {
        Query::Populated(_) => "answered".to_string(),
        Query::Empty => "empty output".to_string(),
        Query::Malformed { error, .. } => format!("malformed output: {error}"),
        Query::Failed { status, stderr } => format!("`gh` exited {status}: {stderr}"),
        Query::Unavailable(unavailable) => unavailable.to_string(),
    }
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    true
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "guide_docs_pr_tests.rs"]
mod tests;
