//! Direction B's layout probe (#16935): the custom-role migration of
//! `resync-installed.sh` must leave the role where the floor daemon reads it.
//!
//! The subcommand and prompt probes ask whether a daemon HAS a verb. They
//! cannot see installed shell that relocates a file an older daemon READS.
//! The migration of #16396 first shipped in v0.20.93 together with the
//! daemon-side lookup of `.loom-project/roles/`, but `REQUIRES_DAEMON`
//! stayed at 0.20.92: on that daemon a resynced custom role resolved to no
//! model and to no prompt, each with the failure exit of any other refusal.
//!
//! So this runs the real migration, the tree's own `resync-installed.sh` on
//! a consumer that keeps one custom role under `.loom/roles/`, and asks the
//! floor daemon for that role before and after the move, through the two
//! lookups a dispatch makes:
//!
//! * `resolve-role-model <role> --json` answers the sidecar's
//!   `suggestedModel`, as `model` from `suggestedModel`. It exits 0 and
//!   answers `inherit` when it finds nothing, so the answer is read, never
//!   the exit status.
//! * `agent-spawn --role <role> --name <n> --worktree <absent path>` stops at
//!   worktree validation. A missing role and a missing worktree both exit 1,
//!   so the worktree's own error line is what is asserted, and a control run
//!   with a role nothing defines must stop at role validation. That is what
//!   proves role validation comes first, and with it that reaching the
//!   worktree error means the role was found.
//!
//! `agent-spawn` checks for `tmux` and `claude` on `PATH` before it validates
//! anything, so both runs see a directory of stand-ins ahead of `PATH`.
//! Nothing is ever spawned: each run fails validation first, and a stand-in
//! exits non-zero if it is ever run.
//!
//! A resync that leaves the role in place proves nothing (the floor daemon
//! reads the legacy directory too), so that is a violation as well. The
//! migration is best-effort by contract and never fails its run, so its
//! result is read from the layout, never from the exit status.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::Report;

/// The consumer's own role, named so that no release ships it.
const ROLE: &str = "compat-fixture-role";
/// A role nothing defines, for the control run.
const ABSENT_ROLE: &str = "compat-absent-role";
/// The `suggestedModel` the role's sidecar names.
const MODEL: &str = "opus";
/// The role before the migration: a prompt and a model sidecar under the
/// Loom-managed `.loom/roles/`, where a repo kept custom roles before #16396.
const LEGACY: [&str; 2] = [
    ".loom/roles/compat-fixture-role.md",
    ".loom/roles/compat-fixture-role.json",
];
/// The same two files after it.
const PROJECT: [&str; 2] = [
    ".loom-project/roles/compat-fixture-role.md",
    ".loom-project/roles/compat-fixture-role.json",
];
/// The two layouts, as a violation names them.
const BEFORE: &str = "before the migration";
const AFTER: &str = "after the migration moved the role to .loom-project/roles/";
/// The directory holding the `tmux` and `claude` stand-ins.
const STAND_IN_DIR: &str = "stand-ins";
/// What a stand-in does if it is ever run. It is never meant to be.
const STAND_IN: &str =
    "#!/bin/sh\necho \"install-compat: this stand-in must never run\" >&2\nexit 1\n";

