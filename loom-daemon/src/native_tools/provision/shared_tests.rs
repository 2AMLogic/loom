#![allow(clippy::unwrap_used)]
use super::*;
use crate::native_tools::provision::reap;
use std::collections::BTreeSet;

fn workspace_root(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".git"), "fixture git marker").unwrap();
    root
}

const MANIFEST: &str = super::super::OPENCODE_PLUGIN_MANIFEST;

fn trees(workspace: &Path) -> Vec<PathBuf> {
    fs::read_dir(workspace.join(reap::BINDINGS))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect()
}

/// The acceptance case from #8663: two launches of the same workspace provision
/// ONE binding tree, and the second inherits the (126 MB, in production) package
/// tree the first installed instead of building its own.
#[test]
fn two_launches_for_one_workspace_share_a_single_binding_tree() {
    let temp = tempfile::tempdir().unwrap();
    let root = workspace_root(temp.path(), "repo");
    let base = temp.path().join("external");

    let one = state::create(&root, Some(&base), None, None).unwrap();
    let two = state::create(&root, Some(&base), None, None).unwrap();
    assert_ne!(one.directory, two.directory, "sessions stay isolated");
    assert_eq!(one.workspace, two.workspace);

    let first = opencode_config_dir(&one.workspace, MANIFEST).unwrap();
    assert_eq!(
        fs::read_to_string(first.join("package.json")).unwrap(),
        super::super::OPENCODE_PLUGIN_MANIFEST
    );
    assert!(first.join("plugins/loom.ts").is_file());
    // Stand in for the CLI's own plugin install, which is what costs the space.
    fs::create_dir_all(first.join("node_modules/@opencode-ai/plugin")).unwrap();

    let second = opencode_config_dir(&two.workspace, MANIFEST).unwrap();
    assert_eq!(first, second);
    assert!(
        second.join("node_modules/@opencode-ai/plugin").is_dir(),
        "the second launch reuses the installed package tree"
    );
    assert_eq!(trees(&one.workspace).len(), 1, "exactly one provisioned tree");
    for session in [&one.directory, &two.directory] {
        assert!(
            !session.join("opencode").exists(),
            "no per-session copy of the binding tree is created"
        );
    }
}

/// Distinct workspaces never share a tree, and the shared tree is not inside
/// any session directory the reaper will remove.
#[test]
fn workspaces_are_separate_and_trees_live_outside_session_directories() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("external");
    let a = state::create(&workspace_root(temp.path(), "one"), Some(&base), None, None).unwrap();
    let b = state::create(&workspace_root(temp.path(), "two"), Some(&base), None, None).unwrap();
    let first = opencode_config_dir(&a.workspace, MANIFEST).unwrap();
    let second = opencode_config_dir(&b.workspace, MANIFEST).unwrap();
    assert_ne!(first, second);
    assert!(first.starts_with(a.workspace.join(reap::BINDINGS)));
    assert!(!first.starts_with(&a.directory));
    // Same content, same key, different workspace parent.
    assert_eq!(
        first.strip_prefix(&a.workspace).unwrap(),
        second.strip_prefix(&b.workspace).unwrap()
    );
}

/// Simultaneous cold launches converge on one tree and leave no staging debris.
#[test]
fn concurrent_cold_launches_publish_exactly_one_tree() {
    let temp = tempfile::tempdir().unwrap();
    let root = workspace_root(temp.path(), "repo");
    let base = temp.path().join("external");
    let workspace = state::create(&root, Some(&base), None, None)
        .unwrap()
        .workspace;
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let workspace = workspace.clone();
            std::thread::spawn(move || opencode_config_dir(&workspace, MANIFEST).unwrap())
        })
        .collect();
    let paths: BTreeSet<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(paths.len(), 1);
    assert_eq!(trees(&workspace).len(), 1);
    assert_eq!(
        fs::read_dir(workspace.join(reap::STAGING))
            .into_iter()
            .flatten()
            .count(),
        0,
        "no staging tree is left behind"
    );
}

/// A tree whose bindings were damaged is repaired in place on the next launch,
/// rather than serving a manifest no launch wrote.
#[test]
fn a_damaged_tree_is_self_healed_and_marked_used() {
    let temp = tempfile::tempdir().unwrap();
    let root = workspace_root(temp.path(), "repo");
    let base = temp.path().join("external");
    let workspace = state::create(&root, Some(&base), None, None)
        .unwrap()
        .workspace;
    let config_dir = opencode_config_dir(&workspace, MANIFEST).unwrap();
    fs::write(config_dir.join("package.json"), "{\"tampered\":true}").unwrap();
    fs::remove_file(config_dir.join("plugins/loom.ts")).unwrap();
    let again = opencode_config_dir(&workspace, MANIFEST).unwrap();
    assert_eq!(again, config_dir);
    assert_eq!(
        fs::read_to_string(config_dir.join("package.json")).unwrap(),
        super::super::OPENCODE_PLUGIN_MANIFEST
    );
    assert!(config_dir.join("plugins/loom.ts").is_file());
    assert!(
        config_dir.parent().unwrap().join(reap::LAST_USED).is_file(),
        "each launch refreshes the idle marker the reaper ages"
    );
}

