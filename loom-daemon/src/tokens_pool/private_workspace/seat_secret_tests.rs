//! A private-clone Codex seat's secret file (`accounts.session.seatEnv`,
//! [`crate::seat_env`]): what the seat is created with, what a validation
//! expects of it, and that a seat with none is created exactly as before.
#![allow(clippy::unwrap_used)]
use super::*;
use crate::env_test_support::EnvGuard;
use crate::seat_env::{SecretBind, IN_SEAT_PATH};
use serial_test::serial;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

const VARIABLE: &str = "EXAMPLE_SERVICE_KEY_FILE";

fn config(seat_secret: Option<SecretBind>) -> Config {
    Config {
        schema_version: 1,
        account: "account".into(),
        container: "session".into(),
        engine: "engine".into(),
        docker_desktop: false,
        repository: "https://forge.example/a/b.git".into(),
        base: "main".into(),
        repositories: vec![],
        volume: "private-volume".into(),
        profile: "/external/account".into(),
        gh_config: None,
        gh_gateway: None,
        seat_secret,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    }
}

fn bind(source: &Path) -> SecretBind {
    SecretBind {
        source: source.to_path_buf(),
        variable: VARIABLE.into(),
    }
}

fn secret_fixture() -> (tempfile::TempDir, EnvGuard, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let guard = EnvGuard::set(crate::seat_env::DIR_ENV, &root);
    let file = root.join("codex.key");
    std::fs::write(&file, "fixture-secret-content").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    (dir, guard, file)
}

// On Linux a runner other than uid 1000 can exercise the denial, but its
// private file cannot back a successful Docker bind.
fn fixture_owned_by_seat() -> bool {
    !cfg!(target_os = "linux") || unsafe { libc::geteuid() } == 1000
}

/// The `docker run -d …` argv [`docker::create`] issues for `config`, against
/// a faked engine with no volume and no peer container.
fn create_args(config: &Config) -> Result<Vec<String>> {
    let seen = Arc::new(Mutex::new(None));
    let sink = seen.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if args.starts_with(&["run", "-d"]) {
            *sink.lock().unwrap() = Some(args.iter().map(|arg| (*arg).to_owned()).collect());
        }
        Ok(String::new())
    }));
    docker::create(config, "image")?;
    let args = seen.lock().unwrap().take().unwrap();
    Ok(args)
}

fn inspected(config: &Config, secret: Option<serde_json::Value>) -> serde_json::Value {
    let mut state = serde_json::json!({
        "Config": {
            "Env": config.seat_secret.iter().map(SecretBind::env_assignment).collect::<Vec<_>>(),
            "Labels": {
                "loom.workspace-mode": MODE,
                "loom.account": config.account,
                "loom.repository": config.repository,
                "loom.workspace": REPO
            },
            "User": "1000:1000",
            "Entrypoint": ["/usr/bin/tini"],
            "Cmd": ["--", "/bin/sleep", "infinity"]
        },
        "HostConfig": {
            "Privileged": false,
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"]
        },
        "Mounts": [
            {"Destination": ROOT, "Type": "volume", "Name": config.volume, "RW": true},
            {"Destination": PROFILE, "Type": "bind", "Source": config.profile, "RW": true}
        ]
    });
    let mounts = state["Mounts"].as_array_mut().unwrap();
    for name in bundle::PROFILE_CONTROLS {
        mounts.push(serde_json::json!({
            "Destination": bundle::control_destination(name),
            "Type": "bind",
            "Source": config.profile.join(name),
            "RW": false,
        }));
    }
    mounts.extend(secret);
    state
}

fn secret_mount(source: &str, rw: bool) -> serde_json::Value {
    serde_json::json!({"Destination": IN_SEAT_PATH, "Type": "bind", "Source": source, "RW": rw})
}

