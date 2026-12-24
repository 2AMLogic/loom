//! Tests for name-independent build-tree discovery and proof (#11193).
//! [`cargo_tree`] and friends are shared with the reaper's tests.

use super::*;
use crate::test_git_helpers::run as git;
use std::os::unix::fs::symlink;

pub(crate) const SIG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";
pub(crate) const RUSTC_INFO: &str = r#"{"rustc_fingerprint":123,"outputs":{}}"#;
pub(crate) const RUSTDOC_FINGERPRINT: &str =
    r#"{"rustc_vv":"rustc 1.98.1 (48a229cea 2026-09-01)\n"}"#;

pub(crate) fn write(path: &Path, body: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// Unit directory names, as cargo derives them: `<package>-<16 hex digits>`.
const LIB: &str = "x-471e31c1ac5b7b48";
const BIN: &str = "x-9aa44df2377c095f";
const SCRIPT: &str = "x-b5932237ad4dbba9";
const RUN: &str = "x-66ef0570d22b05ac";
const EXAMPLE: &str = "x-2f5e8607971ff08c";

const TIMESTAMP: &[u8] = b"This file has an mtime of when this was started.";

/// A fingerprint record as cargo writes it: its rustc hash, and the `local`
/// entries naming the unit's own files.
fn fingerprint_json(local: &str) -> String {
    format!(
        r#"{{"rustc":1625334936438085654,"features":"[]","declared_features":"[]","target":1,"profile":1,"path":1,"deps":[],"local":[{local}],"rustflags":[],"config":1,"compile_kind":0}}"#
    )
}

fn dep_info_entry(unit: &str, stem: &str) -> String {
    format!(
        r#"{{"CheckDepInfo":{{"dep_info":"debug/.fingerprint/{unit}/dep-{stem}","checksum":false}}}}"#
    )
}

/// A dep-info record as rustc writes it for cargo: the outputs with their
/// sources on the first rule, then each source on a rule of its own. The
/// outputs are named where cargo put them, in this tree.
fn dep_info(dir: &Path, outputs: &[&str], source: &str) -> Vec<u8> {
    let targets: Vec<String> = outputs
        .iter()
        .map(|out| dir.join(out).display().to_string())
        .collect();
    format!("{}: {source}\n\n{source}:\n", targets.join(" ")).into_bytes()
}

fn executable(path: &Path, body: &[u8]) {
    write(path, body);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A cargo target root at `dir` in the shape cargo 1.98.1 writes: both
/// markers and rustdoc's fingerprint; a `debug/` profile with the fingerprints
/// of a library, a binary, an example and a build script, the dep-info of
/// each, the library and the binary uplifted as hard links, the script's
/// binary and its run records, and an empty `incremental/`; and a `release/`
/// profile under a target triple, tagged as a cache directory.
///
/// Every file in it is one a cargo record accounts for ([`cargo_owned`]), so
/// the host pass takes a tree as written here whole. The output no record
/// lists is added where a test wants it: [`rustdoc_output`],
/// [`build_script_output`].
pub(crate) fn cargo_tree(dir: &Path) {
    write(&dir.join("CACHEDIR.TAG"), SIG.as_bytes());
    write(&dir.join(".rustc_info.json"), RUSTC_INFO.as_bytes());
    write(&dir.join(".rustdoc_fingerprint.json"), RUSTDOC_FINGERPRINT.as_bytes());

    let fingerprint = |unit: &str, stem: &str| {
        let unit_dir = dir.join("debug/.fingerprint").join(unit);
        write(
            &unit_dir.join(format!("{stem}.json")),
            fingerprint_json(&dep_info_entry(unit, stem)).as_bytes(),
        );
        write(&unit_dir.join(stem), b"cb87854d60835ca1");
        write(&unit_dir.join(format!("dep-{stem}")), b"\x01\x00\x00\x00");
        write(&unit_dir.join("invoked.timestamp"), TIMESTAMP);
    };
    fingerprint(LIB, "lib-x");
    fingerprint(BIN, "bin-x");
    fingerprint(EXAMPLE, "example-x");
    fingerprint(SCRIPT, "build-script-build-script-build");
    let run_fingerprint = dir.join("debug/.fingerprint").join(RUN);
    write(
        &run_fingerprint.join("run-build-script-build-script-build.json"),
        fingerprint_json(&format!(
            r#"{{"RerunIfChanged":{{"output":"debug/build/{RUN}/output","paths":["build.rs"]}}}}"#
        ))
        .as_bytes(),
    );
    write(
        &run_fingerprint.join("run-build-script-build-script-build"),
        b"0363c20da951002f",
    );
    write(&run_fingerprint.join("invoked.timestamp"), TIMESTAMP);

    write(&dir.join("debug/.cargo-lock"), b"");
    write(&dir.join("debug/.cargo-build-lock"), b"");
    write(
        &dir.join("debug/deps/x.d"),
        &dep_info(dir, &["debug/deps/x.d", "debug/deps/libx.rlib"], "src/lib.rs"),
    );
    write(&dir.join("debug/deps/libx.rlib"), &[7u8; 4096]);
    write(
        &dir.join("debug/deps").join(format!("{BIN}.d")),
        &dep_info(dir, &[&format!("debug/deps/{BIN}")], "src/main.rs"),
    );
    executable(&dir.join("debug/deps").join(BIN), b"\x7fELF");
    fs::hard_link(dir.join("debug/deps/libx.rlib"), dir.join("debug/libx.rlib")).unwrap();
    fs::hard_link(dir.join("debug/deps").join(BIN), dir.join("debug/x")).unwrap();
    write(&dir.join("debug/x.d"), &dep_info(dir, &["debug/x"], "src/main.rs"));

    let script = dir.join("debug/build").join(SCRIPT);
    let script_binary = "build_script_build-b5932237ad4dbba9";
    executable(&script.join(script_binary), b"\x7fELF");
    fs::hard_link(script.join(script_binary), script.join("build-script-build")).unwrap();
    write(
        &script.join(format!("{script_binary}.d")),
        &dep_info(dir, &[&format!("debug/build/{SCRIPT}/{script_binary}")], "build.rs"),
    );
    let run = dir.join("debug/build").join(RUN);
    write(&run.join("output"), b"cargo:rerun-if-changed=build.rs\n");
    write(&run.join("stderr"), b"");
    write(&run.join("root-output"), run.join("out").display().to_string().as_bytes());
    write(&run.join("invoked.timestamp"), TIMESTAMP);
    fs::create_dir_all(run.join("out")).unwrap();

    write(
        &dir.join("debug/examples").join(format!("{EXAMPLE}.d")),
        &dep_info(dir, &[&format!("debug/examples/{EXAMPLE}")], "examples/x.rs"),
    );
    executable(&dir.join("debug/examples").join(EXAMPLE), b"\x7fELF");
    fs::hard_link(dir.join("debug/examples").join(EXAMPLE), dir.join("debug/examples/x")).unwrap();
    write(
        &dir.join("debug/examples/x.d"),
        &dep_info(dir, &["debug/examples/x"], "examples/x.rs"),
    );

    fs::create_dir_all(dir.join("debug/incremental")).unwrap();

    let triple = dir.join("x86_64-unknown-linux-gnu");
    write(&triple.join("CACHEDIR.TAG"), SIG.as_bytes());
    write(&triple.join(".rustdoc_fingerprint.json"), RUSTDOC_FINGERPRINT.as_bytes());
    let release = triple.join("release");
    let unit = "y-0f1e2d3c4b5a6978";
    let unit_dir = release.join(".fingerprint").join(unit);
    write(
        &unit_dir.join("lib-y.json"),
        fingerprint_json(&format!(
            r#"{{"CheckDepInfo":{{"dep_info":"x86_64-unknown-linux-gnu/release/.fingerprint/{unit}/dep-lib-y","checksum":false}}}}"#
        ))
        .as_bytes(),
    );
    write(&unit_dir.join("lib-y"), b"c710f12fcb97afc9");
    write(&unit_dir.join("dep-lib-y"), b"\x01\x00\x00\x00");
    write(&unit_dir.join("invoked.timestamp"), TIMESTAMP);
    write(
        &release.join("deps/y.d"),
        &dep_info(dir, &["x86_64-unknown-linux-gnu/release/deps/liby.rmeta"], "src/lib.rs"),
    );
    write(&release.join("deps/liby.rmeta"), b"m");
}

/// Rustdoc's output. No cargo record lists a file of it, so the host pass
/// keeps all of it.
pub(crate) fn rustdoc_output(dir: &Path) {
    write(&dir.join("doc/x/index.html"), b"<html>");
}

/// What a build script wrote into its `OUT_DIR`. Cargo records the directory
/// and never its files, so the host pass keeps them: it cannot tell these
/// from a note saved beside them.
pub(crate) fn build_script_output(dir: &Path) {
    write(
        &dir.join("debug/build").join(RUN).join("out/generated.rs"),
        b"pub const X: u8 = 1;",
    );
}

/// A tagged directory carrying user-authored source beside cargo output.
pub(crate) fn mixed_tree(dir: &Path) {
    cargo_tree(dir);
    write(&dir.join("notes.rs"), b"fn hand_written() {}\n");
}

/// A repository with one commit at `dir`, created if absent.
pub(crate) fn seeded_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "t@example.com"]);
    git(dir, &["config", "user.name", "t"]);
    write(&dir.join("tracked.txt"), b"x");
    git(dir, &["add", "tracked.txt"]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

fn rels(roots: &[BuildRoot]) -> Vec<(&str, bool)> {
    roots.iter().map(|r| (r.rel.as_str(), r.symlink)).collect()
}

#[test]
fn markers_require_the_full_signature() {
    let tmp = tempfile::tempdir().unwrap();
    for (name, body, want) in [
        ("valid", SIG, true),
        ("invalid", "Signature: not-cargo\n", false),
        ("truncated", "Signature: 8a477f597d28", false),
        ("empty", "", false),
    ] {
        write(&tmp.path().join(name).join("CACHEDIR.TAG"), body.as_bytes());
        assert_eq!(has_regular_marker(&tmp.path().join(name)), want, "{name}");
    }
}

#[test]
fn discovery_finds_nested_roots_at_any_name_and_never_descends_into_them() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    cargo_tree(&wt.join(".loom/target-doctor-1"));
    cargo_tree(&wt.join(".loom-target"));
    cargo_tree(&wt.join("target-wt"));
    cargo_tree(&wt.join(".cargo-target-doctor-2"));
    // A nested marker inside a found root is not a second root.
    write(&wt.join(".loom-target/debug/build/inner/CACHEDIR.TAG"), SIG.as_bytes());
    // Untagged or badly tagged look-alikes are not roots.
    write(&wt.join("target-plain/debug/x"), b"x");
    write(&wt.join("target-bad/CACHEDIR.TAG"), b"Signature: 8a47");
    // Too deep to be discovered.
    cargo_tree(&wt.join("a/b/c/deep-target"));
    // A worktree-root marker never makes the worktree a root.
    write(&wt.join("CACHEDIR.TAG"), SIG.as_bytes());

    assert_eq!(
        rels(&discover_build_roots(wt)),
        vec![
            (".cargo-target-doctor-2", false),
            (".loom-target", false),
            (".loom/target-doctor-1", false),
            ("target-wt", false),
        ]
    );
}

