#![allow(clippy::unwrap_used)]
use super::*;
use std::ffi::OsStr;
use std::path::PathBuf;

const PIN: &str = "1.18.31";

fn workspace_root(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".git"), "fixture git marker").unwrap();
    root
}

fn launch(temp: &Path) -> (State, PathBuf) {
    let base = temp.join("external");
    let state = state::create(&workspace_root(temp, "repo"), Some(&base), None, None).unwrap();
    let config_dir = state.workspace.join("bindings/tree/opencode");
    let manifest = super::super::plugin_manifest(PIN);
    super::super::write_opencode_bindings(&config_dir, &manifest).unwrap();
    (state, config_dir)
}

/// Stand in for the installer having filled the tree once.
fn fill(config_dir: &Path) {
    let plugin = config_dir.join("node_modules/@opencode-ai/plugin");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(
        plugin.join("package.json"),
        format!(r#"{{"name":"@opencode-ai/plugin","version":"{PIN}"}}"#),
    )
    .unwrap();
    fs::write(
        config_dir.join("package-lock.json"),
        format!(r#"{{"packages":{{"":{{"dependencies":{{"@opencode-ai/plugin":"{PIN}"}}}}}}}}"#),
    )
    .unwrap();
}

fn env<'a>(command: &'a Command, key: &str) -> Option<&'a OsStr> {
    command
        .get_envs()
        .find(|(k, _)| *k == OsStr::new(key))
        .and_then(|(_, v)| v)
}

fn command() -> Command {
    let mut command = Command::new("opencode");
    command.env_remove("npm_config_offline");
    command
}

/// A cold tree is left to the CLI's own online install, bounded: every npm
/// variable applies, but never `offline`, which would turn a slow registry
/// into an `ENOTCACHED` and leave the plugin unloaded.
#[test]
fn a_cold_tree_installs_online_with_bounded_fetches_and_no_seeding() {
    let temp = tempfile::tempdir().unwrap();
    let (state, config_dir) = launch(temp.path());
    let manifest = super::super::plugin_manifest(PIN);
    let mut command = command();
    configure(&mut command, &state, &config_dir, &manifest, PIN).unwrap();

    for (key, value) in NPM_ENV {
        assert_eq!(env(&command, key), Some(OsStr::new(value)), "{key}");
    }
    assert_eq!(env(&command, OFFLINE_ENV), None);
    assert!(
        !state.directory.join("config/opencode").exists(),
        "nothing is seeded into a launch whose tree is still cold"
    );
}

/// A warm tree takes the registry out of the start: the install is offline,
/// and the per-launch config directory already satisfies the installer with
/// the binding's manifest, lockfile and `node_modules`.
#[test]
fn a_warm_tree_installs_offline_and_seeds_the_launch_config_dir() {
    let temp = tempfile::tempdir().unwrap();
    let (state, config_dir) = launch(temp.path());
    fill(&config_dir);
    let manifest = super::super::plugin_manifest(PIN);
    let mut command = command();
    configure(&mut command, &state, &config_dir, &manifest, PIN).unwrap();

    assert_eq!(env(&command, OFFLINE_ENV), Some(OsStr::new("true")));
    let global = state.directory.join("config/opencode");
    assert_eq!(fs::read_to_string(global.join("package.json")).unwrap(), manifest);
    assert_eq!(
        fs::read_to_string(global.join("package-lock.json")).unwrap(),
        fs::read_to_string(config_dir.join("package-lock.json")).unwrap()
    );
    let link = fs::read_link(global.join("node_modules")).unwrap();
    assert_eq!(link, config_dir.join("node_modules"));
    assert!(
        fs::read_link(global.join("node_modules"))
            .unwrap()
            .join("@opencode-ai/plugin/package.json")
            .is_file(),
        "the link resolves to the binding tree's plugin"
    );
    assert!(
        config_dir.join("node_modules").is_dir()
            && !fs::symlink_metadata(config_dir.join("node_modules"))
                .unwrap()
                .file_type()
                .is_symlink(),
        "the shared tree's own node_modules stays a real directory"
    );
}

