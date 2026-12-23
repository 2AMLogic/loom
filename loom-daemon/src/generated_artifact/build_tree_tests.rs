//! Tests for name-independent build-tree discovery and proof (#11193).
//! [`cargo_tree`] and friends are shared with the reaper's tests.

use super::*;
use crate::test_git_helpers::run as git;
use std::os::unix::fs::symlink;

pub(crate) const SIG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";
pub(crate) const RUSTC_INFO: &str = r#"{"rustc_fingerprint":123,"outputs":{}}"#;

pub(crate) fn write(path: &Path, body: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A realistic cargo target root at `dir`: both markers, a `debug/` profile
/// with cargo's own subdirectories, an executable, a dep-info file and a
/// `.cargo-lock`, a target-triple `release/` profile, and `doc/`.
pub(crate) fn cargo_tree(dir: &Path) {
    write(&dir.join("CACHEDIR.TAG"), SIG.as_bytes());
    write(&dir.join(".rustc_info.json"), RUSTC_INFO.as_bytes());
    write(&dir.join("debug/.fingerprint/x-1/lib-x"), b"fp");
    write(&dir.join("debug/deps/libx-1.rlib"), &[7u8; 4096]);
    write(&dir.join("debug/build/x-1/out/generated.rs"), b"pub const X: u8 = 1;");
    write(&dir.join("debug/incremental/x-1/s-1/dep-graph.bin"), b"g");
    write(&dir.join("debug/.cargo-lock"), b"");
    write(&dir.join("debug/x.d"), b"x: src/main.rs");
    write(&dir.join("debug/x"), b"\x7fELF");
    fs::set_permissions(dir.join("debug/x"), fs::Permissions::from_mode(0o755)).unwrap();
    write(&dir.join("x86_64-unknown-linux-gnu/release/.fingerprint/y-1/f"), b"fp");
    write(&dir.join("x86_64-unknown-linux-gnu/release/deps/liby-1.rmeta"), b"m");
    write(&dir.join("doc/x/index.html"), b"<html>");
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
