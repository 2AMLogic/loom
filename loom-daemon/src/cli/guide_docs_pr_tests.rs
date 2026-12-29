//! Tests for `loom-daemon guide create-docs-pr` (issue #15851).
//!
//! The verb replaces `create_docs_pr()` and five helpers that used to live
//! inline in the role prompt, where hermetic bash suites extracted and
//! executed them. The function is gone, so every behaviour those suites
//! pinned is pinned here against the verb itself — the #13892 post-stage
//! hook, #13897 pinned paths, #12634 archive staging, #6135 / #14162 pool
//! pressure, #5573 lock wiring, #5615 cross-host recheck, #6136 telemetry,
//! #14176 keyword safety and the #14204 / #14259 receipt — with real `git`
//! in a throwaway clone and a stub `gh` that records what it was asked.
//!
//! One `calls` log receives a line from every stub (the lock script, the
//! telemetry script, `gh`), so a test asserts the ORDER of side effects —
//! commit before recheck, recheck before push, telemetry before lock
//! release — not only that each happened. The `gh` stub stamps each
//! `pr list --state open` and `pr create` call with what the clone and its
//! remote looked like at that moment, which is how "after the commit,
//! before the push" is observed.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{TimeZone, Utc};
use sha2::{Digest, Sha256};

use super::*;
use crate::cli::guide_work_plan::{
    record_receipt, record_written_receipt, splice_file, written_render_hash, GuideCommand,
    RECEIPT_FILE,
};

const GUIDE_MD: &str = include_str!("../../../defaults/.claude/commands/loom/guide-documents.md");
const BRANCH: &str = "docs/guide-update-20261128-000000";
/// A fixed "now" for the pool-pressure gate.
const NOW: i64 = 1_800_000_000;
const NO_PRS: &str = "[]";
const NO_CLOSING_REFS: &str = r#"{"closingIssuesReferences":[]}"#;
const COMMIT_MESSAGE: &str =
    "docs: update WORK_LOG, WORK_PLAN, and README\n\nAutomated document maintenance by Guide triage agent.";

/// The reviewer-side gate's receipt line (`champion-pr-merge.md`, #15220):
/// the verb's line must match it shape for shape to reach the fast path.
const REVIEWER_GATE_RECEIPT: &str =
    r"^- \*\*WORK_PLAN check\*\*: written \(render-hash ([0-9a-f]{12}), [0-9TZ:-]+\)$";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn write_with_mode(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn write_exec(path: &Path, text: &str) {
    write_with_mode(path, text, 0o755);
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The `- **WORK_PLAN check**: …` lines of a body, timestamp elided.
fn receipt_lines(body: &str) -> Vec<String> {
    body.lines()
        .filter(|line| line.contains("**WORK_PLAN check**"))
        .filter_map(|line| line.rsplit_once(", ").map(|(head, _)| head.to_string()))
        .collect()
}

/// The #14176 adjacency the docs-only fast-path suite greps the PR body
/// for, in both reference forms: `<keyword> #N` and `<keyword> owner/repo#N`.
fn closing_keyword_adjacency(text: &str) -> Vec<String> {
    const KEYWORDS: [&str; 9] = [
        "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
    ];
    let starts_with_digit = |text: &str| text.chars().next().is_some_and(|c| c.is_ascii_digit());
    let mut hits = Vec::new();
    for line in text.lines() {
        for pair in line.split_whitespace().collect::<Vec<_>>().windows(2) {
            let keyword = pair[0].trim_end_matches(':').to_ascii_lowercase();
            let reference = pair[1];
            let is_reference = reference.strip_prefix('#').is_some_and(starts_with_digit)
                || reference
                    .split_once('#')
                    .is_some_and(|(slug, rest)| slug.contains('/') && starts_with_digit(rest));
            if KEYWORDS.contains(&keyword.as_str()) && is_reference {
                hits.push(format!("{} {reference}", pair[0]));
            }
        }
    }
    hits
}

/// What the stub `gh` answers.
#[derive(Debug, Clone)]
struct GhAnswers {
    open_prs: String,
    merged_prs: String,
    closing_refs: String,
    list_exit: i32,
    create_exit: i32,
    create_url: &'static str,
    prs_by_head: &'static str,
    view_exit: i32,
}

impl GhAnswers {
    fn answers() -> Self {
        Self {
            open_prs: NO_PRS.to_string(),
            merged_prs: NO_PRS.to_string(),
            closing_refs: NO_CLOSING_REFS.to_string(),
            list_exit: 0,
            create_exit: 0,
            create_url: "https://github.com/@@REPO@@/pull/123",
            prs_by_head: NO_PRS,
            view_exit: 0,
        }
    }

    /// One merged PR on `head`, titled `title`, merged at `epoch`.
    fn merged(epoch: i64, head: &str, title: &str) -> Self {
        let merged_at = Utc.timestamp_opt(epoch, 0).unwrap().to_rfc3339();
        Self {
            merged_prs: format!(
                r#"[{{"number":6090,"title":"{title}","mergedAt":"{merged_at}","headRefName":"{head}"}}]"#
            ),
            ..Self::answers()
        }
    }
}

const GH_STUB: &str = r#"#!/usr/bin/env bash
CALLS=@@CALLS@@
BODIES=@@BODIES@@
PAGES=@@PAGES@@
WT=@@WT@@
log_call() {
  local suffix="$1" line="gh:" prev="" a flat
  shift
  for a in "$@"; do
    if [ "$prev" = "--body" ]; then
      flat="${a//$'\n'/ }"
      line="$line<body:${flat:0:220}>"
    else
      line="$line$a"
    fi
    line="$line "
    prev="$a"
  done
  printf '%s %s\n' "${line% }" "$suffix" >> "$CALLS"
}
state() {
  printf 'heads=%s commits=%s' \
    "$(git -C "$WT" ls-remote --heads origin 2>/dev/null | wc -l | tr -d ' ')" \
    "$(git -C "$WT" rev-list --count HEAD)"
}
suffix=""
case "$1 $2" in
  "pr list") case "$*" in *"--state merged"*) suffix="repo=$GH_REPO" ;; *) suffix="$(state)" ;; esac ;;
  "pr create") suffix="$(state)" ;;
  "api repos/{owner}/{repo}/pulls?state=open"*) suffix="$(state)" ;;
esac
log_call "$suffix" "$@"
case "$1 $2" in
  "api repos/{owner}/{repo}/pulls?state=open"*)
    # The paged open-pulls listing: page 1 is @@OPEN@@, later pages are files.
    page="${2##*page=}"
    [ ! -f "$PAGES/fail-$page" ] || { echo "stub gh: page $page failed" >&2; exit 1; }
    if [ "$page" = 1 ]; then printf '%s\n' '@@OPEN@@'
    elif [ -f "$PAGES/$page" ]; then cat "$PAGES/$page"
    else printf '[]\n'; fi
    ;;
  "pr list")
    [ @@LIST_EXIT@@ -eq 0 ] || { echo "stub gh: list failed" >&2; exit @@LIST_EXIT@@; }
    case "$*" in
      *"--head "*) printf '%s\n' '@@BY_HEAD@@' ;;
      *"--state merged"*) printf '%s\n' '@@MERGED@@' ;;
      *) echo "stub gh: pr list --state open is retired (the recheck pages the REST listing)" >&2; exit 3 ;;
    esac
    ;;
  "pr create")
    if [ @@CREATE_EXIT@@ -ne 0 ]; then echo "stub gh: create failed" >&2; exit @@CREATE_EXIT@@; fi
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--body" ]; then
        printf '%s' "$a" > "$BODIES/$(ls "$BODIES" | wc -l | tr -d ' ')"
      fi
      prev="$a"
    done
    echo '@@URL@@'
    ;;
  "pr view")
    [ @@VIEW_EXIT@@ -eq 0 ] || { echo "stub gh: view failed" >&2; exit @@VIEW_EXIT@@; }
    printf '%s\n' '@@CLOSING@@'
    ;;
  "pr comment" | "pr close") ;;
  *) echo "stub gh: unhandled: $*" >&2; exit 3 ;;
esac
exit 0
"#;

