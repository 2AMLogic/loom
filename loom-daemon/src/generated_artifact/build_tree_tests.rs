//! Tests for name-independent build-tree discovery and proof (#11193).
//! [`cargo_tree`] and friends are shared with the reaper's tests.

use super::*;
use crate::test_git_helpers::run as git;
use std::os::unix::fs::symlink;

pub(crate) const SIG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";
pub(crate) const RUSTC_INFO: &str = r#"{"rustc_fingerprint":123,"outputs":{}}"#;
pub(crate) const RUSTDOC_FINGERPRINT: &str =
    r#"{"rustc_vv":"rustc 1.98.1 (48a229cea 2026-09-01)\n"}"#;
/// What rustc writes to the `output-<stem>` file beside a fingerprint, which
/// cargo 1.100's layout keeps for each unit it built.
const RUSTC_OUTPUT: &str =
    r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[]}"#;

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

/// The directory cargo 1.100 gives each unit of package `x`, below the
/// profile's `build/<pkg>/` and named by the unit's hash alone.
const LIB_DIR: &str = "debug/build/x/471e31c1ac5b7b48";
const BIN_DIR: &str = "debug/build/x/9aa44df2377c095f";
const EXAMPLE_DIR: &str = "debug/build/x/2f5e8607971ff08c";
const SCRIPT_DIR: &str = "debug/build/x/b5932237ad4dbba9";
const RUN_DIR: &str = "debug/build/x/66ef0570d22b05ac";

const TIMESTAMP: &[u8] = b"This file has an mtime of when this was started.";

/// A fingerprint record as cargo writes it: its rustc hash, and the `local`
/// entries naming the unit's own files.
fn fingerprint_json(local: &str) -> String {
    format!(
        r#"{{"rustc":1625334936438085654,"features":"[]","declared_features":"[]","target":1,"profile":1,"path":1,"deps":[],"local":[{local}],"rustflags":[],"config":1,"compile_kind":0}}"#
    )
}

