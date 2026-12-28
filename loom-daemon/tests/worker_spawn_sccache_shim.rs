//! #17211: a dispatched worker's `RUSTC_WRAPPER` is a shim that keeps every
//! `sccache` the worker runs — including a server its own `cargo` starts
//! lazily, long after the launch seam's one has idled out — on the stable
//! temp root, never on the per-run `TMPDIR` the reaper removes once the
//! launch ends. Same native-seam fixture as `worker_spawn_gh_front.rs`.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use loom_daemon::native_state_reclaim::{
    is_pinned_tmp_entry_id, sweep_pinned_tmp, SHARED_SCCACHE_LEAF, SHARED_SCCACHE_SHIM_LEAF,
};

mod exec_support;
use exec_support::write_executable;

#[path = "support/worker_cli.rs"]
mod worker_cli;
use worker_cli::fixture;

#[cfg(target_os = "linux")]
#[path = "support/worker_scope.rs"]
mod worker_scope;

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");

/// A stand-in `sccache`. Every call appends `TMPDIR|argv` to `client`. A
/// `--start-server` call exits at once (the launch seam waits on it). Any
/// other call is a compile client that *starts a server*: a process that
/// outlives the client and, a second later, records its own `TMPDIR` — the
/// way the real server keeps the environment it was started with.
fn fake_sccache(dir: &Path) -> PathBuf {
    let path = dir.join("bin/sccache");
    write_executable(
        &path,
        format!(
            "#!/bin/sh\n\
             printf '%s|%s\\n' \"$TMPDIR\" \"$*\" >> '{client}'\n\
             if [ \"$1\" = --start-server ]; then exit 0; fi\n\
             ( sleep 1; printf '%s\\n' \"$TMPDIR\" > '{server}' ) &\n\
             exit 3\n",
            client = dir.join("client").display(),
            server = dir.join("server").display(),
        ),
    );
    path
}

fn worker(root: &Path, base: &Path, wrapper: &Path) -> Command {
    // A role-tagged (guarded) launch: the shape that gets the per-run
    // `TMPDIR` — a free-form trial never calls `provision::configure`.
    let roles = root.join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("builder.json"), "{}").unwrap();
    std::fs::write(roles.join("builder.md"), "Role task: $ARGUMENTS").unwrap();
    let mut c = Command::new(BIN);
    c.args([
        "spawn-worker",
        "--",
        "--dangerously-skip-permissions",
        "-p",
        "/loom:builder 17211",
    ])
    .current_dir(root)
    .env("LOOM_WORKSPACE", root)
    .env("LOOM_RUNTIME", "pi")
    .env("LOOM_ROLE", "builder")
    .env_remove("LOOM_MODEL")
    .env_remove("LOOM_MODEL_PROFILE")
    .env_remove("LOOM_SCCACHE_BIN")
    .env("RUSTC_WRAPPER", wrapper)
    .env("LOOM_NATIVE_PINNED_TMPDIR_BASE", base)
    .env("LOOM_CONFIG_DEFAULTS_FILE", "")
    .env("LOOM_SHARED_API_KEYS_DIR", "")
    .env("LOOM_LISTING_CACHE_DIR", root.join(".loom-etag-cache"))
    .env("LOOM_SPAWN_NO_EXPORT", "1")
    .env(
        "LOOM_NATIVE_GUARD_DIR",
        concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/hooks"),
    )
    .env("LOOM_NATIVE_TOOLS_DIR", fixture().parent().unwrap().join("state"))
    .env_remove("LOOM_NATIVE_AUTH_FILE")
    .env("LOOM_PI_BIN", fixture())
    .env("LOOM_GH_SHIM", "0")
    .env("PATH", "/usr/bin:/bin")
    .env("FIXTURE_PRINT_ENV", "RUSTC_WRAPPER,LOOM_SCCACHE_BIN,TMPDIR");
    c
}

fn child_env(out: &Output, name: &str) -> String {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let prefix = format!("child_env {name}=");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("{name} missing from:\n{}", String::from_utf8_lossy(&out.stdout)))
        .to_string()
}

