//! `loom-daemon guard bash`: the Rust destructive-command guard
//! ([`loom_guard`], epic #17177, ADR 0028) behind a Claude Code `PreToolUse`
//! hook, and its shadow record.
//!
//! # Entry point
//!
//! [`dispatch_if_guard`] runs from `main` **before** the tokio runtime and the
//! jemalloc reader start (ADR 0028 §4: the hook budget is process start, not
//! parsing). It parses only its own arguments and always exits 0: Claude Code
//! reads exit 2 from a hook as a block, so not even a usage error may use it.
//!
//! - `loom-daemon guard bash` reads the hook JSON on stdin, evaluates it, and
//!   prints nothing for allow or the `hookSpecificOutput` decision JSON for
//!   ask and deny (the hook contract, as the standalone `loom-guard` binary).
//!   It records nothing yet; nothing wires it as the enforcing hook.
//! - `loom-daemon guard bash --shadow --bash-verdict <v> [--bash-rule <tag>]`
//!   prints **nothing** and only records. The bash guard
//!   (`guard-destructive-generic.sh`) stays the enforcer and calls this after
//!   it has decided, passing its own verdict and rule tag.
//!
//! Both stop at a hard deadline (`--deadline-ms`, default
//! [`DEFAULT_DEADLINE_MS`], at most [`MAX_DEADLINE_MS`]) enforced by the
//! process itself, so the hook needs
//! no `timeout(1)` (absent on stock macOS). Past it the process exits 0
//! silently: allow when enforcing, no record in shadow.
//!
//! # Recording rule (shadow)
//!
//! One `guard.shadow` span per evaluated Bash call, into the execution's
//! trace journal (`LOOM_TRACE_CONTEXT_FILE`, parented on `LOOM_TRACEPARENT`),
//! **only when** ([`should_record`]):
//!
//! - the Rust decision is not allow, or
//! - a log-mode rule fired (`would` is set), or
//! - the parse status is not `understood`, or
//! - the Rust decision differs from bash's.
//!
//! An allow both engines agree on, read cleanly, with no rule firing, is the
//! overwhelming majority of calls and writes nothing. Outside a traced
//! execution the process reads nothing and writes nothing (and the hook does
//! not spawn it).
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
//! `loom.guard.eval_us`; plus `loom.role`, `loom.runtime`, `loom.repo`,
//! `loom.sweep_id`. Never the command, a path, or a reason text.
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

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use loom_guard::config::{load_config_json, Config};
use loom_guard::{Decision, FsProbe, ParseStatus, RepoProbe, Request, Verdict, REQUEST_ENV};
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

/// Default hard deadline for one `guard bash` process, from `main`.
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
/// Extra time the deadline grants a journal append already under way, so a
/// record is not cut mid-line.
const WRITE_GRACE: Duration = Duration::from_millis(100);
/// Longest `loom.guard.unresolved` value.
const MAX_UNRESOLVED: usize = 200;
/// Env opt-out, and config key under `guards`.
pub const SHADOW_ENV: &str = "LOOM_GUARD_RUST_SHADOW";
const SHADOW_KEY: &str = "rustShadow";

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
    /// nothing for allow or the decision JSON for ask/deny; with `--shadow`
    /// prints nothing and records a `guard.shadow` span. Always exits 0.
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
    /// tests on loaded machines), else [`DEFAULT_DEADLINE_MS`].
    #[arg(long)]
    deadline_ms: Option<u64>,
}

/// Env seam for the deadline, read by [`requested_deadline`].
pub const DEADLINE_ENV: &str = "LOOM_GUARD_SHADOW_DEADLINE_MS";