/// A workspace root with stub `.loom/scripts/`, a clone on a docs branch
/// carrying the `.loom-managed` sentinel, and a recording stub `gh`.
struct Fixture {
    /// Keeps the throwaway tree alive for as long as the fixture is used.
    writable: crate::write_scope_test_support::WritableRoot,
    _tmp: tempfile::TempDir,
    root: PathBuf,
    wt: PathBuf,
    gh: PathBuf,
    calls: PathBuf,
    bodies: PathBuf,
    pages: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_write_access(true)
    }

    fn with_write_access(allowed: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = &tmp.path().canonicalize().unwrap();
        let root = base.join("root");
        let wt = base.join("external/root/docs-guide");
        let calls = base.join("calls.log");
        let bodies = base.join("bodies");
        let pages = base.join("pages");
        let gh = base.join("bin/gh");
        fs::create_dir_all(root.join(".loom/scripts")).unwrap();
        fs::create_dir_all(&bodies).unwrap();
        fs::create_dir_all(&pages).unwrap();
        fs::create_dir_all(gh.parent().unwrap()).unwrap();

        write_exec(
            &root.join(LOCK_SCRIPT),
            &format!(
                "#!/usr/bin/env bash\necho \"lock:$1\" >> {}\n[ \"$1\" = age ] && echo 42\nexit 0\n",
                quote(&calls)
            ),
        );
        write_exec(
            &root.join(TELEMETRY_SCRIPT),
            &format!("#!/usr/bin/env bash\necho \"telemetry:$*\" >> {}\n", quote(&calls)),
        );

        let origin = base.join("origin.git");
        git(base, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git(&root, &["init", "-q"]);
        git(&root, &["remote", "add", "origin", origin.to_str().unwrap()]);
        for (key, value) in [
            ("user.email", "t@t"),
            ("user.name", "t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&root, &["config", key, value]);
        }
        fs::write(
            root.join("WORK_LOG.md"),
            "# Work Log\n\n### 2026-10-01\n\n- **PR #9**: recent\n",
        )
        .unwrap();
        fs::write(root.join("WORK_PLAN.md"), "# Work Plan\n").unwrap();
        fs::write(root.join("README.md"), "# Readme\n").unwrap();
        git(&root, &["add", "--", "WORK_LOG.md", "WORK_PLAN.md", "README.md"]);
        git(&root, &["commit", "-q", "-m", "base"]);
        git(&root, &["push", "-q", "origin", "HEAD:main"]);
        git(&root, &["worktree", "add", "-q", "-b", BRANCH, wt.to_str().unwrap()]);
        fs::create_dir_all(wt.join(".loom")).unwrap();
        fs::write(wt.join(SENTINEL), "# Loom-managed worktree marker\n").unwrap();

        use crate::write_scope_test_support::WritableRoot;
        let writable = if allowed {
            WritableRoot::register_with_gh(&wt, &gh)
        } else {
            WritableRoot::read_only(&wt, Some(&gh))
        };
        git(
            &wt,
            &[
                "config",
                &format!("url.{}.insteadOf", origin.display()),
                &format!("https://github.com/{}.git", writable.repo),
            ],
        );
        let fixture = Self {
            writable,
            _tmp: tmp,
            root,
            wt,
            gh,
            calls,
            bodies,
            pages,
        };
        fixture.gh_answers(&GhAnswers::answers());
        fixture
    }

    /// Serve `body` as page `page` (2 or later) of the open-pulls listing.
    fn page(&self, page: usize, body: &str) {
        fs::write(self.pages.join(page.to_string()), body).unwrap();
    }

    /// Make page `page` of the open-pulls listing fail.
    fn fail_page(&self, page: usize) {
        fs::write(self.pages.join(format!("fail-{page}")), "").unwrap();
    }

    fn gh_answers(&self, answers: &GhAnswers) {
        let script = GH_STUB
            .replace("@@CALLS@@", &quote(&self.calls))
            .replace("@@WT@@", &quote(&self.wt))
            .replace("@@BODIES@@", &quote(&self.bodies))
            .replace("@@PAGES@@", &quote(&self.pages))
            .replace("@@LIST_EXIT@@", &answers.list_exit.to_string())
            .replace("@@CREATE_EXIT@@", &answers.create_exit.to_string())
            .replace("@@VIEW_EXIT@@", &answers.view_exit.to_string())
            .replace("@@OPEN@@", &answers.open_prs)
            .replace("@@MERGED@@", &answers.merged_prs)
            .replace("@@CLOSING@@", &answers.closing_refs)
            .replace("@@BY_HEAD@@", answers.prs_by_head)
            .replace("@@BRANCH@@", BRANCH)
            .replace("@@URL@@", answers.create_url)
            .replace("@@REPO@@", &self.writable.repo);
        write_exec(&self.gh, &script);
    }

    fn env(&self) -> DocsPrEnv {
        DocsPrEnv {
            root: self.root.clone(),
            docs_worktree: self.wt.clone(),
            gh_program: self.writable.gh.clone(),
            knobs: self.knobs(),
            read_pressure: |_| PoolPressure::At(0.0),
        }
    }

    fn knobs(&self) -> Knobs {
        let mut knobs = Knobs::resolve(|_| None, &DocsMaintenanceConfig::load(&self.root)).unwrap();
        knobs.now_secs = NOW;
        knobs
    }

    fn calls(&self) -> Vec<String> {
        lines(&self.calls)
    }

    /// Forget every logged call, for a fixture that runs twice.
    fn reset_log(&self) {
        fs::write(&self.calls, "").unwrap();
    }

    /// The first logged call containing `needle`.
    fn position(&self, needle: &str) -> usize {
        self.calls()
            .iter()
            .position(|call| call.contains(needle))
            .unwrap_or_else(|| panic!("no call containing {needle:?}: {:?}", self.calls()))
    }

    fn pr_body(&self) -> String {
        let mut bodies: Vec<PathBuf> = fs::read_dir(&self.bodies)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        bodies.sort();
        fs::read_to_string(bodies.pop().expect("gh pr create received a body")).unwrap()
    }

    fn edit(&self, path: &str, text: &str) {
        fs::write(self.wt.join(path), text).unwrap();
    }

    fn hook(&self, body: &str) {
        fs::create_dir_all(self.wt.join(".loom")).unwrap();
        write_exec(&self.wt.join(POST_STAGE_HOOK), &format!("#!/usr/bin/env bash\n{body}\n"));
    }

    fn config(&self, json: &str) {
        fs::write(self.root.join(".loom/config.json"), json).unwrap();
    }

    fn receipt(&self, render_hash: &str) {
        record_written_receipt(&self.wt, render_hash).unwrap();
    }

    /// Changes to tracked files only: `reset --hard` leaves untracked files.
    fn tracked_changes(&self) -> String {
        git(&self.wt, &["status", "--porcelain", "--untracked-files=no"])
    }

    fn commit_count(&self) -> usize {
        git(&self.wt, &["rev-list", "--count", "HEAD"])
            .trim()
            .parse()
            .unwrap()
    }

    fn committed_files(&self) -> String {
        git(&self.wt, &["show", "--name-only", "--format=", "HEAD"])
    }

    /// The commit's raw message, as `git log --format=%B` prints it.
    fn committed_message(&self) -> String {
        git(&self.wt, &["log", "-1", "--format=%B"])
    }

    fn releases(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.contains("lock:release"))
            .count()
    }

    fn assert_lock_released_once(&self) {
        assert_eq!(
            self.releases(),
            1,
            "the docs-guide lock is released exactly once: {:?}",
            self.calls()
        );
    }

    fn assert_no_pr(&self) {
        assert!(
            !self.calls().iter().any(|call| call.contains("pr create")),
            "no PR must be opened: {:?}",
            self.calls()
        );
        assert!(fs::read_dir(&self.bodies).unwrap().next().is_none());
    }

    /// What every fail-closed hook exit leaves behind: the tick's staged
    /// diff discarded (`reset --hard`), no commit, no forge call, and the
    /// lock released exactly once.
    fn assert_discarded_and_released(&self) {
        assert_eq!(self.tracked_changes(), "", "the staged diff was discarded");
        assert_eq!(self.commit_count(), 1, "nothing was committed");
        assert!(
            self.calls().iter().all(|call| call.starts_with("lock:")),
            "no forge call: {:?}",
            self.calls()
        );
        self.assert_lock_released_once();
        self.assert_no_pr();
    }
}

fn run(env: &DocsPrEnv) -> (anyhow::Result<()>, String) {
    let _worktree_root = crate::env_test_support::EnvGuard::set(
        "LOOM_WORKTREE_ROOT",
        env.root.parent().unwrap().join("external"),
    );
    let mut out = Vec::new();
    let result = with_lock_release(&env.root, &mut out, |log| run_steps(env, log));
    (result, String::from_utf8(out).unwrap())
}

fn edited_work_log() -> &'static str {
    "# Work Log\n\n### 2026-10-01\n\n- **PR #9**: recent\n- **PR #10**: newer\n"
}

// ---------------------------------------------------------------------------
// The PR body (#14204, #14176)
// ---------------------------------------------------------------------------

#[test]
fn the_body_carries_the_marker_the_sections_one_receipt_line_and_the_footer() {
    let receipt = WorkPlanReceipt {
        outcome: "written".to_string(),
        render_hash: Some("6c47a827e98f".to_string()),
    };
    let body = render_pr_body(Some(&receipt), "2027-01-15T08:00:00Z");

    assert_eq!(body.lines().next(), Some("<!-- loom:docs-only-fast-path -->"));
    for section in ["## Summary", "### Changes", "### Context"] {
        assert!(body.lines().any(|line| line == section), "{section} missing:\n{body}");
    }
    assert_eq!(
        receipt_lines(&body),
        vec!["- **WORK_PLAN check**: written (render-hash 6c47a827e98f".to_string()],
        "exactly one machine-rendered receipt line"
    );
    assert_eq!(
        body.lines().last(),
        Some("*Automated by Guide role - document maintenance phase*")
    );
    assert!(
        !body.ends_with('\n'),
        "the shell's command substitution stripped the final newline"
    );
    assert!(!body.contains(RECEIPT_PLACEHOLDER), "the placeholder is fully consumed");
}

#[test]
fn the_receipt_line_matches_the_reviewer_gate_exactly() {
    let regex = regex::Regex::new(REVIEWER_GATE_RECEIPT).unwrap();
    let receipt_line = |receipt: Option<&WorkPlanReceipt>| {
        render_pr_body(receipt, "2027-01-15T08:00:00Z")
            .lines()
            .find(|line| line.contains("**WORK_PLAN check**"))
            .unwrap()
            .to_string()
    };
    for hash in ["6c47a827e98f", "000000000000"] {
        let receipt = WorkPlanReceipt {
            outcome: "written".to_string(),
            render_hash: Some(hash.to_string()),
        };
        let line = receipt_line(Some(&receipt));
        assert!(regex.is_match(&line), "the #15220 gate must accept {line:?}");
    }

    // Every other classification is a valid receipt line, and each one keeps
    // the PR off the fast path — the gate wants a machine-rendered `written`.
    let debounced = WorkPlanReceipt {
        outcome: "debounced (elapsed 300s < window 3600s)".to_string(),
        render_hash: Some("6c47a827e98f".to_string()),
    };
    let line = receipt_line(Some(&debounced));
    assert!(
        line.contains("- **WORK_PLAN check**: debounced (elapsed 300s < window 3600s) (render-hash 6c47a827e98f, "),
        "{line}"
    );
    assert!(!regex.is_match(&line));
    let line = receipt_line(None);
    assert!(line.contains("- **WORK_PLAN check**: NOT RUN (render-hash none, "), "{line}");
    assert!(!regex.is_match(&line));
}

