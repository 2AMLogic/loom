//! Tests for the resync payload (#10717): materialize, diff and apply, on
//! temp workspaces only. Most use a small synthetic `defaults/` tree so each
//! case states its own payload; the embedded-payload tests at the bottom run
//! the real one.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serial_test::serial;
use tempfile::TempDir;

use super::payload::{
    apply, gate_metadata, materialize_payload, materialize_with, resync_gate,
    resync_workspace_with, Payload, ResyncOutcome, ResyncRefusal, Stamp,
};
use super::{install_payload_files, InitReport};
use crate::install_compat::{Compat, DaemonCompat, InstallMeta, Version, INSTALL_METADATA_PATH};

const META: &str = INSTALL_METADATA_PATH;

pub(super) fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

pub(super) fn stamp(version: &str) -> Stamp {
    Stamp {
        version: v(version),
        commit: Some("a".repeat(40)),
        requires_daemon: "0.19.772".to_string(),
        release_build: true,
    }
}

pub(super) fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[cfg(unix)]
pub(super) fn set_exec(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
pub(super) fn set_exec(_path: &Path) {}

/// A small `defaults/` tree touching every surface the payload step writes.
pub(super) fn fake_defaults(root: &Path) -> PathBuf {
    let d = root.join("defaults");
    write(&d.join(".loom-README.md"), "readme\n");
    write(&d.join("pricing.json"), "{}\n");
    write(&d.join("roles/builder.md"), "builder\n");
    write(&d.join("scripts/a.sh"), "#!/bin/sh\necho a\n");
    write(&d.join("scripts/lib/b.sh"), "#!/bin/sh\necho b\n");
    set_exec(&d.join("scripts/a.sh"));
    write(&d.join("hooks/h.sh"), "#!/bin/sh\n");
    write(&d.join("docs/d.md"), "doc\n");
    write(&d.join("runtimes/r.json"), "{}\n");
    write(&d.join(".loom/bin/loom"), "#!/bin/sh\n");
    write(&d.join(".loom/biome.jsonc"), "{}\n");
    // Written as its template renders, never part of the payload diff.
    write(&d.join(".loom/CLAUDE.md"), "installed guide\n");
    write(&d.join(".claude/commands/loom/builder.md"), "cmd\n");
    write(&d.join(".claude/commands/loom/internal.md"), "internal\n");
    write(&d.join(".loom-internal.list"), ".claude/commands/loom/internal.md\n");
    d
}

/// A workspace with Loom installed from `defaults` at version `installed`.
/// Its stamp records a floor that covers [`stamp`]'s, so a payload equal to
/// its files is an empty diff; a case that needs another floor writes it.
pub(super) fn installed_workspace(root: &Path, defaults: &Path, installed: &str) -> PathBuf {
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(
        &ws.join(META),
        &format!(
            "{{\n  \"loom_version\": \"{installed}\",\n  \"loom_commit\": \"old\",\n  \
             \"install_date\": \"2026-01-01\",\n  \"installed_files\": [\".loom/scripts/lib/b.sh\"],\n  \
             \"requires_daemon\": \"0.19.772\"\n}}\n"
        ),
    );
    let mut report = InitReport::default();
    install_payload_files(&ws, defaults, &ws.join(".loom"), true, &mut report).unwrap();
    write(&ws.join(".claude/commands/loom/builder.md"), "cmd\n");
    // A repo-owned file inside a managed dir: no ownership evidence, kept.
    write(&ws.join(".loom/hooks/post-worktree.sh"), "#!/bin/sh\nrepo\n");
    // Outside the payload surface entirely.
    write(&ws.join(".loom/config.json"), "{\"repo\": true}\n");
    ws
}

/// Every file under `root` with its bytes and mtime, after pinning all
/// mtimes to a fixed past instant so any write is visible.
pub(super) fn freeze(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let mut out = BTreeMap::new();
    walk(root, &mut |p| {
        let f = fs::File::options().write(true).open(p).unwrap();
        f.set_modified(past).unwrap();
    });
    walk(root, &mut |p| {
        out.insert(
            p.to_path_buf(),
            (fs::read(p).unwrap(), fs::metadata(p).unwrap().modified().unwrap()),
        );
    });
    out
}

pub(super) fn snapshot(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut out = BTreeMap::new();
    walk(root, &mut |p| {
        out.insert(
            p.to_path_buf(),
            (fs::read(p).unwrap(), fs::metadata(p).unwrap().modified().unwrap()),
        );
    });
    out
}

fn walk(root: &Path, f: &mut dyn FnMut(&Path)) {
    for entry in fs::read_dir(root).unwrap().flatten() {
        let ft = entry.file_type().unwrap();
        if ft.is_dir() {
            walk(&entry.path(), f);
        } else if ft.is_file() {
            f(&entry.path());
        }
    }
}

/// Repo-relative paths whose bytes or mtime differ, plus created/deleted ones.
pub(super) fn touched(
    ws: &Path,
    before: &BTreeMap<PathBuf, (Vec<u8>, SystemTime)>,
    after: &BTreeMap<PathBuf, (Vec<u8>, SystemTime)>,
) -> Vec<String> {
    let mut out: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        .map(|p| p.strip_prefix(ws).unwrap().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out.dedup();
    out
}

pub(super) fn meta_json(ws: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(ws.join(META)).unwrap()).unwrap()
}

#[test]
fn identical_payload_is_an_empty_diff_and_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(apply(&ws, &diff).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), ResyncOutcome::Unchanged);

    let after = snapshot(&ws);
    assert_eq!(touched(&ws, &before, &after), Vec::<String>::new());
    // In particular no version bump, though the payload is newer.
    assert_eq!(meta_json(&ws)["loom_version"], "0.19.880");
}

