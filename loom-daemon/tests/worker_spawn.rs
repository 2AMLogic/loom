//! Regression tests for the native worker seam. No provider calls or shell fixtures.
use std::process::Command;
mod exec_support;
#[cfg(unix)]
#[path = "support/replay_bundle.rs"]
mod replay_bundle;
#[path = "support/worker_cli.rs"]
mod worker_cli;
#[cfg(target_os = "linux")]
#[path = "support/worker_scope.rs"]
mod worker_scope;
use worker_cli::fixture;
#[path = "support/write_scope_root.rs"]
mod write_scope_root;
fn worker(root: &std::path::Path, runtime: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    c.args(["spawn-worker", "--"])
        .current_dir(root)
        .env("LOOM_WORKSPACE", root)
        .env("LOOM_RUNTIME", runtime)
        .env_remove("LOOM_ROLE")
        .env_remove("LOOM_MODEL")
        .env_remove("LOOM_MODEL_PROFILE")
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        // Never let a test reach the operator's real `~/.loom/api-keys` (#8401).
        .env("LOOM_SHARED_API_KEYS_DIR", "")
        // #15975: the fixture adapter brings its own credential. An unpinned
        // Claude launch would otherwise draw a real seat from the host's
        // `~/.loom/tokens` (or be refused where none exists); no test here is
        // about pool selection.
        .env("LOOM_SPAWN_NO_EXPORT", "1")
        // The spawned binary resolves forge repo facts into the host-shared
        // `${TMPDIR:-/tmp}/loom-forge-listing-cache` store; a stub answering
        // on a cold record must never overwrite the real repo's record there
        // (the same #8401 concern, one level down). Point the child's store
        // at the test's own root so the record is cold — and the stub, when
        // one is installed, consulted — on every run.
        .env("LOOM_LISTING_CACHE_DIR", root.join(".loom-etag-cache"))
        .env(
            "LOOM_NATIVE_GUARD_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"),
        )
        .env("LOOM_NATIVE_TOOLS_DIR", fixture().parent().unwrap().join("state"))
        .env_remove("LOOM_NATIVE_AUTH_FILE")
        .env("LOOM_PI_BIN", fixture())
        .env("LOOM_OPENCODE_BIN", fixture())
        // The OpenCode adapter probes `--version` before exec (#8438). Every test
        // that does not say otherwise runs against a 1.x-shaped CLI, so the
        // pre-existing OpenCode tests passing unmodified IS the "1.18.x behavior
        // is unchanged" evidence.
        .env("FIXTURE_VERSION", OPENCODE_V1)
        .env_remove("FIXTURE_VERSION_EXIT");
    c
}
const OPENCODE_V1: &str = "1.18.31";
/// Exactly what `opencode --version` prints on 2.0.10.
const OPENCODE_V2: &str = "opencode v2.0.10";
/// The harness argv, in order, as the fixture's `arg=<Debug>` lines.
fn argv(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|l| l.strip_prefix("arg="))
        .map(str::to_string)
        .collect()
}
fn quoted(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| format!("{a:?}")).collect()
}
/// The exact bytes the fixture read off its own stdin (issue #8506): whatever
/// follows the `STDIN_BEGIN\n` marker line, verbatim, not `Debug`-escaped —
/// so a test can assert byte-for-byte prompt delivery.
fn stdin_of(stdout: &str) -> &str {
    stdout
        .split_once("STDIN_BEGIN\n")
        .map(|(_, rest)| rest)
        .unwrap_or_default()
}
#[test]
fn pi_translates_headless_flags_and_keeps_prompt_literal() {
    let d = tempfile::tempdir().unwrap();
    let out = worker(d.path(), "pi")
        .args([
            "--use-wrapper",
            "--dangerously-skip-permissions",
            "--effort",
            "max",
            "-p",
            "- $(touch SHOULD_NOT_EXIST) `echo literal`\nsecond line",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    for arg in [
        "--provider",
        "zai",
        "--model",
        "glm-5.3-flash",
        "--mode",
        "json",
        "--thinking",
        "max",
    ] {
        assert!(text.contains(&format!("arg={arg:?}")), "{text}");
    }
    assert!(text.contains("$(touch SHOULD_NOT_EXIST)"));
    assert!(!d.path().join("SHOULD_NOT_EXIST").exists());
    assert!(!text.contains("arg=\"--use-wrapper\""));
    // #8506: the prompt never rides on argv at all — it arrives byte-for-byte
    // on stdin instead, so an embedded `$(...)`/backtick sequence can never
    // reach a shell.
    assert!(!text.contains("arg=\"--\""), "{text}");
    assert_eq!(
        stdin_of(&text),
        "- $(touch SHOULD_NOT_EXIST) `echo literal`\nsecond line",
        "{text}"
    );
}
#[test]
fn opencode_selects_coding_plan_and_preserves_nonzero_and_log_streams() {
    let d = tempfile::tempdir().unwrap();
    let log = d.path().join("worker.log");
    let out = worker(d.path(), "opencode")
        .env("FIXTURE_EXIT", "42")
        .args(["--log", log.to_str().unwrap(), "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(42), "{}", String::from_utf8_lossy(&out.stderr));
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("zai-coding-plan/glm-5.3-flash"));
    assert!(text.contains("fixture stderr"));
    assert!(text.contains("LOOM_RUNTIME_RESOLVED runtime=opencode"));
    // #8456: the env default rides native-harness dispatch too, not just the
    // legacy shell adapters.
    assert!(text.contains("CARGO_INCREMENTAL=0"), "{text}");
}
#[test]
fn invalid_model_effort_and_unknown_flags_fail_before_launch() {
    let d = tempfile::tempdir().unwrap();
    for args in [
        vec!["--model", "sonnet"],
        vec!["--effort", "off"],
        vec!["--api-key", "never-print-this"],
        vec!["--prompt"],
    ] {
        let out = worker(d.path(), "pi").args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(78));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("never-print-this"));
        assert!(out.stdout.is_empty());
    }
}
#[test]
fn missing_binary_is_127_and_builder_uses_guarded_tools() {
    let d = tempfile::tempdir().unwrap();
    let out = worker(d.path(), "pi")
        .env("LOOM_PI_BIN", d.path().join("missing"))
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
    // The real-checkout root makes the #14167 preflight stamping resolve the
    // checkout's live repo facts; the isolated etag cache keeps that record
    // cold on every run, so the read deterministically goes to the forge
    // through `gh` — a spawn the live-gh guard fails the whole binary for
    // (#10138). A fake `gh` ahead of PATH answers that one read the way the
    // real one would, so the stamping runs as designed and the record write
    // lands in this test's tempdir; the guard's documented escape hatch
    // (#10138: a fake ahead of PATH never reaches the stand-in) keeps the
    // fall-through unreachable.
    let fake = d.path().join("fake-gh");
    std::fs::create_dir_all(&fake).unwrap();
    let gh = fake.join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
case "$*" in
  "api --include repos/"*)
    repo=${*##*repos/}
    repo=${repo%% *}
    owner=${repo%%/*}
    name=${repo#*/}
    printf 'HTTP/2.0 200 OK\r\nEtag: "v1"\r\n\r\n{"id":7,"name":"%s","full_name":"%s","owner":{"login":"%s"}}' "$name" "$repo" "$owner"
    exit 0 ;;
esac
echo "unexpected: $*" >&2
exit 1
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(fake)
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
    )
    .unwrap();
    let out = worker(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/..")), "pi")
        .env("LOOM_ROLE", "builder")
        .env("PATH", path)
        // The checkout itself must stay clean: override the helper's store
        // isolation to this test's tempdir, so the fabricated record (from
        // the stub) lands here, never in the tree or the host store.
        .env("LOOM_LISTING_CACHE_DIR", d.path().join("etag-cache"))
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("--no-builtin-tools"));
}
#[cfg(unix)]
#[test]
fn exec_preserves_pid_and_signal_death() {
    use std::os::unix::process::ExitStatusExt;
    let d = tempfile::tempdir().unwrap();
    let child = worker(d.path(), "pi")
        .args(["-p", "hello"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("pid={pid}")));
    let out = worker(d.path(), "pi")
        .env("FIXTURE_SIGNAL", "1")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(15));
}

