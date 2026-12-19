/// Opt-in (#15086): when set (any value), the fallback-docker test below
/// refuses its host-docker skip — the skip becomes a failure, so a CI runner
/// image that grows `/usr/local/bin/docker` surfaces as a red test instead of
/// a silent pass. Set in the `Rust Unit Tests (N/5)` job in
/// `.github/workflows/ci.yml`; unset everywhere a host docker legitimately
/// precedes the fixture (a Docker Desktop mac).
const REQUIRE_FALLBACK_DOCKER: &str = "LOOM_TEST_REQUIRE_FALLBACK_DOCKER";

#[cfg(unix)]
#[test]
fn login_child_exit_status_is_preserved_by_cli() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let fixture = tempfile::tempdir().unwrap();
    let bin_dir = fixture.path().join("bin");
    let workspace = fixture.path().join("workspace");
    let profiles = fixture.path().join("profiles");
    std::fs::create_dir(&bin_dir).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let codex = bin_dir.join("codex");
    std::fs::write(&codex, "#!/bin/sh\nexit 23\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin_dir.clone()).chain(std::env::split_paths(&inherited_path)),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "accounts",
            "--workspace",
            workspace.to_str().unwrap(),
            "add",
            "codex",
            "alice",
        ])
        .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
        .env("PATH", path)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(23));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Codex login failed or was cancelled"));
    assert!(!stderr.contains("auth.json"));
    assert!(!profiles.join("alice").exists());
}

/// Issue #8407 exit-code contract, end to end through the real binary.
///
/// A host with no Codex profiles **says so and exits 0** — an un-provisioned
/// host is not an outage, and a fleet script gating dispatch on this must not
/// read one as such.
#[test]
fn accounts_check_on_a_host_with_no_profiles_says_so_and_exits_zero() {
    use std::process::Command;

    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("workspace");
    let profiles = fixture.path().join("profiles");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&profiles).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "accounts",
            "--workspace",
            workspace.to_str().unwrap(),
            "check",
        ])
        .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("No Codex accounts registered"), "{stdout}");
}

/// The other half of the contract: accounts exist but none is selectable —
/// every one disabled here — so the command reports them and exits 1.
/// Nothing in the output may name a credential file.
#[test]
fn accounts_check_exits_one_when_no_account_is_selectable() {
    use std::process::Command;

    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("workspace");
    let profiles = fixture.path().join("profiles");
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    std::fs::create_dir_all(profiles.join("alpha")).unwrap();
    std::fs::write(profiles.join("alpha/auth.json"), "recognizable-secret").unwrap();
    std::fs::write(
        workspace.join(".loom/accounts.json"),
        r#"{"version":1,"accounts":[{"provider":"codex","name":"alpha","credential_kind":"codex_home","credential_reference":"alpha","enabled":false}]}"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "accounts",
            "--workspace",
            workspace.to_str().unwrap(),
            "check",
        ])
        .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("alpha"), "{stdout}");
    assert!(stdout.contains("skipped"), "{stdout}");
    assert!(!stdout.contains("recognizable-secret"), "{stdout}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("recognizable-secret"));
}

/// Issue #8517: `accounts --workspace` is a *global* `String` argument, and
/// `session start` / `session shell` used to declare their own `workspace:
/// Option<PathBuf>` under the same clap id. clap propagates the global into
/// the subcommand's matches, derive then reads the nested field under that
/// id, and the type mismatch aborted every invocation with "Mismatch between
/// definition and access of `workspace`". The nested flag is now
/// `--mount-workspace` with its own id; this test only asserts the parser
/// gets past argument access — the fake `docker` on PATH fails, so the
/// command itself fails, but as an ordinary error, never a panic.
#[cfg(unix)]
#[test]
fn session_start_and_shell_parse_mount_workspace_without_panicking() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let fixture = tempfile::tempdir().unwrap();
    let bin_dir = fixture.path().join("bin");
    let workspace = fixture.path().join("workspace");
    let mount = fixture.path().join("mount");
    let profiles = fixture.path().join("profiles");
    for dir in [&bin_dir, &workspace, &mount, &profiles] {
        std::fs::create_dir(dir).unwrap();
    }
    let docker = bin_dir.join("docker");
    std::fs::write(&docker, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
    let inherited_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin_dir.clone()).chain(std::env::split_paths(&inherited_path)),
    )
    .unwrap();

    // The first case is the pre-fix repro: no nested flag at all, only the
    // global `--workspace` — the propagated global alone was enough to panic.
    for (sub, extra) in [
        ("start", vec!["--json"]),
        ("start", vec!["--mount-workspace", mount.to_str().unwrap(), "--json"]),
        ("shell", vec!["--mount-workspace", mount.to_str().unwrap()]),
    ] {
        let mut args = vec![
            "accounts",
            "--workspace",
            workspace.to_str().unwrap(),
            "session",
            sub,
            "alice",
        ];
        args.extend(extra);
        let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .args(&args)
            .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
            .env("PATH", &path)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked")
                && !stderr.contains("Mismatch between definition and access"),
            "session {sub} must not panic on argument access: {stderr}"
        );
        assert_ne!(
            output.status.code(),
            Some(101),
            "session {sub}: exit 101 is a Rust panic: {stderr}"
        );
    }
}

