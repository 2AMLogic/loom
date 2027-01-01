//! Git utilities: thin local `git` subprocess helpers and branch diff
//! statistics.
//!
//! Shared runners (`git_run`, `get_current_commit`, `is_git_repo`), the
//! `--git-common-dir` resolvers (`git_common_dir`, `git_common_dir_bounded`),
//! the cached per-checkout facts ([`origin_url`], [`origin_url_bounded`];
//! see [`checkout_facts`]), the local `<remote>/HEAD` symbolic-ref probes
//! (`remote_head_ref`, `remote_head_ref_bounded`, `remote_head_short`,
//! `remote_head_branch`), plus the `git diff --numstat` probes that size a
//! worktree's own changes against its mainline — the aggregate
//! lines-added/lines-removed pair and the per-path rows sweep-outcome
//! telemetry records. Every probe is a local `git` invocation inside the
//! worktree; none calls the forge.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

pub(crate) mod checkout_facts;
pub use checkout_facts::{origin_url, origin_url_bounded};

/// Run `git -C <dir> <args>` and return the raw [`Output`].
///
/// Shared runner for the private `git(dir, args)` wrappers: stdin is null,
/// stdout and stderr are piped, and there is no timeout or env tweaking.
/// Callers keep a thin adapter for their own return shape (decode/trim).
pub fn git_run(dir: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
}

/// Capture the current HEAD commit hash
pub fn get_current_commit(working_dir: &Path) -> Option<String> {
    let output = git_run(working_dir, &["rev-parse", "HEAD"]).ok()?;

    if output.status.success() {
        let commit = String::from_utf8(output.stdout).ok()?.trim().to_string();
        if commit.is_empty() {
            None
        } else {
            Some(commit)
        }
    } else {
        None
    }
}

/// Check if a directory is a git repository
pub fn is_git_repo(working_dir: &Path) -> bool {
    git_run(working_dir, &["rev-parse", "--git-dir"]).is_ok_and(|o| o.status.success())
}

/// Resolve a linked checkout's registration in both directions. Only open the
/// admin directory's back-pointer after the caller has accepted the directory.
/// Git paths are bytes and can be relative to the file that names them.
pub(crate) fn reciprocal_gitdir(checkout: &Path, known: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    use crate::fs_util::read_small_regular_file;

    fn git_path(bytes: &[u8]) -> &Path {
        let line = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        Path::new(OsStr::from_bytes(line.strip_suffix(b"\r").unwrap_or(line)))
    }

    if checkout.canonicalize().ok().as_deref() != Some(checkout) {
        return None;
    }
    let checkout_git = checkout.join(".git");
    let forward = read_small_regular_file(&checkout_git, 65536)?;
    let gitdir = checkout
        .join(git_path(forward.strip_prefix(b"gitdir: ")?))
        .canonicalize()
        .ok()?;
    if !known(&gitdir) {
        return None;
    }
    let back = read_small_regular_file(&gitdir.join("gitdir"), 65536)?;
    let registered_gitfile = gitdir.join(git_path(&back)).canonicalize().ok()?;
    (registered_gitfile == checkout_git).then_some(gitdir)
}

/// The git dir and common dir behind `<root>/.git`: the directory itself, or
/// for a linked worktree the `gitdir:` it points at and that dir's
/// `commondir`. `None` when there is no readable `.git`.
pub(crate) fn checkout_git_dirs(repo_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo_root.join(".git");
    let git_dir = if std::fs::metadata(&dot_git).ok()?.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(dot_git).ok()?;
        let target = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
        if target.is_relative() {
            repo_root.join(target)
        } else {
            target
        }
    };
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => {
            let p = PathBuf::from(text.trim());
            if p.is_relative() {
                git_dir.join(p)
            } else {
                p
            }
        }
        Err(_) => git_dir.clone(),
    };
    Some((git_dir, common_dir))
}

/// The common git directory of the repository at `dir`, as an absolute path:
/// `<repo>/.git` for a main checkout, and the main checkout's `.git` for any
/// linked worktree of it.
///
/// Asked with `--path-format=absolute` on purpose. Plain `--git-common-dir`
/// answers relative to the cwd (`.git` at a repo root, `../../.git` from a
/// subdirectory), which every caller used to re-anchor by hand — and a
/// `cwd.join(answer)` from a subdirectory yields an un-normalized
/// `<repo>/a/b/../..`. Git does the anchoring here instead, so every caller
/// gets the same normalized `<repo>/.git`.
///
/// Cached per checkout (#16638): the answer is reused while the checkout's
/// `.git` (and, for a linked worktree, its `commondir`) still `stat`s as it
/// did, so a warm lookup runs no subprocess. `None` when `git` cannot be run,
/// exits non-zero (`dir` is not inside a repository), or answers otherwise
/// than with a path; that is asked again every time. Unbounded — callers with
/// an explicit hang ceiling use [`git_common_dir_bounded`].
#[must_use]
pub fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    checkout_facts::common_dir_as("git", dir, None)
}

