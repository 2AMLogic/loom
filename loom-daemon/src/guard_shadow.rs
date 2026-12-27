//! `loom-daemon guard bash`: the Rust destructive-command guard
//! ([`loom_guard`], epic #17177, ADR 0028) behind a Claude Code `PreToolUse`
//! hook, and its shadow record.
//!
//! # Entry point
//!
//! [`dispatch_if_guard`] runs from `main` **before** the tokio runtime and the
//! jemalloc reader start (ADR 0028 §4: the hook budget is process start, not
//! parsing). It parses only its own arguments, and exits 0 except as below:
//! Claude Code reads exit 2 from a hook as a block, so not even a usage error
//! may use it.
//!
//! - `loom-daemon guard bash` is the enforcing guard (#17242), run by the
//!   dispatcher `guard-destructive.sh`. It reads the hook JSON on stdin,
//!   evaluates it, prints nothing for allow or the `hookSpecificOutput`
//!   decision JSON for ask and deny, and then exits [`DECIDED_EXIT`]. That
//!   code is the only proof of a decision: a usage error, unreadable input, a
//!   panic, a deadline and every build older than #17242 exit 0 (or crash),
//!   and the dispatcher then runs the bash guard. It is not a Claude Code
//!   hook on its own.
//! - `loom-daemon guard bash --shadow --bash-verdict <v> [--bash-rule <tag>]`
//!   prints **nothing** and only records. The bash guard
//!   (`guard-destructive-generic.sh`) calls this after it has decided a call,
//!   passing its own verdict and rule tag. It runs only where the bash guard
//!   does: `guards.engine` selects it, or the enforcing run did not decide.
//!
//! Both stop at a hard deadline (`--deadline-ms`, at most [`MAX_DEADLINE_MS`],
//! which is the enforcing default; [`DEFAULT_DEADLINE_MS`] in shadow) enforced
//! by the process itself, so the hook needs
//! no `timeout(1)` (absent on stock macOS). Past it the process exits 0
//! silently: no decision when enforcing, so the bash guard decides; in shadow,
//! an evaluation under way leaves a deadline record (below) and anything else
//! leaves none.
//!
//! # Recording rule (enforcing)
//!
//! One `guard.verdict` span ([`enforced_span`]) per ask or deny, and per allow
//! where a log-mode rule fired (`loom.guard.would`) or the command was not
//! fully read (`loom.guard.parse`). A plain allow records nothing.
//!
//! # Recording rule (shadow)
//!
//! One `guard.shadow` span per evaluated Bash call, into the execution's
//! trace journal (`LOOM_TRACE_CONTEXT_FILE`, parented on `LOOM_TRACEPARENT`),
//! when at least one of these conditions holds:
//!
//! - the Rust decision is not allow, or
//! - a log-mode rule fired (`would` is set), or
//! - the parse status is not `understood`, or
//! - the Rust decision differs from bash's ([`should_record`]: an *unusual*
//!   call, always recorded); or
//! - the evaluation was selected by the sample.
//!
//! The sample is every other call: with probability `p`
//! (`guards.rustShadowSample`, below) a completed evaluation is selected,
//! whatever its outcome and independently of every other invocation, so the
//! unusual calls included. `p` is `0` unless configured, and then an allow
//! both engines agree on, read cleanly, with no rule firing — the
//! overwhelming majority of calls — writes nothing, as before the sample
//! existed. A recorded evaluation carries `loom.guard.sampled` (`true` for a
//! sample member, `false` when only the four conditions recorded it) and
//! `loom.guard.sample_p`. Outside a traced execution the process reads
//! nothing and writes nothing (and the hook does not spawn it).
//!
//! # Deadline record (shadow)
//!
//! When the deadline ends an evaluation that is under way — a valid payload
//! was read, the shadow is on and the evaluation has not completed — the
//! deadline thread writes one `guard.shadow` span marked
//! `loom.guard.deadline = true`, carrying the command hash, the `p` in force
//! and the identity, and no verdict, rule, parse status or timing, because
//! none was reached. It is the coverage limit on the sample: an evaluation
//! the population estimate cannot count. One invocation writes a completed
//! record or a deadline record. Once the worker claims completion, it has
//! the write grace to sample, build and append the record. A deadline before
//! evaluation starts (stdin unread or shadow off) produces no record.
//!
//! # What the span carries
//!
//! The Rust side reuses `guard.verdict`'s keys ([`crate::guard_verdict`]):
//! `loom.guard.verdict` (the Rust decision, `allow` | `ask` | `deny`),
//! `loom.guard.rule` / `loom.guard.category` (when a rule fired, through the
//! same [`rule_id`] / [`category`] mapping), `loom.guard.command_sha` (the
//! same 12-hex hash as the bash guard's `guard.verdict`, so the two join).
//! Shadow-only keys: `loom.guard.would`, `loom.guard.parse`,
//! `loom.guard.unresolved` (the crate's closed construct classes),
//! `loom.guard.bash_verdict`, `loom.guard.bash_rule`, `loom.guard.agree`,
//! `loom.guard.eval_us`, `loom.guard.sampled`, `loom.guard.sample_p`; plus
//! `loom.role`, `loom.runtime`, `loom.repo`, `loom.sweep_id`. Never the
//! command, a path, or a reason text.
//!
//! `loom.guard.agree` compares bash's verdict with what the Rust guard would
//! enforce if its firing rule were promoted ([`effective`]): the decision
//! when it is not allow, else `would`, else allow. That is the question shadow
//! mode answers; the enforced decision alone is allow for nearly every call
//! while the standard rules ship in `log` mode.
//!
//! # Opt-out
//!
//! `guards.rustShadow` (default **true**; `.loom-project/project.json`, else
//! `.loom/config.json`), or `LOOM_GUARD_RUST_SHADOW=0`. The hook checks the
//! env var before spawning; the config is read here, so the common (enabled)
//! case costs the hook no `jq`.
//!
//! # Sample probability
//!
//! `guards.rustShadowSample` (`.loom-project/project.json`, else
//! `.loom/config.json`; a number in `[0, 1]`, or a string that parses as
//! one), or `LOOM_GUARD_RUST_SHADOW_SAMPLE`, resolved in the same order as
//! `guards.rustShadow`. A present environment override takes precedence over
//! the project and legacy settings. A malformed or out-of-range value at the
//! selected tier disables sampling. The range is checked on the decimal as
//! written, before it is rounded to an `f64`. The default probability is zero.
//! Its value is fleet sizing, not a default (#17242's rollout;
//! `defaults/docs/guard-hooks.md`, "Rollout sizing").

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use loom_guard::config::{load_config_json, Config};
use loom_guard::{Decision, FsProbe, ParseStatus, RepoProbe, Request, Verdict, REQUEST_ENV};
use serde_json::value::RawValue;
use serde_json::Value;

