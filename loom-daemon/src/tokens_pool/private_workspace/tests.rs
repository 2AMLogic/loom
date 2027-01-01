use super::*;

/// Serializes every test in this module that forks (a `git` fixture, a
/// `Command::spawn`) or holds an account lease. `fork()` copies every open
/// descriptor, so a fork racing a held lease keeps the `flock` alive in the
/// child until it execs and `Lease::acquire` reads busy (issue #10798). One
/// lock for the forkers and the lease holders, not a global `#[serial]`.
pub(super) fn fork_guard() -> std::sync::MutexGuard<'static, ()> {
    static FORK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    FORK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Re-acquire a lease this test just released, waiting (bounded) for the
/// release to become visible (#9409, #9394, #9497).
///
/// [`fork_guard`] only serializes the forkers in *this* module. Every other
/// test in the binary that spawns a process (`git`, `sh`, `gh` fixtures, of
/// which there are thousands) forks too, and its child holds a copy of every
/// open descriptor — including our close-on-exec lease fd — until it execs.
/// `flock` belongs to the open file description, so while that child sits
/// between fork and exec the lock outlives our `drop` and a one-shot
/// `Lease::acquire` reads busy. That window is microseconds on a quiet host
/// and stretches under load (a second concurrent `cargo test`, a busy shared
/// worker), which is why the failure only showed up there. It is not
/// cross-process contention: every lease root here is a fresh tempdir.
///
/// Production tolerates the same transient (a busy dispatch is refused and
/// retried next tick); a test that asserts "free right after release" must
/// wait for the stray copy to close, not read once.
pub(super) fn reacquire(dir: &std::path::Path) -> lease::Lease {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match lease::Lease::acquire(dir) {
            Ok(lease) => return lease,
            Err(e) if std::time::Instant::now() >= deadline => {
                panic!("lease must be free after its holder released it: {e}")
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

/// The mechanism [`reacquire`] exists for, pinned deterministically: a child
/// forked while a lease is held keeps the `flock` alive after the parent drops
/// it, so a one-shot re-acquire reads busy until the child is gone.
#[test]
#[serial_test::serial(private_workspace_fork)]
fn a_forked_childs_inherited_lease_copy_outlives_the_parents_release() {
    let _fork = fork_guard();
    let root = tempfile::tempdir().unwrap();
    let held = lease::Lease::acquire(root.path()).unwrap();
    // The child blocks on this pipe instead of sleeping, so it is alive for
    // exactly as long as the assertion needs and no longer (it holds a copy
    // of every descriptor in the process, other tests' locks included).
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let [read_end, write_end] = fds;
    // SAFETY: the child only calls async-signal-safe functions (`read`,
    // `_exit`), as POSIX requires after `fork` in a multi-threaded process.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        unsafe {
            let mut byte = 0u8;
            libc::read(read_end, std::ptr::addr_of_mut!(byte).cast(), 1);
            libc::_exit(0);
        }
    }
    drop(held);
    let busy = lease::Lease::acquire(root.path()).is_err();
    unsafe {
        libc::write(write_end, b"x".as_ptr().cast(), 1);
        libc::close(write_end);
        libc::close(read_end);
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(busy, "the forked child's descriptor copy must still hold the flock");
    drop(reacquire(root.path()));
}

#[test]
fn forge_credential_username_preserves_basic_auth_and_rejects_protocol_injection() {
    use repository::credential_username;
    assert_eq!(credential_username(false, Some("fixture-user")).unwrap(), "fixture-user");
    assert_eq!(credential_username(false, None).unwrap(), "x-access-token");
    assert_eq!(credential_username(false, Some("")).unwrap(), "x-access-token");
    assert_eq!(credential_username(true, Some("unused-user")).unwrap(), "x-access-token");
    for invalid in [
        "bad:user",
        "bad\npassword=injected",
        "bad\ruser",
        "bad\0user",
    ] {
        assert!(credential_username(false, Some(invalid)).is_err());
    }
}

use crate::test_git_helpers::{configure, run as git};

/// The writable temp base every [`repository::prepare_with_pr_lookup`] test
/// passes explicitly — never the ambient `TMPDIR`, which a parallel test's
/// fixture may be mutating.
fn temp_base() -> std::path::PathBuf {
    std::env::temp_dir()
}

struct RepoFixture {
    _temp: tempfile::TempDir,
    remote: PathBuf,
    root: PathBuf,
    args: repository::PrepareArgs,
}

impl RepoFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let remote = temp.path().join("remote");
        let root = temp.path().join("volume");
        std::fs::create_dir(&remote).unwrap();
        std::fs::create_dir(&root).unwrap();
        git(&remote, &["init", "-b", "main"]);
        configure(&remote);
        std::fs::write(remote.join("fixture"), "base").unwrap();
        git(&remote, &["add", "."]);
        git(&remote, &["commit", "-m", "fixture"]);
        let args = repository::PrepareArgs {
            account: "fixture".into(),
            repository: remote.to_string_lossy().into_owned(),
            base: "main".into(),
            container_id: "test-container".into(),
            branch: None,
            slug: None,
            mirror_objects: None,
        };
        Self {
            _temp: temp,
            remote,
            root,
            args,
        }
    }

    fn prepare(&self) -> Result<String> {
        repository::prepare(&self.root, &self.args)
            .map(|outcome| outcome.revision)
            .map_err(Into::into)
    }
}

#[test]
fn independent_clone_reuses_without_alternates_and_keeps_private_worktrees() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    let revision = f.prepare().unwrap();
    let repo = f.root.join("repo");
    assert_eq!(revision, git(&f.remote, &["rev-parse", "HEAD"]));
    assert!(repo.join(".git").is_dir());
    assert!(!repo.join(".git/objects/info/alternates").exists());
    let worktree = f.root.join("issue-1");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-1",
            worktree.to_str().unwrap(),
        ],
    );
    assert_eq!(f.prepare().unwrap(), revision);
    assert!(worktree.join("fixture").exists());
    assert!(git(&repo, &["rev-parse", "--git-common-dir"]).starts_with(".git"));
}

#[test]
fn dirty_root_and_dirty_worktree_are_preserved() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    std::fs::write(repo.join("fixture"), "unfinished").unwrap();
    assert!(f.prepare().unwrap_err().to_string().contains("dirty"));
    assert_eq!(std::fs::read_to_string(repo.join("fixture")).unwrap(), "unfinished");
    git(&repo, &["restore", "fixture"]);
    let worktree = f.root.join("issue-2");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-2",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::write(worktree.join("untracked"), "retain").unwrap();
    assert!(f.prepare().unwrap_err().to_string().contains("dirty"));
    assert!(worktree.join("untracked").exists());
}

#[test]
fn prepare_cleans_only_a_lone_untracked_guide_receipt_in_the_docs_worktree() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    let revision = f.prepare().unwrap();
    let repo = f.root.join("repo");
    std::fs::create_dir_all(repo.join(".git/info")).unwrap();
    std::fs::write(repo.join(".git/info/exclude"), "/.loom/worktrees/\n.loom-managed\n").unwrap();
    let docs = repo.join(".loom/worktrees/repo/docs-guide");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "docs/guide-update-test",
            docs.to_str().unwrap(),
        ],
    );
    let name = ".loom-work-plan-receipt";
    let receipt = docs.join(name);
    let dirty = || {
        let error = f.prepare().unwrap_err().to_string();
        assert!(error.contains("seat_dirty"), "{error}");
        error
    };

    std::fs::write(&receipt, "receipt=current\nrender_hash=abc\n").unwrap();
    std::fs::write(docs.join("fixture"), "keep this edit").unwrap();
    assert!(dirty().contains(" M fixture"));
    assert_eq!(std::fs::read_to_string(docs.join("fixture")).unwrap(), "keep this edit");
    assert!(receipt.exists());
    git(&docs, &["restore", "fixture"]);

    // Without the marker the slot belongs to the user.
    assert!(dirty().contains("?? .loom-work-plan-receipt"));
    assert!(receipt.is_file());
    std::fs::write(docs.join(".loom-managed"), "").unwrap();

    // A redirected checkout must not have either directory's file removed.
    let elsewhere = f.root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::copy(docs.join("fixture"), elsewhere.join("fixture")).unwrap();
    std::fs::write(elsewhere.join(name), "keep this file").unwrap();
    git(&repo, &["config", "extensions.worktreeConfig", "true"]);
    let target = elsewhere.to_str().unwrap();
    git(&docs, &["config", "--worktree", "core.worktree", target]);
    assert!(f.prepare().is_err());
    assert!(receipt.is_file());
    assert!(elsewhere.join(name).is_file());
    git(&docs, &["config", "--worktree", "--unset", "core.worktree"]);

    // A stale gitfile naming a sibling's admin directory makes Git consult the
    // sibling's index, where a tracked edit looks like a lone untracked receipt.
    let other = f.root.join("other");
    let path = other.to_str().unwrap();
    git(&repo, &["worktree", "add", "--detach", path]);
    let gitfile = std::fs::read(docs.join(".git")).unwrap();
    std::fs::copy(other.join(".git"), docs.join(".git")).unwrap();
    assert!(dirty().contains("?? .loom-work-plan-receipt"));
    assert_eq!(std::fs::read_to_string(&receipt).unwrap(), "receipt=current\nrender_hash=abc\n");
    std::fs::write(docs.join(".git"), gitfile).unwrap();
    git(&repo, &["worktree", "remove", "--force", path]);

    assert_eq!(f.prepare().unwrap(), revision);
    assert!(!receipt.exists());
    assert_eq!(git(&docs, &["status", "--porcelain=v1", "--untracked-files=all"]), "");

    std::fs::write(repo.join(name), "keep this file").unwrap();
    assert!(dirty().contains("?? .loom-work-plan-receipt"));
    assert!(repo.join(name).is_file());
    std::fs::remove_file(repo.join(name)).unwrap();

    // A registered namesake outside the Guide slot holds ordinary user files.
    let sibling = linked_worktree(&f, "docs-guide");
    std::fs::write(sibling.join(name), "keep this file").unwrap();
    assert!(dirty().contains("?? .loom-work-plan-receipt"));
    assert!(sibling.join(name).is_file());
    git(&sibling, &["clean", "-f", "--", name]);

    std::fs::write(&receipt, "tracked").unwrap();
    configure(&docs);
    git(&docs, &["add", "--", name]);
    git(&docs, &["commit", "-m", "Track a file with the legacy name"]);
    std::fs::write(&receipt, "keep this edit").unwrap();
    assert!(dirty().contains(" M .loom-work-plan-receipt"));
    assert_eq!(std::fs::read_to_string(&receipt).unwrap(), "keep this edit");
}

#[test]
fn lease_renew_residue_does_not_refuse_reuse_but_other_dirt_does() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    // Loom's own lease-renewal lock left in the clone (#14160): untracked in
    // a repo whose ignore rules do not cover it. Residue Loom itself wrote
    // must never refuse a seat.
    std::fs::create_dir_all(repo.join(".loom/lease-renew")).unwrap();
    std::fs::write(repo.join(".loom/lease-renew/.lock"), "").unwrap();
    f.prepare().unwrap();
    // A linked worktree holding the same residue is forgiven too.
    let worktree = f.root.join("issue-5");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-5",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::create_dir_all(worktree.join(".loom/lease-renew")).unwrap();
    std::fs::write(worktree.join(".loom/lease-renew/.lock"), "").unwrap();
    f.prepare().unwrap();
    // Any other dirt still refuses, and the refusal names the path.
    std::fs::write(repo.join("stray.txt"), "retain").unwrap();
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("dirty"), "{error}");
    assert!(error.contains("stray.txt"), "{error}");
    assert!(repo.join("stray.txt").exists());
    // The named list is bounded (#14160).
    std::fs::remove_file(repo.join("stray.txt")).unwrap();
    for i in 0..12 {
        std::fs::write(repo.join(format!("stray-{i:02}")), "retain").unwrap();
    }
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("stray-09"), "{error}");
    assert!(!error.contains("stray-10"), "{error}");
    assert!(error.contains("and 2 more"), "{error}");
}

/// #14929 AC: an unwritable seat temp dir refuses preparation naming the
/// cause (`seat_temp_unwritable`) instead of surfacing later as a misleading
/// fetch or dirty-clone refusal, and no Loom state directory appears in the
/// private clone — the refusal happens before any clone work, and the state
/// dirs never fall back to the job's working directory.
#[test]
fn an_unwritable_temp_dir_refuses_preparation_naming_the_cause_without_touching_the_clone() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    // A temp base under a FILE cannot be created or written by any uid
    // (ENOTDIR), so the refusal is deterministic even under root.
    let blocker = f._temp.path().join("blocker");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let blocked = blocker.join("tmp");
    let lookup =
        |_: &Path, _: &str, _: &str, _: &str| panic!("no clone work runs past the preflight");
    let error = repository::prepare_with_pr_lookup(&f.root, &f.args, &lookup, &blocked)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(SEAT_TEMP_UNWRITABLE_REASON),
        "the refusal names its cause: {error}"
    );
    assert!(error.contains("not writable"), "{error}");
    // The clone was never created and the volume untouched.
    assert!(!f.root.join("repo").exists());
    assert!(std::fs::read_dir(&f.root).unwrap().next().is_none());

    // A prepared clone stays clean of Loom state dirs across the refusal:
    // prepare once, then refuse on the blocked base and re-check the tree.
    std::fs::remove_file(&blocker).unwrap();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let error = repository::prepare_with_pr_lookup(&f.root, &f.args, &lookup, &blocked)
        .unwrap_err()
        .to_string();
    assert!(error.contains(SEAT_TEMP_UNWRITABLE_REASON), "{error}");
    for entry in std::fs::read_dir(&repo).unwrap().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with("loom-forge-")
                && !name.starts_with("loom-write-scope")
                && !name.starts_with("tmp"),
            "no Loom state or temp directory may appear in the clone: {name}"
        );
    }
    // No probe residue is left behind in a writable base either.
    let writable = f._temp.path().join("tmp");
    std::fs::create_dir(&writable).unwrap();
    repository::prepare_with_pr_lookup(&f.root, &f.args, &lookup, &writable).unwrap();
    let residue: Vec<String> = std::fs::read_dir(&writable)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(residue, Vec::<String>::new(), "the preflight cleans up after itself");
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn unpushed_and_detached_commits_survive_refused_reuse() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    git(&repo, &["switch", "-c", "issue-3"]);
    std::fs::write(repo.join("fixture"), "unpushed").unwrap();
    git(&repo, &["commit", "-am", "unpublished"]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);
    // A branch names the work and preparation never moves a branch: a new
    // step on the same issue resumes its own unpublished tip (#14030).
    f.args.branch = Some("issue-3".into());
    f.prepare().unwrap();
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), tip);
    // A step for a different issue proceeds and leaves the branch untouched.
    f.args.branch = Some("issue-4".into());
    f.prepare().unwrap();
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), tip);
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), git(&repo, &["rev-parse", "issue-4"]));
    // With no requested branch the dispatch detaches to the base; the
    // branch keeps carrying the work.
    f.args.branch = None;
    f.prepare().unwrap();
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), tip);
    // Work no longer named by a branch still refuses (a detached HEAD could
    // be detached away from): the refusal preserves it, names the leftover
    // unpublished branch and the exact command that clears it.
    f.args.branch = Some("issue-3".into());
    f.prepare().unwrap();
    std::fs::write(repo.join("fixture"), "more").unwrap();
    git(&repo, &["commit", "-am", "more-unpublished"]);
    git(&repo, &["switch", "-c", "strand"]);
    std::fs::write(repo.join("fixture"), "stranded").unwrap();
    git(&repo, &["commit", "-am", "stranded"]);
    git(&repo, &["switch", "--detach"]);
    git(&repo, &["branch", "-D", "strand"]);
    let stranded_tip = git(&repo, &["rev-parse", "HEAD"]);
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("unpushed"), "{error}");
    assert!(error.contains("detached"), "{error}");
    assert!(error.contains("issue-3"), "{error}");
    assert!(error.contains("accounts session recover fixture --publish"), "{error}");
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), stranded_tip);
}

/// A clean linked worktree a contained step created under the clone
/// (#14122): invisible to both the dirty check and the detached-HEAD scan,
/// yet holding exactly the branch the next preparation switches to.
fn linked_worktree_holding(repo: &Path, worktree: &Path, branch: &str) {
    git(repo, &["switch", "-c", branch]);
    std::fs::write(repo.join("fixture"), "held").unwrap();
    git(repo, &["commit", "-am", "held"]);
    git(repo, &["switch", "--detach", "main"]);
    git(repo, &["worktree", "add", worktree.to_str().unwrap(), branch]);
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_clean_linked_worktree_holding_the_branch_refuses_and_names_the_cure() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let worktree = f.root.join("issue-9");
    linked_worktree_holding(&repo, &worktree, "feature/issue-9");
    // A step for another issue proceeds: only the held branch refuses.
    f.args.branch = Some("feature/issue-10".into());
    f.prepare().unwrap();
    // The held branch itself refuses with the holder, the branch and both
    // recovery commands named, and the hold is left untouched.
    f.args.branch = Some("feature/issue-9".into());
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("linked worktree"), "{error}");
    assert!(error.contains(worktree.to_str().unwrap()), "{error}");
    assert!(error.contains("feature/issue-9"), "{error}");
    assert!(error.contains("recover fixture --discard --branch feature/issue-9"), "{error}");
    assert!(error.contains("recover fixture --publish"), "{error}");
    assert!(worktree.exists());
    // The named cure clears an unpublished hold: the discard removes the
    // holding worktree and the branch, and the next preparation proceeds.
    let mut recover = recover_args(&f.remote);
    recover.discard = true;
    recover.branch = vec!["feature/issue-9".into()];
    let out = repository::recover(&f.root, &recover).unwrap();
    assert_eq!(out.discarded, vec!["feature/issue-9".to_owned()]);
    assert!(!worktree.exists());
    let revision = f.prepare().unwrap();
    assert_eq!(revision, git(&f.remote, &["rev-parse", "HEAD"]));
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_published_branch_held_by_a_worktree_names_the_hand_cure() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let worktree = f.root.join("issue-9");
    linked_worktree_holding(&repo, &worktree, "feature/issue-9");
    // Publishing the branch (the real recover verb) preserves its commits on
    // origin but clears nothing: the hold survives, and the refusal no longer
    // names a discard — recovery never deletes a published branch, so the
    // only cure is removing the worktree by hand.
    let mut recover = recover_args(&f.remote);
    recover.publish = true;
    let out = repository::recover(&f.root, &recover).unwrap();
    assert_eq!(out.published, vec!["feature/issue-9".to_owned()]);
    let mut args = recover_args(&f.remote);
    args.publish = true;
    let noop = repository::recover(&f.root, &args).unwrap();
    assert!(noop.published.is_empty(), "the branch is no longer unpublished");
    f.args.branch = Some("feature/issue-9".into());
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("linked worktree"), "{error}");
    assert!(error.contains(worktree.to_str().unwrap()), "{error}");
    assert!(error.contains("worktree remove"), "{error}");
    assert!(error.contains("accounts session attach fixture"), "{error}");
    assert!(!error.contains("--discard --branch"), "{error}");
    assert!(worktree.exists());
    // The hand cure unwedges: the clean worktree carries nothing the branch
    // ref does not, so removing it releases the hold losslessly.
    git(&repo, &["worktree", "remove", worktree.to_str().unwrap()]);
    f.prepare().unwrap();
    assert_eq!(
        git(&repo, &["rev-parse", "feature/issue-9"]),
        git(&f.remote, &["rev-parse", "feature/issue-9"])
    );
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn unpublished_commits_in_one_clone_do_not_block_another_clone_or_branch() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    git(&repo, &["switch", "-c", "issue-3"]);
    std::fs::write(repo.join("fixture"), "unpushed").unwrap();
    git(&repo, &["commit", "-am", "unpublished"]);
    let tip = git(&repo, &["rev-parse", "issue-3"]);
    // A second registered repository of the same account clones and
    // prepares independently of the primary's unpublished work (#14030).
    let additional = repository::PrepareArgs {
        account: "fixture".into(),
        repository: f.remote.to_string_lossy().into_owned(),
        base: "main".into(),
        container_id: "test-container".into(),
        branch: Some("feature/issue-9".into()),
        slug: Some("owner-repo-12345678".into()),
        mirror_objects: None,
    };
    let add = repository::prepare(&f.root, &additional).unwrap().revision;
    assert!(!add.is_empty());
    // Unpublished commits on one branch of the additional clone do not
    // block re-preparing it for its own branch, nor the primary at all.
    let clone = f.root.join("work").join("owner-repo-12345678");
    git(&clone, &["switch", "-c", "other-unpushed"]);
    std::fs::write(clone.join("fixture"), "other").unwrap();
    git(&clone, &["commit", "-am", "other-unpublished"]);
    f.args.branch = Some("issue-4".into());
    f.prepare().unwrap();
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), tip);
    repository::prepare(&f.root, &additional).unwrap();
    assert_eq!(
        git(&clone, &["rev-parse", "feature/issue-9"]),
        add,
        "the additional clone resumes its own branch"
    );
}