/// [`git_common_dir`], bounded by `timeout`: `None` also when `git` outlives
/// it, so a caller with an explicit hang ceiling keeps that exact budget.
#[must_use]
pub fn git_common_dir_bounded(dir: &Path, timeout: Duration) -> Option<PathBuf> {
    checkout_facts::common_dir_as("git", dir, Some(timeout))
}

/// `git symbolic-ref refs/remotes/<remote>/HEAD` in `dir`: the target of the
/// local remote-tracking `HEAD`, spelled in full (`refs/remotes/origin/trunk`).
///
/// Reads the symbolic ref and nothing else — it does not check that the target
/// exists, so a dangling `origin/HEAD` still answers with the name it points
/// at. A ref git must be able to *resolve* (one end of a commit range) is not
/// this answer: `rev-parse --abbrev-ref origin/HEAD` is the revision-resolving
/// form, and fails where this succeeds.
///
/// `None` when the symbolic ref is unset (a clone that never ran `git remote
/// set-head`), `dir` is not a repository, `git` cannot run, or nothing is
/// printed. Unbounded — a caller with an explicit hang ceiling uses
/// [`remote_head_ref_bounded`].
#[must_use]
pub fn remote_head_ref(dir: &Path, remote: &str) -> Option<String> {
    parse_symbolic_ref_output(&git_run(dir, &["symbolic-ref", &remote_head_symref(remote)]).ok()?)
}

/// [`remote_head_ref`], bounded by `timeout`: `None` also when `git` outlives
/// it, so a caller with an explicit hang ceiling keeps that exact budget.
#[must_use]
pub fn remote_head_ref_bounded(dir: &Path, remote: &str, timeout: Duration) -> Option<String> {
    parse_symbolic_ref_output(
        crate::cmd_out::run("git", &["symbolic-ref", &remote_head_symref(remote)], dir, timeout)
            .ok_output()?,
    )
}

/// `git symbolic-ref --short refs/remotes/<remote>/HEAD` in `dir`: Git's own
/// short spelling of the same target. Usually `<remote>/<branch>`, but when a
/// local branch shares that name Git disambiguates it (`remotes/origin/trunk`),
/// which is why the answer is taken from Git rather than rebuilt from a parsed
/// branch name. `None` on every non-zero exit, like [`remote_head_ref`].
#[must_use]
pub fn remote_head_short(dir: &Path, remote: &str) -> Option<String> {
    parse_symbolic_ref_output(
        &git_run(dir, &["symbolic-ref", "--short", &remote_head_symref(remote)]).ok()?,
    )
}

/// The branch [`remote_head_ref`] names with `refs/remotes/<remote>/` taken
/// off (`trunk`). `None` for every case [`remote_head_ref`] is, and when the
/// answer does not sit under that prefix.
#[must_use]
pub fn remote_head_branch(dir: &Path, remote: &str) -> Option<String> {
    remote_head_ref(dir, remote)?
        .strip_prefix(&format!("refs/remotes/{remote}/"))
        .map(str::to_string)
}

fn remote_head_symref(remote: &str) -> String {
    format!("refs/remotes/{remote}/HEAD")
}