/// #17974: a copied workspace whose files equal the payload but whose stamp
/// records a lower floor. The floor is raised and nothing else is written:
/// no installed file, no version, no other key, no pending marker. A second
/// pass owes nothing.
#[test]
fn a_stale_floor_over_matching_files_is_raised_and_nothing_else_is_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["requires_daemon"] = "0.19.700".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(
        diff.added.is_empty() && diff.changed.is_empty() && diff.removed.is_empty(),
        "{diff:?}"
    );
    assert_eq!(diff.floor_pending(), Some(v("0.19.772")));
    assert!(!diff.is_empty(), "{diff:?}");
    assert_eq!(apply(&ws, &diff).unwrap(), ResyncOutcome::FloorRaised { to: v("0.19.772") });
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META.to_string()]);

    // The floor, and only the floor: the version does not move without a
    // file (#10718), and no run marker is left behind.
    let mut expected = meta.clone();
    expected["requires_daemon"] = "0.19.772".into();
    assert_eq!(meta_json(&ws), expected);
    let text = fs::read_to_string(ws.join(META)).unwrap();
    assert!(!text.contains("resync_pending"), "{text}");

    // The same through the single entry point, from a fresh copy of the
    // workspace, and then nothing is owed any more.
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    assert_eq!(
        resync_workspace_with(&payload, &ws).unwrap(),
        ResyncOutcome::FloorRaised { to: v("0.19.772") }
    );
    let before = freeze(&ws);
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert!(materialize_with(&payload, &ws).unwrap().is_empty());
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

/// #17974: no floor on record is no claim at all, in each spelling the
/// contract treats as none, so over matching files the payload's is written.
/// An install with no `loom_version` either stays unversioned, and stays
/// `ResyncOwed` for it (#10718): that field still moves only with a file.
#[test]
fn an_unrecorded_floor_over_matching_files_is_written_and_the_version_is_not() {
    for unversioned in [false, true] {
        let tmp = TempDir::new().unwrap();
        let defaults = fake_defaults(tmp.path());
        let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
        let mut meta = meta_json(&ws);
        let mut floors = vec![None];
        floors.extend([serde_json::Value::Null, "".into(), "unknown".into()].map(Some));
        for floor in floors {
            match &floor {
                None => {
                    meta.as_object_mut().unwrap().remove("requires_daemon");
                }
                Some(value) => meta["requires_daemon"] = value.clone(),
            }
            if unversioned {
                meta.as_object_mut().unwrap().remove("loom_version");
            }
            write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
            // A newer payload version, to show it is not stamped.
            let payload = Payload::from_defaults(defaults.clone(), stamp("0.19.881"));

            let before = freeze(&ws);
            assert_eq!(
                resync_workspace_with(&payload, &ws).unwrap(),
                ResyncOutcome::FloorRaised { to: v("0.19.772") },
                "floor={floor:?} unversioned={unversioned}"
            );
            assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META.to_string()]);
            let mut expected = meta.clone();
            expected["requires_daemon"] = "0.19.772".into();
            assert_eq!(meta_json(&ws), expected, "floor={floor:?}");
            assert_eq!(
                resync_workspace_with(&payload, &ws).unwrap(),
                ResyncOutcome::Unchanged,
                "floor={floor:?} unversioned={unversioned}"
            );
        }
    }
}

/// #17974: a floor above the payload's is the repo's own claim, and a resync
/// never lowers it. Over matching files nothing is owed; over a changed file
/// the re-stamp keeps it.
#[test]
fn a_floor_above_the_payloads_is_never_lowered() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["requires_daemon"] = "0.19.700".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults.clone(), stamp("0.19.881"));
    let stale_diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(stale_diff.floor_pending(), Some(v("0.19.772")));

    // A newer floor is recorded after the diff was computed. Applying that
    // diff must neither lower the floor nor rewrite otherwise current metadata.
    meta["requires_daemon"] = "0.19.800".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());

    let before = freeze(&ws);
    assert_eq!(apply(&ws, &stale_diff).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(materialize_with(&payload, &ws).unwrap().floor_pending(), None);
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());

    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\necho a2\n");
    set_exec(&defaults.join("scripts/a.sh"));
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));
    assert!(matches!(
        resync_workspace_with(&payload, &ws).unwrap(),
        ResyncOutcome::Applied { .. }
    ));
    let after = meta_json(&ws);
    assert_eq!(after["requires_daemon"], "0.19.800", "kept through the re-stamp");
    assert_eq!(after["loom_version"], "0.19.881");
}

#[test]
fn a_newer_stamp_does_not_hide_a_newer_interrupted_resync() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["loom_version"] = "0.19.900".into();
    meta["resync_pending"] = "0.19.970".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));
    assert!(matches!(
        resync_workspace_with(&payload, &ws).unwrap(),
        ResyncOutcome::Refused(ResyncRefusal::PendingAheadOfDaemon { .. })
    ));
}

#[test]
fn a_floor_plan_over_files_since_replaced_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["requires_daemon"] = "0.19.700".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));
    let diff = materialize_with(&payload, &ws).unwrap();

    write(&ws.join(".loom/scripts/a.sh"), "#!/bin/sh\necho other\n");
    let before = freeze(&ws);
    assert!(apply(&ws, &diff).is_err());
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

#[test]
fn overlapping_floor_repairs_keep_the_highest_floor() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["requires_daemon"] = "0.19.700".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());

    // Both writers have already observed the same stale stamp. Either can
    // win the first write, but the lower one must never undo the higher one.
    let lower = Payload::from_defaults(defaults.clone(), stamp("0.19.880"));
    let mut higher_stamp = stamp("0.19.880");
    higher_stamp.requires_daemon = "0.19.800".to_string();
    let higher = Payload::from_defaults(defaults, higher_stamp);
    let lower = materialize_with(&lower, &ws).unwrap();
    let higher = materialize_with(&higher, &ws).unwrap();
    assert_eq!(lower.floor_pending(), Some(v("0.19.772")));
    assert_eq!(higher.floor_pending(), Some(v("0.19.800")));

    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            start.wait();
            apply(&ws, &lower)
        });
        start.wait();
        let raised = apply(&ws, &higher).unwrap();
        let other = first.join().unwrap().unwrap();
        assert_eq!(raised, ResyncOutcome::FloorRaised { to: v("0.19.800") });
        assert!(matches!(other, ResyncOutcome::Unchanged | ResyncOutcome::FloorRaised { .. }));
    });
    meta["requires_daemon"] = "0.19.800".into();
    assert_eq!(meta_json(&ws), meta);
}

