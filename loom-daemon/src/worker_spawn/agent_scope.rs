//! Per-launch `systemd-run --user --scope` wrapper for the native harnesses
//! (issue #16272, parent #16270).
//!
//! `spawn-claude.sh` has run `claude` in a transient scope of its own since
//! #5111/#6129 — `loom-agents.slice`, `loom-agent-<pid>-<rand>.scope`, with
//! `MemoryMax` from #11094 and `OOMPolicy=continue` from #11076 — so a run
//! that outgrows its memory dies inside its own cgroup. A native harness
//! (OpenCode, Pi, Kimi) is exec'd straight from [`super`], never through a
//! shell launcher, so it ran in the launcher's own cgroup —
//! `app.slice/loom-daemon.service` on a systemd host — and an OpenCode OOM
//! took the daemon down with it (#16270).
//!
//! This is the shell helper's counterpart
//! (`defaults/scripts/lib/agent-scope.sh`, which `spawn-codex.sh` and
//! `spawn-generic.sh` use): the same properties, the same unit naming, the
//! same probe and fallbacks, so every agent scope on a host looks alike to an
//! operator, to `loom-daemon-quiesce.sh`, and to the peak sampler
//! (`crate::ram_peaks`), which finds scopes by that naming and skips the
//! probe units by theirs.
//!
//! `systemd-run --scope` execs its command in place — same pid, process
//! group and parent — so wrapping the harness changes nothing about
//! `LOOM_AGENT_SESSION_PID` (the pid the lease watches), the egress-proxy
//! launcher that stays alive as the harness's parent, or process-group
//! teardown.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use super::nonempty_env;

/// The slice every agent scope lives under, as `spawn-claude.sh` names it.
const AGENTS_SLICE: &str = crate::ram_peaks::AGENTS_SLICE;

const NO_MANAGER: &str = "spawn-worker: no scope — no reachable systemd --user manager on this host; the harness is not memory-contained (issue #16272)";

/// The wrap decided for one launch.
#[derive(Debug)]
pub(crate) struct Scope {
    /// `systemd-run … --`, to put ahead of the harness binary; `None` when
    /// the launch runs unscoped.
    prefix: Option<Vec<OsString>>,
    /// One line for the spawn log naming the decision and its reason, so an
    /// uncontained launch is never silent. `None` when there is nothing to
    /// say.
    decision: Option<String>,
}

impl Scope {
    /// Decide this launch's scope: the `MemoryMax` policy for `root`, and
    /// what this host will actually run.
    pub(crate) fn resolve(root: &Path) -> Scope {
        Scope::resolve_with(
            root,
            nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some(),
            nonempty_env("LOOM_AGENT_SCOPE").is_some_and(|v| v == "0"),
            user_manager_reachable,
        )
    }

    /// [`Scope::resolve`] with its two environment flags and the host probe
    /// passed in, so every decision short of a real `systemd-run` is
    /// testable without one.
    fn resolve_with(
        root: &Path,
        containerized: bool,
        disabled: bool,
        user_manager_reachable: impl FnOnce() -> bool,
    ) -> Scope {
        // The in-container copy of a contained launch: the container is the
        // boundary and already carries its own memory limit
        // (`super::containment`). The dispatch markers already say it is
        // contained, so there is nothing to add.
        if containerized {
            return Scope::unscoped(None);
        }
        if disabled {
            return Scope::unscoped(Some(
                "spawn-worker: agent scope disabled (LOOM_AGENT_SCOPE=0, issue #16272)".to_string(),
            ));
        }
        if !user_manager_reachable() {
            return Scope::unscoped(Some(NO_MANAGER.to_string()));
        }
        scope_on_host(root)
    }

    /// The argv to put ahead of the harness binary, if this launch is scoped.
    pub(crate) fn prefix(&self) -> Option<&[OsString]> {
        self.prefix.as_deref()
    }

    /// The spawn-log line describing the decision, if there is one.
    pub(crate) fn decision(&self) -> Option<&str> {
        self.decision.as_deref()
    }

