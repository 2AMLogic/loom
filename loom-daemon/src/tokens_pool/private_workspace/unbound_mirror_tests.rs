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

const CANONICAL: &str = "https://forge.example/acme/widget";
const ACCOUNT: &str = "fixture";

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
            &no_finished_pr,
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

    /// The staging clone of a recovery and where its removal renames it.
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
        assert!(!repo.join(repository::RECOVERY_SET_ASIDE).exists());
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
        assert!(!repo.join(repository::RECOVERY_SET_ASIDE).exists());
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
        self.write_alternate(&repo, &self.host_mirror.join("objects").display().to_string());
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
        git(&seat.origin_work, &["switch", "-q", "main"]);
        git(&seat.origin_work, &["merge", "-q", "--squash", "feat"]);
        git(&seat.origin_work, &["commit", "-q", "-m", "squash feat"]);
        git(&seat.origin_work, &["branch", "-q", "-D", "feat"]);
        git(
            &seat.origin_work,
            &[
                "push",
                "-q",
                &seat.origin.display().to_string(),
                "main:main",
                ":feat",
            ],
        );
        assert!(
            git_out(&seat.origin, &["cat-file", "-e", &dropped])
                .status
                .success(),
            "origin's store still holds the dropped commit, but no longer serves it"
        );
        if !host_mirror {
            seat.drop_host_mirror();
        }

        let failure = seat
            .prepare()
            .expect_err("a dropped object cannot be restored");
        let text = failure.to_string();
        assert!(text.contains(repository::UNBOUND_BORROWER), "{text}");
        assert!(text.contains("recreate the seat with its mirror bind"), "{text}");
        assert!(text.contains(&format!("accounts session attach {}", seat.account)), "{text}");
        assert!(text.contains("git fsck --connectivity-only --no-reflogs"), "{text}");
        assert!(!text.contains(SEAT_DIRTY_REASON), "{text}");

        if host_mirror {
            // Restoring the mirror (what recreating the seat with the bind
            // does) reaches every piece of the seat's work again.
            seat.assert_still_borrowing(&work);
        } else {
            let repo = seat.repo();
            assert_eq!(seat.alternate(&repo), format!("{}\n", seat.canonical()));
            assert!(!repo.join(repository::RECOVERY_SET_ASIDE).exists());
            assert!(repository::verify_alternates(&repo, None).is_err());
            seat.assert_dirty_files(&work);
        }
    }
}

/// AC3: a recovery killed at any point is resumed safely by the next
/// preparation — the same call, under the same account lease — and the
/// residue of a copy or a removal killed midway goes with it.
#[test]
#[serial(private_workspace_fork)]
fn an_interrupted_recovery_is_resumed_by_the_next_preparation() {
    let _fork = super::tests::fork_guard();
    use repository::RecoveryStep::*;
    for (step, alternate_set_aside, packs_copied) in [
        (Staged, false, false),
        (Copied, false, true),
        (SetAside, true, true),
        (Proven, true, true),
    ] {
        let (seat, work) = BorrowingSeat::new(Layout::Primary, false);
        let base = seat.advance_origin("second");
        let repo = seat.repo();
        let (staging, garbage) = seat.recovery_dirs();
        let before = seat.object_files();

        repository::stop_recovery_after(Some(step));
        let failure = seat.prepare().expect_err("the recovery is interrupted");
        repository::stop_recovery_after(None);
        assert!(
            failure
                .to_string()
                .contains(&format!("interrupted after {step:?}")),
            "{failure}"
        );
        assert!(staging.is_dir(), "the staging clone of the interrupted run is left behind");
        assert_eq!(
            repo.join(".git/objects/info/alternates").exists(),
            !alternate_set_aside,
            "{step:?}"
        );
        assert_eq!(
            repo.join(repository::RECOVERY_SET_ASIDE).exists(),
            alternate_set_aside,
            "{step:?}"
        );
        assert_eq!(seat.object_files().len() > before.len(), packs_copied, "{step:?}");

        // Residue of a copy killed midway and of a removal killed midway.
        std::fs::write(seat.objects_dir().join("pack/loom-recovering-pack-x.pack"), "partial")
            .unwrap();
        std::fs::create_dir_all(garbage.join("objects")).unwrap();
        std::fs::write(garbage.join("objects/partial"), "").unwrap();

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

    let outcome = seat
        .prepare()
        .expect("with the foreign directory gone, the recovery runs");
    assert!(outcome.recovered);
    seat.drop_host_mirror();
    seat.assert_self_owned(&work);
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