#[test]
fn discovery_reports_symlinked_roots_without_walking_them() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    cargo_tree(&outside.join("tree"));
    let wt = tmp.path().join("wt");
    fs::create_dir_all(wt.join(".loom")).unwrap();
    symlink(outside.join("tree"), wt.join(".loom-target")).unwrap();
    // A symlinked parent is never descended into.
    symlink(&outside, wt.join("linked-parent")).unwrap();
    // A marker that is itself a symlink escaping the worktree proves nothing.
    write(&wt.join("escaping/debug/x.d"), b"d");
    symlink(outside.join("tree/CACHEDIR.TAG"), wt.join("escaping/CACHEDIR.TAG")).unwrap();

    assert_eq!(rels(&discover_build_roots(&wt)), vec![(".loom-target", true)]);
    assert!(prove_build_tree(&wt.join(".loom-target"))
        .unwrap_err()
        .contains("symlink"));
}

#[test]
fn proof_accepts_only_cargo_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let ok = tmp.path().join("ok");
    cargo_tree(&ok);
    assert_eq!(prove_build_tree(&ok), Ok(()));

    let mixed = tmp.path().join("mixed");
    mixed_tree(&mixed);
    assert!(prove_build_tree(&mixed).unwrap_err().contains("notes.rs"));

    let src = tmp.path().join("src-dir");
    cargo_tree(&src);
    write(&src.join("src/lib.rs"), b"pub fn f() {}");
    assert!(prove_build_tree(&src).unwrap_err().contains("`src`"));

    // A non-executable, extensionless file in a profile dir is not a binary.
    let note = tmp.path().join("note");
    cargo_tree(&note);
    write(&note.join("debug/TODO"), b"remember");
    assert!(prove_build_tree(&note).unwrap_err().contains("`debug`"));

    let linked = tmp.path().join("linked");
    cargo_tree(&linked);
    symlink(tmp.path(), linked.join("escape")).unwrap();
    assert!(prove_build_tree(&linked).unwrap_err().contains("`escape`"));

    let unmarked = tmp.path().join("unmarked");
    cargo_tree(&unmarked);
    fs::remove_file(unmarked.join("CACHEDIR.TAG")).unwrap();
    fs::write(unmarked.join(".rustc_info.json"), b"{}").unwrap();
    assert!(prove_build_tree(&unmarked).unwrap_err().contains("marker"));

    // `.rustc_info.json` alone suffices as the marker (#9748 shape).
    let info_only = tmp.path().join("info-only");
    cargo_tree(&info_only);
    fs::remove_file(info_only.join("CACHEDIR.TAG")).unwrap();
    assert_eq!(prove_build_tree(&info_only), Ok(()));
}

