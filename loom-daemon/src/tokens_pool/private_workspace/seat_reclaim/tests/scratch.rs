//! Tests for idle `work/` step scratch, `pytest-of-<user>` trees across
//! `{cache,work,/tmp}`, and `uv cache prune` (#17445).

use std::os::unix::fs::{symlink, PermissionsExt};

use super::super::scratch::{is_work_step_name, remove_idle};
use super::*;

const UV_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

fn build_file(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Stamp an mtime on every file, symlink, and directory under `path`
/// bottom-up so child writes do not refresh parent directory mtimes.
pub(super) fn age_tree(path: &Path, when: DateTime<Utc>) {
    for entry in std::fs::read_dir(path).unwrap().flatten() {
        let file_type = entry.file_type().unwrap();
        if file_type.is_symlink() {
            set_link_mtime(&entry.path(), when);
        } else if file_type.is_dir() {
            age_tree(&entry.path(), when);
        } else {
            set_mtime(&entry.path(), when);
        }
    }
    set_mtime(path, when);
}

fn set_link_mtime(path: &Path, when: DateTime<Utc>) {
    use std::os::unix::ffi::OsStrExt;
    let tv = libc::timeval {
        tv_sec: libc::time_t::try_from(when.timestamp()).unwrap(),
        tv_usec: 0,
    };
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path and `[tv, tv]` is initialized.
    let rc = unsafe { libc::lutimes(c.as_ptr(), [tv, tv].as_ptr()) };
    assert_eq!(rc, 0, "lutimes failed: {}", std::io::Error::last_os_error());
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn reclaim_env(
    root: &Path,
    tmp: &Path,
    uv: &Path,
    args: &SeatReclaimArgs,
    now: DateTime<Utc>,
    budget: &Budget,
) -> SeatReclaimOutcome {
    super::super::seat_reclaim_in(
        root,
        tmp,
        uv,
        args,
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        now,
        budget,
        &|_| Some(false),
    )
    .unwrap()
}

#[test]
fn work_step_scratch_matcher_covers_every_step_role_and_rejects_lookalikes() {
    for role in crate::step_role::StepRole::ALL {
        let six = format!("{}-42.AbC123", role.role_name());
        let eight = format!("{}-42.a1B2c3D4", role.role_name());
        assert!(is_work_step_name(&six), "{six}");
        assert!(is_work_step_name(&eight), "{eight}");
    }
    for valid in [
        "step-0.abcdef",
        "sweep_lifecycle-19.VITbTlZZ",
        "auditor-7.QrTyUz",
    ] {
        assert!(is_work_step_name(valid), "{valid}");
    }
    for rejected in [
        "acme-1234-01234567",
        "bash-5.2",
        "bash-5.2C6789az",
        "builder-5.2",
        "builder-5.202612",
        "builder-5.20261215",
        "builder-5.abcdefg",
        "curator-repro-tmp",
        ".loom",
        ".identity",
        ".claude",
    ] {
        assert!(!is_work_step_name(rejected), "{rejected}");
    }
}

/// AC 2 & AC 4: step scratch under `work/` (`<role>-<n>.<rand>`) is reaped
/// when idle and kept when fresh or when any descendant is fresh, while
/// `<owner>-*` clones, unrecorded/bare Git repositories, `work/.loom`,
/// `work/.identity`, `work/.claude`, ordinary files, versioned directories,
/// and symlinks stay untouched.
#[test]
fn step_scratch_under_work_is_reclaimed_when_idle_and_preserves_clones_and_state() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let work = volume.root.join("work");
    let (clone, _record, _remote) = volume.additional_clone("acme-1234-01234567");
    assert!(
        is_step_scratch_name("acme-1234-01234567"),
        "the fixture's clone slug reads like step scratch"
    );
    // Even a recorded clone whose slug literally matches `is_work_step_name`
    // must be preserved.
    let (role_named_clone, _, _) = volume.additional_clone("builder-99.AbC12345");
    assert!(is_work_step_name("builder-99.AbC12345"));

    let nested_repo = work.join("builder-7.P9aBC923/nested-repo");
    std::fs::create_dir_all(&nested_repo).unwrap();
    raw_git(&nested_repo, &["init", "-q", "-b", "main"]);
    let bare = work.join("judge-7.Wx7YR023");
    raw_git(&volume.repo(), &["clone", "-q", "--bare", ".", bare.to_str().unwrap()]);

    let kept_state = [
        work.join(".loom/leases"),
        work.join(".claude/sessions"),
        work.join(".identity/acme-1234-01234567.json"),
        volume.root.join(".claude/settings.json"),
    ];
    std::fs::create_dir_all(&kept_state[0]).unwrap();
    std::fs::create_dir_all(&kept_state[1]).unwrap();
    build_file(&kept_state[3], b"{}");

    let idle_eight = work.join("builder-17174.VITbTlZZ");
    build_file(&idle_eight.join("tmp.a1B2c3Dd/blob"), b"2 GB");
    let idle_six = work.join("champion-358.QrTyUz");
    build_file(&idle_six.join("blob"), b"step output");
    let fresh = work.join("doctor-12.AbCdEf12");
    build_file(&fresh.join("draft.txt"), b"fresh scratch");

    let outside = volume._temp.path().join("outside-target");
    build_file(&outside.join("secret.txt"), b"outside");
    let symlinked = work.join("curator-3.ZyXwVu98");
    symlink(&outside, &symlinked).unwrap();

    let ordinary_file = work.join("release-2026-notes.md");
    std::fs::write(&ordinary_file, "release notes").unwrap();
    let lookalikes = [
        "curator-repro-tmp",
        "release-2026-notes",
        "builder-9",
        "judge-9.",
        "bash-5.2",
        "bash-5.2C6789az",
        "builder-5.2",
        "builder-5.202612",
        "builder-5.20261215",
    ];
    for name in lookalikes {
        build_file(&work.join(name).join("local-fix.patch"), b"unpublished");
    }

    let active_parent = work.join("judge-1.deadbeef");
    let active_child = active_parent.join("sub/recent.txt");
    build_file(&active_child, b"initial");

    let now = Utc::now();
    let old = now - Duration::hours(48);
    for dir in [
        &idle_eight,
        &idle_six,
        &active_parent,
        nested_repo.parent().unwrap(),
        &bare,
        &outside,
    ] {
        age_tree(dir, old);
    }
    set_link_mtime(&symlinked, old);
    for name in lookalikes {
        age_tree(&work.join(name), old);
    }
    set_mtime(&ordinary_file, old);
    std::fs::write(&active_child, "rewritten").unwrap();
    set_mtime(&active_child, now - Duration::minutes(5));

    let outcome = seat_reclaim(
        &volume.root,
        &args_with_windows(24 * 3600, 0, 0, 3600),
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        now,
    )
    .unwrap();

    assert!(!idle_eight.exists(), "idle 8-char work scratch is reaped");
    assert!(!idle_six.exists(), "idle 6-char work scratch is reaped");
    assert!(fresh.join("draft.txt").is_file(), "fresh work scratch stays");
    assert!(active_child.is_file(), "fresh descendant keeps enclosing work scratch");
    assert!(symlinked.symlink_metadata().unwrap().is_symlink(), "symlinks are skipped");
    assert!(outside.join("secret.txt").is_file(), "symlink target untouched");
    assert!(ordinary_file.is_file());
    for name in lookalikes {
        assert_eq!(
            std::fs::read(work.join(name).join("local-fix.patch")).unwrap(),
            b"unpublished",
            "{name}"
        );
    }
    assert!(clone.join(".git").is_dir() && clone.join("fixture").is_file());
    assert!(
        role_named_clone.join(".git").is_dir() && role_named_clone.join("fixture").is_file(),
        "recorded clone with step-shaped slug stays"
    );
    assert!(nested_repo.join(".git").is_dir(), "nested Git repo keeps step dir");
    assert_eq!(raw_git(&bare, &["rev-parse", "--is-bare-repository"]), "true");
    for path in &kept_state {
        assert!(path.exists(), "{} must stay", path.display());
    }
    assert_eq!(outcome.scratch_removed, 2, "{outcome:?}");
    for path in ["work/builder-17174.VITbTlZZ", "work/champion-358.QrTyUz"] {
        assert!(
            outcome
                .removed
                .iter()
                .any(|item| item.kind == "scratch" && item.path == path),
            "missing {path} in {:?}",
            outcome.removed
        );
    }
    assert_eq!(outcome.bytes, outcome.scratch_bytes);
}

#[test]
fn subsecond_future_scratch_stays_fresh_even_at_zero_age_floor() {
    let volume = Volume::new();
    let step = volume.root.join("work/builder-42.AbCdEf12");
    let file = step.join("payload");
    build_file(&file, b"future");
    let future = Utc::now() + Duration::days(1);
    age_tree(&step, future);
    let written = DateTime::<Utc>::from(file.metadata().unwrap().modified().unwrap());

    let before = seat_reclaim(
        &volume.root,
        &args_with_windows(0, 0, 0, 3600),
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        written - Duration::milliseconds(500),
    )
    .unwrap();
    assert_eq!(before.scratch_removed, 0, "{before:?}");
    assert!(file.is_file());

    let at = seat_reclaim(
        &volume.root,
        &args_with_windows(0, 0, 0, 3600),
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        written,
    )
    .unwrap();
    assert_eq!(at.scratch_removed, 1, "{at:?}");
    assert!(!step.exists());
}

/// AC 2 & AC 4: idle `pytest-of-<user>` trees under `/workspace/work`,
/// `/workspace/cache`, and `/tmp` are reaped whole even when they contain
/// nested fixture `.git` repositories (and symlinks inside runs are unlinked
/// without following them into external targets), while fresh trees,
/// lookalikes, and pytest trees inside recorded clones stay untouched.
#[test]
fn idle_pytest_trees_across_work_cache_and_tmp_are_reaped_with_nested_fixture_repos() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let tmp = tempfile::tempdir().unwrap();
    let cache = volume.root.join("cache");
    let work = volume.root.join("work");

    let in_work = work.join("pytest-of-loom");
    let in_work_step = work.join("judge-1.deadbeef/pytest-of-loom");
    let in_cache = cache.join("builder-17174.1a2b3c4d/tmp.a1B2c3/pytest-of-loom");
    let in_tmp = tmp.path().canonicalize().unwrap().join("pytest-of-loom");
    let fresh_work = work.join("pytest-of-fresh");
    let fresh_tmp = tmp.path().canonicalize().unwrap().join("pytest-of-fresh");
    let (clone, _record, _remote) = volume.additional_clone("acme-widget-01234567");
    let in_clone = clone.join("scratch/pytest-of-loom");

    let outside = volume._temp.path().join("outside-fixture");
    build_file(&outside.join("keep.txt"), b"do not traverse");

    for (root, run) in [
        (&in_work, "pytest-0"),
        (&in_work_step, "pytest-4"),
        (&in_cache, "pytest-12"),
        (&in_tmp, "pytest-3"),
        (&fresh_work, "pytest-7"),
        (&fresh_tmp, "pytest-8"),
        (&in_clone, "pytest-1"),
    ] {
        let fixture = root.join(run).join("fixture-repo");
        std::fs::create_dir_all(&fixture).unwrap();
        raw_git(&fixture, &["init", "-q", "-b", "main"]);
        configure(&fixture);
        std::fs::write(fixture.join("tracked"), "x").unwrap();
        raw_git(&fixture, &["add", "."]);
        raw_git(&fixture, &["commit", "-q", "-m", "fixture"]);
        // Include a symlink pointing outside the pytest root to verify
        // deletion unlinks the link without traversing its target.
        symlink(&outside, root.join(run).join("external-link")).unwrap();
        let current = if root == &in_cache {
            PathBuf::from(run)
        } else {
            root.join(run)
        };
        symlink(current, root.join("pytest-current")).unwrap();
    }
    build_file(
        &in_work.join("garbage-7a10f972-8390-40cf-bf3a-34ff181cb8e3/result"),
        b"pytest interrupted cleanup",
    );
    // Keep `judge-1.deadbeef` itself fresh so `reclaim_scratch` preserves the
    // step dir while `reap_pytest_trees` reaps the idle `pytest-of-loom` in it.
    build_file(&work.join("judge-1.deadbeef/active.log"), b"still fresh");

    let lookalikes = [
        cache.join("pytest-0"),
        cache.join("pytest-of-"),
        work.join(".pytest_cache"),
    ];
    for dir in &lookalikes {
        std::fs::create_dir_all(dir.join("pytest-1")).unwrap();
    }

    let now = Utc::now();
    for idle in [&in_work, &in_work_step, &in_cache, &in_tmp, &in_clone] {
        age_tree(idle, now - Duration::hours(48));
    }

    let outcome = reclaim_env(
        &volume.root,
        tmp.path(),
        Path::new("__no_uv__"),
        &args_with_windows(24 * 3600, 0, 0, 3600),
        now,
        &Budget(None),
    );

    assert!(!in_work.exists(), "idle work/pytest-of-loom reaped");
    assert!(!in_work_step.exists(), "idle work/<step>/pytest-of-loom reaped");
    assert!(work.join("judge-1.deadbeef/active.log").is_file(), "fresh step parent kept");
    assert!(!in_cache.exists(), "idle cache/.../pytest-of-loom reaped");
    assert!(!in_tmp.exists(), "idle /tmp/pytest-of-loom reaped");
    assert!(fresh_work.is_dir(), "fresh work pytest tree kept");
    assert!(fresh_tmp.is_dir(), "fresh /tmp pytest tree kept");
    assert!(in_clone.join("pytest-1").is_dir(), "clone's pytest tree never scanned");
    assert_eq!(std::fs::read(outside.join("keep.txt")).unwrap(), b"do not traverse");
    for dir in &lookalikes {
        assert!(dir.join("pytest-1").is_dir(), "{} kept", dir.display());
    }

    assert_eq!(outcome.pytest_scanned, 6, "{outcome:?}");
    assert_eq!(outcome.pytest_removed, 4, "{outcome:?}");
    assert!(outcome.pytest_bytes > 0);
    assert!(outcome.tmp_pytest_bytes > 0);
    assert_eq!(outcome.bytes, outcome.pytest_bytes, "tmpfs bytes excluded from volume bytes");
    assert_eq!(outcome.scratch_removed, 0);
    let paths: BTreeSet<String> = outcome
        .removed
        .iter()
        .map(|item| {
            assert_eq!(item.kind, "pytest");
            item.path.clone()
        })
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "work/pytest-of-loom".to_owned(),
            "work/judge-1.deadbeef/pytest-of-loom".to_owned(),
            "cache/builder-17174.1a2b3c4d/tmp.a1B2c3/pytest-of-loom".to_owned(),
            "/tmp/pytest-of-loom".to_owned(),
        ])
    );
}

