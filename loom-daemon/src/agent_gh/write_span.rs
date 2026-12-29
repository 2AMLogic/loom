//! A traced write through the agent `gh` front is a span (#13170).
//!
//! The passthrough path ends in an `exec`, which replaces the process: there
//! is no "after", so a `gh pr create` or a label change an agent made left a
//! ledger row (intent) and no record of the outcome. When a trace context is
//! ambient (`LOOM_TRACEPARENT`, which a traced sweep exports to its children)
//! a classified **write** instead runs as a child with the agent's own stdio,
//! wrapped in one `invoke github` span ([`InvocationSpan`], the facade's own
//! emitter — there is no second one).
//!
//! The wrapped call is otherwise the exec path: same argv, same environment
//! (so the same credential), and inherited stdin/stdout/stderr, so its output
//! and exit status reach the agent byte for byte. With no ambient context
//! [`run`] declines and the caller execs, exactly as before. Reads, ETag-served
//! routes and unclassified writes are never touched.
//!
//! Every argv that creates content is spanned (#17574), by the same rule that
//! classifies the span ([`route::creates_content`]): a creation with no span
//! would be missing from the content-creation count.
//!
//! The front is also where a write that did **not** come from the daemon
//! asks the captain for its content-creation permit (#17578, [`gate`]): a
//! script's `gh pr create`, a role agent's `gh issue comment`, a review. The
//! daemon's own spawns ask in the facade ([`GhInvocation::execute`]) and mark
//! their child, so a `gh` that is this front never asks twice.

use std::ffi::OsString;
use std::path::Path;

use crate::fleet_dispatch::write_permit;
use crate::gh_invocation::billing::{Billing, BillingClass};
use crate::gh_invocation::telemetry::{self, InvocationSpan, Outcome};
use crate::gh_invocation::{
    accounting, route, transparent, AccessIntent, GhBinSource, GhInvocation, GhTarget, Operation,
    ParentContext,
};

/// The span is advisory; no deadline is applied to the wrapped call.
const NO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(0);

/// Budget for the local `git rev-parse` of the head.
const HEAD_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// `--flag` or `--flag=…` among `args`.
fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter()
        .any(|a| a == flag || a.strip_prefix(flag).is_some_and(|v| v.starts_with('=')))
}

/// The `github.operation` of a write `gh` argv the front spans, or `None`
/// for anything else (reads, and writes that are not spanned).
#[must_use]
pub fn operation_of(args: &[String]) -> Option<&'static str> {
    if has_flag(args, "--help") || args.iter().any(|a| a == "-h" || a == "--web" || a == "-w") {
        return None;
    }
    comment_or_edit_of(args).or_else(|| creation_of(args))
}

/// The pull request and comment writes spanned whether or not they create
/// content (#13170).
fn comment_or_edit_of(args: &[String]) -> Option<&'static str> {
    let (command, verb) = (args.first()?, args.get(1)?);
    match (command.as_str(), verb.as_str()) {
        ("pr", "create") => Some("pr.create"),
        ("pr" | "issue", "comment") => Some(if has_flag(args, "--delete-last") {
            "comment.delete"
        } else if has_flag(args, "--edit-last") {
            "comment.edit"
        } else {
            "comment.create"
        }),
        ("pr" | "issue", "edit") => {
            let add = has_flag(args, "--add-label");
            let remove = has_flag(args, "--remove-label");
            Some(match (add, remove, command.as_str()) {
                (true, true, _) => "label.edit",
                (true, false, _) => "label.add",
                (false, true, _) => "label.remove",
                (false, false, "pr") => "pr.edit",
                (false, false, _) => "issue.edit",
            })
        }
        _ => None,
    }
}