/// The `local` entry of a fingerprint naming the unit's dep-info copy at the
/// root-relative `dep_info`.
fn check_dep_info(dep_info: &str) -> String {
    format!(r#"{{"CheckDepInfo":{{"dep_info":"{dep_info}","checksum":false}}}}"#)
}

fn dep_info_entry(unit: &str, stem: &str) -> String {
    check_dep_info(&format!("debug/.fingerprint/{unit}/dep-{stem}"))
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

/// Uplift `from` into `to` as cargo does, as a hard link in place of
/// whatever was uplifted there before.
fn hard_link(from: PathBuf, to: PathBuf) {
    let _ = fs::remove_file(&to);
    fs::hard_link(from, to).unwrap();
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

/// A cargo target root at `dir` in the shape cargo 1.100 writes it (#17762),
/// with the units and records of [`cargo_tree`]: a file is cargo's in one
/// layout exactly when it is in the other. There is no `.fingerprint/` and
/// no `deps/`. Below `debug/build/<pkg>/` each unit has a directory of its
/// own, named by its hash: what the pinned layout keeps in
/// `.fingerprint/<unit>/` is its `fingerprint/`, with rustc's `output-` file
/// beside it, and what the unit built is its `out/`, the dep-info with it.
/// A build script's run keeps its records in `run/`, its log named `stdout`,
/// and the script's `OUT_DIR` is its `out/`. What cargo uplifts it
/// hard-links into the profile directory and `examples/`, a `.d` beside it.
pub(crate) fn cargo_tree_per_unit(dir: &Path) {
    write(&dir.join("CACHEDIR.TAG"), SIG.as_bytes());
    write(&dir.join(".rustc_info.json"), RUSTC_INFO.as_bytes());
    write(&dir.join(".rustdoc_fingerprint.json"), RUSTDOC_FINGERPRINT.as_bytes());

    // A unit's `fingerprint/`: its record, the hash and companions cargo
    // keeps beside it, and its timestamp.
    let fingerprint = |unit: &str, stem: &str| {
        let fingerprints = dir.join(unit).join("fingerprint");
        let dep_info = format!("{unit}/fingerprint/dep-{stem}");
        write(
            &fingerprints.join(format!("{stem}.json")),
            fingerprint_json(&check_dep_info(&dep_info)).as_bytes(),
        );
        write(&fingerprints.join(stem), b"cb87854d60835ca1");
        write(&fingerprints.join(format!("dep-{stem}")), b"\x01\x00\x00\x00");
        write(&fingerprints.join(format!("output-{stem}")), RUSTC_OUTPUT.as_bytes());
        write(&fingerprints.join("invoked.timestamp"), TIMESTAMP);
    };
    // What a unit built, in its `out/`: `outputs[0]` is the dep-info record,
    // which names every output, itself included.
    let built = |unit: &str, outputs: &[&str], source: &str| {
        let out = dir.join(unit).join("out");
        for output in outputs {
            let path = out.join(output);
            match Path::new(output).extension().and_then(|e| e.to_str()) {
                Some("rlib") => write(&path, &[7u8; 4096]),
                Some("rmeta") => write(&path, b"m"),
                Some("d") => {}
                _ => executable(&path, b"\x7fELF"),
            }
        }
        let named: Vec<String> = outputs
            .iter()
            .map(|output| format!("{unit}/out/{output}"))
            .collect();
        let named: Vec<&str> = named.iter().map(String::as_str).collect();
        write(&out.join(outputs[0]), &dep_info(dir, &named, source));
    };

    // The library.
    fingerprint(LIB_DIR, "lib-x");
    built(
        LIB_DIR,
        &[
            "x-471e31c1ac5b7b48.d",
            "libx-471e31c1ac5b7b48.rlib",
            "libx-471e31c1ac5b7b48.rmeta",
        ],
        "src/lib.rs",
    );

    // The binary, uplifted into the profile directory as a hard link.
    fingerprint(BIN_DIR, "bin-x");
    built(BIN_DIR, &["x.d", "x"], "src/main.rs");
    hard_link(dir.join(BIN_DIR).join("out/x"), dir.join("debug/x"));
    write(&dir.join("debug/x.d"), &dep_info(dir, &["debug/x"], "src/main.rs"));

    // The build script's binary.
    fingerprint(SCRIPT_DIR, "build-script-build-script-build");
    built(SCRIPT_DIR, &["build_script_build.d", "build_script_build"], "build.rs");

    // Its run: the record names the log in `run/`; the `out/` is the
    // script's `OUT_DIR`.
    let run_fingerprint = dir.join(RUN_DIR).join("fingerprint");
    write(
        &run_fingerprint.join("run-build-script-build-script-build.json"),
        fingerprint_json(&format!(
            r#"{{"RerunIfChanged":{{"output":"{RUN_DIR}/run/stdout","paths":["build.rs"]}}}}"#
        ))
        .as_bytes(),
    );
    write(
        &run_fingerprint.join("run-build-script-build-script-build"),
        b"0363c20da951002f",
    );
    let run = dir.join(RUN_DIR).join("run");
    write(&run.join("stdout"), b"cargo:rerun-if-changed=build.rs\n");
    write(&run.join("stderr"), b"");
    write(
        &run.join("root-output"),
        dir.join(RUN_DIR)
            .join("out")
            .display()
            .to_string()
            .as_bytes(),
    );
    write(&run.join("invoked.timestamp"), TIMESTAMP);
    fs::create_dir_all(dir.join(RUN_DIR).join("out")).unwrap();

    // The example, uplifted into `examples/` as a hard link.
    fs::create_dir_all(dir.join("debug/examples")).unwrap();
    fingerprint(EXAMPLE_DIR, "example-x");
    built(EXAMPLE_DIR, &["x.d", "x"], "examples/x.rs");
    hard_link(dir.join(EXAMPLE_DIR).join("out/x"), dir.join("debug/examples/x"));
    write(
        &dir.join("debug/examples/x.d"),
        &dep_info(dir, &["debug/examples/x"], "examples/x.rs"),
    );

    write(&dir.join("debug/.cargo-lock"), b"");
    write(&dir.join("debug/.cargo-build-lock"), b"");
    fs::create_dir_all(dir.join("debug/incremental")).unwrap();

    // A release profile under a target triple, tagged as a cache directory.
    let triple = "x86_64-unknown-linux-gnu";
    write(&dir.join(triple).join("CACHEDIR.TAG"), SIG.as_bytes());
    write(
        &dir.join(triple).join(".rustdoc_fingerprint.json"),
        RUSTDOC_FINGERPRINT.as_bytes(),
    );
    let unit = format!("{triple}/release/build/y/0f1e2d3c4b5a6978");
    fingerprint(&unit, "lib-y");
    built(&unit, &["y-0f1e2d3c4b5a6978.d", "liby-0f1e2d3c4b5a6978.rmeta"], "src/lib.rs");
}

/// Rustdoc's output. No cargo record lists a file of it, so the host pass
/// keeps all of it.
pub(crate) fn rustdoc_output(dir: &Path) {
    write(&dir.join("doc/x/index.html"), b"<html>");
}

/// What a build script wrote into its `OUT_DIR`. Cargo records the directory
/// and never its files, so the host pass keeps them: it cannot tell these
/// from a note saved beside them.
pub(crate) fn build_script_output(dir: &Path, layout: Layout) {
    let file = layout.script_output(dir);
    write(&file, b"pub const X: u8 = 1;");
}

/// A target root in one of the two layouts a cargo writes, for what must
/// hold in both: the pinned toolchain's, where a profile's units share
/// `.fingerprint/` and `deps/`, and cargo 1.100's, where each unit has a
/// directory of its own below `build/<pkg>/` (#17762).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    Pinned,
    PerUnit,
}

impl Layout {
    pub(crate) const ALL: [Self; 2] = [Self::Pinned, Self::PerUnit];

    /// For a test's messages.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pinned => "the pinned layout",
            Self::PerUnit => "cargo 1.100's layout",
        }
    }

    /// The layout the profile directory `profile` below a target root at
    /// `target` is written in: `None` when it is neither, as after a build
    /// that was cut short.
    pub(crate) fn of_target(target: &Path, profile: &Path) -> Option<Self> {
        let profile = target.join(profile);
        if profile.join(".fingerprint").is_dir() {
            return Some(Self::Pinned);
        }
        let units = fs::read_dir(profile.join("build")).ok()?;
        units
            .flatten()
            .filter(|package| package.file_type().is_ok_and(|t| t.is_dir()))
            .any(|package| {
                fs::read_dir(package.path()).is_ok_and(|units| {
                    units
                        .flatten()
                        .any(|unit| unit.path().join("fingerprint").is_dir())
                })
            })
            .then_some(Self::PerUnit)
    }

    /// A whole tree at `dir`, every file in it cargo's.
    pub(crate) fn tree(self, dir: &Path) {
        match self {
            Self::Pinned => cargo_tree(dir),
            Self::PerUnit => cargo_tree_per_unit(dir),
        }
    }

    /// The library cargo built, root-relative: a dep-info record names it,
    /// and the host pass frees it.
    pub(crate) fn library(self) -> &'static str {
        match self {
            Self::Pinned => "debug/deps/libx.rlib",
            Self::PerUnit => "debug/build/x/471e31c1ac5b7b48/out/libx-471e31c1ac5b7b48.rlib",
        }
    }

    /// A fingerprint record, root-relative.
    pub(crate) fn record(self) -> &'static str {
        match self {
            Self::Pinned => "debug/.fingerprint/x-471e31c1ac5b7b48/lib-x.json",
            Self::PerUnit => "debug/build/x/471e31c1ac5b7b48/fingerprint/lib-x.json",
        }
    }

    /// The log of a build script's run, root-relative.
    pub(crate) fn run_log(self) -> &'static str {
        match self {
            Self::Pinned => "debug/build/x-66ef0570d22b05ac/output",
            Self::PerUnit => "debug/build/x/66ef0570d22b05ac/run/stdout",
        }
    }

    /// What a build script wrote into its `OUT_DIR`: no record lists it.
    pub(crate) fn script_output(self, dir: &Path) -> PathBuf {
        dir.join(match self {
            Self::Pinned => "debug/build/x-66ef0570d22b05ac/out/generated.rs",
            Self::PerUnit => "debug/build/x/66ef0570d22b05ac/out/generated.rs",
        })
    }

    /// Where a person might save a file, each in the place it is named for.
    pub(crate) fn handwritten(self) -> Vec<(&'static str, Saved)> {
        match self {
            Self::Pinned => handwritten_files(),
            Self::PerUnit => handwritten_files_per_unit(),
        }
    }

    /// What a host pass takes from a whole tree whose only output no record
    /// lists is a build script's: each is gone after it.
    pub(crate) fn freed(self) -> Vec<&'static str> {
        match self {
            Self::Pinned => vec![
                "debug/deps",
                "debug/examples",
                "debug/.fingerprint",
                "debug/build/x-66ef0570d22b05ac/output",
                "debug/build/x-b5932237ad4dbba9",
            ],
            Self::PerUnit => vec![
                "debug/build/x/471e31c1ac5b7b48",
                "debug/build/x/9aa44df2377c095f",
                "debug/build/x/2f5e8607971ff08c",
                "debug/build/x/b5932237ad4dbba9",
                "debug/build/x/66ef0570d22b05ac/fingerprint",
                "debug/build/x/66ef0570d22b05ac/run",
                "debug/examples",
                "debug/x",
                "debug/x.d",
            ],
        }
    }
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