/// A `.git` directory inside a pytest run that serves a checkout outside the
/// run (`core.worktree` or `git init --separate-git-dir`), is corrupt, is a
/// bare repository, or is a gitfile keeps the enclosing pytest tree intact.
#[test]
fn pytest_sweep_preserves_external_bare_and_ambiguous_repositories() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let cache = volume.root.join("cache");
    let work = volume.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let outside = volume._temp.path().canonicalize().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let tool = |user: &str| cache.join(format!("pytest-of-{user}/pytest-0/tool"));
    let commit = |checkout: &Path| {
        configure(checkout);
        build_file(&checkout.join("notes.md"), b"unpublished");
        raw_git(checkout, &["add", "."]);
        raw_git(checkout, &["commit", "-q", "-m", "local"]);
        raw_git(checkout, &["rev-parse", "HEAD"])
    };

    let mut owners = Vec::new();
    for user in ["worktree", "separate"] {
        let (checkout, git_dir) = (outside.join(user), tool(user).join(".git"));
        std::fs::create_dir_all(tool(user)).unwrap();
        let separate = format!("--separate-git-dir={}", git_dir.display());
        raw_git(&outside, &["init", "-q", "-b", "main", &separate, user]);
        if user == "worktree" {
            raw_git(&checkout, &["config", "core.worktree", checkout.to_str().unwrap()]);
        }
        let tip = commit(&checkout);
        owners.push((checkout, tip));
    }
    for user in ["unreadable", "fixture"] {
        std::fs::create_dir_all(tool(user)).unwrap();
        raw_git(&tool(user), &["init", "-q", "-b", "main"]);
        commit(&tool(user));
    }
    std::fs::write(tool("unreadable").join(".git/config"), "[core\n").unwrap();
    raw_git(
        &volume.repo(),
        &[
            "clone",
            "-q",
            "--bare",
            ".",
            tool("bare-inner").to_str().unwrap(),
        ],
    );
    build_file(&tool("gitfile").join(".git"), b"gitdir: /nowhere\n");
    std::fs::create_dir_all(tool("empty").join(".git")).unwrap();
    build_file(&tool("standin").join(".git/HEAD"), b"ref: refs/heads/main\n");
    build_file(&tool("standin").join(".git/config"), b"[core]\n");

    // Bare repository at `work/pytest-of-tools.git` and ambiguous pytest roots.
    let bare_root = work.join("pytest-of-tools.git");
    raw_git(&volume.repo(), &["clone", "-q", "--bare", ".", bare_root.to_str().unwrap()]);
    let mixed = work.join("pytest-of-mixed");
    build_file(&mixed.join("pytest-0/result"), b"x");
    build_file(&mixed.join("notes.md"), b"keep");
    let bad_link = work.join("pytest-of-badlink");
    build_file(&bad_link.join("pytest-0/result"), b"x");
    symlink(&outside, bad_link.join("pytest-current")).unwrap();

    let now = Utc::now();
    age_tree(&cache, now - Duration::days(2));
    for dir in [&bare_root, &mixed, &bad_link] {
        age_tree(dir, now - Duration::days(2));
    }

    let outcome = seat_reclaim(
        &volume.root,
        &args_with_windows(24 * 3600, 0, 0, 3600),
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        now,
    )
    .unwrap();

    for (checkout, tip) in owners {
        let found = git_out(&checkout, &["cat-file", "-e", &tip]);
        assert!(found.status.success(), "{} lost {tip}: {outcome:?}", checkout.display());
    }
    assert!(tool("unreadable").join("notes.md").is_file());
    assert!(tool("bare-inner").join("HEAD").is_file());
    assert!(tool("gitfile").join(".git").is_file());
    assert_eq!(raw_git(&bare_root, &["rev-parse", "--is-bare-repository"]), "true");
    assert_eq!(std::fs::read(mixed.join("notes.md")).unwrap(), b"keep");
    assert!(bad_link.join("pytest-0/result").is_file());
    for user in ["fixture", "empty", "standin"] {
        assert!(!tool(user).exists(), "{user}: {outcome:?}");
    }
    assert_eq!((outcome.pytest_scanned, outcome.pytest_removed), (8, 3), "{outcome:?}");
}