/// #17974: a daemon below a recorded floor never writes to the workspace,
/// not even to raise it, and not even when the files equal its own payload
/// and the floor it would stamp is lower than the one on record.
#[test]
fn a_daemon_below_the_recorded_floor_is_refused_over_matching_files_too() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["requires_daemon"] = "0.19.890".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

    let before = freeze(&ws);
    let expected = ResyncOutcome::Refused(ResyncRefusal::NeedsNewerDaemon {
        requires: v("0.19.890"),
        running: v("0.19.880"),
    });
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), expected);
    // Nothing is owed either: the payload's lower floor is not one this
    // stamp lacks, and an empty diff applied by hand writes nothing.
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.floor_pending(), None, "a higher floor is not owed");
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(apply(&ws, &diff).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

#[test]
fn changed_file_writes_exactly_it_plus_metadata() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\necho a2\n");
    set_exec(&defaults.join("scripts/a.sh"));
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.changed, vec![".loom/scripts/a.sh"]);
    assert!(diff.added.is_empty() && diff.removed.is_empty(), "{diff:?}");

    let outcome = apply(&ws, &diff).unwrap();
    let expect = vec![".loom/scripts/a.sh".to_string(), META.to_string()];
    assert_eq!(
        outcome,
        ResyncOutcome::Applied {
            written: expect.clone()
        }
    );
    let mut sorted = expect;
    sorted.sort();
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), sorted);
    assert_eq!(
        fs::read_to_string(ws.join(".loom/scripts/a.sh")).unwrap(),
        "#!/bin/sh\necho a2\n"
    );

    let meta = meta_json(&ws);
    assert_eq!(meta["loom_version"], "0.19.881");
    assert_eq!(meta["loom_commit"], "a".repeat(40));
    assert_eq!(meta["requires_daemon"], "0.19.772");
    assert!(meta["last_resync"].is_string());
    // Every other key is kept.
    assert_eq!(meta["install_date"], "2026-01-01");
    assert_eq!(meta["installed_files"][0], ".loom/scripts/lib/b.sh");
}

#[cfg(unix)]
#[test]
fn executable_bit_alone_is_a_change() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let installed = ws.join(".loom/roles/builder.md");
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.changed, vec![".loom/roles/builder.md"]);
    apply(&ws, &diff).unwrap();
    assert_eq!(fs::metadata(&installed).unwrap().permissions().mode() & 0o111, 0);
}

#[test]
fn new_file_is_added_and_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    write(&defaults.join("scripts/new/c.sh"), "#!/bin/sh\nnew\n");
    write(&defaults.join(".claude/commands/loom/new.md"), "new cmd\n");
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.added, vec![".claude/commands/loom/new.md", ".loom/scripts/new/c.sh"]);
    assert!(diff.changed.is_empty() && diff.removed.is_empty(), "{diff:?}");

    apply(&ws, &diff).unwrap();
    assert_eq!(
        touched(&ws, &before, &snapshot(&ws)),
        vec![
            ".claude/commands/loom/new.md",
            META,
            ".loom/scripts/new/c.sh"
        ]
    );
    // The installer's own rule: shell scripts are executable.
    assert!(is_exec(&ws.join(".loom/scripts/new/c.sh")));
    // Both are now recorded as Loom's, after the entry that was there.
    assert_eq!(
        meta_json(&ws)["installed_files"],
        serde_json::json!([
            ".loom/scripts/lib/b.sh",
            ".claude/commands/loom/new.md",
            ".loom/scripts/new/c.sh"
        ])
    );
}

/// A file a resync adds is one a later resync can retire (#10878 review).
#[test]
fn file_added_by_a_resync_is_retired_by_a_later_one() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    write(&defaults.join("scripts/new/c.sh"), "#!/bin/sh\nnew\n");
    let payload = Payload::from_defaults(defaults.clone(), stamp("0.19.881"));
    assert!(matches!(
        resync_workspace_with(&payload, &ws).unwrap(),
        ResyncOutcome::Applied { .. }
    ));
    assert!(ws.join(".loom/scripts/new/c.sh").is_file());

    fs::remove_file(defaults.join("scripts/new/c.sh")).unwrap();
    let payload = Payload::from_defaults(defaults, stamp("0.19.882"));
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.removed, vec![".loom/scripts/new/c.sh"], "{diff:?}");
    apply(&ws, &diff).unwrap();
    assert!(!ws.join(".loom/scripts/new").exists());
    assert_eq!(meta_json(&ws)["installed_files"], serde_json::json!([".loom/scripts/lib/b.sh"]));
}

#[test]
fn removed_loom_owned_file_is_deleted_and_repo_owned_files_survive() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    // `.loom/scripts/lib/b.sh` is in installed_files; `docs/d.md` is shipped
    // today but nothing records it once the payload stops shipping it.
    fs::remove_file(defaults.join("scripts/lib/b.sh")).unwrap();
    fs::remove_file(defaults.join("docs/d.md")).unwrap();
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.removed, vec![".loom/scripts/lib/b.sh"], "{diff:?}");
    assert!(diff.added.is_empty() && diff.changed.is_empty(), "{diff:?}");

    apply(&ws, &diff).unwrap();
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META, ".loom/scripts/lib/b.sh"]);
    assert!(!ws.join(".loom/scripts/lib").exists(), "emptied dir pruned");
    assert!(ws.join(".loom/hooks/post-worktree.sh").is_file());
    assert!(!is_exec(&ws.join(".loom/hooks/post-worktree.sh")), "repo-owned: mode untouched");
    assert!(ws.join(".loom/docs/d.md").is_file(), "no ownership evidence: kept");
    assert_eq!(meta_json(&ws)["installed_files"], serde_json::json!([]));
}

/// The 16 manifest entries of #16309, verbatim: each retired upstream by an
/// earlier release, its file gone from the workspace before the run, the
/// `installed_files` entry left behind.
const STALE_ENTRIES_16309: &[&str] = &[
    ".loom/scripts/classify-capacity-defer.sh",
    ".loom/scripts/lib/label-preflight.sh",
    ".loom/scripts/require-complexity-marker.sh",
    ".loom/scripts/resolve-tier-model.sh",
    ".loom/scripts/urgent-flip-guard.sh",
    ".loom/scripts/tests/test-classify-capacity-defer.sh",
    ".loom/scripts/tests/test-guide-operator-only-exclude.sh",
    ".loom/scripts/tests/test-guide-work-plan-operator-only-exclude.sh",
    ".loom/scripts/tests/test-label-preflight.sh",
    ".loom/scripts/tests/test-operator-only-subkind.sh",
    ".loom/scripts/tests/test-require-complexity-marker.sh",
    ".loom/scripts/tests/test-resolve-tier-model.sh",
    ".loom/scripts/tests/test-spawn-worker.sh",
    ".loom/scripts/tests/test-urgent-flip-guard.sh",
    ".loom/scripts/tests/test-merge-pr-chain-lock.sh",
    ".loom/hooks/tests/test-guard-forge-egress.sh",
];