/// Fallible git probe for assertions on ref existence (`test_git_helpers::run`
/// panics on failure).
fn git_ok(dir: &Path, args: &[&str]) -> bool {
    crate::test_git_helpers::git_out(dir, args).status.success()
}

fn recover_args(remote: &Path) -> repository::RecoverArgs {
    repository::RecoverArgs {
        account: "fixture".into(),
        repository: remote.to_string_lossy().into_owned(),
        base: "main".into(),
        publish: false,
        discard: false,
        issue: None,
        branch: Vec::new(),
        worktree: Vec::new(),
        validate_worktrees: false,
        slug: None,
    }
}

/// PR-fetch residue (`refs/<name>`, `refs/remotes/<name>`) at `tip`: the
/// shape that makes Git shorten every abbreviated lookup of
/// `refs/heads/<name>` to `heads/<name>` (#15027). Neither ref lives under
/// `refs/heads`, so no branch is created.
fn add_residue(repo: &Path, name: &str, tip: &str) {
    git(repo, &["update-ref", &format!("refs/{name}"), tip]);
    git(repo, &["update-ref", &format!("refs/remotes/{name}"), tip]);
}

/// Two unpublished branches (one ahead each) with the root checkout
/// detached at the base, and the base revision.
fn two_unpublished_branches() -> (RepoFixture, PathBuf, String, String) {
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let base = git(&repo, &["rev-parse", "origin/main"]);
    let branch = |name: &str, content: &str, repo: &Path| {
        git(repo, &["switch", "-c", name]);
        std::fs::write(repo.join("fixture"), content).unwrap();
        git(repo, &["commit", "-am", content]);
        let tip = git(repo, &["rev-parse", name]);
        git(repo, &["switch", "--detach", &base]);
        tip
    };
    let issue3 = branch("issue-3", "first", &repo);
    let issue4 = branch("issue-4", "second", &repo);
    (f, repo, issue3, issue4)
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_lists_unpublished_branches_and_stranded_detached_work() {
    let _fork = fork_guard();
    let (f, repo, issue3, issue4) = two_unpublished_branches();
    let list = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert!(list.cloned);
    assert_eq!(
        list.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("issue-3", 1), ("issue-4", 1)]
    );
    assert!(list.published.is_empty() && list.discarded.is_empty());
    assert!(list.ignored.is_empty() && list.detached.is_empty());
    // Detached, unnamed work is reported (never touched) by the listing.
    git(&repo, &["switch", "-c", "strand"]);
    std::fs::write(repo.join("fixture"), "stranded").unwrap();
    git(&repo, &["commit", "-am", "stranded"]);
    let stranded = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["switch", "--detach"]);
    git(&repo, &["branch", "-D", "strand"]);
    let list = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(list.detached.len(), 1);
    assert_eq!(list.detached[0].revision, stranded);
    assert_eq!(list.detached[0].ahead, 1);
    // The detached tip is preserved exactly (nothing was reset).
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), stranded);
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
    // A clone the account never materialized reports cloned=false.
    let mut absent = recover_args(&f.remote);
    absent.slug = Some("owner-other-12345678".into());
    let list = repository::recover(&f.root, &absent).unwrap();
    assert!(!list.cloned);
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_publishes_scoped_branches_and_leaves_others_unpublished() {
    let _fork = fork_guard();
    let (f, repo, issue3, issue4) = two_unpublished_branches();
    let mut args = recover_args(&f.remote);
    args.publish = true;
    args.branch = vec!["issue-3".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.published, vec!["issue-3".to_owned()]);
    // The remote carries the branch now, and the listing agrees.
    assert_eq!(git(&f.remote, &["rev-parse", "issue-3"]), issue3);
    assert_eq!(
        out.branches
            .iter()
            .map(|b| b.branch.as_str())
            .collect::<Vec<_>>(),
        vec!["issue-4"]
    );
    // issue-4 was never touched: still unpublished at its own tip.
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
    // Publishing an absent branch is ignored, not an error.
    args.branch = vec!["absent".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.ignored, vec!["absent".to_owned()]);
    assert!(out.published.is_empty());
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_publish_reports_divergence_and_preserves_both_tips() {
    let _fork = fork_guard();
    let (f, repo, local_tip, _) = two_unpublished_branches();
    git(&f.remote, &["switch", "-c", "issue-3"]);
    git(&f.remote, &["commit", "--allow-empty", "-m", "remote work"]);
    let remote_tip = git(&f.remote, &["rev-parse", "HEAD"]);
    git(&f.remote, &["switch", "main"]);

    let mut args = recover_args(&f.remote);
    args.publish = true;
    args.branch = vec!["issue-3".into()];
    // The refusal names the clone it stopped (#17868).
    let refusal = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert_eq!(
        refusal,
        format!(
            "{}: workspace Git push failed (exit status: 1, cause: non-fast-forward); work is \
             retained for recovery",
            repo.display()
        )
    );
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), local_tip);
    assert_eq!(git(&f.remote, &["rev-parse", "issue-3"]), remote_tip);
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_discard_requires_a_scope_and_only_touches_named_branches() {
    let _fork = fork_guard();
    let (f, repo, _issue3, issue4) = two_unpublished_branches();
    let mut args = recover_args(&f.remote);
    args.discard = true;
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("scope"), "{error}");
    // Nothing was discarded without a scope.
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/issue-3"]));
    // Only the named branch is discarded.
    args.branch = vec!["issue-3".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.discarded, vec!["issue-3".to_owned()]);
    assert!(!git_ok(&repo, &["show-ref", "--verify", "refs/heads/issue-3"]));
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
    // A published branch (and an absent one) is ignored: a discard never
    // deletes a branch it was not named for, nor one carrying no unpublished
    // commits.
    args.branch = vec!["main".into(), "ghost".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.ignored, vec!["ghost".to_owned(), "main".to_owned()]);
    assert!(out.discarded.is_empty());
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/main"]));
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_discard_moves_the_checkout_and_removes_a_holding_worktree() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let base = git(&repo, &["rev-parse", "origin/main"]);
    // A branch held by the main checkout.
    git(&repo, &["switch", "-c", "held"]);
    std::fs::write(repo.join("fixture"), "held").unwrap();
    git(&repo, &["commit", "-am", "held"]);
    // A branch held by a linked worktree.
    let worktree = f.root.join("issue-5");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-held",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::write(worktree.join("fixture"), "wt-held").unwrap();
    git(&worktree, &["add", "."]);
    git(&worktree, &["commit", "-am", "wt-held"]);
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.branch = vec!["held".into(), "wt-held".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.discarded.len(), 2);
    assert!(!git_ok(&repo, &["show-ref", "--verify", "refs/heads/held"]));
    assert!(!git_ok(&repo, &["show-ref", "--verify", "refs/heads/wt-held"]));
    // The main checkout was moved to the base on origin, not left stranded.
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), base);
    assert!(!worktree.exists(), "the holding worktree was removed");
    // A dirty worktree holding a discarded branch refuses before any
    // mutation.
    let dirty = f.root.join("issue-6");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "dirty-holder",
            dirty.to_str().unwrap(),
        ],
    );
    std::fs::write(dirty.join("fixture"), "committed").unwrap();
    git(&dirty, &["add", "."]);
    git(&dirty, &["commit", "-am", "committed"]);
    std::fs::write(dirty.join("untracked"), "keep").unwrap();
    args.branch = vec!["dirty-holder".into()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("uncommitted"), "{error}");
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/dirty-holder"]));
    assert!(dirty.join("untracked").exists());
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_discard_refuses_a_dirty_main_checkout_holding_the_branch() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    // The main checkout holds the branch — where `prepare` itself leaves it —
    // with uncommitted work on top.
    git(&repo, &["switch", "-c", "held-dirty"]);
    std::fs::write(repo.join("fixture"), "committed").unwrap();
    git(&repo, &["commit", "-am", "committed"]);
    std::fs::write(repo.join("untracked"), "keep").unwrap();
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.branch = vec!["held-dirty".into()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("main checkout"), "{error}");
    assert!(error.contains("uncommitted"), "{error}");
    // The branch, the checkout, and the uncommitted work are all untouched:
    // no half-done discard.
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/held-dirty"]));
    assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "held-dirty");
    assert!(repo.join("untracked").exists());
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_discard_resolves_the_base_before_mutating_any_holder() {
    let _fork = fork_guard();
    let (f, repo, _issue3, _issue4) = two_unpublished_branches();
    // A linked worktree holds the branch that sorts first, so the old code
    // removed it before the main checkout's unresolvable base failed.
    let worktree = f.root.join("issue-7");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "aaa-wt",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::write(worktree.join("fixture"), "aaa-wt").unwrap();
    git(&worktree, &["add", "."]);
    git(&worktree, &["commit", "-am", "aaa-wt"]);
    // The main checkout holds the other discarded branch.
    git(&repo, &["switch", "issue-3"]);
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.base = "no-such-base".into();
    args.branch = vec!["issue-3".into(), "aaa-wt".into()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("base"), "{error}");
    // Neither holder was touched: the base resolves before the first mutation.
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/issue-3"]));
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/aaa-wt"]));
    assert!(worktree.exists(), "the holding worktree was not removed");
    assert_eq!(git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]), "issue-3");
}

/// PR-fetch residue at an unpublished branch's tip must not break the
/// recover listing: the shadowed branch keeps its true name and ahead
/// count, and the residue refs are left exactly where they were (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_lists_residue_shadowed_branches_by_their_true_names() {
    let _fork = fork_guard();
    let (f, repo, issue3, issue4) = two_unpublished_branches();
    add_residue(&repo, "issue-3", &issue3);
    let list = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(
        list.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("issue-3", 1), ("issue-4", 1)]
    );
    assert!(list.ignored.is_empty());
    assert_eq!(git(&repo, &["rev-parse", "refs/issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "refs/remotes/issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
}

/// A branch literally named `heads/topic` is reported (and scoped) as
/// `heads/topic` under `refs/topic` residue, never shortened further (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_literal_heads_prefixed_branch_keeps_its_name_under_residue() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let base = git(&repo, &["rev-parse", "origin/main"]);
    git(&repo, &["switch", "-c", "heads/topic"]);
    std::fs::write(repo.join("fixture"), "literal").unwrap();
    git(&repo, &["commit", "-am", "literal"]);
    let tip = git(&repo, &["rev-parse", "refs/heads/heads/topic"]);
    git(&repo, &["switch", "--detach", &base]);
    add_residue(&repo, "topic", &tip);
    let list = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(
        list.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("heads/topic", 1)]
    );
    let mut scoped = recover_args(&f.remote);
    scoped.branch = vec!["heads/topic".into()];
    let out = repository::recover(&f.root, &scoped).unwrap();
    assert!(out.ignored.is_empty());
    assert_eq!(git(&repo, &["rev-parse", "refs/topic"]), tip);
}

/// A scoped `--publish` must reach the shadowed branch instead of ignoring
/// it, and never disturb the residue refs (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_publishes_a_residue_shadowed_scoped_branch() {
    let _fork = fork_guard();
    let (f, repo, issue3, _issue4) = two_unpublished_branches();
    add_residue(&repo, "issue-3", &issue3);
    let mut args = recover_args(&f.remote);
    args.publish = true;
    args.branch = vec!["issue-3".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.published, vec!["issue-3".to_owned()]);
    assert!(out.ignored.is_empty());
    assert_eq!(git(&f.remote, &["rev-parse", "refs/heads/issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "refs/issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "refs/remotes/issue-3"]), issue3);
}

/// `recover --discard` on a residue-shadowed branch held by the main
/// checkout: the holder is found by the branch's true name, moved to the
/// base, and the branch deleted — while the residue refs survive (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_discards_a_residue_shadowed_branch_held_by_the_main_checkout() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    git(&repo, &["switch", "-c", "pr344"]);
    std::fs::write(repo.join("fixture"), "unpublished").unwrap();
    git(&repo, &["commit", "-am", "unpublished"]);
    let tip = git(&repo, &["rev-parse", "refs/heads/pr344"]);
    add_residue(&repo, "pr344", &tip);
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.branch = vec!["pr344".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.discarded, vec!["pr344".to_owned()]);
    assert!(!git_ok(&repo, &["show-ref", "--verify", "refs/heads/pr344"]));
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), git(&repo, &["rev-parse", "origin/main"]));
    assert_eq!(git(&repo, &["rev-parse", "refs/pr344"]), tip);
    assert_eq!(git(&repo, &["rev-parse", "refs/remotes/pr344"]), tip);
}

/// Residue-shadowed holders keep working both ways: a clean linked worktree
/// is removed by its branch's true name, and a dirty one is reported under
/// that name and still refuses the discard before any mutation (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_discards_a_residue_shadowed_holder_and_reports_dirty_ones_by_true_name() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let holder = f.root.join("issue-344");
    git(&repo, &["worktree", "add", "-b", "pr344", holder.to_str().unwrap()]);
    std::fs::write(holder.join("fixture"), "held").unwrap();
    git(&holder, &["add", "."]);
    git(&holder, &["commit", "-am", "held"]);
    let tip = git(&repo, &["rev-parse", "refs/heads/pr344"]);
    let dirty = f.root.join("issue-345");
    git(&repo, &["worktree", "add", "-b", "pr345", dirty.to_str().unwrap()]);
    std::fs::write(dirty.join("fixture"), "committed").unwrap();
    git(&dirty, &["add", "."]);
    git(&dirty, &["commit", "-am", "committed"]);
    let dirty_tip = git(&repo, &["rev-parse", "refs/heads/pr345"]);
    std::fs::write(dirty.join("untracked"), "keep").unwrap();
    add_residue(&repo, "pr344", &tip);
    add_residue(&repo, "pr345", &dirty_tip);
    let list = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(list.dirty_worktrees.len(), 1);
    assert_eq!(list.dirty_worktrees[0].branch.as_deref(), Some("pr345"));
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.branch = vec!["pr344".into()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.discarded, vec!["pr344".to_owned()]);
    assert!(!holder.exists(), "the clean shadowed holder was removed");
    assert!(!git_ok(&repo, &["show-ref", "--verify", "refs/heads/pr344"]));
    args.branch = vec!["pr345".into()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("uncommitted"), "{error}");
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/pr345"]));
    assert!(dirty.join("untracked").exists());
    assert_eq!(git(&repo, &["rev-parse", "refs/pr344"]), tip);
    assert_eq!(git(&repo, &["rev-parse", "refs/remotes/pr345"]), dirty_tip);
}

/// `prepare` must find — and reap — a finished-PR worktree whose branch is
/// residue-shadowed, passing the true branch name to the PR lookup (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn prepare_reaps_a_finished_pr_worktree_on_a_residue_shadowed_branch() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let holder = f.root.join("issue-344");
    git(&repo, &["worktree", "add", "-b", "pr344", holder.to_str().unwrap()]);
    let tip = git(&repo, &["rev-parse", "refs/heads/pr344"]);
    add_residue(&repo, "pr344", &tip);
    let outcome = repository::prepare_with_pr_lookup(
        &f.root,
        &f.args,
        &|_, _, branch, _| branch == "pr344",
        &temp_base(),
    )
    .unwrap();
    assert_eq!(outcome.reaped, vec![holder.to_string_lossy().to_string()]);
    assert!(!holder.exists(), "the shadowed finished-PR worktree was reaped");
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/pr344"]));
    assert_eq!(git(&repo, &["rev-parse", "refs/pr344"]), tip);
    assert_eq!(git(&repo, &["rev-parse", "refs/remotes/pr344"]), tip);
}

/// `holding_worktree` resolves a residue-shadowed holder by the branch's
/// true name, so a preparation refusing on it names the cure (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn holding_worktree_finds_a_residue_shadowed_holder() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let holder = f.root.join("issue-344");
    git(&repo, &["worktree", "add", "-b", "pr344", holder.to_str().unwrap()]);
    let tip = git(&repo, &["rev-parse", "refs/heads/pr344"]);
    add_residue(&repo, "pr344", &tip);
    assert_eq!(repository::holding_worktree(&repo, "pr344").unwrap(), Some(holder));
}

/// `current_branch` reads the true name of a residue-shadowed checkout and
/// answers `None` exactly when detached (#15027).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn current_branch_reads_true_names_under_residue() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    // `prepare` without a branch leaves the main checkout detached at the base.
    assert_eq!(repository::current_branch(&repo).unwrap(), None);
    let holder = f.root.join("issue-344");
    git(&repo, &["worktree", "add", "-b", "pr344", holder.to_str().unwrap()]);
    let tip = git(&repo, &["rev-parse", "refs/heads/pr344"]);
    add_residue(&repo, "pr344", &tip);
    assert_eq!(repository::current_branch(&holder).unwrap().as_deref(), Some("pr344"));
    // A literal heads-prefixed branch keeps that name under `refs/topic`
    // residue.
    git(&repo, &["switch", "-c", "heads/topic"]);
    add_residue(&repo, "topic", &git(&repo, &["rev-parse", "refs/heads/heads/topic"]));
    assert_eq!(repository::current_branch(&repo).unwrap().as_deref(), Some("heads/topic"));
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_refuses_an_unknown_clone_identity() {
    let _fork = fork_guard();
    let (f, _repo, _issue3, _issue4) = two_unpublished_branches();
    let mut args = recover_args(&f.remote);
    args.account = "mallory".into();
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("identity mismatch"), "{error}");
}

