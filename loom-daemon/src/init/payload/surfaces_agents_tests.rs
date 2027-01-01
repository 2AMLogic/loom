//! The shipped `.claude/agents/` surface (#11033) and Antigravity's
//! co-owned hook registration in a Git consumer (#17375).

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::super::{materialize_with, resync_workspace_with, Payload, ResyncOutcome, Stamp};
use crate::install_compat::{Version, INSTALL_METADATA_PATH};

const CHAMPION: &str = ".claude/agents/loom-champion.md";

fn stamp() -> Stamp {
    Stamp {
        version: Version::parse("0.19.990").unwrap(),
        commit: Some("b".repeat(40)),
        requires_daemon: "0.19.772".to_string(),
        release_build: true,
    }
}

fn payload() -> Payload {
    Payload::from_defaults(Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults"), stamp())
}

fn workspace(root: &Path) -> PathBuf {
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(ws.join(".loom")).unwrap();
    fs::write(
        ws.join(INSTALL_METADATA_PATH),
        "{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": [],\n  \
         \"requires_daemon\": \"0.19.772\"\n}\n",
    )
    .unwrap();
    ws
}

fn agents_only(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|p| p.starts_with(".claude/agents"))
        .cloned()
        .collect()
}

#[test]
fn a_stale_agent_is_updated_and_a_repo_own_agent_is_kept() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(tmp.path());
    fs::create_dir_all(ws.join(".claude/agents")).unwrap();
    fs::write(ws.join(CHAMPION), "stale\n").unwrap();
    fs::write(ws.join(".claude/agents/mine.md"), "mine\n").unwrap();

    let diff = materialize_with(&payload(), &ws).unwrap();
    assert_eq!(agents_only(&diff.changed), vec![CHAMPION.to_string()]);
    assert!(
        agents_only(&diff.added).len() > 1 && !agents_only(&diff.added).contains(&CHAMPION.into()),
        "the other shipped agents are backfilled into the existing directory"
    );
    assert!(agents_only(&diff.removed).is_empty(), "mine.md is never removed");

    resync_workspace_with(&payload(), &ws).unwrap();
    let shipped = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../defaults")
            .join(CHAMPION),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(ws.join(CHAMPION)).unwrap(), shipped);
    assert_eq!(fs::read_to_string(ws.join(".claude/agents/mine.md")).unwrap(), "mine\n");
    let again = materialize_with(&payload(), &ws).unwrap();
    assert!(agents_only(&again.added).is_empty() && agents_only(&again.changed).is_empty());
}

#[test]
fn a_workspace_without_an_agents_directory_is_not_given_one() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(tmp.path());
    let diff = materialize_with(&payload(), &ws).unwrap();
    assert!(agents_only(&diff.added).is_empty());
    resync_workspace_with(&payload(), &ws).unwrap();
    assert!(!ws.join(".claude/agents").exists());
}

#[cfg(unix)]
#[test]
fn a_symlinked_agents_directory_is_left_alone() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(tmp.path());
    let target = tmp.path().join("shared-agents");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("loom-champion.md"), "mine\n").unwrap();
    fs::create_dir_all(ws.join(".claude")).unwrap();
    std::os::unix::fs::symlink(&target, ws.join(".claude/agents")).unwrap();

    let diff = materialize_with(&payload(), &ws).unwrap();
    for list in [&diff.added, &diff.changed, &diff.removed] {
        assert!(agents_only(list).is_empty(), "{list:?}");
    }
    resync_workspace_with(&payload(), &ws).unwrap();
    assert_eq!(fs::read_to_string(target.join("loom-champion.md")).unwrap(), "mine\n");
}