/// #17655: a name the proof accepts is accepted as a regular file, and only
/// where cargo writes it. In that place a symlink or a folder by the same
/// name is content the proof does not know, and so is the file anywhere else.
#[test]
fn an_accepted_name_passes_only_as_a_regular_file_where_cargo_writes_it() {
    const TRIPLE: &str = "x86_64-unknown-linux-gnu";
    let tmp = tempfile::tempdir().unwrap();
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    // Where cargo writes each name, and the top-level entry the proof names
    // when the place holds something else.
    let places: Vec<(String, &str)> = vec![
        (".rustdoc_fingerprint.json".to_string(), ".rustdoc_fingerprint.json"),
        ("debug/.cargo-build-lock".to_string(), "debug"),
        (format!("{TRIPLE}/CACHEDIR.TAG"), TRIPLE),
        (format!("{TRIPLE}/.rustdoc_fingerprint.json"), TRIPLE),
    ];
    for (rel, top) in &places {
        let refused = |why: String| assert!(why.contains(&format!("`{top}`")), "{rel}: {why}");

        let root = tmp.path().join("symlinked");
        let _ = fs::remove_dir_all(&root);
        cargo_tree(&root);
        fs::remove_file(root.join(rel)).unwrap();
        symlink(&elsewhere, root.join(rel)).unwrap();
        refused(prove_build_tree(&root).unwrap_err());

        // A folder by that name, empty and with a file in it.
        for note in [None, Some("note.txt")] {
            let root = tmp.path().join("folder");
            let _ = fs::remove_dir_all(&root);
            cargo_tree(&root);
            fs::remove_file(root.join(rel)).unwrap();
            fs::create_dir(root.join(rel)).unwrap();
            if let Some(note) = note {
                write(&root.join(rel).join(note), b"x");
            }
            refused(prove_build_tree(&root).unwrap_err());
        }
    }

    // The same names as regular files, where cargo does not write them.
    let misplaced: Vec<(String, &str)> = vec![
        ("debug/.rustdoc_fingerprint.json".to_string(), "debug"),
        (format!("{TRIPLE}/debug/.rustdoc_fingerprint.json"), TRIPLE),
        (".cargo-build-lock".to_string(), ".cargo-build-lock"),
        (format!("{TRIPLE}/.cargo-build-lock"), TRIPLE),
        ("debug/CACHEDIR.TAG".to_string(), "debug"),
        (format!("{TRIPLE}/release/CACHEDIR.TAG"), TRIPLE),
        (format!("{TRIPLE}/TODO"), TRIPLE),
        (format!("{TRIPLE}/release/TODO"), TRIPLE),
    ];
    for (rel, top) in &misplaced {
        let root = tmp.path().join("misplaced");
        let _ = fs::remove_dir_all(&root);
        cargo_tree(&root);
        write(&root.join(rel), b"x");
        let why = prove_build_tree(&root).unwrap_err();
        assert!(why.contains(&format!("`{top}`")), "{rel}: {why}");
    }

    // A folder holding only a cache tag is not a target-triple directory.
    let root = tmp.path().join("tagged");
    cargo_tree(&root);
    write(&root.join("lookalike/CACHEDIR.TAG"), SIG.as_bytes());
    let why = prove_build_tree(&root).unwrap_err();
    assert!(why.contains("`lookalike`"), "{why}");
}

#[test]
fn proven_untracked_build_output_is_not_user_work() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    seeded_repo(wt);
    write(&wt.join(".loom-managed"), b"");
    cargo_tree(&wt.join(".loom/target-doctor-1"));
    cargo_tree(&wt.join(".loom-target"));
    assert!(!has_untracked_user_work(wt));
}