#[test]
fn mismatched_identity_unknown_work_and_alternates_are_refused() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    f.args.repository.push_str("-other");
    assert!(f
        .prepare()
        .unwrap_err()
        .to_string()
        .contains("identity mismatch"));
    f.args.repository.truncate(f.args.repository.len() - 6);
    std::fs::write(f.root.join("repo/.git/objects/info/alternates"), "/host/objects").unwrap();
    assert!(f
        .prepare()
        .unwrap_err()
        .to_string()
        .contains("private Git objects"));
    let unknown = tempfile::tempdir().unwrap();
    std::fs::write(unknown.path().join("precious"), "keep").unwrap();
    assert!(repository::prepare(unknown.path(), &f.args)
        .unwrap_err()
        .to_string()
        .contains("nonempty"));
    assert!(unknown.path().join("precious").exists());
}

#[test]
fn https_remote_rejects_credentials_and_unsupported_transports() {
    assert!(repository_url("https://github.com/rjwalters/loom.git").is_ok());
    for url in [
        "https://token@github.com/a/b",
        "https://github.com/a/b?token=x",
        "https://github.com/a/b#x",
        "file:///tmp/repo",
        "ssh://git@github.com/a/b",
        "/tmp/repo",
        "https://github.com/",
    ] {
        assert!(repository_url(url).is_err(), "accepted {url}");
    }
}

#[test]
fn daemon_owned_gh_config_dir_under_a_checkout_is_not_recorded() {
    let ws = tempfile::tempdir().expect("tempdir");
    let dir = crate::credential_preflight::github_app_gh_config_dir(ws.path());
    std::fs::create_dir_all(&dir).expect("app dir");
    std::fs::create_dir_all(ws.path().join(".git")).expect("daemon checkout");
    assert!(matches!(
        lifecycle::resolve_gh_config_with(ws.path(), Some(dir.into_os_string()), None, None),
        Ok(None)
    ));
}

#[test]
fn a_per_owner_daemon_gh_config_dir_under_a_checkout_is_not_recorded() {
    let ws = tempfile::tempdir().expect("tempdir");
    let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(ws.path(), "org");
    std::fs::create_dir_all(&dir).expect("owner dir");
    std::fs::create_dir_all(ws.path().join(".git")).expect("daemon checkout");
    assert!(matches!(
        lifecycle::resolve_gh_config_with(ws.path(), Some(dir.into_os_string()), None, None),
        Ok(None)
    ));
}

#[test]
fn a_symlinked_spelling_of_the_daemon_owned_gh_config_dir_is_not_recorded() {
    use std::os::unix::fs::symlink;
    let ws = tempfile::tempdir().expect("tempdir");
    let dir = crate::credential_preflight::github_app_gh_config_dir(ws.path());
    std::fs::create_dir_all(&dir).expect("app dir");
    symlink(&dir, ws.path().join("linked-gh-config")).expect("symlink");
    let linked = ws.path().join("linked-gh-config");
    assert!(matches!(
        lifecycle::resolve_gh_config_with(ws.path(), Some(linked.into_os_string()), None, None),
        Ok(None)
    ));
}

#[test]
fn a_gh_config_dir_under_a_checkout_the_daemon_does_not_own_is_refused() {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(ws.path().join(".git")).expect("checkout");
    let dir = ws.path().join("credentials/gh");
    std::fs::create_dir_all(&dir).expect("gh dir");
    let error =
        lifecycle::resolve_gh_config_with(ws.path(), Some(dir.into_os_string()), None, None)
            .expect_err("a foreign dir under a checkout must be refused");
    assert!(error
        .to_string()
        .contains("forge credentials must be outside every repository/worktree"));
}

#[test]
fn a_home_default_gh_dir_under_a_checkout_is_refused() {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(ws.path().join(".git")).expect("checkout");
    let home_default = ws.path().join(".config/gh");
    std::fs::create_dir_all(&home_default).expect("gh dir");
    let error = lifecycle::resolve_gh_config_with(ws.path(), None, Some(home_default), None)
        .expect_err("the home-default dir under a checkout must be refused");
    assert!(error
        .to_string()
        .contains("forge credentials must be outside every repository/worktree"));
}

#[test]
fn a_gh_config_dir_outside_every_checkout_is_recorded() {
    let ws = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let dir = elsewhere.path().join("gh");
    std::fs::create_dir_all(&dir).expect("gh dir");
    assert_eq!(
        lifecycle::resolve_gh_config_with(
            ws.path(),
            Some(dir.clone().into_os_string()),
            None,
            None
        )
        .expect("an ordinary dir is recorded"),
        Some(dir.canonicalize().expect("canonical"))
    );
}

#[test]
fn the_primary_workspace_app_dir_is_not_recorded_for_a_distinct_acting_checkout() {
    let primary = tempfile::tempdir().expect("tempdir");
    let acting = tempfile::tempdir().expect("tempdir");
    let dir = crate::credential_preflight::github_app_gh_config_dir(primary.path());
    std::fs::create_dir_all(&dir).expect("app dir");
    std::fs::create_dir_all(primary.path().join(".git")).expect("daemon checkout");
    std::fs::create_dir_all(acting.path().join(".git")).expect("acting checkout");
    let primary_root = Some(primary.path().to_path_buf());
    assert!(matches!(
        lifecycle::resolve_gh_config_with(
            acting.path(),
            Some(dir.clone().into_os_string()),
            None,
            primary_root
        ),
        Ok(None)
    ));
    // Without the primary root the acting checkout does not own it: refused.
    assert!(lifecycle::resolve_gh_config_with(
        acting.path(),
        Some(dir.into_os_string()),
        None,
        None
    )
    .is_err());
}

#[test]
fn an_aliased_app_dir_location_is_not_recorded() {
    use std::os::unix::fs::symlink;
    let ws = tempfile::tempdir().expect("tempdir");
    let real = ws.path().join("real-gh-config");
    std::fs::create_dir_all(&real).expect("real dir");
    std::fs::create_dir_all(ws.path().join(".loom")).expect(".loom");
    symlink(&real, ws.path().join(".loom/gh-config")).expect("symlink");
    std::fs::create_dir_all(ws.path().join(".git")).expect("checkout");
    let dir = crate::credential_preflight::github_app_gh_config_dir(ws.path());
    assert!(matches!(
        lifecycle::resolve_gh_config_with(ws.path(), Some(dir.into_os_string()), None, None),
        Ok(None)
    ));
}

#[test]
fn an_unrelated_dir_under_the_primary_checkout_is_still_refused() {
    let primary = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(primary.path().join(".git")).expect("checkout");
    let dir = primary.path().join("credentials/gh");
    std::fs::create_dir_all(&dir).expect("gh dir");
    assert!(lifecycle::resolve_gh_config_with(
        primary.path(),
        Some(dir.into_os_string()),
        None,
        Some(primary.path().to_path_buf())
    )
    .is_err());
}

fn config() -> Config {
    Config {
        schema_version: 1,
        account: "account".into(),
        container: "session".into(),
        engine: "engine".into(),
        docker_desktop: false,
        repository: "https://forge.example/a/b.git".into(),
        base: "main".into(),
        repositories: vec![],
        volume: "private-volume".into(),
        profile: "/external/account".into(),
        gh_config: None,
        gh_gateway: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    }
}

#[test]
fn actual_mounts_privilege_and_volume_driver_options_are_enforced() {
    let config = config();
    let mut good = serde_json::json!({
        "Config": {"Labels": {"loom.workspace-mode": MODE, "loom.account": config.account, "loom.repository": config.repository, "loom.workspace": REPO}, "User":"1000:1000", "Entrypoint":["/usr/bin/tini"], "Cmd":["--","/bin/sleep","infinity"]},
        "HostConfig": {"Privileged":false,"ReadonlyRootfs":true,"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"]},
        "Mounts":[{"Destination":ROOT,"Type":"volume","Name":config.volume,"RW":true}, {"Destination":PROFILE,"Type":"bind","Source":config.profile,"RW":true}]
    });
    // Every profile control file is bound read-only over its own canonical
    // path (issue #8839): that mount point is what makes the hook registration
    // and Codex's trust state unwritable, unremovable and unrenameable from
    // inside the session, while `auth.json` beside them stays writable.
    for name in bundle::PROFILE_CONTROLS {
        good["Mounts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "Destination": bundle::control_destination(name),
                "Type": "bind",
                "Source": config.profile.join(name),
                "RW": false,
            }));
    }
    let good = good;
    docker::validate_settings(&config, &good).unwrap();
    // Dropping ANY one of them, or re-admitting it read-write, is refused:
    // either shape hands the registration back to the worker.
    for index in 2..2 + bundle::PROFILE_CONTROLS.len() {
        let mut missing = good.clone();
        missing["Mounts"].as_array_mut().unwrap().remove(index);
        assert!(
            docker::validate_settings(&config, &missing).is_err(),
            "a session missing control mount {index} was accepted"
        );
        let mut writable = good.clone();
        writable["Mounts"][index]["RW"] = true.into();
        assert!(
            docker::validate_settings(&config, &writable).is_err(),
            "a writable control mount {index} was accepted"
        );
        // A bind that lands on the right path from the WRONG source is refused
        // too, so a decoy file cannot stand in for the canonical one.
        let mut decoy = good.clone();
        decoy["Mounts"][index]["Source"] = "/tmp/decoy".into();
        assert!(docker::validate_settings(&config, &decoy).is_err());
    }
    // A session created before this protection (the profile directory bound
    // read-write and nothing else) is refused rather than silently reused.
    let mut legacy = good.clone();
    legacy["Mounts"].as_array_mut().unwrap().truncate(2);
    assert!(docker::validate_settings(&config, &legacy).is_err());
    let mut bad = good.clone();
    bad["HostConfig"]["Privileged"] = true.into();
    assert!(docker::validate_settings(&config, &bad).is_err());
    let mut bad = good.clone();
    bad["HostConfig"]["CapAdd"] = serde_json::json!(["SYS_ADMIN"]);
    assert!(docker::validate_settings(&config, &bad).is_err());
    let mut bad = good.clone();
    bad["HostConfig"]["PidMode"] = "host".into();
    assert!(docker::validate_settings(&config, &bad).is_err());
    let mut bad = good.clone();
    bad["Mounts"][0]["Name"] = "peer-volume".into();
    assert!(docker::validate_settings(&config, &bad).is_err());
    let mut bad = good.clone();
    bad["Mounts"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"Destination":"/host","Type":"bind","Source":"/repo","RW":true}));
    assert!(docker::validate_settings(&config, &bad).is_err());
    let mut translated = good.clone();
    translated["Mounts"][1]["Source"] = format!("/host_mnt{}", config.profile.display()).into();
    assert!(docker::validate_settings(&config, &translated).is_err());
    let mut desktop = config.clone();
    desktop.docker_desktop = true;
    assert_eq!(
        docker::validate_settings(&desktop, &translated).is_ok(),
        cfg!(target_os = "macos")
    );
    translated["Mounts"][1]["Source"] = "/host_mnt/unrelated/account".into();
    assert!(docker::validate_settings(&desktop, &translated).is_err());
    let volume = serde_json::json!({"Driver":"local", "Options":null, "Labels":{"loom.account":config.account,"loom.repository":config.repository,"loom.profile":config.profile}});
    docker::validate_volume_settings(&config, &volume).unwrap();
    let mut bad = volume.clone();
    bad["Options"] = serde_json::json!({"type":"none","o":"bind","device":"/host/repo"});
    assert!(docker::validate_volume_settings(&config, &bad).is_err());
    let mut bad = volume;
    bad["Driver"] = "network-plugin".into();
    assert!(docker::validate_volume_settings(&config, &bad).is_err());
}

#[test]
fn symlinked_git_objects_and_refs_are_refused_without_modification() {
    let _fork = fork_guard();
    use std::os::unix::fs::symlink;
    for component in ["objects", "refs"] {
        let f = RepoFixture::new();
        f.prepare().unwrap();
        let source = f.root.join("repo/.git").join(component);
        let moved = f._temp.path().join(format!("outside-{component}"));
        std::fs::rename(&source, &moved).unwrap();
        symlink(&moved, &source).unwrap();
        assert!(f.prepare().unwrap_err().to_string().contains("symlinks"));
        assert!(moved.is_dir());
        assert!(std::fs::symlink_metadata(source)
            .unwrap()
            .file_type()
            .is_symlink());
    }
}

#[test]
#[serial_test::serial(private_workspace_fork)]
fn account_lease_is_exclusive_across_role_sweep_interactive_and_repo_claims() {
    let _fork = fork_guard();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("account-a");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let winners = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let barrier = barrier.clone();
            let winners = winners.clone();
            let dir = &dir;
            scope.spawn(move || {
                barrier.wait();
                let guard = lease::Lease::acquire(dir);
                if guard.is_ok() {
                    winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                barrier.wait();
                drop(guard);
            });
        }
        barrier.wait();
        barrier.wait();
    });
    assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
    let _a = reacquire(&dir);
    let _b = lease::Lease::acquire(&root.path().join("account-b")).unwrap();
    assert!(lease::Lease::acquire(&dir).is_err());
}

#[test]
#[serial_test::serial(private_workspace_fork)]
fn ambiguous_lease_is_durable_and_stopped_container_recovery_retains_last_owner() {
    let _fork = fork_guard();
    let root = tempfile::tempdir().unwrap();
    let lease = lease::Lease::acquire(root.path()).unwrap();
    let job = lease::Job {
        owner: "sweep-a".into(),
        kind: JobKind::Sweep,
        issue: Some(42),
        branch: Some("issue-42".into()),
        container_id: "old".into(),
        base_revision: "abc".into(),
        host_pid: 999_999,
        control: "d".repeat(64),
        repository: String::new(),
    };
    lease.begin(&job).unwrap();
    drop(lease);
    let lease = reacquire(root.path());
    assert_eq!(lease::read(root.path()).unwrap().unwrap().owner, "sweep-a");
    let config = Config {
        schema_version: 1,
        account: "a".into(),
        container: "unused".into(),
        engine: "engine".into(),
        docker_desktop: false,
        repository: "https://example.com/a/b".into(),
        base: "main".into(),
        repositories: vec![],
        volume: "volume".into(),
        profile: "/external/profile".into(),
        gh_config: None,
        gh_gateway: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    };
    assert!(lease
        .recover(&config, Some(&serde_json::json!({"Id":"new", "State":{"Running":false}})))
        .is_err());
    assert!(lease::read(root.path()).unwrap().is_some());
    lease
        .recover(&config, Some(&serde_json::json!({"Id":"old", "State":{"Running":false}})))
        .unwrap();
    assert!(lease::read(root.path()).unwrap().is_none());
    assert!(root.path().join("last-job.json").exists());
}

// ---- Multi-repository account storage (#10795) ----------------------------

#[test]
fn same_basename_under_different_owners_or_hosts_gets_distinct_paths() {
    let a = identify("https://forge.example/alice/tool").unwrap();
    let b = identify("https://forge.example/bob/tool").unwrap();
    let c = identify("https://other.example/alice/tool").unwrap();
    let slugs = [&a.slug, &b.slug, &c.slug];
    assert_eq!(slugs.iter().collect::<std::collections::HashSet<_>>().len(), 3, "{slugs:?}");
    // One repository, several spellings: one identity.
    let same = identify("https://FORGE.example/Alice/Tool.git").unwrap();
    assert_eq!((same.key, same.slug), (a.key.clone(), a.slug.clone()));
    assert!(same_repository(
        "https://forge.example/alice/tool/",
        "https://forge.example/alice/tool.git"
    ));
    assert!(!same_repository(
        "https://forge.example/alice/tool",
        "https://forge.example/bob/tool"
    ));
    // A forge under a path prefix keeps the whole path in its identity.
    let prefixed = identify("https://forge.example/git/alice/tool").unwrap();
    assert_ne!(prefixed.slug, a.slug);
    assert!(prefixed.slug.starts_with("alice-tool-"), "{}", prefixed.slug);
    assert!(a
        .slug
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)));
}

#[test]
fn unsafe_repository_identities_and_directory_names_are_refused() {
    for url in [
        "https://forge.example/a",
        "https://forge.example/../b",
        "https://forge.example/a/..",
        "https://forge.example/.hidden/b",
        "https://forge.example/-flag/b",
        "https://forge.example/a/b%2Fc",
        "ssh://git@forge.example/a/b",
        "https://user:secret@forge.example/a/b",
    ] {
        assert!(identify(url).is_err(), "accepted {url}");
    }
    let f = RepoFixture::new();
    f.prepare().unwrap();
    for slug in ["", "..", "../x", "a/b", ".hidden", "a..b"] {
        assert!(
            repository::prepare(&f.root, &f.additional_args("..", slug)).is_err(),
            "accepted {slug:?}"
        );
    }
}

impl RepoFixture {
    fn additional_args(&self, remote: &str, slug: &str) -> repository::PrepareArgs {
        repository::PrepareArgs {
            repository: remote.into(),
            slug: Some(slug.into()),
            ..self.args.clone_args()
        }
    }
    /// A second, independent upstream with its own content.
    fn second_remote(&self, name: &str) -> PathBuf {
        let remote = self._temp.path().join(name);
        std::fs::create_dir(&remote).unwrap();
        git(&remote, &["init", "-b", "main"]);
        configure(&remote);
        std::fs::write(remote.join("fixture"), name).unwrap();
        git(&remote, &["add", "."]);
        git(&remote, &["commit", "-m", name]);
        remote
    }
}

impl repository::PrepareArgs {
    fn clone_args(&self) -> Self {
        Self {
            account: self.account.clone(),
            repository: self.repository.clone(),
            base: self.base.clone(),
            container_id: self.container_id.clone(),
            branch: self.branch.clone(),
            slug: self.slug.clone(),
            mirror_objects: self.mirror_objects.clone(),
        }
    }
}

#[test]
fn two_repositories_share_one_volume_with_independent_roots_and_untouched_first_clone() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let (r1, r2) = (f.second_remote("one"), f.second_remote("two"));
    let (a, b) = (
        f.additional_args(&r1.to_string_lossy(), "o-one-11111111"),
        f.additional_args(&r2.to_string_lossy(), "o-two-22222222"),
    );
    let rev_a = repository::prepare(&f.root, &a).unwrap().revision;
    // Unfinished work in the first additional clone survives preparing the second.
    let first = f.root.join("work/o-one-11111111");
    std::fs::write(first.join("scratch"), "unfinished").unwrap();
    std::fs::write(first.join("fixture"), "edited").unwrap();
    let rev_b = repository::prepare(&f.root, &b).unwrap().revision;
    assert_ne!(rev_a, rev_b);
    assert_eq!(std::fs::read_to_string(first.join("scratch")).unwrap(), "unfinished");
    assert_eq!(std::fs::read_to_string(first.join("fixture")).unwrap(), "edited");
    let second = f.root.join("work/o-two-22222222");
    for (root, remote) in [
        (&first, &r1),
        (&second, &r2),
        (&f.root.join("repo"), &f.remote),
    ] {
        assert_eq!(
            git(root, &["rev-parse", "--show-toplevel"]),
            root.canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(git(root, &["remote", "get-url", "origin"]), remote.to_string_lossy());
        assert!(!root.join(".git/objects/info/alternates").exists());
    }
    // Re-preparing a dirty additional clone is refused, not cleaned.
    assert!(repository::prepare(&f.root, &a)
        .unwrap_err()
        .to_string()
        .contains("dirty"));
    // A repository can never be prepared under another repository's directory.
    let swapped = f.additional_args(&r2.to_string_lossy(), "o-one-11111111");
    assert!(repository::prepare(&f.root, &swapped)
        .unwrap_err()
        .to_string()
        .contains("mismatch"));
}