fn stale_sorted() -> Vec<String> {
    let mut out: Vec<String> = STALE_ENTRIES_16309.iter().map(|s| s.to_string()).collect();
    out.sort();
    out
}

/// A manifest entry whose file an EARLIER run removed is reconciled too
/// (#16309). The diff is read off the filesystem, so such a path is in none
/// of its lists; left there, the over-claim #14012 named would survive every
/// later daemon resync, which is what consumer repos saw. With nothing else
/// to write, the prune alone makes the run non-empty and re-stamps the
/// metadata; a run with nothing to prune writes nothing (#11680).
#[test]
fn already_absent_retired_entries_are_pruned_from_the_manifest() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut files = vec![".loom/scripts/lib/b.sh".to_string()];
    files.extend(STALE_ENTRIES_16309.iter().map(|s| s.to_string()));
    let mut meta = meta_json(&ws);
    meta["installed_files"] = serde_json::json!(files);
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.stale, stale_sorted(), "{diff:?}");
    assert!(
        diff.added.is_empty() && diff.changed.is_empty() && diff.removed.is_empty(),
        "{diff:?}"
    );
    assert!(!diff.is_empty(), "a prune alone is a change");

    let outcome = apply(&ws, &diff).unwrap();
    assert_eq!(
        outcome,
        ResyncOutcome::Applied {
            written: vec![META.to_string()]
        }
    );
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META.to_string()]);
    let meta = meta_json(&ws);
    assert_eq!(meta["installed_files"], serde_json::json!([".loom/scripts/lib/b.sh"]));
    assert_eq!(meta["loom_version"], "0.19.881");

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(apply(&ws, &diff).unwrap(), ResyncOutcome::Unchanged);
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

/// Only a retirement is stale: the file gone AND the payload done with it,
/// on a surface the prune is allowed to touch, and not the repo's to keep.
#[test]
fn stale_entry_prune_keeps_what_is_not_a_retirement() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    write(&ws.join(".loom/resync-ignore"), "scripts/a.sh\n");
    fs::remove_file(ws.join(".loom/docs/d.md")).unwrap();
    fs::remove_file(ws.join(".loom/scripts/a.sh")).unwrap();
    fs::remove_file(defaults.join("scripts/a.sh")).unwrap();
    let kept = serde_json::json!([
        ".loom/scripts/lib/b.sh",
        ".loom/docs/d.md",
        ".github/workflows/ci.yml",
        ".loom/scripts/a.sh",
        ".agents/skills/loom-old/SKILL.md",
        ".gitignore",
        ".loom/CLAUDE.md",
        7,
    ]);
    let mut meta = meta_json(&ws);
    meta["installed_files"] = kept.clone();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.stale.is_empty(), "{diff:?}");
    // `.loom/docs/d.md` is gone from disk but still shipped: a copy gap this
    // run restores, so its entry stays.
    assert_eq!(diff.added, vec![".loom/docs/d.md"], "{diff:?}");
    assert!(diff.changed.is_empty() && diff.removed.is_empty(), "{diff:?}");

    apply(&ws, &diff).unwrap();
    assert_eq!(meta_json(&ws)["installed_files"], kept);
}

/// The conditional-copy surfaces of #16336 as a small payload: the two
/// `Rule::CopyIfPresent` files and two agents for `Rule::CopyTreeIfDir`.
/// Neither resync recreates a file, or a directory, the workspace removed.
fn conditional_copy_defaults(root: &Path) -> PathBuf {
    let d = fake_defaults(root);
    write(&d.join(".claude/README.md"), "readme\n");
    write(&d.join(".github/CONFIGURATION.md"), "configuration\n");
    write(&d.join(".claude/agents/loom-builder.md"), "builder\n");
    write(&d.join(".claude/agents/loom-judge.md"), "judge\n");
    d
}

/// #16336: an entry for a `CopyIfPresent` file the workspace removed is
/// pruned, though the release still ships the file. No resync stages or
/// recreates it, so the entry would otherwise name a file nothing ever writes
/// back. Nothing is touched on disk but the metadata.
#[test]
fn an_absent_copy_if_present_entry_is_pruned_and_the_file_is_not_recreated() {
    let tmp = TempDir::new().unwrap();
    let defaults = conditional_copy_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    assert!(!ws.join(".claude/README.md").exists() && !ws.join(".github").exists());
    let mut meta = meta_json(&ws);
    meta["installed_files"] = serde_json::json!([
        ".loom/scripts/lib/b.sh",
        ".claude/README.md",
        ".github/CONFIGURATION.md",
    ]);
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.stale, vec![".claude/README.md", ".github/CONFIGURATION.md"], "{diff:?}");
    assert!(
        diff.added.is_empty() && diff.changed.is_empty() && diff.removed.is_empty(),
        "{diff:?}"
    );

    apply(&ws, &diff).unwrap();
    assert!(!ws.join(".claude/README.md").exists());
    assert!(!ws.join(".github").exists(), "not even the directory");
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META.to_string()]);
    assert_eq!(meta_json(&ws)["installed_files"], serde_json::json!([".loom/scripts/lib/b.sh"]));
}

