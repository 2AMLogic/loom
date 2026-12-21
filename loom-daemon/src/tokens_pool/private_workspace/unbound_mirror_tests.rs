//! #17459: a seat clone that borrows its own canonical mirror but is
//! prepared without that bind is made self-owned from origin instead of
//! being refused for good. Pinned here against a fake relay on loopback,
//! through the ordinary worker `prepare` entry: both clone layouts, what
//! survives, what refuses and with which remedy, and how the next
//! preparation resumes an interrupted recovery.

use super::git_relay::{RelayRead, RELAY_HEADER_ENV, RELAY_URL_ENV};
use super::git_relay_tests::{FakeEndpoint, Surface, SYNTHETIC_HEADER};
use super::*;
use crate::test_git_helpers::{commit_file, configure, git_out, run as git};
use serial_test::serial;
use std::os::unix::ffi::OsStrExt;

const CANONICAL: &str = "https://forge.example/acme/widget";
const ACCOUNT: &str = "fixture";
const SAVED_ALTERNATE: &str = ".git/objects/info/alternates.loom-recovering";

fn no_finished_pr(_: &Path, _: &str, _: &str, _: &str) -> bool {
    false
}

/// `git status --porcelain=v1` lines, verbatim: the leading status column
/// is the point of the comparison.
fn status_lines(worktree: &Path) -> Vec<String> {
    let out = git_out(worktree, &["status", "--porcelain=v1", "--untracked-files=all"]);
    assert!(
        out.status.success(),
        "git status failed in {}: {}",
        worktree.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    /// The legacy clone at `<volume>/repo`.
    Primary,
    /// A registered clone at `<volume>/work/<slug>`.
    Additional,
}

/// A seat whose clone borrows its canonical mirror exactly as a container
/// created before #17257 left it: published objects shed into the host's
/// mirror store, the alternate naming `/mirrors/<slug>/objects` — a path
/// this test host cannot mount either — and no bind handed down.
pub(super) struct BorrowingSeat {
    _temp: tempfile::TempDir,
    /// The working clone origin's new history is committed in.
    origin_work: PathBuf,
    /// The bare origin the relay serves.
    origin: PathBuf,
    /// The host's mirror store: what the clone shed its published objects
    /// into. Absent once [`Self::drop_host_mirror`] ran.
    host_mirror: PathBuf,
    /// The seat volume (`/workspace` in a container).
    pub(super) volume: PathBuf,
    relay: FakeEndpoint,
    relay_url: String,
    layout: Layout,
    canonical: String,
    account: String,
}

/// The `<owner>/<name>` path of a canonical repository URL.
fn owner_name(canonical: &str) -> String {
    let url = reqwest::Url::parse(canonical).unwrap();
    let segments: Vec<&str> = url.path().trim_matches('/').split('/').collect();
    segments[segments.len() - 2..].join("/")
}

impl BorrowingSeat {
    fn new(layout: Layout, dirty: bool) -> (Self, LocalWork) {
        Self::new_for(CANONICAL, ACCOUNT, layout, dirty)
    }

    /// The seat for `canonical` (an `https://host/owner/name` the fake relay
    /// serves) and an account name, its clone carrying local work.
    pub(super) fn new_for(
        canonical: &str,
        account: &str,
        layout: Layout,
        dirty: bool,
    ) -> (Self, LocalWork) {
        let temp = tempfile::tempdir().unwrap();
        let origin_work = temp.path().join("origin");
        std::fs::create_dir(&origin_work).unwrap();
        git(&origin_work, &["init", "-q", "-b", "main"]);
        configure(&origin_work);
        commit_file(&origin_work, "fixture", "base", "base");
        // A published branch the seat builds an issue on.
        git(&origin_work, &["switch", "-q", "-c", "feat"]);
        commit_file(&origin_work, "feature", "published", "published work");
        git(&origin_work, &["switch", "-q", "main"]);
        let origin = temp.path().join("origin.git");
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                "--no-local",
                &origin_work.display().to_string(),
                &origin.display().to_string(),
            ],
        );
        let relay = FakeEndpoint::start(Surface::Git {
            backing: origin.clone(),
            receive: false,
        });
        let volume = temp.path().join("volume");
        std::fs::create_dir(&volume).unwrap();
        let relay_url = relay.url(&format!("{}.git", owner_name(canonical)));
        let mut seat = Self {
            _temp: temp,
            origin_work,
            origin,
            host_mirror: PathBuf::new(),
            volume,
            relay,
            relay_url,
            layout,
            canonical: canonical.to_owned(),
            account: account.to_owned(),
        };
        // The clones as preparation first makes them, read through the relay.
        seat.prepare_as(Layout::Primary, None)
            .expect("the primary clone prepares");
        if layout == Layout::Additional {
            seat.prepare_as(Layout::Additional, None)
                .expect("the additional clone prepares");
        }
        let work = seat.add_local_work(dirty);
        // A tracking ref for a branch origin no longer serves: what the
        // seat's next `fetch --prune` deletes.
        git(&seat.repo(), &["update-ref", "refs/remotes/origin/retired", "origin/feat"]);
        // Then borrowing, as `borrow_published` leaves a seat whose container
        // carries the bind: published objects shed, alternate and marker
        // naming the bind.
        let host_mirror = seat._temp.path().join("mirror.git");
        git(
            seat._temp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                "--no-local",
                &seat.origin.display().to_string(),
                &host_mirror.display().to_string(),
            ],
        );
        seat.host_mirror = host_mirror;
        seat.shed_into_mirror(&seat.repo());
        (seat, work)
    }

    fn slug(&self) -> String {
        identify(&self.canonical).unwrap().slug
    }

    /// The in-container bind path of this repository's mirror.
    pub(super) fn canonical(&self) -> String {
        mirror_alternate(&self.canonical).unwrap()
    }

    pub(super) fn repo(&self) -> PathBuf {
        match self.layout {
            Layout::Primary => self.volume.join("repo"),
            Layout::Additional => self.volume.join("work").join(self.slug()),
        }
    }

    pub(super) fn relay(&self) -> RelayRead {
        let vars = [
            (RELAY_URL_ENV, self.relay_url.as_str()),
            (RELAY_HEADER_ENV, SYNTHETIC_HEADER),
        ];
        RelayRead::from_env_for(&self.canonical, &|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        })
        .expect("the relay contract holds")
        .expect("the relay route is present")
    }

    /// The ordinary worker preparation of this seat's clone, with exactly
    /// the `--mirror-objects` the host would hand down: none for a seat
    /// created without the bind.
    fn prepare_as(
        &self,
        layout: Layout,
        mirror_objects: Option<String>,
    ) -> Result<repository::PrepareOutcome, repository::PrepareFailure> {
        self.prepare_as_with_lookup(layout, mirror_objects, &no_finished_pr)
    }

    fn prepare_as_with_lookup(
        &self,
        layout: Layout,
        mirror_objects: Option<String>,
        has_finished_pr: &dyn Fn(&Path, &str, &str, &str) -> bool,
    ) -> Result<repository::PrepareOutcome, repository::PrepareFailure> {
        let relay = self.relay();
        let args = repository::PrepareArgs {
            account: self.account.clone(),
            repository: self.canonical.clone(),
            base: "main".into(),
            container_id: "test-container".into(),
            branch: None,
            slug: match layout {
                Layout::Primary => None,
                Layout::Additional => Some(self.slug()),
            },
            mirror_objects,
        };
        repository::prepare_with_relay(
            &self.volume,
            &args,
            has_finished_pr,
            self._temp.path(),
            Some(&relay),
        )
    }

    fn prepare(&self) -> Result<repository::PrepareOutcome, repository::PrepareFailure> {
        self.prepare_as(self.layout, None)
    }

    /// Migrate `repo` onto a mirror, then re-point the alternate at the
    /// bind's in-container path, which no test host can mount.
    fn shed_into_mirror(&self, repo: &Path) {
        repository::borrow_published(
            repo,
            &self.host_mirror.join("objects").display().to_string(),
            false,
        )
        .unwrap();
        self.write_alternate(repo, &self.canonical());
        std::fs::write(repo.join(repository::MIRROR_MIGRATED), format!("{}\n", self.canonical()))
            .unwrap();
    }

    fn write_alternate(&self, repo: &Path, content: &str) {
        std::fs::create_dir_all(repo.join(".git/objects/info")).unwrap();
        std::fs::write(repo.join(".git/objects/info/alternates"), format!("{content}\n")).unwrap();
    }

    fn alternate(&self, repo: &Path) -> String {
        std::fs::read_to_string(repo.join(".git/objects/info/alternates")).unwrap()
    }

    /// The host mirror store gone for good (a repository the host never
    /// kept a mirror of): the shed objects exist only on origin.
    pub(super) fn drop_host_mirror(&self) {
        std::fs::remove_dir_all(&self.host_mirror).unwrap();
    }

    /// The staging directory and the former cleanup path.
    fn recovery_dirs(&self) -> (PathBuf, PathBuf) {
        let name = match self.layout {
            Layout::Primary => "repo".to_owned(),
            Layout::Additional => self.slug(),
        };
        let work = self.volume.join("work");
        (
            work.join(format!(".recovering-{name}")),
            work.join(format!(".discarding-{name}")),
        )
    }

    /// The private temp base its preparations probe.
    pub(super) fn temp(&self) -> &Path {
        self._temp.path()
    }

    /// Publish one more commit on origin's `main`.
    pub(super) fn advance_origin(&self, name: &str) -> String {
        let revision = commit_file(&self.origin_work, name, name, name);
        git(
            &self.origin_work,
            &[
                "push",
                "-q",
                &self.origin.display().to_string(),
                "main:main",
            ],
        );
        revision
    }

    fn objects_dir(&self) -> PathBuf {
        self.repo().join(".git/objects")
    }

    fn tracking_refs(&self) -> String {
        git(
            &self.repo(),
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/remotes/origin/",
            ],
        )
    }

    fn restore_test_mirror(&self) {
        self.write_alternate(&self.repo(), &self.host_mirror.join("objects").display().to_string());
    }

    fn remove_feature_worktree(&self, work: &LocalWork) {
        self.restore_test_mirror();
        let repo = self.repo();
        git(&repo, &["worktree", "remove", work.worktree.to_str().unwrap()]);
        git(&repo, &["branch", "-D", "feature/issue-7"]);
        self.write_alternate(&repo, &self.canonical());
    }

    fn push_origin(&self, refspec: &str) {
        git(&self.origin_work, &["push", "-q", self.origin.to_str().unwrap(), refspec]);
    }

    fn squash_and_delete_feature(&self) {
        git(&self.origin_work, &["switch", "-q", "main"]);
        git(&self.origin_work, &["merge", "-q", "--squash", "feat"]);
        git(&self.origin_work, &["commit", "-q", "-m", "squash feat"]);
        git(
            &self.origin_work,
            &[
                "push",
                "-q",
                self.origin.to_str().unwrap(),
                "main:main",
                ":feat",
            ],
        );
    }

    /// Every object file of the clone, packs and loose objects alike, as
    /// paths relative to `objects/`.
    fn object_files(&self) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    if entry.file_name() != "info" {
                        walk(root, &path, out);
                    }
                } else {
                    out.push(path.strip_prefix(root).unwrap().display().to_string());
                }
            }
        }
        let mut files = Vec::new();
        walk(&self.objects_dir(), &self.objects_dir(), &mut files);
        files.sort();
        files
    }
}