#[test]
fn additional_clone_requires_the_primary_and_real_directories() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    let r = f.second_remote("one");
    let args = f.additional_args(&r.to_string_lossy(), "o-one-11111111");
    assert!(repository::prepare(&f.root, &args).is_err(), "no primary prepared yet");
    assert!(!f.root.join("work/o-one-11111111").exists());
    f.prepare().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), f.root.join("work")).unwrap();
    assert!(repository::prepare(&f.root, &args)
        .unwrap_err()
        .to_string()
        .contains("real directory"));
    assert!(
        std::fs::read_dir(outside.path()).unwrap().next().is_none(),
        "nothing written through the link"
    );
}

#[test]
fn interrupted_clone_is_recoverable_and_never_ready() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let slug = "o-one-11111111";
    // A clone that fails leaves no ready path behind.
    let missing = f._temp.path().join("absent");
    let bad = f.additional_args(&missing.to_string_lossy(), slug);
    assert!(repository::prepare(&f.root, &bad).is_err());
    assert!(!f.root.join("work").join(slug).exists(), "a failed clone must not look ready");
    // A crashed earlier attempt left a half-written staging directory.
    let staging = f.root.join("work").join(format!(".cloning-{slug}"));
    std::fs::create_dir_all(staging.join("partial")).unwrap();
    std::fs::write(staging.join("partial/junk"), "x").unwrap();
    let r = f.second_remote("one");
    let good = f.additional_args(&r.to_string_lossy(), slug);
    // The failed attempt wrote its identity for ANOTHER url: refused, nothing reset.
    assert!(repository::prepare(&f.root, &good)
        .unwrap_err()
        .to_string()
        .contains("mismatch"));
    std::fs::remove_file(f.root.join("work/.identity").join(format!("{slug}.json"))).unwrap();
    let revision = repository::prepare(&f.root, &good).unwrap().revision;
    assert!(!staging.exists());
    assert_eq!(git(&f.root.join("work").join(slug), &["rev-parse", "HEAD"]), revision);
}

#[test]
fn firewalled_repositories_are_matched_by_forge_identity_in_any_spelling() {
    let id = identify("https://forge.example/Acme/Notebook").unwrap();
    let rec = |name: &str, remote: Option<&str>| vec![(name.to_owned(), remote.map(str::to_owned))];
    for remote in [
        "https://forge.example/acme/notebook",
        "https://forge.example/Acme/Notebook.git",
        "git@forge.example:acme/notebook.git",
        "ssh://git@forge.example/acme/notebook",
    ] {
        assert!(repository::firewalled(&id, &rec("anything", Some(remote))), "{remote}");
    }
    assert!(!repository::firewalled(
        &id,
        &rec("notebook", Some("https://forge.example/other/notebook"))
    ));
    assert!(!repository::firewalled(
        &id,
        &rec("loom", Some("https://forge.example/acme/loom"))
    ));
    // No usable remote: fail closed on the repository name.
    assert!(repository::firewalled(&id, &rec("Notebook", None)));
    assert!(!repository::firewalled(&id, &rec("loom", None)));
}

#[test]
fn legacy_single_repository_state_loads_and_resolves_to_the_unchanged_primary() {
    let legacy = serde_json::json!({
        "schema_version": 1, "account": "a", "container": "c", "engine": "e",
        "repository": "https://forge.example/o/primary", "base": "main",
        "volume": "v", "profile": "/p", "gh_config": null
    });
    let mut config: Config = serde_json::from_value(legacy.clone()).unwrap();
    assert!(config.repositories.is_empty());
    // Unmigrated state serializes exactly as before.
    assert_eq!(serde_json::to_value(&config).unwrap()["repositories"], serde_json::Value::Null);
    let primary = config.target(None).unwrap();
    assert_eq!((primary.path.as_str(), primary.slug), (REPO, None));
    assert_eq!(
        config
            .target(Some("https://forge.example/o/primary.git"))
            .unwrap(),
        config.primary()
    );
    let err = config
        .target(Some("https://forge.example/o/other"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("not registered") && err.contains("--private-clone"), "{err}");
    lifecycle_register(&mut config, "https://forge.example/o/other", "main").unwrap();
    let other = config
        .target(Some("https://forge.example/o/other"))
        .unwrap();
    assert!(other.path.starts_with("/workspace/work/o-other-"), "{}", other.path);
    assert_eq!(
        config.repository, "https://forge.example/o/primary",
        "primary identity is never rewritten"
    );
    // A base change for a configured repository is refused with recovery advice.
    let err = lifecycle_register(&mut config, "https://forge.example/o/other", "dev").unwrap_err();
    assert!(err.to_string().contains("resolve unfinished work"), "{err}");
    assert!(lifecycle_register(&mut config, "https://forge.example/o/primary", "dev").is_err());
}

fn lifecycle_register(config: &mut Config, repository: &str, base: &str) -> Result<()> {
    // No fleet store is configured for an empty workspace: the roster is empty.
    let workspace = tempfile::tempdir().unwrap();
    lifecycle::register(workspace.path(), config, repository, base)
}

#[test]
fn repository_bound_job_keeps_the_account_wide_exclusive_lease() {
    let _fork = fork_guard();
    let root = tempfile::tempdir().unwrap();
    let lease = lease::Lease::acquire(root.path()).unwrap();
    let job = |repository: &str| lease::Job {
        owner: "o".into(),
        kind: JobKind::Role,
        issue: None,
        branch: None,
        container_id: "a".repeat(64),
        base_revision: "r".into(),
        host_pid: 1,
        control: "c".repeat(64),
        repository: repository.into(),
    };
    lease.begin(&job("https://forge.example/o/other")).unwrap();
    assert_eq!(
        lease::read(root.path()).unwrap().unwrap().repository,
        "https://forge.example/o/other"
    );
    // A second job for a DIFFERENT clone of the same seat is excluded.
    assert!(lease::Lease::acquire(root.path())
        .err()
        .unwrap()
        .to_string()
        .contains("busy"));
    // A lease written before #10795 (no repository field) still reads: primary.
    let mut value = serde_json::to_value(job("")).unwrap();
    assert!(value.get("repository").is_none());
    value.as_object_mut().unwrap().remove("repository");
    std::fs::write(root.path().join("job.json"), serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(lease::read(root.path()).unwrap().unwrap().repository, "");
}

/// #14678: the seat-reclaim exec drives the in-volume verb directly — same
/// protocol envelope as `recover`, the account's resolved auth forwarded by
/// name on the child, and **no `prepare` step anywhere in argv**: the pass
/// must reach a dirty seat, which preparation would refuse.
#[test]
fn seat_reclaim_exec_drives_the_verb_without_any_preparation() {
    const SECRET: &str = "ghs_seatTESTONLY14678";
    let mut config = config();
    config.repository = "https://github.com/acme/widget".into();
    let argv = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let seen = argv.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        *seen.borrow_mut() = args.iter().map(|a| (*a).to_owned()).collect();
        Ok(serde_json::json!({
            "protocol": PROTOCOL,
            "outcome": {
                "worktrees_scanned": 1,
                "worktrees_removed": 0,
                "worktrees_failed": 0,
                "preserved": ["PR still open"],
                "bytes": 0,
                "scratch_removed": 0,
                "scratch_scanned": 0,
                "scratch_bytes": 0,
            }
        })
        .to_string())
    }));
    let ws = forge_auth::published_owner_workspace("acme");
    let resolved =
        forge_auth::ExecAuth::resolve_with(ws.path(), &config.repository, &|_| None, &|_| {
            Some(SECRET.into())
        });
    let outcome =
        docker::seat_reclaim(&config, 86_400, 604_800, 2_592_000, 3_600, &resolved).unwrap();
    assert_eq!(outcome.worktrees_scanned, 1);
    assert_eq!(outcome.preserved, vec!["PR still open".to_string()]);

    let args = argv.borrow().clone();
    let joined = args.join(" ");
    assert!(joined.contains("private-workspace seat-reclaim"), "{args:?}");
    assert!(joined.contains("--account account"), "{args:?}");
    assert!(joined.contains("--max-age-secs 86400"), "{args:?}");
    assert!(joined.contains("--clone-max-age-secs 604800"), "{args:?}");
    assert!(joined.contains("--clone-remove-after-secs 2592000"), "{args:?}");
    assert!(joined.contains("--grace-secs 3600"), "{args:?}");
    assert!(
        !joined.contains("prepare"),
        "the seat pass must not prepare the target ({args:?})"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--env" && w[1] == "GH_TOKEN"),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a.contains(SECRET)), "token leaked into argv");
}

/// #14889: the seat outcome carries one record per removed item with serde
/// defaults, so an older counts-only seat image still parses and yields the
/// two summary spans, and a current image's records reach the host intact.
#[test]
fn seat_reclaim_outcome_carries_removal_records_and_tolerates_counts_only_images() {
    let mut config = config();
    config.repository = "https://github.com/acme/widget".into();
    let ws = forge_auth::published_owner_workspace("acme");
    let resolved =
        forge_auth::ExecAuth::resolve_with(ws.path(), &config.repository, &|_| None, &|_| None);

    // An older seat image: counts only, no `removed`, no failure field.
    let older = serde_json::json!({
        "protocol": PROTOCOL,
        "outcome": {
            "worktrees_scanned": 2, "worktrees_removed": 1, "worktrees_failed": 0,
            "preserved": ["PR still open"], "bytes": 4096,
            "scratch_removed": 1, "scratch_scanned": 1, "scratch_bytes": 512,
        }
    })
    .to_string();
    let outcome = {
        let response = older.clone();
        let _older = docker::fake::install(Box::new(move |_| Ok(response.clone())));
        docker::seat_reclaim(&config, 86_400, 604_800, 2_592_000, 3_600, &resolved).unwrap()
    };
    assert_eq!(outcome.worktrees_removed, 1);
    assert_eq!(outcome.scratch_removed, 1);
    assert!(outcome.removed.is_empty(), "older images carry no records");
    assert_eq!(outcome.inspection_error, None);
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        seat_reclaim::report_seat("agent-7", &outcome, std::time::Duration::from_secs(1));
    });
    // A counts-only response still yields the two per-seat summaries with
    // their phases, counts and byte totals.
    let summaries: Vec<(&str, &str, &str)> = captured
        .spans
        .iter()
        .map(|span| {
            (
                span.name.as_str(),
                span.attributes["loom.reaper.phase"].as_str(),
                span.attributes["loom.reaper.removed"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        summaries,
        [
            ("reaper.pass", "reap", "1"),
            ("reaper.pass", "reclaim", "1")
        ]
    );
    assert!(captured
        .spans
        .iter()
        .all(|span| span.name.as_str() != "reaper.removal"));

    // A current image: the records cross the JSON boundary field-for-field.
    let current = serde_json::json!({
        "protocol": PROTOCOL,
        "outcome": {
            "worktrees_scanned": 1, "worktrees_removed": 1, "worktrees_failed": 0,
            "preserved": [], "bytes": 8192,
            "scratch_removed": 1, "scratch_scanned": 1, "scratch_bytes": 512,
            "removed": [
                {"kind": "worktree", "path": "repo/.loom/worktrees/issue-9",
                 "branch": "feature/issue-9", "tip": "a".repeat(40), "bytes": 7680},
                {"kind": "scratch", "path": "cache/sta-6421", "bytes": 512},
            ],
            "inspection_error": "workspace Git worktree failed (exit status: 128)",
        }
    })
    .to_string();
    let outcome = {
        let response = current.clone();
        let _newer = docker::fake::install(Box::new(move |_| Ok(response.clone())));
        docker::seat_reclaim(&config, 86_400, 604_800, 2_592_000, 3_600, &resolved).unwrap()
    };
    assert_eq!(
        outcome.removed,
        vec![
            seat_reclaim::RemovedItem {
                kind: "worktree".into(),
                path: "repo/.loom/worktrees/issue-9".into(),
                branch: Some("feature/issue-9".into()),
                tip: Some("a".repeat(40)),
                bytes: Some(7680),
            },
            seat_reclaim::RemovedItem {
                kind: "scratch".into(),
                path: "cache/sta-6421".into(),
                branch: None,
                tip: None,
                bytes: Some(512),
            },
        ]
    );
    assert_eq!(
        outcome.inspection_error.as_deref(),
        Some("workspace Git worktree failed (exit status: 128)")
    );
}

/// #14889: one removal span per item keeps every field after export
/// bounding — 33 removals in one phase sit past `SpanRecord::bounded`'s
/// 32-event cap, which a per-item span must never be subject to — and a
/// path longer than the 256-byte attribute bound stays correlatable to the
/// full, escaped local log entry through its bounded base name.
#[test]
fn removal_spans_survive_export_bounding_for_every_item() {
    let mut config = config();
    config.repository = "https://github.com/acme/widget".into();
    let ws = forge_auth::published_owner_workspace("acme");
    let resolved =
        forge_auth::ExecAuth::resolve_with(ws.path(), &config.repository, &|_| None, &|_| None);

    // A worktree path 292 bytes long in 10-byte segments: over the
    // 256-byte attribute-value bound, with a short final component.
    let deep = vec!["branch-xyz"; 24].join("/");
    let long_path = format!("repo/.loom/worktrees/issue-9/{deep}");
    assert!(long_path.len() > 256, "{}", long_path.len());
    // A crafted scratch name that must not forge or split the log line.
    let forged = "evil-42\nFAKE: seat agent-7 removed /etc";

    let mut removed: Vec<serde_json::Value> = (0..33)
        .map(|n| serde_json::json!({"kind": "scratch", "path": format!("cache/sta-{n}"), "bytes": 10}))
        .collect();
    removed.push(serde_json::json!({"kind": "scratch", "path": forged, "bytes": 7}));
    removed.push(serde_json::json!({
        "kind": "worktree", "path": long_path, "branch": "feature/issue-9",
        "tip": "b".repeat(40), "bytes": 4864,
    }));
    let response = serde_json::json!({
        "protocol": PROTOCOL,
        "outcome": {
            "worktrees_scanned": 1, "worktrees_removed": 1, "worktrees_failed": 0,
            "preserved": [], "bytes": 8201,
            "scratch_removed": 34, "scratch_scanned": 34, "scratch_bytes": 337,
            "removed": removed,
        }
    })
    .to_string();
    let outcome = {
        let _fake = docker::fake::install(Box::new(move |_| Ok(response.clone())));
        docker::seat_reclaim(&config, 86_400, 604_800, 2_592_000, 3_600, &resolved).unwrap()
    };
    assert_eq!(outcome.removed.len(), 35);

    let logs = crate::test_log_capture::capture_logs(|| {
        let ((), captured) = crate::observability::ops::capture::capture(|| {
            seat_reclaim::report_seat("agent-7", &outcome, std::time::Duration::from_secs(1));
        });
        let summaries: Vec<(&str, &str)> = captured
            .spans
            .iter()
            .filter(|span| span.name.as_str() == "reaper.pass")
            .map(|span| {
                (
                    span.attributes["loom.reaper.phase"].as_str(),
                    span.attributes["loom.reaper.removed"].as_str(),
                )
            })
            .collect();
        assert_eq!(summaries, [("reap", "1"), ("reclaim", "34")]);
        let removals: Vec<_> = captured
            .spans
            .iter()
            .filter(|span| span.name.as_str() == "reaper.removal")
            .map(|span| span.clone().bounded())
            .collect();
        assert_eq!(removals.len(), 35, "one span per item, no per-span event cap");
        // All 33 same-phase items keep every field after bounding.
        for n in 0..33 {
            let span = removals
                .iter()
                .find(|span| {
                    span.attributes
                        .get("loom.reaper.removal.path")
                        .is_some_and(|p| p == &format!("cache/sta-{n}"))
                })
                .unwrap_or_else(|| panic!("span for cache/sta-{n} kept its path"));
            assert_eq!(span.attributes["loom.reaper.removal.kind"], "scratch");
            assert_eq!(span.attributes["loom.reaper.removal.bytes"], "10");
            assert_eq!(span.attributes["loom.reaper.removal.name"], format!("sta-{n}"));
            assert_eq!(span.attributes["loom.repo"], "agent-7");
        }
        // The over-long path is dropped by the bound, but the base name
        // keeps the span correlatable; the crafted name never enters it.
        let long = removals
            .iter()
            .find(|span| {
                span.attributes
                    .get("loom.reaper.removal.tip")
                    .is_some_and(|t| t.starts_with('b'))
            })
            .expect("the long-path worktree span");
        assert!(!long.attributes.contains_key("loom.reaper.removal.path"));
        assert_eq!(long.attributes["loom.reaper.removal.name"], "branch-xyz");
        assert_eq!(long.attributes["loom.reaper.removal.tip"], "b".repeat(40));
    });
    // The long identity remains correlatable: the local log carries the
    // full, escaped path AND the bounded base name the span kept.
    let item_line = logs
        .iter()
        .map(|(_, line)| line.as_str())
        .find(|line| line.contains("branch-xyz"))
        .expect("the long-path item's log line");
    assert!(item_line.contains(&long_path), "full path: {item_line}");
    // The crafted name cannot forge or split a line: it appears escaped,
    // and no captured message contains a raw newline.
    let escaped = logs
        .iter()
        .map(|(_, line)| line.as_str())
        .find(|line| line.contains("evil-42"))
        .expect("the crafted item's log line");
    assert!(escaped.contains("\\nFAKE:") && !escaped.contains('\n'), "{escaped:?}");
}

/// #13916: on an App-only host the prepare exec names `GH_TOKEN` as a bare
/// `--env` and the resolved value rides on the `docker` child alone — never
/// in argv. A token already in the process env adds nothing to the child.
#[test]
fn prepare_exec_carries_a_resolved_token_on_the_child_never_in_argv() {
    const SECRET: &str = "ghs_prepareTESTONLY13916";
    let mut config = config();
    config.repository = "https://github.com/acme/widget".into();
    let argv = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let seen = argv.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        *seen.borrow_mut() = args.iter().map(|a| (*a).to_owned()).collect();
        Ok(serde_json::json!({"protocol": PROTOCOL, "revision": "abc"}).to_string())
    }));
    let ws = forge_auth::published_owner_workspace("acme");
    let resolved =
        forge_auth::ExecAuth::resolve_with(ws.path(), &config.repository, &|_| None, &|_| {
            Some(SECRET.into())
        });
    let revision =
        docker::prepare_with(&config, &config.primary(), &"a".repeat(64), None, &resolved, None)
            .unwrap();
    assert_eq!(revision, "abc");
    let args = argv.borrow().clone();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--env" && w[1] == "GH_TOKEN"),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a.contains(SECRET)), "token leaked into argv");
    assert_eq!(docker::fake::seen_env(), vec![vec![("GH_TOKEN".to_owned(), SECRET.to_owned())]]);

    // The process already holds a token: forwarded by name, nothing added.
    let ambient = forge_auth::ExecAuth::resolve_with(
        Path::new("/nonexistent"),
        &config.repository,
        &|name| (name == "GH_TOKEN").then(|| "from-process".into()),
        &|_| panic!("must not read a token the process already has"),
    );
    docker::prepare_with(&config, &config.primary(), &"a".repeat(64), None, &ambient, None)
        .unwrap();
    let args = argv.borrow().clone();
    assert!(args
        .windows(2)
        .any(|w| w[0] == "--env" && w[1] == "GH_TOKEN"));
    assert_eq!(docker::fake::seen_env().last().unwrap(), &Vec::new());
}