/// Decode one `symbolic-ref` answer: `None` unless `git` exited zero and
/// printed a name.
fn parse_symbolic_ref_output(output: &Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Local lines-added/lines-removed for `working_dir`'s current branch against
/// `base_ref`'s common ancestor with `HEAD` (Issue #5357), via `git
/// merge-base` and `git diff --numstat` — never a forge API call. This is
/// the same numstat probe [`diff_stat_against_mainline`] runs, for a caller
/// that already knows which ref to diff against.
///
/// `None` when `working_dir` is not a git repo, `base_ref` cannot be
/// resolved to a common ancestor with `HEAD` (unknown ref, shallow clone,
/// no shared history), or the diff itself fails — never a fabricated zero
/// for an unprobeable worktree.
#[must_use]
pub fn diff_stat_since_merge_base(working_dir: &Path, base_ref: &str) -> Option<(i64, i64)> {
    if !is_git_repo(working_dir) {
        return None;
    }
    let merge_base_output = git_run(working_dir, &["merge-base", "HEAD", base_ref]).ok()?;
    if !merge_base_output.status.success() {
        return None;
    }
    let merge_base = String::from_utf8(merge_base_output.stdout)
        .ok()?
        .trim()
        .to_string();
    if merge_base.is_empty() {
        return None;
    }
    Some(sum_diff_rows(&diff_rows_between(working_dir, &merge_base, "HEAD")?))
}

/// Refs likely to name `repo`'s mainline, in priority order (Issue #5357):
/// `origin/<default_branch>` when `origin/HEAD` resolves (the actual base a
/// Loom worktree branched from — see `worktree.sh`'s `loom_default_branch`),
/// then the common hardcoded names as a fallback for a repo with no
/// configured remote (a bare local clone, or this module's own tests) so the
/// LOC probe degrades gracefully rather than requiring `git remote
/// set-head`. Order matters: the first candidate `git merge-base` can
/// resolve against `HEAD` wins.
fn mainline_candidates(repo: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(branch) = remote_head_branch(repo, "origin") {
        out.push(format!("origin/{branch}"));
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if !out.iter().any(|c| c == candidate) {
            out.push(candidate.to_string());
        }
    }
    out
}

/// Local lines-added/lines-removed for `working_dir`'s current branch
/// against its mainline's merge base (Issue #5357) — never a forge API call.
/// Tries [`mainline_candidates`] in order and uses the first ref `git
/// merge-base` can resolve against `HEAD`.
///
/// `None` when `working_dir` is not a git repo or no candidate ref resolves
/// (e.g. a shallow clone with no shared history) — never a fabricated zero
/// for an unprobeable worktree. This is the entry point sweep-outcome
/// telemetry capture calls; [`diff_stat_since_merge_base`] is exposed
/// separately for a caller that already knows which ref to diff against.
#[must_use]
pub fn diff_stat_against_mainline(working_dir: &Path) -> Option<(i64, i64)> {
    if !is_git_repo(working_dir) {
        return None;
    }
    let merge_base = merge_base_with_mainline(working_dir)?;
    Some(sum_diff_rows(&diff_rows_between(working_dir, &merge_base, "HEAD")?))
}

/// The merge base of `working_dir`'s `HEAD` with its mainline — the first
/// candidate ref from [`mainline_candidates`] that `git merge-base` resolves
/// against `HEAD`. `None` when no candidate resolves (shallow clone, no
/// shared history).
fn merge_base_with_mainline(working_dir: &Path) -> Option<String> {
    for base_ref in mainline_candidates(working_dir) {
        let merge_base_output = git_run(working_dir, &["merge-base", "HEAD", &base_ref]).ok()?;
        if merge_base_output.status.success() {
            let merge_base = String::from_utf8(merge_base_output.stdout)
                .ok()?
                .trim()
                .to_string();
            if !merge_base.is_empty() {
                return Some(merge_base);
            }
        }
    }
    None
}

/// One `git diff --numstat` row: per-path add/delete counts, the unit every
/// numstat probe in this module parses and the shape
/// [`diff_rows_against_mainline`] returns so a caller can classify paths
/// (Issue #9466's generated vs hand-written split). Binary rows
/// (`-\t-\tpath`) are skipped: they carry no line counts to classify.
#[derive(Debug, Clone, PartialEq)]
pub struct GitDiffRow {
    pub added: i64,
    pub deleted: i64,
    pub path: String,
}

/// Local per-path numstat for `working_dir`'s current branch against its
/// mainline merge base (Issue #9466) — the per-path sibling of
/// [`diff_stat_against_mainline`], same mainline resolution and same
/// never-a-fabricated-zero contract (`None` when the worktree is absent,
/// not a git repo, or no base resolves). Never a forge API call.
///
/// # Panics
/// Never: a malformed numstat row is skipped, not unwrapped.
#[must_use]
pub fn diff_rows_against_mainline(working_dir: &Path) -> Option<Vec<GitDiffRow>> {
    if !is_git_repo(working_dir) {
        return None;
    }
    let merge_base = merge_base_with_mainline(working_dir)?;
    diff_rows_between(working_dir, &merge_base, "HEAD")
}

/// Parse `git diff --numstat -z` stdout into one [`GitDiffRow`] per row.
///
/// `-z` NUL-terminates every field and prints paths verbatim, so a rename is
/// framed rather than spelled: a plain row is `added\tdeleted\t<path>\0` and
/// a rename row is `added\tdeleted\t\0<old>\0<new>\0` — an empty path column
/// followed by both unabbreviated paths. No row carries git's human-readable
/// `old => new` or `{a => b}` text, which a path holding those characters is
/// indistinguishable from (Issue #15810).
///
/// A row is skipped, never unwrapped, when it carries no usable counts:
/// binary rows (`-` in either count column), rows with fewer than three
/// tab-separated columns, and a rename missing one of its two path fields.
#[must_use]
fn parse_numstat_rows(stdout: &str) -> Vec<GitDiffRow> {
    let mut rows = Vec::new();
    let mut fields = stdout.split('\0');
    while let Some(counts) = fields.next() {
        let mut columns = counts.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (columns.next(), columns.next(), columns.next())
        else {
            continue;
        };
        let post_image = if path.is_empty() {
            fields.nth(1)
        } else {
            Some(path)
        };
        let (Some(path), Ok(added), Ok(deleted)) = (
            post_image.filter(|path| !path.is_empty()),
            added.parse::<i64>(),
            deleted.parse::<i64>(),
        ) else {
            continue;
        };
        rows.push(GitDiffRow {
            added,
            deleted,
            path: path.to_string(),
        });
    }
    rows
}

/// Local `git diff --numstat -z <before> <after>` for `working_dir`, parsed
/// through [`parse_numstat_rows`].
///
/// `None` when `git` cannot be run, exits non-zero (an unknown ref, or a
/// directory that is not a git repo), or prints output that is not UTF-8.
#[must_use]
fn diff_rows_between(working_dir: &Path, before: &str, after: &str) -> Option<Vec<GitDiffRow>> {
    let output = git_run(working_dir, &["diff", "--numstat", "-z", before, after]).ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    Some(parse_numstat_rows(&stdout))
}

/// Sum a numstat row set into the `(lines_added, lines_removed)` pair the
/// `diff_stat_*` probes return. An empty row set is `(0, 0)`: a real zero,
/// the same as a diff of `HEAD` against itself.
#[must_use]
fn sum_diff_rows(rows: &[GitDiffRow]) -> (i64, i64) {
    rows.iter()
        .fold((0, 0), |(added, deleted), row| (added + row.added, deleted + row.deleted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::parallel;

    // --- diff_stat_since_merge_base / diff_stat_against_mainline (#5357) ---
    //
    // Issue #6177: these tests were observed flaking under `cargo test`'s
    // default parallel-thread execution (2 then 3 failures on the *same*
    // commit across two consecutive full-suite runs), always passing in
    // isolation. The shared resource is not anything in this module — every
    // `git` invocation below already pins its own working directory (`git -C`)
    // — it is the **process-global environment** (`std::env::set_var` /
    // `remove_var`), which dozens of tests elsewhere in this crate's single
    // test binary mutate concurrently (most heavily `LOOM_CONFIG_DEFAULTS_FILE`,
    // serialized crate-wide under the `loom_config_env` `#[serial]` key —
    // see `config_resolver.rs`). Concurrently forking a subprocess
    // (`Command::spawn`, which every test here does, some several times) while
    // another thread calls `std::env::set_var`/`remove_var` is a documented
    // Rust unsoundness (std's own `env::set_var` docs, rust-lang/rust#27970):
    // `environ` can be read mid-mutation by the fork, corrupting what the
    // child process inherits. `#[parallel(loom_config_env)]` below is
    // `serial_test`'s documented mechanism for exactly this: it lets these
    // tests keep running in parallel with each other and with ordinary tests,
    // while guaranteeing none of them ever overlaps a `loom_config_env`
    // `#[serial]` test (the single largest env-mutation lock domain in this
    // crate) — closing the race window instead of just hiding the symptom by
    // serializing this module against itself.
    use crate::test_git_helpers::run as git;

    /// A repo with `main` at one commit and a `feature` branch (checked out)
    /// carrying one additional commit that adds `new.txt` (3 lines) and
    /// appends one line to `README.md` — no `origin` remote configured, the
    /// common shape for a bare local test fixture (and for a Loom worktree
    /// whose remote fetch failed).
    fn feature_branch_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        git(dir.path(), &["config", "user.email", "loom@example.com"]);
        git(dir.path(), &["config", "user.name", "Loom Test"]);
        std::fs::write(dir.path().join("README.md"), "line1\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "seed"]);
        git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("README.md"), "line1\nline2\n").unwrap();
        std::fs::write(dir.path().join("new.txt"), "a\nb\nc\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "feature work"]);
        dir
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_rows_against_mainline_reports_the_post_image_path_of_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        // The production call runs a plain `git diff`, which reads the host
        // config: pin rename detection so the row cannot turn into a
        // delete/add pair on a host that disabled it.
        git(dir.path(), &["config", "diff.renames", "true"]);
        std::fs::create_dir_all(dir.path().join("src/loom_ui_alerts")).unwrap();
        std::fs::write(dir.path().join("src/loom_ui_alerts/ledger.rs"), "pub fn ledger() {}\n")
            .unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "seed"]);
        git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::create_dir_all(dir.path().join("src/alerts")).unwrap();
        git(dir.path(), &["mv", "src/loom_ui_alerts/ledger.rs", "src/alerts/ledger.rs"]);
        git(dir.path(), &["commit", "-q", "-m", "move the ledger"]);
        // Under `-z` git frames the pure rename as
        // `0\t0\t\0src/loom_ui_alerts/ledger.rs\0src/alerts/ledger.rs\0`.
        let rows =
            diff_rows_against_mainline(dir.path()).expect("bare `main` fallback must resolve");
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 0,
                deleted: 0,
                path: "src/alerts/ledger.rs".to_string(),
            }]
        );
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_stat_since_merge_base_counts_added_and_removed_lines() {
        let dir = feature_branch_repo();
        let stats = diff_stat_since_merge_base(dir.path(), "main")
            .expect("merge-base against a real sibling branch must resolve");
        // new.txt: +3, README.md: +1 (append-only, nothing removed).
        assert_eq!(stats, (4, 0));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_stat_since_merge_base_is_none_for_an_unresolvable_ref() {
        let dir = feature_branch_repo();
        assert_eq!(diff_stat_since_merge_base(dir.path(), "origin/main"), None);
        assert_eq!(diff_stat_since_merge_base(dir.path(), "not-a-real-ref"), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_stat_since_merge_base_is_none_outside_a_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(diff_stat_since_merge_base(dir.path(), "main"), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn probes_answer_none_and_false_for_a_nonexistent_directory() {
        let missing = Path::new("/nonexistent/loom-git-utils");

        assert!(!is_git_repo(missing));
        assert_eq!(get_current_commit(missing), None);
        assert_eq!(diff_stat_against_mainline(missing), None);
        assert_eq!(diff_stat_since_merge_base(missing, "main"), None);
        assert_eq!(diff_rows_against_mainline(missing), None);
    }

    // --- git_common_dir / git_common_dir_bounded (#16124) ---

    /// A repo with one commit, so a linked worktree has something to check out.
    fn committed_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        git(dir.path(), &["config", "user.email", "loom@example.com"]);
        git(dir.path(), &["config", "user.name", "Loom Test"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "seed"]);
        dir
    }

    /// `--path-format=absolute` answers the realpath, so expectations compare
    /// against the canonical tempdir (macOS answers `/private/var`, not
    /// `/var`).
    fn real(dir: &Path) -> PathBuf {
        dir.canonicalize().unwrap()
    }

    #[test]
    #[parallel(loom_config_env)]
    fn git_common_dir_at_a_primary_checkout_root_is_its_absolute_git_dir() {
        let dir = committed_repo();
        let expected = real(dir.path()).join(".git");
        assert!(expected.is_dir());
        assert_eq!(git_common_dir(dir.path()), Some(expected.clone()));
        assert_eq!(git_common_dir_bounded(dir.path(), Duration::from_secs(5)), Some(expected));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn git_common_dir_from_a_nested_subdirectory_is_normalized() {
        let dir = committed_repo();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(git(&nested, &["rev-parse", "--git-common-dir"]), "../../.git");
        let common = git_common_dir(&nested).expect("a subdirectory of a checkout resolves");
        assert_eq!(common, real(dir.path()).join(".git"));
        assert!(
            !common
                .components()
                .any(|c| c == std::path::Component::ParentDir),
            "no `..` segment: {common:?}"
        );
    }

    #[test]
    #[parallel(loom_config_env)]
    fn git_common_dir_of_a_linked_worktree_is_the_main_checkout_git_dir() {
        let dir = committed_repo();
        let wt = tempfile::tempdir().unwrap();
        git(
            dir.path(),
            &[
                "worktree",
                "add",
                "-q",
                wt.path().to_str().unwrap(),
                "-b",
                "linked",
            ],
        );
        // The worktree's own `--git-dir` lives under `<main>/.git/worktrees/`;
        // the common dir must still be the main checkout's `.git`.
        assert_eq!(git_common_dir(wt.path()), Some(real(dir.path()).join(".git")));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn git_common_dir_is_none_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        // Hand-rolled on purpose: it must see the ambient env the production
        // helper inherits.
        let answered = Command::new("git")
            .current_dir(dir.path())
            .args(["rev-parse", "--git-common-dir"])
            .output()
            .expect("git runs");
        if answered.status.success() {
            return; // temp dir lives inside a repo on this host; nothing to test
        }
        assert_eq!(git_common_dir(dir.path()), None);
        assert_eq!(git_common_dir_bounded(dir.path(), Duration::from_secs(5)), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn git_common_dir_is_none_for_a_nonexistent_directory() {
        let missing = Path::new("/nonexistent/loom-git-utils");
        assert_eq!(git_common_dir(missing), None);
        assert_eq!(git_common_dir_bounded(missing, Duration::from_secs(5)), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_stat_against_mainline_falls_back_to_bare_branch_names_with_no_remote() {
        let dir = feature_branch_repo();
        // No `origin` remote at all, so `default_branch` resolves to `None`
        // and every `origin/*` candidate fails to resolve — the fallback to
        // the bare `main` candidate must still find the same diff.
        let stats =
            diff_stat_against_mainline(dir.path()).expect("bare `main` fallback must resolve");
        assert_eq!(stats, (4, 0));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_stat_against_mainline_is_none_when_head_equals_mainline() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        git(dir.path(), &["config", "user.email", "loom@example.com"]);
        git(dir.path(), &["config", "user.name", "Loom Test"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "seed"]);
        // HEAD *is* main, so the merge-base diff is empty — zero lines
        // changed, a legitimate `Some((0, 0))`, not an unprobeable `None`.
        assert_eq!(diff_stat_against_mainline(dir.path()), Some((0, 0)));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn diff_rows_against_mainline_reports_a_brace_path_rename_under_its_post_image() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "--initial-branch=main"]);
        git(dir.path(), &["config", "user.email", "loom@example.com"]);
        git(dir.path(), &["config", "user.name", "Loom Test"]);
        // Rename detection is a git config default; pin it in the scratch
        // repo so a host `~/.gitconfig` cannot turn the rename into a
        // delete + add pair.
        git(dir.path(), &["config", "diff.renames", "true"]);
        std::fs::create_dir_all(dir.path().join("src/{e.txt")).unwrap();
        std::fs::write(dir.path().join("src/{e.txt/g.txt"), "a\n").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "seed"]);
        git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::create_dir_all(dir.path().join("src/f}")).unwrap();
        git(dir.path(), &["mv", "src/{e.txt/g.txt", "src/f}/g.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "rename"]);
        let rows =
            diff_rows_against_mainline(dir.path()).expect("bare `main` fallback must resolve");
        // Plain rename `src/{e.txt/g.txt` -> `src/f}/g.txt`. Without `-z` git
        // renders it `src/{{e.txt => f}}/g.txt`, which the old `old => new`
        // text parse turned into the non-existent `f}}/g.txt`.
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 0,
                deleted: 0,
                path: "src/f}/g.txt".to_string(),
            }]
        );
    }

    // --- parse_numstat_rows / sum_diff_rows ---
    //
    // Pure functions over captured numstat text: no `git` subprocess is
    // forked, so the `loom_config_env` fencing above does not apply. Every
    // fixture is `--numstat -z` framed (Issue #15810): one NUL-terminated
    // record per row, one string literal per record.

    #[test]
    fn parse_numstat_rows_yields_one_row_per_path() {
        let rows = parse_numstat_rows(concat!("10\t5\tsrc/main.rs\0", "3\t1\tsrc/lib.rs\0"));
        assert_eq!(
            rows,
            vec![
                GitDiffRow {
                    added: 10,
                    deleted: 5,
                    path: "src/main.rs".to_string(),
                },
                GitDiffRow {
                    added: 3,
                    deleted: 1,
                    path: "src/lib.rs".to_string(),
                },
            ]
        );
    }

    #[test]
    fn parse_numstat_rows_skips_binary_and_malformed_rows() {
        // A binary file carries `-` in both count columns.
        let rows = parse_numstat_rows(concat!("-\t-\timage.png\0", "10\t5\tsrc/main.rs\0"));
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 10,
                deleted: 5,
                path: "src/main.rs".to_string(),
            }]
        );
        // Fewer than three tab-separated columns is not a numstat row, a
        // three-column row still needs numeric counts, and a rename missing
        // one of its two path fields is not a row either.
        assert!(parse_numstat_rows("1\t2\0").is_empty());
        assert!(parse_numstat_rows("x\ty\tsrc/main.rs\0").is_empty());
        assert!(parse_numstat_rows("1\t1\t\0").is_empty());
        assert!(parse_numstat_rows("1\t1\t\0old.rs\0").is_empty());
        assert!(parse_numstat_rows("1\t1\t\0old.rs").is_empty());
    }

    #[test]
    fn parse_numstat_rows_reports_renames_under_the_post_image_path() {
        let rows = parse_numstat_rows(concat!("1\t1\t\0old.rs\0new.rs\0", "2\t0\tsrc/main.rs\0"));
        assert_eq!(
            rows,
            vec![
                GitDiffRow {
                    added: 1,
                    deleted: 1,
                    path: "new.rs".to_string(),
                },
                GitDiffRow {
                    added: 2,
                    deleted: 0,
                    path: "src/main.rs".to_string(),
                },
            ]
        );
    }

    #[test]
    fn parse_numstat_rows_keeps_braces_in_a_renamed_path_verbatim() {
        // A plain rename whose paths hold `{`/`}` on component boundaries,
        // framed exactly as `--numstat -z` emits it (git 2.43.0): the real
        // post-image path keeps its `}`.
        let rows = parse_numstat_rows("0\t0\t\0src/{e.txt/g.txt\0src/f}/g.txt\0");
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 0,
                deleted: 0,
                path: "src/f}/g.txt".to_string(),
            }]
        );
        // A brace-form rename whose renamed middle itself contains a brace.
        let rows = parse_numstat_rows("0\t0\t\0src/{{a}/x.rs\0src/b}/x.rs\0");
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 0,
                deleted: 0,
                path: "src/b}/x.rs".to_string(),
            }]
        );
    }

    #[test]
    fn parse_numstat_rows_advances_past_a_skipped_rename() {
        // A binary rename takes the rename framing too: it is skipped for its
        // `-` counts, and the row after it is still read as a row rather than
        // as one of its path fields.
        let rows = parse_numstat_rows(concat!("-\t-\t\0old.bin\0new.bin\0", "1\t0\tnext.txt\0"));
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 1,
                deleted: 0,
                path: "next.txt".to_string(),
            }]
        );
    }

    #[test]
    fn parse_numstat_rows_splits_only_the_two_count_columns() {
        // `-z` prints a path verbatim, so a tab inside it stays in the path.
        let rows = parse_numstat_rows("1\t0\tweird\tname.txt\0");
        assert_eq!(
            rows,
            vec![GitDiffRow {
                added: 1,
                deleted: 0,
                path: "weird\tname.txt".to_string(),
            }]
        );
    }

    #[test]
    fn parse_numstat_rows_is_empty_for_empty_output() {
        assert!(parse_numstat_rows("").is_empty());
        assert!(parse_numstat_rows("\0").is_empty());
    }

    #[test]
    fn sum_diff_rows_totals_every_rows_counts() {
        let rows = parse_numstat_rows(concat!(
            "10\t5\tsrc/main.rs\0",
            "-\t-\timage.png\0",
            "3\t1\tsrc/lib.rs\0",
        ));
        // The binary row is absent from `rows`, so it adds nothing.
        assert_eq!(sum_diff_rows(&rows), (13, 6));
        assert_eq!(sum_diff_rows(&[]), (0, 0));
    }

    // --- remote_head_* (#16490) ---

    /// One commit on `main`, a remote-tracking `origin/trunk` at it, and
    /// `refs/remotes/origin/HEAD` pointing at that — the shape of a clone
    /// whose default branch is not `main`.
    fn repo_with_remote_head_trunk() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-q", "--initial-branch=main"]);
        git(p, &["config", "user.email", "loom@example.com"]);
        git(p, &["config", "user.name", "Loom Test"]);
        std::fs::write(p.join("README.md"), "line1\n").unwrap();
        git(p, &["add", "-A"]);
        git(p, &["commit", "-q", "-m", "init"]);
        git(p, &["remote", "add", "origin", "https://example.invalid/r.git"]);
        git(p, &["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
        git(
            p,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        dir
    }

    #[test]
    #[parallel(loom_config_env)]
    fn remote_head_probes_resolve_a_non_main_default_branch() {
        let dir = repo_with_remote_head_trunk();
        let t = Duration::from_secs(5);
        let full = Some("refs/remotes/origin/trunk".to_string());
        assert_eq!(remote_head_ref(dir.path(), "origin"), full);
        assert_eq!(remote_head_ref_bounded(dir.path(), "origin", t), full);
        assert_eq!(remote_head_short(dir.path(), "origin").as_deref(), Some("origin/trunk"));
        assert_eq!(remote_head_branch(dir.path(), "origin").as_deref(), Some("trunk"));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn remote_head_probes_answer_for_the_remote_they_are_asked_about() {
        let dir = repo_with_remote_head_trunk();
        // `upstream/HEAD` was never set: no answer, and `origin`'s is not borrowed.
        assert_eq!(remote_head_ref(dir.path(), "upstream"), None);
        assert_eq!(remote_head_short(dir.path(), "upstream"), None);
        assert_eq!(remote_head_branch(dir.path(), "upstream"), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn remote_head_probes_are_none_when_the_symref_is_unset() {
        let dir = repo_with_remote_head_trunk();
        git(dir.path(), &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        assert_eq!(remote_head_ref(dir.path(), "origin"), None);
        assert_eq!(remote_head_ref_bounded(dir.path(), "origin", Duration::from_secs(5)), None);
        assert_eq!(remote_head_short(dir.path(), "origin"), None);
        assert_eq!(remote_head_branch(dir.path(), "origin"), None);
    }

    #[test]
    #[parallel(loom_config_env)]
    fn remote_head_probes_are_none_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let answered = Command::new("git")
            .current_dir(dir.path())
            .args(["rev-parse", "--git-dir"])
            .output()
            .expect("git runs");
        if answered.status.success() {
            return; // temp dir lives inside a repo on this host; nothing to test
        }
        assert_eq!(remote_head_ref(dir.path(), "origin"), None);
        assert_eq!(remote_head_ref_bounded(dir.path(), "origin", Duration::from_secs(5)), None);
        assert_eq!(remote_head_short(dir.path(), "origin"), None);
        assert_eq!(remote_head_branch(dir.path(), "origin"), None);

        let missing = Path::new("/nonexistent/loom-git-utils");
        assert_eq!(remote_head_ref(missing, "origin"), None);
        assert_eq!(remote_head_ref_bounded(missing, "origin", Duration::from_secs(5)), None);
    }

    /// A dangling `origin/HEAD` still answers with the name it points at —
    /// the probe reads the symbolic ref, it does not resolve it. Callers that
    /// need a usable range end use `rev-parse` (`validate_phase`'s recovery).
    #[test]
    #[parallel(loom_config_env)]
    fn remote_head_probes_report_a_dangling_target_by_name() {
        let dir = repo_with_remote_head_trunk();
        git(dir.path(), &["update-ref", "-d", "refs/remotes/origin/trunk"]);
        assert_eq!(
            remote_head_ref(dir.path(), "origin").as_deref(),
            Some("refs/remotes/origin/trunk")
        );
        assert_eq!(remote_head_branch(dir.path(), "origin").as_deref(), Some("trunk"));
    }

    /// With a local branch literally named `origin/trunk` beside the
    /// remote-tracking ref, Git's `--short` spelling is the disambiguated
    /// `remotes/origin/trunk`. The short probe must pass Git's answer through
    /// untouched, not rebuild `origin/<branch>` from a parsed name.
    #[test]
    #[parallel(loom_config_env)]
    fn remote_head_short_keeps_gits_disambiguation_when_a_local_branch_collides() {
        let dir = repo_with_remote_head_trunk();
        git(dir.path(), &["branch", "origin/trunk"]);
        let gits_own = git(dir.path(), &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]);
        assert_eq!(gits_own, "remotes/origin/trunk", "fixture must actually collide");
        assert_eq!(remote_head_short(dir.path(), "origin"), Some(gits_own));
        // The full-form probe is unaffected by the collision.
        assert_eq!(remote_head_branch(dir.path(), "origin").as_deref(), Some("trunk"));
    }

    #[test]
    #[parallel(loom_config_env)]
    fn mainline_candidates_leads_with_the_remote_head_branch() {
        let dir = repo_with_remote_head_trunk();
        let candidates = mainline_candidates(dir.path());
        assert_eq!(candidates.first().map(String::as_str), Some("origin/trunk"));
    }
}