/// #16336: with the whole `.claude/agents/` directory gone, no agent under it
/// is staged (`Rule::CopyTreeIfDir` copies into an existing directory only),
/// so every entry there is pruned and the directory is not recreated.
#[test]
fn agent_entries_of_an_absent_agents_directory_are_pruned_and_it_is_not_recreated() {
    let tmp = TempDir::new().unwrap();
    let defaults = conditional_copy_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    assert!(!ws.join(".claude/agents").exists());
    let mut meta = meta_json(&ws);
    meta["installed_files"] = serde_json::json!([
        ".loom/scripts/lib/b.sh",
        ".claude/agents/loom-builder.md",
        ".claude/agents/loom-judge.md",
    ]);
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(
        diff.stale,
        vec![
            ".claude/agents/loom-builder.md",
            ".claude/agents/loom-judge.md"
        ],
        "{diff:?}"
    );
    assert!(
        diff.added.is_empty() && diff.changed.is_empty() && diff.removed.is_empty(),
        "{diff:?}"
    );

    apply(&ws, &diff).unwrap();
    assert!(!ws.join(".claude/agents").exists());
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META.to_string()]);
    assert_eq!(meta_json(&ws)["installed_files"], serde_json::json!([".loom/scripts/lib/b.sh"]));
}

/// #16336, the other side of the rule: with `.claude/agents/` present and one
/// shipped agent missing, the file is staged and restored (`added`), so its
/// entry is not a retirement and stays.
#[test]
fn a_missing_agent_in_a_present_agents_directory_is_restored_and_kept() {
    let tmp = TempDir::new().unwrap();
    let defaults = conditional_copy_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    fs::create_dir_all(ws.join(".claude/agents")).unwrap();
    write(&ws.join(".claude/agents/loom-judge.md"), "judge\n");
    let kept = serde_json::json!([
        ".loom/scripts/lib/b.sh",
        ".claude/agents/loom-builder.md",
        ".claude/agents/loom-judge.md",
    ]);
    let mut meta = meta_json(&ws);
    meta["installed_files"] = kept.clone();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.stale.is_empty(), "{diff:?}");
    assert_eq!(diff.added, vec![".claude/agents/loom-builder.md"], "{diff:?}");
    assert!(diff.changed.is_empty() && diff.removed.is_empty(), "{diff:?}");

    apply(&ws, &diff).unwrap();
    assert_eq!(
        fs::read_to_string(ws.join(".claude/agents/loom-builder.md")).unwrap(),
        "builder\n"
    );
    assert_eq!(meta_json(&ws)["installed_files"], kept);
}

#[test]
fn pinned_file_is_never_overwritten() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    write(&ws.join(".loom/resync-ignore"), "scripts/a.sh\n");
    write(&ws.join(".loom/scripts/a.sh"), "#!/bin/sh\nlocal fix\n");
    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nupstream\n");
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
}

#[cfg(unix)]
#[test]
fn symlinked_install_targets_are_left_alone() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let target = tmp.path().join("elsewhere.md");
    write(&target, "outside\n");
    fs::remove_file(ws.join(".loom/roles/builder.md")).unwrap();
    std::os::unix::fs::symlink(&target, ws.join(".loom/roles/builder.md")).unwrap();
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "outside\n");
}

/// The operator's downgrade case (#10863 review): Compatible by `classify`,
/// but resyncing from this older payload would roll the repo back.
#[test]
fn repo_ahead_of_daemon_is_refused_and_nothing_is_written() {
    for requires in [Some("0.19.772"), None] {
        let tmp = TempDir::new().unwrap();
        let defaults = fake_defaults(tmp.path());
        let ws = installed_workspace(tmp.path(), &defaults, "0.19.900");
        if let Some(req) = requires {
            let mut meta = meta_json(&ws);
            meta["requires_daemon"] = req.into();
            write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
        }
        write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nolder\n");
        let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

        let before = freeze(&ws);
        let expected = ResyncOutcome::Refused(ResyncRefusal::RepoAheadOfDaemon {
            installed: v("0.19.900"),
            running: v("0.19.880"),
        });
        assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), expected);
        // Applying a diff materialized by hand is refused the same way.
        let diff = materialize_with(&payload, &ws).unwrap();
        assert!(!diff.is_empty());
        assert_eq!(apply(&ws, &diff).unwrap(), expected);
        assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
    }
}

#[test]
fn needs_newer_daemon_is_refused_and_nothing_is_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.870");
    let mut meta = meta_json(&ws);
    meta["requires_daemon"] = "0.19.890".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nother\n");
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

    let before = freeze(&ws);
    let outcome = resync_workspace_with(&payload, &ws).unwrap();
    let ResyncOutcome::Refused(refusal) = outcome else {
        panic!("expected a refusal, got {outcome:?}");
    };
    assert_eq!(
        refusal,
        ResyncRefusal::NeedsNewerDaemon {
            requires: v("0.19.890"),
            running: v("0.19.880")
        }
    );
    assert!(refusal.repo_ahead_of_daemon());
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

#[test]
fn not_installed_is_refused() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = tmp.path().join("bare");
    fs::create_dir_all(ws.join(".git")).unwrap();
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));
    assert_eq!(
        resync_workspace_with(&payload, &ws).unwrap(),
        ResyncOutcome::Refused(ResyncRefusal::NotInstalled)
    );
    assert!(!ws.join(".loom").exists());
}

#[test]
fn unreadable_metadata_is_refused_and_nothing_is_written() {
    for bad in ["not json at all", "[]", "{\"loom_version\": 19}"] {
        let tmp = TempDir::new().unwrap();
        let defaults = fake_defaults(tmp.path());
        let ws = installed_workspace(tmp.path(), &defaults, "0.19.870");
        write(&ws.join(META), bad);
        write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nother\n");
        let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

        let before = freeze(&ws);
        let outcome = resync_workspace_with(&payload, &ws).unwrap();
        assert!(
            matches!(outcome, ResyncOutcome::Refused(ResyncRefusal::UnreadableMetadata(_))),
            "{bad:?}: {outcome:?}"
        );
        // A diff materialized by hand is refused by `apply` the same way.
        let diff = materialize_with(&payload, &ws).unwrap();
        assert!(!diff.is_empty());
        assert!(matches!(
            apply(&ws, &diff).unwrap(),
            ResyncOutcome::Refused(ResyncRefusal::UnreadableMetadata(_))
        ));
        assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
    }
}

#[test]
fn loom_source_repo_is_refused_and_nothing_is_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.870");
    // The explicit marker `is_loom_source_repo` honours.
    write(&ws.join(".loom-source"), "");
    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nother\n");
    let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

    let before = freeze(&ws);
    let expected = ResyncOutcome::Refused(ResyncRefusal::LoomSourceRepo);
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), expected);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(!diff.is_empty());
    assert_eq!(apply(&ws, &diff).unwrap(), expected);
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