#[test]
fn anything_beyond_proven_build_output_is_user_work() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup); 5] = [
        ("ordinary untracked .rs", |wt| write(&wt.join("scratch.rs"), b"fn f() {}")),
        ("tagged dir with user source", |wt| mixed_tree(&wt.join(".loom-target"))),
        ("truncated signature", |wt| {
            write(&wt.join("t/CACHEDIR.TAG"), b"Signature: 8a477f");
            write(&wt.join("t/debug/x.d"), b"d");
        }),
        ("invalid signature", |wt| {
            write(&wt.join("t/CACHEDIR.TAG"), b"Signature: 0000\n");
            write(&wt.join("t/debug/x.d"), b"d");
        }),
        ("tagged dir beside an untagged user dir", |wt| {
            write(&wt.join("notes/plan.md"), b"plan");
        }),
    ];
    for (name, setup) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        seeded_repo(wt);
        cargo_tree(&wt.join(".loom/target-doctor-1"));
        setup(wt);
        assert!(has_untracked_user_work(wt), "{name}");
    }
}

#[test]
fn a_root_git_tracks_is_not_build_output() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    seeded_repo(wt);
    write(&wt.join("vendored-target/CACHEDIR.TAG"), SIG.as_bytes());
    git(wt, &["add", "vendored-target/CACHEDIR.TAG"]);
    git(wt, &["commit", "-q", "-m", "vendor"]);
    cargo_tree(&wt.join("vendored-target"));
    assert_eq!(tracks_files_under(wt, "vendored-target"), Some(true));
    assert_eq!(tracks_files_under(wt, "vendored"), Some(false));
    assert!(has_untracked_user_work(wt));
}

#[test]
fn a_non_git_directory_reports_no_user_work() {
    let tmp = tempfile::tempdir().unwrap();
    write(&tmp.path().join("loose.rs"), b"x");
    assert!(!has_untracked_user_work(tmp.path()));
    assert_eq!(tracks_files_under(tmp.path(), "x"), None);
}

/// The child half of [`tracks_files_under_ignores_the_git_environment`]:
/// this test binary run again with `GIT_*` in the environment, printing the
/// public function's answer. Inert when it is run on its own.
#[test]
fn child_tracks_files_under_under_an_inherited_git_environment() {
    let Some(worktree) = std::env::var_os("LOOM_TEST_TRACKS_FILES_UNDER") else {
        return;
    };
    let worktree = PathBuf::from(worktree);
    let tracked = tracks_files_under(&worktree, "vendored-target");
    let untracked = tracks_files_under(&worktree, "loose-target");
    println!("answers: {tracked:?} {untracked:?}");
}

/// #17688: `GIT_LITERAL_PATHSPECS=1`, `GIT_DIR` and `GIT_INDEX_FILE` each
/// make a directory the worktree tracks list as empty when they are
/// inherited, from a hook or a wrapper the daemon was started in. Setting
/// them here would reach every other test that runs Git at the same time,
/// so the question is put to a child process: this test binary, run with
/// the variable set, asking [`tracks_files_under`] itself.
#[test]
fn tracks_files_under_ignores_the_git_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    seeded_repo(wt);
    write(&wt.join("vendored-target/CACHEDIR.TAG"), SIG.as_bytes());
    git(wt, &["add", "vendored-target"]);
    cargo_tree(&wt.join("loose-target"));
    let other = tmp.path().join("other");
    seeded_repo(&other);

    let test =
        concat!(module_path!(), "::child_tracks_files_under_under_an_inherited_git_environment");
    let test = test.split_once("::").map_or(test, |(_, path)| path);
    for (name, value) in [
        ("GIT_LITERAL_PATHSPECS", "1".to_string()),
        ("GIT_DIR", other.join(".git").display().to_string()),
        ("GIT_INDEX_FILE", other.join(".git/index").display().to_string()),
        ("GIT_WORK_TREE", other.display().to_string()),
    ] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("LOOM_TEST_TRACKS_FILES_UNDER", wt)
            .env(name, &value)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{name}={value}: {stdout}");
        assert!(stdout.contains("answers: Some(true) Some(false)"), "{name}={value}: {stdout}");
    }
}

#[test]
fn git_drops_every_git_variable_and_nothing_else() {
    // Only the two variables are echoed: the environment is never printed.
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "echo \"git=${GIT_DIR-unset} kept=${LOOM_TEST_KEPT-unset}\"",
        ])
        .env("GIT_DIR", "/elsewhere/.git")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("LOOM_TEST_KEPT", "yes");
    let out = git_output(&mut command).unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "git=unset kept=yes");
}