/// The local work a seat carries between steps.
pub(super) struct LocalWork {
    /// The tip of a branch origin has never seen.
    unpublished: String,
    /// A published commit the seat's branch was cut from.
    published: String,
    /// The tip of the worktree's branch.
    branch_tip: String,
    /// A linked worktree, edited or clean as the test made it.
    worktree: PathBuf,
    dirty: bool,
}

impl BorrowingSeat {
    /// A local unpublished branch, plus a linked worktree on a branch cut
    /// from published work; `dirty` leaves staged, unstaged and untracked
    /// edits in the worktree.
    fn add_local_work(&self, dirty: bool) -> LocalWork {
        let repo = self.repo();
        git(&repo, &["switch", "-q", "-c", "unpublished", "origin/main"]);
        let unpublished = commit_file(&repo, "unpublished", "never pushed", "unpublished");
        let worktree = self.volume.join("issue-7");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/issue-7",
                &worktree.display().to_string(),
                "origin/feat",
            ],
        );
        if dirty {
            std::fs::write(worktree.join("staged"), "staged edit\n").unwrap();
            git(&worktree, &["add", "staged"]);
            std::fs::write(worktree.join("feature"), "unstaged edit\n").unwrap();
            std::fs::write(worktree.join("notes"), "untracked\n").unwrap();
        }
        let published = git(&repo, &["rev-parse", "origin/feat"]);
        LocalWork {
            unpublished,
            published: published.clone(),
            branch_tip: published,
            worktree,
            dirty,
        }
    }

    fn assert_dirty_worktree(&self, work: &LocalWork) {
        assert_eq!(
            status_lines(&work.worktree),
            vec![" M feature", "A  staged", "?? notes"],
            "the staged, unstaged and untracked edits are intact"
        );
        self.assert_dirty_files(work);
    }

    /// The edited, staged and untracked files themselves, byte for byte —
    /// all Git can be asked for when the worktree's own HEAD is unreadable.
    fn assert_dirty_files(&self, work: &LocalWork) {
        assert_eq!(std::fs::read_to_string(work.worktree.join("staged")).unwrap(), "staged edit\n");
        assert_eq!(
            std::fs::read_to_string(work.worktree.join("feature")).unwrap(),
            "unstaged edit\n"
        );
        assert_eq!(std::fs::read_to_string(work.worktree.join("notes")).unwrap(), "untracked\n");
    }

    /// The clone is self-owned and admission-ready with neither mirror nor
    /// alternate, and every piece of `work` survived: the published and the
    /// unpublished commit resolve, Git object connectivity passes, and
    /// nothing of the recovery remains on the volume. The host mirror must
    /// already be gone, so nothing here can lean on it.
    pub(super) fn assert_self_owned(&self, work: &LocalWork) {
        let repo = self.repo();
        let info = repo.join(".git/objects/info");
        assert!(!self.host_mirror.exists(), "no mirror is in reach of this proof");
        assert!(!info.join("alternates").exists(), "the alternate is gone");
        assert!(!repo.join(SAVED_ALTERNATE).exists());
        assert!(!repo.join(repository::MIRROR_MIGRATED).exists());
        // What `containment::in_bound_container` asks of the clone at
        // admission: no alternate at all is the always-supported shape.
        repository::verify_alternates(&repo, Some(&self.canonical())).unwrap();
        assert_eq!(git(&repo, &["rev-parse", "unpublished"]), work.unpublished);
        assert_eq!(git(&repo, &["rev-parse", "origin/feat"]), work.published);
        git(&repo, &["cat-file", "-e", &format!("{}^{{tree}}", work.unpublished)]);
        assert_eq!(
            git(&repo, &["rev-parse", "feature/issue-7"]),
            work.branch_tip,
            "the worktree's branch tip resolves"
        );
        git(&repo, &["fsck", "--full"]);
        let (staging, garbage) = self.recovery_dirs();
        assert!(!staging.exists() && !garbage.exists(), "no staging residue");
        if work.dirty {
            self.assert_dirty_worktree(work);
        } else {
            assert_eq!(status_lines(&work.worktree), Vec::<String>::new());
        }
        assert!(
            git(
                &repo,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/remotes/origin/retired"
                ]
            )
            .is_empty(),
            "the stale tracking ref went the way fetch --prune takes it"
        );
    }

    /// After a preparation that completed: the main checkout sits on
    /// origin's base.
    pub(super) fn assert_on_base(&self, base: &str) {
        assert_eq!(git(&self.repo(), &["rev-parse", "HEAD"]), base);
        assert_eq!(git(&self.repo(), &["rev-parse", "origin/main"]), base);
    }

    /// The clone is a borrowing clone again, exactly as it was found, and
    /// restoring its mirror (what recreating the seat with the bind does)
    /// makes every piece of `work` reachable.
    fn assert_still_borrowing(&self, work: &LocalWork) {
        let repo = self.repo();
        assert_eq!(self.alternate(&repo), format!("{}\n", self.canonical()));
        assert!(!repo.join(SAVED_ALTERNATE).exists());
        assert!(
            repository::verify_alternates(&repo, None).is_err(),
            "no partial replacement was published: the clone still borrows"
        );
        assert!(
            std::fs::read_to_string(repo.join(repository::MIRROR_MIGRATED))
                .is_ok_and(|marker| marker.trim() == self.canonical()),
            "the migration marker is as it was found"
        );
        let (staging, garbage) = self.recovery_dirs();
        assert!(!staging.exists() && !garbage.exists(), "no staging residue");
        self.restore_test_mirror();
        assert_eq!(git(&repo, &["rev-parse", "unpublished"]), work.unpublished);
        git(&repo, &["fsck", "--full"]);
    }
}