/// Issue #14885: the daemon resolves the docker CLI through
/// `LOOM_DOCKER_BIN` → `$PATH` → absolute fallback directories, so a caller
/// started with a launchd-style minimal `PATH` (llm-monitor's menubar app,
/// any launchd/systemd login item) still reaches a Docker installed in a
/// fallback directory. Before the shared lookup every bare
/// `Command::new("docker")` failed with not-found and each session-managed
/// account read `unknown` / `session_probe_error` within milliseconds.
///
/// Determinism on hosts with Docker installed (the issue's test plan): the
/// child gets a `$PATH` naming one empty directory and a `$HOME` of the
/// fixture's own, whose `~/.docker/bin` the fallback order searches before
/// `/usr/bin`. A docker in `/usr/local/bin` or `/opt/homebrew/bin` (a Docker
/// Desktop mac) would precede the fake in the order, so those hosts skip
/// rather than probe their real engine.
///
/// That skip reads as PASS to nextest (whose captured stderr is not printed
/// for a passing test), so a host where the body never ran was
/// indistinguishable from one where it did. Setting
/// [`REQUIRE_FALLBACK_DOCKER`] (CI's Rust unit-test job does) turns the skip
/// into a failure instead (#15086).
#[cfg(unix)]
#[test]
fn accounts_check_live_measures_sessions_through_a_fallback_docker() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let required = std::env::var_os(REQUIRE_FALLBACK_DOCKER).is_some();
    for precedes in ["/usr/local/bin/docker", "/opt/homebrew/bin/docker"] {
        if std::path::Path::new(precedes).exists() {
            assert!(
                !required,
                "{REQUIRE_FALLBACK_DOCKER} is set, but a host docker at {precedes} \
                 precedes the fake in the fallback order, so this test would pass \
                 without executing its body"
            );
            eprintln!(
                "skipping: host docker at {precedes} precedes the fake in the fallback order"
            );
            return;
        }
    }

    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().join("home");
    let empty_path = fixture.path().join("empty-path");
    let workspace = fixture.path().join("workspace");
    let profiles = fixture.path().join("profiles");
    for dir in [
        home.join(".docker/bin"),
        empty_path.clone(),
        workspace.join(".loom"),
        profiles.join("alice"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }

    std::fs::write(
        workspace.join(".loom/accounts.json"),
        r#"{"version":1,"accounts":[{"provider":"codex","name":"alice","credential_kind":"codex_home","credential_reference":"alice","enabled":true}]}"#,
    )
    .unwrap();
    std::fs::write(
        profiles.join("alice/.session-managed.json"),
        r#"{"schema_version":1,"container_name":"loom-codex-session-alice","adopted_at_unix":0}"#,
    )
    .unwrap();

    // The fake docker records each subcommand, then answers `inspect` with a
    // running container (the tab-separated `--format` line
    // parse_inspect_line reads) and `exec` with the app-server replies
    // codex_probe parses: account known, 23% of a 300-minute (5h) window.
    let calls = fixture.path().join("docker-calls");
    let docker = home.join(".docker/bin/docker");
    let script = format!(
        "#!/bin/sh\necho \"$1\" >> '{calls}'\ncase \"$1\" in\n  \
         inspect) printf 'abc123\\ttrue\\tfalse\\t2026-11-21T00:00:00Z\\tsession-image:1\\t\\t\\n' ;;\n  \
         exec) printf '{{\"id\":2,\"result\":{{\"account\":{{\"id\":\"alice\"}}}}}}\\n{{\"id\":3,\"result\":{{\"rateLimits\":{{\"primary\":{{\"usedPercent\":23.0,\"windowDurationMins\":300,\"resetsAt\":4851000000}},\"secondary\":null}}}}}}\\n' ;;\n  \
         *) exit 0 ;;\nesac\n",
        calls = calls.display()
    );
    std::fs::write(&docker, script).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args([
            "accounts",
            "--workspace",
            workspace.to_str().unwrap(),
            "check",
            "--provider",
            "codex",
            "--live",
            "--json",
        ])
        .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
        .env_remove("LOOM_DOCKER_BIN")
        .env("HOME", &home)
        .env("PATH", &empty_path)
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    // In --json mode the command's stdout is the JSON document alone (probe
    // progress, if any, goes to stderr).
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let account = &report["report"]["accounts"][0];
    assert_eq!(account["name"], "alice", "{account}");
    assert_eq!(account["status"], "available", "{account}");
    let utilization = account["5h_utilization"]
        .as_f64()
        .expect("measured utilization");
    assert!(
        (utilization - 0.23).abs() < 1e-9,
        "the fixture's 23% window reads as 0.23, got {utilization}"
    );
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap(),
        "--version\ninspect\nexec\n",
        "the runtime check, inspect and exec all used the fallback binary"
    );
}

// =========================================================================
// Which registry a verb acts on (issue #8540)
// =========================================================================

