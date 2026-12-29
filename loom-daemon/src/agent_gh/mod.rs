//! The agent `gh` front: plain `gh` reads ETag-revalidated by default (#10331).
//!
//! Dispatched workers get `gh` → `loom-daemon` first on `PATH`
//! ([`session_path`], applied by `worker_spawn`); interactive sessions get the
//! same order through a SessionStart hook ([`session_env`], #10516). `loom-daemon` started under
//! the name `gh` — or explicitly as `loom-daemon gh <gh argv…>` — lands in
//! [`run`]. Per call:
//!
//! - [`classify::classify`] picks [`classify::Route::EtagView`] /
//!   [`classify::Route::EtagList`] for the `issue|pr view|list --json …`
//!   shapes the in-repo ETag modules reproduce exactly,
//!   [`classify::Route::EtagChecks`] for the `pr checks <N>` shapes
//!   [`pr_checks`] reproduces from REST (#10516), and
//!   [`classify::Route::Passthrough`] for everything else.
//! - An ETag route is served in-process by [`crate::forge_cached_view`] /
//!   [`crate::forge_cached_list`]: a conditional `gh api` request whose `304`
//!   proves the stored body current and costs no primary quota. It is
//!   **never stale**, so plain-`gh` gating reads (ADR-0021) stay correct.
//!   There is deliberately no identical-call TTL here; that stays opt-in via
//!   `gh-cached`.
//! - Passthrough — and any ETag route the module declines at run time —
//!   execs `next_gh` ([`next_gh::resolve`]: `LOOM_GH_BIN`, else the next `gh`
//!   on `PATH`) with argv, streams and exit
//!   status byte-identical ([`crate::gh_invocation::transparent::exec`]).
//!   Inside a role tick, a `--json` listing runs captured instead, its output
//!   replayed unchanged, so its rows are journaled ([`listing_capture`], #11858).
//! - Escape hatch: `LOOM_GH_NO_CACHE=1` (also `GH_CACHE_DISABLE=1`,
//!   `LOOM_ETAG_LIST_DISABLE=1`). Env-only on purpose: plain `gh` rejects an
//!   unknown flag, so a `--fresh` would break every host without the front.
//! - [`SENTINEL_ENV`] marks a call already inside a front, so a nested
//!   invocation passes straight through; past [`MAX_DEPTH`] it refuses (a
//!   resolution loop).
//!
//! Reads served here are recorded against caller [`STATS_CALLER`] in
//! `forge_call_stats` (`loom-daemon status` forge-calls row), so the `304`
//! share is measurable. Every passthrough is one row too ([`ledger`], W5):
//! `agent.gh.<command>`, with the session's role and credential, so agent
//! spend lands in the same per-bucket rollup (`loom-daemon forge calls`).
//! Both kinds of row are stamped with the agent role and `served` /
//! `passthrough` ([`crate::forge_call_stats::agent`], #10607).
//! `forge_etag_store::fetch_conditional` routes served reads through the
//! gateway-first read router ([`crate::forge_gateway`]): the owner's gateway profile
//! (`LOOM_GH_GATEWAY_DIR`), else a reader App from the daemon's root
//! (`LOOM_GH_READER_ROOT`, #12207), else the session's credential. Classified
//! passthrough reads take the same order (#12245, [`read_route`]). Writes and
//! unclassified calls always keep the session's credential (the writer).

pub mod classify;
pub mod go_sort;
pub mod guard;
pub mod ledger;
pub mod listing_capture;
pub mod next_gh;
pub mod pr_checks;
pub mod read_route;
pub mod session_env;
pub mod write_span;

#[cfg(test)]
mod tests;

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::fleet_dispatch::write_permit;
use crate::telemetry::trace::journal::forge_output::{self, ForgeOutput, GhWrite};
use classify::Route;

/// Front recursion depth, exported to every `gh` the front execs.
pub const SENTINEL_ENV: &str = "LOOM_GH_FRONT_ACTIVE";

/// Nested fronts beyond this are a resolution loop, not a real call.
const MAX_DEPTH: u32 = 8;

/// `EX_TEMPFAIL`: a shed read, retry later (#12394).
const EX_TEMPFAIL: i32 = 75;