/// AC1 + AC2, the legacy primary layout and a host mirror that exists but is
/// not bound into the container: the ordinary preparation of a borrowing
/// clone with no bind makes it self-owned, and the dirty refusal that
/// follows is the one every dirty seat gets — the recovery kept the
/// unpublished branch and the staged, unstaged and untracked edits.
#[test]
#[serial(private_workspace_fork)]
fn a_primary_borrowing_clone_prepares_self_owned_keeping_dirty_work() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, true);
    let base = seat.advance_origin("second");
    assert!(seat.host_mirror.exists(), "the host still holds the mirror");

    let failure = seat
        .prepare()
        .expect_err("a dirty worktree still refuses the seat");
    assert!(failure.to_string().contains(SEAT_DIRTY_REASON), "{failure}");
    assert!(failure.reaped.is_empty());

    seat.drop_host_mirror();
    seat.assert_self_owned(&work);

    // Committed, the same worktree is reused through a plain preparation:
    // nothing is left to recover.
    git(&work.worktree, &["add", "-A"]);
    git(&work.worktree, &["commit", "-q", "-m", "wip"]);
    let committed = git(&work.worktree, &["rev-parse", "HEAD"]);
    let outcome = seat
        .prepare()
        .expect("the recovered clone prepares like any private one");
    assert_eq!(outcome.revision, base);
    assert!(!outcome.recovered, "a self-owned clone has nothing left to recover");
    seat.assert_on_base(&base);
    let clean = LocalWork {
        unpublished: work.unpublished.clone(),
        published: work.published.clone(),
        branch_tip: committed.clone(),
        worktree: work.worktree.clone(),
        dirty: false,
    };
    seat.assert_self_owned(&clean);
    assert_eq!(git(&seat.repo(), &["rev-parse", "feature/issue-7"]), committed);
}