/// A payload that is not an official release's is never applied (#10878
/// review, #10718): `Stamp::release_build` is false for it.
#[test]
fn dirty_build_payload_is_refused_and_nothing_is_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.870");
    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nuncommitted\n");
    let dirty = Stamp {
        release_build: false,
        ..stamp("0.19.880")
    };
    let payload = Payload::from_defaults(defaults, dirty);

    let before = freeze(&ws);
    let expected = ResyncOutcome::Refused(ResyncRefusal::NotAReleaseBuild);
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), expected);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(!diff.is_empty());
    assert_eq!(apply(&ws, &diff).unwrap(), expected);
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
}

/// This binary's own stamp follows the release-provenance check, and nothing
/// else. A clean tree is not enough: the build under test is clean in CI and
/// is still no release.
#[test]
fn this_binary_is_a_release_build_only_when_release_provenance_is_verified() {
    let stamp = Stamp::this_binary().unwrap();
    assert_eq!(stamp.release_build, crate::release_provenance::is_verified());
    assert!(!stamp.release_build, "a test build is never an official release build");
}

/// A recorded version that cannot be ordered might be newer than the daemon
/// (#10878 review): refuse, for either contract field.
#[test]
fn unparseable_recorded_version_is_refused_and_nothing_is_written() {
    for (field, value) in [
        ("loom_version", "0.20.0-rc1"),
        ("loom_version", "0.20"),
        ("requires_daemon", "0.20.0-rc1"),
    ] {
        let tmp = TempDir::new().unwrap();
        let defaults = fake_defaults(tmp.path());
        let ws = installed_workspace(tmp.path(), &defaults, "0.19.870");
        let mut meta = meta_json(&ws);
        meta[field] = value.into();
        write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
        write(&defaults.join("scripts/a.sh"), "#!/bin/sh\nother\n");
        let payload = Payload::from_defaults(defaults, stamp("0.19.880"));

        let before = freeze(&ws);
        let expected = ResyncOutcome::Refused(ResyncRefusal::UnrecognizedVersion {
            field,
            value: value.to_string(),
        });
        assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), expected, "{field}={value}");
        let diff = materialize_with(&payload, &ws).unwrap();
        assert_eq!(apply(&ws, &diff).unwrap(), expected);
        assert_eq!(touched(&ws, &before, &snapshot(&ws)), Vec::<String>::new());
    }
}

/// `apply` fails part-way: one file is written, the next cannot be. The stamp
/// must not move, and the next resync must see work to do and finish it.
#[test]
fn partial_failure_leaves_the_stamp_alone_and_the_next_resync_retries() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    write(&defaults.join("docs/d.md"), "doc v2\n");
    write(&defaults.join("scripts/a.sh"), "#!/bin/sh\necho a2\n");
    set_exec(&defaults.join("scripts/a.sh"));
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let diff = materialize_with(&payload, &ws).unwrap();
    assert_eq!(diff.changed, vec![".loom/docs/d.md", ".loom/scripts/a.sh"]);
    // Block the second write: a rename cannot replace a non-empty directory.
    let blocked = ws.join(".loom/scripts/a.sh");
    fs::remove_file(&blocked).unwrap();
    write(&blocked.join("in-the-way"), "x\n");

    assert!(apply(&ws, &diff).is_err());
    assert_eq!(fs::read_to_string(ws.join(".loom/docs/d.md")).unwrap(), "doc v2\n");
    let meta = meta_json(&ws);
    assert_eq!(meta["loom_version"], "0.19.880", "the stamp is never ahead of the files");
    assert_eq!(meta["resync_pending"], "0.19.881");

    // The obstruction is cleared; the next resync writes what is left.
    fs::remove_dir_all(&blocked).unwrap();
    let retry = materialize_with(&payload, &ws).unwrap();
    assert!(!retry.is_empty());
    assert_eq!(retry.added, vec![".loom/scripts/a.sh"], "{retry:?}");
    assert_eq!(
        apply(&ws, &retry).unwrap(),
        ResyncOutcome::Applied {
            written: vec![".loom/scripts/a.sh".to_string(), META.to_string()]
        }
    );
    let meta = meta_json(&ws);
    assert_eq!(meta["loom_version"], "0.19.881");
    assert!(meta.get("resync_pending").is_none());
    assert!(materialize_with(&payload, &ws).unwrap().is_empty());
}

/// The case stamping last used to lose: every file was written and only the
/// stamp was not. The file diff is empty, but the resync is still owed.
#[test]
fn interrupted_before_the_stamp_is_not_an_empty_diff() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.880");
    let mut meta = meta_json(&ws);
    meta["resync_pending"] = "0.19.881".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());
    let payload = Payload::from_defaults(defaults, stamp("0.19.881"));

    let before = freeze(&ws);
    let diff = materialize_with(&payload, &ws).unwrap();
    assert!(diff.added.is_empty() && diff.changed.is_empty() && diff.removed.is_empty());
    assert!(diff.stamp_pending() && !diff.is_empty(), "{diff:?}");
    drop(diff);

    assert_eq!(
        resync_workspace_with(&payload, &ws).unwrap(),
        ResyncOutcome::StampRecovered { floor: None }
    );
    assert_eq!(touched(&ws, &before, &snapshot(&ws)), vec![META]);
    let meta = meta_json(&ws);
    assert_eq!(meta["loom_version"], "0.19.881");
    assert!(meta.get("resync_pending").is_none());
    // Converged: the next one is a true no-op.
    assert_eq!(resync_workspace_with(&payload, &ws).unwrap(), ResyncOutcome::Unchanged);
}