#[test]
fn scratch_and_pytest_sweeps_protect_registered_and_relocated_locked_checkouts() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (clone, _, _) = volume.additional_clone("pytest-of-tools-01234567");
    let now = Utc::now();
    let old = now - Duration::days(2);
    let notes = clone.join("notes.md");
    std::fs::write(&notes, "unpublished").unwrap();
    let mut files = vec![notes];
    for parent in [
        "work/judge-9.abcD1234",
        "cache/pytest-of-tools",
        "builder-7-tmp",
    ] {
        let scratch = volume.root.join(parent);
        let checkout = scratch.join(if parent == "cache/pytest-of-tools" {
            "pytest-0"
        } else {
            "checkout"
        });
        raw_git(
            &clone,
            &[
                "worktree",
                "add",
                "--lock",
                "--detach",
                checkout.to_str().unwrap(),
            ],
        );
        let file = checkout.join("pytest-of-inner/notes");
        build_file(&file, b"unpublished");
        files.push(file);
        age_tree(&scratch, old);
    }
    age_tree(&clone, old);

    let outcome = seat_reclaim(
        &volume.root,
        &args_with_windows(86_400, 0, 0, 3600),
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        now,
    )
    .unwrap();
    assert!(outcome.inspection_error.is_none(), "{outcome:?}");
    assert!(outcome.removed.is_empty(), "{outcome:?}");
    for file in files {
        assert_eq!(std::fs::read_to_string(file).unwrap(), "unpublished");
    }

    // Relocated locked checkout whose old registered path is missing (even if
    // its gitfile was removed) stops scratch cleanup rather than deleting it.
    let volume = Volume::new();
    let original = volume.worktree("locked-moved", true);
    raw_git(&volume.repo(), &["worktree", "lock", original.to_str().unwrap()]);
    let relocated = volume.root.join("work/judge-9.abcD1234/checkout");
    std::fs::create_dir_all(relocated.parent().unwrap()).unwrap();
    std::fs::rename(&original, &relocated).unwrap();
    std::fs::remove_file(relocated.join(".git")).unwrap();
    let review = relocated.join("review.md");
    std::fs::write(&review, "unpublished review").unwrap();
    age_tree(relocated.parent().unwrap(), old);
    let outcome = seat_reclaim(
        &volume.root,
        &args_with_windows(86_400, 0, 0, 3600),
        &|_, _, _, _| PrAtHead::NoPr,
        &no_pr,
        now,
    )
    .unwrap();
    assert!(outcome.removed.is_empty(), "{outcome:?}");
    assert_eq!(std::fs::read_to_string(review).unwrap(), "unpublished review");
}