/// The same, in cargo 1.100's layout: where that layout keeps a unit's
/// records, its output, and a build script's run records (#17762), and the
/// places of the pinned layout it still accepts by name.
fn handwritten_files_per_unit() -> Vec<(&'static str, Saved)> {
    vec![
        ("doc/notes.md", |root| save(root, "doc/notes.md")),
        ("debug/calibration.a", |root| save(root, "debug/calibration.a")),
        ("debug/deps/NOTES.md", |root| save(root, "debug/deps/NOTES.md")),
        ("debug/build/<pkg>/<unit>/out/NOTES.md", |root| {
            save(root, &format!("{LIB_DIR}/out/NOTES.md"))
        }),
        ("debug/build/<pkg>/<unit>/out/calibration.rlib", |root| {
            save(root, &format!("{LIB_DIR}/out/calibration.rlib"))
        }),
        ("debug/build/<pkg>/out/NOTES.md", |root| {
            save(root, &format!("{RUN_DIR}/out/NOTES.md"))
        }),
        ("debug/build/<pkg>/<unit>/fingerprint/NOTES.md", |root| {
            save(root, &format!("{LIB_DIR}/fingerprint/NOTES.md"))
        }),
        ("debug/build/<pkg>/<unit>/NOTES.md", |root| {
            save(root, &format!("{LIB_DIR}/NOTES.md"))
        }),
        ("debug/build/<pkg>/NOTES.md", |root| save(root, "debug/build/x/NOTES.md")),
        ("debug/build/NOTES.md", |root| save(root, "debug/build/NOTES.md")),
        ("debug/build/<pkg>/<unit>/run/NOTES.md", |root| {
            save(root, &format!("{RUN_DIR}/run/NOTES.md"))
        }),
        ("the pinned layout's log name in run/", |root| {
            save(root, &format!("{RUN_DIR}/run/output"))
        }),
        ("debug/incremental/NOTES.md", |root| save(root, "debug/incremental/NOTES.md")),
        ("debug/examples/NOTES.md", |root| save(root, "debug/examples/NOTES.md")),
        ("tmp/scratch.txt", |root| save(root, "tmp/scratch.txt")),
        ("a dep-info file nothing wrote", |root| {
            write(&root.join(format!("{LIB_DIR}/out/notes.d")), b"calibrate: tomorrow\n");
            PathBuf::from(format!("{LIB_DIR}/out/notes.d"))
        }),
        ("a fingerprint that is not one", |root| {
            write(&root.join(format!("{LIB_DIR}/fingerprint/notes.json")), b"{}");
            PathBuf::from(format!("{LIB_DIR}/fingerprint/notes.json"))
        }),
    ]
}