/// AC1 + AC2, the additional registered layout and no mirror on the host at
/// all: preparation completes, reports the recovery, and admission's own
/// check accepts the clone without a mirror or alternate.
#[test]
#[serial(private_workspace_fork)]
fn an_additional_borrowing_clone_prepares_self_owned_with_no_host_mirror() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Additional, false);
    let base = seat.advance_origin("second");
    seat.drop_host_mirror();

    let outcome = seat.prepare().expect("the borrowing clone is recovered");
    assert!(outcome.recovered, "preparation reports what it did");
    assert_eq!(
        repository::prepare_response(Ok(outcome.clone()))["recovered"],
        serde_json::json!(true)
    );
    assert_eq!(outcome.revision, base, "origin's current base is resolved");
    // Every read came through the relay the host proved, key and all.
    assert!(
        seat.relay
            .requests()
            .iter()
            .filter(|seen| seen.method == "POST" && seen.has("git-upload-pack"))
            .count()
            >= 2,
        "the recovery clone read origin through the relay"
    );
    for seen in seat.relay.requests() {
        assert_eq!(seen.authorization.as_deref(), Some("Bearer synthetic-relay-key-14935"));
    }
    seat.assert_on_base(&base);
    seat.assert_self_owned(&work);
}

/// AC3: a commit the clone references that origin no longer serves — a
/// branch squash-merged and deleted since the seat borrowed it — cannot be
/// restored. Preparation names the remedy, leaves the clone borrowing with
/// its local work recoverable, and publishes no partial replacement, with
/// the host mirror present but unbound and with it absent altogether.
#[test]
#[serial(private_workspace_fork)]
fn an_object_origin_no_longer_serves_refuses_with_the_remedy_and_keeps_the_clone() {
    let _fork = super::tests::fork_guard();
    for host_mirror in [true, false] {
        let (seat, work) = BorrowingSeat::new(Layout::Primary, true);
        // The seat's branch was cut from published work it borrowed...
        let dropped = work.published.clone();
        // ...which origin then squash-merges and deletes.
        seat.squash_and_delete_feature();
        assert!(
            git_out(&seat.origin, &["cat-file", "-e", &dropped])
                .status
                .success(),
            "origin's store still holds the dropped commit, but no longer serves it"
        );
        if !host_mirror {
            seat.drop_host_mirror();
        }

        let refs = seat.tracking_refs();
        let objects = seat.object_files();
        for revision in ["first retry", "second retry"] {
            seat.advance_origin(revision);
            let failure = seat
                .prepare()
                .expect_err("a dropped object cannot be restored");
            let text = failure.to_string();
            assert!(text.contains(repository::UNBOUND_BORROWER), "{text}");
            assert!(text.contains("workspace Git fsck failed"), "{text}");
            assert!(text.contains("recreate the seat with its mirror bind"), "{text}");
            assert!(text.contains(&format!("accounts session attach {}", seat.account)), "{text}");
            assert!(text.contains("git fsck --connectivity-only`"), "{text}");
            assert!(!text.contains(SEAT_DIRTY_REASON), "{text}");
            assert_eq!(seat.tracking_refs(), refs, "proof refusal keeps all tracking refs");
            assert_eq!(seat.object_files(), objects, "proof refusal installs no origin packs");
            assert!(!seat.recovery_dirs().0.exists(), "the refused proof's snapshot is discarded");
        }

        if host_mirror {
            // Restoring the mirror (what recreating the seat with the bind
            // does) reaches every piece of the seat's work again.
            seat.assert_still_borrowing(&work);
        } else {
            let repo = seat.repo();
            assert_eq!(seat.alternate(&repo), format!("{}\n", seat.canonical()));
            assert!(!repo.join(SAVED_ALTERNATE).exists());
            assert!(repository::verify_alternates(&repo, None).is_err());
            seat.assert_dirty_files(&work);
        }
    }
}