use crate::guard_verdict::{
    category, command_sha, rule_id, Identity, ATTR_CATEGORY, ATTR_COMMAND_SHA, ATTR_RULE,
    ATTR_VERDICT,
};
use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};

/// Span attribute: what a log-mode rule would have done (`ask` | `deny`).
pub const ATTR_WOULD: &str = "loom.guard.would";
/// Span attribute: `understood` | `unresolved` | `failed`.
pub const ATTR_PARSE: &str = "loom.guard.parse";
/// Span attribute: the unresolved construct classes, comma-separated.
pub const ATTR_UNRESOLVED: &str = "loom.guard.unresolved";
/// Span attribute: the bash guard's verdict for the same call.
pub const ATTR_BASH_VERDICT: &str = "loom.guard.bash_verdict";
/// Span attribute: the bash guard's rule id ([`rule_id`] of its tag).
pub const ATTR_BASH_RULE: &str = "loom.guard.bash_rule";
/// Span attribute: `true` when bash's verdict equals [`effective`].
pub const ATTR_AGREE: &str = "loom.guard.agree";
/// Span attribute: microseconds spent in [`loom_guard::evaluate_with`].
pub const ATTR_EVAL_US: &str = "loom.guard.eval_us";
/// Span attribute: `true` when the evaluation is a member of the sample
/// (`guards.rustShadowSample`), `false` when only the recording rule
/// recorded it.
pub const ATTR_SAMPLED: &str = "loom.guard.sampled";
/// Span attribute: the inclusion probability in force, a decimal in `[0, 1]`.
pub const ATTR_SAMPLE_P: &str = "loom.guard.sample_p";
/// Span attribute: `true` on the record of an evaluation the deadline ended.
pub const ATTR_DEADLINE: &str = "loom.guard.deadline";

/// Exit code of an enforcing run that decided the call (module doc). Not 0,
/// which older builds and every failure path use, and not 2, which Claude Code
/// reads as a block.
pub const DECIDED_EXIT: i32 = 10;
/// What this process exits with: [`DECIDED_EXIT`] once a decision is printed.
static EXIT_CODE: AtomicI32 = AtomicI32::new(0);

/// Rules the crate ships in `log` that Loom always enforces, as the bash guard
/// does, because what they delete cannot be brought back (operator,
/// 2026-12-27, #17242). Like the catastrophic tier, configuration does not
/// weaken them. [`rm_scope`] adds deletes outside the repo.
const KEPT_DENIES: [&str; 3] = [
    "catastrophic:aws-s3-rm-recursive",
    "catastrophic:aws-s3-rb",
    "catastrophic:cfn-delete-stack",
];