/// #17688: the worktree's index speaks for a directory only when the
/// worktree's own repository owns it. Another repository is named; no
/// answer is an error, never "the worktree's".
#[test]
fn the_repository_owning_a_directory_is_named_or_admitted_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    // Canonical, as the reaper names it: Git's top level is a real path.
    let wt = tmp.path().canonicalize().unwrap();
    seeded_repo(&wt);

    // The worktree's own: at the top and below plain directories.
    assert_eq!(repository_owning(&wt, ".loom-target"), Ok(None));
    fs::create_dir_all(wt.join("src/x")).unwrap();
    assert_eq!(repository_owning(&wt, "src/x/target"), Ok(None));

    // An ordinary clone the worktree's index never lists, at the top and below it.
    seeded_repo(&wt.join("other"));
    assert_eq!(repository_owning(&wt, "other/target"), Ok(Some("other".into())));
    fs::create_dir_all(wt.join("other/deep")).unwrap();
    assert_eq!(repository_owning(&wt, "other/deep/target"), Ok(Some("other".into())));

    // A submodule checkout: `.git` is a file pointing into the worktree's
    // repository, and the worktree's index lists the checkout as a gitlink.
    let vendor = wt.join("vendor");
    seeded_repo(&vendor);
    let rev = git(&vendor, &["rev-parse", "HEAD"]);
    fs::create_dir_all(wt.join(".git/modules")).unwrap();
    fs::rename(vendor.join(".git"), wt.join(".git/modules/vendor")).unwrap();
    write(&vendor.join(".git"), b"gitdir: ../.git/modules/vendor\n");
    git(
        &wt,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{rev},vendor"),
        ],
    );
    assert_eq!(repository_owning(&wt, "vendor/target"), Ok(Some("vendor".into())));

    // The checkout gone: Git resolves to the worktree again, and the index
    // entry is what is left of the submodule.
    fs::remove_file(vendor.join(".git")).unwrap();
    let why = repository_owning(&wt, "vendor/target").unwrap_err();
    assert!(
        why.contains(
            "vendor is a submodule in the worktree's index (mode 160000) but has no checkout"
        ),
        "{why}"
    );

    // A gitfile that points nowhere: Git cannot say, and neither can the reaper.
    // Its sentence after `fatal:` differs between Git versions, so the
    // assertions here stop before it.
    write(&vendor.join(".git"), b"gitdir: /nonexistent/gitdir\n");
    let why = repository_owning(&wt, "vendor/target").unwrap_err();
    assert!(why.starts_with("git cannot say which repository owns vendor: fatal:"), "{why}");
    fs::remove_file(vendor.join(".git")).unwrap();

    // Git failing on the worktree's index is not an answer either.
    fs::create_dir_all(wt.join("src")).unwrap();
    let index = fs::read(wt.join(".git/index")).unwrap();
    fs::write(wt.join(".git/index"), b"invalid index").unwrap();
    let why = repository_owning(&wt, "src/target").unwrap_err();
    fs::write(wt.join(".git/index"), &index).unwrap();
    assert!(
        why.starts_with("git cannot say whether a submodule lies on the way to src/target: fatal:"),
        "{why}"
    );

    // No repository at all.
    let loose = tempfile::tempdir().unwrap();
    let plain = loose.path().join("plain");
    fs::create_dir_all(&plain).unwrap();
    let why = repository_owning(&plain, "target").unwrap_err();
    assert!(
        why.starts_with("git cannot say which repository owns the worktree: fatal:"),
        "{why}"
    );
}

/// #17654: the edges of the nested-repository walk the reaper's end-to-end
/// fixtures do not reach.
#[test]
fn nested_repository_goes_by_name_and_never_through_a_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    let elsewhere = wt.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    seeded_repo(&elsewhere);

    // A symlink to a repository is not walked into.
    write(&wt.join("target/debug/x.d"), b"x");
    symlink(&elsewhere, wt.join("target/debug/linked")).unwrap();
    assert_eq!(nested_repository(wt, "target"), Ok(None));

    // A `.git` that is itself a symlink still marks its directory: the
    // working tree beside it is real and would go.
    fs::create_dir_all(wt.join("target/debug/checkout")).unwrap();
    symlink(elsewhere.join(".git"), wt.join("target/debug/checkout/.git")).unwrap();
    assert_eq!(
        nested_repository(wt, "target"),
        Ok(Some("target/debug/checkout (`.git` entry)".to_string()))
    );

    // A directory that cannot be listed proves nothing.
    let missing = nested_repository(wt, "node_modules").unwrap_err();
    assert!(missing.starts_with("cannot list node_modules:"), "{missing}");
}

/// True when the volume holding `dir` resolves a name whatever its case
/// (APFS and HFS+ by default). The tests that depend on it assert the
/// volume's own answer either way.
pub(crate) fn volume_folds_case(dir: &Path) -> bool {
    fs::write(dir.join("CaseProbe"), b"").unwrap();
    let folds = dir.join("caseprobe").exists();
    fs::remove_file(dir.join("CaseProbe")).unwrap();
    folds
}

/// The name lookup of a case-insensitive, case-preserving volume, which a
/// case-sensitive test host cannot provide: the entry whose stored name
/// matches ignoring ASCII case.
fn folding_lookup(dir: &Path, name: &str) -> io::Result<Option<fs::FileType>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .eq_ignore_ascii_case(name)
        {
            return entry.file_type().map(Some);
        }
    }
    Ok(None)
}

/// #17654 review: Git opens `.git`, `HEAD` and `objects` by name, so on a
/// case-insensitive volume it finds them under any stored case. The walk puts
/// the same question to the volume instead of comparing the spellings a
/// listing returned.
#[test]
fn nested_repository_resolves_git_names_the_way_the_volume_does() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path();
    let folds = volume_folds_case(wt);

    // A linked worktree whose gitfile is stored as `.GiT`. Its Git directory
    // is elsewhere, so no `HEAD` and `objects` pair marks the checkout.
    write(&wt.join("coverage/src/work.txt"), b"uncommitted edit\n");
    write(&wt.join("coverage/src/.GiT"), b"gitdir: /elsewhere/.git/worktrees/src\n");
    // A bare repository stored as `head` and `Objects/`.
    write(&wt.join("node_modules/pkg/bare/head"), b"ref: refs/heads/main\n");
    fs::create_dir_all(wt.join("node_modules/pkg/bare/Objects")).unwrap();

    assert_eq!(
        nested_repository_with(wt, "coverage", &folding_lookup),
        Ok(Some("coverage/src (`.git` file)".to_string()))
    );
    assert_eq!(
        nested_repository_with(wt, "node_modules", &folding_lookup),
        Ok(Some("node_modules/pkg/bare (bare: `HEAD` and `objects`)".to_string()))
    );
    // On the volume this test runs on, the answer is that volume's.
    for dir in ["coverage", "node_modules"] {
        assert_eq!(nested_repository(wt, dir).map(|found| found.is_some()), Ok(folds), "{dir}");
    }

    // The protections do not depend on the lookup. A symlink to a repository
    // is still not walked into,
    fs::create_dir_all(wt.join("elsewhere/.GIT")).unwrap();
    write(&wt.join("target/debug/x.d"), b"x");
    symlink(wt.join("elsewhere"), wt.join("target/debug/linked")).unwrap();
    assert_eq!(nested_repository_with(wt, "target", &folding_lookup), Ok(None));
    // and a name the volume cannot answer for leaves the directory unproven.
    let refused = |_: &Path, _: &str| Err(io::Error::from(io::ErrorKind::PermissionDenied));
    let why = nested_repository_with(wt, "target", &refused).unwrap_err();
    assert!(why.starts_with("cannot look up target/.git:"), "{why}");
}