/// #13956: the shipped agent definitions carry NO hardcoded `model:`
/// frontmatter — the operator declined hardcoded tiers, so a role's model
/// comes from the config chain via `resolve-role-model.sh` at spawn time,
/// never from these files. Asserted against the real `defaults/` tree so a
/// future edit that pins a model fails here, not in an operator's repo.
#[test]
fn shipped_agents_carry_no_model_frontmatter() {
    let agents = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/.claude/agents");
    let mut checked = 0;
    for entry in fs::read_dir(&agents).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let Some(rest) = text.strip_prefix("---\n") else {
            panic!("{} has no frontmatter block", path.display());
        };
        let frontmatter = rest
            .split("\n---\n")
            .next()
            .expect("frontmatter block is terminated");
        for line in frontmatter.lines() {
            let field = line.split(':').next().unwrap_or("").trim();
            assert_ne!(
                field,
                "model",
                "{} pins a model: frontmatter — the #13956 ruling forbids hardcoded tiers; \
                 configure per-role models via .loom/config.json roleConfig.model instead",
                path.display()
            );
        }
        checked += 1;
    }
    assert!(checked >= 10, "expected the shipped agent set, found {checked}");
}

const HOOKS_JSON: &str = ".agents/hooks.json";
const BRIDGE: &str = ".loom/hooks/guard-agy-bridge.sh";

/// A Git consumer and a release whose only hook is the missing bridge.
fn workspace_missing_bridge(root: &Path) -> (PathBuf, Payload) {
    let ws = workspace(root);
    let ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&ws)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let defaults = root.join("defaults");
    fs::create_dir_all(defaults.join("hooks")).unwrap();
    fs::write(defaults.join("hooks/guard-agy-bridge.sh"), "#!/bin/sh\n").unwrap();
    (ws, Payload::from_defaults(defaults, stamp()))
}

#[test]
fn resync_preserves_absent_and_existing_gitignored_hooks() {
    let tmp = TempDir::new().unwrap();
    let (ws, p) = workspace_missing_bridge(tmp.path());
    fs::write(ws.join(".gitignore"), ".agents/hooks.json\n").unwrap();
    resync_workspace_with(&p, &ws).unwrap();
    assert!(!ws.join(HOOKS_JSON).exists());
    assert!(ws.join(BRIDGE).is_file());

    let sibling = "{ \"sibling\": {} }\n";
    fs::create_dir_all(ws.join(".agents")).unwrap();
    fs::write(ws.join(HOOKS_JSON), sibling).unwrap();
    let diff = materialize_with(&p, &ws).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(resync_workspace_with(&p, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(fs::read_to_string(ws.join(HOOKS_JSON)).unwrap(), sibling);
}

#[test]
fn an_absent_pinned_bridge_is_not_registered() {
    let tmp = TempDir::new().unwrap();
    let (ws, p) = workspace_missing_bridge(tmp.path());
    for pin in ["hooks/guard-agy-bridge.sh", BRIDGE] {
        fs::write(ws.join(".loom/resync-ignore"), format!("{pin}\n")).unwrap();
        let diff = materialize_with(&p, &ws).unwrap();
        assert!(!diff.added.iter().any(|p| p == HOOKS_JSON || p == BRIDGE), "{pin}");
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_hooks_file_does_not_stop_the_resync() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let (ws, p) = workspace_missing_bridge(tmp.path());
    fs::create_dir_all(ws.join(".agents")).unwrap();
    fs::write(ws.join(HOOKS_JSON), "{}\n").unwrap();
    fs::set_permissions(ws.join(HOOKS_JSON), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(ws.join(HOOKS_JSON)).is_ok() {
        return; // running as root: the file stays readable
    }
    let diff = materialize_with(&p, &ws).unwrap();
    assert!(diff.skipped_surfaces.iter().any(|s| s.path == HOOKS_JSON));
    assert!(!diff.removed.iter().any(|path| path == HOOKS_JSON));
    assert!(diff.added.iter().any(|p| p == BRIDGE));
    resync_workspace_with(&p, &ws).unwrap();
    assert!(ws.join(BRIDGE).is_file());
    assert_eq!(
        fs::metadata(ws.join(HOOKS_JSON))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
    fs::set_permissions(ws.join(HOOKS_JSON), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::read_to_string(ws.join(HOOKS_JSON)).unwrap(), "{}\n");
}