/// Default hard deadline for one shadow `guard bash` process, from `main`.
pub const DEFAULT_DEADLINE_MS: u64 = 50;
/// Longest deadline honoured, whatever the flag or an inherited
/// `LOOM_GUARD_SHADOW_DEADLINE_MS` asks for: the deadline is the hook's hang
/// protection, and no value may take it away.
pub const MAX_DEADLINE_MS: u64 = 500;

/// The deadline actually armed for a requested one.
#[must_use]
pub fn effective_deadline(requested_ms: u64) -> Duration {
    Duration::from_millis(requested_ms.min(MAX_DEADLINE_MS))
}
/// Extra time to prepare and append the record once either thread claims it.
const WRITE_GRACE: Duration = Duration::from_millis(100);
/// Longest `loom.guard.unresolved` value.
const MAX_UNRESOLVED: usize = 200;
/// Env opt-out, and config key under `guards`.
pub const SHADOW_ENV: &str = "LOOM_GUARD_RUST_SHADOW";
const SHADOW_KEY: &str = "rustShadow";
/// Env and config key for the sample's inclusion probability (module doc).
pub const SAMPLE_ENV: &str = "LOOM_GUARD_RUST_SHADOW_SAMPLE";
const SAMPLE_KEY: &str = "rustShadowSample";

/// `loom-daemon guard …`. Parsed apart from the main CLI, before the runtime.
#[derive(clap::Parser, Debug)]
#[command(
    name = "loom-daemon guard",
    about = "Rust destructive-command guard (epic #17177)"
)]
struct GuardCli {
    #[command(subcommand)]
    command: GuardCommand,
}

#[derive(clap::Subcommand, Debug)]
enum GuardCommand {
    /// Evaluate one Claude Code `PreToolUse` Bash call (JSON on stdin). Prints
    /// nothing for allow or the decision JSON for ask/deny and exits 10; exit
    /// 0 means no decision was reached. With `--shadow` prints nothing, records
    /// a `guard.shadow` span and exits 0.
    Bash(BashArgs),
}

#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
struct BashArgs {
    /// Shadow mode: print nothing, record the verdict beside bash's.
    #[arg(long)]
    shadow: bool,

    /// The bash guard's verdict for this call (shadow mode).
    #[arg(long, value_enum, default_value = "allow")]
    bash_verdict: BashVerdict,

    /// The bash guard's rule tag, when it asked or denied (shadow mode).
    #[arg(
        long,
        value_name = "TAG",
        default_value = "",
        allow_hyphen_values = true
    )]
    bash_rule: String,

    /// Hard deadline for the whole process, in milliseconds, clamped to
    /// [`MAX_DEADLINE_MS`]. Unset: `LOOM_GUARD_SHADOW_DEADLINE_MS` (a seam for
    /// tests on loaded machines), else [`DEFAULT_DEADLINE_MS`] in shadow and
    /// [`MAX_DEADLINE_MS`] when enforcing.
    #[arg(long)]
    deadline_ms: Option<u64>,
}

/// Env seam for the deadline, read by [`requested_deadline`].
pub const DEADLINE_ENV: &str = "LOOM_GUARD_SHADOW_DEADLINE_MS";

/// The deadline asked for: the flag, else the env var when it is a number,
/// else `default`. A malformed env value falls back to the default rather
/// than failing the parse, which would skip evaluation altogether.
#[must_use]
pub fn requested_deadline(flag: Option<u64>, env: Option<&str>, default: u64) -> u64 {
    flag.or_else(|| env.and_then(|v| v.trim().parse().ok()))
        .unwrap_or(default)
}

/// The bash guard's verdict, as the hook passes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum BashVerdict {
    Allow,
    Ask,
    Deny,
}

impl From<BashVerdict> for Decision {
    fn from(v: BashVerdict) -> Self {
        match v {
            BashVerdict::Allow => Decision::Allow,
            BashVerdict::Ask => Decision::Ask,
            BashVerdict::Deny => Decision::Deny,
        }
    }
}

/// When `argv[1]` is `guard`, run it and exit; otherwise return at once.
/// Called first thing in `main`, before the tokio runtime exists.
pub fn dispatch_if_guard() {
    let mut args = std::env::args_os();
    let _ = args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new("guard")) {
        return;
    }
    run_cli(std::iter::once(OsString::from("loom-daemon guard")).chain(args));
    let _ = std::io::stdout().flush();
    std::process::exit(EXIT_CODE.load(Ordering::Acquire));
}

fn run_cli(args: impl Iterator<Item = OsString>) {
    use clap::Parser;
    let cli = match GuardCli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            // `--help` prints to stdout; a usage error to stderr. Neither may
            // exit 2, which Claude Code reads as a block.
            let _ = e.print();
            return;
        }
    };
    match cli.command {
        GuardCommand::Bash(args) => {
            // As the standalone `loom-guard` binary does: evaluate on a thread
            // with a large stack (the crate bounds nesting; the headroom covers
            // what its scan undercounts), and a panic exits 0 with
            // no decision.
            std::panic::set_hook(Box::new(|_| {}));
            let _ = std::thread::Builder::new()
                .name("guard-eval".into())
                .stack_size(EVAL_STACK_BYTES)
                .spawn(move || run_bash(&args))
                .map(std::thread::JoinHandle::join);
        }
    }
}