// ---- rebind after a repository transfer (#14357) ----

const OLD_SLUG: &str = "old-one-11111111";
const NEW_SLUG: &str = "new-one-22222222";

/// A transferred repository: the old remote's history under a new location.
fn transferred(f: &RepoFixture, old: &Path) -> PathBuf {
    let new = f._temp.path().join("transferred");
    git(
        f._temp.path(),
        &[
            "clone",
            "--bare",
            &old.to_string_lossy(),
            &new.to_string_lossy(),
        ],
    );
    new
}

fn rebind_args(old: &Path, new: &Path, dry_run: bool) -> repository::RebindArgs {
    repository::RebindArgs {
        account: "fixture".into(),
        from: old.to_string_lossy().into_owned(),
        from_slug: OLD_SLUG.into(),
        to: new.to_string_lossy().into_owned(),
        to_slug: NEW_SLUG.into(),
        base: "main".into(),
        dry_run,
    }
}

/// A primary plus a populated old clone carrying an unpublished branch and a
/// dirty file, and the transferred remote.
fn old_clone_with_work() -> (RepoFixture, PathBuf, PathBuf, PathBuf) {
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let old = f.second_remote("old");
    repository::prepare(&f.root, &f.additional_args(&old.to_string_lossy(), OLD_SLUG)).unwrap();
    let clone = f.root.join("work").join(OLD_SLUG);
    git(&clone, &["switch", "-c", "feature/issue-9"]);
    std::fs::write(clone.join("fixture"), "unpublished").unwrap();
    git(&clone, &["commit", "-am", "work"]);
    std::fs::write(clone.join("scratch"), "dirty").unwrap();
    let new = transferred(&f, &old);
    (f, old, new, clone)
}

fn record_of(f: &RepoFixture, slug: &str) -> String {
    std::fs::read_to_string(f.root.join("work/.identity").join(format!("{slug}.json"))).unwrap()
}

#[test]
fn rebind_moves_an_old_clone_keeping_its_work_and_is_idempotent() {
    let _fork = fork_guard();
    let (f, old, new, clone) = old_clone_with_work();
    let moved = f.root.join("work").join(NEW_SLUG);
    // The dry run verifies and reports; nothing moves.
    let dry = repository::rebind(&f.root, &rebind_args(&old, &new, true)).unwrap();
    assert_eq!(dry.status, RebindStatus::DryRun);
    assert!(clone.exists() && !moved.exists());
    assert_eq!(git(&clone, &["remote", "get-url", "origin"]), old.to_string_lossy());

    let done = repository::rebind(&f.root, &rebind_args(&old, &new, false)).unwrap();
    assert_eq!(done.status, RebindStatus::Moved);
    assert!(!clone.exists());
    assert_eq!(done.from.branches, done.to.branches);
    assert_eq!(done.to.branches[0].branch, "feature/issue-9");
    assert!(done.to.dirty);
    assert_eq!(std::fs::read_to_string(moved.join("scratch")).unwrap(), "dirty");
    assert_eq!(git(&moved, &["rev-parse", "feature/issue-9"]).len(), 40);
    assert_eq!(git(&moved, &["remote", "get-url", "origin"]), new.to_string_lossy());
    assert!(record_of(&f, NEW_SLUG).contains(&*new.to_string_lossy()));
    assert!(!f
        .root
        .join("work/.identity")
        .join(format!("{OLD_SLUG}.json"))
        .exists());

    // Re-running verifies and changes nothing.
    let again = repository::rebind(&f.root, &rebind_args(&old, &new, false)).unwrap();
    assert_eq!(again.status, RebindStatus::AlreadyBound);
    assert_eq!(again.to.branches, done.to.branches);
    // The moved clone prepares under the canonical identity (dirty refusal
    // proves it got past the identity check).
    let error = repository::prepare(&f.root, &f.additional_args(&new.to_string_lossy(), NEW_SLUG))
        .unwrap_err()
        .to_string();
    assert!(error.contains("dirty"), "{error}");
}

#[test]
fn rebind_succeeds_when_the_canonical_remote_already_publishes_a_local_branch() {
    let _fork = fork_guard();
    let (f, old, new, clone) = old_clone_with_work();
    // The transferred repository already carries the branch (published by
    // someone else, or pushed after the transfer): the move's `fetch --prune`
    // shifts the unpublished count without any local work changing.
    git(&clone, &["push", &new.to_string_lossy(), "feature/issue-9"]);
    let tip = git(&clone, &["rev-parse", "feature/issue-9"]);
    let done = repository::rebind(&f.root, &rebind_args(&old, &new, false)).unwrap();
    assert_eq!(done.status, RebindStatus::Moved);
    assert_eq!(done.from.branches[0].branch, "feature/issue-9");
    assert!(done.to.branches.is_empty(), "published upstream by now");
    let moved = f.root.join("work").join(NEW_SLUG);
    assert_eq!(git(&moved, &["rev-parse", "feature/issue-9"]), tip);
    assert_eq!(std::fs::read_to_string(moved.join("scratch")).unwrap(), "dirty");
    assert_eq!(git(&moved, &["remote", "get-url", "origin"]), new.to_string_lossy());
}

#[test]
fn rebind_finishes_an_interrupted_move() {
    let _fork = fork_guard();
    let (f, old, new, clone) = old_clone_with_work();
    // Crash after the directory move, before the record or origin changed.
    std::fs::rename(&clone, f.root.join("work").join(NEW_SLUG)).unwrap();
    let done = repository::rebind(&f.root, &rebind_args(&old, &new, false)).unwrap();
    assert_eq!(done.status, RebindStatus::AlreadyBound);
    let moved = f.root.join("work").join(NEW_SLUG);
    assert_eq!(git(&moved, &["remote", "get-url", "origin"]), new.to_string_lossy());
    assert!(record_of(&f, NEW_SLUG).contains(&*new.to_string_lossy()));
    assert!(!f
        .root
        .join("work/.identity")
        .join(format!("{OLD_SLUG}.json"))
        .exists());
    assert_eq!(std::fs::read_to_string(moved.join("scratch")).unwrap(), "dirty");
}

#[test]
fn rebind_refuses_a_wrong_repository_without_changing_anything() {
    let _fork = fork_guard();
    let (f, old, _new, clone) = old_clone_with_work();
    let unrelated = f.second_remote("unrelated");
    let before = record_of(&f, OLD_SLUG);
    let error = repository::rebind(&f.root, &rebind_args(&old, &unrelated, false))
        .unwrap_err()
        .to_string();
    assert!(error.contains("wrong repository"), "{error}");
    assert!(clone.exists() && !f.root.join("work").join(NEW_SLUG).exists());
    assert_eq!(git(&clone, &["remote", "get-url", "origin"]), old.to_string_lossy());
    assert_eq!(record_of(&f, OLD_SLUG), before);
    assert_eq!(std::fs::read_to_string(clone.join("scratch")).unwrap(), "dirty");
}

#[test]
fn rebind_reports_two_populated_clones_and_leaves_both_intact() {
    let _fork = fork_guard();
    let (f, old, new, clone) = old_clone_with_work();
    repository::prepare(&f.root, &f.additional_args(&new.to_string_lossy(), NEW_SLUG)).unwrap();
    let other = f.root.join("work").join(NEW_SLUG);
    std::fs::write(other.join("mine"), "also work").unwrap();
    let outcome = repository::rebind(&f.root, &rebind_args(&old, &new, false)).unwrap();
    assert_eq!(outcome.status, RebindStatus::BothPopulated);
    assert!(outcome.from.populated && outcome.to.populated);
    assert_eq!(std::fs::read_to_string(clone.join("scratch")).unwrap(), "dirty");
    assert_eq!(std::fs::read_to_string(other.join("mine")).unwrap(), "also work");
    assert_eq!(git(&clone, &["remote", "get-url", "origin"]), old.to_string_lossy());
    assert_eq!(git(&other, &["remote", "get-url", "origin"]), new.to_string_lossy());
}

#[test]
fn rebind_of_an_uncloned_registration_moves_nothing_and_a_foreign_dir_is_kept() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let (old, new) = (f.second_remote("old"), f.second_remote("new"));
    let outcome = repository::rebind(&f.root, &rebind_args(&old, &new, false)).unwrap();
    assert_eq!(outcome.status, RebindStatus::NotCloned);
    std::fs::create_dir_all(f.root.join("work").join(OLD_SLUG)).unwrap();
    let error = repository::rebind(&f.root, &rebind_args(&old, &new, false))
        .unwrap_err()
        .to_string();
    assert!(error.contains("unrecognized"), "{error}");
    let mut same = rebind_args(&old, &new, false);
    same.to_slug = OLD_SLUG.into();
    assert!(repository::rebind(&f.root, &same).is_err());
}

/// A linked worktree on a fresh branch `name` cut from the base, under the
/// volume root.
fn linked_worktree(f: &RepoFixture, name: &str) -> PathBuf {
    let repo = f.root.join("repo");
    let worktree = f.root.join(name);
    git(&repo, &["worktree", "add", "-b", name, worktree.to_str().unwrap()]);
    worktree
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn untracked_tool_caches_do_not_refuse_preparation_but_other_dirt_does() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    // The measured wedge (#14458): one untracked `.cache/` of tool caches in a
    // leftover worktree, nothing unpublished.
    let worktree = linked_worktree(&f, "issue-5084");
    std::fs::create_dir_all(worktree.join(".cache/actionlint")).unwrap();
    std::fs::write(worktree.join(".cache/actionlint/bin"), "cache").unwrap();
    f.prepare().unwrap();
    assert!(worktree.join(".cache/actionlint/bin").exists(), "forgiven, not removed");
    // Real dirt next to it still refuses, names the seat_dirty reason, the
    // path, and the listing command.
    std::fs::write(worktree.join("stray.txt"), "retain").unwrap();
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("seat_dirty"), "{error}");
    assert!(error.contains("stray.txt"), "{error}");
    assert!(!error.contains(".cache"), "{error}");
    assert!(error.contains("accounts session recover 'fixture'"), "{error}");
    assert!(error.contains(worktree.to_str().unwrap()), "{error}");
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_lists_dirty_worktrees_with_counts_when_nothing_is_unpublished() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    // An abandoned merge state: staged paths, no unpublished commits.
    let staged = linked_worktree(&f, "issue-5550");
    for i in 0..3 {
        std::fs::write(staged.join(format!("staged-{i}")), "x").unwrap();
    }
    git(&staged, &["add", "."]);
    let untracked = linked_worktree(&f, "issue-5084");
    std::fs::write(untracked.join("stray.txt"), "x").unwrap();
    std::fs::write(untracked.join("other.txt"), "x").unwrap();
    let clean = linked_worktree(&f, "issue-1");
    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert!(out.branches.is_empty() && out.detached.is_empty());
    let listed = |path: &Path| {
        out.dirty_worktrees
            .iter()
            .find(|d| d.path == path.display().to_string())
            .cloned()
    };
    let staged_entry = listed(&staged).expect("staged worktree listed");
    assert_eq!(
        (staged_entry.branch.as_deref(), staged_entry.tracked, staged_entry.untracked),
        (Some("issue-5550"), 3, 0)
    );
    assert_eq!(staged_entry.unpublished, 0);
    let untracked_entry = listed(&untracked).expect("untracked worktree listed");
    assert_eq!((untracked_entry.tracked, untracked_entry.untracked), (0, 2));
    assert!(listed(&clean).is_none(), "a clean worktree is not listed");
    assert!(listed(&f.root.join("repo")).is_none());
}

/// A registered linked worktree whose checkout can no longer be read
/// (#17224): `gone` removes its directory, otherwise only the `.git` link
/// that makes it this clone's worktree. Git keeps listing the registration,
/// so the branch it records stays held.
fn broken_worktree(path: &Path, gone: bool) -> PathBuf {
    if gone {
        std::fs::remove_dir_all(path).unwrap();
    } else {
        std::fs::remove_file(path.join(".git")).unwrap();
    }
    path.to_path_buf()
}

fn still_registered(repo: &Path, worktree: &Path) -> bool {
    git(repo, &["worktree", "list", "--porcelain"])
        .contains(&format!("worktree {}\n", worktree.display()))
}

/// #17224: every Git read inside a worktree that lost its `.git` link fails
/// with exit 128, which used to abort the whole listing. The listing now
/// names the checkout as broken and still reports every branch — the one that
/// checkout was on included — and prunes nothing.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_lists_a_worktree_that_lost_its_git_link_and_still_reports_every_branch() {
    let _fork = fork_guard();
    let (f, repo, issue3, issue4) = two_unpublished_branches();
    let broken = linked_worktree(&f, "issue-9");
    std::fs::write(broken.join("fixture"), "on the broken checkout").unwrap();
    git(&broken, &["commit", "-am", "on the broken checkout"]);
    let issue9 = git(&repo, &["rev-parse", "issue-9"]);
    broken_worktree(&broken, false);

    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();

    assert_eq!(
        out.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("issue-3", 1), ("issue-4", 1), ("issue-9", 1)]
    );
    assert_eq!(
        out.broken_worktrees,
        vec![BrokenWorktree {
            path: broken.display().to_string(),
            reason: repository::CHECKOUT_UNREADABLE.to_owned(),
            branch: Some("issue-9".to_owned()),
        }]
    );
    assert!(
        out.dirty_worktrees.is_empty() && out.detached.is_empty(),
        "nothing was judged inside it: {out:?}"
    );
    // Nothing was pruned: the registration, the branch, its commit and the
    // files are all where they were.
    assert!(still_registered(&repo, &broken));
    assert_eq!(git(&repo, &["rev-parse", "issue-9"]), issue9);
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
    assert_eq!(
        std::fs::read_to_string(broken.join("fixture")).unwrap(),
        "on the broken checkout"
    );
    // Repaired by hand, the checkout is readable again and leaves the list.
    crate::test_git_helpers::git_out(&repo, &["worktree", "repair", broken.to_str().unwrap()]);
    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert!(out.broken_worktrees.is_empty(), "{out:?}");
    assert_eq!(git(&broken, &["rev-parse", "HEAD"]), issue9);
}

/// #17224: the same for a registered worktree whose directory is gone. Its
/// commit lives in the clone's object store, not in the directory, and is
/// still reported on its branch.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_lists_a_worktree_whose_directory_is_gone_and_still_reports_every_branch() {
    let _fork = fork_guard();
    let (f, repo, issue3, issue4) = two_unpublished_branches();
    let gone = linked_worktree(&f, "issue-9");
    std::fs::write(gone.join("fixture"), "committed before the directory went").unwrap();
    git(&gone, &["commit", "-am", "before the directory went"]);
    let issue9 = git(&repo, &["rev-parse", "issue-9"]);
    broken_worktree(&gone, true);

    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();

    assert_eq!(
        out.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("issue-3", 1), ("issue-4", 1), ("issue-9", 1)]
    );
    assert_eq!(
        out.broken_worktrees,
        vec![BrokenWorktree {
            path: gone.display().to_string(),
            reason: repository::CHECKOUT_MISSING.to_owned(),
            branch: Some("issue-9".to_owned()),
        }]
    );
    assert!(
        out.dirty_worktrees.is_empty() && out.detached.is_empty(),
        "nothing was judged inside it: {out:?}"
    );
    assert!(still_registered(&repo, &gone), "the registration is not pruned");
    assert_eq!(git(&repo, &["rev-parse", "issue-9"]), issue9);
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
    assert!(!gone.exists());
}

/// #17224: inside the clone — where Loom keeps a step's worktree — a
/// directory that lost its `.git` link makes Git walk up and answer for the
/// main checkout. The listing must not take that for the checkout's own
/// state: it is reported as broken, the main checkout's dirt is reported once
/// under its own path, and commits only the broken checkouts reach are still
/// reported.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_does_not_mistake_a_broken_checkout_inside_the_clone_for_the_main_checkout() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let real = repo.canonicalize().unwrap();
    let held = repo.join(".loom/worktrees/issue-11");
    git(&repo, &["worktree", "add", "-b", "issue-11", held.to_str().unwrap()]);
    std::fs::write(held.join("fixture"), "held").unwrap();
    git(&held, &["commit", "-am", "held"]);
    let held_tip = git(&repo, &["rev-parse", "issue-11"]);
    let stranded_at = repo.join(".loom/worktrees/detached");
    git(&repo, &["worktree", "add", "--detach", stranded_at.to_str().unwrap()]);
    std::fs::write(stranded_at.join("fixture"), "stranded").unwrap();
    git(&stranded_at, &["commit", "-am", "stranded"]);
    let stranded = git(&stranded_at, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("fixture"), "edited in the main checkout").unwrap();
    broken_worktree(&held, false);
    broken_worktree(&stranded_at, false);
    // Git itself, asked inside either directory, answers for the main checkout.
    for broken in [&held, &stranded_at] {
        assert_eq!(
            git(broken, &["rev-parse", "--absolute-git-dir"]),
            real.join(".git").display().to_string()
        );
    }

    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();

    let broken = |path: &Path| {
        out.broken_worktrees
            .iter()
            .find(|b| b.path == path.display().to_string())
            .unwrap_or_else(|| {
                panic!("not reported as broken: {path:?} in {:?}", out.broken_worktrees)
            })
    };
    assert_eq!(out.broken_worktrees.len(), 2);
    assert_eq!(
        (broken(&held).reason.as_str(), broken(&held).branch.as_deref()),
        (repository::CHECKOUT_UNREADABLE, Some("issue-11"))
    );
    assert_eq!(
        (broken(&stranded_at).reason.as_str(), broken(&stranded_at).branch.as_deref()),
        (repository::CHECKOUT_UNREADABLE, None)
    );
    // The main checkout is reported once, under its own path and with its own
    // edit — never again under a broken directory that answers for it.
    assert_eq!(
        out.dirty_worktrees
            .iter()
            .map(|d| (d.path.as_str(), d.tracked))
            .collect::<Vec<_>>(),
        vec![(repo.display().to_string().as_str(), 1)]
    );
    // The commits only the broken checkouts reach are still reported.
    assert_eq!(
        out.detached,
        vec![DetachedWork {
            path: stranded_at.display().to_string(),
            revision: stranded.clone(),
            ahead: 1,
        }]
    );
    assert_eq!(
        out.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("issue-11", 1)]
    );
    assert_eq!(git(&repo, &["rev-parse", "issue-11"]), held_tip);
    assert_eq!(git(&repo, &["rev-parse", &stranded]), stranded);
    assert!(still_registered(&repo, &held) && still_registered(&repo, &stranded_at));
}

/// #17224: a broken checkout never widens into a refusal of healthy work.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn publish_and_discard_of_healthy_branches_are_not_aborted_by_a_broken_checkout() {
    let _fork = fork_guard();
    let (f, repo, issue3, _issue4) = two_unpublished_branches();
    let broken = linked_worktree(&f, "issue-9");
    broken_worktree(&broken, false);

    let mut args = recover_args(&f.remote);
    args.publish = true;
    args.branch = vec!["issue-3".into()];
    let published = repository::recover(&f.root, &args).unwrap();
    assert_eq!(published.published, vec!["issue-3".to_owned()]);
    assert_eq!(git(&f.remote, &["rev-parse", "issue-3"]), issue3);

    args.publish = false;
    args.discard = true;
    args.branch = vec!["issue-4".into()];
    let discarded = repository::recover(&f.root, &args).unwrap();
    assert_eq!(discarded.discarded, vec!["issue-4".to_owned()]);
    assert!(!git_ok(&repo, &["show-ref", "--verify", "refs/heads/issue-4"]));

    // Both outcomes still name the broken checkout, which was left alone
    // with its branch.
    for out in [&published, &discarded] {
        assert_eq!(
            out.broken_worktrees
                .iter()
                .map(|b| b.path.as_str())
                .collect::<Vec<_>>(),
            vec![broken.display().to_string().as_str()]
        );
    }
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/issue-9"]));
    assert!(broken.is_dir() && !broken.join(".git").exists());
    assert!(still_registered(&repo, &broken));
}