#[test]
fn the_body_without_a_receipt_file_says_not_run() {
    let body = render_pr_body(None, "2027-01-15T08:00:00Z");
    assert_eq!(
        receipt_lines(&body),
        vec!["- **WORK_PLAN check**: NOT RUN (render-hash none".to_string()]
    );
    assert!(
        !body.contains("Regenerated backlog snapshot"),
        "the pre-#14204 free-text claim stays gone"
    );
}

#[test]
fn the_body_never_puts_a_closing_keyword_before_a_reference() {
    // #14176: `<keyword> #N` makes GitHub parse a closing link, and merging
    // the docs PR would close that issue. The note inside `### Changes` is
    // posted verbatim, so the whole body is scanned, note included.
    let receipt = WorkPlanReceipt {
        outcome: "current".to_string(),
        render_hash: Some("abcdef012345".to_string()),
    };
    for body in [
        render_pr_body(None, "2027-01-15T08:00:00Z"),
        render_pr_body(Some(&receipt), "2027-01-15T08:00:00Z"),
    ] {
        assert_eq!(closing_keyword_adjacency(&body), Vec::<String>::new(), "{body}");
    }
    // The control: the checker sees the defect it exists for.
    assert_eq!(
        closing_keyword_adjacency("drops closed #286 and fixed owner/repo#9"),
        vec!["closed #286".to_string(), "fixed owner/repo#9".to_string()]
    );
}

#[test]
fn the_utc_stamp_is_the_shape_the_gates_accept() {
    let stamp = utc_stamp(Utc.timestamp_opt(NOW, 0).unwrap());
    assert_eq!(stamp, "2027-01-15T08:00:00Z");
}

#[test]
fn the_receipt_is_read_from_the_file_and_is_always_one_line() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    let path = tmp.path().join(".git/info").join(RECEIPT_FILE);
    assert_eq!(read_work_plan_receipt(tmp.path()), None, "no file: NOT RUN");

    record_written_receipt(tmp.path(), "6c47a827e98f").unwrap();
    assert_eq!(
        read_work_plan_receipt(tmp.path()),
        Some(WorkPlanReceipt {
            outcome: "written".to_string(),
            render_hash: Some("6c47a827e98f".to_string())
        })
    );

    // An empty outcome is no outcome (the shell's `[ -n "$wp_file_val" ]`).
    fs::write(&path, "receipt=\nrender_hash=x\n").unwrap();
    assert_eq!(read_work_plan_receipt(tmp.path()), None);

    // Values are line-based, so neither a CRLF file nor a repeated key can
    // put a second `WORK_PLAN check` line into the body.
    fs::write(&path, "receipt=written\r\nreceipt=again\nrender_hash=6c47a827e98f\n").unwrap();
    let receipt = read_work_plan_receipt(tmp.path()).unwrap();
    assert_eq!(
        (receipt.outcome.as_str(), receipt.render_hash.as_deref()),
        ("written", Some("6c47a827e98f"))
    );
    assert_eq!(receipt_lines(&render_pr_body(Some(&receipt), "2027-01-15T08:00:00Z")).len(), 1);

    // A receipt that is not a regular file never fails the tick.
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(read_work_plan_receipt(tmp.path()), None);
}

#[test]
fn an_absent_or_empty_render_hash_renders_none() {
    // The shell's `${wp_hash:-none}`. The frozen shell oracle
    // (the_port_matches_the_frozen_shell_oracle) is what caught the port
    // printing an empty hash where the shell printed `none`.
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    let path = tmp.path().join(".git/info").join(RECEIPT_FILE);
    record_receipt(tmp.path(), "write-failed", "").unwrap();
    let receipt = read_work_plan_receipt(tmp.path()).unwrap();
    assert_eq!(receipt.render_hash, None);
    assert!(render_pr_body(Some(&receipt), "t")
        .contains("- **WORK_PLAN check**: write-failed (render-hash none, t)"));
    fs::write(&path, "receipt=current\n").unwrap();
    assert_eq!(read_work_plan_receipt(tmp.path()).unwrap().render_hash, None);
    fs::write(&path, "receipt=current\nrender_hash= \n").unwrap();
    assert_eq!(
        read_work_plan_receipt(tmp.path())
            .unwrap()
            .render_hash
            .as_deref(),
        Some(" "),
        "a whitespace-only hash is a value, not an empty one"
    );
}

// ---------------------------------------------------------------------------
// Pool pressure (#6135, #14162)
// ---------------------------------------------------------------------------

#[test]
fn a_reading_is_a_bare_decimal_and_anything_else_is_unknown() {
    assert_eq!(PoolPressure::of("0"), PoolPressure::At(0.0));
    assert_eq!(PoolPressure::of("0.7500\n"), PoolPressure::At(0.75));
    assert_eq!(PoolPressure::of("0.0000"), PoolPressure::At(0.0));
    for not_a_reading in [
        "",
        "  ",
        "0.7.5",
        ".5",
        "5.",
        ".",
        "warning: pool",
        "unavailable",
        "-1",
    ] {
        assert_eq!(PoolPressure::of(not_a_reading), PoolPressure::Unknown, "{not_a_reading:?}");
    }
}

#[test]
fn pool_pressure_reads_the_workspace_ranking_like_tokens_pressure() {
    // A per-repo pool outside any git worktree is the one repo-local layout
    // `resolve_tokens_dir` still honours, so the fixture needs nothing else.
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(
        pool_pressure(tmp.path()),
        PoolPressure::At(0.0),
        "no ranking at all is the verb's own healthy 0"
    );
    let pool = tmp.path().join(".loom/tokens");
    fs::create_dir_all(&pool).unwrap();
    fs::write(pool.join("a.token"), "").unwrap();
    fs::write(pool.join(".ranking"), "a|available\nb|exhausted\nc|rate_limited\nd|available\n")
        .unwrap();
    assert_eq!(pool_pressure(tmp.path()), PoolPressure::At(0.5));
}

#[test]
fn pressure_reason_is_none_below_the_threshold_and_the_ceiling_bounds_the_rest() {
    assert_eq!(pressure_reason(PoolPressure::At(0.69), 0.7), None);
    // Exactly at the threshold is at/above (`!(f < t)`).
    let at_threshold = "Token pool pressure 0.7000 >= threshold 0.7".to_string();
    assert_eq!(pressure_reason(PoolPressure::At(0.7), 0.7), Some(at_threshold.clone()));

    let last_merged = NOW - 300;
    assert_eq!(
        pressure_verdict(at_threshold, last_merged, NOW, 14400),
        PressureVerdict::Defer(
            "Token pool pressure 0.7000 >= threshold 0.7, and only 300s since the last \
             docs-maintenance PR merged (< 14400s max-defer ceiling) -- deferring document \
             maintenance to a later tick."
                .to_string()
        )
    );

    // The ceiling always wins: doc maintenance never starves (AC3). Elapsed
    // == ceiling counts as elapsed; one second less still defers.
    let high = pressure_reason(PoolPressure::At(0.9), 0.7).unwrap();
    for (last, files_anyway) in [
        (NOW - 14400, true),
        (NOW - 14401, true),
        (NOW - 14399, false),
        (0, true),
    ] {
        let verdict = pressure_verdict(high.clone(), last, NOW, 14400);
        assert_eq!(
            matches!(verdict, PressureVerdict::FileAnyway(_)),
            files_anyway,
            "last merged at {last}"
        );
    }
    assert!(matches!(
        pressure_verdict(high, NOW - 14400, NOW, 14400),
        PressureVerdict::FileAnyway(line) if line.contains("filing anyway")
    ));

    // An unreadable pressure read is pressure-UNKNOWN and fails closed: it
    // defers inside the ceiling like a real high reading, and never past it.
    let unknown = pressure_reason(PoolPressure::Unknown, 0.7).unwrap();
    assert!(unknown.contains("UNAVAILABLE") && unknown.contains("#14162"), "{unknown}");
    assert!(matches!(
        pressure_verdict(unknown.clone(), last_merged, NOW, 14400),
        PressureVerdict::Defer(_)
    ));
    assert!(matches!(
        pressure_verdict(unknown.clone(), NOW - 99999, NOW, 14400),
        PressureVerdict::FileAnyway(_)
    ));
    assert!(matches!(
        pressure_verdict(unknown, 0, NOW, 14400),
        PressureVerdict::FileAnyway(_)
    ));
}

#[test]
fn the_merge_clock_anchors_on_any_docs_pr_and_ignores_everything_else() {
    let row = |head: &str, title: &str, merged_at: &str| PrRow {
        head_ref_name: head.to_string(),
        title: title.to_string(),
        merged_at: Some(merged_at.to_string()),
    };
    let at = |epoch: i64| Utc.timestamp_opt(epoch, 0).unwrap().to_rfc3339();
    let rows = vec![
        row("feature/x", "feat: real work", &at(NOW - 10)),
        row("docs/guide-update-20260101-000000", DOCS_PR_TITLE, &at(NOW - 5000)),
        row("chore/branch", DOCS_PR_TITLE, &at(NOW - 3000)),
    ];
    assert_eq!(
        newest_docs_merge_epoch(&rows),
        NOW - 3000,
        "the newest docs PR, by branch OR title"
    );
    assert_eq!(newest_docs_merge_epoch(&rows[..1]), 0, "a non-docs PR never anchors the clock");
    assert_eq!(newest_docs_merge_epoch(&[]), 0);
}