#[test]
fn an_incomplete_checkout_inventory_preserves_scratch_and_pytest_trees() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let (clone, _, _) = volume.additional_clone("acme-widget-01234567");
    std::fs::rename(clone.join(".git"), clone.join("git-backup")).unwrap();
    let scratch = volume.root.join("work/judge-9.abcD1234/pytest-of-loom");
    build_file(&scratch.join("pytest-0/notes"), b"keep");
    let now = Utc::now();
    age_tree(scratch.parent().unwrap(), now - Duration::days(2));

    let outcome =
        seat_reclaim(&volume.root, &args(3600, 3600), &|_, _, _, _| PrAtHead::NoPr, &no_pr, now)
            .unwrap();
    assert!(outcome.inspection_error.is_some(), "{outcome:?}");
    assert!(outcome.removed.is_empty());
    assert!(scratch.join("pytest-0/notes").is_file());
}

#[test]
fn tmp_pytest_cleanup_alone_does_not_relieve_seat_disk_pressure() {
    let volume = Volume::new();
    let tmp = tempfile::tempdir().unwrap();
    let pytest = tmp.path().join("pytest-of-loom");
    build_file(&pytest.join("pytest-0/result"), &[1; 4096]);
    let now = Utc::now();
    age_tree(&pytest, now - Duration::days(2));

    let outcome = reclaim_env(
        &volume.root,
        tmp.path(),
        Path::new("__no_uv__"),
        &args(86_400, 3600),
        now,
        &Budget(None),
    );
    assert!(!pytest.exists());
    assert_eq!(outcome.pytest_removed, 1);
    assert_eq!(outcome.removed[0].path, "/tmp/pytest-of-loom");
    assert_eq!(outcome.removed[0].bytes, Some(4096));
    assert_eq!(outcome.tmp_pytest_bytes, 4096);
    assert_eq!(outcome.pytest_bytes, 0);
    assert_eq!(outcome.bytes, 0);
    let report = walk(vec![SeatWalkResult {
        account: "fixture".into(),
        result: Ok(outcome),
        elapsed: std::time::Duration::ZERO,
        image: None,
    }]);
    assert!(!report.reclaimed_anything());
}