    fn unscoped(decision: Option<String>) -> Scope {
        Scope {
            prefix: None,
            decision,
        }
    }
}

/// Build the harness's [`Command`]: `prefix` (which ends in `--`) ahead of
/// `bin`, or `bin` alone when the launch is unscoped. Everything the caller
/// sets afterwards — env, cwd, the prompt on stdin — is systemd-run's own and
/// reaches the harness unchanged, because `--scope` execs in place.
///
/// A `bin` that does not resolve is left unwrapped too: `systemd-run` would
/// report its own exit 1 for the missing executable, hiding the 127 the
/// launcher's exec failure maps to (a scope has nothing to contain when
/// nothing launches).
pub(crate) fn command_for(prefix: Option<&[OsString]>, bin: &Path) -> Command {
    let Some([runner, rest @ ..]) = prefix.filter(|_| resolves(bin)) else {
        return Command::new(bin);
    };
    let mut command = Command::new(runner);
    command.args(rest).arg(bin);
    command
}

/// Whether `bin` names an existing file: a path as given, a bare name by
/// searching `PATH` as `exec` would.
fn resolves(bin: &Path) -> bool {
    if bin.components().count() > 1 || bin.is_absolute() {
        return bin.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(bin).is_file()))
}

/// A host with a user manager: resolve the policy, then probe what systemd
/// accepts, before trusting the harness to it.
fn scope_on_host(root: &Path) -> Scope {
    let decision = crate::cli::ram_scope_limit::decide(root, true);
    // The policy's own account already names the limit and its source
    // (`MemoryMax=4096M (auto: …)` / `no MemoryMax (…)`); it is reused
    // verbatim rather than paraphrased, so the spawn log says the same thing
    // `loom-daemon ram-scope-limit` would.
    let (props, memory) = match decision.limit_mb {
        // Refused on the throwaway scope (memory controller not delegated?):
        // unlimited, exactly as before #11094, and said out loud.
        Some(_) if decision.probe_rejected => (
            props(None),
            format!(
                "{} — rejected by a systemd probe (memory controller not delegated?), so the \
                 scope runs without a memory limit (#11094)",
                decision.description
            ),
        ),
        Some(mb) => (props(Some(mb)), decision.description.clone()),
        None => (props(None), decision.description),
    };
    let unit = unit_name(
        std::env::var_os("LOOM_AGENT_SCOPE_UNIT").as_deref(),
        std::process::id(),
        &suffix(),
    );
    let unit_flag = format!("--unit={unit}");
    let slice_flag = format!("--slice={AGENTS_SLICE}");
    let named_head = ["--user", "--scope", "--quiet", &unit_flag, &slice_flag];
    // THREE-WAY outcome, not two (issue #6129): naming is an ergonomics
    // layer over the functional containment, so a host that rejects
    // `--unit=`/`--slice=` is re-probed with the unnamed form before giving
    // up — scope kept, enumeration degraded.
    let named_err = match probe(&systemd_run(&named_head, &props, Some("true"))) {
        Ok(()) => {
            return Scope {
                prefix: Some(systemd_run(&named_head, &props, None)),
                decision: Some(format!(
                    "spawn-worker: scope unit={unit} slice={AGENTS_SLICE} {memory} (issue #16272)"
                )),
            }
        }
        Err(error) => error,
    };
    let unnamed_head = ["--user", "--scope", "--quiet"];
    match probe(&systemd_run(&unnamed_head, &props, Some("true"))) {
        Ok(()) => Scope {
            prefix: Some(systemd_run(&unnamed_head, &props, None)),
            decision: Some(format!(
                "spawn-worker: scope UNNAMED — this host rejected --unit=/--slice= ({named_err}); \
                 scope enumeration unavailable, use loom-daemon-quiesce.sh's process scan to \
                 drain (#6129); {memory} (issue #16272)"
            )),
        },
        Err(error) => Scope::unscoped(Some(format!(
            "spawn-worker: no scope — systemd-run --user --scope probe failed ({error}); \
             the harness is not memory-contained (issue #16272)"
        ))),
    }
}

