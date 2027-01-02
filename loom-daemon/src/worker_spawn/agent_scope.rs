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
//! `spawn-generic.sh` use): `OOMPolicy=continue` and `MemoryMax` (the shell
//! helper additionally probes `MemorySwapMax=0` and raises `oom_score_adj`
//! per #16271), the same unit naming, the same probe and fallbacks, so every
//! agent scope on a host looks alike to an operator, to
//! `loom-daemon-quiesce.sh`, and to the peak sampler (`crate::ram_peaks`),
//! which finds scopes by that naming and skips the probe units by theirs.
//!
//! `systemd-run --scope` execs its command in place — same pid, process
//! group and parent — so wrapping the harness changes nothing about
//! `LOOM_AGENT_SESSION_PID` (the pid the lease watches), the egress-proxy
//! launcher that stays alive as the harness's parent, or process-group
//! teardown. Nor does the scope own the step's process boundary: on Linux
//! that is the launcher itself, the harness's subreaper parent
//! ([`super::step_supervisor`], #17984), which the scope wrap leaves in
//! place.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use super::nonempty_env;

/// The slice every agent scope lives under, as `spawn-claude.sh` names it.
const AGENTS_SLICE: &str = crate::ram_peaks::AGENTS_SLICE;

const LITERAL_ARGV: &str = "--expand-environment=no";

