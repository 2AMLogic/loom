//! Route an OpenCode launch into a registered per-seat session container
//! (issue #14370), through the existing `spawn-worker.sh` seam.
//!
//! The Claude seat is chosen by the token pool's selector (`spawn-claude.sh`);
//! an OpenCode launch has no OAuth account to select, so the dispatcher names
//! the seat with the identity pair the Codex path already uses:
//! `LOOM_ACCOUNT_PROVIDER=opencode` + `LOOM_ACCOUNT_NAME=<seat>`. A launch
//! that names a registered seat `exec`s `loom-daemon session-exec
//! opencode-seat`, which supervises the `docker exec` and re-runs
//! `spawn-worker.sh` inside the seat; the in-container copy re-runs this whole
//! preflight with the recursion sentinel set, so it routes to
//! [`Route::Unseated`] and runs the harness.
//!
//! The route is decided after admission and profile selection (so a
//! misconfigured launch still fails fast on the host) and before both the
//! per-sweep ephemeral containment and prompt expansion — those must happen
//! inside the seat, against the seat's own directories.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use super::{profiles::Selection, LaunchError, LaunchStage};
use crate::tokens_pool::opencode_seat as seat;

/// Where an OpenCode launch runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// The host or per-sweep ephemeral path, exactly as before.
    Unseated,
    /// The registered seat `name`.
    Seat(String),
}

/// Decide the route for `runtime` from the launching environment.
///
/// `env` reads a variable (`None` when unset or blank); `seat_root` is the
/// machine-level seat-state root (`None` when seats are disabled); `is_seat`
/// says whether a name has been registered. All three are injected so the
/// decision is testable without touching the process environment.
///
/// Fail-closed: a launch that names a seat which is not registered, names no
/// seat at all, or runs where seats are disabled refuses (`78`) rather than
/// falling back to the host — the operator asked for a seat, and a silent
/// host run is the one outcome they did not ask for (the Claude seat's rule,
/// #14371). Inside a container (the re-exec'd copy, or the ephemeral shape)
/// the route is always [`Route::Unseated`]: the recursion sentinel says this
/// process is already contained.
///
/// # Errors
/// `LOOM_ACCOUNT_PROVIDER` names OpenCode but the launch cannot take a seat.
pub(crate) fn resolve(
    runtime: &str,
    env: &dyn Fn(&str) -> Option<String>,
    seat_root: Option<&Path>,
    is_seat: &dyn Fn(&str) -> bool,
) -> Result<Route, LaunchError> {
    if runtime != seat::RUNTIME {
        return Ok(Route::Unseated);
    }
    let contained = env("LOOM_SPAWN_CONTAINERIZED").is_some()
        || env(seat::ACTIVE_ENV).is_some()
        || env("LOOM_PRIVATE_LEASE_FD").is_some();
    if contained {
        return Ok(Route::Unseated);
    }
    let Some(provider) = env("LOOM_ACCOUNT_PROVIDER") else {
        return Ok(Route::Unseated);
    };
    if !provider.eq_ignore_ascii_case(seat::RUNTIME) {
        return Ok(Route::Unseated);
    }
    let refuse =
        |message: String| Err(LaunchError::config(message).with_stage(LaunchStage::Containment));
    let Some(name) = env("LOOM_ACCOUNT_NAME") else {
        return refuse(
            "LOOM_ACCOUNT_PROVIDER=opencode names a per-seat OpenCode launch but LOOM_ACCOUNT_NAME is \
             unset; set it to a registered seat (`loom-daemon accounts session start <name> \
             --provider opencode`), or unset LOOM_ACCOUNT_PROVIDER to launch on the host"
                .to_string(),
        );
    };
    if let Err(error) = seat::validate_seat_name(&name) {
        return refuse(format!("{error:#}"));
    }
    let Some(_) = seat_root else {
        return refuse(format!(
            "OpenCode seat {name:?} was named (LOOM_ACCOUNT_PROVIDER=opencode) but seats are \
             disabled: {} is set but empty",
            seat::SEAT_ROOT_ENV
        ));
    };
    if !is_seat(&name) {
        return refuse(format!(
            "OpenCode seat {name:?} is not registered; register it with `loom-daemon accounts \
             session start {name} --provider opencode` (a named seat never falls back to the host)"
        ));
    }
    Ok(Route::Seat(name))
}

/// The route for a live launch: the real environment and seat-state root.
pub(crate) fn route(runtime: &str) -> Result<Route, LaunchError> {
    resolve(runtime, &nonempty_env, seat::seat_root().as_deref(), &|name| {
        seat::seat_root().is_some_and(|root| seat::is_seat(&root, name))
    })
}