// ----------------------------------------------------------------------------
// #17652: which files of a proven tree are cargo's
// ----------------------------------------------------------------------------

/// Save a handwritten note at `rel` below `root`, and say where.
fn save(root: &Path, rel: &str) -> PathBuf {
    write(&root.join(rel), b"handwritten note\n");
    PathBuf::from(rel)
}

/// Files a person might save inside a cargo target root, each in the place
/// it is named for: what the host may not discard (#17652).
/// A file a person might save, and where, below a target root.
pub(crate) type Saved = fn(&Path) -> PathBuf;

pub(crate) fn handwritten_files() -> Vec<(&'static str, Saved)> {
    vec![
        ("doc/notes.md", |root| save(root, "doc/notes.md")),
        ("debug/calibration.a", |root| save(root, "debug/calibration.a")),
        ("debug/deps/NOTES.md", |root| save(root, "debug/deps/NOTES.md")),
        ("debug/deps/calibration.a", |root| save(root, "debug/deps/calibration.a")),
        ("debug/build/<pkg>/out/NOTES.md", |root| {
            save(root, &format!("debug/build/{RUN}/out/NOTES.md"))
        }),
        ("debug/.fingerprint/NOTES.md", |root| save(root, "debug/.fingerprint/NOTES.md")),
        ("debug/.fingerprint/<unit>/NOTES.md", |root| {
            save(root, &format!("debug/.fingerprint/{LIB}/NOTES.md"))
        }),
        ("debug/incremental/NOTES.md", |root| save(root, "debug/incremental/NOTES.md")),
        ("debug/examples/NOTES.md", |root| save(root, "debug/examples/NOTES.md")),
        ("tmp/scratch.txt", |root| save(root, "tmp/scratch.txt")),
        ("a library uplifted as a copy, not a hard link", |root| {
            fs::remove_file(root.join("debug/libx.rlib")).unwrap();
            save(root, "debug/libx.rlib")
        }),
        ("a dep-info file nothing wrote", |root| {
            write(&root.join("debug/deps/notes.d"), b"calibrate: tomorrow\n");
            PathBuf::from("debug/deps/notes.d")
        }),
        ("a fingerprint that is not one", |root| {
            write(&root.join(format!("debug/.fingerprint/{LIB}/notes.json")), b"{}");
            PathBuf::from(format!("debug/.fingerprint/{LIB}/notes.json"))
        }),
    ]
}

/// A file no cargo record accounts for is not cargo's, wherever it was
/// saved: beside a `.a` or `.rlib` by extension, inside a unit's fingerprint
/// directory, or in a directory cargo owns. The shape stays cargo's.
#[test]
fn a_file_no_cargo_record_accounts_for_is_not_cargos() {
    let tmp = tempfile::tempdir().unwrap();
    let whole = tmp.path().join("whole");
    cargo_tree(&whole);
    let ownership = cargo_owned(&whole).unwrap();
    assert!(
        ownership.everything_is_cargo(),
        "{:?}",
        ownership.unclaimed().collect::<Vec<_>>()
    );

    for (name, saved) in handwritten_files() {
        let root = tmp.path().join("saved");
        let _ = fs::remove_dir_all(&root);
        cargo_tree(&root);
        let file = saved(&root);
        assert_eq!(prove_build_tree(&root), Ok(()), "{name}: the shape is still cargo's");
        let ownership = cargo_owned(&root).unwrap();
        assert!(!ownership.everything_is_cargo(), "{name}");
        assert!(!ownership.accounts_for(&file), "{name}");
        let unclaimed: Vec<&Path> = ownership.unclaimed().collect();
        assert_eq!(unclaimed, [file.as_path()], "{name}");
        assert!(ownership.accounts_for(Path::new("debug/deps/libx.rlib")), "{name}");
        assert!(ownership.accounts_for(Path::new("debug/x")), "{name}");
        assert!(
            ownership.accounts_for(Path::new("debug/.fingerprint/x-471e31c1ac5b7b48/lib-x.json")),
            "{name}"
        );
    }
}

/// Output no record lists is cargo's by provenance and nobody's by evidence,
/// so it is kept with a handwritten file: rustdoc's, a build script's
/// `OUT_DIR` files, and an incremental session's.
#[test]
fn cargo_output_no_record_lists_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("tree");
    cargo_tree(&root);
    rustdoc_output(&root);
    build_script_output(&root);
    write(&root.join("debug/incremental/x-471e31c1ac5b7b48/s-1/dep-graph.bin"), b"g");
    let ownership = cargo_owned(&root).unwrap();
    let unclaimed: Vec<String> = ownership
        .unclaimed()
        .map(|rel| rel.display().to_string())
        .collect();
    assert_eq!(
        unclaimed,
        [
            "debug/build/x-66ef0570d22b05ac/out/generated.rs",
            "debug/incremental/x-471e31c1ac5b7b48/s-1/dep-graph.bin",
            "doc/x/index.html",
        ]
    );
    assert!(ownership
        .cargo_files()
        .any(|(rel, _)| rel == Path::new("debug/deps/libx.rlib")));
    assert!(ownership
        .cargo_files()
        .any(|(rel, _)| rel == Path::new("debug/build/x-66ef0570d22b05ac/output")));
}