/// Stack for the evaluation thread (reserved, not committed), matching the
/// standalone `loom-guard` binary.
const EVAL_STACK_BYTES: usize = 256 << 20;

/// Where a `guard bash` process is, for the deadline thread.
const STATE_READING: u8 = 0;
const STATE_EVALUATING: u8 = 1;
const STATE_RECORDING: u8 = 2;
const STATE_DONE: u8 = 3;
static STATE: AtomicU8 = AtomicU8::new(STATE_READING);

/// The shadow evaluation under way, for the deadline record. Set once, before
/// the state leaves [`STATE_READING`]; never set when the guard is enforcing.
static EVALUATION: OnceLock<Evaluation> = OnceLock::new();

/// What a shadow evaluation has when it starts: everything a record of it
/// needs, whether the evaluation completes or the deadline ends it.
#[derive(Clone)]
pub struct Evaluation {
    pub parent: TraceContext,
    /// The execution's trace context file; the journal is its `.jsonl` sibling.
    pub file: PathBuf,
    /// The 12-hex command hash ([`command_sha`]), never the command.
    pub sha: String,
    /// The inclusion probability in force.
    pub sample_p: f64,
}

/// Exit once `deadline` passes. An evaluation still under way is this
/// thread's to record: it takes the journal, so no completed record can
/// follow, and appends the deadline record from a thread of its own so that
/// append is bounded too. A worker that claimed completion gets [`WRITE_GRACE`].
fn arm_deadline(deadline: Duration) {
    let spawned = std::thread::Builder::new()
        .name("guard-deadline".into())
        .spawn(move || {
            std::thread::sleep(deadline);
            if claim_record(&STATE) {
                let writer = std::thread::Builder::new()
                    .name("guard-deadline-write".into())
                    .spawn(record_deadline);
                if let Err(e) = writer {
                    log::debug!("guard_shadow: no deadline record thread: {e}");
                    STATE.store(STATE_DONE, Ordering::Release);
                }
            }
            let grace_end = Instant::now() + WRITE_GRACE;
            while STATE.load(Ordering::Acquire) == STATE_RECORDING && Instant::now() < grace_end {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::process::exit(EXIT_CODE.load(Ordering::Acquire));
        });
    if let Err(e) = spawned {
        log::debug!("guard_shadow: no deadline thread: {e}");
    }
}

/// Appends the deadline record, then hands the journal back.
fn record_deadline() {
    if let Some(evaluation) = EVALUATION.get() {
        let span = deadline_span(evaluation, &Identity::from_env(), Utc::now());
        if let Err(e) = crate::telemetry::trace::journal::Journal::for_context(&evaluation.file)
            .append_completed(span)
        {
            log::debug!("guard_shadow: deadline record not journalled: {e}");
        }
    }
    STATE.store(STATE_DONE, Ordering::Release);
}

/// Only the first thread to leave EVALUATING may decide what to journal.
fn claim_record(state: &AtomicU8) -> bool {
    state
        .compare_exchange(STATE_EVALUATING, STATE_RECORDING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Claim completion before the draw or span construction. If the deadline
/// already won, let it finish its bounded append and exit the process.
fn end_evaluation(
    state: &AtomicU8,
    evaluation: &Evaluation,
    verdict: &Verdict,
    bash: Decision,
    build_span: impl FnOnce(bool) -> SpanRecord,
) {
    if !claim_record(state) {
        loop {
            std::thread::park();
        }
    }
    if let Some(sampled) = recorded_as(verdict, bash, evaluation.sample_p, || getrandom::u32().ok())
    {
        let span = build_span(sampled);
        if let Err(e) = crate::telemetry::trace::journal::Journal::for_context(&evaluation.file)
            .append_completed(span)
        {
            log::debug!("guard_shadow: span not journalled: {e}");
        }
    }
    state.store(STATE_DONE, Ordering::Release);
}

fn run_bash(args: &BashArgs) {
    let env_deadline = std::env::var(DEADLINE_ENV).ok();
    arm_deadline(effective_deadline(requested_deadline(
        args.deadline_ms,
        env_deadline.as_deref(),
        if args.shadow {
            DEFAULT_DEADLINE_MS
        } else {
            MAX_DEADLINE_MS
        },
    )));
    let env = |k: &str| std::env::var(k).ok();
    if args.shadow {
        // Outside a traced execution: read nothing, write nothing.
        let Some((parent, file)) = ambient_trace() else {
            return;
        };
        let Some(input) = read_stdin() else {
            return;
        };
        let Some(hook) = HookCall::parse(&input) else {
            return;
        };
        let probe = FsProbe;
        let Some(sample_p) =
            shadow_settings(&|key| std::env::var_os(key), hook.cwd.as_deref(), &probe)
        else {
            return;
        };
        let sha = command_sha(hook.command.trim_end_matches('\n').as_bytes());
        let evaluation = Evaluation {
            parent,
            file,
            sha,
            sample_p,
        };
        let _ = EVALUATION.set(evaluation.clone());
        let bash = Decision::from(args.bash_verdict);
        STATE.store(STATE_EVALUATING, Ordering::Release);
        let (verdict, eval_us) = evaluate(&hook, &env, &probe);
        end_evaluation(&STATE, &evaluation, &verdict, bash, |sampled| {
            shadow_span(
                &ShadowFacts {
                    verdict: &verdict,
                    command: &hook.command,
                    bash,
                    bash_rule: &args.bash_rule,
                    eval_us,
                    sampled,
                    sample_p,
                },
                &Identity::from_env(),
                Utc::now(),
                Some(&evaluation.parent),
            )
        });
        return;
    }
    let Some(input) = read_stdin() else {
        return;
    };
    let Some(hook) = HookCall::parse(&input) else {
        return;
    };
    let at = Utc::now();
    STATE.store(STATE_EVALUATING, Ordering::Release);
    let (verdict, eval_us) = evaluate(&hook, &env, &FsProbe);
    if !claim_record(&STATE) {
        // The deadline won: it exits 0, and the bash guard decides.
        loop {
            std::thread::park();
        }
    }
    if let Some(out) = decision_json(&verdict) {
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{out}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return;
        }
    }
    EXIT_CODE.store(DECIDED_EXIT, Ordering::Release);
    if should_record(&verdict, Decision::Allow) {
        if let Some((parent, file)) = ambient_trace() {
            let span = enforced_span(
                &verdict,
                &hook.command,
                eval_us,
                &Identity::from_env(),
                at,
                Some(&parent),
            );
            if let Err(e) =
                crate::telemetry::trace::journal::Journal::for_context(&file).append_completed(span)
            {
                log::debug!("guard_shadow: verdict not journalled: {e}");
            }
        }
    }
    STATE.store(STATE_DONE, Ordering::Release);
}

fn ambient_trace() -> Option<(TraceContext, PathBuf)> {
    use crate::telemetry::trace::store::{CONTEXT_FILE_ENV, TRACEPARENT_ENV};
    let (parent, file) = crate::gh_invocation::telemetry::parse_ambient(
        std::env::var(TRACEPARENT_ENV).ok().as_deref(),
        std::env::var_os(CONTEXT_FILE_ENV).map(PathBuf::from),
    );
    Some((parent?, file?))
}

fn read_stdin() -> Option<String> {
    let mut input = String::new();
    std::io::stdin().lock().read_to_string(&mut input).ok()?;
    Some(input)
}

/// The fields of the hook JSON the guard reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HookCall {
    command: String,
    cwd: Option<String>,
    session_id: Option<String>,
}

impl HookCall {
    /// `tool_input.command` (required) and `cwd`, else the process cwd.
    fn parse(input: &str) -> Option<Self> {
        let hook: Value = serde_json::from_str(input).ok()?;
        let command = hook.pointer("/tool_input/command")?.as_str()?.to_owned();
        let cwd = hook
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            });
        let session_id = hook
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Some(Self {
            command,
            cwd,
            session_id,
        })
    }
}