/// #10718: `loom_version` is stamped last, so a tree a NEWER daemon was
/// part-way through still reads as the old release. Without the marker's
/// version an older daemon would "complete" that run from its own payload and
/// roll the newer files back.
#[test]
fn an_interrupted_resync_by_a_newer_daemon_is_refused_and_nothing_is_written() {
    let tmp = TempDir::new().unwrap();
    let defaults = fake_defaults(tmp.path());
    let ws = installed_workspace(tmp.path(), &defaults, "0.19.870");
    // 0.19.881 got as far as one file before it died.
    write(&ws.join(".loom/roles/builder.md"), "builder, as of 0.19.881\n");
    let mut meta = meta_json(&ws);
    meta["resync_pending"] = "0.19.881".into();
    write(&ws.join(META), &serde_json::to_string_pretty(&meta).unwrap());

    let before = freeze(&ws);
    let older = Payload::from_defaults(defaults.clone(), stamp("0.19.880"));
    assert_eq!(
        resync_workspace_with(&older, &ws).unwrap(),
        ResyncOutcome::Refused(ResyncRefusal::PendingAheadOfDaemon {
            pending: v("0.19.881"),
            running: v("0.19.880"),
        })
    );
    // `apply` checks for itself, whatever the caller did.
    let diff = materialize_with(&older, &ws).unwrap();
    assert!(matches!(
        apply(&ws, &diff).unwrap(),
        ResyncOutcome::Refused(ResyncRefusal::PendingAheadOfDaemon { .. })
    ));
    assert!(touched(&ws, &before, &snapshot(&ws)).is_empty());
    assert_eq!(
        fs::read_to_string(ws.join(".loom/roles/builder.md")).unwrap(),
        "builder, as of 0.19.881\n"
    );

    // The daemon that started it, or a newer one, completes it.
    let same = Payload::from_defaults(defaults, stamp("0.19.881"));
    assert!(matches!(
        resync_workspace_with(&same, &ws).unwrap(),
        ResyncOutcome::Applied { .. }
    ));
    assert!(meta_json(&ws).get("resync_pending").is_none());
}