#[test]
fn symlinked_or_checkout_scan_roots_are_never_cleaned_through() {
    let _fork = super::super::super::tests::fork_guard();
    for name in ["work", "cache", "tmp", "cache/uv"] {
        let volume = Volume::new();
        let outside = tempfile::tempdir().unwrap();
        let tmp = volume._temp.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let link = if name == "tmp" {
            std::fs::remove_dir(&tmp).unwrap();
            tmp.clone()
        } else {
            let p = volume.root.join(name);
            if p.exists() {
                std::fs::rename(&p, volume._temp.path().join("original-root")).unwrap();
            } else {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            }
            p
        };
        symlink(outside.path(), &link).unwrap();
        build_file(&outside.path().join("CACHEDIR.TAG"), UV_TAG.as_bytes());
        for item in [
            "judge-9.AbC1x2y3/note",
            "pytest-of-loom/pytest-0/note",
            "wheels-v1/note",
            "uv/CACHEDIR.TAG",
            "uv/wheels-v1/note",
        ] {
            build_file(
                &outside.path().join(item),
                if item.ends_with("CACHEDIR.TAG") {
                    UV_TAG.as_bytes()
                } else {
                    b"keep"
                },
            );
        }
        let now = Utc::now();
        age_tree(outside.path(), now - Duration::days(2));
        let called = volume._temp.path().join("uv-called");
        let uv = script(volume._temp.path(), "uv", &format!("touch '{}'\n", called.display()));

        let outcome = reclaim_env(
            &volume.root,
            &tmp,
            &uv,
            &args_with_windows(86_400, 0, 0, 3600),
            now,
            &Budget(None),
        );
        assert!(outcome.removed.is_empty(), "{name}: {outcome:?}");
        assert!(!called.exists(), "{name}: uv ran through symlink");
        for item in [
            "judge-9.AbC1x2y3/note",
            "pytest-of-loom/pytest-0/note",
            "wheels-v1/note",
            "uv/wheels-v1/note",
        ] {
            assert!(outside.path().join(item).is_file(), "{name}/{item}");
        }
    }

    // A scan root that is itself a `--separate-git-dir` checkout owns all
    // scratch-shaped subdirectories and `cache/uv` beneath it.
    for (checkout_rel, dirs) in [
        ("work", vec!["work"]),
        ("cache", vec!["cache"]),
        ("", vec!["", "work", "cache"]),
    ] {
        let volume = Volume::new();
        let checkout = volume.root.join(checkout_rel);
        std::fs::create_dir_all(&checkout).unwrap();
        let owner = volume._temp.path().join("owner.git");
        let separate = format!("--separate-git-dir={}", owner.display());
        raw_git(&checkout, &["init", "-q", "-b", "main", &separate]);
        configure(&checkout);
        let mut files: Vec<PathBuf> = dirs
            .iter()
            .flat_map(|dir| {
                [
                    "judge-9.AbC1x2y3/review.md",
                    "pytest-of-loom/pytest-0/review.md",
                ]
                .map(|file| volume.root.join(dir).join(file))
            })
            .collect();
        if dirs.contains(&"cache") {
            build_file(&volume.root.join("cache/uv/CACHEDIR.TAG"), UV_TAG.as_bytes());
            files.push(volume.root.join("cache/uv/wheels-v1/pkg.whl"));
        }
        for file in &files {
            build_file(file, b"committed");
            raw_git(&checkout, &["add", "-f", file.to_str().unwrap()]);
        }
        raw_git(&checkout, &["commit", "-q", "-m", "tracked"]);
        for file in &files {
            build_file(file, b"unstaged edit");
        }
        let called = volume._temp.path().join("uv-called");
        let uv = script(volume._temp.path(), "uv", &format!("touch '{}'\n", called.display()));
        let tmp = tempfile::tempdir().unwrap();
        let outcome = reclaim_env(
            &volume.root,
            tmp.path(),
            &uv,
            &args_with_windows(86_400, 0, 0, 3600),
            Utc::now() + Duration::hours(48),
            &Budget(None),
        );
        assert!(outcome.removed.is_empty(), "{checkout_rel:?}: {outcome:?}");
        assert!(!called.exists(), "{checkout_rel:?}: uv ran inside checkout");
        for file in &files {
            assert_eq!(std::fs::read(file).unwrap(), b"unstaged edit");
        }
    }
}