/// The checkout `cwd` is in, through the guard's own fork-free probe.
fn repo_of(cwd: Option<&str>, probe: &dyn RepoProbe) -> Option<loom_guard::RepoInfo> {
    let cwd = cwd.filter(|c| c.starts_with('/'))?;
    probe.repo_of(&loom_guard::repo::normalize(cwd))
}

/// Evaluate as the standalone `loom-guard` binary does: the request env, `~`,
/// and `.loom/config.json` from the checkout (else its primary checkout).
fn evaluate(
    hook: &HookCall,
    env: &dyn Fn(&str) -> Option<String>,
    probe: &dyn RepoProbe,
) -> (Verdict, u64) {
    let mut req_env = BTreeMap::new();
    for k in REQUEST_ENV {
        if let Some(v) = env(k) {
            req_env.insert((*k).to_owned(), v);
        }
    }
    let req = Request {
        command: hook.command.clone(),
        cwd: hook.cwd.clone(),
        home: env("HOME"),
        env: req_env,
    };
    let info = repo_of(hook.cwd.as_deref(), probe);
    let json = info.as_ref().and_then(|info| {
        load_config_json(Path::new(&info.toplevel))
            .or_else(|| load_config_json(Path::new(&info.primary)))
    });
    let cfg = Config::resolve(env, json.as_ref());
    let start = Instant::now();
    let mut verdict = loom_guard::evaluate_with(&req, &cfg, probe);
    if verdict.decision != Decision::Deny {
        let sid = hook.session_id.as_deref();
        let rm = rm_scope::denied_by(&req, &cfg, probe, info.as_ref(), sid, env, &verdict);
        enforce_kept_denies(&mut verdict, rm);
    }
    let eval_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
    (verdict, eval_us)
}