/// A file no cargo record accounts for is not cargo's, wherever it was
/// saved: beside a `.a` or `.rlib` by extension, inside a unit's fingerprint
/// directory, or in a directory cargo owns. The shape stays cargo's, in
/// either layout.
#[test]
fn a_file_no_cargo_record_accounts_for_is_not_cargos() {
    for layout in Layout::ALL {
        let tmp = tempfile::tempdir().unwrap();
        let whole = tmp.path().join("whole");
        layout.tree(&whole);
        let ownership = cargo_owned(&whole).unwrap();
        assert!(
            ownership.everything_is_cargo(),
            "{}: {:?}",
            layout.name(),
            ownership.unclaimed().collect::<Vec<_>>()
        );

        for (name, saved) in layout.handwritten() {
            let root = tmp.path().join("saved");
            let _ = fs::remove_dir_all(&root);
            layout.tree(&root);
            let file = saved(&root);
            let case = format!("{}: {name}", layout.name());
            assert_eq!(prove_build_tree(&root), Ok(()), "{case}: the shape is still cargo's");
            let ownership = cargo_owned(&root).unwrap();
            assert!(!ownership.everything_is_cargo(), "{case}");
            assert!(!ownership.accounts_for(&file), "{case}");
            let unclaimed: Vec<&Path> = ownership.unclaimed().collect();
            assert_eq!(unclaimed, [file.as_path()], "{case}");
            assert!(ownership.accounts_for(Path::new(layout.library())), "{case}");
            assert!(ownership.accounts_for(Path::new("debug/x")), "{case}");
            assert!(ownership.accounts_for(Path::new(layout.record())), "{case}");
        }
    }
}