/// The seat transport drops the host trace context. Bind the host attempt
/// before logging the seat so its session lookup can see the selected store.
pub(crate) fn write_launch_log(
    log: &mut impl std::io::Write,
    name: &str,
    attempt: Option<&crate::telemetry::trace::TraceContext>,
) -> std::io::Result<()> {
    if let Some(context) = attempt {
        crate::observability::lifecycle::role_session::write_binding(log, context, None)?;
    }
    writeln!(
        log,
        "spawn-worker: opencode seat={name} (from LOOM_ACCOUNT_PROVIDER)\n\
         # LOOM_SEAT seat={name} container={} containment={}",
        seat::container_name(name),
        seat::CONTAINMENT,
    )
}

fn nonempty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// The `loom-daemon session-exec opencode-seat` argv a seated launch `exec`s.
///
/// Credential variables ride as bare `--env NAME` entries, the same names the
/// per-sweep ephemeral shape forwards by name: every declared source (profile
/// resolution re-runs inside the seat and fails closed on an unset required
/// source) plus each mapped child variable. Only a name this process carries
/// is passed, and never a value: `exec` would put a value on argv.
///
/// `daemon` is the worker executable this launch resolved, so a daemon mid-roll
/// execs its own replacement rather than an unlinked inode (#8707).
/// `carried` says whether this process holds a non-empty value for a name;
/// a name it does not carry is not passed at all.
pub(crate) fn exec_command(
    daemon: &Path,
    workspace: &Path,
    selection: &Selection,
    args: &[OsString],
    carried: &dyn Fn(&str) -> bool,
) -> Command {
    let mut command = Command::new(daemon);
    command.args(["session-exec", "opencode-seat", "--workspace"]);
    command.arg(workspace);
    let mut names: Vec<String> = selection
        .credential_sources
        .iter()
        .cloned()
        .chain(
            selection
                .credentials
                .iter()
                .flat_map(|(source, target)| [source.clone(), target.clone()]),
        )
        .filter(|name| carried(name))
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        command.arg("--env").arg(name);
    }
    // Only the original worker arguments: the transport names the
    // `spawn-worker.sh` it re-runs inside the seat itself, from this same
    // workspace, so the script path must not also travel as an argument.
    command.arg("--");
    command.args(without_log_option(args));
    command
}