const NO_RUNNER: &str = "spawn-worker: no scope — systemd-run --user is unavailable on this host; the harness is not memory-contained (issue #16272)";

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
    pub(crate) fn resolve(root: &Path, bin: &Path) -> Scope {
        // Let the normal exec report ENOENT or EACCES. systemd-run turns
        // either lookup failure into its own exit 1 before the CLI starts.
        if !resolves_executable(bin) {
            return Scope::unscoped(None);
        }
        let containerized = nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some();
        let disabled = nonempty_env("LOOM_AGENT_SCOPE").is_some_and(|v| v == "0");
        Scope::resolve_with(
            root,
            containerized,
            disabled,
            !containerized && !disabled && inside_agent_scope(),
            || cfg!(target_os = "linux") && resolves_executable(Path::new("systemd-run")),
        )
    }

    /// [`Scope::resolve`] with its two environment flags and the runner
    /// availability check passed in for tests.
    fn resolve_with(
        root: &Path,
        containerized: bool,
        disabled: bool,
        nested: bool,
        runner_available: impl FnOnce() -> bool,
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
        // Already inside a Loom agent scope: a sibling scope would escape the
        // parent's CPUQuota/RuntimeMaxSec/MemoryMax, so stay in the parent's.
        if nested {
            return Scope::unscoped(Some(
                "spawn-worker: already inside a Loom agent scope; staying in it so the parent's budget covers this launch (issue #16272)".to_string(),
            ));
        }
        if !runner_available() {
            return Scope::unscoped(Some(NO_RUNNER.to_string()));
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

    /// Put the scope prefix ahead of the harness binary. The env, cwd, and
    /// prompt stdin set on this command reach the harness through the
    /// runner's in-place exec.
    pub(crate) fn command(&self, bin: &Path) -> Command {
        let Some([runner, rest @ ..]) = self.prefix() else {
            return Command::new(bin);
        };
        let mut command = Command::new(runner);
        // `env` execs with execvp semantics (falls through a stale entry
        // point, 126/127 keep their meaning); systemd-run's own lookup would
        // report exit 1. It execs in place, so pid and status are unchanged.
        command.args(rest).arg("env").arg("--").arg(bin);
        command
    }

    /// A command for a short helper invocation of the harness (e.g. its
    /// version check), contained by the same scope as the launch.
    ///
    /// It gets its own throwaway unit name (`loom-agent-probe-…`, skipped by
    /// `crate::ram_peaks`) with the same properties, so it can neither collide
    /// with the real launch's unit nor escape its `MemoryMax`.
    pub(crate) fn probe_runner(&self) -> Option<Command> {
        let (runner, rest) = self.prefix()?.split_first()?;
        let mut command = Command::new(runner);
        for arg in rest {
            if arg.to_str().is_some_and(|a| a.starts_with("--unit=")) {
                let unit = probe_unit_name(std::process::id(), &suffix());
                command.arg(format!("--unit={unit}"));
            } else {
                command.arg(arg);
            }
        }
        Some(command)
    }

    fn unscoped(decision: Option<String>) -> Scope {
        Scope {
            prefix: None,
            decision,
        }
    }
}

/// Check the process's actual cgroup ancestry. Named units predate the fixed
/// description; an unnamed (or explicitly renamed) scope is identified by the
/// same description quiesce uses. A delegated sub-cgroup still inherits the
/// parent scope's budget.
fn cgroup_is_agent_scope(cgroup: &str, is_loom_description: impl Fn(&str) -> bool) -> bool {
    cgroup
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .flat_map(|path| path.rsplit('/'))
        .filter(|unit| unit.ends_with(".scope"))
        .any(|unit| unit.starts_with("loom-agent-") || is_loom_description(unit))
}

fn inside_agent_scope() -> bool {
    // Same test seam as the shell launcher: fixtures cannot move the test
    // process into a real systemd cgroup.
    let path = std::env::var_os("LOOM_AGENT_SCOPE_CGROUP_FILE")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/proc/self/cgroup".into());
    std::fs::read_to_string(path).is_ok_and(|cgroup| {
        cgroup_is_agent_scope(&cgroup, |unit| {
            crate::cmd_out::run(
                "systemctl",
                &["--user", "show", "--property=Description", "--", unit],
                Path::new("."),
                std::time::Duration::from_secs(5),
            )
            .ok_stdout_trimmed()
            .is_some_and(|description| description == "Description=Loom agent")
        })
    })
}

/// Check the given path, or search PATH for a bare name as exec would.
fn resolves_executable(bin: &Path) -> bool {
    let executable = |candidate: &Path| {
        if !crate::fs_util::is_executable(candidate) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{accessat, Access, AtFlags, CWD};
            accessat(CWD, candidate, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    };
    if bin.file_name() != Some(bin.as_os_str()) {
        return executable(bin);
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| executable(&dir.join(bin))))
}

/// Resolve the policy, then ask systemd-run to create a throwaway scope.
/// This checks both manager connectivity and support for the launch properties.
fn scope_on_host(root: &Path) -> Scope {
    let decision = crate::cli::ram_scope_limit::decide(root, true);
    // The policy's own account already names the limit and its source
    // (`MemoryMax=4096M (auto: …)` / `no MemoryMax (…)`); it is reused
    // verbatim rather than paraphrased, so the spawn log says the same thing
    // `loom-daemon ram-scope-limit` would.
    let (mut scope_args, memory) = match decision.limit_mb {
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
    // v258 expands environment references in scope argv by default. Check the
    // runner's parser without creating a scope; pre-v254 runners lack the flag.
    let option_probe = [
        "systemd-run".into(),
        LITERAL_ARGV.into(),
        "--version".into(),
    ];
    if probe(&option_probe).is_ok() {
        scope_args.push(LITERAL_ARGV.into());
    }
    let pid = std::process::id();
    let unit = unit_name(std::env::var_os("LOOM_AGENT_SCOPE_UNIT").as_deref(), pid, &suffix());
    let probe_unit = probe_unit_name(pid, &suffix());
    probe_scope(&scope_args, &memory, &unit, &probe_unit, probe)
}

/// Probe what systemd accepts on this host and build the final wrap.
///
/// The named probe uses `probe_unit` (`loom-agent-probe-...`), NEVER the real
/// launch `unit`: reusing `unit` races systemd's teardown of the throwaway
/// scope so the real launch can fail with "Unit … was already loaded", and
/// briefly exposes the probe under a real unit name that `crate::ram_peaks`
/// would sample instead of skipping.
fn probe_scope(
    props: &[String],
    memory: &str,
    unit: &str,
    probe_unit: &str,
    mut run_probe: impl FnMut(&[OsString]) -> Result<(), String>,
) -> Scope {
    // THREE-WAY outcome, not two (issue #6129): naming is an ergonomics
    // layer over the functional containment, so a host that rejects
    // `--unit=`/`--slice=` is re-probed with the unnamed form before giving
    // up. Quiesce finds unnamed scopes by their fixed description.
    let named_err = match run_probe(&systemd_run(Some(probe_unit), props, Some("true"))) {
        Ok(()) => {
            return Scope {
                prefix: Some(systemd_run(Some(unit), props, None)),
                decision: Some(format!(
                    "spawn-worker: scope unit={unit} slice={AGENTS_SLICE} {memory} (issue #16272)"
                )),
            }
        }
        Err(error) => error,
    };
    match run_probe(&systemd_run(None, props, Some("true"))) {
        Ok(()) => Scope {
            prefix: Some(systemd_run(None, props, None)),
            decision: Some(format!(
                "spawn-worker: scope UNNAMED — this host rejected --unit=/--slice= ({named_err}); \
                 loom-daemon-quiesce.sh finds this scope by its 'Loom agent' description. \
                 {memory} (issue #16272)"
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

/// Throwaway unit name for the scope probe: uses `loom-agent-probe-` so
/// `crate::ram_peaks` skips it and it never collides with the real unit.
fn probe_unit_name(pid: u32, suffix: &str) -> String {
    format!("loom-agent-probe-{pid}-{suffix}.scope")
}

/// Distinguishes two launches whose pid was reused within a tick.
fn suffix() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
        .to_string()
}

/// The core properties (`OOMPolicy=continue` and optional `MemoryMax`), in
/// the order `lib/agent-scope.sh` emits them.
fn props(memory_max_mb: Option<u64>) -> Vec<String> {
    let mut props = vec!["-p".to_string(), "OOMPolicy=continue".to_string()];
    if let Some(mb) = memory_max_mb {
        props.extend(["-p".to_string(), format!("MemoryMax={mb}M")]);
    }
    props
}

/// The probe runs `true`. The launch prefix ends at `--` for the harness.
fn systemd_run(unit: Option<&str>, props: &[String], command: Option<&str>) -> Vec<OsString> {
    // Quiesce matches this description exactly. The default can expose the prompt in the harness argv.
    let mut argv = vec![
        "systemd-run".into(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--description=Loom agent".into(),
    ];
    if let Some(unit) = unit {
        argv.push(format!("--unit={unit}").into());
        argv.push(format!("--slice={AGENTS_SLICE}").into());
    }
    argv.extend(props.iter().map(OsString::from));
    argv.push("--".into());
    if let Some(command) = command {
        argv.push(command.into());
    }
    argv
}

/// Run a systemd-run capability probe. Preserve its first stderr line on failure.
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
        let named = systemd_run(Some("u"), &props, None);
        assert_eq!(
            strings(&named),
            [
                "systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--description=Loom agent",
                "--unit=u",
                "--slice=loom-agents.slice",
                "-p",
                "OOMPolicy=continue",
                "-p",
                "MemoryMax=4096M",
                "--"
            ]
        );
        let probe = systemd_run(None, &props, Some("true"));
        assert_eq!(strings(&probe).pop(), Some("true".into()));
        assert_eq!(probe[probe.len() - 2].to_string_lossy(), "--");
    }

    #[test]
    fn a_missing_bin_is_never_wrapped() {
        let workspace = tempfile::tempdir().unwrap();
        let missing = workspace.path().join("missing-harness");
        for bin in [missing.as_path(), Path::new("loom-no-such-harness-bin")] {
            let scope = Scope::resolve(workspace.path(), bin);
            assert!(scope.prefix().is_none());
            assert!(scope.decision().is_none());
            assert_eq!(scope.command(bin).get_program(), bin.as_os_str());
        }
    }

    #[test]
    fn scope_command_prefixes_the_bin_or_stands_it_alone() {
        let plain = Scope::unscoped(None).command(Path::new("opencode"));
        assert_eq!(plain.get_program(), "opencode");
        assert_eq!(plain.get_args().count(), 0);

        let scope = Scope {
            prefix: Some(systemd_run(Some("u"), &props(None), None)),
            decision: None,
        };
        let exe = std::env::current_exe().unwrap();
        let wrapped = scope.command(&exe);
        assert_eq!(wrapped.get_program(), "systemd-run");
        assert_eq!(
            strings(wrapped.get_args()),
            [
                "--user",
                "--scope",
                "--quiet",
                "--description=Loom agent",
                "--unit=u",
                "--slice=loom-agents.slice",
                "-p",
                "OOMPolicy=continue",
                "--",
                "env",
                "--",
                exe.to_str().unwrap()
            ]
        );

        // The version check shares the scope's properties under its own throwaway unit.
        let probe = scope.probe_runner().unwrap();
        let args = strings(probe.get_args());
        assert!(args.iter().any(|a| a == "OOMPolicy=continue"));
        assert!(args
            .iter()
            .any(|a| a.starts_with("--unit=loom-agent-probe-")));
        assert!(!args.iter().any(|a| a == "--unit=u"));
        assert_eq!(args.last().unwrap(), "--");
        assert!(Scope::unscoped(None).probe_runner().is_none());
    }

    #[test]
    fn a_contained_launch_is_not_wrapped_and_says_nothing() {
        let scope = Scope::resolve_with(Path::new("/ws"), true, false, false, || true);
        assert!(scope.prefix().is_none());
        assert_eq!(scope.decision(), None, "the dispatch markers already say it is contained");
    }

    #[test]
    fn a_nested_launch_stays_in_the_parent_scope() {
        let scope = Scope::resolve_with(Path::new("/ws"), false, false, true, || true);
        assert!(scope.prefix().is_none(), "no sibling scope");
        assert!(scope
            .decision()
            .expect("says so")
            .contains("already inside"));
        assert!(cgroup_is_agent_scope(
            "0::/loom.slice/loom-agents.slice/loom-agent-12-34.scope/subgroup\n",
            |_| false,
        ));
        assert!(
            cgroup_is_agent_scope("0::/app.slice/run-123.scope\n", |unit| unit == "run-123.scope",)
        );
        assert!(!cgroup_is_agent_scope("0::/app.slice/run-123.scope\n", |_| false));
        assert!(!cgroup_is_agent_scope("0::/app.slice/loom-daemon.service\n", |_| false));
    }

    #[test]
    fn the_off_switch_unscopes_with_a_line() {
        let scope = Scope::resolve_with(Path::new("/ws"), false, true, false, || true);
        assert!(scope.prefix().is_none());
        let decision = scope.decision().expect("a disabled scope says so");
        assert!(decision.contains("LOOM_AGENT_SCOPE=0"), "{decision}");
    }

    #[test]
    fn probe_unit_name_uses_probe_prefix_and_never_collides_with_real_unit() {
        let real = unit_name(None, 42, "1");
        let probe = probe_unit_name(42, "1");
        assert_eq!(probe, "loom-agent-probe-42-1.scope");
        assert!(probe.starts_with("loom-agent-probe-") && probe.ends_with(".scope"));
        assert_ne!(probe, real, "probe must never share the real launch unit name");
    }

    #[test]
    fn named_probe_uses_probe_unit_while_real_wrap_uses_launch_unit() {
        let props = props(Some(4096));
        let real_unit = unit_name(Some(OsStr::new("loom-agent-step-builder-7.scope")), 42, "1");
        let probe_unit = probe_unit_name(42, "2");
        let mut probed: Vec<Vec<String>> = Vec::new();
        let scope = probe_scope(&props, "MemoryMax=4096M", &real_unit, &probe_unit, |argv| {
            probed.push(strings(argv));
            Ok(())
        });

        assert_eq!(probed.len(), 1, "a passing named probe does not run the unnamed fallback");
        assert!(
            probed[0]
                .iter()
                .any(|a| a == "--unit=loom-agent-probe-42-2.scope"),
            "probe must carry the loom-agent-probe- unit name: {:?}",
            probed[0]
        );
        assert!(
            !probed[0].iter().any(|a| a.contains(&real_unit)),
            "probe must never reuse the real launch unit name: {:?}",
            probed[0]
        );
        assert_eq!(probed[0].last().map(String::as_str), Some("true"));

        let prefix = strings(scope.prefix().expect("named probe succeeded"));
        assert!(
            prefix
                .iter()
                .any(|a| a == "--unit=loom-agent-step-builder-7.scope"),
            "real wrap must use the launch unit: {prefix:?}"
        );
        assert!(
            !prefix.iter().any(|a| a.contains("loom-agent-probe-")),
            "real wrap must never carry the probe prefix: {prefix:?}"
        );
        assert!(prefix.iter().any(|a| a == "--slice=loom-agents.slice"));
        assert_eq!(prefix.last().map(String::as_str), Some("--"));
    }

    #[test]
    fn probe_scope_falls_back_to_unnamed_then_unscoped() {
        let props = props(Some(4096));
        let mut calls = 0usize;
        let unnamed = probe_scope(
            &props,
            "MemoryMax=4096M",
            "loom-agent-42-1.scope",
            "loom-agent-probe-42-2.scope",
            |argv| {
                calls += 1;
                let argv = strings(argv);
                if argv.iter().any(|a| a.starts_with("--unit=")) {
                    Err("named unit rejected".to_string())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(calls, 2);
        let prefix = strings(unnamed.prefix().expect("unnamed fallback succeeded"));
        assert!(!prefix
            .iter()
            .any(|a| a.starts_with("--unit=") || a.starts_with("--slice=")));
        assert!(unnamed.decision().unwrap().contains("UNNAMED"));

        let unscoped = probe_scope(
            &props,
            "MemoryMax=4096M",
            "loom-agent-42-1.scope",
            "loom-agent-probe-42-2.scope",
            |_| Err("dbus unavailable".to_string()),
        );
        assert!(unscoped.prefix().is_none());
        assert!(unscoped.decision().unwrap().contains("probe failed"));
    }

    #[test]
    fn no_scope_runner_unscopes_with_a_line() {
        let scope = Scope::resolve_with(Path::new("/ws"), false, false, false, || false);
        assert!(scope.prefix().is_none());
        let decision = scope
            .decision()
            .expect("an uncontained launch is never silent");
        assert!(decision.contains("systemd-run --user is unavailable"), "{decision}");
        assert!(decision.contains("not memory-contained"), "{decision}");
    }
}
