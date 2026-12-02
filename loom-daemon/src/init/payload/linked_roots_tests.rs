use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::super::surfaces::SkipReason;
use super::super::{
    materialize_with, plan_workspace_with, resync_workspace_with, Payload, ResyncOutcome,
    ResyncRefusal, Stamp,
};
use super::{locate, resolve_relative, seen_on_disk, LinkedInstall, RootPath};
use crate::install_compat::{Version, INSTALL_METADATA_PATH};

#[test]
fn a_root_with_no_link_above_it_is_direct() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".claude/commands/loom")).unwrap();
    assert_eq!(locate(tmp.path(), ".claude/commands/loom"), RootPath::Direct);
}

#[test]
fn a_link_into_the_repo_resolves_to_the_real_path() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".agents/commands")).unwrap();
    fs::create_dir_all(tmp.path().join(".claude")).unwrap();
    symlink("../.agents/commands", tmp.path().join(".claude/commands")).unwrap();
    assert_eq!(
        locate(tmp.path(), ".claude/commands/loom"),
        RootPath::InRepo(".agents/commands/loom".to_string())
    );
}

#[test]
fn a_link_out_of_the_repo_a_dangling_link_and_a_loop_are_unreachable() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();

    symlink("../../elsewhere", repo.join(".claude/commands")).unwrap();
    assert!(matches!(
        locate(&repo, ".claude/commands/loom"),
        RootPath::Unreachable { link, why } if link == ".claude/commands" && why.contains("outside")
    ));

    fs::remove_file(repo.join(".claude/commands")).unwrap();
    symlink(tmp.path().join("elsewhere"), repo.join(".claude/commands")).unwrap();
    assert!(matches!(
        locate(&repo, ".claude/commands/loom"),
        RootPath::Unreachable { why, .. } if why.contains("outside")
    ));

    fs::remove_file(repo.join(".claude/commands")).unwrap();
    symlink("../.agents/nowhere", repo.join(".claude/commands")).unwrap();
    assert!(matches!(
        locate(&repo, ".claude/commands/loom"),
        RootPath::Unreachable { why, .. } if why.contains("dangling")
    ));

    fs::remove_file(repo.join(".claude/commands")).unwrap();
    symlink("commands", repo.join(".claude/commands")).unwrap();
    assert!(matches!(locate(&repo, ".claude/commands/loom"), RootPath::Unreachable { .. }));
}

#[test]
fn a_git_recorded_link_resolves_lexically() {
    assert_eq!(
        resolve_relative(".claude/commands", "../.agents/commands").as_deref(),
        Some(".agents/commands")
    );
    assert_eq!(resolve_relative(".claude/commands", "../../out"), None);
    assert_eq!(resolve_relative(".claude/commands", "/abs/path"), None);
}

// ---- the resync over a linked root, against the real `defaults/` --------

const COMMANDS: &str = ".claude/commands/loom";

fn payload() -> Payload {
    let defaults: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    Payload::from_defaults(
        defaults,
        Stamp {
            version: Version::parse("0.19.990").unwrap(),
            commit: Some("b".repeat(40)),
            requires_daemon: "0.19.772".to_string(),
            release_build: true,
        },
    )
}

fn workspace(root: &Path) -> PathBuf {
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(ws.join(".loom")).unwrap();
    fs::create_dir_all(ws.join(".claude")).unwrap();
    fs::write(
        ws.join(INSTALL_METADATA_PATH),
        "{\n  \"loom_version\": \"0.19.900\",\n  \"installed_files\": []\n}\n",
    )
    .unwrap();
    ws
}