/// Output no record lists is cargo's by provenance and nobody's by evidence,
/// so it is kept with a handwritten file: rustdoc's, a build script's
/// `OUT_DIR` files, and an incremental session's. The records are read in
/// either layout: the library and the run's log are cargo's.
#[test]
fn cargo_output_no_record_lists_is_kept() {
    for layout in Layout::ALL {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        layout.tree(&root);
        rustdoc_output(&root);
        build_script_output(&root, layout);
        write(&root.join("debug/incremental/x-471e31c1ac5b7b48/s-1/dep-graph.bin"), b"g");
        let ownership = cargo_owned(&root).unwrap();
        let generated = layout.script_output(&root);
        let mut expected = vec![
            generated.strip_prefix(&root).unwrap().to_path_buf(),
            PathBuf::from("debug/incremental/x-471e31c1ac5b7b48/s-1/dep-graph.bin"),
            PathBuf::from("doc/x/index.html"),
        ];
        expected.sort();
        let unclaimed: Vec<PathBuf> = ownership.unclaimed().map(Path::to_path_buf).collect();
        assert_eq!(unclaimed, expected, "{}", layout.name());
        for cargo in [layout.library(), layout.run_log()] {
            assert!(
                ownership
                    .cargo_files()
                    .any(|(rel, _)| rel == Path::new(cargo)),
                "{}: {cargo}",
                layout.name()
            );
        }
    }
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
/// marked directory that passes the proof, is user work on its own, in
/// either layout.
#[test]
fn a_file_no_cargo_record_accounts_for_inside_a_proven_tree_is_user_work() {
    for layout in Layout::ALL {
        for (name, saved) in layout.handwritten() {
            let tmp = tempfile::tempdir().unwrap();
            let wt = tmp.path();
            seeded_repo(wt);
            let root = wt.join(".loom-target");
            layout.tree(&root);
            let file = saved(&root);
            let case = format!("{}: {name}", layout.name());
            assert!(has_untracked_user_work(wt), "{case}");
            fs::remove_file(root.join(&file)).unwrap();
            assert!(!has_untracked_user_work(wt), "{case}: without it the tree is all cargo's");
        }
    }
}

// ----------------------------------------------------------------------------
// #17762: the layout of cargo 1.100
// ----------------------------------------------------------------------------

/// A target root in cargo 1.100's layout passes the proof, for the host and
/// under a triple, where the pinned layout's `.fingerprint/` and `deps/`
/// are not there to vouch for it. What is not cargo's still fails it, and a
/// fingerprint directory reached through a symlink vouches for nothing.
#[test]
fn proof_accepts_the_layout_of_cargo_1100() {
    let tmp = tempfile::tempdir().unwrap();
    let ok = tmp.path().join("ok");
    cargo_tree_per_unit(&ok);
    assert_eq!(prove_build_tree(&ok), Ok(()));
    assert!(!ok.join("debug/.fingerprint").exists());
    assert!(!ok.join("debug/deps").exists());
    assert!(cargo_owned(&ok).unwrap().everything_is_cargo());

    // A note in a profile, and beside a triple's profiles.
    let note = tmp.path().join("note");
    cargo_tree_per_unit(&note);
    write(&note.join("debug/TODO"), b"remember");
    assert!(prove_build_tree(&note).unwrap_err().contains("`debug`"));
    fs::remove_file(note.join("debug/TODO")).unwrap();
    write(&note.join("x86_64-unknown-linux-gnu/TODO"), b"remember");
    assert!(prove_build_tree(&note)
        .unwrap_err()
        .contains("`x86_64-unknown-linux-gnu`"));
    fs::remove_file(note.join("x86_64-unknown-linux-gnu/TODO")).unwrap();
    assert_eq!(prove_build_tree(&note), Ok(()));

    // A package directory, a unit's directory, or its `fingerprint/` that is
    // a symlink: the profile no longer carries a record of its own.
    let elsewhere = tmp.path().join("elsewhere");
    let others = [BIN_DIR, SCRIPT_DIR, RUN_DIR, EXAMPLE_DIR];
    let cases: [(&str, &str, &[&str]); 3] = [
        ("a symlinked package directory", "debug/build/x", &[]),
        ("a symlinked unit directory", LIB_DIR, &others),
        ("a symlinked fingerprint directory", &format!("{LIB_DIR}/fingerprint"), &others),
    ];
    for (name, rel, remove_first) in cases {
        let _ = fs::remove_dir_all(&elsewhere);
        fs::create_dir_all(&elsewhere).unwrap();
        let root = tmp.path().join("linked");
        let _ = fs::remove_dir_all(&root);
        cargo_tree_per_unit(&root);
        for other in remove_first {
            fs::remove_dir_all(root.join(other)).unwrap();
        }
        let moved = elsewhere.join("moved");
        fs::rename(root.join(rel), &moved).unwrap();
        symlink(&moved, root.join(rel)).unwrap();
        let why = prove_build_tree(&root).unwrap_err();
        assert!(why.contains("`debug`"), "{name}: {why}");
    }
}

/// A root built in both layouts holds both, and each record is read where it
/// lies.
#[test]
fn a_root_built_in_both_layouts_is_all_cargos() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("both");
    cargo_tree(&root);
    cargo_tree_per_unit(&root);
    assert_eq!(prove_build_tree(&root), Ok(()));
    assert_eq!(
        Layout::of_target(&root, Path::new("debug")),
        Some(Layout::Pinned),
        "the pinned layout is told first"
    );
    let ownership = cargo_owned(&root).unwrap();
    assert!(
        ownership.everything_is_cargo(),
        "{:?}",
        ownership.unclaimed().collect::<Vec<_>>()
    );
    for cargo in [
        "debug/deps/libx.rlib",
        "debug/build/x-66ef0570d22b05ac/output",
        "debug/build/x/471e31c1ac5b7b48/out/libx-471e31c1ac5b7b48.rlib",
        "debug/build/x/66ef0570d22b05ac/run/stdout",
    ] {
        assert!(ownership.accounts_for(Path::new(cargo)), "{cargo}");
    }
}