/// A record speaks only for the tree it was written in. A tree moved from
/// where it was built keeps its artifacts: the paths its dep-info names are
/// not files here any more.
#[test]
fn records_from_another_location_account_for_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let before = tmp.path().join("before");
    cargo_tree(&before);
    let after = tmp.path().join("after");
    fs::rename(&before, &after).unwrap();
    let ownership = cargo_owned(&after).unwrap();
    assert!(!ownership.accounts_for(Path::new("debug/deps/libx.rlib")));
    assert!(!ownership.accounts_for(Path::new("debug/x")));
    assert!(ownership.accounts_for(Path::new("debug/.fingerprint/x-471e31c1ac5b7b48/lib-x.json")));
    let why = cargo_owned(&tmp.path().join("absent")).unwrap_err();
    assert!(why.starts_with("cannot resolve "), "{why}");
}

/// A dep-info record may name files outside the tree it lies in; a path
/// there is never followed.
#[test]
fn a_record_naming_a_file_outside_the_tree_accounts_for_nothing_there() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("tree");
    cargo_tree(&root);
    let outside = tmp.path().join("outside.rlib");
    write(&outside, &[7u8; 16]);
    write(
        &root.join("debug/deps/other.d"),
        format!("{}: src/lib.rs\n\nsrc/lib.rs:\n", outside.display()).as_bytes(),
    );
    let ownership = cargo_owned(&root).unwrap();
    assert!(!ownership.accounts_for(Path::new("debug/deps/other.d")));
    assert_eq!(fs::read(&outside).unwrap(), [7u8; 16]);
}

/// The `pr-<N>` classifier's share: a file no record accounts for, in a
/// marked directory that passes the proof, is user work on its own.
#[test]
fn a_file_no_cargo_record_accounts_for_inside_a_proven_tree_is_user_work() {
    for (name, saved) in handwritten_files() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        seeded_repo(wt);
        let root = wt.join(".loom-target");
        cargo_tree(&root);
        let file = saved(&root);
        assert!(has_untracked_user_work(wt), "{name}");
        fs::remove_file(root.join(&file)).unwrap();
        assert!(!has_untracked_user_work(wt), "{name}: without it the tree is all cargo's");
    }
}

// ----------------------------------------------------------------------------
// #17652: a target root the real cargo built
// ----------------------------------------------------------------------------

/// The toolchain rustup resolves for this test binary, so that a cargo
/// started in a temp dir, where no `rust-toolchain.toml` reaches, builds with
/// the one this repository pins rather than with the default.
fn active_rustup_toolchain() -> Option<String> {
    let out = Command::new("rustup")
        .args(["show", "active-toolchain"])
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .map(str::to_owned)
    })?
}

/// A library with a build script that writes into `OUT_DIR`, an example and
/// an integration test: one of every kind of output a target root holds.
fn throwaway_package(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        b"[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    write(
        &dir.join("build.rs"),
        br#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        std::path::Path::new(&out).join("generated.rs"),
        "pub const X: u8 = 1;\n",
    )
    .unwrap();
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
    );
    write(
        &dir.join("src/lib.rs"),
        b"include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\npub fn f() -> u8 {\n    X\n}\n",
    );
    write(
        &dir.join("examples/ex.rs"),
        b"fn main() {\n    println!(\"{}\", probe::f());\n}\n",
    );
    write(
        &dir.join("tests/int.rs"),
        b"#[test]\nfn t() {\n    assert_eq!(probe::f(), 1);\n}\n",
    );
}

/// Run `cargo` with `args` on `package`, building into `target` in an empty
/// `CARGO_HOME`, so no host configuration shapes the tree, and with the
/// toolchain this repository pins. `env` is set on top of that.
fn cargo_into(
    package: &Path,
    target: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> Result<(), String> {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new("cargo");
    command
        .current_dir(package)
        .args(args)
        .arg("--target-dir")
        .arg(target)
        .env("CARGO_HOME", home.path())
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CARGO_BUILD_BUILD_DIR");
    for (name, value) in env {
        command.env(name, value);
    }
    if let Some(toolchain) = active_rustup_toolchain() {
        command.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    let out = command
        .output()
        .map_err(|e| format!("cargo cannot run: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo {} failed:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

/// Build `package` into `target` the way a checkout is built: the example,
/// the test binaries (which makes `tmp/`) and the documentation.
fn real_cargo_build(package: &Path, target: &Path) -> Result<(), String> {
    for args in [
        &["build", "--offline", "--examples"][..],
        &["test", "--offline", "--no-run"],
        &["doc", "--offline", "--no-deps"],
    ] {
        cargo_into(package, target, args, &[])?;
    }
    Ok(())
}

/// Whether the cargo that built into `target` lays the profile directory
/// `profile` (below it) out as the pinned toolchain does, with a
/// `.fingerprint/` of its own and the library in `deps/`. Cargo 1.100 does
/// not: that layout is #17762's.
fn pinned_layout(target: &Path, profile: &Path) -> bool {
    let profile = target.join(profile);
    let rlib = fs::read_dir(profile.join("deps")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "rlib"))
    });
    rlib && profile.join(".fingerprint").is_dir()
}

/// The triple rustc builds for by default, which is the directory cargo
/// builds into under `--target`: the `host:` line of `rustc -vV`, asked of
/// the toolchain the tests build with.
pub(crate) fn host_triple() -> Option<String> {
    let mut command = Command::new("rustc");
    command.arg("-vV");
    if let Some(toolchain) = active_rustup_toolchain() {
        command.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    let out = command.output().ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .map(str::to_owned)
    })?
}

/// Say why a test of the pinned layout (#17655) ends without asserting: the
/// cargo on `PATH` lays a target root out as cargo 1.100 does, which is
/// #17762's.
pub(crate) fn not_the_pinned_layout() {
    eprintln!("the cargo on PATH lays a target root out as cargo 1.100 does: #17762's");
}

/// A target root at `target` that the cargo on `PATH` built. `Ok(false)`
/// when that cargo lays a target root out other than the pinned toolchain
/// does: the newer layout is #17762's, not #17652's.
///
/// # Errors
///
/// Cargo cannot run or a build fails.
pub(crate) fn real_cargo_tree(target: &Path) -> Result<bool, String> {
    let package = tempfile::tempdir().unwrap();
    throwaway_package(package.path());
    real_cargo_build(package.path(), target)?;
    if !pinned_layout(target, Path::new("debug")) {
        not_the_pinned_layout();
        return Ok(false);
    }
    Ok(true)
}

/// A library with a build script that writes nothing into `OUT_DIR`.
fn quiet_package(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        b"[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    write(
        &dir.join("build.rs"),
        b"fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
    );
    write(&dir.join("src/lib.rs"), b"pub fn f() -> u8 {\n    1\n}\n");
}