#[test]
fn the_pending_marker_is_gated_like_a_version() {
    let daemon = DaemonCompat {
        running: v("0.19.880"),
        supports_installed: v("0.19.0"),
        floor: None,
    };
    let meta = |pending: &str| {
        format!(
            r#"{{"loom_version":"0.19.870","requires_daemon":"0.19.772","resync_pending":{pending}}}"#
        )
    };
    assert_eq!(gate_metadata(&meta(r#""0.19.880""#), &daemon), Ok(Compat::Compatible));
    assert_eq!(gate_metadata(&meta(r#""0.19.800""#), &daemon), Ok(Compat::Compatible));
    assert_eq!(gate_metadata(&meta("null"), &daemon), Ok(Compat::Compatible));
    let ahead = gate_metadata(&meta(r#""0.19.881""#), &daemon).unwrap_err();
    assert!(ahead.repo_ahead_of_daemon(), "{ahead}");
    // A marker that cannot be ordered may be newer: refuse.
    for unordered in [r#""0.20.0-rc1""#, r#""""#, "true", "7"] {
        assert!(
            matches!(
                gate_metadata(&meta(unordered), &daemon),
                Err(ResyncRefusal::UnrecognizedVersion {
                    field: "resync_pending",
                    ..
                })
            ),
            "{unordered}"
        );
    }
    // Unreadable metadata is still refused first.
    assert!(matches!(
        gate_metadata("[]", &daemon),
        Err(ResyncRefusal::UnreadableMetadata(_))
    ));
    // A newer `loom_version` does not hide an interrupted newer resync
    // (#17974): that stamp alone clears dispatch, over half-applied files.
    let stamped_ahead = |pending: &str| {
        gate_metadata(
            &format!(r#"{{"loom_version":"0.19.900","resync_pending":"{pending}"}}"#),
            &daemon,
        )
    };
    assert!(matches!(
        stamped_ahead("0.19.901"),
        Err(ResyncRefusal::PendingAheadOfDaemon { .. })
    ));
    // A marker this daemon is at or above leaves the stamp's refusal.
    assert!(matches!(
        stamped_ahead("0.19.880"),
        Err(ResyncRefusal::RepoAheadOfDaemon { .. })
    ));
}

#[test]
fn gate_proceeds_at_or_below_running_and_for_unrecorded_versions() {
    let daemon = DaemonCompat {
        running: v("0.19.880"),
        supports_installed: v("0.19.0"),
        floor: None,
    };
    let meta = |ver: Option<&str>, req: Option<&str>| InstallMeta {
        loom_version: ver.map(str::to_string),
        requires_daemon: req.map(str::to_string),
        ..InstallMeta::default()
    };
    assert_eq!(
        resync_gate(&meta(Some("0.19.880"), Some("0.19.772")), &daemon),
        Ok(Compat::Compatible)
    );
    assert_eq!(
        resync_gate(&meta(Some("0.19.100"), Some("0.19.772")), &daemon),
        Ok(Compat::Compatible)
    );
    assert_eq!(resync_gate(&meta(Some("0.19.880"), None), &daemon), Ok(Compat::ResyncOwed));
    assert_eq!(resync_gate(&meta(None, None), &daemon), Ok(Compat::ResyncOwed));
    assert_eq!(resync_gate(&meta(Some("unknown"), None), &daemon), Ok(Compat::ResyncOwed));
    assert_eq!(resync_gate(&meta(Some("0.18.0"), None), &daemon), Ok(Compat::InstalledTooOld));
    assert_eq!(resync_gate(&meta(Some(""), Some("unknown")), &daemon), Ok(Compat::ResyncOwed));
    assert!(resync_gate(&meta(Some("0.19.881"), None), &daemon).is_err());
    assert_eq!(
        resync_gate(&meta(Some("0.20.0-rc1"), Some("0.19.772")), &daemon),
        Err(ResyncRefusal::UnrecognizedVersion {
            field: "loom_version",
            value: "0.20.0-rc1".to_string()
        })
    );
}

fn is_exec(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

// ---- the embedded payload ----

/// The embedded payload is this checkout's tracked `defaults/`, file for file.
#[test]
fn embedded_payload_is_the_tracked_defaults_tree() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    // Hand-rolled on purpose: skips without git; `git_out` panics when git cannot be spawned.
    let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-files", "--", "defaults"])
        .output()
    else {
        return; // no git: build.rs walked the tree instead
    };
    let tracked: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| repo.join(l).symlink_metadata().is_ok())
        .map(|l| l.trim_start_matches("defaults/").to_string())
        .collect();
    if tracked.is_empty() {
        return;
    }
    let payload = Payload::embedded().unwrap();
    let mut unpacked = Vec::new();
    walk_all(payload.defaults(), "", &mut unpacked);
    let mut tracked = tracked;
    tracked.sort();
    unpacked.sort();
    assert_eq!(unpacked, tracked);
    // Byte-identical, executable bits included.
    for rel in [
        "scripts/resync-installed.sh",
        "hooks/guard-destructive-generic.sh",
    ] {
        let embedded = payload.defaults().join(rel);
        assert!(
            fs::read(&embedded).unwrap() == fs::read(repo.join("defaults").join(rel)).unwrap(),
            "{rel} differs from the checkout"
        );
        assert!(is_exec(&embedded), "{rel} keeps its executable bit");
    }
    assert_eq!(payload.stamp().version, v(env!("CARGO_PKG_VERSION")));
}

fn walk_all(root: &Path, rel: &str, out: &mut Vec<String>) {
    for entry in fs::read_dir(root.join(rel)).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        if entry.file_type().unwrap().is_dir() {
            walk_all(root, &child, out);
        } else {
            out.push(child);
        }
    }
}

/// The payload never comes from a Loom checkout: point every checkout knob
/// `init` would consult at an old tree, and the diff is unchanged.
#[test]
#[serial]
fn payload_source_is_independent_of_the_loom_checkout() {
    let tmp = TempDir::new().unwrap();
    let embedded = Payload::embedded().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join(META), "{\"loom_version\": \"0.19.0\", \"installed_files\": []}\n");
    // Install the embedded payload once, through the same apply path. The
    // test binary may be built from a dirty checkout, which `apply` refuses,
    // so this view of the same tree is stamped as a release.
    let release = Payload::from_defaults(
        embedded.defaults().to_path_buf(),
        Stamp {
            release_build: true,
            ..embedded.stamp().clone()
        },
    );
    let first = materialize_with(&release, &ws).unwrap();
    assert!(!first.is_empty());
    assert!(matches!(apply(&ws, &first).unwrap(), ResyncOutcome::Applied { .. }));

    // An "old checkout" that ships a different script and is missing the rest.
    let old = tmp.path().join("old-loom");
    write(&old.join("defaults/scripts/resync-installed.sh"), "#!/bin/sh\nold\n");
    write(&old.join("package.json"), "{\"version\": \"0.1.0\"}\n");
    write(&ws.join(".loom/loom-source-path"), &format!("{}\n", old.display()));
    let saved: Vec<(&str, Option<String>)> = ["LOOM_MACHINE_CHECKOUT", "LOOM_DAEMON_DEFAULTS_DIR"]
        .into_iter()
        .map(|k| (k, std::env::var(k).ok()))
        .collect();
    std::env::set_var("LOOM_MACHINE_CHECKOUT", &old);
    std::env::set_var("LOOM_DAEMON_DEFAULTS_DIR", old.join("defaults"));

    let second = materialize_payload(&ws);

    for (k, val) in saved {
        match val {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
    let second = second.unwrap();
    assert!(second.is_empty(), "{second:?}");
    assert_eq!(second.stamp(), embedded.stamp());
}

/// Drift guard for [`install_payload_files`]: every file it writes into a
/// fresh workspace is one the diff of a fresh workspace reports as added, so
/// a new installer surface cannot silently fall outside resync.
#[test]
fn payload_surface_covers_everything_the_installer_writes() {
    let tmp = TempDir::new().unwrap();
    let embedded = Payload::embedded().unwrap();
    let fresh = |name: &str| {
        let ws = tmp.path().join(name);
        fs::create_dir_all(ws.join(".git")).unwrap();
        write(&ws.join(META), "{\"loom_version\": \"0.19.0\"}\n");
        ws
    };

    let installed = fresh("installed");
    let mut report = InitReport::default();
    install_payload_files(
        &installed,
        embedded.defaults(),
        &installed.join(".loom"),
        false,
        &mut report,
    )
    .unwrap();
    let mut written = Vec::new();
    walk(&installed, &mut |p| {
        written.push(
            p.strip_prefix(&installed)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
    });
    written.retain(|p| p != META);
    assert!(written.len() > 100, "the real payload installs hundreds of files");

    let diff = materialize_with(&embedded, &fresh("probe")).unwrap();
    assert!(diff.changed.is_empty() && diff.removed.is_empty(), "{diff:?}");
    let policy = ".loom/scripts/ci-docs-only-paths.txt";
    for path in [policy, ".loom/scripts/ci-docs-only.sh"] {
        assert!(diff.added.iter().any(|added| added == path), "missing {path}");
    }
    assert_eq!(
        fs::read_to_string(installed.join(policy)).unwrap(),
        include_str!("../../../defaults/scripts/ci-docs-only-paths.txt")
    );
    let missed: Vec<&String> = written.iter().filter(|p| !diff.added.contains(p)).collect();
    assert!(missed.is_empty(), "installer writes outside the resync surface: {missed:?}");
    // Beyond that step: the slash commands `init` copies with `.claude/`, and
    // the extra surfaces a resync backfills (#10895, and `.github/labels.yml`
    // whole when a repo has none, #11033). The surfaces it only
    // refreshes when present are not created in a repo that lacks them.
    let extra: Vec<&String> = diff
        .added
        .iter()
        .filter(|p| !written.contains(p) && !p.starts_with(".claude/commands/loom/"))
        .collect();
    assert!(
        extra.iter().all(|p| p.starts_with(".agents/skills/loom-")
            || *p == ".agents/hooks.json"
            || *p == ".claude/biome.jsonc"
            || *p == ".github/labels.yml"),
        "{extra:?}"
    );
    assert!(
        extra.iter().any(|p| *p == ".agents/hooks.json"),
        "the real payload backfills .agents/hooks.json when guard-agy-bridge.sh is shipped: \
         {extra:?}"
    );
    assert!(extra.len() > 10, "the real payload backfills its generated skills: {extra:?}");
    for absent in [
        ".gitignore",
        ".loom/CLAUDE.md",
        ".loom/AGENTS.md",
        ".claude/README.md",
    ] {
        assert!(!diff.added.iter().any(|p| p == absent), "{absent} must not be created");
    }
}