/// The scope's unit name: the one the environment names (the daemon's
/// roll/resume re-enters the session's existing scope), else
/// `loom-agent-<pid>-<suffix>.scope` — unique per spawn, always under the
/// greppable `loom-agent-` prefix (issue #6129). The pid is the launcher's
/// own, which `--scope` hands to the harness.
fn unit_name(env: Option<&OsStr>, pid: u32, suffix: &str) -> String {
    match env.filter(|named| !named.is_empty()) {
        Some(named) => named.to_string_lossy().into_owned(),
        None => format!("loom-agent-{pid}-{suffix}.scope"),
    }
}

/// Distinguishes two launches whose pid was reused within a tick.
fn suffix() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
        .to_string()
}

/// The shared properties, in the order `lib/agent-scope.sh` emits them.
fn props(memory_max_mb: Option<u64>) -> Vec<String> {
    let mut props = vec!["-p".to_string(), "OOMPolicy=continue".to_string()];
    if let Some(mb) = memory_max_mb {
        props.extend(["-p".to_string(), format!("MemoryMax={mb}M")]);
    }
    props
}

/// One `systemd-run` invocation: `head`, the properties, then `--` and
/// either `command` (a probe's `true`) or nothing — the real wrap ends at
/// `--`, where the harness binary takes over.
fn systemd_run(head: &[&str], props: &[String], command: Option<&str>) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec!["systemd-run".into()];
    argv.extend(head.iter().map(OsString::from));
    argv.extend(props.iter().map(OsString::from));
    argv.push("--".into());
    if let Some(command) = command {
        argv.push(command.into());
    }
    argv
}

/// Run a throwaway scope (`… -- true`): a real scope create + teardown, so a
/// host that rejects the properties is detected here rather than by a failing
/// `systemd-run` in place of the harness. `Err` carries the first line of its
/// stderr — or why it could not run — for the spawn log.
fn probe(argv: &[OsString]) -> Result<(), String> {
    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match output {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err("systemd-run not found on PATH".to_string())
        }
        Err(error) => Err(error.to_string()),
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(std::str::from_utf8(&output.stderr)
            .ok()
            .and_then(|stderr| stderr.lines().next())
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map_or_else(|| format!("exit status {}", output.status), str::to_string)),
    }
}