/// #17224: Git refuses to delete a branch a registered checkout is on,
/// broken or not. The discard names the checkout instead of failing on Git's
/// own refusal, and resolves that before any mutation.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn discard_refuses_a_branch_a_broken_checkout_holds_and_names_it() {
    let _fork = fork_guard();
    let (f, repo, _issue3, issue4) = two_unpublished_branches();
    let gone = linked_worktree(&f, "issue-9");
    std::fs::write(gone.join("fixture"), "unpublished").unwrap();
    git(&gone, &["commit", "-am", "unpublished"]);
    let issue9 = git(&repo, &["rev-parse", "issue-9"]);
    broken_worktree(&gone, true);

    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.branch = vec!["issue-4".into(), "issue-9".into()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains(&gone.display().to_string()), "{error}");
    assert!(error.contains("discarded branch issue-9"), "{error}");
    assert!(error.contains(repository::CHECKOUT_MISSING), "{error}");
    assert!(error.contains("git worktree remove --force"), "{error}");
    // Nothing was discarded: neither the branch the broken checkout holds
    // nor the healthy one named beside it.
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);
    assert_eq!(git(&repo, &["rev-parse", "issue-9"]), issue9);
    assert!(still_registered(&repo, &gone));
}

/// #17224: a worktree discard names a broken checkout instead of judging
/// the checkout Git answers for in its place, and removes nothing.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn discard_worktree_refuses_a_broken_checkout_and_names_it() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let broken = repo.join(".loom/worktrees/issue-9");
    git(&repo, &["worktree", "add", "-b", "issue-9", broken.to_str().unwrap()]);
    broken_worktree(&broken, false);
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.worktree = vec![broken.clone()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains(&broken.display().to_string()), "{error}");
    assert!(error.contains(repository::CHECKOUT_UNREADABLE), "{error}");
    assert!(error.contains("git worktree repair"), "{error}");
    assert!(broken.is_dir(), "the directory and whatever is in it stay");
    assert!(still_registered(&repo, &broken));
}

/// #17224: a Git failure that still stops the listing names the checkout it
/// stopped at. (An intact link over a damaged index: the checkout reads as
/// registered and enterable, and fails only when status is taken.)
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_names_the_checkout_where_a_git_read_failed() {
    let _fork = fork_guard();
    let (f, repo, _issue3, _issue4) = two_unpublished_branches();
    let damaged = linked_worktree(&f, "issue-9");
    let dirty = linked_worktree(&f, "issue-10");
    std::fs::write(dirty.join("stray.txt"), "x").unwrap();
    std::fs::write(repo.join(".git/worktrees/issue-9/index"), "damaged index").unwrap();

    let error = repository::recover(&f.root, &recover_args(&f.remote))
        .unwrap_err()
        .to_string();
    assert!(
        error.starts_with(&format!("{}: workspace Git status failed", damaged.display())),
        "{error}"
    );
    assert!(dirty.join("stray.txt").exists(), "a refusal mutates nothing");
}

/// The case the operator ruling named: `work/` holds role scratch that is no
/// Git repository at all, beside the account's additional clones. Neither
/// keeps the listing from any branch (#17224).
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_ignores_non_git_scratch_directories_under_work() {
    let _fork = fork_guard();
    let (f, repo, issue3, issue4) = two_unpublished_branches();
    let additional = repository::PrepareArgs {
        account: "fixture".into(),
        repository: f.remote.to_string_lossy().into_owned(),
        base: "main".into(),
        container_id: "test-container".into(),
        branch: None,
        slug: Some("owner-repo-12345678".into()),
        mirror_objects: None,
    };
    repository::prepare(&f.root, &additional).unwrap();
    let scratch = [
        "judge-16560.8s5IzBDx",
        "doctor-8227.Q6hUPw28",
        "champion-pass.XkqfHOEe",
        "curator-scratch",
        "loom-gh-invocations",
    ];
    for name in scratch {
        let dir = f.root.join("work").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "scratch").unwrap();
    }

    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(
        out.branches
            .iter()
            .map(|b| (b.branch.as_str(), b.ahead))
            .collect::<Vec<_>>(),
        vec![("issue-3", 1), ("issue-4", 1)]
    );
    assert!(out.broken_worktrees.is_empty() && out.dirty_worktrees.is_empty(), "{out:?}");
    assert_eq!(git(&repo, &["rev-parse", "issue-3"]), issue3);
    assert_eq!(git(&repo, &["rev-parse", "issue-4"]), issue4);

    let mut scoped = recover_args(&f.remote);
    scoped.slug = Some("owner-repo-12345678".into());
    let out = repository::recover(&f.root, &scoped).unwrap();
    assert!(out.cloned && out.broken_worktrees.is_empty(), "{out:?}");
    for name in scratch {
        assert!(
            f.root.join("work").join(name).join("notes.txt").exists(),
            "scratch is never touched: {name}"
        );
    }
}

/// #17868: a clone whose own reads fail is refused by its path with a fixed
/// cause — never Git's stderr — and nothing in it is touched, while the
/// dirty and the clean clone beside it each report as usual. The host runs
/// this verb once per clone; that walk is pinned by
/// `session_recover_names_the_clone_that_failed_and_still_reports_the_rest`.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_names_a_clone_whose_own_reads_fail_and_leaves_its_neighbours_alone() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let dirty = linked_worktree(&f, "issue-3");
    std::fs::write(dirty.join("stray.txt"), "x").unwrap();
    let clean_remote = f.second_remote("clean");
    repository::prepare(
        &f.root,
        &f.additional_args(&clean_remote.to_string_lossy(), "owner-clean-11111111"),
    )
    .unwrap();
    let broken_remote = f.second_remote("broken");
    let broken_slug = "owner-broken-22222222";
    repository::prepare(&f.root, &f.additional_args(&broken_remote.to_string_lossy(), broken_slug))
        .unwrap();
    let broken = f.root.join("work").join(broken_slug);
    // A damaged HEAD: every Git read inside the clone fails with exit 128.
    std::fs::write(broken.join(".git/HEAD"), "garbage").unwrap();

    // The dirty clone and the clean one report as usual.
    let primary = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(
        primary
            .dirty_worktrees
            .iter()
            .map(|d| d.path.as_str())
            .collect::<Vec<_>>(),
        vec![dirty.display().to_string().as_str()]
    );
    let mut clean = recover_args(&clean_remote);
    clean.slug = Some("owner-clean-11111111".into());
    let out = repository::recover(&f.root, &clean).unwrap();
    assert!(
        out.cloned && out.dirty_worktrees.is_empty() && out.branches.is_empty(),
        "{out:?}"
    );

    // The damaged clone is refused by path, for every action alike: its
    // first read fails, so nothing in it is published, discarded or removed.
    let mut damaged = recover_args(&broken_remote);
    damaged.slug = Some(broken_slug.into());
    let refusal = |args: &repository::RecoverArgs| {
        let error = repository::recover(&f.root, args).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!(
                "{}: workspace Git rev-parse failed (exit status: 128)",
                broken.display()
            )),
            "{error}"
        );
        assert!(!error.contains("fatal:"), "Git's own stderr stays out of the message: {error}");
    };
    refusal(&damaged);
    damaged.publish = true;
    refusal(&damaged);
    damaged.publish = false;
    damaged.discard = true;
    damaged.branch = vec!["feature/issue-9".into()];
    refusal(&damaged);
    assert_eq!(std::fs::read_to_string(broken.join(".git/HEAD")).unwrap(), "garbage");
}

/// #17868: a registered clone location that holds a directory with no
/// `.git` in it is not "not cloned yet". Every action refuses by path with a
/// fixed cause, and nothing in it is read, changed or removed. A location
/// that is absent, or an empty directory, is still a clone the account never
/// materialized.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_reports_a_clone_directory_that_is_not_a_repository_by_path() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let remote = f.second_remote("two");
    let slug = "owner-two-12345678";
    let mut args = recover_args(&remote);
    args.slug = Some(slug.into());
    repository::prepare(&f.root, &f.additional_args(&remote.to_string_lossy(), slug)).unwrap();
    let stray = f.root.join("work").join(slug);
    // The clone lost its repository: what is left is a directory of files.
    std::fs::remove_dir_all(stray.join(".git")).unwrap();
    std::fs::write(stray.join("uncommitted.txt"), "nobody's to delete").unwrap();
    let leftover = stray.join("feature/issue-9");
    std::fs::create_dir_all(&leftover).unwrap();

    let refusal = |args: &repository::RecoverArgs| {
        let error = repository::recover(&f.root, args).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!("{} exists but is not a Git repository", stray.display())),
            "{error}"
        );
        assert!(error.contains("nothing — inspect it by hand"), "{error}");
    };
    refusal(&args);
    args.publish = true;
    refusal(&args);
    args.publish = false;
    args.discard = true;
    args.branch = vec!["feature/issue-9".into()];
    refusal(&args);
    // A cross-clone worktree discard asks this clone what it owns: the
    // answer is the refusal, never "nothing here".
    args.branch = Vec::new();
    args.worktree = vec![leftover.clone()];
    args.validate_worktrees = true;
    refusal(&args);
    // Nothing was read into a report, and nothing was changed or removed.
    assert_eq!(
        std::fs::read_to_string(stray.join("uncommitted.txt")).unwrap(),
        "nobody's to delete"
    );
    assert!(leftover.is_dir());
    assert!(!stray.join(".git").exists());

    // Absent, then an empty directory: still a clone never materialized,
    // which owns no named path.
    std::fs::remove_dir_all(&stray).unwrap();
    let out = repository::recover(&f.root, &args).unwrap();
    assert!(!out.cloned);
    assert_eq!(out.ignored, vec![leftover.display().to_string()]);
    std::fs::create_dir_all(&stray).unwrap();
    args.worktree = Vec::new();
    args.validate_worktrees = false;
    args.discard = false;
    let out = repository::recover(&f.root, &args).unwrap();
    assert!(!out.cloned, "{out:?}");

    // A location that cannot be inspected is not an absent one. A file where
    // `work/` should be fails the lookup even for root, unlike a mode bit.
    std::fs::remove_dir_all(f.root.join("work")).unwrap();
    std::fs::write(f.root.join("work"), "").unwrap();
    args.worktree = vec![leftover];
    args.validate_worktrees = true;
    args.discard = true;
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(
        error.starts_with(&format!("{} could not be inspected", stray.display())),
        "{error}"
    );
}

/// #17868: a location re-pointed at another repository, by a linked clone root
/// or a linked `.git`, still matches its identity record. Nothing there is
/// listed or discarded.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_refuses_a_linked_clone_root_or_git_directory() {
    let _fork = fork_guard();
    let (f, repo, issue3, _issue4) = two_unpublished_branches();
    let remote = f.second_remote("two");
    let slug = "owner-two-12345678";
    repository::prepare(&f.root, &f.additional_args(&remote.to_string_lossy(), slug)).unwrap();
    let registered = f.root.join("work").join(slug);
    let mut args = recover_args(&remote);
    args.slug = Some(slug.into());
    args.discard = true;
    args.branch = vec!["issue-3".into()];
    let refused = |args: &repository::RecoverArgs| {
        let error = repository::recover(&f.root, args).unwrap_err().to_string();
        assert!(
            error
                .starts_with(&format!("{}: workspace must own a real clone", registered.display())),
            "{error}"
        );
        assert_eq!(git(&repo, &["rev-parse", "issue-3"]), issue3);
    };

    std::fs::remove_dir_all(&registered).unwrap();
    std::os::unix::fs::symlink(&repo, &registered).unwrap();
    refused(&args);

    std::fs::remove_file(&registered).unwrap();
    std::fs::create_dir(&registered).unwrap();
    std::os::unix::fs::symlink(repo.join(".git"), registered.join(".git")).unwrap();
    refused(&args);
}

/// #17868: a rejected identity value never reaches a recovery refusal.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_keeps_rejected_identity_values_out_of_the_refusal() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let slug = "owner-two-12345678";
    let remote = f.second_remote("two");
    repository::prepare(&f.root, &f.additional_args(&remote.to_string_lossy(), slug)).unwrap();
    let mut args = recover_args(&remote);
    args.slug = Some(slug.into());
    let refused = |record: PathBuf| {
        let original = std::fs::read(&record).unwrap();
        std::fs::write(&record, r#""sentinel-rejected-value""#).unwrap();
        let error = format!("{:#}", repository::recover(&f.root, &args).unwrap_err());
        assert!(
            error.starts_with(&format!(
                "{}: invalid private clone identity",
                f.root.join("work").join(slug).display()
            )),
            "{error}"
        );
        assert!(!error.contains("sentinel"), "{error}");
        std::fs::write(&record, original).unwrap();
    };
    refused(f.root.join("work/.identity").join(format!("{slug}.json")));
    refused(f.root.join("identity.json"));
}

/// #17868: a real clone at the registered path still has to be that
/// repository, and a publish has to push nowhere else.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn recover_refuses_a_clone_whose_origin_is_not_its_registration() {
    let _fork = fork_guard();
    let (f, repo, issue3, _issue4) = two_unpublished_branches();
    let registered = f.remote.to_string_lossy().into_owned();
    let other = f.second_remote("two").to_string_lossy().into_owned();
    let mut args = recover_args(&f.remote);
    let refusal = |args: &repository::RecoverArgs| {
        let error = format!("{:#}", repository::recover(&f.root, args).unwrap_err());
        assert_eq!(git(&repo, &["rev-parse", "issue-3"]), issue3);
        error
    };

    git(&repo, &["remote", "set-url", "--push", "origin", &other]);
    args.publish = true;
    args.branch = vec!["issue-3".into()];
    assert!(refusal(&args).contains("push destination differs"));
    git(&repo, &["config", "--unset", "remote.origin.pushurl"]);

    git(&repo, &["remote", "set-url", "origin", &other]);
    assert!(refusal(&args).contains("origin changed"));
    args.publish = false;
    args.discard = true;
    assert!(refusal(&args).contains("origin changed"));

    git(&repo, &["remote", "set-url", "origin", &registered]);
    assert_eq!(repository::recover(&f.root, &args).unwrap().discarded, ["issue-3"]);
}

/// #17224: preparation's holder lookup skips a checkout that can no longer be
/// read. Inside the clone, Git would otherwise answer for the main checkout
/// and name the broken directory as holding the main checkout's branch.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn holding_worktree_skips_a_checkout_that_can_no_longer_be_read() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let broken = repo.join(".loom/worktrees/issue-9");
    git(&repo, &["worktree", "add", "-b", "issue-9", broken.to_str().unwrap()]);
    git(&repo, &["switch", "-c", "held"]);
    broken_worktree(&broken, false);
    assert_eq!(git(&broken, &["branch", "--show-current"]), "held");
    assert_eq!(
        repository::holding_worktree(&repo, "held").unwrap(),
        None,
        "the main checkout holds the branch, not the broken directory"
    );
    assert_eq!(repository::holding_worktree(&repo, "issue-9").unwrap(), None);
}

/// #17940: a linked worktree registered under a directory that no longer
/// exists — a seat's `/tmp` worktree after its container was recreated —
/// stopped every preparation with a bare "No such file or directory". Git
/// lists the record as prunable, its branch and commits stay in the clone,
/// and nothing can be read inside it, so preparation steps over it.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_worktree_whose_directory_is_gone_does_not_stop_preparation() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let base = git(&repo, &["rev-parse", "origin/main"]);
    // The measured shape: a PR checkout a script detached under the seat's
    // temp directory, then the container was recreated without it.
    let pr = f.root.join("tmp").join("pr-10240");
    git(&repo, &["worktree", "add", "--detach", pr.to_str().unwrap(), &base]);
    broken_worktree(&pr, true);
    // Beside it, the record of a branch with an unpublished commit.
    let gone = linked_worktree(&f, "issue-9");
    std::fs::write(gone.join("fixture"), "committed before the directory went").unwrap();
    git(&gone, &["commit", "-am", "before the directory went"]);
    let tip = git(&repo, &["rev-parse", "issue-9"]);
    broken_worktree(&gone, true);
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("prunable"))
            .count(),
        2,
        "Git itself calls both records prunable"
    );
    // A healthy sibling is still inspected beside them.
    let healthy = linked_worktree(&f, "issue-10");

    // With no requested branch, and with a branch of its own, both prepare.
    assert_eq!(f.prepare().unwrap(), base);
    f.args.branch = Some("feature/issue-11".into());
    f.prepare().unwrap();
    assert_eq!(git(&repo, &["branch", "--show-current"]), "feature/issue-11");

    // The records are stepped over, not removed: nothing of them changes.
    for record in [&pr, &gone] {
        assert!(still_registered(&repo, record), "{}", record.display());
        assert!(!record.exists());
    }
    assert!(healthy.join("fixture").exists(), "a healthy worktree is left alone");
    assert_eq!(git(&repo, &["rev-parse", "issue-9"]), tip, "its branch keeps its tip");
    // Nor do they blind the dirty check for the worktrees still there.
    std::fs::write(healthy.join("stray.txt"), "retain").unwrap();
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains(SEAT_DIRTY_REASON), "{error}");
    assert!(error.contains(healthy.to_str().unwrap()), "{error}");
    assert!(error.contains("stray.txt"), "{error}");
    assert!(still_registered(&repo, &pr) && still_registered(&repo, &gone));
}

/// #17940: the branch a gone worktree records is still held for Git — it
/// refuses `git switch` on it as used by that worktree — though nothing can
/// be read in it, and the cures for a live holder all remove a worktree. The
/// switch waives Git's check for that record alone: the branch keeps its
/// local tip, a live holder is still refused, and the record is left alone.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn preparation_switches_to_the_branch_a_gone_worktree_records_and_keeps_its_tip() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let gone = linked_worktree(&f, "feature/issue-9");
    std::fs::write(gone.join("fixture"), "unpublished").unwrap();
    git(&gone, &["commit", "-am", "unpublished"]);
    let tip = git(&repo, &["rev-parse", "feature/issue-9"]);
    broken_worktree(&gone, true);
    let live = linked_worktree(&f, "feature/issue-10");
    // Git itself refuses the branch while the record stands, and neither
    // lookup mistakes the record for a holder that can be dealt with.
    assert!(!git_ok(&repo, &["switch", "feature/issue-9"]));
    assert_eq!(repository::holding_worktree(&repo, "feature/issue-9").unwrap(), None);
    assert_eq!(
        repository::gone_worktree_on(&repo, "feature/issue-9").unwrap(),
        Some(gone.clone())
    );
    assert_eq!(repository::gone_worktree_on(&repo, "feature/issue-10").unwrap(), None);
    assert_eq!(repository::gone_worktree_on(&repo, "feature/issue-11").unwrap(), None);

    f.args.branch = Some("feature/issue-9".into());
    f.prepare().unwrap();
    // The waiver holds on every later preparation, not only the first.
    f.prepare().unwrap();

    assert_eq!(git(&repo, &["branch", "--show-current"]), "feature/issue-9");
    assert_eq!(
        git(&repo, &["rev-parse", "feature/issue-9"]),
        tip,
        "the branch keeps its local tip"
    );
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), tip);
    assert!(still_registered(&repo, &gone), "the record is neither removed nor recreated");
    assert!(!gone.exists());
    // A live holder is refused exactly as before: the waiver is for the
    // record without a directory alone.
    f.args.branch = Some("feature/issue-10".into());
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("linked worktree"), "{error}");
    assert!(error.contains(live.to_str().unwrap()), "{error}");
    assert!(live.join("fixture").exists());
}