/// Run the migration probe and record what it found.
///
/// `resync_script` is the new installed files' own
/// `scripts/resync-installed.sh` and `daemon` the floor daemon direction B
/// is proving the claim against. A claim that does not hold is a
/// [`Report::violations`] entry.
///
/// # Errors
///
/// Only an environment that cannot run the probe at all: no `git`, no `bash`,
/// or a directory that cannot be written.
pub fn check(daemon: &Path, resync_script: &Path, label: &str, report: &mut Report) -> Result<()> {
    // The script runs from inside the consumer, where a path relative to the
    // caller's directory would not resolve.
    let script = resync_script
        .canonicalize()
        .with_context(|| format!("locating {}", resync_script.display()))?;
    let daemon = anchored(daemon)?;
    let daemon = daemon.as_path();
    let consumer = Consumer::new()?;
    let before = lookups(daemon, &consumer)?;
    let sync = resync(&script, &consumer)?;
    if !moved(&consumer.root) {
        let mut said = String::from_utf8_lossy(&sync.stdout).into_owned();
        said.push_str(&String::from_utf8_lossy(&sync.stderr));
        report.violations.push(format!(
            "{label}: resync-installed.sh did not move {} to {}, so the layout it gives a consumer \
             was not probed: {}",
            LEGACY[0],
            PROJECT[0],
            detail(&sync, &said, 600)
        ));
        return Ok(());
    }
    let after = lookups(daemon, &consumer)?;
    record(label, BEFORE, &before, report);
    record(label, AFTER, &after, report);
    if before.is_clear() && after.is_clear() {
        report.notes.push(format!(
            "{label}: the custom role `{ROLE}` keeps its prompt and `{MODEL}` from \
             `suggestedModel` before and after resync-installed.sh moves it to \
             .loom-project/roles/"
        ));
    }
    Ok(())
}

/// A consumer repo, as `test-resync-migrate-project-owned.sh` group 1 builds
/// it: a trimmed `defaults/` that is a usable sync source, the same names
/// installed under `.loom/`, and the custom role added on top, untracked.
struct Consumer {
    /// Keeps the directory alive.
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// The `tmux` and `claude` stand-ins, ahead of `PATH`.
    stand_ins: PathBuf,
    home: PathBuf,
    /// What `agent-spawn` is given as `--worktree`. It never exists.
    absent_worktree: PathBuf,
}

impl Consumer {
    fn new() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("install-compat-role-")
            .tempdir()
            .context("creating the consumer fixture")?;
        let root = dir.path().join("consumer");
        let stand_ins = dir.path().join(STAND_IN_DIR);
        let home = dir.path().join("home");
        let put = |rel: &str, body: &str| -> std::io::Result<PathBuf> {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, body)?;
            Ok(path)
        };
        for (rel, body) in [
            ("README.md", "consumer\n"),
            ("defaults/.loom-hook-role-files", "hooks/guard.sh\nroles/builder.md\n"),
            ("defaults/hooks/guard.sh", "#!/bin/bash\nexit 0\n"),
            ("defaults/roles/builder.md", "shipped role\n"),
            (".loom/hooks/guard.sh", "#!/bin/bash\nexit 0\n"),
            (".loom/roles/builder.md", "shipped role\n"),
            ("package.json", "{\n  \"version\": \"9.9.9\"\n}\n"),
            (
                ".loom/install-metadata.json",
                "{\n  \"loom_version\": \"0.0.0\",\n  \"loom_commit\": \"old\",\n  \
                 \"install_date\": \"2020-01-01\",\n  \"installed_files\": []\n}\n",
            ),
        ] {
            put(rel, body)?;
        }
        for hook in ["defaults/hooks/guard.sh", ".loom/hooks/guard.sh"] {
            executable(&root.join(hook))?;
        }
        git(&root, &["init", "-q"])?;
        git(&root, &["add", "-A"])?;
        git(&root, &["commit", "-qm", "chore: install Loom v0.0.0"])?;
        put(LEGACY[0], "# custom role\n")?;
        put(LEGACY[1], &format!("{{\n  \"suggestedModel\": \"{MODEL}\"\n}}\n"))?;

        std::fs::create_dir_all(&stand_ins).context("creating the stand-in directory")?;
        std::fs::create_dir_all(&home).context("creating the scratch HOME")?;
        for name in ["tmux", "claude"] {
            let shim = stand_ins.join(name);
            std::fs::write(&shim, STAND_IN).context("writing a stand-in")?;
            executable(&shim)?;
        }
        Ok(Self {
            absent_worktree: root.join("absent-worktree"),
            _dir: dir,
            root,
            stand_ins,
            home,
        })
    }

    /// `PATH` for the lookups: the stand-ins, then this process's `PATH`.
    fn path(&self) -> Result<OsString> {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        std::env::join_paths(
            std::iter::once(self.stand_ins.clone()).chain(std::env::split_paths(&inherited)),
        )
        .context("this process's PATH cannot be joined")
    }
}