/// Whether `systemd-run --user` has a manager to talk to — the shell
/// helper's `is_linux_systemd` (`lib/systemd-user.sh`). A user manager runs
/// only while the user has a session or lingers; without one every probe
/// would fail the same way three times over.
#[cfg(target_os = "linux")]
fn user_manager_reachable() -> bool {
    if std::env::var_os("XDG_RUNTIME_DIR").is_none_or(|dir| dir.is_empty()) {
        return false;
    }
    match Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .stderr(Stdio::null())
        .output()
    {
        // It exits non-zero when "degraded", but the manager is reachable
        // then: key on the reported state, not the exit code. Only "offline"
        // (or no answer at all) means there is no bus to talk to.
        Ok(output) => !matches!(String::from_utf8_lossy(&output.stdout).trim(), "offline" | ""),
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn user_manager_reachable() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings<I>(argv: I) -> Vec<String>
    where
        I: IntoIterator,
        I::Item: AsRef<OsStr>,
    {
        argv.into_iter()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn unit_name_is_the_one_the_environment_names() {
        let named = OsStr::new("loom-agent-step-builder-7.scope");
        assert_eq!(unit_name(Some(named), 42, "1"), "loom-agent-step-builder-7.scope");
        // An empty value names nothing: the daemon unsets rather than clears, but a launch must never ask systemd for a unit called "".
        assert_eq!(unit_name(Some(OsStr::new("")), 42, "1"), "loom-agent-42-1.scope");
    }

    #[test]
    fn unit_name_is_unique_per_spawn_under_the_greppable_prefix() {
        let a = unit_name(None, 42, "1");
        assert_eq!(a, "loom-agent-42-1.scope");
        assert!(a.starts_with("loom-agent-") && a.ends_with(".scope"));
        assert_ne!(unit_name(None, 42, "2"), a, "a reused pid gets a new unit");
        // `ram_peaks::list_agent_scopes` keeps `loom-agent-*.scope` and drops `loom-agent-probe-*`: a real unit must never look like a probe.
        assert!(!a.starts_with("loom-agent-probe-"));
    }

    #[test]
    fn props_keep_oom_policy_and_add_memory_only_when_sized() {
        assert_eq!(props(None), ["-p", "OOMPolicy=continue"]);
        assert_eq!(props(Some(4096)), ["-p", "OOMPolicy=continue", "-p", "MemoryMax=4096M"]);
    }

    #[test]
    fn real_wrap_ends_where_the_harness_takes_over() {
        let props = props(Some(4096));
        let named = systemd_run(&["--user", "--scope", "--quiet", "--unit=u"], &props, None);
        assert_eq!(
            strings(&named),
            [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--unit=u",
                "-p",
                "OOMPolicy=continue",
                "-p",
                "MemoryMax=4096M",
                "--"
            ]
        );
        let probe = systemd_run(&["--user", "--scope", "--quiet"], &props, Some("true"));
        assert_eq!(strings(&probe).pop(), Some("true".into()));
        assert_eq!(probe[probe.len() - 2].to_string_lossy(), "--");
    }

    #[test]
    fn a_missing_bin_is_never_wrapped() {
        let prefix = systemd_run(&["--user", "--scope", "--unit=u"], &props(None), None);
        let missing = command_for(Some(&prefix), Path::new("/nonexistent/loom-missing-bin"));
        assert_eq!(missing.get_program(), "/nonexistent/loom-missing-bin");
        assert_eq!(missing.get_args().count(), 0);
        let bare = command_for(Some(&prefix), Path::new("loom-no-such-harness-bin"));
        assert_eq!(bare.get_program(), "loom-no-such-harness-bin");
    }

    #[test]
    fn command_for_prefixes_the_bin_or_stands_it_alone() {
        let plain = command_for(None, Path::new("opencode"));
        assert_eq!(plain.get_program(), "opencode");
        assert_eq!(plain.get_args().count(), 0);

        let prefix = systemd_run(&["--user", "--scope", "--unit=u"], &props(None), None);
        let exe = std::env::current_exe().unwrap();
        let wrapped = command_for(Some(&prefix), &exe);
        assert_eq!(wrapped.get_program(), "systemd-run");
        assert_eq!(
            strings(wrapped.get_args()),
            [
                "--user",
                "--scope",
                "--unit=u",
                "-p",
                "OOMPolicy=continue",
                "--",
                exe.to_str().unwrap()
            ]
        );
    }

    #[test]
    fn a_contained_launch_is_not_wrapped_and_says_nothing() {
        let scope = Scope::resolve_with(Path::new("/ws"), true, false, || true);
        assert!(scope.prefix().is_none());
        assert_eq!(scope.decision(), None, "the dispatch markers already say it is contained");
    }

    #[test]
    fn the_off_switch_unscopes_with_a_line() {
        let scope = Scope::resolve_with(Path::new("/ws"), false, true, || true);
        assert!(scope.prefix().is_none());
        let decision = scope.decision().expect("a disabled scope says so");
        assert!(decision.contains("LOOM_AGENT_SCOPE=0"), "{decision}");
    }

    #[test]
    fn no_user_manager_unscopes_with_a_line() {
        let scope = Scope::resolve_with(Path::new("/ws"), false, false, || false);
        assert!(scope.prefix().is_none());
        let decision = scope
            .decision()
            .expect("an uncontained launch is never silent");
        assert!(decision.contains("no reachable systemd --user manager"), "{decision}");
        assert!(decision.contains("not memory-contained"), "{decision}");
    }
}