/// A target root at `target` that the cargo on `PATH` built with `cargo
/// build`, for the host triple (`Some`) or without one: with
/// `CARGO_INCREMENTAL=0` and a build script that writes nothing, it holds no
/// `doc/`, no `OUT_DIR` file and no incremental session, so nothing lies
/// outside cargo's records.
///
/// `false` when that cargo lays a target root out other than the pinned
/// toolchain does, saying so ([`not_the_pinned_layout`]).
pub(crate) fn real_quiet_tree(target: &Path, triple: Option<&str>) -> bool {
    let package = tempfile::tempdir().unwrap();
    quiet_package(package.path());
    let mut args = vec!["build", "--offline"];
    if let Some(triple) = triple {
        args.extend(["--target", triple]);
    }
    cargo_into(package.path(), target, &args, &[("CARGO_INCREMENTAL", "0")]).unwrap();
    let profile = Path::new(triple.unwrap_or("")).join("debug");
    if !pinned_layout(target, &profile) {
        not_the_pinned_layout();
        return false;
    }
    true
}

// ----------------------------------------------------------------------------
// #17655: what the pinned cargo writes into a target root
// ----------------------------------------------------------------------------

/// A root the pinned cargo built passes the proof with nothing removed from
/// it: built, documented, and each again for the host triple. The proof used
/// to reject the lock file it takes in a profile, rustdoc's fingerprint and
/// the cache tag it writes into a triple directory; cargo's records account
/// for each. What it does not write there still fails the proof.
#[test]
fn a_root_the_pinned_cargo_built_passes_the_proof_with_nothing_removed() {
    let Some(triple) = host_triple() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".loom-target");
    let package = tempfile::tempdir().unwrap();
    throwaway_package(package.path());
    let build = |args: &[&str]| {
        cargo_into(package.path(), &root, args, &[]).unwrap();
        assert_eq!(prove_build_tree(&root), Ok(()), "after `cargo {}`", args.join(" "));
    };
    build(&["build", "--offline"]);
    if !pinned_layout(&root, Path::new("debug")) {
        not_the_pinned_layout();
        return;
    }
    build(&["doc", "--offline", "--no-deps"]);
    build(&["build", "--offline", "--target", &triple]);
    build(&["doc", "--offline", "--no-deps", "--target", &triple]);

    for rel in [
        ".rustdoc_fingerprint.json".to_string(),
        "debug/.cargo-build-lock".to_string(),
        format!("{triple}/CACHEDIR.TAG"),
        format!("{triple}/.rustdoc_fingerprint.json"),
        format!("{triple}/debug/.cargo-build-lock"),
    ] {
        assert!(root.join(&rel).is_file(), "{rel}: cargo did not write it");
        assert!(cargo_owned(&root).unwrap().accounts_for(Path::new(&rel)), "{rel}");
    }

    // A file the proof does not know still fails it, in a profile and in a
    // triple directory.
    for rel in ["debug/TODO".to_string(), format!("{triple}/TODO")] {
        write(&root.join(&rel), b"remember");
        assert!(prove_build_tree(&root).is_err(), "{rel}");
        fs::remove_file(root.join(&rel)).unwrap();
    }
    assert_eq!(prove_build_tree(&root), Ok(()));
}

/// [`real_cargo_tree`] hands back the tree as cargo wrote it, the lock file
/// and rustdoc's fingerprint included, and the proof and the records take
/// them as they are.
#[test]
fn real_cargo_tree_keeps_what_cargo_wrote() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("tree");
    match real_cargo_tree(&root) {
        Ok(true) => {}
        Ok(false) => return,
        Err(why) => panic!("{why}"),
    }
    let kept = [
        "debug/.cargo-build-lock",
        ".rustdoc_fingerprint.json",
        "debug/.cargo-lock",
        "debug/.cargo-artifact-lock",
    ];
    for rel in kept {
        assert!(root.join(rel).is_file(), "{rel}");
        assert!(cargo_owned(&root).unwrap().accounts_for(Path::new(rel)), "{rel}");
    }
    assert_eq!(prove_build_tree(&root), Ok(()));
}

/// A root the pinned cargo built with nothing in it that no record lists is
/// all cargo's, so while it is unignored it is not untracked user work:
/// built for the host triple and without one alike.
#[test]
fn a_quiet_root_the_pinned_cargo_built_is_not_user_work() {
    let Some(triple) = host_triple() else {
        return;
    };
    for target in [None, Some(triple.as_str())] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        seeded_repo(wt);
        write(&wt.join(".loom-managed"), b"");
        let root = wt.join(".loom-target");
        if !real_quiet_tree(&root, target) {
            return;
        }
        let case = format!("--target {target:?}");
        assert!(
            git(
                wt,
                &[
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "--",
                    ".loom-target"
                ]
            )
            .contains(".loom-target"),
            "{case}: not ignored"
        );
        let ownership = cargo_owned(&root).unwrap();
        assert!(
            ownership.everything_is_cargo(),
            "{case}: {:?}",
            ownership.unclaimed().collect::<Vec<_>>()
        );
        assert_eq!(prove_build_tree(&root), Ok(()), "{case}");
        assert!(!has_untracked_user_work(wt), "{case}");

        // One file of a person's, and the same root is user work again.
        write(&root.join("debug/TODO"), b"remember");
        assert!(has_untracked_user_work(wt), "{case}: with a note in it");
    }
}