/// `daemon` as a path that still names the same file from inside the
/// consumer. One with a directory part (`./target/debug/loom-daemon`) is
/// relative to the caller and would not resolve there; a bare name is left
/// for the `PATH` lookup it asks for.
fn anchored(daemon: &Path) -> Result<PathBuf> {
    if daemon.is_absolute() || daemon.components().count() <= 1 {
        return Ok(daemon.to_path_buf());
    }
    std::path::absolute(daemon).with_context(|| format!("locating {}", daemon.display()))
}

/// What the floor daemon answered for the custom role at one layout. Each
/// field is how one lookup fell short of the claim; all `None` is the answer
/// the claim needs.
#[derive(Debug, Default, PartialEq, Eq)]
struct Lookups {
    model: Option<String>,
    prompt: Option<String>,
    control: Option<String>,
}

impl Lookups {
    fn is_clear(&self) -> bool {
        self.model.is_none() && self.prompt.is_none() && self.control.is_none()
    }
}

/// Ask `daemon` for the custom role in `consumer`: its model, its prompt, and
/// the control that makes the prompt answer mean anything.
fn lookups(daemon: &Path, consumer: &Consumer) -> Result<Lookups> {
    let model = [
        "resolve-role-model".to_string(),
        ROLE.to_string(),
        "--json".to_string(),
    ];
    let model = run(daemon, consumer, &model)?;
    let role = spawn_args(ROLE, &consumer.absent_worktree);
    let prompt = run(daemon, consumer, &role)?;
    let absent = spawn_args(ABSENT_ROLE, &consumer.absent_worktree);
    let control = run(daemon, consumer, &absent)?;
    Ok(Lookups {
        model: model_falls_short(&model),
        prompt: spawn_falls_short(&prompt, ROLE, SpawnStop::Worktree, &consumer.absent_worktree),
        control: spawn_falls_short(
            &control,
            ABSENT_ROLE,
            SpawnStop::RoleNotFound,
            &consumer.absent_worktree,
        ),
    })
}

/// `agent-spawn` as a dispatch names it: the role, a session name that is
/// only ever validated (nothing is spawned), and the worktree to run in.
fn spawn_args(role: &str, worktree: &Path) -> [String; 7] {
    [
        "agent-spawn".to_string(),
        "--role".to_string(),
        role.to_string(),
        "--name".to_string(),
        "install-compat-probe".to_string(),
        "--worktree".to_string(),
        worktree.display().to_string(),
    ]
}

/// Whether `resolve-role-model <ROLE> --json` answered `MODEL` from
/// `suggestedModel`. It exits 0 and answers `inherit` when it finds no
/// sidecar, so the answer is read and the exit status alone proves nothing.
fn model_falls_short(out: &Output) -> Option<String> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let answer = stdout
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok());
    let said = String::from_utf8_lossy(if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    });
    match answer {
        Some(v)
            if v["model"] == MODEL && v["source"] == "suggestedModel" && out.status.success() =>
        {
            None
        }
        Some(v) => Some(format!(
            "it answered model {} from {}, {}",
            scalar(&v["model"]),
            scalar(&v["source"]),
            detail(out, &said, 300)
        )),
        None => Some(format!("no JSON object answered, {}", detail(out, &said, 300))),
    }
}

/// A JSON scalar as a violation should read it: a string bare, so `inherit`
/// and `null` are spelled alike.
fn scalar(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

/// Where `agent-spawn` stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnStop {
    /// Worktree validation, which it reaches only past role validation.
    Worktree,
    /// Role validation: the named role was not found.
    RoleNotFound,
}