/// `forge_call_stats` caller for the front's conditional reads.
pub const STATS_CALLER: &str = "agent_gh_front";

/// Opt-out for the worker `PATH` prepend.
pub const OPT_OUT_ENV: &str = "LOOM_GH_SHIM";

/// When this process is the front — started as `gh`, or as `loom-daemon gh …`
/// / `loom-daemon gh-shim …` — run it and exit. Called before clap parsing,
/// so `gh`'s own flags never meet `loom-daemon`'s parser.
pub fn dispatch_if_front() {
    // 2am#4367 P4: `gh`'s update check is a request to api.github.com on its
    // own schedule. Off for every loom-daemon process — the daemon, its CLI
    // and this front — and so for every `gh` they spawn or exec. This is the
    // first thing a process runs, before any thread could read `environ`.
    std::env::set_var(crate::forge_gateway::NO_UPDATE_NOTIFIER_ENV, "1");
    // #17933: in a seat job, the token the host has renewed since the caller
    // started, for this process and every `gh` it runs.
    crate::tokens_pool::private_workspace::job_token::adopt();
    let argv: Vec<OsString> = std::env::args_os().collect();
    let Some(argv0) = argv.first() else { return };
    let code = if Path::new(argv0).file_name() == Some(OsStr::new("gh")) {
        run(&argv[1..])
    } else {
        match argv.get(1).and_then(|a| a.to_str()) {
            Some("gh") => run(&argv[2..]),
            Some("gh-shim") => shim_command(&argv[2..]),
            _ => return,
        }
    };
    std::process::exit(code);
}

/// `loom-daemon gh-shim path|session-env|status`.
///
/// - `path`: create the shim directory and print it.
/// - `session-env`: the SessionStart hook's half (#10516) — see [`session_env`].
/// - `status`: which `gh` this shell actually resolves — see [`session_env`].
/// - `container-mount`: the `docker run` arguments that mount this host's
///   ledger sink into a contained worker (#10607), one per line; nothing when
///   there is no mountable sink. `spawn-claude.sh` reads it.
fn shim_command(args: &[OsString]) -> i32 {
    match args.first().and_then(|a| a.to_str()) {
        Some("path") if args.len() == 1 => match ensure_shim_dir() {
            Ok(dir) => {
                println!("{}", dir.display());
                0
            }
            Err(e) => {
                eprintln!("loom-daemon gh-shim path: {e}");
                1
            }
        },
        Some("session-env") if args.len() == 1 => session_env::run(),
        Some("status") if args.len() == 1 => session_env::status(),
        Some("container-mount") if args.len() == 1 => {
            for arg in crate::forge_call_stats::agent::docker_mount_args(|k| std::env::var_os(k)) {
                println!("{arg}");
            }
            0
        }
        _ => {
            eprintln!(
                "usage: loom-daemon gh-shim path|session-env|status|container-mount\n  \
                 path         print a directory holding `gh` -> loom-daemon; put it first on PATH to \
                 route plain `gh` reads through the ETag cache (#10331)\n  \
                 session-env  (SessionStart hook) put that directory first on PATH via \
                 $CLAUDE_ENV_FILE (#10516)\n  \
                 status       print `front|bypassed: <gh>` for this shell's PATH\n  \
                 container-mount  print the docker args mounting the ledger sink (#10607)"
            );
            2
        }
    }
}

fn depth() -> u32 {
    std::env::var(SENTINEL_ENV)
        .ok()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0)
}

fn env_on(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| v == "1")
}

/// Any of the documented "force a real call" switches.
///
/// Ignored inside an active guarded agent session (#18048) unless an explicit
/// exemption (`LOOM_GH_UNSAFE=1`, `LOOM_GH_BOOKED=1`, or
/// `LOOM_GH_SANCTIONED_SCRIPT=1`) is set, so agents cannot turn off ETag
/// revalidation in subshells.
fn no_cache() -> bool {
    if guard::is_active() {
        return false;
    }
    [
        "LOOM_GH_NO_CACHE",
        "GH_CACHE_DISABLE",
        "LOOM_ETAG_LIST_DISABLE",
    ]
    .iter()
    .any(|k| env_on(k))
}

/// A served call: what `gh` would have written and its exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Served {
    fn ok(stdout: String) -> Self {
        Self {
            stdout,
            stderr: String::new(),
            code: 0,
        }
    }
}