/// Turn a [`KEPT_DENIES`] match, or the rule [`rm_scope::denied_by`] gave,
/// into a deny. Applied to the verdict rather than through `guards.modes`,
/// because the crate returns every standard rule to `log` when it cannot parse
/// the whole command.
fn enforce_kept_denies(v: &mut Verdict, rm: Option<&'static str>) {
    let mut fired = v.matches.iter().map(|m| m.rule);
    let kept = fired.find(|r| KEPT_DENIES.contains(r)).or(rm);
    let Some(rule) = kept.and_then(loom_guard::rules::rule) else {
        return;
    };
    v.decision = Decision::Deny;
    v.rule = Some(rule.id);
    v.would = None;
    v.reason = Some(format!(
        "BLOCKED by loom-guard rule {} (deny): {} What it deletes cannot be brought back.",
        rule.id, rule.reason
    ));
}

/// `guards.rustShadow` and `guards.rustShadowSample` (module docs), resolved
/// together because they read the same two files: `None` when the shadow is
/// off, else the inclusion probability in `[0, 1]` (`0`: no sampling). The
/// shadow is env first (`0|false|no|off` off, `1|true|yes|on` on), then
/// `.loom-project/project.json`, else `.loom/config.json`, in the checkout
/// `cwd` is in; default on, and only an explicit `false` turns it off. The
/// probability follows the same order. A present invalid override disables sampling.
fn shadow_settings(
    env: &dyn Fn(&str) -> Option<OsString>,
    cwd: Option<&str>,
    probe: &dyn RepoProbe,
) -> Option<f64> {
    let env_shadow = match env(SHADOW_ENV)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
    {
        Some("0" | "false" | "no" | "off") => return None,
        Some("1" | "true" | "yes" | "on") => Some(true),
        _ => None,
    };
    let mut sample_p =
        env(SAMPLE_ENV).map(|value| value.to_str().and_then(probability).unwrap_or(0.0));
    if env_shadow.is_some() && sample_p.is_some() {
        return sample_p;
    }
    let Some(info) = repo_of(cwd, probe) else {
        return Some(sample_p.unwrap_or(0.0));
    };
    let root = Path::new(&info.toplevel);
    let mut shadow = env_shadow;
    for file in [".loom-project/project.json", ".loom/config.json"] {
        if shadow.is_some() && sample_p.is_some() {
            break;
        }
        let Ok(text) = std::fs::read_to_string(root.join(file)) else {
            continue;
        };
        let Some(json) = ShadowConfig::parse(&text) else {
            continue;
        };
        if shadow.is_none() {
            shadow = json.setting(SHADOW_KEY).map(|v| v != "false");
            if shadow == Some(false) {
                return None;
            }
        }
        if sample_p.is_none() {
            sample_p = json
                .setting(SAMPLE_KEY)
                .map(|v| probability(&v).unwrap_or(0.0));
        }
    }
    shadow.unwrap_or(true).then_some(sample_p.unwrap_or(0.0))
}

/// Decode settings independently. A JSON number such as `1e400` is valid
/// syntax even when it cannot be represented by an f64.
struct ShadowConfig<'a> {
    guards: BTreeMap<String, &'a RawValue>,
}

impl<'a> ShadowConfig<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        // Like serde_json::Value, maps keep the last member for duplicate keys.
        // Read only the final guards object, leaving its values unconverted.
        let root: BTreeMap<String, &RawValue> = serde_json::from_str(text).ok()?;
        let guards = serde_json::from_str(root.get("guards")?.get()).ok()?;
        Some(Self { guards })
    }

    /// A missing or null key falls through to the next configuration tier.
    /// Decode quoted settings so JSON escapes have their usual meaning.
    fn setting(&self, key: &str) -> Option<Cow<'_, str>> {
        match self.guards.get(key)?.get() {
            "null" => None,
            text if text.starts_with('"') => Some(
                // A quoted value that cannot decode to Unicode is present
                // but invalid. Keep its quotes so `probability` rejects it.
                serde_json::from_str::<String>(text)
                    .map(Cow::Owned)
                    .unwrap_or(Cow::Borrowed(text)),
            ),
            text => Some(Cow::Borrowed(text)),
        }
    }
}