/// The layout a real target root was written in is told from its profile,
/// and a profile with no unit in it is neither.
#[test]
fn the_layout_of_a_target_root_is_told_from_its_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let pinned = tmp.path().join("pinned");
    cargo_tree(&pinned);
    let per_unit = tmp.path().join("per-unit");
    cargo_tree_per_unit(&per_unit);
    assert_eq!(Layout::of_target(&pinned, Path::new("debug")), Some(Layout::Pinned));
    assert_eq!(
        Layout::of_target(&pinned, Path::new("x86_64-unknown-linux-gnu/release")),
        Some(Layout::Pinned)
    );
    assert_eq!(Layout::of_target(&per_unit, Path::new("debug")), Some(Layout::PerUnit));
    assert_eq!(
        Layout::of_target(&per_unit, Path::new("x86_64-unknown-linux-gnu/release")),
        Some(Layout::PerUnit)
    );

    // Cargo 1.100 gives a unit its directory before it has a record in it.
    let bare = tmp.path().join("bare/debug/build/probe/7c4689c63df7b61c");
    fs::create_dir_all(bare.join("out")).unwrap();
    assert_eq!(Layout::of_target(&tmp.path().join("bare"), Path::new("debug")), None);
}

// ----------------------------------------------------------------------------
// A target root the real cargo built, in whichever layout it writes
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