#[test]
#[serial(private_workspace_fork)]
fn an_older_stash_blocks_recovery_until_its_base_is_available() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    seat.remove_feature_worktree(&work);
    let repo = seat.repo();
    seat.restore_test_mirror();
    for (branch, base, body, message) in [
        ("old-stash-base", "origin/feat", "old stash content", b"older\xff".as_slice()),
        ("new-stash-base", "origin/main", "new stash content", b"newer".as_slice()),
    ] {
        git(&repo, &["switch", "-c", branch, base]);
        std::fs::write(repo.join("fixture"), body).unwrap();
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["stash", "push", "-m"])
            .arg(std::ffi::OsStr::from_bytes(message))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    assert!(std::fs::read(repo.join(".git/logs/refs/stash"))
        .unwrap()
        .contains(&0xff));
    git(&repo, &["branch", "-D", "old-stash-base"]);
    let older = git(&repo, &["stash", "show", "-p", "stash@{1}"]);
    let newer = git(&repo, &["stash", "show", "-p", "stash@{0}"]);
    assert!(older.contains("old stash content") && newer.contains("new stash content"));
    seat.write_alternate(&repo, &seat.canonical());
    seat.push_origin(":feat");

    let refs = seat.tracking_refs();
    let objects = seat.object_files();
    let failure = seat
        .prepare()
        .expect_err("the older stash's base is unavailable");
    assert!(
        failure
            .to_string()
            .contains("could not prove local work connects"),
        "{failure}"
    );
    assert_eq!(seat.tracking_refs(), refs);
    assert_eq!(seat.object_files(), objects);
    assert_eq!(seat.alternate(&repo), format!("{}\n", seat.canonical()));

    seat.push_origin("feat:feat");
    seat.drop_host_mirror();
    assert!(seat.prepare().unwrap().recovered);
    assert_eq!(git(&repo, &["stash", "show", "-p", "stash@{1}"]), older);
    assert_eq!(git(&repo, &["stash", "show", "-p", "stash@{0}"]), newer);
    git(&repo, &["fsck", "--full"]);
}

#[test]
#[serial(private_workspace_fork)]
fn a_force_pushed_tracking_tip_is_updated_with_the_prune_in_one_transaction() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    seat.remove_feature_worktree(&work);
    let repo = seat.repo();
    seat.restore_test_mirror();
    let updated_log = repo.join(".git/logs/refs/remotes/origin/feat");
    let pruned_log = repo.join(".git/logs/refs/remotes/origin/retired");
    std::fs::write(
        &updated_log,
        format!("{0} {0} Loom Test <loom@example.com> 1 +0000\tfetch\n", work.published),
    )
    .unwrap();
    assert!(pruned_log.is_file());
    git(&repo, &["pack-refs", "--all"]);
    seat.write_alternate(&repo, &seat.canonical());
    let replacement = seat.advance_origin("replacement");
    seat.push_origin("+main:feat");
    seat.drop_host_mirror();

    let refs = seat.tracking_refs();
    let objects = seat.object_files();
    let lock = repo.join(".git/refs/remotes/origin/retired.lock");
    std::fs::write(&lock, "").unwrap();
    let failure = seat
        .prepare()
        .expect_err("a locked ref prevents the whole transaction");
    assert!(
        failure
            .to_string()
            .contains("could not reconcile origin tracking refs"),
        "{failure}"
    );
    assert_eq!(seat.tracking_refs(), refs);
    assert_eq!(seat.object_files(), objects);
    assert_eq!(seat.alternate(&repo), format!("{}\n", seat.canonical()));
    assert!(lock.is_file(), "the unrelated lock survives");
    std::fs::remove_file(lock).unwrap();

    assert!(seat.prepare().unwrap().recovered);
    assert_eq!(git(&repo, &["rev-parse", "origin/feat"]), replacement);
    assert!(!seat.tracking_refs().contains("origin/retired"));
    assert!(!updated_log.exists() && !pruned_log.exists());
    assert_eq!(git(&repo, &["rev-parse", "unpublished"]), work.unpublished);
    assert!(!repo.join(".git/objects/info/alternates").exists());
    git(&repo, &["fsck", "--connectivity-only", "--no-reflogs"]);
}

#[test]
#[serial(private_workspace_fork)]
fn an_unfinished_linked_merge_keeps_its_parent_and_can_use_an_advertised_pull_ref() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    seat.remove_feature_worktree(&work);
    let repo = seat.repo();
    seat.restore_test_mirror();
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "pending-merge",
            work.worktree.to_str().unwrap(),
            "origin/main",
        ],
    );
    configure(&work.worktree);
    git(&work.worktree, &["merge", "--no-commit", "--no-ff", "origin/feat"]);
    assert_eq!(git(&work.worktree, &["rev-parse", "MERGE_HEAD"]), work.published);
    seat.write_alternate(&repo, &seat.canonical());
    seat.squash_and_delete_feature();

    let refs = seat.tracking_refs();
    let failure = seat
        .prepare()
        .expect_err("the pending merge parent must be available");
    assert!(
        failure
            .to_string()
            .contains("could not prove local work connects"),
        "{failure}"
    );
    assert_eq!(seat.tracking_refs(), refs);
    assert!(repo.join(".git/objects/info/alternates").exists());

    seat.push_origin("feat:refs/pull/7/head");
    seat.drop_host_mirror();
    let failure = seat
        .prepare()
        .expect_err("ordinary preparation still sees the uncommitted merge");
    assert!(failure.to_string().contains(SEAT_DIRTY_REASON), "{failure}");
    assert!(!repo.join(".git/objects/info/alternates").exists());
    git(&work.worktree, &["commit", "--no-edit"]);
    assert_eq!(git(&work.worktree, &["rev-parse", "HEAD^2"]), work.published);
}

