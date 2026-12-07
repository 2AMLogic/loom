//! Live-binary check of the `init` warning for a pinned path the current
//! `defaults/` tree ships (issue #16917).
//!
//! A pin in `.loom/resync-ignore` holds against `resync-installed.sh` but not
//! against a reinstall: `loom-daemon init`'s clean sweep treats a shipped path
//! as Loom's and the copy step writes the shipped bytes back over the pinned
//! edit. `run_init` reports with `println!`, which a unit test cannot capture,
//! so this runs the real `loom-daemon init` against a temp workspace and
//! asserts on what it printed. The workspace is a bare git repo with no
//! remote, so init makes no network call.

mod common;

use common::git;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The words every discarded-edit warning carries; the count follows them.
const HEADING: &str = "local edit discarded";

/// A defaults tree shipping two role prompts and one script.
fn defaults(root: &Path) -> PathBuf {
    let defaults = root.join("defaults");
    for (rel, body) in [
        ("config.json", "{}"),
        ("roles/README.md", "shipped\n"),
        ("roles/builder.md", "shipped\n"),
        ("scripts/worktree.sh", "shipped\n"),
    ] {
        let path = defaults.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    defaults
}

/// A consumer workspace that already holds a Loom install, so `init` takes the
/// reinstall path: `.loom/` exists and holds every `(path, body)` pair.
fn consumer(root: &Path, installed: &[(&str, &str)]) -> PathBuf {
    let ws = root.join("consumer");
    std::fs::create_dir_all(&ws).unwrap();
    git(&ws, &["init", "-q", "-b", "main"]);
    for (rel, body) in installed {
        let path = ws.join(".loom").join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    ws
}

/// Run `loom-daemon init` on `ws` and return its stdout, asserting success.
fn init(ws: &Path, defaults: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
        .args(["init", "--defaults"])
        .arg(defaults)
        .arg(ws)
        .env("LOOM_CONFIG_DEFAULTS_FILE", "")
        .stdin(Stdio::null())
        .output()
        .expect("loom-daemon init must spawn");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "init failed\nstdout:\n{stdout}\nstderr:\n{stderr}");
    stdout
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn reinstall_names_each_pinned_shiped_path_whose_edit_it_discarded() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let defaults = defaults(&root);
    let ws = consumer(
        &root,
        &[
            ("resync-ignore", "roles/README.md\nroles/builder.md\n"),
            ("roles/README.md", "local edit of README\n"),
            ("roles/builder.md", "local edit of builder\n"),
        ],
    );

    let stdout = init(&ws, &defaults);

    assert_eq!(read(&ws.join(".loom/roles/README.md")), "shipped\n");
    assert_eq!(read(&ws.join(".loom/roles/builder.md")), "shipped\n");
    assert_eq!(stdout.matches(HEADING).count(), 1, "exactly one warning, in:\n{stdout}");
    let (_, warning) = stdout.split_once(HEADING).expect("the warning heading");
    assert!(warning.starts_with(" (2):"), "it should count both paths, in:\n{stdout}");
    for path in [".loom/roles/README.md", ".loom/roles/builder.md"] {
        assert!(warning.contains(path), "the warning must name {path}, in:\n{stdout}");
    }
}

#[test]
fn reinstall_stays_quiet_when_the_pinned_copy_already_matches() {
    // A refresh that rewrites identical bytes loses nothing, so it must not
    // warn: a warning on every reinstall would be noise nobody reads.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let defaults = defaults(&root);
    let ws = consumer(
        &root,
        &[
            ("resync-ignore", "roles/README.md\n"),
            ("roles/README.md", "shipped\n"),
        ],
    );

    let stdout = init(&ws, &defaults);

    assert_eq!(read(&ws.join(".loom/roles/README.md")), "shipped\n");
    assert!(
        stdout.contains(".loom/roles/README.md"),
        "the refresh itself is still reported, in:\n{stdout}"
    );
    assert!(!stdout.contains(HEADING), "a no-op refresh must stay quiet, in:\n{stdout}");
}

#[test]
fn reinstall_does_not_warn_for_a_pinned_path_defaults_does_not_ship() {
    // The other half of the rule: a pin on a path defaults/ does not ship
    // holds, the file is preserved, and nothing was discarded to report.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let defaults = defaults(&root);
    let ws = consumer(
        &root,
        &[
            ("resync-ignore", "scripts/project-local.sh\n"),
            ("scripts/project-local.sh", "repo-owned\n"),
        ],
    );

    let stdout = init(&ws, &defaults);

    assert_eq!(read(&ws.join(".loom/scripts/project-local.sh")), "repo-owned\n");
    assert!(
        stdout.contains("Repo-owned files preserved (1):"),
        "the preserved pin is still reported as preserved, in:\n{stdout}"
    );
    assert!(!stdout.contains(HEADING), "nothing was discarded, in:\n{stdout}");
}