#[test]
fn the_binding_key_is_content_addressed_and_stable() {
    let key = binding_key(MANIFEST);
    assert_eq!(key.len(), 64);
    assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(key, binding_key(MANIFEST));
    assert_ne!(
        key,
        binding_key(&super::super::plugin_manifest("1.0.0")),
        "a different pin is a different tree"
    );
    assert_eq!(
        key,
        binding_key(&super::super::plugin_manifest(super::super::OPENCODE_PLUGIN_VERSION)),
        "the image pin's manifest keys the same tree as the constant"
    );
}

/// `installed` is the installer's own check plus the version: a warm tree has
/// `node_modules/@opencode-ai/plugin` at the pin and a lockfile root entry
/// naming the pin. Anything less is cold and left to the online install.
#[test]
fn installed_requires_the_plugin_and_the_lockfile_root_at_the_pin() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    assert!(!installed(dir, "1.18.31"), "an empty tree is cold");

    let plugin = dir.join("node_modules/@opencode-ai/plugin");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(
        plugin.join("package.json"),
        r#"{"name":"@opencode-ai/plugin","version":"1.18.31"}"#,
    )
    .unwrap();
    assert!(
        !installed(dir, "1.18.31"),
        "no lockfile: the installer reifies against the registry"
    );

    let lock = dir.join("package-lock.json");
    fs::write(
        &lock,
        r#"{"lockfileVersion":3,"packages":{"":{"dependencies":{"@opencode-ai/plugin":"1.18.31"}}}}"#,
    )
    .unwrap();
    assert!(installed(dir, "1.18.31"));
    assert!(
        !installed(dir, "1.19.6"),
        "the image pin against a tree the host CLI filled is not warm for it"
    );

    fs::write(&lock, r#"{"packages":{"":{"dependencies":{"@opencode-ai/plugin":"1.19.6"}}}}"#)
        .unwrap();
    assert!(
        !installed(dir, "1.18.31"),
        "a lockfile that disagrees with the installed tree is cold"
    );

    fs::write(
        &lock,
        r#"{"packages":{"node_modules/@opencode-ai/plugin":{"version":"1.18.31"}}}"#,
    )
    .unwrap();
    assert!(!installed(dir, "1.18.31"), "no root entry: the installer reifies");

    fs::write(&lock, "not json").unwrap();
    assert!(!installed(dir, "1.18.31"));
}

/// The module default-exports `{ id, server, setup }` (#11283): 1.18.x's
/// `readV1Plugin` reads `server` and ignores other keys; 2.x's plugin loader
/// requires `{ id, setup }` (or `effect`) and rejects `server`-only. Source
/// shape only: neither major has been loaded live (#11308).
#[test]
fn opencode_plugin_default_exports_object_with_server_and_setup() {
    let src = include_str!("../opencode.mjs");
    assert!(
        src.contains("export default { id: \"loom\", server, setup };"),
        "default export must be the plain object {{ id, server, setup }}"
    );
    assert!(
        !src.contains("export default async function") && !src.contains("export default function"),
        "default export must be an object, not a function"
    );
    assert!(src.contains("async function server()"), "1.x server hook present");
    assert!(src.contains("async function setup(context)"), "2.x setup hook present");
    assert!(
        src.contains("context.tool.transform"),
        "setup registers tools via the 2.x tool editor"
    );
}

/// The existing receipt/fail-closed behaviour is unchanged (source-text pin): receipt write precedes the
/// fail-closed context check, and the four loom_* tools are still returned.
#[test]
fn opencode_plugin_keeps_receipt_and_fail_closed_behaviour_for_1x() {
    let src = include_str!("../opencode.mjs");
    let receipt = src.find("LOOM_NATIVE_READINESS_RECEIPT").unwrap();
    let guard = src.find("Loom native tool context is missing").unwrap();
    assert!(receipt < guard, "receipt is written before anything can throw");
    for name in ["read", "write", "edit", "bash"] {
        assert!(src.contains(&format!("{name}: [")), "tool spec {name} present");
    }
    assert!(src.contains("`loom_${name}`"));
}