/// #17513: the connectivity proof reads what detaching the alternate would
/// orphan — a root-level ref (`ORIG_HEAD` on its own, or a custom
/// `SAVED_HEAD`) and every reflog entry — by the operator's ruling. A commit
/// origin no longer serves, named only there, refuses the recovery before
/// anything is installed; once origin serves it again the recovery
/// completes and the name still resolves. An entry that cannot be read at
/// all refuses the same way, until it is moved aside.
#[test]
#[serial(private_workspace_fork)]
fn root_refs_and_reflogs_are_proven_before_the_alternate_is_detached() {
    use std::io::Write;

    let _fork = super::tests::fork_guard();
    for name in ["ORIG_HEAD", "SAVED_HEAD", "reflog"] {
        let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
        seat.remove_feature_worktree(&work);
        let repo = seat.repo();
        seat.restore_test_mirror();
        let dropped = work.published.clone();
        let git_dir = repo.join(".git");
        if name == "reflog" {
            let head = git(&repo, &["rev-parse", "HEAD"]);
            let mut log = std::fs::read(git_dir.join("logs/HEAD")).unwrap();
            assert!(!log.windows(40).any(|window| window == dropped.as_bytes()));
            writeln!(
                log,
                "{head} {dropped} Loom Test <loom@example.com> 1 +0000\tcommit (amend): draft"
            )
            .unwrap();
            std::fs::write(git_dir.join("logs/HEAD"), log).unwrap();
        } else {
            std::fs::write(git_dir.join(name), format!("{dropped}\n")).unwrap();
        }
        seat.write_alternate(&repo, &seat.canonical());
        // The commit origin squash-merges away exists nowhere the clone
        // can reach: not on origin's refs, not in the (dropped) mirror.
        seat.squash_and_delete_feature();
        seat.drop_host_mirror();

        let failure = seat
            .prepare()
            .expect_err("a name for what origin no longer serves must be proven");
        let text = failure.to_string();
        assert!(text.contains("could not prove local work connects"), "{name}: {text}");
        assert!(repo.join(".git/objects/info/alternates").exists(), "{name}");

        seat.push_origin("feat:feat");
        assert!(seat.prepare().unwrap().recovered, "{name}");
        assert!(!repo.join(".git/objects/info/alternates").exists(), "{name}");
        git(&repo, &["cat-file", "-e", &dropped]);
        git(&repo, &["fsck", "--full"]);
        match name {
            "reflog" => {
                assert!(git(&repo, &["reflog", "show", "--format=%H", "HEAD"]).contains(&dropped))
            }
            // A preparation that moves HEAD may rewrite ORIG_HEAD itself.
            "ORIG_HEAD" => {}
            _ => assert_eq!(git(&repo, &["rev-parse", name]), dropped),
        }
    }

    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    seat.remove_feature_worktree(&work);
    let repo = seat.repo();
    let mystery = repo.join(".git/mystery");
    std::fs::create_dir(&mystery).unwrap();
    let failure = seat
        .prepare()
        .expect_err("an entry that cannot be read refuses the proof");
    let text = failure.to_string();
    assert!(text.contains("Git metadata entry mystery in "), "{text}");
    assert!(
        text.contains("is an unrecognized directory; move it aside before recovering"),
        "{text}"
    );
    assert!(repo.join(".git/objects/info/alternates").exists());
    assert!(mystery.is_dir());
    std::fs::remove_dir(&mystery).unwrap();
    assert!(
        seat.prepare().unwrap().recovered,
        "with the entry moved aside the recovery runs"
    );
}

#[test]
#[serial(private_workspace_fork)]
fn preparation_keeps_a_finished_worktree_with_saved_work_after_recovery() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    let repo = seat.repo();
    seat.restore_test_mirror();
    let reflog_only = seat.volume.join("reflog-only");
    let control = seat.volume.join("finished-control");
    for (path, branch) in [
        (&reflog_only, "reflog-only"),
        (&control, "finished-control"),
    ] {
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                path.to_str().unwrap(),
                "origin/feat",
            ],
        );
    }
    let mut saved = Vec::new();
    for path in [&work.worktree, &reflog_only] {
        let draft = commit_file(
            path,
            "draft",
            path.file_name().unwrap().to_str().unwrap(),
            "unpublished draft",
        );
        git(path, &["reset", "--hard", &work.published]);
        git(path, &["update-ref", "-d", "ORIG_HEAD"]);
        let reference = if path == &work.worktree {
            git(path, &["update-ref", "SAVED_HEAD", &draft]);
            let admin = PathBuf::from(git(path, &["rev-parse", "--absolute-git-dir"]));
            std::fs::remove_dir_all(admin.join("logs")).unwrap();
            // A branch reflog is shared with the main clone. Remove this
            // one so SAVED_HEAD is the only name left for this draft.
            git(
                path,
                &[
                    "reflog",
                    "expire",
                    "--expire=all",
                    "refs/heads/feature/issue-7",
                ],
            );
            "SAVED_HEAD"
        } else {
            "HEAD@{1}"
        };
        saved.push((path, reference, draft));
    }
    seat.write_alternate(&repo, &seat.canonical());
    seat.drop_host_mirror();

    let lookup = |_: &Path, _: &str, _: &str, tip: &str| tip == work.published;
    let prepared = seat
        .prepare_as_with_lookup(Layout::Primary, None, &lookup)
        .unwrap();
    assert!(prepared.recovered);
    assert!(!repo.join(".git/objects/info/alternates").exists());
    assert_eq!(prepared.reaped, [control.display().to_string()]);
    assert!(!control.exists());
    for (path, reference, draft) in saved {
        assert_eq!(git(path, &["rev-parse", reference]), draft);
        git(path, &["cat-file", "-e", &draft]);
    }
}

#[test]
#[serial(private_workspace_fork)]
fn recovery_proves_tracking_reflogs_that_survive_its_transaction() {
    let _fork = super::tests::fork_guard();
    for tracking in ["refs/remotes/backup/feat", "refs/remotes/origin/main"] {
        let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
        seat.remove_feature_worktree(&work);
        let repo = seat.repo();
        seat.restore_test_mirror();
        let main = git(&repo, &["rev-parse", "origin/main"]);
        for oid in [&work.published, &main] {
            git(&repo, &["update-ref", "--create-reflog", tracking, oid]);
        }
        let old = format!("{tracking}@{{1}}");
        assert_eq!(git(&repo, &["rev-parse", &old]), work.published);
        seat.write_alternate(&repo, &seat.canonical());
        seat.push_origin(":feat");
        seat.drop_host_mirror();

        let failure = seat
            .prepare()
            .expect_err("a surviving reflog still names the borrowed object");
        assert!(
            failure
                .to_string()
                .contains("could not prove local work connects"),
            "{failure}"
        );
        assert!(repo.join(".git/objects/info/alternates").exists());

        seat.push_origin("feat:feat");
        assert!(seat.prepare().unwrap().recovered);
        assert_eq!(git(&repo, &["rev-parse", &old]), work.published);
        git(&repo, &["cat-file", "-e", &work.published]);
    }
}