/// A probability in `[0, 1]`; `None` for anything else. The range is that of
/// the decimal as written: `1.0000000000000001` rounds to `1.0` as an `f64`
/// and is still out of range.
fn probability(text: &str) -> Option<f64> {
    let text = text.trim();
    let p = in_unit_interval(text.parse().ok()?)?;
    #[allow(clippy::float_cmp)] // only a decimal that rounded to the bound
    let rounded_to_one = p == 1.0;
    (!(rounded_to_one && exceeds_one(text))).then_some(p)
}

/// Whether a decimal that parses to the `f64` `1.0` is greater than one. Such
/// a number is just below one (significant digits `99…`) or starts with a `1`
/// and is above one exactly when any later digit is not zero. The exponent only
/// places the point, so it is not read.
fn exceeds_one(text: &str) -> bool {
    let mantissa = text.split(['e', 'E']).next().unwrap_or_default();
    let mut digits = mantissa
        .chars()
        .filter(char::is_ascii_digit)
        .skip_while(|&d| d == '0');
    digits.next() == Some('1') && digits.any(|d| d != '0')
}

fn in_unit_interval(p: f64) -> Option<f64> {
    (p.is_finite() && (0.0..=1.0).contains(&p)).then_some(p)
}

/// What the Rust guard would enforce if its firing rule were promoted: the
/// decision when not allow, else the log-mode `would`, else allow.
#[must_use]
pub fn effective(v: &Verdict) -> Decision {
    match v.decision {
        Decision::Allow => v.would.unwrap_or(Decision::Allow),
        d => d,
    }
}

/// The recording rule's four conditions: an *unusual* call, always recorded.
#[must_use]
pub fn should_record(v: &Verdict, bash: Decision) -> bool {
    v.decision != Decision::Allow
        || v.would.is_some()
        || v.parse != ParseStatus::Understood
        || v.decision != bash
}

/// Draw a Bernoulli sample with the configured f64 probability. Each word
/// selects one of 2^32 equal intervals. Only the interval containing the
/// threshold can require another word. Scaling by a power of two is exact,
/// even for subnormal probabilities. An f64 requires at most 34 words.
fn sample_with(mut p: f64, mut next_word: impl FnMut() -> Option<u32>) -> bool {
    if !(0.0..=1.0).contains(&p) {
        return false;
    }
    while p > 0.0 && p < 1.0 {
        let Some(word) = next_word() else {
            return false;
        };
        p = p * (1_u64 << 32) as f64 - f64::from(word);
    }
    p >= 1.0
}

/// An unusual evaluation is recorded whether or not it was sampled.
fn recorded_as(
    v: &Verdict,
    bash: Decision,
    p: f64,
    next_word: impl FnMut() -> Option<u32>,
) -> Option<bool> {
    let sampled = sample_with(p, next_word);
    (sampled || should_record(v, bash)).then_some(sampled)
}

/// Keep existing cohort keys where they fit. Exponent notation round-trips
/// the same probability when its fixed-point spelling would be dropped.
fn sample_p_attribute(p: f64) -> String {
    let decimal = p.to_string();
    if decimal.len() > crate::telemetry::trace::MAX_ATTRIBUTE_VALUE_BYTES {
        format!("{p:e}")
    } else {
        decimal
    }
}

const fn parse_str(p: ParseStatus) -> &'static str {
    match p {
        ParseStatus::Understood => "understood",
        ParseStatus::Unresolved => "unresolved",
        ParseStatus::Failed => "failed",
    }
}

/// The crate's construct classes, deduplicated in order, each a plain token,
/// joined with `,` and capped at [`MAX_UNRESOLVED`] bytes on a class boundary.
fn unresolved(classes: &[&str]) -> Option<String> {
    let mut seen: Vec<&str> = Vec::new();
    for c in classes {
        let plain = !c.is_empty()
            && c.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch));
        if plain && !seen.contains(c) {
            seen.push(c);
        }
    }
    let mut out = String::new();
    for c in seen {
        let extra = if out.is_empty() { c.len() } else { c.len() + 1 };
        if out.len() + extra > MAX_UNRESOLVED {
            break;
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(c);
    }
    (!out.is_empty()).then_some(out)
}

/// One evaluated call, as [`shadow_span`] records it.
pub struct ShadowFacts<'a> {
    pub verdict: &'a Verdict,
    /// The command text: hashed, never stored.
    pub command: &'a str,
    pub bash: Decision,
    /// The bash guard's rule tag (empty on allow).
    pub bash_rule: &'a str,
    pub eval_us: u64,
    /// Whether the evaluation is a sample member.
    pub sampled: bool,
    /// The inclusion probability in force.
    pub sample_p: f64,
}