/// The minor version of the cargo of the rustup toolchain `name`.
fn cargo_minor_version(toolchain: &str) -> Option<u32> {
    let out = Command::new("rustup")
        .args(["run", toolchain, "cargo", "--version"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&out.stdout);
    version
        .split_whitespace()
        .nth(1)?
        .split('.')
        .nth(1)?
        .parse()
        .ok()
}

/// An installed rustup toolchain whose cargo is 1.100, the first `rustup
/// toolchain list` names: `None` when rustup cannot say or there is none.
/// Nothing is installed for it: a tree of that layout is the fixtures' to
/// build when no such toolchain is at hand.
fn cargo_1100_toolchain() -> Option<String> {
    let out = Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find(|name| cargo_minor_version(name) == Some(100))
        .map(str::to_owned)
}

/// A toolchain the real-cargo tests build with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Toolchain {
    /// The one this repository pins.
    Pinned,
    /// One installed whose cargo is 1.100, which lays a target root out with
    /// a directory per unit (#17762).
    Cargo1100,
}

impl Toolchain {
    /// For a test's messages.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pinned => "the pinned toolchain",
            Self::Cargo1100 => "cargo 1.100",
        }
    }

    /// The layout its trees are known to be written in: `None` for the
    /// pinned toolchain, which writes whichever its version lays out.
    fn known_layout(self) -> Option<Layout> {
        match self {
            Self::Pinned => None,
            Self::Cargo1100 => Some(Layout::PerUnit),
        }
    }

    /// Its rustup name: `None` when rustup cannot say, and then the cargo on
    /// `PATH` runs as it is.
    fn rustup_name(self) -> Option<String> {
        match self {
            Self::Pinned => active_rustup_toolchain(),
            Self::Cargo1100 => cargo_1100_toolchain(),
        }
    }

    /// Run `cargo` with `args` on `package`, building into `target` in an
    /// empty `CARGO_HOME`, so no host configuration shapes the tree. `env`
    /// is set on top of that.
    ///
    /// # Errors
    ///
    /// Cargo cannot run or fails.
    fn cargo_into(
        self,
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
        if let Some(toolchain) = self.rustup_name() {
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

    /// The layout the profile directory `profile` below `target` was written
    /// in, as [`Layout::of_target`] says. A toolchain known for one layout
    /// writing another is an error: the test would be about a layout it did
    /// not mean.
    ///
    /// # Errors
    ///
    /// Neither layout is there, or the layout is not the toolchain's own.
    fn built_layout(self, target: &Path, profile: &Path) -> Result<Layout, String> {
        let layout = Layout::of_target(target, profile).ok_or_else(|| {
            format!("{} wrote neither layout into {}", self.name(), target.join(profile).display())
        })?;
        if self.known_layout().is_some_and(|known| known != layout) {
            return Err(format!(
                "{} wrote the {layout:?} layout, not the one it is known for",
                self.name()
            ));
        }
        Ok(layout)
    }
}

/// The toolchains the real-cargo tests build with: the pinned one, and cargo
/// 1.100 when rustup has one installed. Said when it has not, so a run that
/// covers the pinned layout only does not pass for the other unmentioned.
pub(crate) fn real_toolchains() -> Vec<Toolchain> {
    let mut toolchains = vec![Toolchain::Pinned];
    if Toolchain::Cargo1100.rustup_name().is_some() {
        toolchains.push(Toolchain::Cargo1100);
    } else {
        eprintln!(
            "no installed toolchain has cargo 1.100: the real-cargo tests build the pinned \
             layout only, and cargo 1.100's layout is covered by its fixture"
        );
    }
    toolchains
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

/// A target root at `target` that `toolchain`'s cargo built the way a
/// checkout is built: the example, the test binaries (which makes `tmp/`)
/// and the documentation. Says which layout it was written in.
///
/// # Errors
///
/// Cargo cannot run, a build fails, or the root is in neither layout.
pub(crate) fn real_cargo_tree(target: &Path, toolchain: Toolchain) -> Result<Layout, String> {
    let package = tempfile::tempdir().unwrap();
    throwaway_package(package.path());
    for args in [
        &["build", "--offline", "--examples"][..],
        &["test", "--offline", "--no-run"],
        &["doc", "--offline", "--no-deps"],
    ] {
        toolchain.cargo_into(package.path(), target, args, &[])?;
    }
    toolchain.built_layout(target, Path::new("debug"))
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

/// A target root at `target` that `toolchain`'s cargo built with `cargo
/// build`, for the host triple (`Some`) or without one: with
/// `CARGO_INCREMENTAL=0` and a build script that writes nothing, it holds no
/// `doc/`, no `OUT_DIR` file and no incremental session, so nothing lies
/// outside cargo's records. Says which layout it was written in.
///
/// # Errors
///
/// Cargo cannot run, the build fails, or the root is in neither layout.
pub(crate) fn real_quiet_tree(
    target: &Path,
    triple: Option<&str>,
    toolchain: Toolchain,
) -> Result<Layout, String> {
    let package = tempfile::tempdir().unwrap();
    quiet_package(package.path());
    let mut args = vec!["build", "--offline"];
    if let Some(triple) = triple {
        args.extend(["--target", triple]);
    }
    toolchain.cargo_into(package.path(), target, &args, &[("CARGO_INCREMENTAL", "0")])?;
    toolchain.built_layout(target, &Path::new(triple.unwrap_or("")).join("debug"))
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

// ----------------------------------------------------------------------------
// #17655, #17762: what a real cargo writes into a target root
// ----------------------------------------------------------------------------

/// A root a real cargo built passes the proof with nothing removed from it:
/// built, documented, and each again for the host triple. The proof used to
/// reject the lock file it takes in a profile, rustdoc's fingerprint and the
/// cache tag it writes into a triple directory (#17655); cargo's records
/// account for each, and in either layout (#17762). What it does not write
/// there still fails the proof.
#[test]
fn a_root_a_real_cargo_built_passes_the_proof_with_nothing_removed() {
    let Some(triple) = host_triple() else {
        return;
    };
    for toolchain in real_toolchains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".loom-target");
        let package = tempfile::tempdir().unwrap();
        throwaway_package(package.path());
        let build = |args: &[&str]| {
            toolchain
                .cargo_into(package.path(), &root, args, &[])
                .unwrap();
            assert_eq!(
                prove_build_tree(&root),
                Ok(()),
                "{}: after `cargo {}`",
                toolchain.name(),
                args.join(" ")
            );
        };
        build(&["build", "--offline"]);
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
            assert!(
                cargo_owned(&root).unwrap().accounts_for(Path::new(&rel)),
                "{}: {rel}",
                toolchain.name()
            );
        }

        // A file the proof does not know still fails it, in a profile and in
        // a triple directory.
        for rel in ["debug/TODO".to_string(), format!("{triple}/TODO")] {
            write(&root.join(&rel), b"remember");
            assert!(prove_build_tree(&root).is_err(), "{rel}");
            fs::remove_file(root.join(&rel)).unwrap();
        }
        assert_eq!(prove_build_tree(&root), Ok(()));
    }
}

/// [`real_cargo_tree`] hands back the tree as cargo wrote it, the lock file
/// and rustdoc's fingerprint included, and the proof and the records take
/// them as they are.
#[test]
fn real_cargo_tree_keeps_what_cargo_wrote() {
    for toolchain in real_toolchains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        real_cargo_tree(&root, toolchain).unwrap();
        let kept = [
            "debug/.cargo-build-lock",
            ".rustdoc_fingerprint.json",
            "debug/.cargo-lock",
            "debug/.cargo-artifact-lock",
        ];
        for rel in kept {
            assert!(root.join(rel).is_file(), "{}: {rel}", toolchain.name());
            assert!(
                cargo_owned(&root).unwrap().accounts_for(Path::new(rel)),
                "{}: {rel}",
                toolchain.name()
            );
        }
        assert_eq!(prove_build_tree(&root), Ok(()), "{}", toolchain.name());
    }
}

/// A root a real cargo built with nothing in it that no record lists is all
/// cargo's, so while it is unignored it is not untracked user work: built for
/// the host triple and without one alike, in either layout.
#[test]
fn a_quiet_root_a_real_cargo_built_is_not_user_work() {
    let Some(triple) = host_triple() else {
        return;
    };
    for toolchain in real_toolchains() {
        for target in [None, Some(triple.as_str())] {
            let tmp = tempfile::tempdir().unwrap();
            let wt = tmp.path();
            seeded_repo(wt);
            write(&wt.join(".loom-managed"), b"");
            let root = wt.join(".loom-target");
            real_quiet_tree(&root, target, toolchain).unwrap();
            let case = format!("{} --target {target:?}", toolchain.name());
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
}