/// Whether `agent-spawn` stopped at `want` and failed doing so. A missing
/// role and a missing worktree both exit 1, so the error line is the only
/// thing that tells them apart.
fn spawn_falls_short(out: &Output, role: &str, want: SpawnStop, worktree: &Path) -> Option<String> {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stopped = if stderr.contains(&format!("Role not found: {role}")) {
        Some(SpawnStop::RoleNotFound)
    } else if stderr.contains(&format!("Worktree path does not exist: {}", worktree.display())) {
        Some(SpawnStop::Worktree)
    } else {
        None
    };
    let at = match stopped {
        Some(at) if at == want && !out.status.success() => return None,
        Some(SpawnStop::RoleNotFound) => "it stopped at role validation",
        Some(SpawnStop::Worktree) => "it stopped at worktree validation",
        None => "it stopped at neither validation",
    };
    Some(format!("{at}, {}", detail(out, &errors(out), 300)))
}

/// `daemon` with `args`, from the consumer, the way a dispatch from there
/// would run it: nothing inherited but `PATH`, with the stand-ins ahead of
/// it, and a scratch `HOME`.
fn run(daemon: &Path, consumer: &Consumer, args: &[String]) -> Result<Output> {
    let mut cmd = Command::new(daemon);
    cmd.args(args)
        .current_dir(&consumer.root)
        .env_clear()
        .env("PATH", consumer.path()?)
        .env("HOME", &consumer.home)
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    crate::proc_exec::output(&mut cmd).with_context(|| format!("running {}", daemon.display()))
}

/// The new installed files' own `resync-installed.sh`, run in the consumer
/// as a resync from its own `defaults/`. Nothing inherited but `PATH`: no
/// host git config (a global ignore rule would make the destination look
/// ignored), no user-scope provisioning (#10238), no `LOOM_*` of the caller.
fn resync(script: &Path, consumer: &Consumer) -> Result<Output> {
    let mut cmd = Command::new("bash");
    cmd.arg(script)
        .current_dir(&consumer.root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &consumer.home)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LOOM_RESYNC_SKIP_USER_SCOPE", "1")
        .stdin(Stdio::null());
    crate::proc_exec::output(&mut cmd).with_context(|| format!("running {}", script.display()))
}

/// Whether the migration happened: both role files under
/// `.loom-project/roles/` and neither under `.loom/roles/`.
fn moved(root: &Path) -> bool {
    PROJECT.iter().all(|f| root.join(f).is_file()) && LEGACY.iter().all(|f| !root.join(f).exists())
}

/// Turn what one layout's [`Lookups`] found into violations, each naming
/// `phase`.
fn record(label: &str, phase: &str, lookups: &Lookups, report: &mut Report) {
    if let Some(why) = &lookups.model {
        report.violations.push(format!(
            "{label}: {phase}: `resolve-role-model {ROLE} --json` did not answer `{MODEL}` from \
             `suggestedModel`: {why}"
        ));
    }
    if let Some(why) = &lookups.prompt {
        report.violations.push(format!(
            "{label}: {phase}: `agent-spawn --role {ROLE}` with an absent worktree did not stop at \
             worktree validation, so the role's prompt was not found: {why}"
        ));
    }
    if let Some(why) = &lookups.control {
        report.violations.push(format!(
            "{label}: {phase}: control: `agent-spawn --role {ABSENT_ROLE}` did not stop at role \
             validation, so reaching the worktree error proves nothing about `{ROLE}`: {why}"
        ));
    }
}

/// `exit <code>` and the last `tail` bytes of what a process said, for a
/// violation.
fn detail(out: &Output, said: &str, tail: usize) -> String {
    let code = out
        .status
        .code()
        .map_or_else(|| "signal".to_string(), |c| c.to_string());
    format!("exit {code}: {}", crate::fs_util::truncate_tail(said, tail))
}