/// AC 3 & AC 4: `uv cache prune` runs when both `uv` and a valid `cache/uv`
/// exist, counts only bytes whose last link was freed, and is a quiet no-op
/// when `uv` or `cache/uv` is absent, `CACHEDIR.TAG` is invalid/special,
/// `.lock` is held, `uv` fails, or `uv` exceeds the budget timeout.
#[test]
fn uv_cache_is_pruned_when_present_and_noop_when_absent_locked_or_failing() {
    let volume = Volume::new();
    let scratch = volume._temp.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let cache = volume.root.join("cache/uv");
    let reclaim_args = args_with_windows(24 * 3600, 0, 0, 3600);
    let now = Utc::now();
    let run = |uv: &Path, budget: &Budget| {
        reclaim_env(&volume.root, &scratch, uv, &reclaim_args, now, budget)
    };

    // 1. Absent `cache/uv`: quiet no-op.
    let called = scratch.join("called-without-cache");
    let probe_uv = script(&scratch, "probe-uv", &format!("touch '{}'\n", called.display()));
    assert_eq!(run(&probe_uv, &Budget(None)).uv_cache_bytes, 0);
    assert!(!called.exists());

    // 2. Invalid or missing `CACHEDIR.TAG`: quiet no-op.
    build_file(&cache.join("wheels-v1/pkg.whl"), &[0u8; 4096]);
    assert_eq!(run(&probe_uv, &Budget(None)).uv_cache_bytes, 0);
    assert!(!called.exists());
    build_file(&cache.join("CACHEDIR.TAG"), b"not a valid cache tag\n");
    assert_eq!(run(&probe_uv, &Budget(None)).uv_cache_bytes, 0);
    assert!(!called.exists());

    // 3. Valid `CACHEDIR.TAG`, absent `uv`: quiet no-op.
    build_file(&cache.join("CACHEDIR.TAG"), UV_TAG.as_bytes());
    std::fs::hard_link(cache.join("wheels-v1/pkg.whl"), cache.join("wheels-v1/alias")).unwrap();
    build_file(&cache.join("wheels-v1/shared"), b"linked outside the cache");
    let installed = volume.root.join("installed-file");
    std::fs::hard_link(cache.join("wheels-v1/shared"), &installed).unwrap();
    let absent = run(Path::new("__no_such_uv_binary__"), &Budget(None));
    assert_eq!((absent.uv_cache_bytes, absent.bytes), (0, 0));
    assert!(cache.join("wheels-v1/pkg.whl").is_file());

    // 4. Held `.lock` file: non-blocking skip, never hangs or spawns `uv`.
    let held_lock = crate::fs_util::FileLock::lock_exclusive(&cache.join(".lock")).unwrap();
    assert_eq!(run(&probe_uv, &Budget(None)).uv_cache_bytes, 0);
    assert!(!called.exists(), "busy .lock must skip spawning uv");
    drop(held_lock);

    // 5. Failing `uv` exit and hanging `uv` under a bounded budget: quiet no-ops.
    let failing = script(&scratch, "failing-uv", "exit 3\n");
    assert_eq!(run(&failing, &Budget(None)).uv_cache_bytes, 0);
    let hanging = script(&scratch, "hanging-uv", "sleep 30\n");
    let timed_out = run(&hanging, &Budget::parse(Some("150")));
    assert_eq!(timed_out.uv_cache_bytes, 0);
    assert!(timed_out.budget_exhausted);
    assert!(cache.join("wheels-v1/pkg.whl").is_file());

    // 6. Successful prune: passes offline flags, preserves hard-linked file
    // outside the cache, and credits only the 4096 bytes actually released.
    let argv = scratch.join("argv");
    let canonical_cache = cache.canonicalize().unwrap();
    let pruning = script(
        &scratch,
        "pruning-uv",
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\nrm -rf '{}/wheels-v1'\n",
            argv.display(),
            canonical_cache.display(),
        ),
    );
    let outcome = run(&pruning, &Budget(None));
    assert_eq!(std::fs::read(&installed).unwrap(), b"linked outside the cache");
    assert_eq!(outcome.uv_cache_bytes, 4096);
    assert_eq!(outcome.bytes, 4096);
    assert!(!cache.join("wheels-v1/pkg.whl").exists());
    assert!(cache.is_dir(), "cache/uv itself stays");
    assert!(outcome.removed.is_empty(), "a prune is not a whole-item removal");
    assert_eq!(
        std::fs::read_to_string(&argv).unwrap(),
        format!("cache\nprune\n--offline\n--cache-dir\n{}\n", canonical_cache.display())
    );
}