/// Session profiles share one runtime availability check. A host-managed
/// account still follows the host transport when Docker cannot start.
#[cfg(unix)]
#[test]
fn live_check_reports_one_missing_runtime_and_preserves_host_probes() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let fixture = tempfile::tempdir().unwrap();
    let workspace = fixture.path().join("workspace");
    let profiles = fixture.path().join("profiles");
    let bin = fixture.path().join("bin");
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    std::fs::create_dir(&bin).unwrap();
    let mut entries = Vec::new();
    for name in ["alpha", "beta", "host"] {
        let profile = profiles.join(name);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("auth.json"), "{}").unwrap();
        if name != "host" {
            std::fs::write(profile.join(".session-managed.json"), "{}").unwrap();
        }
        entries.push(
            serde_json::json!({"provider":"codex","name":name,"credential_kind":"codex_home",
            "credential_reference": name, "enabled": true}),
        );
    }
    let registry = workspace.join(".loom/accounts.json");
    let write_registry = |entries: &[serde_json::Value]| {
        std::fs::write(&registry, serde_json::json!({"version":1,"accounts":entries}).to_string())
            .unwrap();
    };
    write_registry(&entries);
    let calls = fixture.path().join("calls");
    // A usable home fallback must never hide a broken explicit override.
    let fallback = fixture.path().join(".docker/bin/docker");
    std::fs::create_dir_all(fallback.parent().unwrap()).unwrap();
    std::fs::write(&fallback, "#!/bin/sh\necho fallback >> \"$CALLS\"\n").unwrap();
    std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();
    let check = |live: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        cmd.args(["accounts", "--workspace"])
            .arg(&workspace)
            .args(["check", "--json"]);
        if live {
            cmd.arg("--live");
        }
        let out = cmd
            .env("HOME", fixture.path())
            .env("PATH", &bin)
            .env("LOOM_CODEX_PROFILE_ROOT", &profiles)
            .env("LOOM_SHARED_ACCOUNTS_ROOT", fixture.path().join("shared"))
            .env("LOOM_DOCKER_BIN", bin.join("docker"))
            .env("CALLS", &calls)
            .output()
            .unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(out.status.success(), "{stderr}");
        let data: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (data["report"]["accounts"].as_array().unwrap().clone(), stderr)
    };
    let (rows, stderr) = check(true);
    assert_eq!(rows.len(), 3);
    for row in rows.iter().filter(|row| row["name"] != "host") {
        assert_eq!(row["error"], "container_runtime_unavailable");
        assert_eq!(row["status"], "unknown");
        assert!(row["5h_utilization"].is_null() && row["7d_utilization"].is_null());
    }
    assert_eq!(
        rows.iter().find(|r| r["name"] == "host").unwrap()["error"],
        "codex_cli_unavailable"
    );
    let diagnostic: Vec<_> = stderr
        .lines()
        .filter(|s| s.contains("container_runtime_unavailable"))
        .collect();
    assert_eq!(diagnostic.len(), 1, "{stderr}");
    assert!(
        diagnostic[0].contains("docker")
            && diagnostic[0].contains("NotFound")
            && diagnostic[0].contains(bin.to_str().unwrap()),
        "{stderr}"
    );
    assert!(!check(false).1.contains("container_runtime_unavailable"));
    assert!(!calls.exists(), "the fallback ran despite the explicit override");

    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        r#"#!/bin/sh
echo "$1" >> "$CALLS"
case "$1:$4" in
    --version:*) exit 0 ;;
    inspect:*beta) echo "No such container" >&2 ;;
    *) echo "private daemon response" >&2 ;;
esac
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (rows, stderr) = check(true);
    assert!(rows
        .iter()
        .filter(|r| r["name"] != "host")
        .all(|r| r["error"] == "container_runtime_unavailable"));
    assert!(
        stderr.contains("PermissionDenied") && stderr.contains("LOOM_DOCKER_BIN"),
        "{stderr}"
    );
    assert!(!calls.exists());

    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (rows, stderr) = check(true);
    let detail = |name: &str| {
        rows.iter().find(|r| r["name"] == name).unwrap()["error"]
            .as_str()
            .unwrap()
    };
    assert_eq!(detail("alpha"), "session_probe_error");
    assert_eq!(detail("beta"), "session_unavailable");
    assert!(stderr.contains("session_probe_error") && stderr.contains("inspect"), "{stderr}");
    assert!(!stderr.contains("private daemon response"), "{stderr}");
    let invocations = std::fs::read_to_string(&calls).unwrap();
    assert_eq!(
        invocations
            .lines()
            .filter(|line| *line == "--version")
            .count(),
        1,
        "{invocations}"
    );

    std::fs::remove_file(&calls).unwrap();
    write_registry(&entries[2..]);
    let (_, stderr) = check(true);
    assert!(!calls.exists() && !stderr.contains("session_probe_error"), "{stderr}");
}

/// One account named in a registry file, in the on-disk v1 shape.
fn registry_json(name: &str, enabled: bool) -> String {
    format!(
        r#"{{"version":1,"accounts":[{{"provider":"codex","name":"{name}","credential_kind":"codex_home","credential_reference":"{name}","enabled":{enabled}}}]}}"#
    )
}

/// A fixture whose layout mirrors the one #8540 was reported on: a shared
/// machine-level root (the stand-in for `$HOME`) that *contains* the Codex
/// profile root, exactly the containment that used to make every verb run
/// from there fail with "Codex profile root must not be repository-local".
struct RegistryFixture {
    _dir: tempfile::TempDir,
    shared_root: std::path::PathBuf,
    profiles: std::path::PathBuf,
    empty_bin: std::path::PathBuf,
}