fn config(root: &std::path::Path, value: serde_json::Value) {
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    std::fs::write(root.join(".loom/config.json"), value.to_string()).unwrap();
}
fn legacy(root: &std::path::Path, runtime: &str) {
    let scripts = root.join(".loom/scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::copy(fixture(), scripts.join(format!("spawn-{runtime}.sh"))).unwrap();
}
#[test]
fn legacy_defaults_config_precedence_argv_and_isolation_are_preserved() {
    let d = tempfile::tempdir().unwrap();
    for runtime in ["claude", "codex"] {
        legacy(d.path(), runtime);
    }
    let out = worker(d.path(), "claude")
        .env_remove("LOOM_RUNTIME")
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env_remove("LOOM_DAEMON_LOG")
        .env_remove("LOOM_TEST_ALLOW_SYSTEMD")
        .args(["-p", "hello world", "--unknown=literal"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    for expected in [
        "arg=\"hello world\"",
        "arg=\"--unknown=literal\"",
        "LOOM_RUNTIME=claude",
        "LOOM_TEST_ALLOW_SYSTEMD=0",
        "CARGO_INCREMENTAL=0",
        "loom-worker-isolation-",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    config(d.path(), serde_json::json!({"runtimes":{"default":"codex"}}));
    let out = worker(d.path(), "claude")
        .env_remove("LOOM_RUNTIME")
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("LOOM_RUNTIME=codex"));
    let out = worker(d.path(), "claude")
        .env("LOOM_DAEMON_LOG", "explicit.log")
        .env("LOOM_TEST_ALLOW_SYSTEMD", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("LOOM_RUNTIME=claude"));
    assert!(text.contains("LOOM_DAEMON_LOG=explicit.log"));
    assert!(text.contains("LOOM_TEST_ALLOW_SYSTEMD=1"));
    // #8456: CARGO_INCREMENTAL is the one env default with no caller-override
    // form — an inherited value would silently re-enable the orphaned
    // incremental-state / non-cacheable-sccache failure this exists to stop.
    assert!(text.contains("CARGO_INCREMENTAL=0"), "{text}");
}
#[test]
fn models_are_independent_of_harness_and_profiles_can_be_extended_in_config() {
    let d = tempfile::tempdir().unwrap();
    for harness in ["pi", "opencode"] {
        let out = worker(d.path(), harness)
            .args([
                "--model",
                "example/model-v2",
                "--effort",
                "high",
                "-p",
                "hello",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("glm-5.3-flash"));
        assert!(String::from_utf8_lossy(&out.stderr).contains("\"provider\":\"example\""));
    }
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"comparison","modelProfiles":{"comparison":{"model":"m3","providers":{"pi":"minimax","opencode":"minimax-coding-plan"},"effort":"high"}}}}),
    );
    for (harness, provider) in [("pi", "minimax"), ("opencode", "minimax-coding-plan")] {
        let out = worker(d.path(), harness)
            .args(["-p", "hello"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!("\"provider\":\"{provider}\""))
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("\"model\":\"m3\""));
    }
}
#[test]
fn role_instructions_are_expanded_and_gate_cannot_be_bypassed_by_slash_prompt() {
    let d = tempfile::tempdir().unwrap();
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("guide.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    std::fs::write(roles.join("guide.md"), "Role task: $ARGUMENTS").unwrap();
    std::fs::write(d.path().join("CLAUDE.md"), "Repository rule marker").unwrap();
    let out = worker(d.path(), "pi")
        .args(["-p", "/loom:guide 8362"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Role task: 8362"));
    assert!(text.contains("Repository rule marker"));
    std::fs::write(roles.join("builder.json"), r#"{"runtimeRequirements":["mcp"]}"#).unwrap();
    for runtime in ["pi", "opencode"] {
        let out = worker(d.path(), runtime)
            .args(["-p", "/loom:builder 8362"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(78));
        assert!(String::from_utf8_lossy(&out.stderr).contains("mcp"));
    }
}
#[test]
fn role_runner_probe() {
    let Ok(root) = std::env::var("LOOM_TEST_NATIVE_ROLE_ROOT") else {
        return;
    };
    use loom_daemon::role_runner::{RoleInvocationRunner, ScriptRoleInvocationRunner};
    let mut runner = ScriptRoleInvocationRunner::new(root.into());
    let result = runner.invoke("guide", "/loom:guide");
    assert!(result.is_success(), "{result:?}");
    assert_eq!(runner.resolved_launch().unwrap().model, "");
}
#[test]
fn native_role_runner_does_not_require_claude_tokens_or_inherit_sonnet() {
    let d = tempfile::tempdir().unwrap();
    legacy(d.path(), "worker");
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("guide.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    config(d.path(), serde_json::json!({"runtimes":{"default":"pi"}}));
    // #9548: a role tick launches only on a workspace this installation may
    // write to, so the probe root is made a managed, writable checkout.
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "role_runner_probe", "--nocapture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .envs(write_scope_root::writable_env(d.path()))
        .env("LOOM_TEST_NATIVE_ROLE_ROOT", d.path())
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env("LOOM_SHARED_TOKENS_DIR", "")
        .env("HOME", d.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn opencode_pins_actual_working_directory_even_with_stale_pwd() {
    let d = tempfile::tempdir().unwrap();
    let out = worker(d.path(), "opencode")
        .env("PWD", "/stale-parent-checkout")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("arg=\"--dir\""), "{text}");
    assert!(
        text.contains(&format!("arg={:?}", d.path().canonicalize().unwrap().to_str().unwrap())),
        "{text}"
    );
    // 1.x keeps its whole shape: no 2.x-only flag, effort still a separate flag.
    assert!(!text.contains("arg=\"--standalone\""), "{text}");
    assert!(text.contains("arg=\"--variant\""), "{text}");
    assert!(!text.contains('#'), "{text}");
}

#[test]
fn granted_opencode_reports_its_configured_childs_real_status() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let item = "step-doctor-21-1";
    let out = worker(dir.path(), "opencode")
        .env("LOOM_DOCTOR_CLI_OBSERVER", env!("CARGO_BIN_EXE_loom-daemon"))
        .env("LOOM_DAEMON_ITEM_ID", item)
        .env("LOOM_ROLL_PAUSE_DIR", dir.path())
        .env("FIXTURE_EXIT", "1")
        .args(["-p", "granted pass"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdin_of(&String::from_utf8(out.stdout).unwrap()), "granted pass");
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.path().join(item).join("doctor-cli.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["status"].as_i64(), Some(i64::from(out.status.into_raw())));
}

/// Exercise both ephemeral boundaries. The simulated image starts with its
/// own PATH and only receives the environment selected by docker's -e flags.
#[test]
fn ephemeral_doctors_reach_the_image_cli_with_a_host_only_observer() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let image = root.join("image/bin");
    std::fs::create_dir_all(&image).unwrap();
    std::fs::create_dir_all(root.join(".loom")).unwrap();
    symlink(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/scripts"),
        root.join(".loom/scripts"),
    )
    .unwrap();
    symlink(env!("CARGO_BIN_EXE_loom-daemon"), image.join("loom-daemon")).unwrap();
    symlink(fixture(), image.join("opencode")).unwrap();
    symlink(fixture(), image.join("claude")).unwrap();
    exec_support::write_executable(&image.join("gh"), "#!/bin/sh\nexit 1\n");
    let docker = root.join("host/docker");
    exec_support::write_executable(
        &docker,
        r#"#!/usr/bin/env bash
set -eu
vars=()
while [[ "$1" != fixture:image ]]; do
    if [[ "$1" == -e ]]; then
        shift
        case "$1" in
            # Map the image's entire home into the temporary filesystem.
            *=/home/loom|*=/home/loom/*) vars+=("${1%%=*}=$HOME${1#*=/home/loom}") ;;
            *=*) vars+=("$1") ;;
            *) vars+=("$1=${!1-}") ;;
        esac
    fi
    shift
done
shift
exec env -i "${vars[@]}" PATH="$IMAGE_BIN:/usr/bin:/bin" FIXTURE_VERSION=1.18.31 "$@"
"#,
    );

    for runtime in ["claude", "opencode"] {
        let out = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .args(["spawn-worker", "--", "-p", "granted pass"])
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env(
                "PATH",
                format!("{}:{}:/usr/bin:/bin", docker.parent().unwrap().display(), image.display()),
            )
            .env("IMAGE_BIN", &image)
            .env("LOOM_RUNTIME", runtime)
            .env("LOOM_WORKSPACE", root)
            .env("LOOM_DAEMON_ITEM_ID", "step-doctor-21-1")
            .env("LOOM_ROLL_PAUSE_DIR", root)
            .env("LOOM_DOCTOR_CLI_OBSERVER", root.join("host/only/loom-daemon"))
            .env("LOOM_SWEEP_CONTAINERIZED", "1")
            .env("LOOM_NATIVE_CONTAINERIZED", "1")
            .env("LOOM_SWEEP_CONTAINER_IMAGE", "fixture:image")
            .env("LOOM_NATIVE_CONTAINER_IMAGE", "fixture:image")
            .env("LOOM_SWEEP_CPU_QUOTA", "0")
            .env("LOOM_SWEEP_INFLIGHT_SWEEPS", "1")
            .env("LOOM_SPAWN_NO_EXPORT", "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{runtime}: {log}");
        assert!(log.contains("mode=container"), "{runtime}: {log}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains("granted pass"), "{runtime}: {stdout}");
        assert!(stdout.contains("stdin_kind="), "{runtime}: {stdout}");
    }
}

#[test]
fn opencode_argv_is_exact_per_major_version() {
    let d = tempfile::tempdir().unwrap();
    let cwd = d.path().canonicalize().unwrap();
    let cwd = cwd.to_str().unwrap();
    let launch = |version: &str, extra: &[&str]| {
        let out = worker(d.path(), "opencode")
            .env("PWD", "/stale-parent-checkout")
            .env("FIXTURE_VERSION", version)
            .env("FIXTURE_PRINT_ENV", "PWD")
            .args(extra)
            .args(["--dangerously-skip-permissions", "-p", "hello"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    // 1.x: byte-for-byte the argv this adapter produced before the probe existed
    // (minus the trailing positional message, issue #8506: the prompt now
    // arrives on stdin, never as an argv element).
    for version in [OPENCODE_V1, "v1.18.31", "opencode 1.18.31"] {
        let text = launch(version, &[]);
        assert_eq!(
            argv(&text),
            quoted(&[
                "run",
                "--format",
                "json",
                "--dir",
                cwd,
                "--model",
                "zai-coding-plan/glm-5.3-flash",
                "--variant",
                "max",
                "--auto",
            ]),
            "{text}"
        );
        assert!(!text.contains("arg=\"--\""), "{text}");
        assert_eq!(stdin_of(&text), "hello", "{text}");
    }
    // 2.x: no --dir, no --variant; a private server; effort rides on the model.
    let text = launch(OPENCODE_V2, &[]);
    assert_eq!(
        argv(&text),
        quoted(&[
            "run",
            "--format",
            "json",
            "--standalone",
            "--model",
            "zai-coding-plan/glm-5.3-flash#max",
            "--auto",
        ]),
        "{text}"
    );
    assert_eq!(stdin_of(&text), "hello", "{text}");
    // Without --dir, the working directory has to arrive by inheritance.
    assert!(text.contains(&format!("cwd={cwd:?}")), "{text}");
    assert!(text.contains(&format!("child_env PWD={cwd}")), "{text}");
    // No effort, no suffix.
    let text = launch(OPENCODE_V2, &["--model", "example/model-v2"]);
    assert_eq!(
        argv(&text),
        quoted(&[
            "run",
            "--format",
            "json",
            "--standalone",
            "--model",
            "example/model-v2",
            "--auto",
        ]),
        "{text}"
    );
    assert_eq!(stdin_of(&text), "hello", "{text}");
    // A '#' that would make the 2.x model#effort form ambiguous is refused.
    let out = worker(d.path(), "opencode")
        .env("FIXTURE_VERSION", OPENCODE_V2)
        .args([
            "--model",
            "example/model#v2",
            "--effort",
            "high",
            "-p",
            "hello",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(78));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ambiguous"));
    // ...and only there: 1.x passes effort as its own flag, so it is unaffected.
    let out = worker(d.path(), "opencode")
        .args([
            "--model",
            "example/model#v2",
            "--effort",
            "high",
            "-p",
            "hello",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn opencode_v2_unguarded_provider_block_still_travels_in_the_per_launch_config() {
    // After #8421 a profile's provider block reaches OpenCode ONLY through the
    // child's OPENCODE_CONFIG_CONTENT, which a shared 2.x background service never
    // sees: --standalone must therefore be present on an UNGUARDED launch too.
    let d = tempfile::tempdir().unwrap();
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"openweights","modelProfiles":{"openweights":{"model":"m","providers":{"opencode":"loom-openweights"},"credentialEnv":["LOOM_TEST_OPENWEIGHTS_KEY"],"credentialTargets":{"opencode":{"LOOM_TEST_OPENWEIGHTS_KEY":"LOOM_TEST_OPENWEIGHTS_KEY"}},"providerDefinition":{"opencode":{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"https://example.invalid/v1","apiKey":"{env:LOOM_TEST_OPENWEIGHTS_KEY}"},"models":{"m":{}}}}}}}}),
    );
    let out = worker(d.path(), "opencode")
        .env("FIXTURE_VERSION", OPENCODE_V2)
        .env("LOOM_TEST_OPENWEIGHTS_KEY", "fake-openweights-secret-key")
        .env("FIXTURE_NATIVE_CONFIG", "1")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(argv(&text).contains(&"\"--standalone\"".to_string()), "{text}");
    assert!(!argv(&text).contains(&"\"--agent\"".to_string()), "{text}");
    let config = native_config(&text);
    assert_eq!(
        config["provider"]["loom-openweights"]["options"]["apiKey"],
        "{env:LOOM_TEST_OPENWEIGHTS_KEY}"
    );
    assert!(!text.contains("fake-openweights-secret-key"), "{text}");
}

#[test]
fn guarded_opencode_launch_is_refused_on_a_major_without_a_live_canary_receipt() {
    // SAFETY-CRITICAL (#8438). 2.x `run --auto` approves anything not explicitly
    // denied, and whether 2.x honors Loom's deny-by-default agent is unverified.
    // This fixture can only show that Loom REFUSES; it can never show that a real
    // 2.x CLI honors the guard. That is the out-of-band canary's job.
    let d = tempfile::tempdir().unwrap();
    builder_role(d.path());
    std::fs::write(d.path().join(".loom/roles/builder.md"), "Role task: $ARGUMENTS").unwrap();
    let guarded: [(&str, Option<&str>); 2] =
        [("hello", Some("builder")), ("/loom:builder 8438", None)];
    for (prompt, role) in guarded {
        let mut command = worker(d.path(), "opencode");
        if let Some(role) = role {
            command.env("LOOM_ROLE", role);
        }
        let out = command
            .env("FIXTURE_VERSION", OPENCODE_V2)
            .args(["--dangerously-skip-permissions", "-p", prompt])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(78), "{stderr}");
        assert!(out.stdout.is_empty(), "the harness must never have started");
        assert!(stderr.contains("guarded"), "{stderr}");
        assert!(stderr.contains("v2.0.10"), "{stderr}");
        assert!(stderr.contains("1.x"), "{stderr}");
        assert!(stderr.contains("guardrail-parity-native.md"), "{stderr}");
        assert!(!stderr.contains("LOOM_CLI_START"), "{stderr}");
        // Refused before anything was provisioned, not after.
        assert!(!d.path().join(".loom/native-tools").exists());
    }
    // The same major, unguarded, is unaffected.
    let out = worker(d.path(), "opencode")
        .env("FIXTURE_VERSION", OPENCODE_V2)
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("arg=\"--standalone\""));
    // Pi never probes OpenCode, so its guarded launches are untouched.
    let out = worker(d.path(), "pi")
        .env("LOOM_ROLE", "builder")
        .env("FIXTURE_VERSION", OPENCODE_V2)
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // Control: the identical guarded launch on the verified major still runs.
    let out = worker(d.path(), "opencode")
        .env("LOOM_ROLE", "builder")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("arg=\"loom-worker\""), "{text}");
    assert!(text.contains("arg=\"--dir\""), "{text}");
}

#[test]
fn unrecognized_opencode_version_is_refused_before_launch_and_missing_binary_is_127() {
    let d = tempfile::tempdir().unwrap();
    for (version, exit) in [
        ("3.0.0", "0"),
        ("opencode v3.1.4", "0"),
        ("0.9.9", "0"),
        ("garbage", "0"),
        ("", "0"),
        (OPENCODE_V1, "1"),
        (OPENCODE_V2, "70"),
    ] {
        let out = worker(d.path(), "opencode")
            .env("FIXTURE_VERSION", version)
            .env("FIXTURE_VERSION_EXIT", exit)
            .args(["-p", "hello"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(78), "{version:?}: {stderr}");
        assert!(stderr.contains("1.x") && stderr.contains("2.x"), "{version:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{version:?}");
    }
    let out = worker(d.path(), "opencode")
        .env("LOOM_OPENCODE_BIN", d.path().join("missing"))
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty());
    // The probe belongs to the OpenCode arm only.
    let out = worker(d.path(), "pi")
        .env("FIXTURE_VERSION", "garbage")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn native_launches_never_see_the_parents_pipe_and_get_the_prompt_on_their_own_stdin() {
    // On OpenCode 2.x an open non-TTY stdin stalls `run` forever, silently, so
    // #8506's fix — the prompt now travels on stdin instead of argv — must
    // NEVER hand the harness the parent's own (potentially never-closed) pipe;
    // it must get Loom's own already-fully-written, EOF-terminated prompt
    // file instead. The parent MUST hand the worker a live pipe here:
    // `Command::output()` does not inherit stdin, so without it this would
    // pass even if the adapter stopped isolating stdin. The legacy runtime
    // below is the control that proves the parent's pipe was really live —
    // and its untouched `spawn-claude.sh`-style path still inherits it
    // (issue #8506 AC: "Claude-runtime spawn-claude.sh path is untouched").
    use std::process::Stdio;
    let d = tempfile::tempdir().unwrap();
    legacy(d.path(), "claude");
    let run = |runtime: &str, version: &str| {
        let mut child = worker(d.path(), runtime)
            .env("FIXTURE_VERSION", version)
            .args(["-p", "hello"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Held open across the whole run: `wait_with_output` would close it first.
        let write_end = child.stdin.take().unwrap();
        let out = child.wait_with_output().unwrap();
        drop(write_end);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    for (runtime, version) in [
        ("pi", OPENCODE_V1),
        ("opencode", OPENCODE_V1),
        ("opencode", OPENCODE_V2),
    ] {
        let text = run(runtime, version);
        // Never the parent's pipe, never `/dev/null`: a real backing file
        // carrying the exact prompt bytes (issue #8506).
        assert!(text.contains("stdin_kind=regular"), "{runtime} {version}: {text}");
        assert_eq!(stdin_of(&text), "hello", "{runtime} {version}: {text}");
    }
    let text = run("claude", OPENCODE_V1);
    assert!(text.contains("stdin_kind=pipe"), "control must see the pipe: {text}");
}

/// Issue #8506's headline acceptance criterion: a synthetic 300 KiB `CLAUDE.md`
/// pushes the expanded role prompt well past Linux's `MAX_ARG_STRLEN` (128
/// KiB) — the exact shape that used to die with `E2BIG` on every judge/curator
/// tick — and the launch must still succeed, with the harness receiving the
/// full expansion byte-for-byte on stdin, on both native harnesses.
#[test]
fn an_oversized_repo_claude_md_still_launches_and_delivers_the_prompt_byte_for_byte() {
    let d = tempfile::tempdir().unwrap();
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("guide.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    std::fs::write(roles.join("guide.md"), "Role task: $ARGUMENTS").unwrap();
    // Comfortably over the old 128 KiB argv ceiling; nowhere near the new
    // stdin-based sanity ceiling.
    let big_claude_md = "x".repeat(300 * 1024);
    std::fs::write(d.path().join("CLAUDE.md"), &big_claude_md).unwrap();
    for runtime in ["pi", "opencode"] {
        let out = worker(d.path(), runtime)
            .args(["-p", "/loom:guide 8506"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{runtime}: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        let received = stdin_of(&text);
        assert!(
            received.len() > 300 * 1024,
            "{runtime}: prompt was truncated ({} bytes)",
            received.len()
        );
        assert!(received.contains("Role task: 8506"), "{runtime}: {received}");
        assert!(
            received.contains(&big_claude_md),
            "{runtime}: CLAUDE.md content was not delivered intact"
        );
    }
}

/// #8506 fix step 2 (the pre-exec size check): an expansion so large it
/// crosses the belt-and-suspenders sanity ceiling must fail BEFORE `exec`
/// with a classified, actionable error — never a bare OS error — naming the
/// total size, the limit, and the offending source file, while keeping the
/// same exit code (`126`) a genuine `exec`-time launch failure would report.
#[test]
fn a_pathological_prompt_fails_closed_with_a_classified_size_error() {
    let d = tempfile::tempdir().unwrap();
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("guide.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    std::fs::write(roles.join("guide.md"), "Role task: $ARGUMENTS").unwrap();
    // Comfortably over `prompt::MAX_PROMPT_BYTES` (8 MiB).
    std::fs::write(d.path().join("CLAUDE.md"), "x".repeat(9 * 1024 * 1024)).unwrap();
    let out = worker(d.path(), "pi")
        .args(["-p", "/loom:guide 8506"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(126), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "the harness must never have started");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("bytes"), "{stderr}");
    assert!(stderr.contains("limit"), "{stderr}");
    assert!(stderr.contains("CLAUDE.md"), "{stderr}");
}

#[test]
fn per_role_binding_is_shared_with_native_dispatch() {
    let d = tempfile::tempdir().unwrap();
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("guide.json"), r#"{"runtimeRequirements":[]}"#).unwrap();
    config(
        d.path(),
        serde_json::json!({"runtimes":{"default":"claude","roles":{"guide":"opencode"}}}),
    );
    let out = worker(d.path(), "claude")
        .env_remove("LOOM_RUNTIME")
        .env("LOOM_ROLE", "guide")
        .env_remove("LOOM_RUNTIME_GUIDE")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("runtime=opencode"));
    let out = worker(d.path(), "opencode")
        .env("LOOM_ROLE", "guide")
        .env("LOOM_RUNTIME_GUIDE", "pi")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("runtime=pi"));
}

#[test]
fn credential_aliases_are_profile_data_and_never_argv_or_logs() {
    let d = tempfile::tempdir().unwrap();
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"test","modelProfiles":{"test":{"model":"m","providers":{"pi":"p","opencode":"p"},"credentialEnv":"LOOM_TEST_PROVIDER_SECRET","credentialTargets":{"pi":"LOOM_TEST_HARNESS_SECRET","opencode":"LOOM_TEST_HARNESS_SECRET"}}}}}),
    );
    for runtime in ["pi", "opencode"] {
        let out = worker(d.path(), runtime)
            .env("LOOM_TEST_PROVIDER_SECRET", "fake-test-secret")
            .args(["-p", "hello"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("credential_alias_matches=true"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("fake-test-secret"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("fake-test-secret"));
    }
}

fn builder_role(root: &std::path::Path) {
    let roles = root.join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("builder.json"), "{}").unwrap();
}
fn native_config(text: &str) -> serde_json::Value {
    serde_json::from_str(
        text.lines()
            .find_map(|s| s.strip_prefix("native_config="))
            .unwrap(),
    )
    .unwrap()
}
fn profile_check(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    c.args(["worker", "profile-check"])
        .args(args)
        .current_dir(root)
        .env("LOOM_WORKSPACE", root)
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        // Never let a pool report depend on the operator's real
        // `~/.loom/api-keys` (#8401): this binary is not `cfg(test)`, so the
        // in-crate refusal does not apply to it.
        .env("LOOM_SHARED_API_KEYS_DIR", "")
        .env_remove("AWS_PROFILE")
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS")
        .env_remove("GOOGLE_CLOUD_PROJECT")
        .env_remove("VERTEX_LOCATION")
        .env_remove("CEREBRAS_API_KEY")
        .env_remove("GEMINI_API_KEY");
    c.output().unwrap()
}

#[test]
fn credential_env_accepts_the_legacy_string_form_and_a_required_array() {
    let d = tempfile::tempdir().unwrap();
    // String form: unchanged, and still optional so a CLI login keeps working.
    let out = worker(d.path(), "pi")
        .env_remove("ZAI_API_KEY")
        .args(["--profile", "zai-flash", "-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("glm-5.3-flash"));
    // Array form: every declared variable is mapped onto the harness's names.
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"multi","modelProfiles":{"multi":{"model":"m","providers":{"pi":"p"},"credentialEnv":["LOOM_TEST_ONE","LOOM_TEST_TWO"],"credentialTargets":{"pi":{"LOOM_TEST_ONE":"HARNESS_ONE","LOOM_TEST_TWO":"HARNESS_TWO"}}}}}}),
    );
    let out = worker(d.path(), "pi")
        .env("LOOM_TEST_ONE", "first-value")
        .env("LOOM_TEST_TWO", "second-value")
        .env("FIXTURE_PRINT_ENV", "HARNESS_ONE,HARNESS_TWO")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("child_env HARNESS_ONE=first-value"), "{text}");
    assert!(text.contains("child_env HARNESS_TWO=second-value"), "{text}");
    // The bundled examples are part of the schema surface: all of them must load.
    for name in [
        "zai-flash",
        "quick-cerebras",
        "quick-flash",
        "example-bedrock",
        "example-vertex",
        "example-openai-compatible",
    ] {
        let out = profile_check(d.path(), &[name]);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!("profile: {name}")),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn bedrock_profile_injects_provider_options_and_maps_every_variable() {
    let d = tempfile::tempdir().unwrap();
    builder_role(d.path());
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"bedrock","modelProfiles":{"bedrock":{"model":"m","providers":{"opencode":"amazon-bedrock"},"credentialEnv":["AWS_PROFILE","LOOM_TEST_BEDROCK_TOKEN"],"credentialTargets":{"opencode":{"AWS_PROFILE":"AWS_PROFILE","LOOM_TEST_BEDROCK_TOKEN":"AWS_BEARER_TOKEN_BEDROCK"}},"providerOptions":{"opencode":{"region":"us-east-1"}}}}}}),
    );
    let log = d.path().join("worker.log");
    let out = worker(d.path(), "opencode")
        .env("LOOM_ROLE", "builder")
        .env("AWS_PROFILE", "loom-trial")
        .env("LOOM_TEST_BEDROCK_TOKEN", "fake-bedrock-bearer-token")
        .env("FIXTURE_NATIVE_CONFIG", "1")
        .env("FIXTURE_PRINT_ENV", "AWS_PROFILE,AWS_BEARER_TOKEN_BEDROCK")
        .args(["--log", log.to_str().unwrap(), "-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // `--log` merges the launch record and the child's own streams into one file.
    let text = std::fs::read_to_string(&log).unwrap();
    let config = native_config(&text);
    assert_eq!(config["provider"]["amazon-bedrock"]["options"]["region"], "us-east-1");
    assert!(text.contains("child_env AWS_PROFILE=loom-trial"), "{text}");
    assert!(
        text.contains("child_env AWS_BEARER_TOKEN_BEDROCK=fake-bedrock-bearer-token"),
        "{text}"
    );
    // The launch record names harness/provider/model/effort, never a credential.
    let record = text.lines().find(|l| l.contains("LOOM_LAUNCH")).unwrap();
    for secret in ["fake-bedrock-bearer-token", "loom-trial"] {
        assert!(!record.contains(secret), "{record}");
        assert!(!config.to_string().contains(secret), "{config}");
    }
}

#[test]
fn custom_provider_definition_keeps_the_key_in_env_indirection_form() {
    let d = tempfile::tempdir().unwrap();
    builder_role(d.path());
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"openweights","modelProfiles":{"openweights":{"model":"m","providers":{"opencode":"loom-openweights"},"credentialEnv":["LOOM_TEST_OPENWEIGHTS_KEY"],"credentialTargets":{"opencode":{"LOOM_TEST_OPENWEIGHTS_KEY":"LOOM_TEST_OPENWEIGHTS_KEY"}},"providerDefinition":{"opencode":{"npm":"@ai-sdk/openai-compatible","options":{"baseURL":"https://example.invalid/v1","apiKey":"{env:LOOM_TEST_OPENWEIGHTS_KEY}"},"models":{"m":{}}}}}}}}),
    );
    for guarded in [true, false] {
        let mut command = worker(d.path(), "opencode");
        if guarded {
            command.env("LOOM_ROLE", "builder");
        }
        let out = command
            .env("LOOM_TEST_OPENWEIGHTS_KEY", "fake-openweights-secret-key")
            .env("FIXTURE_NATIVE_CONFIG", "1")
            .args(["-p", "hello"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8_lossy(&out.stdout);
        let injected = text
            .lines()
            .find(|s| s.starts_with("native_config="))
            .unwrap();
        let config = native_config(&text);
        let provider = &config["provider"]["loom-openweights"];
        assert_eq!(provider["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(provider["options"]["apiKey"], "{env:LOOM_TEST_OPENWEIGHTS_KEY}");
        assert_eq!(provider["options"]["baseURL"], "https://example.invalid/v1");
        assert!(provider["models"]["m"].is_object(), "{config}");
        // The exact injected string must never carry the literal key.
        assert!(!injected.contains("fake-openweights-secret-key"), "{injected}");
    }
}

#[test]
fn unset_or_embedded_credentials_fail_closed_before_launch() {
    let d = tempfile::tempdir().unwrap();
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"partial","modelProfiles":{"partial":{"model":"m","providers":{"opencode":"p"},"credentialEnv":["LOOM_TEST_PRESENT","LOOM_TEST_ABSENT_A","LOOM_TEST_ABSENT_B"],"credentialTargets":{"opencode":{"LOOM_TEST_PRESENT":"HARNESS_KEY"}}}}}}),
    );
    let out = worker(d.path(), "opencode")
        .env("LOOM_TEST_PRESENT", "fake-present-value")
        .env_remove("LOOM_TEST_ABSENT_A")
        .env_remove("LOOM_TEST_ABSENT_B")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(78));
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("LOOM_TEST_ABSENT_A"), "{text}");
    assert!(text.contains("LOOM_TEST_ABSENT_B"), "{text}");
    assert!(!text.contains("fake-present-value"), "{text}");
    assert!(out.stdout.is_empty());
    // A credential VALUE pasted into provider configuration is also fail-closed.
    config(
        d.path(),
        serde_json::json!({"runtimes":{"defaultModelProfile":"leaky","modelProfiles":{"leaky":{"model":"m","providers":{"opencode":"p"},"credentialEnv":["LOOM_TEST_PRESENT"],"providerOptions":{"opencode":{"apiKey":"fake-present-value"}}}}}}),
    );
    let out = worker(d.path(), "opencode")
        .env("LOOM_TEST_PRESENT", "fake-present-value")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&out.stderr).contains("{env:LOOM_TEST_PRESENT}"));
}

#[test]
fn profile_check_reports_resolvability_without_spawning() {
    let d = tempfile::tempdir().unwrap();
    let out = profile_check(d.path(), &["example-bedrock"]);
    assert_eq!(out.status.code(), Some(78));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("harness opencode: provider amazon-bedrock"), "{text}");
    assert!(text.contains("providerOptions: region"), "{text}");
    assert!(text.contains("unresolvable, set AWS_PROFILE"), "{text}");
    let mut c = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    let out = c
        .args(["worker", "profile-check", "example-bedrock"])
        .current_dir(d.path())
        .env("LOOM_WORKSPACE", d.path())
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .env("AWS_PROFILE", "loom-trial")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(String::from_utf8_lossy(&out.stdout).contains("status: resolvable"));
    // The lenient string form stays resolvable without the variable exported.
    let out = profile_check(d.path(), &["zai-flash"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(String::from_utf8_lossy(&out.stdout).contains("harness pi: provider zai"));
    let out = profile_check(d.path(), &["example-vertex", "--runtime", "pi"]);
    assert_eq!(out.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no provider binding"));
    let out = profile_check(d.path(), &["no-such-profile"]);
    assert_eq!(out.status.code(), Some(78));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown model profile"));
}

// Bundled quick-tap preset coverage (`quick-cerebras`, `quick-flash`, issue
// #8711) lives in the sibling `worker_spawn_quick_tap.rs`, not here.

#[test]
fn malformed_profile_selection_does_not_fall_back_to_a_billable_default() {
    let d = tempfile::tempdir().unwrap();
    for value in [
        serde_json::json!({"defaultModelProfile":12}),
        serde_json::json!({"modelProfiles":[]}),
        serde_json::json!({"defaultModelProfile":"unknown"}),
    ] {
        config(d.path(), serde_json::json!({"runtimes":value}));
        let out = worker(d.path(), "pi")
            .args(["-p", "hello"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(78));
        assert!(out.stdout.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn legacy_argv_preserves_non_utf8_bytes() {
    use std::os::unix::ffi::OsStringExt;
    let d = tempfile::tempdir().unwrap();
    legacy(d.path(), "claude");
    let arg = std::ffi::OsString::from_vec(b"filename-\xff".to_vec());
    let out = worker(d.path(), "claude").arg(&arg).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("arg={arg:?}")));
}

/// Above Linux's maximum `pid_max` (2^22), so never a live process: a stale
/// session pid a caller may have left in the environment.
const NO_SUCH_PID: &str = "4999999";

/// One tool process the fixture ran under a launch (#15455): the two session
/// markers it inherited, each with whether the process it named was alive.
struct ToolCall {
    runner: u32,
    /// `(marker, value, alive)`.
    markers: Vec<(String, String, bool)>,
    /// Whether the previous tool's process still existed when this one ran.
    prev_alive: bool,
}

/// The `tool_*` lines of one launch, in order.
fn tool_calls(stdout: &str) -> Vec<ToolCall> {
    let mut calls: Vec<ToolCall> = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("tool_runner pid=") {
            calls.push(ToolCall {
                runner: rest.parse().unwrap(),
                markers: Vec::new(),
                prev_alive: false,
            });
        } else if let Some(rest) = line.strip_prefix("tool_markers ") {
            let markers = &mut calls
                .last_mut()
                .expect("tool_runner precedes tool_markers")
                .markers;
            *markers = rest
                .split(' ')
                .map(|marker| {
                    let (key, value) = marker.split_once('=').expect("key=value");
                    let (pid, alive) = value.rsplit_once(':').expect("pid:alive");
                    (key.to_string(), pid.to_string(), alive == "true")
                })
                .collect();
        } else if let Some(rest) = line.strip_prefix("tool_prev_alive=") {
            calls
                .last_mut()
                .expect("tool_runner precedes tool_prev_alive")
                .prev_alive = rest == "true";
        }
    }
    calls
}

/// The pid of the launch that ran the `tool_*` lines of `stdout`, which
/// exactly `calls` tool processes saw through both session markers, alive
/// (#15455). The launcher execs the harness, so the launch pid is the
/// harness's own.
fn one_live_launch_owner(stdout: &str, calls: usize) -> String {
    let launch_pid = stdout
        .lines()
        .find_map(|line| line.strip_prefix("pid="))
        .unwrap()
        .to_string();
    let tools = tool_calls(stdout);
    assert_eq!(tools.len(), calls, "{stdout}");
    for tool in &tools {
        assert_ne!(tool.runner.to_string(), launch_pid, "{stdout}");
        assert_eq!(
            tool.markers,
            [
                ("LOOM_NATIVE_WORKER_PID".to_string(), launch_pid.clone(), true),
                ("LOOM_AGENT_SESSION_PID".to_string(), launch_pid.clone(), true),
            ],
            "{stdout}"
        );
    }
    launch_pid
}

#[test]
fn guarded_opencode_pins_auxiliary_models_preserves_provider_and_worker_identity() {
    let d = tempfile::tempdir().unwrap();
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("builder.json"), "{}").unwrap();
    let out = worker(d.path(), "opencode")
        .env("LOOM_ROLE", "builder")
        .env(
            "OPENCODE_CONFIG_CONTENT",
            r#"{"small_model":"anthropic/stale","provider":{"private":{"name":"fixture"}}}"#,
        )
        .env("FIXTURE_NATIVE_CONFIG", "1")
        // #15455: two successive tool processes, under a stale session pid.
        .env("LOOM_AGENT_SESSION_PID", NO_SUCH_PID)
        .env("FIXTURE_TOOL_CALLS", "2")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let config: serde_json::Value = serde_json::from_str(
        text.lines()
            .find_map(|s| s.strip_prefix("native_config="))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(config["small_model"], "zai-coding-plan/glm-5.3-flash");
    assert_eq!(config["agent"]["loom-worker"]["model"], config["small_model"]);
    assert_eq!(config["provider"]["private"]["name"], "fixture");
    assert_eq!(config["permission"]["*"], "deny");
    assert!(text.contains("native_worker_pid_matches=true"));
    // #15455: the launch pid is the session owner. The launcher execs the
    // harness, so it is the harness's own pid; it overwrites the stale
    // caller value in the harness and in every tool process it runs.
    let launch_pid = one_live_launch_owner(&text, 2);
    assert_ne!(launch_pid, NO_SUCH_PID);
    assert!(text.contains(&format!("native_session_pid={launch_pid}")), "{text}");
    // The first tool's process was gone by the time the second ran, while
    // the owner both name was still alive.
    let tools = tool_calls(&text);
    assert!(!tools[0].prev_alive, "{text}");
    assert!(!tools[1].prev_alive, "{text}");
}

/// #8448: a guarded launch whose native JSON stream never actually used a
/// `loom_*` tool must be classified as a failed launch, independent of exit
/// code — exercised through the real `spawn-worker` seam via the fake-CLI
/// fixture, not just a unit test of the classifier in isolation. The
/// role-runner side of the same verdict (exit-0 `Success` demoted to
/// `Failure`) is covered by `role_runner::toolless_launch::tests`.
#[test]
fn a_toolless_guarded_completion_is_classified_as_a_failed_launch() {
    use loom_daemon::worker_spawn::launch_outcome::classify_native_stream;
    let d = tempfile::tempdir().unwrap();
    let roles = d.path().join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("builder.json"), "{}").unwrap();
    let run = |stream: &str| {
        let log = d.path().join(format!("{stream}.log"));
        let out = worker(d.path(), "pi")
            .env("LOOM_ROLE", "builder")
            .env("FIXTURE_NATIVE_STREAM", stream)
            .args(["--log", log.to_str().unwrap(), "-p", "hello"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        std::fs::read_to_string(log).unwrap()
    };
    // The exact receipt: exit 0, yet the classifier must still call it failed
    // — and it must be the ACTIONABLE form of the verdict (the stream was
    // read: `events > 0`), not the trivially-true "no opinion" one.
    let toolless = classify_native_stream(&run("toolless"));
    assert_eq!(toolless.loom_tool_uses, 0);
    assert_eq!(toolless.step_finishes, 0);
    assert!(toolless.observed_a_toolless_run());
    // Control: an otherwise-identical launch that DID use a loom_* tool is not.
    let used = classify_native_stream(&run("used"));
    assert_eq!(used.loom_tool_uses, 1);
    assert!(!used.observed_a_toolless_run());
}

/// #14634: a known launcher preflight rejection carries the typed
/// `# LOOM_LAUNCH_REJECTED` marker (exit 78 + boundary stage) on the same
/// stream the step log captures, names the runtime it resolved before
/// rejecting, and never reaches the harness: stdout stays empty (the fake
/// harness's own sentinel — every real launch prints its argv there).
#[test]
fn a_rejected_preflight_writes_the_typed_marker_and_never_launches() {
    let d = tempfile::tempdir().unwrap();
    // Worker-options rejection (an unsupported flag fails the argv parser).
    let out = worker(d.path(), "pi")
        .args(["-p", "hello", "--api-key", "never-print-this"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(78), "{stderr}");
    assert!(
        stderr.contains("# LOOM_LAUNCH_REJECTED code=78 stage=worker_options"),
        "{stderr}"
    );
    assert!(!stderr.contains("never-print-this"));
    // An argv-parse rejection precedes the launch record by contract (the
    // parser cannot have read `--log` yet); the record itself is asserted on
    // the post-parse rejections below.
    assert!(
        out.stdout.is_empty(),
        "the harness never ran: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );

    // Runner-missing rejection: a legacy runtime with no spawn script.
    let out = worker(d.path(), "grail")
        .args(["-p", "hello"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(78), "{stderr}");
    assert!(
        stderr.contains("# LOOM_LAUNCH_REJECTED code=78 stage=runner_missing"),
        "{stderr}"
    );
    let resolved_at = stderr
        .find("# LOOM_RUNTIME_RESOLVED runtime=grail")
        .expect("resolved runtime recorded");
    let rejected_at = stderr.find("# LOOM_LAUNCH_REJECTED").unwrap();
    assert!(
        resolved_at < rejected_at,
        "the resolved runtime precedes the rejection: {stderr}"
    );
    assert!(out.stdout.is_empty());

    // A missing harness binary is 127 (spawn mechanics, not preflight): no
    // rejection marker, or the step end would classify a post-start-shaped
    // failure as a preflight rejection.
    let out = worker(d.path(), "pi")
        .env("LOOM_PI_BIN", d.path().join("missing"))
        .args(["-p", "hello"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(127), "{stderr}");
    assert!(!stderr.contains("LOOM_LAUNCH_REJECTED"), "{stderr}");
}

/// A version handler can itself exit 126/127. Only a failed exec gets
/// those statuses at the launcher boundary, whether the probe is scoped or plain.
#[cfg(target_os = "linux")]
#[test]
fn opencode_distinguishes_exec_errors_from_version_handler_exits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let broken = root.join("opencode-broken");
    exec_support::write_executable(&broken, "#!/no-such-opencode-interpreter\n");
    let denied = root.join("opencode-denied");
    // A directory cannot serve as the script's interpreter (EACCES).
    exec_support::write_executable(&denied, "#!/\n");
    for scoped in [false, true] {
        let launch = || {
            let mut cmd = worker(root, "opencode");
            if scoped {
                worker_scope::scoped_worker(root, cmd)
            } else {
                cmd.env("LOOM_AGENT_SCOPE", "0");
                cmd
            }
        };
        for code in ["126", "127"] {
            let out = launch()
                .env("FIXTURE_VERSION_EXIT", code)
                .args(["-p", "hello"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(78),
                "scoped={scoped} version exit={code}: {stderr}"
            );
            assert!(
                stderr.contains("# LOOM_LAUNCH_REJECTED code=78 stage=cli_qualification"),
                "{stderr}"
            );
        }
        for (bin, code) in [(&broken, 127), (&denied, 126)] {
            let out = launch()
                .env("LOOM_OPENCODE_BIN", bin)
                .args(["-p", "hello"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(code), "scoped={scoped}: {stderr}");
            assert!(!stderr.contains("LOOM_LAUNCH_REJECTED"), "{stderr}");
        }
        let out = launch().args(["-p", "hello"]).output().unwrap();
        assert!(
            out.status.success(),
            "scoped={scoped}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let scopes = std::fs::read_to_string(root.join("scopes")).unwrap();
    assert_eq!(
        scopes
            .lines()
            .filter(|s| s.starts_with("loom-agent-probe-"))
            .count(),
        5,
        "{scopes}"
    );
}

/// #14634: the OpenCode CLI-qualification guard (an unqualified major, or a
/// version probe that fails) is a typed preflight boundary, so the recurrence
/// receipt can name it instead of `unclassified`.
#[test]
fn an_unqualified_opencode_cli_refuses_at_the_cli_qualification_stage() {
    let d = tempfile::tempdir().unwrap();
    // A version the launcher cannot qualify (unsupported major), and a
    // version probe that fails outright.
    for (version, exit) in [("3.0.0", "0"), (OPENCODE_V1, "1")] {
        let out = worker(d.path(), "opencode")
            .env("FIXTURE_VERSION", version)
            .env("FIXTURE_VERSION_EXIT", exit)
            .args(["-p", "hello"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(78), "{version:?}: {stderr}");
        assert!(
            stderr.contains("# LOOM_LAUNCH_REJECTED code=78 stage=cli_qualification"),
            "{version:?}: {stderr}"
        );
        assert!(stderr.contains("# LOOM_RUNTIME_RESOLVED runtime=opencode"), "{stderr}");
        assert!(out.stdout.is_empty(), "{version:?}");
    }
    // The guarded-2.x refusal (no live guarded-canary receipt) is the same
    // typed boundary — the shape the observed exit-78 receipts could not
    // name.
    let d2 = tempfile::tempdir().unwrap();
    builder_role(d2.path());
    std::fs::write(d2.path().join(".loom/roles/builder.md"), "Role task: $ARGUMENTS").unwrap();
    let out = worker(d2.path(), "opencode")
        .env("FIXTURE_VERSION", OPENCODE_V2)
        .args([
            "--dangerously-skip-permissions",
            "-p",
            "/loom:builder 14634",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(78), "{stderr}");
    assert!(
        stderr.contains("# LOOM_LAUNCH_REJECTED code=78 stage=cli_qualification"),
        "{stderr}"
    );
    assert!(out.stdout.is_empty());
}

/// #14634: the two launch arguments a native model profile can refuse — a
/// reasoning effort outside its `allowedEfforts`, and a bare model that
/// differs from its own — are typed preflight boundaries of their own, so a
/// recurrence's receipt names the refused argument instead of the coarse
/// `profile_selection` (every Builder refusal the issue tracked carried the
/// effort one). Every other selection failure — here an unknown profile name
/// — keeps the coarse token. The harness never runs, and the marker is the
/// typed token alone: the free-form diagnostic stays on its own stderr line.
#[test]
fn an_effort_or_model_a_profile_refuses_is_a_typed_preflight_boundary() {
    let d = tempfile::tempdir().unwrap();
    let cases = [
        (
            vec!["--effort", "xhigh"],
            "profile_selection_effort",
            "reasoning effort is unsupported by the selected model profile",
        ),
        (
            vec!["--model", "sonnet"],
            "profile_selection_model",
            "bare model differs from the selected profile",
        ),
        (
            vec!["--profile", "no-such-profile"],
            "profile_selection",
            "unknown model profile `no-such-profile`",
        ),
    ];
    for (args, stage, diagnostic) in cases {
        let out = worker(d.path(), "opencode")
            .args(args)
            .args(["-p", "hello"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(78), "{stage}: {stderr}");
        let marker = format!("# LOOM_LAUNCH_REJECTED code=78 stage={stage}");
        let line = stderr
            .lines()
            .find(|l| l.contains("# LOOM_LAUNCH_REJECTED"))
            .unwrap_or_else(|| panic!("no rejection marker: {stderr}"));
        assert_eq!(line, marker, "the marker is the typed token, nothing else");
        assert!(stderr.contains(diagnostic), "{stage}: the diagnostic stays on stderr");
        assert!(stderr.contains("# LOOM_RUNTIME_RESOLVED runtime=opencode"), "{stage}: {stderr}");
        assert!(
            out.stdout.is_empty(),
            "{stage}: the harness never ran: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[path = "worker_spawn/cargo_debuginfo.rs"]
mod cargo_debuginfo;
#[path = "worker_spawn/excluded_roles.rs"]
mod excluded_roles;
#[path = "worker_spawn/native_sweep.rs"]
mod native_sweep;
#[path = "worker_spawn/prompt_modifier.rs"]
mod prompt_modifier;
// #15455: the self-claim lease lifecycle needs bash and the lease scripts.
#[cfg(unix)]
#[path = "worker_spawn/session_lease.rs"]
mod session_lease;

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;

/// #15252: a `runtimes.modelProfileOverrides` entry changes the launched model
/// of a bundled profile with no release, while the bundled `excludedRoles`
/// still refuses Judge and Curator.
#[test]
fn a_model_profile_override_changes_the_launched_model_and_keeps_excluded_roles() {
    let d = tempfile::tempdir().unwrap();
    config(
        d.path(),
        serde_json::json!({"runtimes": {"modelProfileOverrides": {"zai-full": {"model": "glm-5.4"}}}}),
    );
    let out = worker(d.path(), "opencode")
        .args(["--profile", "zai-full", "-p", "hello"])
        .env("ZAI_API_KEY", "test-not-a-secret")
        .env("ZHIPU_API_KEY", "test-not-a-secret")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("\"model\":\"glm-5.4\""), "{stderr}");
    assert!(!stderr.contains("glm-5.3"), "{stderr}");

    // (Judge/Curator refusal under an override: `worker_spawn/excluded_roles.rs`.)
    let check = profile_check(d.path(), &["zai-full"]);
    assert!(check.status.success(), "{}", String::from_utf8_lossy(&check.stdout));
    let text = String::from_utf8_lossy(&check.stdout);
    assert!(text.contains("model: glm-5.4 (source: committed)"), "{text}");
}

#[test]
fn an_invalid_model_profile_override_fails_closed_at_78() {
    let d = tempfile::tempdir().unwrap();
    for (bad, expect) in [
        (
            serde_json::json!({"zai-full": {"excludedRoles": []}}),
            "never replaced or reduced",
        ),
        (serde_json::json!({"zai-full": {"providers": {}}}), "unknown override key"),
        (serde_json::json!({"made-up": {"model": "m"}}), "not a bundled model profile"),
    ] {
        config(d.path(), serde_json::json!({"runtimes": {"modelProfileOverrides": bad}}));
        let out = worker(d.path(), "opencode")
            .args(["--profile", "zai-full", "-p", "hello"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(78), "{}", String::from_utf8_lossy(&out.stderr));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expect), "{expect}: {stderr}");
        let check = profile_check(d.path(), &["zai-full"]);
        assert_eq!(check.status.code(), Some(78));
    }
}

/// #15252: `worker profile-check` names the effective model and the tier that
/// decided it, and a higher tier's override beats a lower one.
#[test]
fn profile_check_reports_the_effective_model_and_its_source_tier() {
    let d = tempfile::tempdir().unwrap();
    let source_line = |root: &std::path::Path| {
        let out = profile_check(root, &["zai-full"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find(|l| l.starts_with("model: "))
            .unwrap()
            .to_string()
    };
    assert_eq!(source_line(d.path()), "model: glm-5.3 (source: bundled)");

    config(
        d.path(),
        serde_json::json!({"runtimes": {"modelProfileOverrides": {"zai-full": {"model": "glm-5.4"}}}}),
    );
    assert_eq!(source_line(d.path()), "model: glm-5.4 (source: committed)");

    std::fs::create_dir_all(d.path().join(".loom-local")).unwrap();
    std::fs::write(
        d.path().join(".loom-local/local.json"),
        r#"{"runtimes":{"modelProfileOverrides":{"zai-full":{"model":"glm-5.5"}}}}"#,
    )
    .unwrap();
    assert_eq!(source_line(d.path()), "model: glm-5.5 (source: local)");

    // A higher tier's explicit null clears the field; the lower tier shows through.
    std::fs::write(
        d.path().join(".loom-local/local.json"),
        r#"{"runtimes":{"modelProfileOverrides":{"zai-full":{"model":null}}}}"#,
    )
    .unwrap();
    assert_eq!(source_line(d.path()), "model: glm-5.3 (source: bundled)");
}

#[test]
#[cfg(unix)]
fn replay_qualification_refuses_before_launch_for_either_role() {
    use std::os::unix::fs::PermissionsExt;
    let stage = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // The supervisor supplies a clean environment, including PATH. Keep the
    // suite's live-forge guard in that environment and check it stayed cold.
    live_gh_guard::write_stub(stage.path()).unwrap();
    let gh_calls = stage.path().join("gh-calls");
    let cli = stage.path().join("codex");
    std::fs::write(&cli, "#!/bin/sh\ntouch \"$HOME/cli-ran\"\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths([stage.path(), "/usr/bin".as_ref(), "/bin".as_ref()]).unwrap();
    replay_bundle::unpack(stage.path());
    let selector = stage.path().join("scripts/spawn-worker.sh");
    for (role, mode, extra, expected) in [
        ("builder", "qualify-v1", None, "replay qualification:"),
        (
            "judge",
            "qualify-v1",
            Some("--dangerously-skip-permissions"),
            "replay qualification:",
        ),
        ("judge", "unknown-fixture-mode", None, "unsupported replay mode"),
        ("builder", "qualify-v1", Some("--config"), "unsupported replay worker arguments"),
        ("builder", "admit-v1", None, "replay admission:"),
        ("judge", "admit-v1", Some("--dangerously-skip-permissions"), "replay admission:"),
        ("builder", "admit-v1", Some("--config"), "unsupported replay worker arguments"),
    ] {
        let out = Command::new(&selector)
            .env_clear()
            .env("PATH", &path)
            .env(live_gh_guard::LOG_ENV, &gh_calls)
            .env("HOME", stage.path())
            .env("LOOM_DAEMON_SELF_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("LOOM_RUNTIME", "codex")
            .env("LOOM_ROLE", role)
            .env("LOOM_2AM_REPLAY", mode)
            .args(["-p", "qualification fixture"])
            .args(extra)
            .current_dir(stage.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(78));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("unknown-fixture-mode"));
        assert!(out.stdout.is_empty());
        assert!(!stage.path().join("cli-ran").exists());
        assert!(!gh_calls.exists());
    }
}

/// #17836: z.ai coding-plan launches raise OpenCode's 32000 per-message output
/// cap, however the model was chosen; every other launch is left alone.
#[test]
fn opencode_zai_coding_plan_launches_raise_the_output_token_cap() {
    const KEY: &str = "OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX";
    let d = tempfile::tempdir().unwrap();
    let launch = |runtime: &str, args: &[&str], inherited: Option<&str>| {
        let mut c = worker(d.path(), runtime);
        c.env_remove(KEY).env("FIXTURE_PRINT_ENV", KEY).args(args);
        if let Some(value) = inherited {
            c.env(KEY, value);
        }
        let out = c.args(["-p", "hello"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let carries = |text: &str, value: &str| {
        let want = format!("child_env {KEY}={value}");
        assert!(text.lines().any(|line| line == want), "want {want:?} in {text}");
    };

    // The bundled default profile, and a qualified pin that skips profiles.
    carries(&launch("opencode", &[], None), "65536");
    carries(&launch("opencode", &["--model", "zai-coding-plan/glm-5.4"], None), "65536");
    // Another provider, and another harness on the same z.ai profile.
    carries(&launch("opencode", &["--model", "example/model-v2"], None), "");
    carries(&launch("pi", &[], None), "");
    // An explicit value in the launching environment is not overwritten.
    carries(&launch("opencode", &[], Some("48000")), "48000");

    config(
        d.path(),
        serde_json::json!({"runtimes": {"modelProfileOverrides": {"zai-full": {"model": "glm-5.4"}}}}),
    );
    let text = launch("opencode", &["--profile", "zai-full"], None);
    assert!(text.contains("arg=\"zai-coding-plan/glm-5.4\""), "{text}");
    carries(&text, "65536");
}