/// Foreign files, unknown top-level directories (`draft/`, `draft-v1/`,
/// `git-versions-v1/`), and Git repositories outside an exact `git-v<N>`
/// bucket prevent `uv cache prune` from running — verified against both a
/// destructive stub and the real `uv` binary when installed.
#[test]
fn uv_cache_holding_foreign_entries_or_repositories_is_preserved() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let scratch = volume._temp.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let cache = volume.root.join("cache/uv");
    let destructive_uv = script(&scratch, "uv", "rm -rf \"$5\"/* \"$5\"/.[a-z]*\n");
    let run_with = |uv: &Path| {
        reclaim_env(
            &volume.root,
            &scratch,
            uv,
            &args_with_windows(24 * 3600, 0, 0, 3600),
            Utc::now(),
            &Budget(None),
        )
    };

    for (repo, file) in [
        (None, "notes.md"),
        (None, "draft/notes.md"),
        (None, "draft-v1/notes.md"),
        (None, ".review/notes.md"),
        (Some(""), "wheels-v1/notes.md"),
        (Some("draft-v1"), "draft-v1/notes.md"),
        (Some("git-versions-v1"), "git-versions-v1/notes.md"),
        (Some("archive-v0/draft"), "archive-v0/draft/notes.md"),
    ] {
        build_file(&cache.join("CACHEDIR.TAG"), UV_TAG.as_bytes());
        build_file(&cache.join("wheels-v1/pkg.whl"), &[0; 64]);
        build_file(&cache.join(file), b"unpublished");
        if let Some(repo) = repo {
            let dir = cache.join(repo);
            raw_git(&dir, &["init", "-q", "-b", "main"]);
            configure(&dir);
            raw_git(&dir, &["add", "-f", "."]);
            raw_git(&dir, &["commit", "-q", "-m", "committed"]);
            build_file(&cache.join(file), b"unstaged edit");
        }
        let outcome = run_with(&destructive_uv);
        assert_eq!(outcome.uv_cache_bytes, 0, "{file}: {outcome:?}");
        assert!(cache.join(file).is_file(), "{file} was deleted");
        std::fs::remove_dir_all(&cache).unwrap();
    }

    // An external checkout whose `.git` sits inside `git-v2` (`--separate-git-dir`)
    // also keeps the cache untouched.
    build_file(&cache.join("CACHEDIR.TAG"), UV_TAG.as_bytes());
    let outside = volume
        ._temp
        .path()
        .canonicalize()
        .unwrap()
        .join("ext-checkout");
    let git_dir = cache.join("git-v2/checkouts/ext/.git");
    std::fs::create_dir_all(git_dir.parent().unwrap()).unwrap();
    let separate = format!("--separate-git-dir={}", git_dir.display());
    raw_git(
        outside.parent().unwrap(),
        &["init", "-q", "-b", "main", &separate, "ext-checkout"],
    );
    configure(&outside);
    build_file(&outside.join("only.txt"), b"external");
    raw_git(&outside, &["add", "."]);
    raw_git(&outside, &["commit", "-q", "-m", "ext"]);
    let outcome = run_with(&destructive_uv);
    assert_eq!(outcome.uv_cache_bytes, 0, "{outcome:?}");
    assert!(git_dir.is_dir());
    std::fs::remove_dir_all(&cache).unwrap();

    // `uv`'s own layout — including 0-byte `.git` placeholders and standalone
    // `git-v2` checkouts — is accepted and pruned.
    for own in [".lock", ".gitignore", "CACHEDIR.TAG", "simple-v28/index"] {
        let content = if own == "CACHEDIR.TAG" {
            UV_TAG.as_bytes()
        } else {
            b"x"
        };
        build_file(&cache.join(own), content);
    }
    build_file(&cache.join("sdists-v11/.git"), b"");
    let checkout = cache.join("git-v2/checkouts/ac0ad6/a2829d");
    std::fs::create_dir_all(&checkout).unwrap();
    raw_git(&checkout, &["init", "-q", "-b", "main"]);
    assert!(run_with(&destructive_uv).uv_cache_bytes > 0);
    assert!(!checkout.exists());
    std::fs::remove_dir_all(&cache).unwrap();

    // Exercise the real `uv` binary offline when available on the test host.
    if let Some(real_uv) = crate::fs_util::find_executable_on_path("uv") {
        for foreign in [
            "draft/notes.md",
            "draft-v1/notes.md",
            "git-versions-v1/notes.md",
        ] {
            let venv = scratch.join("real-venv");
            let _ = std::fs::remove_dir_all(&venv);
            let status = Command::new(&real_uv)
                .args(["venv", "--offline", "--quiet"])
                .arg(&venv)
                .env("UV_CACHE_DIR", &cache)
                .env("UV_NO_CONFIG", "1")
                .status();
            if !status.is_ok_and(|s| s.success()) {
                // Host lacks a local Python interpreter for offline venv init.
                let _ = std::fs::remove_dir_all(&cache);
                break;
            }
            build_file(&cache.join("wheels-v1/obsolete.whl"), &[0u8; 4096]);
            build_file(&cache.join(foreign), b"unpublished");
            if foreign.starts_with("git-versions-v1") {
                let dir = cache.join("git-versions-v1");
                raw_git(&dir, &["init", "-q", "-b", "main"]);
                configure(&dir);
                raw_git(&dir, &["add", "."]);
                raw_git(&dir, &["commit", "-q", "-m", "notes"]);
                build_file(&cache.join(foreign), b"unstaged edit");
            }
            let kept = run_with(&real_uv);
            assert_eq!(kept.uv_cache_bytes, 0, "{foreign}: {kept:?}");
            assert!(cache.join(foreign).is_file(), "{foreign}");
            assert!(cache.join("wheels-v1/obsolete.whl").is_file());

            // Removing the foreign entry lets the real offline prune reclaim
            // the obsolete `wheels-v1` entry.
            let top = foreign.split('/').next().unwrap();
            std::fs::remove_dir_all(cache.join(top)).unwrap();
            let pruned = run_with(&real_uv);
            assert!(pruned.uv_cache_bytes >= 4096, "{pruned:?}");
            assert!(!cache.join("wheels-v1").exists());
            std::fs::remove_dir_all(&cache).unwrap();
        }
    }
}