impl RegistryFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shared_root = dir.path().join("home");
        let profiles = shared_root.join(".loom").join("codex-profiles");
        let empty_bin = dir.path().join("empty-bin");
        std::fs::create_dir_all(profiles.join("alpha")).unwrap();
        std::fs::create_dir_all(&empty_bin).unwrap();
        std::fs::write(profiles.join("alpha/auth.json"), "{}").unwrap();
        std::fs::write(
            shared_root.join(".loom").join("accounts.json"),
            registry_json("alpha", true),
        )
        .unwrap();
        Self {
            _dir: dir,
            shared_root,
            profiles,
            empty_bin,
        }
    }

    fn command(&self, cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .arg("accounts")
            .args(args)
            .current_dir(cwd)
            .env("LOOM_CODEX_PROFILE_ROOT", &self.profiles)
            .env("LOOM_SHARED_ACCOUNTS_ROOT", &self.shared_root)
            .output()
            .unwrap()
    }

    /// `tokens select --provider codex` for `workspace`, hermetic to the host
    /// running the test (issue #16458): `PATH` is pinned to an empty directory
    /// so a host `codex` cannot answer the sandbox probe for the bare-metal
    /// seat `alpha`, and `LOOM_CODEX_SANDBOX` is unset.
    fn tokens_select(&self, workspace: &std::path::Path) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        command
            .args(["tokens", "select", "--provider", "codex", "--workspace"])
            .arg(workspace)
            .env("LOOM_CODEX_PROFILE_ROOT", &self.profiles)
            .env("LOOM_SHARED_ACCOUNTS_ROOT", &self.shared_root)
            .env("PATH", &self.empty_bin)
            .env_remove("LOOM_CODEX_SANDBOX");
        command
    }

    fn shared_registry(&self) -> String {
        std::fs::read_to_string(self.shared_root.join(".loom").join("accounts.json")).unwrap()
    }
}

/// Acceptance criterion 1 + 2: from a cwd inside no Loom workspace, `list`
/// reads the **shared** machine-level registry (rather than erroring, and
/// rather than inventing `<cwd>/.loom/accounts.json`), says so, and reports
/// the rows it found as shared rather than repo-local.
#[test]
fn accounts_list_from_a_non_repo_cwd_uses_the_shared_registry() {
    let fixture = RegistryFixture::new();
    let elsewhere = tempfile::tempdir().unwrap();

    let output = fixture.command(elsewhere.path(), &["list"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.contains("codex/alpha"), "{stdout}");
    // Provenance names the registry the row came from, not the file shape.
    assert!(stdout.contains("Shared"), "{stdout}");
    assert!(
        stderr.contains(&format!(
            "Registry: shared: {}",
            fixture
                .shared_root
                .join(".loom")
                .join("accounts.json")
                .display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("repository-local"), "{stderr}");
}

/// The original #8540 reproduction: run from the shared root itself (`$HOME`
/// in the report), whose `.loom/codex-profiles` the profile root lives under.
/// That containment used to be read as "the profile root is inside the
/// workspace" and failed every verb.
#[test]
fn accounts_list_from_the_shared_root_itself_does_not_claim_a_repo_local_profile_root() {
    let fixture = RegistryFixture::new();

    let output = fixture.command(&fixture.shared_root.clone(), &["list"]);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("repository-local"), "{stderr}");
    assert!(stderr.contains("Registry: shared: "), "{stderr}");
}

/// Acceptance criteria 2 + 3 + 4: a `disable` run from a repo cwd acts on the
/// repo-local registry **only** — the shared entry of the same name stays
/// enabled — and the command says both that it was repo-scoped and that the
/// shared entry it shadows was left alone.
#[test]
fn accounts_disable_from_a_repo_cwd_is_repo_scoped_and_says_so() {
    let fixture = RegistryFixture::new();
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".loom")).unwrap();
    let repo_registry = repo.path().join(".loom").join("accounts.json");
    std::fs::write(&repo_registry, registry_json("alpha", true)).unwrap();

    let output = fixture.command(repo.path(), &["disable", "codex", "alpha"]);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!(
            "Registry: repo: {}",
            repo.path()
                .canonicalize()
                .unwrap()
                .join(".loom")
                .join("accounts.json")
                .display()
        )),
        "{stderr}"
    );
    // The shadow note names the account whose shared entry this did not touch.
    assert!(stderr.contains("shadows the shared machine-level registry"), "{stderr}");
    assert!(stderr.contains("alpha"), "{stderr}");

    assert!(
        std::fs::read_to_string(&repo_registry)
            .unwrap()
            .contains("\"enabled\": false"),
        "the repo-local entry must be disabled"
    );
    assert!(
        fixture.shared_registry().contains("\"enabled\":true"),
        "the shared entry must be untouched: {}",
        fixture.shared_registry()
    );
}