/// #17940: a gone worktree whose detached HEAD carries unpublished commits
/// is the only name of that work. Preparation still refuses — nothing is
/// pruned — and the refusal names the record's path and a cure that works
/// without its directory: the clone names the commit, then the record is
/// retired by hand.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_gone_worktree_with_an_unpublished_detached_head_refuses_and_names_a_cure_without_a_directory()
{
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let gone = f.root.join("pr-10240");
    git(&repo, &["worktree", "add", "--detach", gone.to_str().unwrap()]);
    std::fs::write(gone.join("fixture"), "draft").unwrap();
    git(&gone, &["commit", "-am", "draft"]);
    let draft = git(&gone, &["rev-parse", "HEAD"]);
    std::fs::write(gone.join("fixture"), "unpushed").unwrap();
    git(&gone, &["commit", "--amend", "-am", "unpushed"]);
    let stranded = git(&gone, &["rev-parse", "HEAD"]);
    broken_worktree(&gone, true);

    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("detached"), "{error}");
    assert!(error.contains(gone.to_str().unwrap()), "{error}");
    assert!(error.contains(&format!("branch NAME {stranded}")), "{error}");
    assert!(!error.contains("worktree remove"), "removal drops the reflog: {error}");
    assert!(!error.contains("session attach"), "private seats reject attach: {error}");
    assert!(
        !error.contains("git switch -c NAME"),
        "no directory can be entered to run that: {error}"
    );
    // Nothing was reset, pruned or removed: the registration still names
    // the commit, so it cannot have become unreferenced.
    assert!(still_registered(&repo, &gone));
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains(&format!("HEAD {stranded}")));
    assert!(!gone.exists());

    // The named cure works from outside the clone, and keeps the
    // registration whose reflog alone holds the replaced draft.
    run_seat_command(&error);
    f.prepare().unwrap();
    assert_eq!(git(&repo, &["rev-parse", "NAME"]), stranded);
    assert!(still_registered(&repo, &gone));
    git(&repo, &["reflog", "expire", "--expire=now", "refs/heads/NAME"]);
    let unreachable = git(&repo, &["fsck", "--unreachable"]);
    assert!(!unreachable.contains(&draft), "the earlier draft is still held: {unreachable}");
}

/// Run the host command a refusal quotes, as `docker exec` would: the Git in
/// the seat, started away from the clone, so the command must select it.
fn run_seat_command(error: &str) {
    let command = error
        .split('`')
        .find(|part| part.starts_with("docker exec "))
        .unwrap();
    let docker = format!("docker exec {} ", crate::shell_quote::shell_quote("test-container"));
    assert!(command.starts_with(&docker), "{command}");
    let elsewhere = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("sh")
        .args(["-c", &command.replace(&docker, "")])
        .current_dir(elsewhere.path())
        .status()
        .unwrap();
    assert!(status.success(), "{command}");
}

/// #17940: a lookup that fails for any reason but absence proves nothing about
/// the checkout — it may hold dirty work — so it is neither stepped over nor
/// has its branch check waived.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_checkout_that_cannot_be_looked_up_is_not_treated_as_gone() {
    use std::os::unix::fs::PermissionsExt;
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let parent = f.root.join("sealed");
    let held = parent.join("wt");
    git(&repo, &["worktree", "add", "-b", "issue-9", held.to_str().unwrap()]);
    std::fs::write(held.join("stray.txt"), "retain").unwrap();
    let mode = |bits| std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(bits));
    mode(0o000).unwrap();
    // A privileged user searches the directory regardless.
    if held.symlink_metadata().is_ok() {
        mode(0o755).unwrap();
        return;
    }
    let waiver = repository::gone_worktree_on(&repo, "issue-9");
    f.args.branch = Some("issue-9".into());
    let result = f.prepare();
    mode(0o755).unwrap();

    assert_eq!(waiver.unwrap(), None);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains(held.to_str().unwrap()), "{error}");
    assert_ne!(git(&repo, &["branch", "--show-current"]), "issue-9");
    assert!(held.join("stray.txt").exists() && still_registered(&repo, &held));
}

/// #17940: the switch's waiver covers every worktree at once, so a live one
/// that reserves the branch without being on it (bisect, rebase) keeps it
/// refused even beside a gone registration of the same branch.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_live_bisect_or_rebase_keeps_its_branch_beside_a_gone_registration() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let live = linked_worktree(&f, "issue-9");
    let gone = f.root.join("second");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--force",
            gone.to_str().unwrap(),
            "issue-9",
        ],
    );
    broken_worktree(&gone, true);
    f.args.branch = Some("issue-9".into());

    git(&live, &["bisect", "start"]);
    git(&live, &["checkout", "--detach"]);
    assert_eq!(repository::gone_worktree_on(&repo, "issue-9").unwrap(), None);
    assert!(f.prepare().is_err(), "a bisected branch stays reserved");
    git(&live, &["bisect", "reset"]);

    // Stop a rebase of the branch part-way, with a clean tree.
    git(&live, &["commit", "--allow-empty", "-m", "replayed"]);
    assert!(!git_ok(&live, &["rebase", "--force-rebase", "--exec", "false", "HEAD~1"]));
    assert_eq!(repository::gone_worktree_on(&repo, "issue-9").unwrap(), None);
    assert!(f.prepare().is_err(), "a rebased branch stays reserved");
    assert_ne!(git(&repo, &["branch", "--show-current"]), "issue-9");
}

/// #17940: only a registration without a directory is stepped over. A locked
/// worktree is inspected as before, and a checkout that lost its `.git` link
/// but kept its directory — prunable to Git, yet still there — is neither
/// stepped over nor removed: it still refuses.
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_locked_or_still_present_worktree_is_treated_as_before() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let base = git(&repo, &["rev-parse", "origin/main"]);
    let locked = linked_worktree(&f, "issue-9");
    git(&repo, &["worktree", "lock", locked.to_str().unwrap()]);
    assert_eq!(f.prepare().unwrap(), base);
    assert!(locked.join("fixture").exists() && still_registered(&repo, &locked));
    // Dirt in it refuses as before: a locked worktree is still inspected.
    std::fs::write(locked.join("stray.txt"), "retain").unwrap();
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains(SEAT_DIRTY_REASON), "{error}");
    assert!(error.contains(locked.to_str().unwrap()), "{error}");
    std::fs::remove_file(locked.join("stray.txt")).unwrap();

    let unlinked = linked_worktree(&f, "issue-10");
    broken_worktree(&unlinked, false);
    assert!(
        git(&repo, &["worktree", "list", "--porcelain"]).contains("prunable"),
        "Git would prune this one too, and it is not this change's to step over"
    );
    assert!(f.prepare().is_err(), "a still-present checkout is not skipped");
    assert!(unlinked.is_dir() && !unlinked.join(".git").exists());
    assert!(still_registered(&repo, &unlinked));
    assert!(still_registered(&repo, &locked));
}

/// #17940: a locked record whose directory is gone is neither stepped over
/// nor removed — Git holds it back from `prune` for the same reason — so it
/// still refuses, now naming itself and a cure that needs no directory
/// instead of a bare "No such file or directory".
#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_locked_worktree_whose_directory_is_gone_refuses_by_name() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let gone = linked_worktree(&f, "issue-9");
    git(&repo, &["worktree", "lock", gone.to_str().unwrap()]);
    broken_worktree(&gone, true);

    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains(gone.to_str().unwrap()), "{error}");
    assert!(error.contains("locked worktree"), "{error}");
    assert!(error.contains(repository::CHECKOUT_MISSING), "{error}");
    assert!(!error.contains("worktree remove"), "removal drops private work: {error}");
    assert!(!error.contains("session attach"), "private seats reject attach: {error}");
    assert!(!error.contains("os error 2)"), "the refusal explains itself: {error}");
    // The record and its lock are left as they were.
    assert!(still_registered(&repo, &gone));
    assert!(git(&repo, &["worktree", "list", "--porcelain"])
        .lines()
        .any(|line| line == "locked"));
    assert!(!gone.exists());

    // The named cure works without the directory.
    run_seat_command(&error);
    f.prepare().unwrap();
    assert!(still_registered(&repo, &gone), "unlocked, it is stepped over, not removed");
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn discard_worktree_removes_only_the_named_dirty_worktree_and_keeps_its_branch() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let named = linked_worktree(&f, "issue-5550");
    std::fs::write(named.join("stray.txt"), "x").unwrap();
    git(&named, &["add", "."]);
    let other = linked_worktree(&f, "issue-6000");
    std::fs::write(other.join("keep.txt"), "retain").unwrap();
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.worktree = vec![named.clone()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.removed_worktrees, vec![named.display().to_string()]);
    assert!(!named.exists());
    assert!(git_ok(&repo, &["show-ref", "--verify", "refs/heads/issue-5550"]), "branch kept");
    assert!(other.join("keep.txt").exists(), "an unnamed worktree is never touched");
    assert_eq!(out.dirty_worktrees.len(), 1);
    assert_eq!(out.dirty_worktrees[0].path, other.display().to_string());
    // The seat is unwedged only once the other leftover is dealt with too.
    assert!(f.prepare().unwrap_err().to_string().contains("seat_dirty"));
    args.worktree = vec![other.clone()];
    repository::recover(&f.root, &args).unwrap();
    f.prepare().unwrap();
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn discard_worktree_refuses_unpublished_commits_main_checkout_and_unknown_paths() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    // Dirty with two... one unpublished commit on its branch (the #6016 shape).
    let work = linked_worktree(&f, "issue-6016");
    std::fs::write(work.join("fixture"), "committed").unwrap();
    git(&work, &["commit", "-am", "unpublished"]);
    std::fs::write(work.join("fixture"), "modified").unwrap();
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.worktree = vec![work.clone()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("unpublished"), "{error}");
    assert!(work.exists());
    assert_eq!(std::fs::read_to_string(work.join("fixture")).unwrap(), "modified");
    // The main checkout is never removable this way.
    args.worktree = vec![repo.clone()];
    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("main checkout"), "{error}");
    assert!(repo.join(".git").is_dir());
    // A path that is no worktree of this clone is reported, not acted on.
    let stray = f.root.join("not-a-worktree");
    std::fs::create_dir(&stray).unwrap();
    args.worktree = vec![stray.clone()];
    args.validate_worktrees = true;
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.ignored, vec![stray.display().to_string()]);
    args.validate_worktrees = false;
    assert!(repository::recover(&f.root, &args).is_err());
    assert!(stray.exists());
    // Discard still needs some scope.
    args.worktree.clear();
    assert!(repository::recover(&f.root, &args).is_err());
    // Once published, the same worktree is removable and the work survives
    // on origin.
    args.discard = false;
    args.publish = true;
    repository::recover(&f.root, &args).unwrap();
    args.publish = false;
    args.discard = true;
    args.worktree = vec![work.clone()];
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.removed_worktrees.len(), 1);
    assert!(git_ok(&f.remote, &["show-ref", "--verify", "refs/heads/issue-6016"]));
}

#[test]
fn preparation_keeps_a_fast_forwarded_draft_without_finished_pr_evidence() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let draft = linked_worktree(&f, "draft");
    std::fs::write(f.remote.join("fixture"), "B").unwrap();
    git(&f.remote, &["commit", "-am", "B"]);
    git(&draft, &["fetch", "origin"]);
    git(&draft, &["merge", "--ff-only", "origin/main"]);
    let tip = git(&draft, &["rev-parse", "HEAD"]);
    std::fs::write(f.remote.join("fixture"), "C").unwrap();
    git(&f.remote, &["commit", "-am", "C"]);
    std::fs::write(draft.join("unsaved.txt"), "preserve").unwrap();

    let lookup = |_: &Path, repository: &str, branch: &str, revision: &str| {
        assert_eq!(repository, f.args.repository);
        assert_eq!(branch, "draft");
        assert_eq!(revision, tip);
        false
    };
    let error = repository::prepare_with_pr_lookup(&f.root, &f.args, &lookup, &temp_base())
        .unwrap_err()
        .to_string();

    assert!(error.contains("seat_dirty") && error.contains("unsaved.txt"), "{error}");
    assert_eq!(std::fs::read_to_string(draft.join("unsaved.txt")).unwrap(), "preserve");
}

#[test]
fn preparation_reaps_published_finished_prs_independent_of_merge_method() {
    let _fork = fork_guard();
    for state in ["fast-forward", "squash", "closed"] {
        let f = RepoFixture::new();
        let fresh = repository::prepare(&f.root, &f.args).unwrap();
        assert!(fresh.reaped.is_empty(), "a no-reap preparation reports none");
        let worktree = linked_worktree(&f, "finished");
        let expected_path = worktree.canonicalize().unwrap().display().to_string();
        for text in ["first", "second"] {
            std::fs::write(worktree.join("fixture"), text).unwrap();
            git(&worktree, &["commit", "-am", text]);
        }
        git(&worktree, &["push", "origin", "finished"]);
        let tip = git(&worktree, &["rev-parse", "HEAD"]);
        match state {
            "fast-forward" => {
                git(&f.remote, &["merge", "--ff-only", "finished"]);
                assert_eq!(git(&f.remote, &["rev-parse", "HEAD"]), tip);
            }
            "squash" => {
                git(&f.remote, &["merge", "--squash", "finished"]);
                git(&f.remote, &["commit", "-m", "squash"]);
                assert!(!git_ok(&f.remote, &["merge-base", "--is-ancestor", &tip, "HEAD"]));
            }
            "closed" => {
                assert!(!git_ok(&f.remote, &["merge-base", "--is-ancestor", &tip, "HEAD"]));
            }
            _ => unreachable!(),
        }
        std::fs::write(worktree.join("leftover"), "abandoned").unwrap();
        git(&worktree, &["add", "leftover"]);
        let repo = f.root.join("repo").canonicalize().unwrap();
        let evidence = |cwd: &Path, repository: &str, branch: &str, revision: &str| {
            assert_eq!(cwd, repo);
            assert_eq!(repository, f.args.repository);
            assert_eq!(branch, "finished");
            assert_eq!(revision, tip);
            true
        };
        let outcome =
            repository::prepare_with_pr_lookup(&f.root, &f.args, &evidence, &temp_base()).unwrap();
        assert!(!worktree.exists(), "{state} leftover removed");
        assert_eq!(outcome.reaped, vec![expected_path], "{state} reaped worktree is reported");
        assert_eq!(git(&repo, &["rev-parse", "refs/heads/finished"]), tip);
        assert_eq!(git(&f.remote, &["rev-parse", "refs/heads/finished"]), tip);
    }
}

#[test]
fn preparation_reports_a_reaped_worktree_when_another_refuses_reuse() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let finished = linked_worktree(&f, "finished");
    git(&finished, &["push", "origin", "finished"]);
    let tip = git(&finished, &["rev-parse", "HEAD"]);
    let expected = finished.canonicalize().unwrap().display().to_string();
    std::fs::write(finished.join("leftover"), "abandoned").unwrap();

    let dirty = linked_worktree(&f, "still-active");
    std::fs::write(dirty.join("retained.txt"), "keep me").unwrap();
    let evidence =
        |_: &Path, _: &str, branch: &str, revision: &str| branch == "finished" && revision == tip;
    let refusal = repository::prepare_response(repository::prepare_with_pr_lookup(
        &f.root,
        &f.args,
        &evidence,
        &temp_base(),
    ));
    assert!(refusal["error"].as_str().unwrap().contains("seat_dirty"), "{refusal}");
    assert!(!finished.exists());
    assert_eq!(std::fs::read_to_string(dirty.join("retained.txt")).unwrap(), "keep me");
    assert_eq!(refusal["reaped_worktrees"], serde_json::json!([expected]));

    let refused_again = repository::prepare_response(repository::prepare_with_pr_lookup(
        &f.root,
        &f.args,
        &evidence,
        &temp_base(),
    ));
    assert_eq!(refused_again["error"], refusal["error"]);
    assert_eq!(refused_again["reaped_worktrees"], serde_json::json!([]));
}

#[test]
fn preparation_preserves_commits_missing_from_origin_even_with_finished_pr_evidence() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let worktree = linked_worktree(&f, "unpublished");
    std::fs::write(worktree.join("fixture"), "unpublished").unwrap();
    git(&worktree, &["commit", "-am", "unpublished"]);
    let tip = git(&worktree, &["rev-parse", "HEAD"]);
    std::fs::write(worktree.join("leftover"), "keep").unwrap();
    let lookup =
        |_: &Path, _: &str, _: &str, _: &str| panic!("unpublished tips must skip the PR read");
    let error = repository::prepare_with_pr_lookup(&f.root, &f.args, &lookup, &temp_base())
        .unwrap_err()
        .to_string();
    assert!(error.contains("seat_dirty"), "{error}");
    assert!(worktree.join("leftover").exists());
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), tip);
}

#[test]
fn preparation_and_recovery_show_tracked_cache_edits_and_main_checkout_guidance() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    std::fs::create_dir(f.remote.join(".cache")).unwrap();
    std::fs::write(f.remote.join(".cache/tracked"), "base").unwrap();
    git(&f.remote, &["add", ".cache/tracked"]);
    git(&f.remote, &["commit", "-m", "track fixture"]);
    f.prepare().unwrap();
    let main = f.root.join("repo");
    std::fs::write(main.join(".cache/tracked"), "real edit").unwrap();
    std::fs::write(main.join(".cache/ephemeral\ncache"), "untracked").unwrap();

    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("seat_dirty") && error.contains(".cache/tracked"), "{error}");
    assert!(error.contains("save or resolve its changes in place"), "{error}");
    assert!(
        !error.contains("--discard --worktree") && !error.contains("ephemeral"),
        "{error}"
    );
    let out = repository::recover(&f.root, &recover_args(&f.remote)).unwrap();
    assert_eq!(out.dirty_worktrees.len(), 1);
    let dirty = &out.dirty_worktrees[0];
    assert_eq!(dirty.path, main.display().to_string());
    assert_eq!((dirty.tracked, dirty.untracked), (1, 0));
    assert_eq!(dirty.recovery_guidance("fixture"), "save or resolve its changes in place");
}

#[test]
fn discard_validates_every_path_before_removing_any_and_deduplicates_aliases() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let main = f.root.join("repo");
    let worktree = linked_worktree(&f, "leftover");
    std::fs::write(worktree.join("keep.txt"), "keep").unwrap();
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.worktree = vec![worktree.clone(), main.clone()];
    assert!(repository::recover(&f.root, &args)
        .unwrap_err()
        .to_string()
        .contains("main checkout"));
    assert!(worktree.join("keep.txt").exists());

    let missing = f.root.join("missing");
    args.worktree = vec![worktree.clone(), missing.clone()];
    assert!(repository::recover(&f.root, &args).is_err());
    assert!(worktree.join("keep.txt").exists());

    args.validate_worktrees = true;
    let validates = repository::recover(&f.root, &args).unwrap();
    assert!(lifecycle::plan_worktree_discard(&args.worktree, &[validates])
        .unwrap_err()
        .to_string()
        .contains("nothing removed"));
    assert!(worktree.join("keep.txt").exists());

    let alias = f.root.join("alias");
    std::os::unix::fs::symlink(&worktree, &alias).unwrap();
    args.worktree = vec![worktree.clone(), alias, worktree.clone()];
    args.validate_worktrees = false;
    let out = repository::recover(&f.root, &args).unwrap();
    assert_eq!(out.removed_worktrees, vec![worktree.display().to_string()]);
    assert!(!worktree.exists());
}