/// The record's trace context: a child of `parent` when there is one, keyed
/// on the span name, instant, pid and command hash, so a replayed record is
/// the same span rather than a new one.
fn record_context(
    name: SpanName,
    parent: Option<&TraceContext>,
    at: DateTime<Utc>,
    sha: &str,
) -> (TraceContext, Option<crate::telemetry::trace::SpanId>) {
    let started = crate::telemetry::trace::instant(at);
    let pid = std::process::id().to_string();
    let key = [name.as_str(), started.as_str(), pid.as_str(), sha];
    match parent {
        Some(p) => (p.derived_child(&key), Some(p.span_id.clone())),
        None => (TraceContext::derived(name.as_str(), &key[1..]), None),
    }
}

/// What both spans say about the Rust verdict.
fn verdict_attributes(v: &Verdict, sha: String, eval_us: u64) -> TraceAttributes {
    let mut attributes = TraceAttributes::new();
    attributes.insert(ATTR_VERDICT.into(), v.decision.as_str().into());
    if let Some(rule) = v.rule {
        attributes.insert(ATTR_RULE.into(), rule_id(rule));
        attributes.insert(ATTR_CATEGORY.into(), category(rule).into());
    }
    if let Some(would) = v.would {
        attributes.insert(ATTR_WOULD.into(), would.as_str().into());
    }
    attributes.insert(ATTR_PARSE.into(), parse_str(v.parse).into());
    if let Some(u) = unresolved(&v.unresolved) {
        attributes.insert(ATTR_UNRESOLVED.into(), u);
    }
    attributes.insert(ATTR_COMMAND_SHA.into(), sha);
    attributes.insert(ATTR_EVAL_US.into(), eval_us.to_string());
    attributes
}

/// The `guard.verdict` span of a call the Rust guard decided (module doc).
/// `loom.guard.parse` is on every one and on none of the bash guard's.
#[must_use]
pub fn enforced_span(
    verdict: &Verdict,
    command: &str,
    eval_us: u64,
    identity: &Identity,
    at: DateTime<Utc>,
    parent: Option<&TraceContext>,
) -> SpanRecord {
    let name = SpanName::GuardVerdict;
    let sha = command_sha(command.trim_end_matches('\n').as_bytes());
    let (context, parent_span_id) = record_context(name, parent, at, &sha);
    let mut attributes = verdict_attributes(verdict, sha, eval_us);
    identity.stamp(&mut attributes);
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// The `guard.shadow` span: a child of `parent` when there is one.
#[must_use]
pub fn shadow_span(
    facts: &ShadowFacts<'_>,
    identity: &Identity,
    at: DateTime<Utc>,
    parent: Option<&TraceContext>,
) -> SpanRecord {
    let v = facts.verdict;
    let name = SpanName::GuardShadow;
    // The bash guard hashes `$COMMAND`, a command substitution, which drops
    // trailing newlines; hash the same bytes so the two spans join.
    let sha = command_sha(facts.command.trim_end_matches('\n').as_bytes());
    let (context, parent_span_id) = record_context(name, parent, at, &sha);
    let mut attributes = verdict_attributes(v, sha, facts.eval_us);
    attributes.insert(ATTR_BASH_VERDICT.into(), facts.bash.as_str().into());
    if !facts.bash_rule.trim().is_empty() {
        attributes.insert(ATTR_BASH_RULE.into(), rule_id(facts.bash_rule));
    }
    attributes.insert(ATTR_AGREE.into(), (effective(v) == facts.bash).to_string());
    attributes.insert(ATTR_SAMPLED.into(), facts.sampled.to_string());
    attributes.insert(ATTR_SAMPLE_P.into(), sample_p_attribute(facts.sample_p));
    identity.stamp(&mut attributes);
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// The `guard.shadow` record of an evaluation the deadline ended (module
/// doc): marked, and carrying only what was known before it started.
#[must_use]
pub fn deadline_span(
    evaluation: &Evaluation,
    identity: &Identity,
    at: DateTime<Utc>,
) -> SpanRecord {
    let name = SpanName::GuardShadow;
    let (context, parent_span_id) =
        record_context(name, Some(&evaluation.parent), at, &evaluation.sha);
    let mut attributes = TraceAttributes::new();
    attributes.insert(ATTR_DEADLINE.into(), "true".into());
    attributes.insert(ATTR_SAMPLE_P.into(), sample_p_attribute(evaluation.sample_p));
    attributes.insert(ATTR_COMMAND_SHA.into(), evaluation.sha.clone());
    identity.stamp(&mut attributes);
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// The hook's decision JSON for ask/deny; `None` for allow (print nothing).
#[must_use]
pub fn decision_json(v: &Verdict) -> Option<String> {
    let decision = match v.decision {
        Decision::Allow => return None,
        d => d.as_str(),
    };
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": decision,
                "permissionDecisionReason": v.reason.clone().unwrap_or_default(),
            }
        })
        .to_string(),
    )
}

#[path = "guard_shadow/rm_scope.rs"]
mod rm_scope;

#[cfg(test)]
#[path = "guard_shadow/tests.rs"]
mod tests;