/// A caller must select one scope before either registry can be written.
#[test]
fn shared_toggle_and_explicit_workspace_are_mutually_exclusive() {
    let fixture = RegistryFixture::new();
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".loom")).unwrap();
    let shared_before = fixture.shared_registry();
    for verb in ["disable", "enable"] {
        let output = fixture.command(
            repo.path(),
            &[
                verb,
                "codex",
                "alpha",
                "--shared",
                "--workspace",
                repo.path().to_str().unwrap(),
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{verb}: {stderr}");
        assert!(stderr.contains("--shared") && stderr.contains("--workspace"), "{stderr}");
        assert_eq!(fixture.shared_registry(), shared_before);
        assert!(!repo.path().join(".loom/accounts.json").exists());
    }
}

/// A shared disable works from a checkout and vetoes both discovered and
/// locally enabled seats. Re-enabling the shared seat lifts that veto.
#[test]
fn shared_disable_is_honored_from_both_kinds_of_workspace() {
    let fixture = RegistryFixture::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let profile = fixture.profiles.join("alpha");
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(profile.join("auth.json"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let repo = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    for root in [repo.path(), other.path()] {
        std::fs::create_dir(root.join(".loom")).unwrap();
    }
    let local = other.path().join(".loom/accounts.json");
    let original =
        registry_json("alpha", true).replace(r#""name":"alpha""#, r#""name":"local-alias""#);
    std::fs::write(&local, &original).unwrap();
    for (verb, selectable) in [("disable", false), ("enable", true)] {
        let output = fixture.command(repo.path(), &[verb, "codex", "alpha", "--shared"]);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(!repo.path().join(".loom/accounts.json").exists());
        assert_eq!(std::fs::read_to_string(&local).unwrap(), original);
        for root in [repo.path(), other.path()] {
            let draw = fixture
                .tokens_select(root)
                .env("LOOM_ROLE", "curator")
                .output()
                .unwrap();
            assert_eq!(
                draw.status.success(),
                selectable,
                "{}",
                String::from_utf8_lossy(&draw.stderr)
            );
            if selectable {
                let account: serde_json::Value = serde_json::from_slice(&draw.stdout).unwrap();
                assert_eq!(
                    account["name"],
                    if root == other.path() {
                        "local-alias"
                    } else {
                        "alpha"
                    }
                );
            }
        }
    }
}

/// The launch script supplies LOOM_ROLE to the ordinary tokens selector.
#[test]
fn tokens_select_names_the_skipped_seat_for_guarded_roles() {
    let fixture = RegistryFixture::new();
    let repo = tempfile::tempdir().unwrap();
    for role in ["builder", "doctor", "champion", "judge", "curator"] {
        let draw = fixture
            .tokens_select(repo.path())
            .env("LOOM_ROLE", role)
            .output()
            .unwrap();
        assert_eq!(draw.status.success(), role == "curator");
        if role != "curator" {
            let stderr = String::from_utf8_lossy(&draw.stderr);
            assert!(
                stderr.contains(&format!("Skipping Codex account alpha for {role}")),
                "{stderr}"
            );
            assert!(
                stderr.contains("no healthy Codex account is available (no eligible accounts)"),
                "{stderr}"
            );
        }
    }
}

// =========================================================================
// Issue #14298: `accounts list` reports private-clone repos and session image
// =========================================================================

/// A host-mode account — no private-workspace state, no session marker —
/// gains neither `private_clone` nor `image` in `accounts list --json`, and
/// its human line carries no `repos=`/`image=` suffix: the contract change
/// is purely additive (issue #14298 acceptance criteria 1 and 4).
#[test]
fn accounts_list_json_for_a_host_mode_account_has_no_session_additions() {
    let fixture = RegistryFixture::new();
    let elsewhere = tempfile::tempdir().unwrap();

    let output = fixture.command(elsewhere.path(), &["list", "--json"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    let entries: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert!(entry.get("private_clone").is_none(), "{entry}");
    assert!(entry.get("image").is_none(), "{entry}");

    let human = fixture.command(elsewhere.path(), &["list"]);
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human_stdout.contains("codex/alpha"), "{human_stdout}");
    assert!(!human_stdout.contains("repos="), "{human_stdout}");
    assert!(!human_stdout.contains("image="), "{human_stdout}");
}

/// A private-clone account lists its primary and additional registered
/// repositories in both output forms; the image stays absent because no
/// running container can be observed from a test (issue #14298 acceptance
/// criteria 1 and 3 — and the degrade-to-absent rule of criterion 5).
#[test]
fn accounts_list_reports_a_private_clone_accounts_registered_repositories() {
    let fixture = RegistryFixture::new();
    let profile = fixture.profiles.join("alpha");
    let state = fixture.profiles.join(".private-sessions").join("alpha");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("workspace.json"),
        format!(
            r#"{{
  "schema_version": 1,
  "account": "alpha",
  "container": "loom-codex-session-alpha",
  "engine": "test-engine",
  "repository": "https://forge.example/a/b",
  "base": "main",
  "repositories": [
    {{"repository": "https://forge.example/c/d", "base": "main", "slug": "c-d"}},
    {{"repository": "https://forge.example/e/f", "base": "release", "slug": "e-f"}}
  ],
  "volume": "loom-codex-workspace-alpha",
  "profile": {:?},
  "gh_config": null
}}"#,
            profile.display().to_string()
        ),
    )
    .unwrap();
    let elsewhere = tempfile::tempdir().unwrap();

    let output = fixture.command(elsewhere.path(), &["list", "--json"]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    let entries: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry["private_clone"]["repository"], "https://forge.example/a/b", "{entry}");
    assert_eq!(
        entry["private_clone"]["additional_repositories"],
        serde_json::json!(["https://forge.example/c/d", "https://forge.example/e/f"]),
        "{entry}"
    );
    assert!(entry.get("image").is_none(), "{entry}");

    let human = fixture.command(elsewhere.path(), &["list"]);
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_stdout.contains(
            "repos=https://forge.example/a/b,https://forge.example/c/d,https://forge.example/e/f"
        ),
        "{human_stdout}"
    );
    assert!(!human_stdout.contains("image="), "{human_stdout}");
}

// =========================================================================
// Spending a reset credit (issue #16348)
// =========================================================================

/// One session-managed account and a fake docker for `accounts reset-credit
/// consume`. The fake records its whole argv, answers `inspect` with a
/// running container (or "No such container" when `container_missing`), and
/// answers `exec` by program: the consume gets `consume_reply`, each probe
/// gets the next of `reads` (the last repeats).
#[cfg(unix)]
struct ResetCreditFixture {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    workspace: std::path::PathBuf,
    profiles: std::path::PathBuf,
    bin: std::path::PathBuf,
    calls: std::path::PathBuf,
}

#[cfg(unix)]
const ACCOUNT_KNOWN: &str = r#"{"id":2,"result":{"account":{"type":"chatgpt"}}}"#;

/// A live weekly window at `percent`% with `credits` reset credits.
#[cfg(unix)]
fn limits(percent: u64, credits: u64) -> Vec<String> {
    vec![
        ACCOUNT_KNOWN.to_string(),
        format!(
            r#"{{"id":3,"result":{{"rateLimits":{{"primary":{{"usedPercent":{percent}.0,"windowDurationMins":10080,"resetsAt":4852000000}},"secondary":null}},"rateLimitResetCredits":{{"availableCount":{credits},"credits":null}}}}}}"#
        ),
    ]
}

#[cfg(unix)]
impl ResetCreditFixture {
    fn new(reads: &[Vec<String>], consume_reply: &str, container_missing: bool) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        let profiles = dir.path().join("profiles");
        let bin = dir.path().join("bin");
        for dir in [
            home.clone(),
            workspace.join(".loom"),
            profiles.join("alice"),
            bin.clone(),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(profiles.join("alice/auth.json"), "{}").unwrap();
        std::fs::write(
            profiles.join("alice/.session-managed.json"),
            r#"{"schema_version":1,"container_name":"loom-codex-session-alice","adopted_at_unix":0}"#,
        )
        .unwrap();
        std::fs::write(
            workspace.join(".loom/accounts.json"),
            r#"{"version":1,"accounts":[{"provider":"codex","name":"alice","credential_kind":"codex_home","credential_reference":"alice","enabled":true}]}"#,
        )
        .unwrap();

        let calls = dir.path().join("docker-calls");
        let inspect = if container_missing {
            r#"echo "No such container" >&2; exit 1"#
        } else {
            r#"printf 'abc123\ttrue\tfalse\t2026-11-21T00:00:00Z\tsession-image:1\t\t\n'"#
        };
        let print = |lines: &[String]| {
            lines
                .iter()
                .map(|line| format!("'{line}'"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let mut script = vec![
            "#!/bin/sh".to_string(),
            r#"printf '%s\n' "$*" >> "$CALLS""#.to_string(),
            "case \"$1\" in".to_string(),
            "  --version) exit 0 ;;".to_string(),
            format!("  inspect) {inspect} ;;"),
            "  exec)".to_string(),
            "    case \"$*\" in".to_string(),
            format!("      *rateLimitResetCredit/consume*) printf '%s\\n' '{consume_reply}' ;;"),
            "      *)".to_string(),
            // `/bin/cat`, not `cat`: the fake inherits the test's one-entry PATH.
            "        n=$(/bin/cat \"$CALLS.reads\" 2>/dev/null || echo 0)".to_string(),
            "        n=$((n + 1))".to_string(),
            "        echo \"$n\" > \"$CALLS.reads\"".to_string(),
            "        case \"$n\" in".to_string(),
        ];
        for (index, read) in reads.iter().enumerate() {
            script.push(format!("          {}) printf '%s\\n' {} ;;", index + 1, print(read)));
        }
        let last = print(reads.last().expect("at least one probe reply"));
        script.push(format!("          *) printf '%s\\n' {last} ;;"));
        script.push("        esac ;;".to_string());
        script.push("    esac ;;".to_string());
        script.push("esac".to_string());
        let script = script.join("\n") + "\n";
        let docker = bin.join("docker");
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();

        Self {
            _dir: dir,
            home,
            workspace,
            profiles,
            bin,
            calls,
        }
    }

    /// `accounts reset-credit consume` against the fixture's registry, with
    /// the account and flags left to the test.
    fn command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        cmd.args(["accounts", "--workspace"])
            .arg(&self.workspace)
            .args(["reset-credit", "consume"])
            .env("HOME", &self.home)
            .env("PATH", &self.bin)
            .env("LOOM_CODEX_PROFILE_ROOT", &self.profiles)
            .env("LOOM_SHARED_ACCOUNTS_ROOT", self.home.join("shared"))
            .env("LOOM_DOCKER_BIN", self.bin.join("docker"))
            .env("CALLS", &self.calls);
        cmd
    }

    /// Every docker invocation, as the fake recorded its argv.
    fn invocations(&self) -> Vec<String> {
        std::fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The `docker exec` invocations: one per program the daemon ran inside
    /// the container.
    fn execs(&self) -> Vec<String> {
        self.invocations()
            .into_iter()
            .filter(|line| line.starts_with("exec "))
            .collect()
    }

    /// The execs that carried the consume request.
    fn consumes(&self) -> Vec<String> {
        self.execs()
            .into_iter()
            .filter(|line| line.contains("rateLimitResetCredit/consume"))
            .collect()
    }

    /// A second invocation of the command starts its probes from the first
    /// reply again (the fake hands `reads` out in order, once per fixture).
    fn restart_probes(&self) {
        let _ = std::fs::remove_file(format!("{}.reads", self.calls.display()));
    }
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_spends_inside_the_session_container_and_exits_zero() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 1), limits(0, 0)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        false,
    );
    let output = fixture
        .command()
        .args(["--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["account"], "alice", "{report}");
    assert_eq!(report["provider"], "codex", "{report}");
    assert_eq!(report["outcome"], "reset", "{report}");
    assert_eq!(report["sent"], true, "{report}");
    assert_eq!(report["before"]["reset_credits"], 1, "{report}");
    assert_eq!(report["before"]["weekly_used_fraction"], 1.0, "{report}");
    assert_eq!(report["after"]["reset_credits"], 0, "{report}");
    let key = report["idempotency_key"].as_str().expect("a generated key");
    assert!(
        key.len() == 36 && key.chars().filter(|c| *c == '-').count() == 4,
        "a UUID: {key}"
    );
    // Said before anything was sent, so a killed process still leaves it.
    assert!(stderr.contains(&format!("idempotency key: {key}")), "stderr: {stderr}");
    // The consume ran in the account's container, exactly once, under that key.
    let consumes = fixture.consumes();
    assert_eq!(consumes.len(), 1, "{consumes:?}");
    assert!(
        consumes[0].starts_with("exec loom-codex-session-alice sh -c "),
        "{}",
        consumes[0]
    );
    assert!(consumes[0].contains(&format!(r#""idempotencyKey":"{key}""#)), "{}", consumes[0]);
    let execs = fixture.execs();
    assert_eq!(execs.len(), 3, "pre-read, consume, re-probe: {execs:?}");
    let probes: Vec<&String> = execs
        .iter()
        .filter(|exec| !exec.contains("rateLimitResetCredit/consume"))
        .collect();
    assert_eq!(probes.len(), 2, "pre-read and re-probe: {execs:?}");
    assert!(
        probes
            .iter()
            .all(|exec| exec.contains(r#""method":"account/rateLimits/read""#)),
        "both probes are the probe program: {execs:?}"
    );
    assert!(
        fixture
            .invocations()
            .iter()
            .all(|line| line.starts_with("inspect ") || line.starts_with("exec ")),
        "nothing else reached docker: {:?}",
        fixture.invocations()
    );
    for secret in ["creditId", "accessToken", "@", "auth.json"] {
        assert!(!stdout.contains(secret) && !stderr.contains(secret), "{secret}");
    }
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_text_names_the_outcome_the_readings_and_a_supplied_key() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 1), limits(0, 0)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        false,
    );
    let output = fixture
        .command()
        .args(["--idempotency-key", "retry-key_1", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(
            "codex/alice: reset — a reset credit was spent and the eligible windows were reset"
        ),
        "{stdout}"
    );
    assert!(stdout.contains("before: weekly 100.0% used (resets "), "{stdout}");
    assert!(stdout.contains(", 1 reset credit available"), "{stdout}");
    assert!(stdout.contains("after:  weekly 0.0% used (resets "), "{stdout}");
    assert!(stdout.contains("no reset credit available"), "{stdout}");
    assert!(!stdout.contains("idempotency key"), "the key is stderr's: {stdout}");
    assert!(stderr.contains("idempotency key: retry-key_1"), "{stderr}");
    let consumes = fixture.consumes();
    assert_eq!(consumes.len(), 1, "{consumes:?}");
    assert!(consumes[0].contains(r#""idempotencyKey":"retry-key_1""#), "{}", consumes[0]);
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_refuses_without_sending_when_no_credit_is_available() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 0)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        false,
    );
    let output = fixture.command().arg("alice").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(
            "codex/alice: refused — the account holds no available reset credit; nothing was \
             sent (pass --force to attempt anyway)"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("before: weekly 100.0% used (resets "),
        "the reading that refused is shown: {stdout}"
    );
    assert!(stdout.contains("no reset credit available"), "{stdout}");
    assert!(!stdout.contains("after:"), "{stdout}");
    assert_eq!(fixture.execs().len(), 1, "the pre-read only: {:?}", fixture.execs());
    assert!(fixture.consumes().is_empty(), "nothing was sent");

    // `--force` bypasses the refusal.
    fixture.restart_probes();
    let output = fixture
        .command()
        .args(["--force", "--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&stdout).unwrap()["outcome"], "reset");
    assert_eq!(fixture.consumes().len(), 1);
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_refuses_while_the_weekly_window_is_below_its_limit() {
    let fixture = ResetCreditFixture::new(
        &[limits(43, 1)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        false,
    );
    let output = fixture
        .command()
        .args(["--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["outcome"], "refused", "{report}");
    assert_eq!(report["detail"], "weekly_not_at_limit", "{report}");
    assert_eq!(report["sent"], false, "{report}");
    assert_eq!(report["after"], serde_json::Value::Null, "{report}");
    assert!(fixture.consumes().is_empty(), "nothing was sent");

    fixture.restart_probes();
    let output = fixture.command().arg("alice").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("weekly window is at 43.0% used, below the 99.0% a reset is for"),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_reports_session_unavailable_and_sends_nothing_without_a_container() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 1), limits(0, 0)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        true,
    );
    let output = fixture
        .command()
        .args(["--force", "--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["outcome"], "session_unavailable", "{report}");
    assert_eq!(report["sent"], false, "{report}");
    assert!(report["before"].is_null() && report["after"].is_null(), "{report}");
    assert!(fixture.execs().is_empty(), "no program ran: {:?}", fixture.invocations());
    let invocations = fixture.invocations();
    assert_eq!(invocations.len(), 1, "one inspect, and that is all: {invocations:?}");
    assert!(invocations[0].starts_with("inspect "), "{invocations:?}");
    assert!(invocations[0].ends_with(" loom-codex-session-alice"), "{invocations:?}");

    let output = fixture.command().arg("alice").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}");
    assert!(
        stdout.contains("codex/alice: session_unavailable — nothing was attempted"),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_reports_unknown_and_the_key_to_retry_with() {
    // The consume's program answers nothing: no reply within the bound.
    let fixture = ResetCreditFixture::new(&[limits(100, 1), limits(0, 0)], "", false);
    let output = fixture
        .command()
        .args(["--idempotency-key", "attempt-7", "--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}\nstderr: {stderr}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["outcome"], "unknown", "{report}");
    assert_eq!(report["detail"], "no_reply", "{report}");
    assert_eq!(report["sent"], true, "{report}");
    assert_eq!(report["idempotency_key"], "attempt-7", "{report}");
    assert_eq!(report["after"]["reset_credits"], 0, "the re-probe still ran: {report}");
    assert_eq!(fixture.consumes().len(), 1, "sent once, never retried here");
    assert_eq!(fixture.execs().len(), 3, "{:?}", fixture.execs());

    fixture.restart_probes();
    let output = fixture
        .command()
        .args(["--idempotency-key", "attempt-7", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}");
    assert!(
        stdout.contains(
            "codex/alice: unknown — the consume was sent and no answer established the result \
             (no_reply); retry with --idempotency-key attempt-7"
        ),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_reports_an_older_cli_as_unsupported() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 1), limits(0, 0)],
        r#"{"id":2,"error":{"code":-32601,"message":"method not found"}}"#,
        false,
    );
    let output = fixture
        .command()
        .args(["--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout: {stdout}");
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["outcome"], "unsupported", "{report}");
    assert_eq!(report["sent"], true, "{report}");
    assert!(report["after"].is_null(), "no method, nothing to re-probe: {report}");
    assert_eq!(fixture.execs().len(), 2, "{:?}", fixture.execs());

    fixture.restart_probes();
    let output = fixture.command().arg("alice").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "codex/alice: unsupported — this Codex CLI has no \
             `account/rateLimitResetCredit/consume`; nothing was spent"
        ),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_rejects_an_idempotency_key_outside_the_charset_before_any_exec() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 1), limits(0, 0)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        false,
    );
    for key in ["a'b", "a b", "$(id)", "", &"k".repeat(129)] {
        let output = fixture
            .command()
            .args(["--idempotency-key", key, "alice"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{key:?}: {stderr}");
        assert!(stderr.contains("idempotency key"), "{key:?}: {stderr}");
    }
    assert!(
        !fixture.calls.exists(),
        "no docker ran for a refused key: {:?}",
        fixture.invocations()
    );
    // The longest accepted key is passed through verbatim.
    let key = "k".repeat(128);
    let output = fixture
        .command()
        .args(["--idempotency-key", &key, "--json", "alice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "stdout: {stdout}");
    assert!(
        fixture.consumes()[0].contains(&format!(r#""idempotencyKey":"{key}""#)),
        "{}",
        fixture.consumes()[0]
    );
}

#[cfg(unix)]
#[test]
fn reset_credit_consume_names_an_unknown_account_and_refuses_other_providers() {
    let fixture = ResetCreditFixture::new(
        &[limits(100, 1)],
        r#"{"id":2,"result":{"outcome":"reset"}}"#,
        false,
    );
    let output = fixture.command().arg("nobody").output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Codex account \"nobody\" does not exist"), "{stderr}");

    let output = fixture
        .command()
        .args(["--provider", "claude", "alice"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("provider \"claude\" is not supported"), "{stderr}");
    assert!(!fixture.calls.exists(), "neither reached docker: {:?}", fixture.invocations());
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