/// The deadline asked for: the flag, else the env var when it is a number,
/// else the default. A malformed env value falls back to the default rather
/// than failing the parse, which would skip evaluation altogether.
#[must_use]
pub fn requested_deadline(flag: Option<u64>, env: Option<&str>) -> u64 {
    flag.or_else(|| env.and_then(|v| v.trim().parse().ok()))
        .unwrap_or(DEFAULT_DEADLINE_MS)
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

/// When `argv[1]` is `guard`, run it and exit 0; otherwise return at once.
/// Called first thing in `main`, before the tokio runtime exists.
pub fn dispatch_if_guard() {
    let mut args = std::env::args_os();
    let _ = args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new("guard")) {
        return;
    }
    run_cli(std::iter::once(OsString::from("loom-daemon guard")).chain(args));
    let _ = std::io::stdout().flush();
    std::process::exit(0);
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
            // what its scan undercounts), and a panic is a silent allow, never
            // a non-zero exit.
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
const STATE_EVALUATING: u8 = 0;
const STATE_WRITING: u8 = 1;
static STATE: AtomicU8 = AtomicU8::new(STATE_EVALUATING);

/// Exit 0 silently once `deadline` passes, unless a journal append is under
/// way, which gets [`WRITE_GRACE`] more.
fn arm_deadline(deadline: Duration) {
    let spawned = std::thread::Builder::new()
        .name("guard-deadline".into())
        .spawn(move || {
            std::thread::sleep(deadline);
            let grace_end = Instant::now() + WRITE_GRACE;
            while STATE.load(Ordering::Acquire) == STATE_WRITING && Instant::now() < grace_end {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::process::exit(0);
        });
    if let Err(e) = spawned {
        log::debug!("guard_shadow: no deadline thread: {e}");
    }
}

fn run_bash(args: &BashArgs) {
    let env_deadline = std::env::var(DEADLINE_ENV).ok();
    arm_deadline(effective_deadline(requested_deadline(
        args.deadline_ms,
        env_deadline.as_deref(),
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
        if !shadow_enabled(&env, hook.cwd.as_deref(), &probe) {
            return;
        }
        let (verdict, eval_us) = evaluate(&hook, &env, &probe);
        let bash = Decision::from(args.bash_verdict);
        if !should_record(&verdict, bash) {
            return;
        }
        let span = shadow_span(
            &ShadowFacts {
                verdict: &verdict,
                command: &hook.command,
                bash,
                bash_rule: &args.bash_rule,
                eval_us,
            },
            &Identity::from_env(),
            Utc::now(),
            Some(&parent),
        );
        STATE.store(STATE_WRITING, Ordering::Release);
        if let Err(e) =
            crate::telemetry::trace::journal::Journal::for_context(&file).append_completed(span)
        {
            log::debug!("guard_shadow: span not journalled: {e}");
        }
        STATE.store(STATE_EVALUATING, Ordering::Release);
        return;
    }
    let Some(input) = read_stdin() else {
        return;
    };
    let Some(hook) = HookCall::parse(&input) else {
        return;
    };
    let (verdict, _) = evaluate(&hook, &env, &FsProbe);
    if let Some(out) = decision_json(&verdict) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{out}");
    }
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

/// The two fields of the hook JSON the guard reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HookCall {
    command: String,
    cwd: Option<String>,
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
        Some(Self { command, cwd })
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
    let json = repo_of(hook.cwd.as_deref(), probe).and_then(|info| {
        load_config_json(Path::new(&info.toplevel))
            .or_else(|| load_config_json(Path::new(&info.primary)))
    });
    let cfg = Config::resolve(env, json.as_ref());
    let start = Instant::now();
    let verdict = loom_guard::evaluate_with(&req, &cfg, probe);
    let eval_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
    (verdict, eval_us)
}

/// `guards.rustShadow`: env first (`0|false|no|off` off, `1|true|yes|on` on),
/// then `.loom-project/project.json`, else `.loom/config.json`, in the
/// checkout `cwd` is in. Default on; only an explicit `false` turns it off.
fn shadow_enabled(
    env: &dyn Fn(&str) -> Option<String>,
    cwd: Option<&str>,
    probe: &dyn RepoProbe,
) -> bool {
    match env(SHADOW_ENV).as_deref().map(str::trim) {
        Some("0" | "false" | "no" | "off") => return false,
        Some("1" | "true" | "yes" | "on") => return true,
        _ => {}
    }
    let Some(info) = repo_of(cwd, probe) else {
        return true;
    };
    let root = Path::new(&info.toplevel);
    for file in [".loom-project/project.json", ".loom/config.json"] {
        if let Some(v) = config_flag(&root.join(file)) {
            return v;
        }
    }
    true
}

/// `guards.rustShadow` in one config file: `Some(false)` for `false` or
/// `"false"`, `Some(true)` for any other present value, `None` when absent
/// or unreadable (so the next tier is consulted).
fn config_flag(path: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(path).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    let v = json.get("guards")?.get(SHADOW_KEY)?;
    if v.is_null() {
        return None;
    }
    Some(!(v == &Value::Bool(false) || v.as_str() == Some("false")))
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

/// The recording rule (module doc).
#[must_use]
pub fn should_record(v: &Verdict, bash: Decision) -> bool {
    v.decision != Decision::Allow
        || v.would.is_some()
        || v.parse != ParseStatus::Understood
        || v.decision != bash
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
    let started = crate::telemetry::trace::instant(at);
    let pid = std::process::id().to_string();
    // The bash guard hashes `$COMMAND`, a command substitution, which drops
    // trailing newlines; hash the same bytes so the two spans join.
    let sha = command_sha(facts.command.trim_end_matches('\n').as_bytes());
    let key = [name.as_str(), started.as_str(), pid.as_str(), sha.as_str()];
    let (context, parent_span_id) = match parent {
        Some(p) => (p.derived_child(&key), Some(p.span_id.clone())),
        None => (TraceContext::derived(name.as_str(), &key[1..]), None),
    };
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
    attributes.insert(ATTR_BASH_VERDICT.into(), facts.bash.as_str().into());
    if !facts.bash_rule.trim().is_empty() {
        attributes.insert(ATTR_BASH_RULE.into(), rule_id(facts.bash_rule));
    }
    attributes.insert(ATTR_AGREE.into(), (effective(v) == facts.bash).to_string());
    attributes.insert(ATTR_EVAL_US.into(), facts.eval_us.to_string());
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

#[cfg(test)]
#[path = "guard_shadow/tests.rs"]
mod tests;