#[test]
fn the_predicate_matches_the_role_prompt() {
    // `GUIDE_DOCS_PR_EXCLUDE` stays defined in the prompt for Steps 1-4;
    // the verb's copy must keep saying the same thing.
    let line = GUIDE_MD
        .lines()
        .find(|line| line.starts_with("GUIDE_DOCS_PR_EXCLUDE="))
        .expect("guide-documents.md defines GUIDE_DOCS_PR_EXCLUDE");
    assert!(line.contains(&format!("startswith(\"{DOCS_BRANCH_PREFIX}\")")), "{line}");
    assert!(line.contains(&format!("(.title == \"{DOCS_PR_TITLE}\")")), "{line}");
    assert_eq!(DOCS_PR_TITLE, "docs: Guide document maintenance update");
}

// ---------------------------------------------------------------------------
// Settings (#13897, #6135)
// ---------------------------------------------------------------------------

#[test]
fn pinned_paths_fail_safe_and_the_knobs_fall_back_to_their_defaults() {
    assert_eq!(DocsMaintenanceConfig::parse("not json"), DocsMaintenanceConfig::default());
    assert_eq!(DocsMaintenanceConfig::parse("{}"), DocsMaintenanceConfig::default());
    let text = r#"{"guide":{"docsMaintenance":{"pinnedPaths":["WORK_LOG.md","README.md"],"poolPressureThreshold":0.9,"poolPressureMaxDeferSecs":7200}}}"#;
    let config = DocsMaintenanceConfig::parse(text);
    assert_eq!(config.pinned_paths, vec!["WORK_LOG.md", "README.md"]);
    assert_eq!(config.pool_pressure_threshold, Some(0.9));
    assert_eq!(config.pool_pressure_max_defer_secs, Some(7200));

    // A non-array (or non-string element) is an empty set: nothing is
    // wrongly excluded from staging. A non-number knob is its default.
    for bad in [
        r#"{"guide":{"docsMaintenance":{"pinnedPaths":"README.md"}}}"#,
        r#"{"guide":{"docsMaintenance":{"pinnedPaths":["README.md",5]}}}"#,
    ] {
        assert!(DocsMaintenanceConfig::parse(bad).pinned_paths.is_empty(), "{bad}");
    }
    let bad = r#"{"guide":{"docsMaintenance":{"poolPressureThreshold":"0.9","poolPressureMaxDeferSecs":null}}}"#;
    let config = DocsMaintenanceConfig::parse(bad);
    assert_eq!(config.pool_pressure_threshold, None);
    assert_eq!(config.pool_pressure_max_defer_secs, None);

    let defaults = Knobs::resolve(|_| None, &DocsMaintenanceConfig::default()).unwrap();
    assert_eq!(defaults.pool_pressure_threshold, DEFAULT_POOL_PRESSURE_THRESHOLD);
    assert_eq!(defaults.pool_pressure_max_defer_secs, DEFAULT_POOL_PRESSURE_MAX_DEFER_SECS);
    assert!(defaults.pinned_paths.is_empty());

    let config = DocsMaintenanceConfig::parse(text);
    let configured = Knobs::resolve(|_| None, &config).unwrap();
    assert_eq!(configured.pinned_paths, vec!["WORK_LOG.md", "README.md"]);
    assert_eq!(configured.pool_pressure_threshold, 0.9);
    assert_eq!(configured.pool_pressure_max_defer_secs, 7200);

    let env = |key: &str| match key {
        "LOOM_GUIDE_DOCS_PINNED_PATHS" => Some("WORK_PLAN.md  README.md".to_string()),
        "LOOM_GUIDE_POOL_PRESSURE_THRESHOLD" => Some("0.5".to_string()),
        "LOOM_GUIDE_POOL_PRESSURE_MAX_DEFER_SECS" => Some("60".to_string()),
        "LOOM_GUIDE_POOL_PRESSURE_NOW" => Some("1234".to_string()),
        _ => None,
    };
    let overridden = Knobs::resolve(env, &config).unwrap();
    assert_eq!(overridden.pinned_paths, vec!["WORK_PLAN.md", "README.md"]);
    assert_eq!(overridden.pool_pressure_threshold, 0.5);
    assert_eq!(overridden.pool_pressure_max_defer_secs, 60);
    assert_eq!(overridden.now_secs, 1234);

    // `${VAR:-…}`: an empty override falls through to the config value.
    let empty = Knobs::resolve(|_| Some(String::new()), &config).unwrap();
    assert_eq!(empty.pinned_paths, vec!["WORK_LOG.md", "README.md"]);
    assert_eq!(empty.pool_pressure_threshold, 0.9);
}

#[test]
fn an_invalid_environment_override_is_an_error() {
    let config = DocsMaintenanceConfig::default();
    let error = Knobs::resolve(
        |key| (key == "LOOM_GUIDE_POOL_PRESSURE_THRESHOLD").then(|| "high".to_string()),
        &config,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("LOOM_GUIDE_POOL_PRESSURE_THRESHOLD"),
        "{error}"
    );
    let error = Knobs::resolve(
        |key| (key == "LOOM_GUIDE_POOL_PRESSURE_MAX_DEFER_SECS").then(|| "1.5".to_string()),
        &config,
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("LOOM_GUIDE_POOL_PRESSURE_MAX_DEFER_SECS"),
        "{error}"
    );
}

#[test]
fn archive_names_match_the_glob_digit_for_digit() {
    for name in ["WORK_LOG_2026-07.md", "WORK_LOG_1999-12.md"] {
        assert!(is_archive_name(name), "{name}");
    }
    for name in [
        "WORK_LOG_2026-7.md",
        "WORK_LOG_20261-07.md",
        "WORK_LOG_2026-07-01.md",
        "notes.md",
        "WORK_LOG.md",
        "work_log/WORK_LOG_2026-07.md",
    ] {
        assert!(!is_archive_name(name), "{name}");
    }
}

#[test]
fn the_verb_is_reachable_as_guide_create_docs_pr() {
    use clap::Parser;

    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        guide: GuideCommand,
    }
    let parsed =
        Harness::try_parse_from(["x", "create-docs-pr", "--docs-worktree", "/tmp/docs-wt"]);
    assert!(
        matches!(
            parsed,
            Ok(Harness {
                guide: GuideCommand::CreateDocsPr(_)
            })
        ),
        "create-docs-pr --docs-worktree must parse under guide"
    );
    assert!(
        Harness::try_parse_from(["x", "create-docs-pr"]).is_err(),
        "--docs-worktree is required"
    );
}

