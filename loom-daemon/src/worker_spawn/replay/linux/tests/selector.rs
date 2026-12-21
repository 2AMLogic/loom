use super::*;
use crate::cli::{whole_cli_parse::try_parse_cli, Commands};
use crate::worker_spawn::{child_env, prepare_worker, LaunchStage};
use std::ffi::OsStr;

const PROMPT: &str = "/loom:builder 17\nsecond line\n\n";

// The packaged selector forwards its actual argv to the test binary. Inspect
// the child at the final verification boundary and stop there. The fixture
// supplies a signed record, not a live AppArmor stage.
fn inspect_preflight(dir: &Path) {
    let argv = fs::read_to_string(dir.join("argv")).unwrap();
    let mut args = vec!["loom-daemon"];
    args.extend(argv.strip_suffix('\0').unwrap().split('\0'));
    let cli = try_parse_cli(&args).unwrap();
    let Some(Commands::SpawnWorker(args)) = cli.command else {
        panic!("expected spawn-worker")
    };
    let record = authenticate(
        memfd(&fs::read(dir.join("envelope")).unwrap(), true),
        &SigningKey::from_bytes(&[17; 32]).verifying_key(),
    )
    .unwrap();
    let role = record.role.clone();
    let scripts = record.scripts().unwrap().to_owned();
    assert_eq!(args.scripts_dir.as_deref(), Some(scripts.as_path()));
    let proof = crate::worker_spawn::replay::ReplayProof {
        inner: Launch {
            record,
            scripts,
            worker_args: args.args.clone(),
        },
    };
    // The test binary installs its live-forge guard on PATH at startup.
    // Preserve the entire selector input, including that guard.
    let selector_path = std::env::var_os("PATH").unwrap();
    let prepared =
        prepare_worker(args, proof.workspace(), Some(&role), None, None, &mut None, Some(&proof))
            .unwrap();
    let command = &prepared.command;
    assert_eq!(child_env(command, "PATH"), Some(selector_path));
    assert_eq!(
        child_env(command, "LOOM_ACCOUNT_NAME").as_deref(),
        Some(OsStr::new(proof.account()))
    );
    assert_eq!(
        child_env(command, "CODEX_HOME").as_deref(),
        Some(proof.inner.record.codex_home.path.as_os_str())
    );
    assert!(child_env(command, "FIXTURE_POOL_KEY").is_none());
    assert_eq!(Path::new(command.get_program()), proof.inner.record.adapter.path);
    assert!(command
        .get_args()
        .eq([OsStr::new("-p"), OsStr::new(PROMPT)]));
    // Preparing a command does not authorize exec. Outside the signed stage
    // the real last check still refuses this exact command.
    let error = prepared.launch().unwrap_err();
    assert_eq!(error.stage, Some(LaunchStage::Containment));
    assert_eq!(error.code, 78);
    // The default shim really is available in this process; the selector
    // left it out of the command because this launch already has a proof.
    assert!(crate::agent_gh::front_dir().is_some());
}

#[test]
fn packaged_selector_preserves_reserved_inputs_through_preflight() {
    const CHILD: &str = "LOOM_FIXTURE_REPLAY_PREFLIGHT";
    if let Some(dir) = std::env::var_os(CHILD) {
        inspect_preflight(Path::new(&dir));
        return;
    }
    let mut stage = Stage::new();
    let dir = stage.temp.path();
    let defaults = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let installed = stage.clone.join(".loom");
    fs::create_dir_all(installed.join("roles")).unwrap();
    fs::create_dir_all(installed.join("runtimes")).unwrap();
    symlink(&stage.scripts, installed.join("scripts")).unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(defaults.join("runtimes/codex.json")).unwrap()).unwrap();
    manifest["credentialPool"] = json!("fixture");
    manifest["credentialEnv"] = json!("FIXTURE_POOL_KEY");
    fs::write(installed.join("runtimes/codex.json"), manifest.to_string()).unwrap();
    let pool = dir.join("pool/fixture");
    fs::create_dir_all(&pool).unwrap();

    // agent_gh only installs a shim for an executable named loom-daemon.
    let exe = std::env::current_exe().unwrap();
    let bin = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
    let daemon = bin.path().join("loom-daemon");
    fs::hard_link(&exe, &daemon).unwrap();
    let driver = dir.join("selector-driver");
    fs::write(
        &driver,
        r#"#!/bin/sh
set -eu
printf '%s\0' "$@" > "$LOOM_FIXTURE_REPLAY_PREFLIGHT/argv"
exec "$FIXTURE_TEST_BIN" --exact "$FIXTURE_TEST_NAME"
"#,
    )
    .unwrap();
    fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
    let thread = std::thread::current();
    for role in ["builder", "judge"] {
        fs::copy(
            defaults.join(format!("roles/{role}.json")),
            installed.join(format!("roles/{role}.json")),
        )
        .unwrap();
        stage.record["role"] = json!(role);
        fs::write(dir.join("envelope"), stage.envelope()).unwrap();
        let mut selector = Command::new(stage.scripts.join("spawn-worker.sh"));
        selector
            .current_dir(&stage.clone)
            .env_clear()
            .env("PATH", "/usr/bin")
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .env("LOOM_GH_SHIM_BASE", dir)
            .env("LOOM_SHARED_API_KEYS_DIR", dir.join("pool"))
            .env("LOOM_2AM_REPLAY", "admit-v1")
            .env("LOOM_ROLE", role)
            .env("LOOM_RUNTIME", "codex")
            .env("LOOM_ACCOUNT_NAME", "seat17")
            .env("CODEX_HOME", &stage.home)
            .env("LOOM_DAEMON_SELF_BIN", &driver)
            .env(CHILD, dir)
            .env("FIXTURE_TEST_BIN", &daemon)
            .env("FIXTURE_TEST_NAME", thread.name().unwrap())
            .args(["-p", PROMPT]);
        // A missing pool cannot reject the reservation and a usable one
        // cannot replace it or acquire a lease.
        for available in [false, true] {
            if available {
                fs::write(pool.join("other.env"), "FIXTURE_POOL_KEY=synthetic-replay-test\n")
                    .unwrap();
            }
            let out = selector.output().unwrap();
            assert!(
                out.status.success(),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            assert_eq!(fs::read_dir(&pool).unwrap().count(), usize::from(available));
            if available {
                fs::remove_file(pool.join("other.env")).unwrap();
            }
        }
    }
}