#[test]
fn pytest_and_uv_reclaims_report_in_reclaim_phase_and_decode_across_versions() {
    let outcome = SeatReclaimOutcome {
        scratch_scanned: 1,
        scratch_removed: 1,
        scratch_bytes: 100,
        pytest_scanned: 3,
        pytest_removed: 2,
        pytest_bytes: 200,
        tmp_pytest_bytes: 50,
        uv_cache_bytes: 75,
        bytes: 375,
        ..SeatReclaimOutcome::default()
    };
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        report_seat("agent-7", &outcome, std::time::Duration::from_secs(1));
    });
    let passes: Vec<(&str, &str, &str, &str)> = captured
        .spans
        .iter()
        .filter(|span| span.name.as_str() == "reaper.pass")
        .map(|span| {
            (
                span.attributes["loom.reaper.phase"].as_str(),
                span.attributes["loom.reaper.scanned"].as_str(),
                span.attributes["loom.reaper.removed"].as_str(),
                span.attributes["loom.reaper.bytes"].as_str(),
            )
        })
        .collect();
    assert_eq!(passes, [("reap", "0", "0", "0"), ("reclaim", "4", "3", "375")]);

    let report = walk(vec![SeatWalkResult {
        account: "agent-7".into(),
        result: Ok(outcome),
        elapsed: std::time::Duration::from_secs(1),
        image: None,
    }]);
    assert_eq!(report.pytest_removed(), 2);
    assert_eq!(report.uv_cache_bytes(), 75);
    assert!(report.reclaimed_anything());
    assert!(report.summary().contains("2 pytest tree(s)"));
    assert!(report.summary().contains("uv cache 75B"));

    // Wire compatibility: older session reports without the new fields still decode.
    let legacy: SeatReclaimOutcome = serde_json::from_str(
        r#"{"worktrees_scanned":0,"worktrees_removed":0,"worktrees_failed":0,
            "preserved":[],"bytes":0,"scratch_removed":0,"scratch_scanned":0,
            "scratch_bytes":0}"#,
    )
    .unwrap();
    assert_eq!((legacy.pytest_removed, legacy.uv_cache_bytes), (0, 0));

    // A spent budget never starts a scratch removal or a uv prune.
    let volume = Volume::new();
    let stale = volume.root.join("work/builder-1.AbCdEf12");
    build_file(&stale.join("blob"), b"stale");
    age_tree(&stale, Utc::now() - Duration::days(3));
    let spent = Budget::parse(Some("0"));
    assert_eq!(remove_idle(&stale, 86_400, Utc::now(), &spent), None);
    assert!(stale.is_dir());
}

/// #17997: the idle `work/` scratch, pytest and `uv` cleanups keep what a bare
/// repository needs to reach borrowed objects, and still take the rest.
#[test]
fn idle_cleanups_keep_what_a_bare_repository_borrows_from() {
    let _fork = super::super::super::tests::fork_guard();
    let volume = Volume::new();
    let tmp = tempfile::tempdir().unwrap();
    let tmp_root = tmp.path().canonicalize().unwrap();
    let now = Utc::now();
    let scratch = volume.root.join("work/builder-7.P9aBC923");
    let pytest = tmp_root.join("pytest-of-loom");
    let uv_cache = volume.root.join("cache/uv");
    let stores = [
        scratch.join("objects"),
        pytest.join("pytest-0/objects"),
        uv_cache.join("archive-v0/entry/objects"),
    ];
    for store in &stores {
        std::fs::create_dir_all(store).unwrap();
    }
    build_file(&uv_cache.join("CACHEDIR.TAG"), UV_TAG.as_bytes());
    let idle_scratch = volume.root.join("work/builder-8.Q2wER456");
    let idle_pytest = tmp_root.join("pytest-of-other");
    build_file(&idle_scratch.join("log"), b"done");
    build_file(&idle_pytest.join("pytest-0/log"), b"done");
    for tree in [&scratch, &pytest, &idle_scratch, &idle_pytest] {
        age_tree(tree, now - Duration::days(2));
    }
    let tip = raw_git(&volume.repo(), &["rev-parse", "HEAD"]);
    // The bare repository needs the tip from the seat's own clone as well.
    let alternates: String = std::iter::once(&volume.repo().join(".git/objects"))
        .chain(&stores)
        .map(|store| format!("{}\n", store.display()))
        .collect();
    let bare = bare_borrower(&volume, "borrower.git", &alternates, &tip);
    let tools = tempfile::tempdir().unwrap();
    let uv = script(tools.path(), "uv", "rm -rf \"$5/archive-v0\"\n");

    let outcome =
        reclaim_env(&volume.root, &tmp_root, &uv, &args(86_400, 3600), now, &Budget(None));

    assert!(!outcome.inspection_incomplete(), "{outcome:?}");
    for store in &stores {
        assert!(store.is_dir(), "{} must stay: {outcome:?}", store.display());
    }
    assert!(!idle_scratch.exists() && !idle_pytest.exists(), "{outcome:?}");
    assert_eq!(raw_git(&bare, &["cat-file", "-t", "HEAD"]), "commit");
}