// ---------------------------------------------------------------------------
// The tick, end to end
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn a_tick_with_a_delta_commits_rechecks_pushes_and_opens_the_pr_with_the_rendered_body() {
    let fx = Fixture::new();
    fx.edit("WORK_LOG.md", edited_work_log());
    fx.receipt("6c47a827e98f");
    let (result, out) = run(&fx.env());
    result.unwrap();

    assert_eq!(fx.committed_message().trim_end(), COMMIT_MESSAGE);
    assert_eq!(fx.committed_files(), "WORK_LOG.md\n");

    let calls = fx.calls();
    let recheck = fx.position("api repos/{owner}/{repo}/pulls?state=open&per_page=100&page=1");
    let create = fx.position("pr create");
    assert!(
        calls[recheck].ends_with("heads=1 commits=2"),
        "the recheck runs after the local commit and before the push (#5615): {}",
        calls[recheck]
    );
    assert!(create > recheck, "create after recheck: {calls:?}");
    assert!(
        calls[create].ends_with("heads=2 commits=2"),
        "the push lands before gh pr create: {}",
        calls[create]
    );
    assert!(calls[create].contains(
        "--title docs: Guide document maintenance update --label loom:review-requested --body <body:"
    ));
    assert!(
        !calls.iter().any(|call| call.contains("--state merged")),
        "a tick below the pressure threshold never reads the merge clock (#6135 AC4): {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.contains("pr view 123 --json closingIssuesReferences")),
        "the #14176 backstop read: {calls:?}"
    );

    let body = fx.pr_body();
    assert_eq!(
        receipt_lines(&body),
        vec!["- **WORK_PLAN check**: written (render-hash 6c47a827e98f".to_string()]
    );
    assert!(body.ends_with("*Automated by Guide role - document maintenance phase*"));
    let url = format!("https://github.com/{}/pull/123", fx.writable.repo);
    assert!(out.lines().any(|line| line == url), "the created PR URL is printed: {out}");

    // #6136: telemetry carries the PR number and this tick's files, and is
    // recorded BEFORE the lock is released.
    let telemetry = fx.position("telemetry:record");
    let release = fx.position("lock:release");
    assert!(telemetry < release, "{calls:?}");
    assert!(
        calls[telemetry].ends_with("--pr 123 --duration-sec 42 --files WORK_LOG.md"),
        "{}",
        calls[telemetry]
    );
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn nothing_staged_releases_the_lock_and_never_reads_pressure() {
    let fx = Fixture::new();
    let mut env = fx.env();
    env.read_pressure = |_| panic!("empty tick read pool pressure");
    let (result, out) = run(&env);
    result.unwrap();

    assert_eq!(out, "No document changes to commit.\n");
    assert_eq!(fx.commit_count(), 1, "nothing was committed");
    assert_eq!(fx.calls(), vec!["lock:release".to_string()], "no forge call at all");
    fx.assert_no_pr();
}

#[test]
#[serial_test::serial]
fn a_pinned_path_is_never_staged_and_its_edits_are_announced() {
    let fx = Fixture::new();
    fx.config(r#"{"guide":{"docsMaintenance":{"pinnedPaths":["README.md"]}}}"#);
    fx.edit("WORK_LOG.md", edited_work_log());
    fx.edit("WORK_PLAN.md", "# Work Plan\n\n- changed\n");
    fx.edit("README.md", "# Readme\n\nstale section\n");
    let (result, out) = run(&fx.env());
    result.unwrap();

    assert_eq!(fx.committed_files(), "WORK_LOG.md\nWORK_PLAN.md\n");
    assert!(
        out.contains("WARNING: README.md is evidence-pinned (guide.docsMaintenance.pinnedPaths)"),
        "{out}"
    );
    assert!(out.contains("regeneration recipe"), "{out}");
    assert_eq!(
        fx.tracked_changes(),
        " M README.md\n",
        "the pinned edit stays in the worktree, unstaged"
    );
}

#[test]
#[serial_test::serial]
fn a_pinned_only_diff_stages_nothing_and_opens_no_pr() {
    let fx = Fixture::new();
    fx.config(
        r#"{"guide":{"docsMaintenance":{"pinnedPaths":["WORK_LOG.md","WORK_PLAN.md","README.md"]}}}"#,
    );
    fx.edit("WORK_LOG.md", edited_work_log());
    fx.edit("README.md", "# Readme\n\nstale section\n");
    let (result, out) = run(&fx.env());
    result.unwrap();

    assert_eq!(out.matches("WARNING: ").count(), 2, "{out}");
    assert!(out.contains("No document changes to commit."));
    assert_eq!(fx.commit_count(), 1);
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn an_empty_pinned_set_stages_all_three_without_a_warning() {
    let fx = Fixture::new();
    for path in FIXED_DOC_PATHS {
        fx.edit(path, &format!("# {path}\n\nedited\n"));
    }
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "README.md\nWORK_LOG.md\nWORK_PLAN.md\n");
    assert!(!out.contains("WARNING"), "{out}");
}

#[test]
fn a_pinned_path_with_a_space_excludes_nothing() {
    // The pinned set is whitespace-separated, so an entry with a space can
    // only be its own path — never one of the three fixed names.
    assert!(!is_pinned(&["my docs.md".to_string()], "README.md"));
    assert!(is_pinned(&["WORK_LOG.md".to_string(), "README.md".to_string()], "README.md"));
}

#[test]
#[serial_test::serial]
fn a_readme_only_diff_on_a_pinned_readme_opens_no_pr() {
    // The #13897 live incident: a README-staleness edit on an
    // evidence-pinned README must not become a PR CI can never accept.
    let fx = Fixture::new();
    fx.config(r#"{"guide":{"docsMaintenance":{"pinnedPaths":["README.md"]}}}"#);
    fx.edit("README.md", "# Readme\n\nstale section\n");
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert!(out.contains("No document changes to commit."), "{out}");
    assert!(out.contains("WARNING: README.md is evidence-pinned"), "{out}");
    assert_eq!(fx.commit_count(), 1);
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn a_repo_without_one_of_the_fixed_paths_still_gets_its_docs_pr() {
    let fx = Fixture::new();
    git(&fx.wt, &["rm", "-q", "README.md"]);
    git(&fx.wt, &["commit", "-q", "-m", "no readme"]);
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_LOG.md\n");
}

#[test]
#[serial_test::serial]
fn fixed_path_deletions_are_committed() {
    let fx = Fixture::new();
    for path in FIXED_DOC_PATHS {
        fs::remove_file(fx.wt.join(path)).unwrap();
    }
    run(&fx.env()).0.unwrap();
    assert_eq!(
        git(&fx.wt, &["diff", "--name-status", "HEAD^", "HEAD"]),
        "D\tREADME.md\nD\tWORK_LOG.md\nD\tWORK_PLAN.md\n"
    );
}

#[test]
#[serial_test::serial]
fn only_pattern_matching_archives_are_staged_and_a_pinned_archive_is_skipped() {
    let fx = Fixture::new();
    let archives = fx.wt.join("work_log");
    fs::create_dir_all(&archives).unwrap();
    fs::write(archives.join("notes.md"), "stray\n").unwrap();
    fs::write(archives.join("WORK_LOG_2026-7.md"), "single-digit month\n").unwrap();
    fs::write(archives.join("WORK_LOG_2026-07.md"), "july\n").unwrap();
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_LOG.md\nwork_log/WORK_LOG_2026-07.md\n");

    let fx = Fixture::new();
    fx.config(r#"{"guide":{"docsMaintenance":{"pinnedPaths":["work_log/WORK_LOG_2026-07.md"]}}}"#);
    fs::create_dir_all(fx.wt.join("work_log")).unwrap();
    fs::write(fx.wt.join("work_log/WORK_LOG_2026-07.md"), "july\n").unwrap();
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_LOG.md\n");
}

// ---------------------------------------------------------------------------
// The post-stage hook (#13892)
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn the_hook_runs_in_the_worktree_and_stages_exactly_what_it_prints() {
    let fx = Fixture::new();
    fx.hook(
        r#"[ "$PWD" = "$DOCS_WT" ] && [ -d "$DOCS_WT/.loom" ] || exit 7
printf '{"ok": true}' > contract.json
echo ""
echo contract.json
echo ""
printf '{"unprinted": true}' > silent.json"#,
    );
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(
        fx.committed_files(),
        "WORK_LOG.md\ncontract.json\n",
        "an unprinted file is never swept in"
    );
}

#[test]
#[serial_test::serial]
fn a_hook_that_exits_non_zero_fails_closed() {
    let fx = Fixture::new();
    fx.hook("echo envelope.json\nexit 3");
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("exited 3") && error.contains("failing closed"), "{error}");
    fx.assert_discarded_and_released();
}

#[test]
#[serial_test::serial]
fn a_hook_that_is_not_an_executable_regular_file_fails_closed() {
    let fx = Fixture::new();
    fs::create_dir_all(fx.wt.join(".loom")).unwrap();
    write_with_mode(&fx.wt.join(POST_STAGE_HOOK), "#!/usr/bin/env bash\necho WORK_LOG.md\n", 0o644);
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("not an executable regular file") && error.contains("chmod +x"),
        "{error}"
    );
    fx.assert_discarded_and_released();

    fx.reset_log();
    fs::remove_file(fx.wt.join(POST_STAGE_HOOK)).unwrap();
    fs::create_dir(fx.wt.join(POST_STAGE_HOOK)).unwrap();
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("not an executable regular file"), "{error}");
    fx.assert_discarded_and_released();
}

#[test]
#[serial_test::serial]
fn a_hook_that_prints_an_unsafe_path_fails_closed() {
    for printed in ["/etc/passwd", "../outside.md", "a..b.md"] {
        let fx = Fixture::new();
        fx.hook(&format!("echo {printed}"));
        fx.edit("WORK_LOG.md", edited_work_log());
        let (result, _) = run(&fx.env());
        let error = result.unwrap_err().to_string();
        assert!(error.contains("unsafe path") && error.contains(printed), "{printed}: {error}");
        fx.assert_discarded_and_released();
    }
}

#[test]
#[serial_test::serial]
fn a_hook_path_that_cannot_be_staged_fails_closed() {
    let fx = Fixture::new();
    fx.hook("echo missing.json");
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("'missing.json' but it could not be staged"), "{error}");
    fx.assert_discarded_and_released();
}

// ---------------------------------------------------------------------------
// Pool pressure, the recheck, the backstop
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn pressure_inside_the_ceiling_discards_the_diff_and_defers() {
    let fx = Fixture::new();
    let _repo = crate::env_test_support::EnvGuard::set("LOOM_REPO", "other/project")
        .and_set("GH_REPO", Some(fx.writable.repo.as_ref()));
    fx.gh_answers(&GhAnswers::merged(
        NOW - 300,
        "docs/guide-update-20260101-000000",
        DOCS_PR_TITLE,
    ));
    fx.edit("WORK_LOG.md", edited_work_log());
    let mut env = fx.env();
    env.read_pressure = |_| PoolPressure::At(0.75);
    let (result, out) = run(&env);
    result.unwrap();

    assert!(
        out.contains(
            "Token pool pressure 0.7500 >= threshold 0.7, and only 300s since the last \
             docs-maintenance PR merged (< 14400s max-defer ceiling) -- deferring document \
             maintenance to a later tick."
        ),
        "{out}"
    );
    assert_eq!(fx.tracked_changes(), "", "the diff was discarded for this tick");
    assert_eq!(fx.commit_count(), 1);
    let calls = fx.calls();
    assert!(
        calls[fx.position("pr list --state merged")]
            .contains("--limit 30 --json title,mergedAt,headRefName"),
        "the max-defer clock is read through the uncached listing, no --jq: {calls:?}"
    );
    assert!(
        calls[fx.position("pr list --state merged")]
            .ends_with(&format!("repo={}", fx.writable.repo)),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.contains("pulls?state=open")),
        "no recheck, no push: a deferred tick stops here: {calls:?}"
    );
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn pressure_past_the_ceiling_files_anyway() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers::merged(
        NOW - 20000,
        "docs/guide-update-20260101-000000",
        DOCS_PR_TITLE,
    ));
    fx.edit("WORK_LOG.md", edited_work_log());
    let mut env = fx.env();
    env.read_pressure = |_| PoolPressure::At(0.99);
    let (result, out) = run(&env);
    result.unwrap();
    assert!(out.contains("-- filing anyway."), "{out}");
    assert_eq!(fx.commit_count(), 2);
    assert!(fx.calls().iter().any(|call| call.contains("pr create")));
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn an_open_docs_pr_found_on_recheck_discards_the_tick_without_pushing() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        open_prs: r#"[{"number":432,"head":{"ref":"feature/other"}},{"number":77,"head":{"ref":"docs/guide-update-20261128-000001"}}]"#
            .to_string(),
        ..GhAnswers::answers()
    });
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();

    assert!(
        out.contains(
            "Docs PR #77 appeared (likely another fleet host's tick) since Step 1's check."
        ),
        "{out}"
    );
    assert_eq!(fx.commit_count(), 2, "the local commit was made before the recheck");
    assert!(
        fx.calls()[fx.position("pulls?state=open")].ends_with("heads=1 commits=2"),
        "nothing was pushed"
    );
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