fn metadata(ws: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(ws.join(INSTALL_METADATA_PATH)).unwrap()).unwrap()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(files_under(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// miniset's layout: `.claude/commands -> ../.agents/commands`.
#[test]
fn a_root_linked_inside_the_repo_is_resynced_at_its_real_path() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(tmp.path());
    fs::create_dir_all(ws.join(".agents/commands")).unwrap();
    fs::write(ws.join(".agents/commands/mine.md"), "mine\n").unwrap();
    symlink("../.agents/commands", ws.join(".claude/commands")).unwrap();

    let diff = materialize_with(&payload(), &ws).unwrap();
    let prompts: Vec<&String> = diff
        .added
        .iter()
        .filter(|p| p.starts_with(".agents/commands/loom/"))
        .collect();
    assert!(!prompts.is_empty(), "the role prompts are added at the real path");
    assert!(
        !diff
            .added
            .iter()
            .any(|p| p.starts_with(".claude/commands/")),
        "no diff path goes through the link: {:?}",
        diff.added
    );
    assert!(diff.held_roots().is_empty());

    let outcome = resync_workspace_with(&payload(), &ws).unwrap();
    let ResyncOutcome::Applied { written } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(written
        .iter()
        .any(|p| p.starts_with(".agents/commands/loom/")));
    assert!(!written.iter().any(|p| p.starts_with(".claude/commands/")), "{written:?}");
    assert!(fs::symlink_metadata(ws.join(".claude/commands"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(ws.join(".agents/commands/mine.md")).unwrap(), "mine\n");
    let meta = metadata(&ws);
    assert_eq!(meta["loom_version"], "0.19.990");
    assert!(meta.get("resync_held").is_none());
    let listed: Vec<&str> = meta["installed_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        listed
            .iter()
            .any(|p| p.starts_with(".claude/commands/loom/")),
        "logical paths"
    );
    assert!(!listed.iter().any(|p| p.starts_with(".agents/commands/")), "{listed:?}");

    assert!(
        materialize_with(&payload(), &ws).unwrap().is_empty(),
        "the second pass is a no-op"
    );
}

#[test]
fn a_root_linked_out_of_the_repo_is_skipped_reported_and_holds_the_stamp() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(tmp.path());
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    symlink(&elsewhere, ws.join(".claude/commands")).unwrap();

    let diff = materialize_with(&payload(), &ws).unwrap();
    assert_eq!(diff.held_roots(), [COMMANDS.to_string()]);
    assert!(diff.skipped_surfaces.iter().any(|s| s.path == COMMANDS
        && matches!(&s.why, SkipReason::BehindSymlink(why) if why.contains("outside"))));
    assert!(!diff
        .added
        .iter()
        .chain(&diff.changed)
        .any(|p| p.starts_with(".claude/commands/")));

    resync_workspace_with(&payload(), &ws).unwrap();
    assert!(files_under(&elsewhere).is_empty(), "nothing is written through the link");
    let meta = metadata(&ws);
    assert_eq!(meta["loom_version"], "0.19.900", "the stamp does not claim the prompts");
    assert_eq!(meta["resync_held"]["version"], "0.19.990");
    assert_eq!(meta["resync_held"]["roots"][0], COMMANDS);
    assert!(meta.get("resync_pending").is_none());
    assert!(materialize_with(&payload(), &ws).unwrap().is_empty(), "and it stays quiet");

    // The link is replaced by a real directory: the next resync writes the
    // prompts and the stamp catches up.
    fs::remove_file(ws.join(".claude/commands")).unwrap();
    fs::create_dir_all(ws.join(".claude/commands")).unwrap();
    resync_workspace_with(&payload(), &ws).unwrap();
    assert!(!files_under(&ws.join(COMMANDS)).is_empty());
    let meta = metadata(&ws);
    assert_eq!(meta["loom_version"], "0.19.990");
    assert!(meta.get("resync_held").is_none());
}

#[test]
fn a_root_behind_a_dangling_link_is_skipped_and_nothing_is_created() {
    let tmp = TempDir::new().unwrap();
    let ws = workspace(tmp.path());
    symlink("../.agents/nowhere", ws.join(".claude/commands")).unwrap();

    let diff = materialize_with(&payload(), &ws).unwrap();
    assert_eq!(diff.held_roots(), [COMMANDS.to_string()]);
    assert!(diff.skipped_surfaces.iter().any(|s| s.path == COMMANDS
        && matches!(&s.why, SkipReason::BehindSymlink(why) if why.contains("dangling"))));
    resync_workspace_with(&payload(), &ws).unwrap();
    assert!(!ws.join(".agents/nowhere").exists(), "the link's target is not created");
    assert_eq!(metadata(&ws)["loom_version"], "0.19.900");
}

// ---- a linked consumer (#16389, #16392) ----------------------------------

/// The `L5` marker of `docs/design/linked-install-mode.md`.
fn linked_marker(root: &Path, layout: &str, links: &[&str]) -> String {
    let links: Vec<String> = links.iter().map(|l| format!("\"{l}\"")).collect();
    format!(
        "{{\n  \"mode\": \"linked\",\n  \"link_root\": \"{}\",\n  \"channel\": \"stable\",\n  \
         \"layout_version\": {layout},\n  \"links\": [{}]\n}}\n",
        root.display(),
        links.join(", ")
    )
}

#[test]
fn a_linked_consumer_is_recognised_by_its_mode_alone() {
    let raw = linked_marker(Path::new("/opt/agent-tools"), "1", &[".loom/scripts", ".loom/roles"]);
    assert_eq!(
        LinkedInstall::from_metadata(&raw),
        Some(LinkedInstall {
            link_root: "/opt/agent-tools".to_string(),
            channel: "stable".to_string(),
            layout_version: Some(1),
            links: vec![".loom/scripts".to_string(), ".loom/roles".to_string()],
        })
    );
}

#[test]
fn a_copy_consumer_is_not_linked() {
    // No `mode`, copy mode, a `mode` that is not the word or not a string,
    // no object at all.
    for raw in [
        "{\n  \"loom_version\": \"0.19.900\"\n}\n",
        "{\n  \"mode\": \"copy\",\n  \"loom_version\": \"0.19.900\"\n}\n",
        "{\n  \"mode\": \"Linked\"\n}\n",
        "{\n  \"mode\": 1\n}\n",
        "[]",
        "not json",
        "",
    ] {
        assert_eq!(LinkedInstall::from_metadata(raw), None, "{raw:?}");
    }
}

#[test]
fn a_malformed_linked_marker_is_still_linked_and_says_what_is_wrong() {
    let raw = "{\n  \"mode\": \"linked\",\n  \"channel\": \"../elsewhere\"\n}\n";
    let linked = LinkedInstall::from_metadata(raw).unwrap();
    assert_eq!(
        linked.metadata_problems(),
        [
            "links is missing or empty",
            "layout_version is missing or not a non-negative integer",
            "link_root \"\" is not absolute, or channel \"../elsewhere\" is not a directory name",
        ]
    );
    // A marker is a repo's committed text: it cannot aim the host at a path.
    assert_eq!(linked.channel_dir(), None);
    for (root, channel) in [("relative/root", "stable"), ("/abs", "a/b"), ("/abs", "..")] {
        let raw = format!(
            "{{\"mode\": \"linked\", \"link_root\": \"{root}\", \"channel\": \"{channel}\"}}"
        );
        assert_eq!(
            LinkedInstall::from_metadata(&raw).unwrap().channel_dir(),
            None,
            "{root} {channel}"
        );
    }
}

/// A host channel at `<tmp>/link-root/loom/stable/` and a consumer whose
/// two roots are links into it.
fn linked_workspace(tmp: &Path) -> (PathBuf, LinkedInstall) {
    let root = tmp.join("link-root");
    let channel = root.join("loom/stable");
    fs::create_dir_all(channel.join("scripts")).unwrap();
    fs::create_dir_all(channel.join("roles")).unwrap();
    fs::write(channel.join("layout_version"), "1\n").unwrap();
    let ws = tmp.join("ws");
    fs::create_dir_all(ws.join(".loom")).unwrap();
    symlink(channel.join("scripts"), ws.join(".loom/scripts")).unwrap();
    symlink(channel.join("roles"), ws.join(".loom/roles")).unwrap();
    let raw = linked_marker(&root, "1", &[".loom/scripts", ".loom/roles"]);
    let linked = LinkedInstall::from_metadata(&raw).unwrap();
    (ws, linked)
}

#[test]
fn an_intact_linked_layout_has_no_drift() {
    let tmp = TempDir::new().unwrap();
    let (ws, linked) = linked_workspace(tmp.path());
    assert!(linked.drift(&seen_on_disk(&ws)).is_empty(), "{linked:?}");
}

/// The partially linked consumer: one root copied where the marker says a
/// link is. Named, so a resync refuses rather than overwrite either.
#[test]
fn a_partially_linked_consumer_names_the_root_that_was_copied() {
    let tmp = TempDir::new().unwrap();
    let (ws, linked) = linked_workspace(tmp.path());
    fs::remove_file(ws.join(".loom/roles")).unwrap();
    fs::create_dir(ws.join(".loom/roles")).unwrap();
    assert_eq!(
        linked.drift(&seen_on_disk(&ws)),
        [".loom/roles is a real directory, not a symlink"]
    );
}

#[test]
fn a_missing_dangling_or_misdirected_link_is_named() {
    let tmp = TempDir::new().unwrap();
    let (ws, linked) = linked_workspace(tmp.path());
    let root = tmp.path().join("link-root");
    let drift = |ws: &Path| linked.drift(&seen_on_disk(ws));

    fs::remove_file(ws.join(".loom/scripts")).unwrap();
    assert_eq!(drift(&ws), [".loom/scripts is missing"]);

    fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
    fs::remove_file(ws.join(".loom/roles")).unwrap();
    symlink(tmp.path().join("elsewhere"), ws.join(".loom/roles")).unwrap();
    assert_eq!(
        drift(&ws),
        vec![
            ".loom/scripts is missing".to_string(),
            format!(
                ".loom/roles points at {}, outside {}/loom/stable",
                tmp.path().join("elsewhere").display(),
                root.display()
            ),
        ]
    );

    fs::remove_file(ws.join(".loom/roles")).unwrap();
    symlink(root.join("loom/stable/nowhere"), ws.join(".loom/roles")).unwrap();
    assert_eq!(
        drift(&ws),
        vec![
            ".loom/scripts is missing".to_string(),
            format!(
                ".loom/roles dangles: {} is not on this host",
                root.join("loom/stable/nowhere").display()
            ),
        ]
    );

    fs::remove_file(ws.join(".loom/roles")).unwrap();
    fs::write(ws.join(".loom/roles"), "a file\n").unwrap();
    assert_eq!(
        drift(&ws),
        vec![
            ".loom/scripts is missing".to_string(),
            ".loom/roles is a regular file, not a symlink".to_string(),
        ]
    );
}

#[test]
fn a_layout_the_host_channel_no_longer_has_is_drift() {
    let tmp = TempDir::new().unwrap();
    let (ws, linked) = linked_workspace(tmp.path());
    let root = tmp.path().join("link-root");

    // The host moved on to layout 2: the consumer needs `install.sh --link`.
    fs::write(root.join("loom/stable/layout_version"), "2\n").unwrap();
    assert_eq!(
        linked.drift(&seen_on_disk(&ws)),
        ["layout_version 1 differs from the host channel's 2; run install.sh --link"]
    );

    // A host without the channel cannot confirm the layout either.
    fs::remove_file(root.join("loom/stable/layout_version")).unwrap();
    assert_eq!(
        linked.drift(&seen_on_disk(&ws)),
        [format!(
            "the host channel's layout_version at {}/loom/stable/layout_version cannot be read",
            root.display()
        )]
    );
}

/// The roots the real `defaults/` ships, each linked into the channel.
const LINKED_ROOTS: &[(&str, &str)] = &[
    (".loom/scripts", "scripts"),
    (".loom/roles", "roles"),
    (".loom/hooks", "hooks"),
    (".loom/docs", "docs"),
    (".loom/runtimes", "runtimes"),
    (".loom/bin", "bin"),
    (COMMANDS, "commands/loom"),
];

/// `workspace()` switched to linked mode over a host channel in `tmp`, as
/// `install.sh --link` would: each root a symlink into the channel, the
/// copy-mode files linked mode omits gone, the `L5` marker written.
fn linked(tmp: &Path, layout: &str, copied: &[&str]) -> PathBuf {
    let ws = workspace(tmp);
    let root = tmp.join("link-root");
    let channel = root.join("loom/stable");
    fs::create_dir_all(ws.join(".claude/commands")).unwrap();
    for (rel, dir) in LINKED_ROOTS {
        fs::create_dir_all(channel.join(dir)).unwrap();
        if copied.contains(rel) {
            fs::create_dir_all(ws.join(rel)).unwrap();
            continue;
        }
        let _ = fs::remove_dir_all(ws.join(rel));
        symlink(channel.join(dir), ws.join(rel)).unwrap();
    }
    fs::write(channel.join("layout_version"), "1\n").unwrap();
    for omitted in [".loom/README.md", ".loom/pricing.json"] {
        let _ = fs::remove_file(ws.join(omitted));
    }
    let links: Vec<&str> = LINKED_ROOTS.iter().map(|(rel, _)| *rel).collect();
    fs::write(ws.join(INSTALL_METADATA_PATH), linked_marker(&root, layout, &links)).unwrap();
    ws
}

/// A linked consumer is never resynced: the real payload, at this release
/// and a later one, writes nothing over it and leaves the marker byte for
/// byte as the installer wrote it (#16392).
#[test]
fn a_linked_workspace_is_refused_and_nothing_is_written() {
    let tmp = TempDir::new().unwrap();
    let ws = linked(tmp.path(), "1", &[]);
    let marker = fs::read_to_string(ws.join(INSTALL_METADATA_PATH)).unwrap();

    let refused = ResyncOutcome::Refused(ResyncRefusal::Linked {
        layout: Some(1),
        problems: Vec::new(),
    });
    assert_eq!(resync_workspace_with(&payload(), &ws).unwrap(), refused);
    // A later release's payload: the same.
    let later = Payload::from_defaults(
        payload().defaults().to_path_buf(),
        Stamp {
            version: Version::parse("0.19.991").unwrap(),
            ..payload().stamp().clone()
        },
    );
    assert_eq!(resync_workspace_with(&later, &ws).unwrap(), refused);
    // The dry run reports the same refusal, and no diff.
    assert!(matches!(
        plan_workspace_with(&payload(), &ws).unwrap(),
        Err(ResyncRefusal::Linked {
            layout: Some(1),
            problems
        }) if problems.is_empty()
    ));
    assert_eq!(fs::read_to_string(ws.join(INSTALL_METADATA_PATH)).unwrap(), marker);
}

/// The partially linked consumer is refused by name: the copied root is
/// neither overwritten nor left to drift silently.
#[test]
fn a_partially_linked_workspace_is_refused_naming_the_copied_root() {
    let tmp = TempDir::new().unwrap();
    let ws = linked(tmp.path(), "1", &[".loom/roles"]);
    let marker = fs::read_to_string(ws.join(INSTALL_METADATA_PATH)).unwrap();

    let ResyncOutcome::Refused(ResyncRefusal::Linked { layout, problems }) =
        resync_workspace_with(&payload(), &ws).unwrap()
    else {
        panic!("a partially linked consumer is refused");
    };
    assert_eq!(layout, Some(1));
    assert_eq!(problems, [".loom/roles is a real directory, not a symlink"]);
    assert!(files_under(&ws.join(".loom/roles")).is_empty(), "the copy is left as it is");
    assert_eq!(fs::read_to_string(ws.join(INSTALL_METADATA_PATH)).unwrap(), marker);
}