/// The errors a daemon logged, as one line each; the tail of what it said
/// when none of it is in that shape.
fn errors(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("[ERROR]"))
        .collect();
    if lines.is_empty() {
        return crate::fs_util::truncate_tail(&stderr, 300);
    }
    lines
        .iter()
        .filter_map(|line| line.rsplit("[ERROR]").next())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("; ")
}

/// `git` in `dir`, reading no host config and with a fixed identity, so the
/// fixture is the same on every machine.
fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Loom Test")
        .env("GIT_AUTHOR_EMAIL", "loom@example.com")
        .env("GIT_COMMITTER_NAME", "Loom Test")
        .env("GIT_COMMITTER_EMAIL", "loom@example.com")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    let out = crate::proc_exec::output(&mut cmd).context("running git")?;
    anyhow::ensure!(
        out.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Make `path` executable by its owner.
fn executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::super::tests::{role_lookup_daemon, RoleReads};
    use super::*;

    /// The tree's own migration by its real path, not a copy: a change to the
    /// script is what runs here.
    const REAL_RESYNC: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/scripts/resync-installed.sh");

    fn probe(daemon: &Path, resync: &Path) -> Report {
        let mut report = Report::default();
        check(daemon, resync, "B", &mut report).unwrap();
        report
    }

    fn a_resync_that(body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        crate::exec_test_support::write_executable(&dir.path().join("resync-installed.sh"), body);
        dir
    }

    #[test]
    fn the_real_resync_moves_the_role_and_its_sidecar_to_the_project_directory() {
        let consumer = Consumer::new().unwrap();
        let out = resync(Path::new(REAL_RESYNC), &consumer).unwrap();
        assert!(
            out.status.success(),
            "resync exited {:?}: {}{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(moved(&consumer.root), "the role did not move");
    }

    /// #16935 itself: v0.20.93 shipped the migration and the lookup
    /// together, `REQUIRES_DAEMON` said 0.20.92, and a daemon of that
    /// release stopped finding the role the moment a resync had moved it.
    #[test]
    fn a_daemon_that_reads_only_loom_roles_loses_the_role_to_the_real_migration() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.92", RoleReads::LegacyOnly, false);
        let report = probe(&daemon, Path::new(REAL_RESYNC));
        assert!(report.notes.is_empty(), "{:?}", report.notes);
        assert_eq!(report.violations.len(), 2, "{:?}", report.violations);
        for violation in &report.violations {
            assert!(
                violation.starts_with(&format!("B: {AFTER}: ")),
                "only the layout after the move fails: {violation}"
            );
        }
        let (model, prompt) = (&report.violations[0], &report.violations[1]);
        assert!(
            model.contains(&format!(
                "`resolve-role-model {ROLE} --json` did not answer `{MODEL}` from \
                 `suggestedModel`: it answered model null from inherit"
            )),
            "{model}"
        );
        assert!(
            prompt.contains(&format!(
                "`agent-spawn --role {ROLE}` with an absent worktree did not stop at worktree \
                 validation, so the role's prompt was not found: it stopped at role validation"
            )),
            "{prompt}"
        );
        assert!(
            prompt.ends_with("exit 1: Role not found: compat-fixture-role"),
            "the violation names the daemon's own error line: {prompt}"
        );
    }

    /// With nothing but the stand-ins for `tmux` and `claude`, both runs
    /// reach validation: the fake refuses unless they are first on `PATH`.
    #[test]
    fn a_daemon_that_reads_both_role_directories_keeps_the_role_across_the_migration() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Both, false);
        let report = probe(&daemon, Path::new(REAL_RESYNC));
        assert!(report.violations.is_empty(), "{:?}", report.violations);
        assert_eq!(
            report.notes,
            [format!(
                "B: the custom role `{ROLE}` keeps its prompt and `{MODEL}` from `suggestedModel` \
                 before and after resync-installed.sh moves it to .loom-project/roles/"
            )]
        );
    }

    /// The script is run from inside the consumer, so a path relative to the
    /// caller, which is what `--repo-root .` gives, must be anchored first.
    /// `cargo test` runs a test from its package directory.
    #[test]
    fn a_script_path_relative_to_the_caller_is_anchored_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Both, false);
        let report = probe(&daemon, Path::new("../defaults/scripts/resync-installed.sh"));
        assert!(report.violations.is_empty(), "{:?}", report.violations);
    }

    /// The daemon runs from inside the consumer too, so a daemon path with a
    /// directory part relative to the caller must be anchored the same way.
    #[test]
    fn a_daemon_path_relative_to_the_caller_is_anchored_before_it_runs() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Both, false);
        let relative = daemon.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert!(relative.is_relative() && relative.components().count() > 1);
        let report = probe(relative, Path::new(REAL_RESYNC));
        assert!(report.violations.is_empty(), "{:?}", report.violations);
    }

    /// The floor daemon reads `.loom/roles/` too, so a role left there
    /// answers every lookup without proving anything about the move.
    #[test]
    fn a_resync_that_leaves_the_role_alone_is_a_violation_not_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Both, false);
        let idle = a_resync_that("#!/bin/sh\nexit 0\n");
        let report = probe(&daemon, &idle.path().join("resync-installed.sh"));
        assert!(report.notes.is_empty(), "{:?}", report.notes);
        assert_eq!(report.violations.len(), 1, "{:?}", report.violations);
        let violation = &report.violations[0];
        assert!(
            violation.starts_with(&format!(
                "B: resync-installed.sh did not move {} to {}, so the layout it gives a consumer \
                 was not probed: exit 0",
                LEGACY[0], PROJECT[0]
            )),
            "{violation}"
        );
    }

    #[test]
    fn a_resync_that_fails_before_the_move_names_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Both, false);
        let broken = a_resync_that("#!/bin/sh\necho 'no source tree' >&2\nexit 1\n");
        let report = probe(&daemon, &broken.path().join("resync-installed.sh"));
        assert_eq!(report.violations.len(), 1, "{:?}", report.violations);
        let violation = &report.violations[0];
        assert!(violation.contains("was not probed: exit 1: no source tree"), "{violation}");
    }

    /// An absent worktree must not be able to stand in for a found role: a
    /// daemon that checks the worktree first answers the worktree error for
    /// a role it never looked up, and only the control run can tell.
    #[test]
    fn a_daemon_that_validates_the_worktree_first_fails_the_control() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Both, true);
        let report = probe(&daemon, Path::new(REAL_RESYNC));
        assert_eq!(report.violations.len(), 2, "{:?}", report.violations);
        for violation in &report.violations {
            assert!(
                violation.contains(&format!(
                    "control: `agent-spawn --role {ABSENT_ROLE}` did not stop at role validation, \
                     so reaching the worktree error proves nothing about `{ROLE}`: it stopped at \
                     worktree validation"
                )),
                "{violation}"
            );
        }
        assert!(
            report.violations[0].contains(&format!("B: {BEFORE}: ")),
            "{:?}",
            report.violations
        );
        assert!(
            report.violations[1].contains(&format!("B: {AFTER}: ")),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn a_daemon_that_never_finds_the_role_fails_at_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = role_lookup_daemon(dir.path(), "0.20.93", RoleReads::Nothing, false);
        let report = probe(&daemon, Path::new(REAL_RESYNC));
        assert_eq!(report.violations.len(), 4, "{:?}", report.violations);
        assert_eq!(
            report
                .violations
                .iter()
                .filter(|v| v.contains(&format!("B: {BEFORE}: ")))
                .count(),
            2
        );
        assert_eq!(
            report
                .violations
                .iter()
                .filter(|v| v.contains(&format!("B: {AFTER}: ")))
                .count(),
            2
        );
        assert!(report.notes.is_empty(), "{:?}", report.notes);
    }
}