#[test]
#[serial]
fn a_seat_is_created_with_its_file_bound_read_only_and_the_variable_naming_the_in_seat_path() {
    let (_dir, _guard, file) = secret_fixture();
    let result = create_args(&config(Some(bind(&file))));
    if !fixture_owned_by_seat() {
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("owned by uid 1000"));
        return;
    }
    let args = result.unwrap();
    let mount = format!("type=bind,src={},dst={IN_SEAT_PATH},readonly", file.display());
    let at = args.iter().position(|arg| *arg == mount).unwrap();
    assert_eq!(args[at - 1], "--mount");
    assert_eq!(args[at + 1], "--env");
    assert_eq!(args[at + 2], format!("{VARIABLE}={IN_SEAT_PATH}"));
    // Before the image: these are `docker run` options, not the command.
    assert!(at < args.iter().position(|arg| arg == "image").unwrap());
    // The path enters the environment; the content never reaches argv, and
    // the host path appears only as the bind source.
    assert!(args
        .iter()
        .all(|arg| !arg.contains("fixture-secret-content")));
    let host = file.to_str().unwrap();
    assert_eq!(args.iter().filter(|arg| arg.contains(host)).count(), 1);
}

#[test]
#[serial]
fn a_seat_with_no_secret_file_is_created_exactly_as_before() {
    let (_dir, _guard, file) = secret_fixture();
    let plain = create_args(&config(None)).unwrap();
    assert!(plain
        .iter()
        .all(|arg| !arg.contains(IN_SEAT_PATH) && !arg.contains(VARIABLE)));
    // The configured seat differs by exactly the four arguments of the bind.
    if !fixture_owned_by_seat() {
        return;
    }
    let mut configured = create_args(&config(Some(bind(&file)))).unwrap();
    let at = configured
        .iter()
        .position(|arg| arg.contains(IN_SEAT_PATH))
        .unwrap();
    let added: Vec<String> = configured.drain(at - 1..at + 3).collect();
    assert_eq!(added, docker::seat_secret_args(&bind(&file)));
    assert_eq!(configured, plain);
}

#[test]
#[serial]
fn every_other_bind_source_is_checked_even_without_a_codex_key() {
    use std::os::unix::fs::symlink;

    let (secrets, _guard, file) = secret_fixture();
    let root = tempfile::tempdir().unwrap();
    let _mirrors = EnvGuard::set(mirror::MIRROR_ROOT_ENV, root.path());
    let alias = root.path().join("alias");
    symlink(secrets.path(), &alias).unwrap();
    let mut seat = config(None);
    seat.profile = root.path().join("profile");
    std::fs::create_dir(&seat.profile).unwrap();
    docker::check_bind_sources(&seat).unwrap();
    let mut forge = seat.clone();
    forge.gh_config = Some(alias.clone());
    let mut gateway = seat.clone();
    gateway.gh_gateway = Some(alias.join("codex.key"));
    let mut mirrored = seat.clone();
    let slug = identify(&seat.repository).unwrap().slug;
    let objects = mirror::objects_dir(root.path(), &slug);
    std::fs::create_dir_all(objects.parent().unwrap()).unwrap();
    symlink(secrets.path(), objects).unwrap();
    mirrored.mirror_binds.push(slug);
    for other in [forge, gateway, mirrored] {
        let error = docker::check_bind_sources(&other).unwrap_err();
        assert!(error.to_string().contains("protected host path"), "{error:#}");
    }
    // The parent profile is safe. Its separately bound control file is not.
    symlink(file, seat.profile.join(bundle::PROFILE_CONTROLS[0])).unwrap();
    let error = docker::check_bind_sources(&seat).unwrap_err();
    assert!(error.to_string().contains("protected host path"), "{error:#}");
}