/// The front proper. Returns the exit code to exit with (a passthrough
/// replaces this process and never returns).
#[must_use]
pub fn run(raw: &[OsString]) -> i32 {
    let depth = depth();
    if depth >= MAX_DEPTH {
        eprintln!("gh (loom front): {SENTINEL_ENV}={depth}: refusing a gh resolution loop");
        return 127;
    }
    let Some(next) = next_gh::resolve() else {
        eprintln!(
            "gh: command not found (loom gh front #10331: no other gh on PATH or LOOM_GH_BIN)"
        );
        return 127;
    };
    if depth == 0 {
        // #18048: refuse raw credentials extraction and unsanctioned gh calls
        // that bypass Loom's Cloudflare Workers / scripts before anything is
        // journaled, booked, or sent.
        if let Some(code) = guard::enforce(raw) {
            return code;
        }
        // #10432: a role tick's forge writes (claims, verdict labels, merges),
        // journaled for its `pick.decision`. Parses argv only; a no-op outside
        // a role tick.
        crate::observability::pick_journal::record_gh_actions(raw);
        // #10607: every row this process writes — served (the facade's) or
        // passthrough (`ledger`) — carries the agent role and `served` /
        // `passthrough` (`ag` / `vi`).
        crate::forge_call_stats::agent::set_agent_role(std::env::var("LOOM_ROLE").ok().as_deref());
        // #11407: the front's own `gh api` reads carry the agent's command.
        crate::gh_invocation::route::set_front_command(
            &raw.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        );
        // 2am#4367 P4: the gateway profiles the daemon exported, if this
        // front's `gh` is the one it version-checked.
        crate::forge_gateway::enable_front(&next);
        // #12207: and the daemon's reader pool, for the served reads no
        // gateway profile answers (gateway, then readers, then the writer).
        crate::forge_identity::enable_front_readers();
        // #17593: an ordinary `gh issue comment` / `gh pr comment` is offered
        // to the github-write Worker. Off by default; anything it does not
        // take continues below, unchanged.
        if let Some(code) = worker_comment(raw) {
            return code;
        }
        if let Some(out) = serve(raw, &next) {
            record("revalidated", raw);
            let mut stdout = std::io::stdout().lock();
            // A closed pipe (`gh … | head -1`) is the reader's choice.
            let _ = stdout.write_all(out.stdout.as_bytes());
            let _ = stdout.flush();
            let _ = std::io::stderr().lock().write_all(out.stderr.as_bytes());
            return out.code;
        }
        record("bypass", raw);
        let cwd = std::env::current_dir().ok();
        let route = passthrough_route(raw, cwd.as_deref());
        // W5: one ledger row per passthrough, booked as what actually served
        // it. A read tries the gateway, then a reader App (#12245); an
        // attempt is booked after it answers (its output is already written,
        // so the row can never delay the call). Whatever reaches the writer
        // is booked direct, before the exec that replaces this process — a
        // read there is a `direct_read` row on the writer's credential, so
        // every read that falls back to the writer is counted.
        let attempts = [(&route.gateway, true), (&route.reader, false)];
        for (dir, gateway) in attempts {
            let Some(dir) = dir else { continue };
            if let Some(code) = run_on_profile(&next, raw, dir, depth, gateway) {
                ledger::book(raw, cwd.as_deref(), Some(dir), route.read);
                return code;
            }
            // It did not answer: the next in line, finally shed or direct.
        }
        if route.read && route.pooled {
            // #12394: a read no gateway or reader answered is shed, never
            // exec'd on the session's credential (the writer).
            ledger::book_shed(raw, cwd.as_deref());
            eprintln!(
                "{}",
                shed_message(route.owner.as_deref(), &|o| {
                    route.gateway.is_none()
                        && route.reader.is_none()
                        && crate::forge_identity::route::owner_uncovered(o)
                })
            );
            return EX_TEMPFAIL;
        }
        let booked_repo = ledger::book(raw, cwd.as_deref(), None, route.read);
        if !route.read {
            // #17578: a write that did not come from the daemon facade asks
            // the captain for its content-creation permit before it is sent.
            // Held, it is not sent: EX_TEMPFAIL, the caller's "retry later"
            // (the code `create-issue.sh` returns for a deferred burst).
            let words: Vec<String> = raw
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let gate = write_span::gate(
                &words,
                env_on(crate::gh_invocation::BOOKED_ENV)
                    || env_on(crate::fleet_dispatch::write_permit::PERMITTED_ENV),
            );
            if let Some((reason, retry_after_s)) =
                gate.as_ref().and_then(write_permit::Answer::wait)
            {
                eprintln!(
                    "gh (loom front): {} not sent — the captain said to wait ({reason}{}) \
                     (#17578); retry later",
                    words.join(" "),
                    retry_after_s.map_or_else(String::new, |s| format!("; retry after {s}s"))
                );
                return EX_TEMPFAIL;
            }
            // #13170: a classified write inside a traced execution runs as a
            // spanned child instead of the exec below, which has no "after".
            if let Some(code) = write_span::run(
                &next,
                raw,
                (SENTINEL_ENV, OsString::from((depth + 1).to_string())),
                cwd.as_deref(),
                booked_repo.as_deref(),
                env_on(crate::gh_invocation::BOOKED_ENV),
                gate.as_ref(),
            ) {
                if code == 0 {
                    record_bypass_write_with(raw, env_on(crate::gh_invocation::BOOKED_ENV));
                }
                return code;
            }
            // #16653: a write that bypasses the shared dispatcher
            // (`LOOM_GH_BOOKED != 1`) inside a traced attempt runs as a child
            // so the exit status decides whether it counts as an unattributed
            // write; an exec has no "after". Untraced runs still exec.
            if let Some(code) = run_bypass_write(&next, raw, depth) {
                return code;
            }
        }
        // #11858: a role tick's passed-through `--json` listing runs
        // captured, so its rows reach the tick's `pick.decision`.
        if let Some(code) = listing_capture::run(&next, raw, depth) {
            return code;
        }
    }
    let err = crate::gh_invocation::transparent::exec(
        &next,
        raw,
        &[(SENTINEL_ENV, OsString::from((depth + 1).to_string()))],
    );
    eprintln!("gh (loom front): failed to exec {}: {err}", next.display());
    127
}