/// A full 100-row page of PRs that are not docs PRs.
fn full_page_without_a_docs_pr() -> String {
    let rows: Vec<String> = (1..=100)
        .map(|n| format!(r#"{{"number":{n},"head":{{"ref":"feature/issue-{n}"}}}}"#))
        .collect();
    format!("[{}]", rows.join(","))
}

#[test]
#[serial_test::serial]
fn a_docs_pr_at_rank_101_is_found_by_the_paged_recheck() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        open_prs: full_page_without_a_docs_pr(),
        ..GhAnswers::answers()
    });
    fx.page(2, r#"[{"number":777,"head":{"ref":"docs/guide-update-20261128-000001"}}]"#);
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert!(out.contains("Docs PR #777 appeared"), "{out}");
    assert!(
        fx.calls()
            .iter()
            .any(|call| call.contains("per_page=100&page=2")),
        "the second page was read: {:?}",
        fx.calls()
    );
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn a_match_free_multi_page_listing_permits_exactly_one_create() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        open_prs: full_page_without_a_docs_pr(),
        ..GhAnswers::answers()
    });
    fx.page(2, r#"[{"number":900,"head":{"ref":"feature/last"}}]"#);
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _out) = run(&fx.env());
    result.unwrap();
    let creates = fx
        .calls()
        .iter()
        .filter(|call| call.contains("pr create"))
        .count();
    assert_eq!(creates, 1, "{:?}", fx.calls());
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn an_unreadable_recheck_page_defers_without_pushing_or_creating() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        open_prs: full_page_without_a_docs_pr(),
        ..GhAnswers::answers()
    });
    fx.fail_page(2);
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert!(
        out.contains("Could not re-read the whole open-PR listing before pushing (page 2:"),
        "{out}"
    );
    assert!(
        fx.calls()[fx.position("page=2")].ends_with("heads=1 commits=2"),
        "nothing was pushed"
    );
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn an_empty_first_page_read_is_unknown_not_no_docs_pr() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        open_prs: String::new(),
        ..GhAnswers::answers()
    });
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert!(out.contains("Could not re-read the whole open-PR listing"), "{out}");
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn closing_references_comment_on_and_close_the_pr() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        closing_refs: r#"{"closingIssuesReferences":[{"number":5},{"number":9}]}"#.to_string(),
        ..GhAnswers::answers()
    });
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();

    assert!(
        out.contains("docs PR #123 would close issue(s) [5,9] via a closing keyword in its body."),
        "{out}"
    );
    let comment = fx.position("pr comment 123 --body <body:Closing this docs-only PR:");
    assert!(
        fx.calls()[comment].contains("would close unrelated issue(s) [5,9]"),
        "{}",
        fx.calls()[comment]
    );
    assert!(fx.position("pr close 123") > comment);
    assert!(
        fx.position("lock:release") > fx.position("pr close 123"),
        "the lock is released last: {:?}",
        fx.calls()
    );
}

#[test]
#[serial_test::serial]
fn an_unreadable_closing_reference_check_is_reported_not_treated_as_clean() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        view_exit: 1,
        ..GhAnswers::answers()
    });
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert!(
        out.contains(
            "could not read closingIssuesReferences for PR #123; closing-link check \
             inconclusive, not treated as clean"
        ),
        "{out}"
    );
    assert!(!fx.calls().iter().any(|call| call.contains("pr close")));
    assert!(!fx.calls().iter().any(|call| call.contains("pr comment")));
    fx.assert_lock_released_once();
}

// ---------------------------------------------------------------------------
// Refusals and failures: the lock still goes
// ---------------------------------------------------------------------------

#[test]
#[serial_test::serial]
fn a_worktree_without_the_sentinel_is_refused_before_anything_is_staged() {
    let fx = Fixture::new();
    fs::remove_file(fx.wt.join(SENTINEL)).unwrap();
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("not a Loom-managed worktree") && error.contains("--docs-worktree"),
        "{error}"
    );
    assert_eq!(git(&fx.wt, &["diff", "--cached", "--name-only"]), "", "nothing was staged");
    assert_eq!(fx.commit_count(), 1);
    fx.assert_lock_released_once();
    fx.assert_no_pr();

    let env = DocsPrEnv {
        docs_worktree: fx.root.join("nowhere"),
        ..fx.env()
    };
    let (result, _) = run(&env);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("not a Loom-managed worktree"));
}

#[test]
#[serial_test::serial]
fn a_detached_head_is_refused() {
    let fx = Fixture::new();
    git(&fx.wt, &["checkout", "-q", "--detach"]);
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("detached HEAD"), "{error}");
    fx.assert_lock_released_once();
    fx.assert_no_pr();
}