#[test]
#[serial]
fn a_source_that_is_no_longer_a_regular_file_refuses_the_creation() {
    let (dir, _guard, _file) = secret_fixture();
    // Missing: Docker would create the bind source as a directory.
    let error = create_args(&config(Some(bind(&dir.path().join("absent.key"))))).unwrap_err();
    assert!(error.to_string().contains("cannot be read"), "{error}");
    // A directory, and (on unix) a link to another class's file.
    assert!(create_args(&config(Some(bind(dir.path())))).is_err());
    #[cfg(unix)]
    {
        let other = dir.path().join("claude.key");
        std::fs::write(&other, "x").unwrap();
        let link = dir.path().join("link.key");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(create_args(&config(Some(bind(&link)))).is_err());
    }
}

#[test]
#[serial]
fn a_recorded_bind_rejects_a_mode_change_or_redirected_parent_before_docker_run() {
    let (_dir, _guard, file) = secret_fixture();
    let original = file.with_file_name("original");
    let other = file.with_file_name("other");
    std::fs::create_dir(&original).unwrap();
    std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o700)).unwrap();
    let source = original.join("key");
    std::fs::rename(&file, &source).unwrap();
    let recorded = config(Some(bind(&source)));
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
    let error = create_args(&recorded).unwrap_err();
    assert!(error.to_string().contains("0644"), "{error}");

    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::rename(&original, &other).unwrap();
    std::os::unix::fs::symlink(&other, &original).unwrap();
    let error = create_args(&recorded).unwrap_err();
    if fixture_owned_by_seat() {
        assert!(error.to_string().contains("different path"), "{error}");
    }
}

#[test]
fn validation_expects_exactly_the_recorded_file_read_only() {
    let codex = "/secrets/codex.key";
    let configured = config(Some(bind(Path::new(codex))));
    docker::validate_settings(
        &configured,
        &inspected(&configured, Some(secret_mount(codex, false))),
    )
    .unwrap();
    for env in [
        serde_json::Value::Null,
        serde_json::json!([]),
        serde_json::json!([format!("OTHER_FILE={IN_SEAT_PATH}")]),
        serde_json::json!([format!("{VARIABLE}=/missing")]),
        serde_json::json!([
            format!("{VARIABLE}={IN_SEAT_PATH}"),
            format!("{VARIABLE}=/missing")
        ]),
    ] {
        let mut state = inspected(&configured, Some(secret_mount(codex, false)));
        state["Config"]["Env"] = env;
        assert!(docker::validate_settings(&configured, &state).is_err());
    }
    // Writable, another class's file, or missing: each is refused.
    for state in [
        inspected(&configured, Some(secret_mount(codex, true))),
        inspected(&configured, Some(secret_mount("/secrets/claude.key", false))),
        inspected(&configured, None),
    ] {
        assert!(docker::validate_settings(&configured, &state).is_err(), "{state}");
    }
    // A seat recorded without one refuses a container that carries one, and
    // validates the container it has always had.
    let plain = config(None);
    assert!(docker::validate_settings(
        &plain,
        &inspected(&plain, Some(secret_mount(codex, false)))
    )
    .is_err());
    docker::validate_settings(&plain, &inspected(&plain, None)).unwrap();
}

#[test]
fn state_written_before_the_setting_reads_as_none_and_serializes_unchanged() {
    let legacy = serde_json::json!({
        "schema_version": 1,
        "account": "account",
        "container": "session",
        "engine": "engine",
        "repository": "https://forge.example/a/b.git",
        "base": "main",
        "volume": "private-volume",
        "profile": "/external/account",
        "gh_config": null
    });
    let parsed: Config = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed.seat_secret, None);
    assert!(serde_json::to_value(&parsed)
        .unwrap()
        .get("seat_secret")
        .is_none());
    // Recorded, it round-trips: a recovery recreates the same bind.
    let recorded = config(Some(bind(Path::new("/secrets/codex.key"))));
    let text = serde_json::to_string(&recorded).unwrap();
    assert_eq!(serde_json::from_str::<Config>(&text).unwrap(), recorded);
}