/// Offer a plain `gh issue comment` / `gh pr comment` to the github-write
/// Worker (#17593, [`crate::forge_write_worker`]). `Some(code)` when the
/// Worker settled it: `0` with the comment's URL on stdout, as `gh` prints
/// it; [`EX_TEMPFAIL`] when the Worker is pacing the write, which is never
/// re-sent on the session's credential; `1` on a rejected key. `None` is
/// every other case (the route is off, the argv is not a plain comment, the
/// body carries a control marker, the Worker's policy does not carry the
/// write) and the caller goes on to the direct path as before.
fn worker_comment(raw: &[OsString]) -> Option<i32> {
    use crate::forge_write_worker::{self as worker, FrontBody, Outcome};
    let args = raw
        .iter()
        .map(|a| a.to_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let comment = worker::parse_front_comment(&args)?;
    let cwd = std::env::current_dir().ok()?;
    // Before the body or the remotes are read: nearly every install is off.
    if !worker::Settings::resolve(&cwd).enabled {
        return None;
    }
    let nwo = match comment.repo.clone() {
        Some(repo) => repo,
        None => match std::env::var("GH_REPO").ok().filter(|r| !r.is_empty()) {
            Some(r) => crate::forge_slug::valid_slug(&r).then_some(r)?,
            None => implicit_repo(&git_remote_config(&cwd)?)?,
        },
    };
    let body = match &comment.body {
        FrontBody::Text(text) => text.clone(),
        // An unreadable file is `gh`'s error to report.
        FrontBody::File(path) => {
            // gh still owns this path on a direct fallback. Opening a FIFO or
            // reading pipe-backed /dev/stdin here would consume its only copy.
            if !std::fs::metadata(path).ok()?.is_file() {
                return None;
            }
            std::fs::read_to_string(path).ok()?
        }
    };
    match worker::try_comment(&cwd, &nwo, comment.number, comment.is_pr, &body, &body) {
        Outcome::Done(posted) => {
            record("worker", raw);
            forge_output::record_ambient(&ForgeOutput::Comment(comment.number));
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{}", posted.url);
            let _ = stdout.flush();
            Some(0)
        }
        Outcome::Direct(why) => {
            if let Some(note) = why.note() {
                eprintln!("gh (loom front): {note}");
            }
            None
        }
        Outcome::Retryable {
            retry_after_s,
            detail,
            ..
        } => {
            eprintln!(
                "gh (loom front): {}",
                worker::retryable_message("the comment", retry_after_s, &detail)
            );
            Some(EX_TEMPFAIL)
        }
        Outcome::MayExist(why) | Outcome::Failed(why) => {
            eprintln!("gh (loom front): github-write: {why}");
            Some(1)
        }
    }
}

fn run_bypass_write(next: &Path, raw: &[OsString], depth: u32) -> Option<i32> {
    use crate::gh_invocation::transparent;
    if env_on(crate::gh_invocation::BOOKED_ENV) || !forge_output::has_ambient_context() {
        return None;
    }
    let words = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let env = [(SENTINEL_ENV, OsString::from((depth + 1).to_string()))];
    let result = match forge_output::classify_gh_write(&words) {
        GhWrite::Other => return None,
        GhWrite::Write => transparent::run_inherited(next, raw, &env).map(|status| (status, true)),
        GhWrite::GraphqlInput(path)
            if matches!(path.as_str(), "-" | "/dev/stdin" | "/dev/fd/0") =>
        {
            transparent::run_observing_stdin(next, raw, &env, |input| {
                forge_output::graphql_body_is_mutation(input)
            })
        }
        GhWrite::GraphqlInput(path) => {
            // A separate read of a pipe or device would consume the child's bytes.
            let mutation = std::fs::metadata(&path).is_ok_and(|meta| meta.is_file())
                && std::fs::File::open(path).is_ok_and(|file| {
                    forge_output::graphql_body_is_mutation(std::io::BufReader::new(file))
                });
            transparent::run_inherited(next, raw, &env).map(|status| (status, mutation))
        }
    };
    Some(match result {
        Ok((status, write)) => {
            if write && status.success() {
                forge_output::record_ambient(&ForgeOutput::UnattributedWrite);
            }
            status.code().unwrap_or(1)
        }
        Err(e) => {
            eprintln!("gh (loom front): failed to run {}: {e}", next.display());
            127
        }
    })
}

/// #16653: count a direct `gh` forge write that bypassed the shared dispatcher
/// (`LOOM_GH_BOOKED != "1"`) as an unattributed write on the active
/// `loom.role_attempt` span in the ambient trace journal.
pub(crate) fn record_bypass_write_with(raw: &[OsString], booked: bool) -> bool {
    if booked {
        return false;
    }
    let words: Vec<String> = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if !crate::telemetry::trace::journal::forge_output::is_gh_write(&words) {
        return false;
    }
    crate::telemetry::trace::journal::forge_output::record_ambient(
        &crate::telemetry::trace::journal::forge_output::ForgeOutput::UnattributedWrite,
    );
    true
}

/// The ETag-served output, or `None` to pass through. Every failure of the
/// cache layer lands here as `None`: caching is never a correctness mechanism.
fn serve(raw: &[OsString], next: &Path) -> Option<Served> {
    if no_cache() || std::io::stdout().is_terminal() {
        return None; // A TTY gets gh's human/colour output, which we do not reproduce.
    }
    let args = raw
        .iter()
        .map(|a| a.to_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let route = classify::classify(&args);
    if route == Route::Passthrough || !github_read_routes() {
        return None;
    }
    let cwd = std::env::current_dir().ok();
    match route {
        Route::EtagView(entity) => {
            let served = pin_repo(args[1..].to_vec(), cwd.as_deref())?;
            crate::forge_cached_view::build_output_via(STATS_CALLER, entity.as_str(), &served, next)
                .map(Served::ok)
        }
        Route::EtagChecks => {
            if gh_output_altered() {
                return None;
            }
            let served = pin_repo(args[2..].to_vec(), cwd.as_deref())?;
            pr_checks::serve(&served, next, cwd.as_deref())
        }
        Route::EtagList(entity, served) => {
            let jq = served
                .iter()
                .any(|a| a == "--jq" || a == "-q" || a.starts_with("--jq="));
            let served = pin_repo(served, cwd.as_deref())?;
            let listing = crate::forge_cached_list::build_served_via(
                STATS_CALLER,
                entity.as_str(),
                &served,
                next,
            )?;
            // #10432: a role tick's candidate listing, journaled for its
            // `pick.decision` (a no-op outside a role tick).
            crate::observability::pick_journal::record_listing(&listing);
            let out = listing.render()?;
            if jq {
                return Some(Served::ok(out));
            }
            // The listing module pretty-prints; `gh --json` off a TTY is compact.
            let v: serde_json::Value = serde_json::from_str(&out).ok()?;
            serde_json::to_string(&v)
                .ok()
                .map(|s| Served::ok(format!("{s}\n")))
        }
        Route::Passthrough => None,
    }
}

/// Run a classified read under `dir` — its owner's gateway profile
/// (`gateway`) or a reader App's directory — with every env token removed
/// (one would outrank the profile), and replay its output. `None` when the
/// attempt encountered a transport error, a `5xx`, or a reader refusal:
/// the caller then tries the next read credential. A gateway-signalled
/// outage is recorded in the worker's cache so the next calls skip the
/// gateway ([`crate::forge_gateway::outage`]). A reader's fault leaves the
/// gateway's hold alone. Output is
/// buffered, so the classifier never sends a streaming call (`--watch`) or a
/// log dump (`run view --log`) here.
fn run_on_profile(
    next: &Path,
    raw: &[OsString],
    dir: &Path,
    depth: u32,
    gateway: bool,
) -> Option<i32> {
    let out = crate::gh_invocation::transparent::run_captured(
        next,
        raw,
        &[
            (SENTINEL_ENV, OsString::from((depth + 1).to_string())),
            ("GH_CONFIG_DIR", dir.as_os_str().to_os_string()),
        ],
        &crate::gh_invocation::TOKEN_ENV_VARS,
    )
    .ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let response = crate::forge_listing::parse_http_response(&stdout);
    let fault = if out.status.success() {
        crate::forge_gateway::outage::Fault::None
    } else {
        crate::forge_gateway::outage::fault(response.as_ref(), &stdout, &stderr)
    };
    // Either profile can refuse its credential, exhaust its budget, or
    // lack repository coverage. The front starts fresh for each call and
    // has no prior coverage evidence to treat a 404 as an item answer.
    let refused = !out.status.success()
        && read_route::reader_refused(
            &stderr,
            response.as_ref().map(|r| r.status),
            read_route::resource_of(raw),
        );
    if fault.reruns() || refused {
        // A credential refusal alone does not mark the gateway down for
        // other owners.
        if gateway && fault == crate::forge_gateway::outage::Fault::Withdraw {
            crate::forge_gateway::outage::withdraw_for_outage(STATS_CALLER);
        }
        return None;
    }
    let _ = std::io::stdout().lock().write_all(&out.stdout);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().lock().write_all(&out.stderr);
    // #11858: a role tick's listing answered here is journaled too.
    if out.status.success() {
        let stage = raw
            .iter()
            .map(|a| a.to_str().map(str::to_string))
            .collect::<Option<Vec<String>>>()
            .and_then(|args| listing_capture::stage(&args));
        if let Some(stage) = stage {
            listing_capture::record(&stage, &out.stdout);
        }
    }
    Some(exit_code(out.status))
}

/// The exit code a shell reports for `status`: the code, or `128 + N` for a
/// child killed by signal `N` (what an exec'd `gh` would have shown).
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

/// The stderr line for a shed passthrough read. When the host's reader pool
/// has no reader for `owner` at all (`uncovered`), retrying cannot help: the
/// message says so instead of "retry later".
fn shed_message(owner: Option<&str>, uncovered: &dyn Fn(&str) -> bool) -> String {
    let marker = crate::gh_invocation::SHED_MARKER;
    match owner {
        Some(o) if uncovered(o) => format!(
            "gh (loom front): read shed — no reader App on this host serves owner {o}, and the \
             writer is never used for reads. Retrying will not help until a reader for {o} is \
             configured {marker}"
        ),
        _ => format!(
            "gh (loom front): read shed — no reader can serve it right now; the writer is \
             never used for reads. Retry later {marker}"
        ),
    }
}

/// How a passthrough runs (2am#4367 P4, [`read_route`]): a read whose repo
/// is certain goes to that owner's gateway profile, then to a reader App
/// from the daemon's pool (#12245); anything else, or any doubt, keeps the
/// session's credential. A write or unclassified call is decided from its
/// argv alone: no forge detection, no `git` read of the remote.
///
/// The break-glass line is an *adopted* gateway base, not a live one
/// ([`crate::forge_gateway::adopted`]): in the window of a recorded front
/// outage no profile is live, but the host still has a read route, so on a
/// gateway-only host the read is shed — never run on the session's
/// credential, the writer (#12394, #17514).
fn passthrough_route(raw: &[OsString], cwd: Option<&Path>) -> read_route::FrontRoute {
    let Some(args) = raw
        .iter()
        .map(|a| a.to_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()
    else {
        return read_route::FrontRoute::default();
    };
    if !read_route::is_read(&args) {
        return read_route::FrontRoute::default();
    }
    let direct_read = read_route::FrontRoute {
        read: true,
        ..read_route::FrontRoute::default()
    };
    if !crate::forge_gateway::adopted() && crate::forge_identity::front_root().is_none() {
        // Break-glass: no gateway and no reader pool — nothing beyond the
        // classification of the argv.
        return direct_read;
    }
    if std::io::stdout().is_terminal() || !github_read_routes() {
        // A TTY gets gh's live output, which a buffered attempt would hold
        // back; another forge has no gateway or reader pool.
        return direct_read;
    }
    let gh_repo = std::env::var("GH_REPO").ok();
    let resource = read_route::resource_of(raw);
    read_route::plan(
        &args,
        gh_repo.as_deref(),
        || implicit_repo(&git_remote_config(cwd?)?),
        &crate::forge_gateway::profile_for,
        &|repo| read_route::pool_reader(repo, resource),
    )
}

/// Both front paths use the same host rule as the read router.
fn github_read_routes() -> bool {
    let host = crate::forge_etag_store::effective_host(None);
    crate::forge_identity::route::is_github(host.as_deref())
        && crate::forge_cmd::detect_forge(None) != crate::forge_cmd::ForgeType::Gitea
}

/// Environment that makes `gh` print something else off a TTY: a forced
/// TTY, forced colour (colourised `--json`), or debug output on stderr.
fn gh_output_altered() -> bool {
    let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty());
    set("GH_FORCE_TTY")
        || set("GH_DEBUG")
        || set("DEBUG")
        || std::env::var("CLICOLOR_FORCE").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Name the repo `gh` itself would use, as an explicit `--repo`, so the ETag
/// modules never fall back to `LOOM_REPO` where `gh` would not. `None` (pass
/// through) whenever that repo is not unambiguous.
fn pin_repo(mut args: Vec<String>, cwd: Option<&Path>) -> Option<Vec<String>> {
    let has_repo = args
        .iter()
        .any(|a| a == "-R" || a == "--repo" || a.starts_with("--repo="));
    if has_repo {
        return Some(args);
    }
    let repo = match std::env::var("GH_REPO").ok().filter(|r| !r.is_empty()) {
        Some(r) => crate::forge_slug::valid_slug(&r).then_some(r)?,
        None => implicit_repo(&git_remote_config(cwd?)?)?,
    };
    args.extend(["--repo".to_string(), repo]);
    Some(args)
}

/// Longest the front waits for the local `git` read of the remotes. A
/// healthy read takes a few milliseconds.
const GIT_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// `git config --get-regexp ^remote\.` in `cwd`, killed after
/// [`GIT_BUDGET`]: a `git` that does not answer leaves the repo unknown (the
/// call then keeps the session's credential), never the agent waiting.
pub(crate) fn git_remote_config(cwd: &Path) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["config", "--get-regexp", r"^remote\."])
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null());
    match crate::proc_exec::run_bounded(cmd, GIT_BUDGET) {
        Ok(crate::proc_exec::Completion::Exited(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        _ => None,
    }
}

/// The `owner/name` `gh` resolves from a checkout's remotes, when that is
/// unambiguous: exactly one remote, named `origin`, on `github.com`, with no
/// `gh repo set-default` override (`remote.origin.gh-resolved`). With several
/// remotes `gh` prefers `upstream`/`github` and honours set-default — pass
/// those through rather than guess.
#[must_use]
pub fn implicit_repo(remote_config: &str) -> Option<String> {
    let mut url = None;
    for line in remote_config.lines() {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        let rest = key.strip_prefix("remote.")?;
        let (name, field) = rest.rsplit_once('.')?;
        if name != "origin" {
            return None;
        }
        match field {
            "url" if url.replace(value.to_string()).is_some() => return None,
            "gh-resolved" if value != "base" => return None,
            _ => {}
        }
    }
    let (host, nwo) = crate::forge_etag_store::parse_remote_url(&url?)?;
    (host == "github.com" && crate::forge_slug::valid_slug(&nwo)).then_some(nwo)
}

/// Append one `x-loom-cache` record to `$GH_CACHE_OUTCOME_LOG` (the opt-in
/// log `gh-cached` writes), naming only the command and verb — never the
/// argv, which can carry bodies.
fn record(outcome: &str, raw: &[OsString]) {
    let Some(path) = std::env::var_os("GH_CACHE_OUTCOME_LOG").filter(|p| !p.is_empty()) else {
        return;
    };
    let command: Vec<String> = raw
        .iter()
        .take(2)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let line = serde_json::json!({
        "x-loom-cache": outcome,
        "source": STATS_CALLER,
        "command": command.join(" "),
    });
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(PathBuf::from(path))
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Create (or refresh) the shim directory — `gh` → this binary — and return
/// it. Keyed by this binary's path, so two `loom-daemon` builds never fight
/// over one link. `LOOM_GH_SHIM_BASE` overrides the base (tests).
///
/// # Errors
///
/// When the directory cannot be made private or the link cannot be written.
pub fn ensure_shim_dir() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let base = std::env::var("LOOM_GH_SHIM_BASE")
        .ok()
        .filter(|b| !b.is_empty())
        .map_or_else(crate::forge_etag_store::host_tmp_base, PathBuf::from);
    let dir = base.join(format!(
        "loom-gh-shim-{}",
        crate::short_hash::short_sha16(&exe.display().to_string())
    ));
    if !crate::forge_etag_store::private_dir(&dir, true) {
        return Err(std::io::Error::other(format!(
            "refusing untrusted shim dir {}",
            dir.display()
        )));
    }
    let link = dir.join("gh");
    if std::fs::read_link(&link).ok().as_deref() == Some(exe.as_path()) {
        return Ok(dir);
    }
    let tmp = dir.join(format!(".gh-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&exe, &tmp)?;
    #[cfg(not(unix))]
    std::fs::copy(&exe, &tmp)?;
    std::fs::rename(&tmp, &link)?;
    Ok(dir)
}

/// The front's shim dir, or `None`: opted out (`LOOM_GH_SHIM=0`), not
/// running as `loom-daemon` (a test harness), or the dir could not be made.
#[must_use]
pub fn front_dir() -> Option<PathBuf> {
    if std::env::var(OPT_OUT_ENV).is_ok_and(|v| v == "0") {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    if exe.file_name() != Some(OsStr::new("loom-daemon")) {
        return None;
    }
    ensure_shim_dir().ok()
}

/// The `PATH` a dispatched worker gets: the shim dir first, then `current`.
/// `None` leaves `PATH` alone (see [`front_dir`]).
#[must_use]
pub fn worker_path(current: Option<&OsStr>) -> Option<OsString> {
    prepend_path(&front_dir()?, current)
}

/// The one `gh` ordering shared by a dispatched worker and an interactive
/// session (#10516): the front, then `current` — so the front's own reads
/// still reach whatever `gh` came first before as their `next_gh`. `None`
/// leaves `PATH` alone.
#[must_use]
pub fn session_path(current: Option<&OsStr>) -> Option<OsString> {
    worker_path(current)
}

/// `dir` first, then `current` minus any earlier copy of `dir`.
#[must_use]
pub fn prepend_path(dir: &Path, current: Option<&OsStr>) -> Option<OsString> {
    let rest = current.map(std::env::split_paths).into_iter().flatten();
    let dirs = std::iter::once(dir.to_path_buf()).chain(rest.filter(|p| p != dir));
    std::env::join_paths(dirs).ok()
}