/// Any other content creation (#17574): an issue, a review, a closing or
/// reopening comment, a `gh api` `POST`, under any alias or behind a leading
/// global flag.
fn creation_of(args: &[String]) -> Option<&'static str> {
    if !route::creates_content(args) {
        return None;
    }
    Some(match route::classify(args).command {
        "api" => "api.rest",
        "issue create" | "issue new" => "issue.create",
        "issue comment" | "pr comment" => "comment.create",
        "issue close" => "issue.close",
        "issue reopen" => "issue.reopen",
        "pr create" | "pr new" => "pr.create",
        "pr close" => "pr.close",
        "pr reopen" => "pr.reopen",
        "pr review" => "pr.review",
        "pr revert" => "pr.revert",
        // A creation the classifier learns before this table is still spanned.
        _ => "content.create",
    })
}

/// The head a `pr create` publishes: `HEAD` of `cwd`, which is the branch
/// `gh` itself would use. `None` — not a guess — when the call names its
/// head (`--head`) or `HEAD` cannot be read.
fn head_sha(args: &[String], cwd: Option<&Path>) -> Option<String> {
    if has_flag(args, "--head") || args.iter().any(|a| a == "-H") {
        return None;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(["rev-parse", "HEAD"])
        .current_dir(cwd?)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null());
    match crate::proc_exec::run_bounded(cmd, HEAD_BUDGET) {
        Ok(crate::proc_exec::Completion::Exited(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
        _ => None,
    }
}

/// Ask the captain for `args`' content-creation permit (#17578), the way
/// the daemon facade does for its own `gh` spawns — so a write that reaches
/// GitHub through the front (a script's `gh pr create`, a role agent's
/// `gh issue comment`) is paced exactly like one the daemon sends itself.
///
/// `None` when there is nothing to ask: the argv creates no content the
/// budget paces (a read, a label or body edit), this host is not in fleet
/// mode, or `booked` — a daemon facade spawned this front and asked for the
/// write itself (`LOOM_GH_BOOKED`), or its parent already holds the permit
/// ([`write_permit::PERMITTED_ENV`]): one write, one permit.
///
/// Blocking: it waits for a permit up to `LOOM_WRITE_PERMIT_WAIT_SECS`.
pub fn gate(args: &[String], booked: bool) -> Option<write_permit::Answer> {
    use crate::gh_invocation::AccessIntent;
    if booked || env_on(write_permit::PERMITTED_ENV) || !write_permit::asking_enabled() {
        return None;
    }
    let class = write_permit::class_for_argv(args, AccessIntent::Write, None)?;
    // `Off` (no captain configured for this host) asked nothing: report it
    // as `None` like every other "nothing to ask", so `Some(_)` always means
    // the captain was asked and answered.
    match write_permit::acquire_for(
        &write_permit::ambient_root(),
        crate::fleet_dispatch::write_budget::DEFAULT_WRITER,
        class,
        Some(operation_of(args).unwrap_or_else(|| permitted_op(args))),
        write_permit::wait_from_env(),
    ) {
        write_permit::Answer::Off => None,
        answer => Some(answer),
    }
}

fn env_on(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

/// The `github.operation` of a gated write the span table has no name for:
/// `pr merge`, and the `api` merge's `PUT` is still a REST write. A merge is
/// not content creation (#17574's vocabulary), so it is spanned only when a
/// permit is held.
fn permitted_op(args: &[String]) -> &'static str {
    match (args.first().map(String::as_str), args.get(1).map(String::as_str)) {
        (Some("pr"), Some("merge")) => "pr.merge",
        _ => "api.rest",
    }
}

/// Run `raw` as a spanned child of `next` and return its exit code, or `None`
/// when this call is not spanned (not a spanned write, or no ambient trace
/// context) and the caller must exec as before.
///
/// `booked` is whether a `gh` facade invocation spawned this front (its
/// child carries [`crate::gh_invocation::BOOKED_ENV`]): that caller's span is
/// the same GitHub call, so this span leaves the content creation to it
/// (`github.write_class` `other_write`, #17574) and the fleet's count of
/// `content_creating` spans sees one per creation.
///
/// `gate` is the captain's answer for this write ([`gate`]; `None` when
/// nothing was asked). A grant makes the call a child whatever the trace
/// context — there has to be an "after" to answer the permit with
/// ([`write_permit::settle`]) — and its stderr is tee'd, so GitHub's
/// content-creation block ([`write_permit::Settled::Blocked`]) is reported
/// with its `Retry-After`. A wait never reaches here: the caller exits 75.
#[must_use]
pub fn run(
    next: &Path,
    raw: &[OsString],
    sentinel: (&str, OsString),
    cwd: Option<&Path>,
    repo: Option<&str>,
    booked: bool,
    gate: Option<&write_permit::Answer>,
) -> Option<i32> {
    let args = raw
        .iter()
        .map(|a| a.to_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let spanned = operation_of(&args);
    let permit = gate.and_then(write_permit::Answer::permit).cloned();
    if spanned.is_none() && permit.is_none() {
        return None;
    }
    // The facade's own gate: an ambient `LOOM_TRACEPARENT`, nothing else —
    // unless a permit is held, which needs the child run to be answered.
    let parent = ParentContext::ambient();
    if matches!(parent, ParentContext::Missing) && permit.is_none() {
        return None;
    }
    let op = spanned.unwrap_or_else(|| permitted_op(&args));
    let target = repo
        .and_then(|r| GhTarget::repo(r).ok())
        .unwrap_or(GhTarget::None);
    let inv = GhInvocation::new(Operation::new(op), AccessIntent::Write, target, NO_DEADLINE)
        .args(raw)
        .parent(parent);
    let mut span = InvocationSpan::open(&inv).with_creation_counted_by_caller(booked);
    if op == "pr.create" {
        span = span.with_head_sha(head_sha(&args, cwd).as_deref());
    }
    let env = [sentinel];
    let (result, stderr): (Result<std::process::ExitStatus, crate::proc_exec::ExecError>, String) =
        if permit.is_some() {
            match transparent::run_tee_stderr(next, raw, &env) {
                Ok((status, tail)) => (Ok(status), tail),
                Err(e) => (Err(crate::proc_exec::ExecError::Spawn(e)), String::new()),
            }
        } else {
            (
                transparent::run_inherited(next, raw, &env)
                    .map_err(crate::proc_exec::ExecError::Spawn),
                String::new(),
            )
        };
    let (outcome, code) = telemetry::classify_passthrough(&result);
    if let Some(permit) = &permit {
        let success = matches!(&result, Ok(status) if status.success());
        write_permit::settle(&Some(permit.clone()), write_permit::Settled::of(success, &stderr));
    }
    let env_token = ["GH_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    let dir = std::env::var_os("GH_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from);
    let cred = accounting::cred_of_with(dir.as_deref(), env_token);
    let class = match outcome {
        Outcome::Ok => BillingClass::Ok,
        Outcome::SpawnFailed => BillingClass::NotSent,
        _ => BillingClass::Error,
    };
    // A passthrough run never yields a status (its stderr is the agent's).
    let billing = Billing::sent(None, "", None, class, "other", &cred, "writer").with_repo(repo);
    span.finish(&inv, GhBinSource::Path, outcome, code, &billing);
    Some(match (outcome, code) {
        (_, Some(code)) => code,
        (Outcome::SpawnFailed, _) => {
            eprintln!("gh (loom front): failed to exec {}", next.display());
            127
        }
        // Killed by a signal: the shell's convention.
        _ => 128 + signal_of(&result),
    })
}

/// The signal that ended the child, 15 when it cannot be read.
fn signal_of(result: &Result<std::process::ExitStatus, crate::proc_exec::ExecError>) -> i32 {
    #[cfg(unix)]
    if let Ok(status) = result {
        if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(status) {
            return sig;
        }
    }
    let _ = result;
    15
}

#[cfg(test)]
#[path = "write_span_tests.rs"]
mod tests;