#[test]
fn mixed_branch_and_worktree_discard_changes_nothing() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let main = f.root.join("repo");
    git(&main, &["switch", "-c", "unpublished"]);
    std::fs::write(main.join("fixture"), "keep this commit").unwrap();
    git(&main, &["commit", "-am", "unpublished"]);
    let tip = git(&main, &["rev-parse", "HEAD"]);
    git(&main, &["switch", "--detach", "origin/main"]);
    let mut args = recover_args(&f.remote);
    args.discard = true;
    args.branch = vec!["unpublished".into()];
    args.worktree = vec![main.clone()];

    let error = repository::recover(&f.root, &args).unwrap_err().to_string();
    assert!(error.contains("separately"), "{error}");
    assert_eq!(git(&main, &["rev-parse", "refs/heads/unpublished"]), tip);
}

#[test]
#[serial_test::serial]
#[serial_test::serial(private_workspace_fork)]
fn a_dirty_worktree_in_one_clone_does_not_refuse_the_seats_other_clone() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let additional = repository::PrepareArgs {
        account: "fixture".into(),
        repository: f.remote.to_string_lossy().into_owned(),
        base: "main".into(),
        container_id: "test-container".into(),
        branch: None,
        slug: Some("owner-repo-12345678".into()),
        mirror_objects: None,
    };
    repository::prepare(&f.root, &additional).unwrap();
    let wedged = linked_worktree(&f, "issue-5084");
    std::fs::write(wedged.join("stray.txt"), "x").unwrap();
    assert!(f.prepare().unwrap_err().to_string().contains("seat_dirty"));
    // The other repository's clone prepares regardless (#14458).
    repository::prepare(&f.root, &additional).unwrap();
}

// ---------------------------------------------------------------------------
// Origin object mirrors (#14680): seat-side borrowing and migration.
// ---------------------------------------------------------------------------

/// A bare clone of `remote`, standing in for the host daemon's mirror store.
fn bare_mirror(temp: &Path, remote: &Path) -> PathBuf {
    let mirror = temp.join("mirror.git");
    git(
        temp,
        &[
            "clone",
            "--bare",
            "--",
            &remote.to_string_lossy(),
            &mirror.to_string_lossy(),
        ],
    );
    mirror
}

/// Local (non-borrowed) object count, as `git count-objects -v` reports it.
fn local_objects(repo: &Path) -> usize {
    let out = git(repo, &["count-objects", "-v"]);
    let number = |prefix: &str| {
        out.lines()
            .find(|line| line.starts_with(prefix))
            .and_then(|line| line.split_whitespace().last())
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_default()
    };
    number("count:") + number("in-pack:")
}

/// The core #14680 migration: an existing private clone with unpublished
/// work and a dirty linked worktree borrows its mirror's published objects
/// in place — refs, index, worktree contents and unpublished commits all
/// survive, local object bytes shrink, and an interrupted migration is
/// safely retried.
#[test]
#[serial_test::serial(private_workspace_fork)]
fn a_clone_migrates_onto_its_mirror_keeping_every_local_artifact() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    git(&repo, &["switch", "-c", "unpublished"]);
    std::fs::write(repo.join("local"), "unpushed").unwrap();
    git(&repo, &["add", "local"]);
    git(&repo, &["commit", "-m", "unpublished"]);
    let unpublished = git(&repo, &["rev-parse", "unpublished"]);
    let worktree = f.root.join("issue-7");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "issue-7",
            worktree.to_str().unwrap(),
        ],
    );
    std::fs::write(worktree.join("fixture"), "edited").unwrap();
    let published = git(&f.remote, &["rev-parse", "main"]);
    let mirror = bare_mirror(f._temp.path(), &f.remote);
    let objects = mirror.join("objects").to_string_lossy().into_owned();
    let before = local_objects(&repo);

    repository::borrow_published(&repo, &objects, false).unwrap();

    // The alternate names exactly the mirror's objects directory.
    assert_eq!(
        std::fs::read_to_string(repo.join(".git/objects/info/alternates"))
            .unwrap()
            .trim(),
        objects
    );
    // Published objects are borrowed, not stored; unpublished work stays local.
    assert!(local_objects(&repo) < before, "the clone must shed published objects");
    assert_eq!(git(&repo, &["cat-file", "-e", &published]), "");
    assert_eq!(git(&repo, &["rev-parse", "unpublished"]), unpublished);
    // The dirty linked worktree keeps its edit; the index is untouched.
    assert_eq!(std::fs::read_to_string(worktree.join("fixture")).unwrap(), "edited");
    // A settled migration is a no-op, and an interrupted one (marker gone)
    // reruns to the same end state.
    repository::borrow_published(&repo, &objects, false).unwrap();
    std::fs::remove_file(repo.join(".git/objects/info/loom-migrated")).unwrap();
    repository::borrow_published(&repo, &objects, false).unwrap();
    assert_eq!(git(&repo, &["rev-parse", "unpublished"]), unpublished);
    assert_eq!(git(&repo, &["cat-file", "-e", &published]), "");
}

/// Nothing but the clone's own authorized mirror is ever accepted: a foreign
/// alternate is refused (never overwritten), and a missing, symlinked or
/// indirect mirror refuses the migration before any object moves.
#[test]
#[serial_test::serial(private_workspace_fork)]
fn borrowing_refuses_foreign_missing_or_indirect_mirrors() {
    let _fork = fork_guard();
    let f = RepoFixture::new();
    f.prepare().unwrap();
    let repo = f.root.join("repo");
    let alternates = repo.join(".git/objects/info/alternates");

    std::fs::write(&alternates, "/host/objects").unwrap();
    let error = repository::borrow_published(&repo, "/mirrors/a-b-00000000/objects", false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("foreign"), "{error}");
    assert_eq!(std::fs::read_to_string(&alternates).unwrap(), "/host/objects");
    std::fs::remove_file(&alternates).unwrap();

    let error = repository::borrow_published(&repo, "/nonexistent/objects", false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not mounted"), "{error}");

    let real = bare_mirror(f._temp.path(), &f.remote);
    let linked = f._temp.path().join("linked.git");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let error =
        repository::borrow_published(&repo, &linked.join("objects").to_string_lossy(), false)
            .unwrap_err()
            .to_string();
    assert!(error.contains("real directory"), "{error}");

    let indirect = f._temp.path().join("indirect.git");
    std::fs::create_dir_all(indirect.join("objects/info")).unwrap();
    std::fs::write(indirect.join("objects/info/alternates"), "/elsewhere/objects").unwrap();
    let error =
        repository::borrow_published(&repo, &indirect.join("objects").to_string_lossy(), false)
            .unwrap_err()
            .to_string();
    assert!(error.contains("indirect"), "{error}");
    assert!(!alternates.exists(), "no refused migration may write an alternate");
}

/// The only allowed alternate is the repository's own canonical mirror path:
/// `identify`-derived for HTTPS repositories, none at all for anything else.
#[test]
fn the_only_allowed_alternate_is_the_repositorys_own_mirror() {
    let repository = "https://forge.example/owner/repo";
    let id = identify(repository).unwrap();
    assert_eq!(
        mirror_alternate(repository).as_deref(),
        Some(format!("{MIRRORS}/{}/objects", id.slug).as_str())
    );
    assert_eq!(mirror_alternate("/tmp/remote"), None);

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let info = repo.join(".git/objects/info");
    std::fs::create_dir_all(&info).unwrap();
    // No alternate: a private clone, always supported.
    assert!(repository::verify_alternates(&repo, None).is_ok());
    // Exactly the repository's own mirror path.
    let expected = mirror_alternate(repository).unwrap();
    std::fs::write(info.join("alternates"), format!("{expected}\n")).unwrap();
    assert!(repository::verify_alternates(&repo, Some(&expected)).is_ok());
    // Another repository's mirror, an arbitrary path, or a second entry.
    for body in [
        "/mirrors/other-repo-00000000/objects\n",
        "/host/objects\n",
        &format!("{expected}\n/mirrors/a-b-11111111/objects\n"),
    ] {
        std::fs::write(info.join("alternates"), body).unwrap();
        assert!(
            repository::verify_alternates(&repo, Some(&expected)).is_err(),
            "{body:?} must be refused"
        );
    }
    // An alternate with no authorized mirror at all: preparation passes
    // `None` whenever the host bound no mirror, and must refuse every
    // alternate then — even one that happens to name the canonical path.
    std::fs::write(info.join("alternates"), format!("{expected}\n")).unwrap();
    let error = repository::verify_alternates(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("private Git objects"), "{error}");
    std::fs::write(info.join("alternates"), "/tmp/objects\n").unwrap();
    let error = repository::verify_alternates(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("private Git objects"), "{error}");
}

/// Preparation refuses a mirror path that is not the repository's own:
/// wrong-repository and arbitrary paths never reach a clone.
#[test]
#[serial_test::serial(private_workspace_fork)]
fn prepare_refuses_a_mirror_path_that_is_not_the_repositorys_own() {
    let _fork = fork_guard();
    let mut f = RepoFixture::new();
    f.args.mirror_objects = Some("/mirrors/owner-other-00000000/objects".into());
    let error = f.prepare().unwrap_err().to_string();
    assert!(error.contains("own read-only origin mirror"), "{error}");
    assert!(!f.root.join("repo").exists(), "nothing was cloned");
}

/// Only a target whose bind the container actually carries borrows; a
/// registration without a bind (added after creation) stays fully private.
#[test]
fn a_target_without_a_recorded_bind_stays_private() {
    let repository = "https://forge.example/owner/repo";
    let id = identify(repository).unwrap();
    let mut config = Config {
        schema_version: 2,
        account: "seat".into(),
        container: "c".into(),
        engine: "e".into(),
        docker_desktop: false,
        repository: repository.into(),
        base: "main".into(),
        repositories: vec![Registered {
            repository: "https://forge.example/owner/other".into(),
            base: "main".into(),
            slug: "owner-other-11111111".into(),
        }],
        volume: "v".into(),
        profile: PathBuf::from("/nonexistent"),
        gh_config: None,
        gh_gateway: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: vec![id.slug.clone()],
        image_choice: None,
    };
    assert_eq!(
        mirror::bound_objects(&config, &config.primary()).as_deref(),
        Some(mirror::in_container_objects(&id.slug).as_str())
    );
    let additional = config
        .target(Some("https://forge.example/owner/other"))
        .unwrap();
    assert_eq!(mirror::bound_objects(&config, &additional), None);
    config.mirror_binds.clear();
    assert_eq!(mirror::bound_objects(&config, &config.primary()), None);
}

#[test]
fn status_running_is_false_while_the_seat_is_restarting() {
    let state = |running, restarting| serde_json::json!({"State": {"Running": running, "Restarting": restarting}});
    // Docker reports Running=true during a crash-loop back-off (#15015).
    assert!(!lifecycle::reports_running(Some(&state(true, true))));
    assert!(lifecycle::reports_running(Some(&state(true, false))));
    assert!(!lifecycle::reports_running(Some(&state(false, false))));
    // A missing `Restarting` key is not restarting; no container is not running.
    assert!(lifecycle::reports_running(Some(
        &serde_json::json!({"State": {"Running": true}})
    )));
    assert!(!lifecycle::reports_running(None));
}

#[test]
fn save_writes_pretty_private_json_atomically_and_requires_existing_parent_dir() {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("seat");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&dir).unwrap();

    let make_config = |base: &str| Config {
        schema_version: 2,
        account: "seat".into(),
        container: "c".into(),
        engine: "e".into(),
        docker_desktop: false,
        repository: "https://forge.example/owner/repo".into(),
        base: base.into(),
        repositories: Vec::new(),
        volume: "v".into(),
        profile: PathBuf::from("/nonexistent"),
        gh_config: None,
        gh_gateway: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    };

    let path = dir.join("workspace.json");
    let first = make_config("main");
    save(&path, &first).unwrap();
    assert_eq!(load(&dir).unwrap(), first);
    assert_eq!(std::fs::read(&path).unwrap(), serde_json::to_vec_pretty(&first).unwrap());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "0700 session directory mode must be preserved"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "saved state file must be owner-only (0600)"
        );
        // Loosen existing file mode to verify atomic replacement restores 0600.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    let second = make_config("next");
    save(&path, &second).unwrap();
    assert_eq!(load(&dir).unwrap(), second);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "overwritten state file must remain owner-only (0600)"
        );
    }

    let entries: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !entries
            .iter()
            .any(|name| crate::fs_util::is_staging_name(name)),
        "staging residue left in state directory: {entries:?}"
    );
    assert_eq!(entries, vec!["workspace.json".to_string()]);

    #[cfg(unix)]
    {
        // A host-level symlinked ancestor prefix (e.g. macOS `/var -> /private/var`)
        // must still be accepted when the resolved parent directory exists.
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        let real_root = td.path().join("real");
        let real_seat = real_root.join("seat");
        std::fs::create_dir(&real_root).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&real_seat)
            .unwrap();
        let link_root = td.path().join("link");
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
        let via_link = link_root.join("seat/workspace.json");
        save(&via_link, &second).unwrap();
        assert_eq!(load(&real_seat).unwrap(), second);
        assert_eq!(
            std::fs::metadata(real_seat.join("workspace.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // Missing parent directory must error without creating directories under ambient umask.
    let missing_root = td.path().join("absent");
    let missing_path = missing_root.join("nested/workspace.json");
    assert!(save(&missing_path, &first).is_err());
    assert!(!missing_root.exists(), "save must not create missing parent directories");

    // Non-directory parent must error.
    let regular_file = td.path().join("not-a-dir");
    std::fs::write(&regular_file, b"file").unwrap();
    assert!(save(&regular_file.join("workspace.json"), &first).is_err());

    // Missing (`None`) or empty (`""`) parent must error without writing to cwd.
    assert!(save(Path::new(""), &first).is_err());
    let bare = Path::new("loom-test-bare-save-15611.json");
    let bare_res = save(bare, &first);
    let _ = std::fs::remove_file(bare);
    assert!(bare_res.is_err(), "bare filename with empty parent must be rejected");
}

/// #17271: a private-clone seat mounts the daemon's `.loom/gh-config-gateway`
/// read-only at `/run/loom/.loom/gh-config-gateway` (keeping the
/// `.loom/gh-config-gateway` suffix `safe_base` requires) and exports
/// `LOOM_GH_GATEWAY_DIR`, while legacy `workspace.json` files without
/// `gh_gateway` keep deserializing and validating as `None`.
#[test]
fn private_workspace_gh_gateway_mount_validation_and_backwards_compat() {
    let legacy = serde_json::json!({
        "schema_version": 1,
        "account": "account",
        "container": "session",
        "engine": "engine",
        "repository": "https://forge.example/a/b.git",
        "base": "main",
        "volume": "private-volume",
        "profile": "/external/account",
        "gh_config": null
    });
    let parsed: Config = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed.gh_gateway, None);

    let mut cfg = config();
    let gw_host = PathBuf::from("/daemon/.loom/gh-config-gateway");
    cfg.gh_gateway = Some(gw_host.clone());

    let mut state = serde_json::json!({
        "Config": {
            "Labels": {
                "loom.workspace-mode": MODE,
                "loom.account": cfg.account,
                "loom.repository": cfg.repository,
                "loom.workspace": REPO
            },
            "User": "1000:1000",
            "Entrypoint": ["/usr/bin/tini"],
            "Cmd": ["--", "/bin/sleep", "infinity"]
        },
        "HostConfig": {
            "Privileged": false,
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"]
        },
        "Mounts": [
            {"Destination": ROOT, "Type": "volume", "Name": cfg.volume, "RW": true},
            {"Destination": PROFILE, "Type": "bind", "Source": cfg.profile, "RW": true},
            {"Destination": GH_GATEWAY, "Type": "bind", "Source": gw_host, "RW": false}
        ]
    });
    for name in bundle::PROFILE_CONTROLS {
        state["Mounts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "Destination": bundle::control_destination(name),
                "Type": "bind",
                "Source": cfg.profile.join(name),
                "RW": false,
            }));
    }
    docker::validate_settings(&cfg, &state).unwrap();

    // Writable gateway bind is refused.
    let mut rw = state.clone();
    rw["Mounts"][2]["RW"] = serde_json::json!(true);
    assert!(docker::validate_settings(&cfg, &rw).is_err());

    // Wrong host source is refused.
    let mut wrong_src = state.clone();
    wrong_src["Mounts"][2]["Source"] = serde_json::json!("/elsewhere/.loom/gh-config-gateway");
    assert!(docker::validate_settings(&cfg, &wrong_src).is_err());

    // Missing gateway mount when config expects one is refused.
    let mut missing = state.clone();
    missing["Mounts"].as_array_mut().unwrap().remove(2);
    assert!(docker::validate_settings(&cfg, &missing).is_err());
    // ...while a legacy config with `gh_gateway: None` validates that same container.
    assert!(docker::validate_settings(&parsed, &missing).is_ok());
}

#[cfg(unix)]
#[test]
fn resolve_gh_gateway_selects_trusted_publication_and_refuses_symlinks() {
    use std::os::unix::fs::PermissionsExt;
    let td = tempfile::tempdir().unwrap();
    let ws = td.path().join("ws");
    let gw = ws.join(".loom").join(crate::forge_gateway::DIR_NAME);
    std::fs::create_dir_all(&gw).unwrap();
    std::fs::set_permissions(&gw, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(gw.join("gh-ok"), "/usr/bin/gh").unwrap();
    std::fs::set_permissions(gw.join("gh-ok"), std::fs::Permissions::from_mode(0o600)).unwrap();

    let resolved = lifecycle::resolve_gh_gateway_with(&ws, None, None, None, None).unwrap();
    assert_eq!(resolved, gw.canonicalize().unwrap());

    // Without gh-ok marker, safe_base fails and nothing is returned.
    std::fs::remove_file(gw.join("gh-ok")).unwrap();
    assert!(lifecycle::resolve_gh_gateway_with(&ws, None, None, None, None).is_none());

    // A symlinked `.loom` is never followed even if the target is a valid safe_base.
    let real = td.path().join("real");
    let real_gw = real.join(".loom").join(crate::forge_gateway::DIR_NAME);
    std::fs::create_dir_all(&real_gw).unwrap();
    std::fs::set_permissions(&real_gw, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(real_gw.join("gh-ok"), "/usr/bin/gh").unwrap();
    std::fs::set_permissions(real_gw.join("gh-ok"), std::fs::Permissions::from_mode(0o600))
        .unwrap();
    let aliased = td.path().join("aliased");
    std::fs::create_dir_all(&aliased).unwrap();
    std::os::unix::fs::symlink(real.join(".loom"), aliased.join(".loom")).unwrap();
    assert!(lifecycle::resolve_gh_gateway_with(&aliased, None, None, None, None).is_none());
}