#[test]
#[serial_test::serial]
fn a_read_only_docs_worktree_is_refused_before_commit_or_push() {
    let fx = Fixture::with_write_access(false);
    fx.edit("WORK_LOG.md", edited_work_log());
    let error = run(&fx.env()).0.unwrap_err();
    assert!(error.to_string().contains("cannot write"), "{error}");
    assert_eq!(fx.commit_count(), 1);
    assert!(git(&fx.wt, &["ls-remote", "--heads", "origin", BRANCH]).is_empty());
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn a_failed_push_is_an_error_and_releases_the_lock() {
    let fx = Fixture::new();
    git(
        &fx.wt,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            fx.root.join("nowhere.git").to_str().unwrap(),
        ],
    );
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("git push:"), "{error}");
    assert_eq!(fx.commit_count(), 2, "the commit is local, as before the push");
    fx.assert_no_pr();
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn a_failed_pr_create_is_an_error_and_releases_the_lock() {
    let fx = Fixture::new();
    fx.gh_answers(&GhAnswers {
        create_exit: 1,
        ..GhAnswers::answers()
    });
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("gh pr create:") && error.contains("stub gh: create failed"),
        "{error}"
    );
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn a_missing_create_url_recovers_only_an_unambiguous_open_pr_for_the_pushed_branch() {
    for (prs_by_head, recover) in [
        (r#"[{"number":456,"isCrossRepository":false,"headRefName":"@@BRANCH@@"}]"#, true),
        (r#"[{"number":456,"isCrossRepository":true,"headRefName":"@@BRANCH@@"}]"#, false),
        (r#"[{"number":456,"isCrossRepository":false,"headRefName":"unrelated"}]"#, false),
        (
            r#"[{"number":456,"isCrossRepository":false,"headRefName":"@@BRANCH@@"},{"number":789,"isCrossRepository":false,"headRefName":"@@BRANCH@@"}]"#,
            false,
        ),
    ] {
        let fx = Fixture::new();
        fx.gh_answers(&GhAnswers {
            create_url: "",
            prs_by_head,
            ..GhAnswers::answers()
        });
        fx.edit("WORK_LOG.md", edited_work_log());
        let (result, _) = run(&fx.env());
        assert_eq!(result.is_ok(), recover, "{result:?}");
        let calls = fx.calls();
        assert!(calls
            .iter()
            .any(|call| call.contains(&format!("pr list --head {BRANCH} --state open"))));
        assert_eq!(
            calls
                .iter()
                .any(|call| call.contains("pr view 456 --json closingIssuesReferences")),
            recover
        );
        assert_eq!(
            calls
                .iter()
                .any(|call| call.contains("telemetry:record --pr 456")),
            recover
        );
        fx.assert_lock_released_once();
    }
}

#[test]
#[serial_test::serial]
fn a_create_without_a_valid_pr_url_names_the_pushed_branch_and_releases_the_lock() {
    for create_url in [
        "",
        "created",
        "https://github.com/@@REPO@@/issues/123",
        "https://github.com/other/project/pull/123",
        "https://other.example/@@REPO@@/pull/123",
        "https://github.com/@@REPO@@/pull/0",
    ] {
        let fx = Fixture::new();
        fx.gh_answers(&GhAnswers {
            create_url,
            ..GhAnswers::answers()
        });
        fx.edit("WORK_LOG.md", edited_work_log());
        let (result, _) = run(&fx.env());
        let error = result.unwrap_err().to_string();
        assert!(error.contains(BRANCH) && error.contains("closing-reference check"), "{error}");
        let calls = fx.calls();
        assert!(calls[fx.position("pr create")].ends_with("heads=2 commits=2"));
        assert!(!calls
            .iter()
            .any(|call| call.contains("pr view") || call.contains("telemetry:record")));
        fx.assert_lock_released_once();
    }
}

#[test]
#[serial_test::serial]
fn a_missing_lock_script_is_reported_and_never_fails_the_tick() {
    let fx = Fixture::new();
    fs::remove_file(fx.root.join(LOCK_SCRIPT)).unwrap();
    fx.edit("WORK_LOG.md", edited_work_log());
    let (result, out) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.commit_count(), 2);
    assert!(!out.contains("non-fatal"), "telemetry still recorded: {out}");
}

// ---------------------------------------------------------------------------
// The frozen shell oracle (defaults/docs/verification-recipes.md §6).
// `create_docs_pr()`'s receipt splice and `should_defer_for_pool_pressure()`
// were run ONCE, by the committed generator, over a corpus enumerated from
// the input grammar at the rev in the fixture's `_meta` line. The port
// replays the same corpus here; nothing re-runs the shell. It is what caught
// the port rendering an empty render hash where the shell rendered `none`.
// ---------------------------------------------------------------------------
const SHELL_ORACLE: &str = include_str!("../../tests/fixtures/guide_docs_pr_shell_oracle.jsonl");

/// The body with every NAMED divergence class elided. A difference that
/// survives this is a finding, not a class.
///
/// - `how-staged`: the template paragraph that said "see `create_docs_pr()`'s
///   `git add` above" now says "see `loom-daemon guide create-docs-pr`".
///   Prose inside the body, nothing the Judge/Champion gates read.
fn elide_body_divergences(body: &str) -> String {
    body.replace("`create_docs_pr()`'s `git add` above", "<HOW-STAGED>")
        .replace("`loom-daemon guide create-docs-pr`", "<HOW-STAGED>")
}

/// The verdict's line with every NAMED divergence class elided.
///
/// - `number-rendering`: the shell echoed the reading and the configured
///   threshold as text (`1`, `0.70`); the port prints both in canonical
///   numeric form. A difference in rendering, not in the decision.
/// - `unknown-cause`: the shell's parenthetical named the cross-process
///   failures it classified; the port has no cross-process read, so its
///   parenthetical says only that no number was produced.
fn elide_verdict_divergences(message: &str) -> String {
    let cause = regex::Regex::new(r"UNAVAILABLE \([^)]*\)").unwrap();
    let numbers = regex::Regex::new(r"pressure ([0-9.]+) >= threshold ([0-9.]+)").unwrap();
    let canonical = |text: &str| {
        text.parse::<f64>()
            .map_or_else(|_| text.to_string(), |v| format!("{v:.4}"))
    };
    numbers
        .replace_all(
            &cause.replace_all(message, "UNAVAILABLE (<cause>)"),
            |caps: &regex::Captures| {
                format!("pressure {} >= threshold {}", canonical(&caps[1]), canonical(&caps[2]))
            },
        )
        .into_owned()
}

#[test]
fn the_port_matches_the_frozen_shell_oracle() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    fs::create_dir_all(tmp.path().join(".git/info")).unwrap();
    let path = tmp.path().join(".git/info").join(RECEIPT_FILE);
    let mut bodies = 0usize;
    let mut verdicts = 0usize;
    let mut distinct_shell_bodies = std::collections::BTreeSet::new();
    // Rows whose answer a plausible mutation of the port would flip: the
    // corpus must contain some of each, or it proves nothing about them.
    let (mut at_threshold, mut boundary_clock, mut unknown_readings, mut no_history) = (0, 0, 0, 0);

    for line in SHELL_ORACLE
        .lines()
        .filter(|line| !line.starts_with("{\"_meta"))
    {
        let record: serde_json::Value = serde_json::from_str(line).unwrap();
        match record["kind"].as_str().unwrap() {
            "body" => {
                bodies += 1;
                let receipt = record["receipt"].as_str();
                let _ = fs::remove_file(&path);
                if let Some(content) = receipt {
                    fs::write(&path, content).unwrap();
                }
                let port = render_pr_body(read_work_plan_receipt(tmp.path()).as_ref(), "<UTC>");
                let shell = record["body"].as_str().unwrap();
                distinct_shell_bodies.insert(shell.to_string());
                assert_eq!(
                    elide_body_divergences(&port),
                    elide_body_divergences(shell),
                    "receipt {:?}",
                    receipt.map(str::escape_debug)
                );
            }
            "verdict" => {
                verdicts += 1;
                let reading = record["reading"].as_str().unwrap();
                let reading_rc = record["reading_rc"].as_i64().unwrap();
                let threshold: f64 = record["threshold"].as_str().unwrap().parse().unwrap();
                let max_defer = record["max_defer"].as_i64().unwrap();
                let now = record["now"].as_i64().unwrap();
                let last_merged = record["last_offset"]
                    .as_i64()
                    .map_or(0, |offset| now - offset);

                let shell_defer = record["defer"].as_bool().unwrap();
                assert_eq!(record["rc"].as_i64().unwrap(), i64::from(!shell_defer));

                // A daemon without the verb is the one shape the port cannot
                // reproduce (it no longer spawns one): by construction that
                // is a read that produced no number.
                let pressure = if reading_rc == 0 {
                    PoolPressure::of(reading)
                } else {
                    PoolPressure::Unknown
                };
                if pressure == PoolPressure::Unknown {
                    unknown_readings += 1;
                }
                if matches!(pressure, PoolPressure::At(fraction) if fraction == threshold) {
                    at_threshold += 1;
                }
                if matches!(record["last_offset"].as_i64(), Some(offset) if offset == max_defer || offset == max_defer - 1)
                {
                    boundary_clock += 1;
                }
                let (port_defer, port_message) = match pressure_reason(pressure, threshold) {
                    None => (false, String::new()),
                    Some(reason) => {
                        if record["last_offset"].is_null() {
                            no_history += 1;
                        }
                        match pressure_verdict(reason, last_merged, now, max_defer) {
                            PressureVerdict::Defer(line) => (true, line),
                            PressureVerdict::FileAnyway(line) => (false, line),
                        }
                    }
                };
                assert_eq!(
                    port_defer, shell_defer,
                    "reading {reading:?}, threshold {threshold}, offset {:?}, ceiling {max_defer}",
                    record["last_offset"]
                );
                assert_eq!(
                    elide_verdict_divergences(&port_message),
                    elide_verdict_divergences(record["message"].as_str().unwrap()),
                    "reading {reading:?}, threshold {threshold}, offset {:?}, ceiling {max_defer}",
                    record["last_offset"]
                );
            }
            other => panic!("unknown oracle record kind {other}"),
        }
    }

    assert!(bodies >= 21, "body corpus shrank: {bodies}");
    assert!(verdicts >= 675, "verdict corpus shrank: {verdicts}");
    assert!(
        distinct_shell_bodies.len() >= 10,
        "a port that ignored the receipt file would pass: {} distinct bodies",
        distinct_shell_bodies.len()
    );
    for (what, count) in [
        ("reading exactly at the threshold (a `<=` comparison would flip)", at_threshold),
        (
            "merge clock at or one second before the ceiling (an off-by-one would flip)",
            boundary_clock,
        ),
        ("non-reading pressure output (a `0` fallback would flip)", unknown_readings),
        (
            "no docs PR ever merged under pressure (a starve-forever port would flip)",
            no_history,
        ),
    ] {
        assert!(count > 0, "the corpus has no case {what}");
    }
}

// ---------------------------------------------------------------------------
// Step 3 bypass check (#16079): refuse a changed `guide:plan-body` region
// without a receipt, and refuse stamp-only region edits per #15220.
// ---------------------------------------------------------------------------

fn plan_with_region(stamp: &str, body: &str, footer: &str) -> String {
    format!(
        "# Work Plan\n\n<!-- guide:plan-body:start -->\n{stamp}\n{body}\n\
         <!-- guide:plan-body:end -->\n\n{footer}\n"
    )
}

const STAMP_BASE: &str =
    "_Generated: 2026-11-23T21:49:26Z (snapshot; compare against live labels)_";
const STAMP_HEAD: &str =
    "_Generated: 2026-11-24T12:00:00Z (snapshot; compare against live labels)_";
const REGION_BASE: &str = "## Ready\n\n- **#1**: First";
const REGION_HEAD: &str = "## Ready\n\n- **#1**: First\n- **#2**: Second";

fn commit_plan_in_fixture(fx: &Fixture, text: &str) {
    fx.edit("WORK_PLAN.md", text);
    git(&fx.wt, &["add", "--", "WORK_PLAN.md"]);
    git(&fx.wt, &["commit", "-q", "-m", "seed work plan"]);
}

#[test]
#[serial_test::serial]
fn plan_body_region_changed_without_receipt_is_refused() {
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    fx.edit("WORK_PLAN.md", &plan_with_region(STAMP_HEAD, REGION_HEAD, "Footer."));

    let (result, _) = run(&fx.env());
    let error = result
        .expect_err("changed guide:plan-body region with no receipt must be refused")
        .to_string();
    assert!(error.contains("guide:plan-body"), "{error}");
    assert!(error.contains(RECEIPT_FILE), "{error}");
    assert!(error.contains("update_work_plan()"), "{error}");
    assert_eq!(fx.tracked_changes(), "", "staged diff discarded");
    assert_eq!(fx.commit_count(), 2, "no new commit");
    assert!(
        fx.calls().iter().all(|call| call.starts_with("lock:")),
        "no forge call: {:?}",
        fx.calls()
    );
    fx.assert_lock_released_once();
    fx.assert_no_pr();
}

#[test]
#[serial_test::serial]
fn plan_body_region_changed_with_receipt_proceeds() {
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    fx.edit("WORK_PLAN.md", &plan_with_region(STAMP_HEAD, REGION_HEAD, "Footer."));
    fx.receipt("acee8c26a3e6");

    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_PLAN.md\n");
    assert_eq!(
        receipt_lines(&fx.pr_body()),
        vec!["- **WORK_PLAN check**: written (render-hash acee8c26a3e6".to_string()]
    );
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn current_receipt_cannot_publish_a_changed_plan_region() {
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    let changed = plan_with_region(STAMP_HEAD, REGION_HEAD, "Footer.");
    fx.edit("WORK_PLAN.md", &changed);
    let hash = written_render_hash(&changed).unwrap();
    record_receipt(&fx.wt, "current", &hash).unwrap();

    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("without a `written`"), "{error}");
    assert_eq!(fx.commit_count(), 2, "no new commit");
    fx.assert_lock_released_once();
    fx.assert_no_pr();
}

#[test]
#[serial_test::serial]
fn a_region_step_3_spliced_is_rendered_with_its_stamp_free_render_hash() {
    // #17358: Step 3's splice records the `written` receipt itself, with a
    // hash derived from the plan body it wrote. What reaches the PR body is
    // that hash — the stamp-free one the #15220 gate recomputes from the
    // committed head region, never the hash of the stamped region a tick
    // used to publish.
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    let derived = splice_file(&fx.wt, &format!("{STAMP_HEAD}\n{REGION_HEAD}\n")).unwrap();

    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_PLAN.md\n");

    let gate_hash = |text: &str| {
        let mut digest = hex::encode(Sha256::digest(format!("{text}\n").as_bytes()));
        digest.truncate(12);
        digest
    };
    assert_eq!(derived, gate_hash(REGION_HEAD));
    assert_ne!(derived, gate_hash(&format!("{STAMP_HEAD}\n{REGION_HEAD}")));
    assert_eq!(
        written_render_hash(&git(&fx.wt, &["show", "HEAD:WORK_PLAN.md"])).unwrap(),
        derived,
        "the receipt still describes the committed head region"
    );
    assert_eq!(
        receipt_lines(&fx.pr_body()),
        vec![format!(
            "- **WORK_PLAN check**: written (render-hash {derived}"
        )]
    );
    let regex = regex::Regex::new(REVIEWER_GATE_RECEIPT).unwrap();
    let pr_body = fx.pr_body();
    let line = pr_body
        .lines()
        .find(|line| line.contains("**WORK_PLAN check**"))
        .unwrap();
    assert_eq!(regex.captures(line).unwrap().get(1).unwrap().as_str(), derived);
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn a_written_receipt_that_staging_invalidated_is_refused() {
    // #17358: the post-stage hook rewrites the plan after the splice hashed
    // it, so the receipt no longer describes the blob Step 5 would publish.
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    splice_file(&fx.wt, &format!("{STAMP_HEAD}\n{REGION_HEAD}\n")).unwrap();
    fx.hook("sed -i 's/$/ /' WORK_PLAN.md\necho WORK_PLAN.md");

    let (result, _) = run(&fx.env());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("claims render-hash"), "{error}");
    assert!(error.contains("#17358"), "{error}");
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn plan_body_region_untouched_without_receipt_proceeds() {
    // Case A: WORK_PLAN.md edited only outside the `guide:plan-body` markers.
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    fx.edit("WORK_PLAN.md", &plan_with_region(STAMP_BASE, REGION_BASE, "Footer updated."));

    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_PLAN.md\n");
    assert_eq!(
        receipt_lines(&fx.pr_body()),
        vec!["- **WORK_PLAN check**: NOT RUN (render-hash none".to_string()]
    );
    fx.assert_lock_released_once();

    // Case B: WORK_PLAN.md untouched; only WORK_LOG.md edited.
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    fx.edit("WORK_LOG.md", edited_work_log());

    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_LOG.md\n");
    assert_eq!(
        receipt_lines(&fx.pr_body()),
        vec!["- **WORK_PLAN check**: NOT RUN (render-hash none".to_string()]
    );
    fx.assert_lock_released_once();
}

#[test]
#[serial_test::serial]
fn stamp_only_edit_to_plan_body_region_is_refused_matching_15220() {
    // Without a receipt: refused.
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    fx.edit("WORK_PLAN.md", &plan_with_region(STAMP_HEAD, REGION_BASE, "Footer."));

    let (result, _) = run(&fx.env());
    let error = result
        .expect_err("stamp-only edit with no receipt must be refused per #15220")
        .to_string();
    assert!(error.contains("stamp-only"), "{error}");
    assert!(error.contains("update_work_plan()"), "{error}");
    assert_eq!(fx.tracked_changes(), "");
    assert_eq!(fx.commit_count(), 2);
    fx.assert_lock_released_once();
    fx.assert_no_pr();

    // Even with a receipt present: #15220 rejects stamp-only edits unconditionally
    // because update_work_plan() records 'current' and never writes one.
    let fx = Fixture::new();
    commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
    fx.edit("WORK_PLAN.md", &plan_with_region(STAMP_HEAD, REGION_BASE, "Footer."));
    fx.receipt("6c47a827e98f");

    let (result, _) = run(&fx.env());
    let error = result
        .expect_err("stamp-only edit even with a receipt must be refused per #15220")
        .to_string();
    assert!(error.contains("stamp-only"), "{error}");
    assert!(error.contains("update_work_plan()"), "{error}");
    assert_eq!(fx.tracked_changes(), "");
    assert_eq!(fx.commit_count(), 2);
    fx.assert_lock_released_once();
    fx.assert_no_pr();
}

#[test]
#[serial_test::serial]
fn malformed_plan_body_markers_without_receipt_are_refused() {
    for bad in [
        "# Work Plan\n\nNo markers left.\n",
        "# Work Plan\n\n<!-- guide:plan-body:start -->\n<!-- guide:plan-body:start -->\n<!-- guide:plan-body:end -->\n",
        "# Work Plan\n\n<!-- guide:plan-body:end -->\n<!-- guide:plan-body:start -->\n",
    ] {
        let fx = Fixture::new();
        commit_plan_in_fixture(&fx, &plan_with_region(STAMP_BASE, REGION_BASE, "Footer."));
        fx.edit("WORK_PLAN.md", bad);

        let (result, _) = run(&fx.env());
        let error = result
            .expect_err("malformed or stripped markers without a receipt must be refused")
            .to_string();
        assert!(error.contains("guide:plan-body"), "{error}");
        assert!(error.contains("update_work_plan()"), "{error}");
        assert_eq!(fx.tracked_changes(), "");
        assert_eq!(fx.commit_count(), 2);
        fx.assert_lock_released_once();
        fx.assert_no_pr();
    }
}

#[test]
#[serial_test::serial]
fn first_creation_of_work_plan_with_markers_without_receipt_proceeds() {
    let fx = Fixture::new();
    git(&fx.wt, &["rm", "-q", "WORK_PLAN.md"]);
    git(&fx.wt, &["commit", "-q", "-m", "remove work plan"]);
    fx.edit("WORK_PLAN.md", &plan_with_region(STAMP_HEAD, REGION_HEAD, "Footer."));

    let (result, _) = run(&fx.env());
    result.unwrap();
    assert_eq!(fx.committed_files(), "WORK_PLAN.md\n");
    fx.assert_lock_released_once();
}

#[test]
fn classify_plan_region_change_mirrors_15220_semantics() {
    let base_stamped = plan_with_region(STAMP_BASE, REGION_BASE, "Footer.");
    let base_trailing_blank = format!(
        "# Work Plan\n\n<!-- guide:plan-body:start -->\n{STAMP_BASE}\n{REGION_BASE}\n\n\
         <!-- guide:plan-body:end -->\n\nFooter.\n"
    );
    let base_unstamped = format!(
        "# Work Plan\n\n<!-- guide:plan-body:start -->\n{REGION_BASE}\n\
         <!-- guide:plan-body:end -->\n\nFooter.\n"
    );
    let head_stamp_only = plan_with_region(STAMP_HEAD, REGION_BASE, "Footer.");
    let head_body_changed = plan_with_region(STAMP_BASE, REGION_HEAD, "Footer.");
    let head_non_stamp_line1 = format!(
        "# Work Plan\n\n<!-- guide:plan-body:start -->\n_Not a stamp_\n{REGION_BASE}\n\
         <!-- guide:plan-body:end -->\n\nFooter.\n"
    );

    assert_eq!(
        classify_plan_region_change(Some(&base_stamped), Some(&base_trailing_blank)),
        PlanRegionChange::Unchanged,
        "trailing blank lines inside the region normalize like bash $()"
    );
    assert_eq!(
        classify_plan_region_change(Some(&base_stamped), Some(&head_stamp_only)),
        PlanRegionChange::StampOnly
    );
    assert_eq!(
        classify_plan_region_change(Some(&base_unstamped), Some(&head_stamp_only)),
        PlanRegionChange::StampOnly,
        "adding only the generated-at stamp without changing the body is a stamp-only edit"
    );
    assert_eq!(
        classify_plan_region_change(Some(&base_stamped), Some(&head_body_changed)),
        PlanRegionChange::BodyChanged
    );
    assert_eq!(
        classify_plan_region_change(Some(&base_stamped), Some(&head_non_stamp_line1)),
        PlanRegionChange::BodyChanged,
        "a non-matching line 1 is body content, never stripped as a stamp"
    );
    assert_eq!(
        extract_plan_region(
            "inline <!-- guide:plan-body:start --> and <!-- guide:plan-body:end -->\n"
        ),
        PlanRegion::Absent,
        "markers must appear alone on their own lines, matching #15220 awk ^...$"
    );
}