/// The pin decides warmth, not the manifest: the image pin against a tree the
/// host CLI filled at its own version is cold, and must not be seeded as if the
/// image's plugin were installed.
#[test]
fn the_image_pin_against_a_tree_at_another_version_is_cold() {
    let temp = tempfile::tempdir().unwrap();
    let (state, config_dir) = launch(temp.path());
    fill(&config_dir);
    let image = super::super::OPENCODE_PLUGIN_VERSION;
    if image == PIN {
        return;
    }
    let manifest = super::super::plugin_manifest(image);
    let mut command = command();
    configure(&mut command, &state, &config_dir, &manifest, image).unwrap();
    assert_eq!(env(&command, OFFLINE_ENV), None);
    assert!(!state.directory.join("config/opencode").exists());
}

/// Whatever is already installed in the config directory stays: the seed is
/// only ever added to a directory with nothing in it.
#[test]
fn seeding_leaves_an_existing_node_modules_alone() {
    let temp = tempfile::tempdir().unwrap();
    let (state, config_dir) = launch(temp.path());
    fill(&config_dir);
    let global = state.directory.join("config/opencode");
    fs::create_dir_all(global.join("node_modules/other")).unwrap();
    fs::write(global.join("package.json"), "{\"theirs\":true}").unwrap();
    let manifest = super::super::plugin_manifest(PIN);
    let mut command = command();
    configure(&mut command, &state, &config_dir, &manifest, PIN).unwrap();
    assert_eq!(env(&command, OFFLINE_ENV), Some(OsStr::new("true")));
    assert_eq!(fs::read_to_string(global.join("package.json")).unwrap(), "{\"theirs\":true}");
    assert!(global.join("node_modules/other").is_dir());
    assert!(fs::symlink_metadata(global.join("node_modules"))
        .unwrap()
        .is_dir());
}

/// The reaper removes a launch directory with `remove_dir_all`, which does not
/// follow symlinks: the seeded link goes, the shared tree it points at stays.
#[test]
fn removing_the_launch_dir_removes_the_link_not_the_shared_tree() {
    let temp = tempfile::tempdir().unwrap();
    let (state, config_dir) = launch(temp.path());
    fill(&config_dir);
    let manifest = super::super::plugin_manifest(PIN);
    let mut command = command();
    configure(&mut command, &state, &config_dir, &manifest, PIN).unwrap();
    let link = state.directory.join("config/opencode/node_modules");
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());

    fs::remove_dir_all(&state.directory).unwrap();

    assert!(!state.directory.exists());
    assert!(!link.exists(), "the link is gone with its launch");
    assert!(
        config_dir
            .join("node_modules/@opencode-ai/plugin/package.json")
            .is_file(),
        "the binding tree's node_modules is untouched"
    );
}

/// Inside a seat the container owns a persistent config directory, so it is
/// warm by itself after the first step: offline, but nothing seeded.
#[test]
fn a_seat_installs_offline_without_seeding() {
    let temp = tempfile::tempdir().unwrap();
    let (mut state, config_dir) = launch(temp.path());
    state.seat = true;
    fill(&config_dir);
    let manifest = super::super::plugin_manifest(PIN);
    let mut command = command();
    configure(&mut command, &state, &config_dir, &manifest, PIN).unwrap();
    assert_eq!(env(&command, OFFLINE_ENV), Some(OsStr::new("true")));
    assert!(!state.directory.join("config/opencode").exists());
}

/// The installer-only npm config must not reach a worker's own `loom_bash`
/// child: a warm tree's `offline` would fail its `npm install` (`ENOTCACHED`).
#[test]
fn scrub_removes_every_variable_configure_sets() {
    let mut child = Command::new("bash");
    for (key, value) in NPM_ENV {
        child.env(key, *value);
    }
    child.env(OFFLINE_ENV, "true");
    scrub(&mut child);
    for (key, _) in NPM_ENV {
        assert_eq!(env(&child, key), None);
    }
    assert_eq!(env(&child, OFFLINE_ENV), None);
    // Removal is explicit (`Some(key, None)`), so an inherited value is dropped too.
    let removed = |key: &str| {
        child
            .get_envs()
            .any(|(k, v)| k == OsStr::new(key) && v.is_none())
    };
    assert!(NPM_ENV.iter().all(|(key, _)| removed(key)) && removed(OFFLINE_ENV));
}