#[test]
#[serial(private_workspace_fork)]
fn recovery_keeps_an_independently_named_symref_to_a_pruned_tracking_tip() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    let repo = seat.repo();
    seat.restore_test_mirror();
    git(&work.worktree, &["symbolic-ref", "SAVED_HEAD", "refs/remotes/origin/retired"]);
    assert_eq!(git(&work.worktree, &["rev-parse", "SAVED_HEAD"]), work.published);
    seat.write_alternate(&repo, &seat.canonical());

    let failure = seat.prepare().expect_err("pruning would break SAVED_HEAD");
    let message = failure.to_string();
    assert!(message.contains("Git metadata entry SAVED_HEAD"), "{message}");
    assert!(message.contains("points to a tracking ref recovery would replace"), "{message}");
    assert!(repo.join(".git/objects/info/alternates").exists());
    assert!(seat.tracking_refs().contains("origin/retired"));

    seat.restore_test_mirror();
    git(&work.worktree, &["update-ref", "--no-deref", "SAVED_HEAD", &work.published]);
    git(&work.worktree, &["symbolic-ref", "STABLE_HEAD", "refs/remotes/origin/feat"]);
    seat.write_alternate(&repo, &seat.canonical());
    seat.drop_host_mirror();
    assert!(seat.prepare().unwrap().recovered);
    assert!(!seat.tracking_refs().contains("origin/retired"));
    assert_eq!(git(&work.worktree, &["rev-parse", "SAVED_HEAD"]), work.published);
    assert_eq!(git(&work.worktree, &["rev-parse", "STABLE_HEAD"]), work.published);
}

#[test]
#[serial(private_workspace_fork)]
fn an_offline_locked_worktree_keeps_its_alternate_until_it_can_be_checked() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    seat.remove_feature_worktree(&work);
    let repo = seat.repo();
    seat.restore_test_mirror();
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            "--lock",
            work.worktree.to_str().unwrap(),
            "origin/feat",
        ],
    );
    let offline = seat._temp.path().join("offline");
    std::fs::rename(&work.worktree, &offline).unwrap();
    seat.write_alternate(&repo, &seat.canonical());
    seat.squash_and_delete_feature();

    let failure = seat
        .prepare()
        .expect_err("the registered checkout is offline");
    assert!(
        failure
            .to_string()
            .contains("cannot inspect registered worktree"),
        "{failure}"
    );
    assert_eq!(seat.alternate(&repo), format!("{}\n", seat.canonical()));

    std::fs::rename(offline, &work.worktree).unwrap();
    seat.restore_test_mirror();
    assert_eq!(git(&work.worktree, &["rev-parse", "HEAD^{commit}"]), work.published);
    git(&work.worktree, &["cat-file", "-e", "HEAD^{commit}"]);
}

/// AC3: a recovery killed at any point is resumed safely by the next
/// preparation — the same call, under the same account lease — and the
/// residue of a copy or a removal killed midway goes with it.
#[test]
#[serial(private_workspace_fork)]
fn an_interrupted_recovery_is_resumed_by_the_next_preparation() {
    let _fork = super::tests::fork_guard();
    use repository::RecoveryStep::*;
    for (step, packs_copied) in [
        (Staging, false),
        (Staged, false),
        (Proven, false),
        (RefGitKilled, false),
        (Copied, true),
        (UpdatedRefs, true),
    ] {
        let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
        let base = seat.advance_origin("second");
        let repo = seat.repo();
        let (staging, _) = seat.recovery_dirs();
        let before = seat.object_files();

        repository::stop_recovery_after(Some(step));
        let failure = seat.prepare().expect_err("the recovery is interrupted");
        repository::stop_recovery_after(None);
        assert!(failure.to_string().contains("interrupted after"), "{step:?}: {failure}");
        assert!(staging.is_dir(), "the staging clone of the interrupted run is left behind");
        assert!(repo.join(".git/objects/info/alternates").exists(), "{step:?}");
        assert!(!repo.join(SAVED_ALTERNATE).exists(), "{step:?}");
        assert_eq!(seat.object_files().len() > before.len(), packs_copied, "{step:?}");

        if step == Staging {
            // A clone can die before it has a repository or usable config.
            std::fs::create_dir_all(staging.join("origin.git/objects")).unwrap();
            std::fs::write(staging.join("origin.git/objects/partial"), "").unwrap();
        } else if step == RefGitKilled {
            assert!(staging
                .join("refs.git/refs/remotes/origin/retired.lock")
                .exists());
            // If the worker was killed too, its live reservations survive.
            // Simulate that residue with the same hard-link ownership proof.
            let anchor = staging.join("ref-lock");
            let retired = repo.join(".git/refs/remotes/origin/retired.lock");
            std::fs::write(&anchor, "").unwrap();
            std::fs::hard_link(&anchor, &retired).unwrap();
            std::fs::hard_link(&anchor, repo.join(".git/packed-refs.lock")).unwrap();
            let unrelated = repo.join(".git/refs/remotes/origin/unrelated.lock");
            std::fs::write(&unrelated, "unrelated").unwrap();
            let outcome = seat
                .prepare()
                .expect("the retry discards only its own locks");
            assert!(outcome.recovered);
            assert!(!retired.exists());
            assert!(!repo.join(".git/packed-refs.lock").exists());
            assert_eq!(std::fs::read_to_string(unrelated).unwrap(), "unrelated");
            continue;
        } else if step == Copied {
            std::fs::write(seat.objects_dir().join("pack/loom-recovering-pack-x.pack"), "partial")
                .unwrap();
        }

        let outcome = seat.prepare().expect("the retry completes the recovery");
        assert!(outcome.recovered, "{step:?}");
        assert_eq!(outcome.revision, base, "{step:?}");
        seat.drop_host_mirror();
        seat.assert_on_base(&base);
        seat.assert_self_owned(&work);
        assert!(
            !seat
                .object_files()
                .iter()
                .any(|name| name.contains("loom-recovering-")),
            "{step:?}: the partial copy is gone"
        );
    }
}