fn client_calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("client"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_server_the_workers_cargo_starts_lazily_keeps_the_stable_root_not_the_run_tmpdir() {
    let d = tempfile::tempdir().unwrap();
    let base = d.path().join("loom-nt");
    let stable = base.join(SHARED_SCCACHE_LEAF);
    let wrapper = fake_sccache(d.path());

    // The launch: the seam starts the server under the stable root and hands
    // the worker the shim as its wrapper. The worker's own TMPDIR is still
    // the per-run directory the reaper will remove.
    let out = worker(d.path(), &base, &wrapper).output().unwrap();
    let run_tmpdir = PathBuf::from(child_env(&out, "TMPDIR"));
    let shim = PathBuf::from(child_env(&out, "RUSTC_WRAPPER"));
    let real = PathBuf::from(child_env(&out, "LOOM_SCCACHE_BIN"));
    assert_eq!(
        run_tmpdir.parent(),
        Some(base.as_path()),
        "the launch keeps its own per-run TMPDIR"
    );
    assert!(
        is_pinned_tmp_entry_id(run_tmpdir.file_name().unwrap().to_str().unwrap()),
        "and it is the swept `<16 hex>` shape: {}",
        run_tmpdir.display()
    );
    assert_eq!(shim, base.join(SHARED_SCCACHE_SHIM_LEAF).join("sccache"));
    assert_eq!(real, wrapper);
    assert_eq!(
        std::fs::read_link(&shim).unwrap(),
        PathBuf::from(BIN).canonicalize().unwrap(),
        "the shim is this executable under the name `sccache`"
    );
    assert_eq!(
        client_calls(d.path()),
        vec![format!("{}|--start-server", stable.display())],
        "the seam's own start ran under the stable root"
    );

    // `cargo` inside that worker: `<RUSTC_WRAPPER> rustc …`, in the worker's
    // environment, with no `--start-server` in front of it — the launch
    // seam's server has idled out by now.
    let out = Command::new(&shim)
        .arg("rustc")
        .args(["--version", "--crate-type", "lib", "-C", "debuginfo=1"])
        .env("TMPDIR", &run_tmpdir)
        .env("LOOM_SCCACHE_BIN", &wrapper)
        .env("LOOM_NATIVE_PINNED_TMPDIR_BASE", &base)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "the real wrapper's own exit status; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty(), "a working shim says nothing");
    let calls = client_calls(d.path());
    assert_eq!(
        calls,
        vec![
            format!("{}|--start-server", stable.display()),
            format!("{}|rustc --version --crate-type lib -C debuginfo=1", stable.display()),
        ],
        "the client reached the real wrapper with its argv verbatim, under the stable root"
    );

    // The server that client started outlives it, and keeps that root.
    let server_record = d.path().join("server");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !server_record.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let server_tmpdir = std::fs::read_to_string(&server_record)
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(server_tmpdir, stable.display().to_string());
    assert!(server_tmpdir != run_tmpdir.display().to_string());
    assert!(!is_pinned_tmp_entry_id(
        Path::new(&server_tmpdir)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
    ));

    // Once the launch's session is gone, the reaper takes the per-run
    // directory back and leaves both shared roots alone — so the server above
    // goes on creating temp dirs under a path that still exists.
    let (removed, _) = sweep_pinned_tmp(&base, &[d.path().join("no-session-bases")]);
    assert_eq!(removed, 1, "exactly the launch's own per-run TMPDIR");
    assert!(!run_tmpdir.exists());
    assert!(stable.is_dir(), "the server's root is never reaped");
    assert!(shim.exists(), "nor the shim");
}

#[test]
fn the_shim_refuses_to_run_without_a_real_sccache_or_as_its_own_real_one() {
    let d = tempfile::tempdir().unwrap();
    let base = d.path().join("loom-nt");
    let shim_dir = base.join(SHARED_SCCACHE_SHIM_LEAF);
    std::fs::create_dir_all(&shim_dir).unwrap();
    let shim = shim_dir.join("sccache");
    std::os::unix::fs::symlink(Path::new(BIN).canonicalize().unwrap(), &shim).unwrap();
    let run = |real: Option<&Path>| {
        let mut c = Command::new(&shim);
        c.arg("rustc").arg("--version");
        c.env("LOOM_NATIVE_PINNED_TMPDIR_BASE", &base);
        match real {
            Some(real) => c.env("LOOM_SCCACHE_BIN", real),
            None => c.env_remove("LOOM_SCCACHE_BIN"),
        };
        c.output().unwrap()
    };

    let out = run(None);
    assert_eq!(out.status.code(), Some(78), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LOOM_SCCACHE_BIN"));

    let out = run(Some(&shim));
    assert_eq!(out.status.code(), Some(78), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("names the shim itself"));

    let out = run(Some(&d.path().join("missing/sccache")));
    assert_eq!(out.status.code(), Some(127), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to exec"));
}

/// Exercise both the scope wrap and the real wrapper shim. A stopped unit
/// loses its fixture cgroup file, so a server in that scope loses its work.
#[cfg(target_os = "linux")]
#[test]
fn a_lazy_server_finishes_a_siblings_compile_after_the_starting_scope_stops() {
    sibling_compile_survives_the_starting_scope(true);
}

/// A shim that cannot be installed leaves the real wrapper on the worker; its
/// lazy start must still happen outside the step's scope.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_shim_install_still_keeps_the_server_out_of_the_starting_scope() {
    sibling_compile_survives_the_starting_scope(false);
}

#[cfg(target_os = "linux")]
fn sibling_compile_survives_the_starting_scope(shim_available: bool) {
    use loom_daemon::agent_residue_reaper::{resolve_exit_scope, ScopeInfo};
    use std::process::Stdio;

    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let wrapper = root.join("sccache");
    let base = root.join("loom-nt");
    if !shim_available {
        // A file where the shim's directory belongs.
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(SHARED_SCCACHE_SHIM_LEAF), b"").unwrap();
    }
    // A private socket and bounded waits keep the fixture independent of
    // any cache on the test host. The preflight returns before the first
    // compile, as if the server had already idled out.
    assert!(Command::new("rustc")
        .arg("--edition=2021")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sccache_server.rs"))
        .arg("-o")
        .arg(&wrapper)
        .status()
        .unwrap()
        .success());
    let harness = root.join("harness");
    write_executable(
        &harness,
        r#"#!/bin/sh
set -eu
if [ "$JOB" = A ]; then touch "$CACHE_FIXTURE/cold"; fi
"$RUSTC_WRAPPER" rustc fixture
if [ "$JOB" = A ]; then
    for i in $(seq 1 1200); do
        if [ -f "$CACHE_FIXTURE/compiling" ]; then exit 0; fi
        sleep 0.05
    done
    exit 1
fi
"#,
    );
    let launch = |job: &str, unit: &str| {
        worker_scope::scoped_worker(root, worker(root, &base, &wrapper))
            .env("LOOM_PI_BIN", &harness)
            .env("SCCACHE_SERVER_UDS", root.join("shared.sock"))
            .env("CACHE_FIXTURE", root)
            .env("LOOM_AGENT_SCOPE_UNIT", unit)
            .env("JOB", job)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let unit = "loom-agent-step-a.scope";
    let a = launch("A", unit);
    let pid = a.id();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !root.join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if !root.join("ready").exists() {
        let out = a.wait_with_output().unwrap();
        panic!("lazy start failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let b = launch("B", "loom-agent-step-b.scope");
    let out = a.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(root.join("compiling").exists());
    let scopes = [ScopeInfo {
        name: unit.to_owned(),
        active_state: "active".to_owned(),
        age_secs: Some(1),
        result: None,
        exec_main_status: None,
    }];
    let stopped = resolve_exit_scope(Some(unit), pid, 1, &scopes).unwrap();
    let cgroup = root.join(format!("scopes.{stopped}.cgroup"));
    assert_eq!(
        std::fs::read_to_string(root.join("client-A")).unwrap(),
        cgroup.to_str().unwrap()
    );
    std::fs::remove_file(cgroup).unwrap();
    std::fs::write(root.join("stopped"), b"").unwrap();
    let out = b.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(root.join("object").exists());
    assert_eq!(std::fs::read_to_string(root.join("server-scope")).unwrap(), "/dev/null");
}