/// The worker arguments minus `--log <path>` / `--log=<path>`. The host
/// launcher already points this transport's stdout/stderr at the log, so the
/// in-container `spawn-worker` must write to its inherited streams: a second
/// open of a host path inside the container would write to its private
/// filesystem (or fail outright) and starve the host's start-time telemetry.
fn without_log_option(args: &[OsString]) -> Vec<&OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--log") => {
                iter.next();
            }
            Some(text) if text.starts_with("--log=") => {}
            _ => out.push(arg),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }

    const ROOT: &str = "/seats";

    fn seated(name: &str) -> bool {
        matches!(name, "alice" | "bob")
    }

    #[test]
    fn without_the_identity_pair_nothing_changes() {
        let empty = env_of(&[]);
        assert_eq!(
            resolve("opencode", &empty, Some(Path::new(ROOT)), &seated).unwrap(),
            Route::Unseated
        );
        let other = env_of(&[
            ("LOOM_ACCOUNT_PROVIDER", "codex"),
            ("LOOM_ACCOUNT_NAME", "x"),
        ]);
        assert_eq!(
            resolve("opencode", &other, Some(Path::new(ROOT)), &seated).unwrap(),
            Route::Unseated
        );
        // The pair names an OpenCode seat only; another runtime ignores it.
        let pair = env_of(&[
            ("LOOM_ACCOUNT_PROVIDER", "opencode"),
            ("LOOM_ACCOUNT_NAME", "alice"),
        ]);
        assert_eq!(resolve("pi", &pair, Some(Path::new(ROOT)), &seated).unwrap(), Route::Unseated);
        assert_eq!(
            resolve("claude", &pair, Some(Path::new(ROOT)), &seated).unwrap(),
            Route::Unseated
        );
    }

    #[test]
    fn a_registered_seat_is_taken_case_insensitively() {
        for provider in ["opencode", "OpenCode"] {
            let pairs = [
                ("LOOM_ACCOUNT_PROVIDER", provider),
                ("LOOM_ACCOUNT_NAME", "alice"),
            ];
            let pair = env_of(&pairs);
            assert_eq!(
                resolve("opencode", &pair, Some(Path::new(ROOT)), &seated).unwrap(),
                Route::Seat("alice".into())
            );
        }
    }

    #[test]
    fn inside_a_container_the_route_is_never_a_seat() {
        for sentinel in [
            "LOOM_SPAWN_CONTAINERIZED",
            seat::ACTIVE_ENV,
            "LOOM_PRIVATE_LEASE_FD",
        ] {
            let pairs = [
                ("LOOM_ACCOUNT_PROVIDER", "opencode"),
                ("LOOM_ACCOUNT_NAME", "alice"),
                (sentinel, "1"),
            ];
            let env = env_of(&pairs);
            assert_eq!(
                resolve("opencode", &env, Some(Path::new(ROOT)), &seated).unwrap(),
                Route::Unseated,
                "{sentinel}"
            );
        }
    }

    #[test]
    fn a_named_seat_never_falls_back_to_the_host() {
        let stage = |env: &dyn Fn(&str) -> Option<String>,
                     root: Option<&Path>,
                     seated: &dyn Fn(&str) -> bool| {
            resolve("opencode", env, root, seated).unwrap_err()
        };
        let pair = env_of(&[
            ("LOOM_ACCOUNT_PROVIDER", "opencode"),
            ("LOOM_ACCOUNT_NAME", "alice"),
        ]);
        let error = stage(&pair, Some(Path::new(ROOT)), &|_| false);
        assert_eq!(error.code, 78);
        assert!(error.message.contains("is not registered"), "{}", error.message);
        assert!(error
            .message
            .contains("accounts session start alice --provider opencode"));
        let error = stage(&pair, None, &seated);
        assert_eq!(error.code, 78);
        assert!(error.message.contains("disabled"), "{}", error.message);
        let nameless = env_of(&[("LOOM_ACCOUNT_PROVIDER", "opencode")]);
        let error = stage(&nameless, Some(Path::new(ROOT)), &seated);
        assert_eq!(error.code, 78);
        assert!(error.message.contains("LOOM_ACCOUNT_NAME is unset"), "{}", error.message);
        let traversal = env_of(&[
            ("LOOM_ACCOUNT_PROVIDER", "opencode"),
            ("LOOM_ACCOUNT_NAME", "../x"),
        ]);
        let error = stage(&traversal, Some(Path::new(ROOT)), &seated);
        assert_eq!(error.code, 78);
        assert!(error.message.contains("invalid OpenCode seat name"), "{}", error.message);
        for error in [
            stage(&pair, Some(Path::new(ROOT)), &|_| false),
            stage(&nameless, Some(Path::new(ROOT)), &seated),
        ] {
            assert_eq!(error.stage, Some(LaunchStage::Containment));
        }
    }

    #[test]
    fn the_log_option_is_not_forwarded_into_the_seat() {
        let args: Vec<OsString> = [
            "-p",
            "hi",
            "--log",
            "/tmp/run.log",
            "--model",
            "m",
            "--log=/x",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let kept: Vec<_> = without_log_option(&args);
        assert_eq!(
            kept,
            ["-p", "hi", "--model", "m"]
                .map(OsString::from)
                .iter()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_exec_names_carried_credentials_by_name_only_and_reruns_spawn_worker() {
        let selection = Selection {
            provider: "zai".into(),
            model: "glm".into(),
            effort: None,
            profile: None,
            credentials: vec![("POOL_SOURCE".into(), "CHILD_KEY".into())],
            credential_sources: vec!["ZAI_API_KEY".into(), "UNSET_KEY".into()],
            provider_options: None,
            provider_definition: None,
            credential_pool: None,
            credential_proxy: None,
        };
        // Only a name this process carries is forwarded, sorted and deduped.
        let command = exec_command(
            Path::new("/bin/loom-daemon"),
            Path::new("/ws"),
            &selection,
            &[OsString::from("-p"), OsString::from("hello")],
            &|name| matches!(name, "ZAI_API_KEY" | "CHILD_KEY" | "POOL_SOURCE"),
        );
        let argv: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let split = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            argv[..split],
            [
                "session-exec",
                "opencode-seat",
                "--workspace",
                "/ws",
                "--env",
                "CHILD_KEY",
                "--env",
                "POOL_SOURCE",
                "--env",
                "ZAI_API_KEY",
            ]
        );
        assert!(!argv[..split].iter().any(|a| a.contains('=')), "a value reached argv");
        assert!(!argv[..split].contains(&"UNSET_KEY".to_string()));
        assert_eq!(
            argv[split + 1..],
            ["-p", "hello"],
            "the script path is the transport's to name, never an argument"
        );
    }
}