/// Only this function's own staging clone is ever removed: anything else at
/// its path refuses and stays.
#[test]
#[serial(private_workspace_fork)]
fn a_foreign_directory_at_the_staging_path_refuses_and_stays() {
    let _fork = super::tests::fork_guard();
    let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
    let (staging, garbage) = seat.recovery_dirs();
    std::fs::create_dir_all(staging.join("keep")).unwrap();
    std::fs::write(staging.join("keep/notes"), "not ours\n").unwrap();

    let failure = seat
        .prepare()
        .expect_err("a foreign directory is not ours to remove");
    let text = failure.to_string();
    assert!(text.contains(repository::UNBOUND_BORROWER), "{text}");
    assert!(
        text.contains("unrecognized directory where the recovery staging clone belongs"),
        "{text}"
    );
    assert_eq!(std::fs::read_to_string(staging.join("keep/notes")).unwrap(), "not ours\n");
    assert_eq!(seat.alternate(&seat.repo()), format!("{}\n", seat.canonical()));
    assert!(!garbage.exists());
    std::fs::remove_dir_all(&staging).unwrap();

    std::fs::create_dir(&garbage).unwrap();
    let notes = garbage.join("notes");
    std::fs::write(&notes, "also not ours").unwrap();
    let outcome = seat
        .prepare()
        .expect("with the foreign directory gone, the recovery runs");
    assert!(outcome.recovered);
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "also not ours");
    std::fs::remove_file(notes).unwrap();
    std::fs::remove_dir(garbage).unwrap();
    seat.drop_host_mirror();
    seat.assert_self_owned(&work);
}

#[test]
#[serial(private_workspace_fork)]
fn recovery_checks_the_work_directory_and_leaves_saved_files_on_identity_refusal() {
    let _fork = super::tests::fork_guard();
    let (seat, _) = BorrowingSeat::new(Layout::Primary, false);
    let outside = seat.temp().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let work = seat.volume.join("work");
    if work.exists() {
        std::fs::remove_dir(&work).unwrap();
    }
    std::os::unix::fs::symlink(&outside, &work).unwrap();
    let failure = seat
        .prepare()
        .expect_err("the primary work directory is a symlink");
    assert!(failure.to_string().contains("must be a real directory"), "{failure}");
    assert!(outside.read_dir().unwrap().next().is_none());
    std::fs::remove_file(&work).unwrap();

    let repo = seat.repo();
    let saved = repo.join(SAVED_ALTERNATE);
    let contents = seat.alternate(&repo);
    std::fs::write(&saved, &contents).unwrap();
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "https://forge.example/acme/other",
        ],
    );
    let failure = seat.prepare().expect_err("origin was changed");
    assert!(failure.to_string().contains("private clone origin changed"), "{failure}");
    assert_eq!(std::fs::read_to_string(saved).unwrap(), contents);
    assert_eq!(seat.alternate(&repo), contents);
}

/// AC4: every other unauthorized alternate keeps its refusal untouched, an
/// unverified identity refuses before any recovery, and a clone the host
/// bound a mirror for takes its existing path.
#[test]
#[serial(private_workspace_fork)]
fn every_unauthorized_alternate_and_an_unverified_identity_keep_their_refusals() {
    let _fork = super::tests::fork_guard();
    let canonical = mirror_alternate(CANONICAL).unwrap();
    let other = format!("{MIRRORS}/other-repo-00000000/objects");

    for body in [
        format!("{other}\n"),
        format!("{canonical}\n{other}\n"),
        format!(" {canonical}\n"),
        "/tmp/objects\n".to_owned(),
    ] {
        let (seat, _) = BorrowingSeat::new(Layout::Primary, false);
        seat.write_alternate(&seat.repo(), body.trim_end());
        let failure = seat
            .prepare()
            .expect_err("anything but the canonical mirror refuses");
        let text = failure.to_string();
        assert!(text.contains("not authorized for this session"), "{text}");
        assert!(text.contains("needs its mirror bind back"), "{text}");
        assert!(!text.contains(repository::UNBOUND_BORROWER), "{text}");
        assert_eq!(seat.alternate(&seat.repo()), body);
        assert!(!seat.recovery_dirs().0.exists(), "no recovery was attempted");
    }

    // The identity record names another account: refused before recovery.
    let (seat, _) = BorrowingSeat::new(Layout::Primary, false);
    let record = seat.volume.join("identity.json");
    let mut identity: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    identity["account"] = serde_json::json!("someone-else");
    std::fs::write(&record, serde_json::to_vec(&identity).unwrap()).unwrap();
    let failure = seat
        .prepare()
        .expect_err("a foreign identity record refuses");
    assert!(
        failure
            .to_string()
            .contains("private clone identity mismatch"),
        "{failure}"
    );
    assert!(!seat.recovery_dirs().0.exists(), "no recovery was attempted");
    assert!(seat.repo().join(".git/objects/info/alternates").exists());

    // A bind the host did record: the clone takes its existing borrowing
    // path and is never recovered, mounted or not.
    let (seat, _) = BorrowingSeat::new(Layout::Primary, false);
    std::fs::remove_file(seat.repo().join(repository::MIRROR_MIGRATED)).unwrap();
    let failure = seat
        .prepare_as(Layout::Primary, Some(canonical.clone()))
        .expect_err("an unmounted bind refuses on the existing path");
    let text = failure.to_string();
    assert!(text.contains("is not mounted"), "{text}");
    assert!(!text.contains(repository::UNBOUND_BORROWER), "{text}");
    assert_eq!(seat.alternate(&seat.repo()), format!("{canonical}\n"));
    assert!(!seat.recovery_dirs().0.exists(), "no recovery was attempted");
}
