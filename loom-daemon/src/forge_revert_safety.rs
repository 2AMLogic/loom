//! `loom-daemon forge revert-safety <pr>` (#16712) — can PR `<pr>` be undone by a revert?
//!
//! # Why
//!
//! Operator ruling 2026-12-03 (#16708): a critical-file or kept-set change no longer waits for
//! the operator when it is **additive or cleanly revertible**, because its safeguard after the
//! merge is an automatic revert on red main CI (#16710). That safeguard only works when a revert
//! actually undoes the change. This verb establishes that mechanically, per changed file; a file
//! it cannot clear keeps the PR waiting for rework or evidence (never the operator, unless the
//! grant check also found a widening).
//!
//! # The rules, per changed file (or per `FILE` named on the command line)
//!
//! - **Migrations** (`migrations/`, `*_migration.py`): only newly added `.sql` files of
//!   additive statements, decided by the same function as `forge additive-migrations` (#13102).
//!   An applied schema change is state outside the repo; a revert does not roll it back.
//! - **The label schema** (`.github/labels.yml`, `defaults/labels.json`, `*labels_migrate*`):
//!   additive only (a new file, or a patch that removes no line). Removing or renaming a live
//!   label relabels the forge, which a revert does not restore.
//! - **Workflows** (`.github/workflows/`): not a publishing workflow at the head (or, for a
//!   removed file, in its removed lines). A release, a package publish, a deploy or a protected
//!   `environment:` leaves an artifact or a deployment a revert cannot withdraw.
//! - **Anything else** is revertible: `git revert -m 1` restores the file, and nothing in it
//!   runs one-way on merge. A file added, or a patch that removes no line, is reported as
//!   `additive`; any other status as `revertible`.
//!
//! What this cannot see — a persisted lease/checkpoint/registry format the previous release
//! cannot read — stays with the Judges' review (the kept set's "irreversible migration" entry).
//!
//! # Exit codes (a caller treats anything but 0 as "reversal not established")
//!
//! - `0`, `REVERT_SAFETY=1` and one `REVERT_SAFETY_FILE=<file> additive|revertible` per file.
//! - `1`, `REVERT_SAFETY=0` and one `REVERT_SAFETY_UNPROVEN=<file>: <why>` per file it cannot clear.
//! - `3`, `REVERT_SAFETY=unknown` and `REVERT_SAFETY_UNPROVEN=<why>`: the evidence could not be
//!   read (a forge error, a truncated list, a missing patch, a head that moved).

use std::path::Path;
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;

use crate::forge_pr_diff::{self, FileEntry, ListError, PrHeadReader, RepoError};

/// The `forge_call_stats` operation label of this verb's forge reads.
const OP: &str = "forge.revert_safety";

/// Exit status for "the evidence could not be read".
pub const EX_UNREADABLE: i32 = 3;

/// How a file's reversal was established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    /// New content only.
    Additive,
    /// A revert restores it and nothing in it runs one-way on merge.
    Revertible,
}

impl Proof {
    fn name(self) -> &'static str {
        match self {
            Self::Additive => "additive",
            Self::Revertible => "revertible",
        }
    }
}

/// The verb's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every file in scope is additive or revertible.
    Safe(Vec<(String, Proof)>),
    /// Files whose reversal is not established: `<file>: <why>`.
    Unproven(Vec<String>),
    /// The evidence could not be read.
    Unreadable(String),
}

fn is_migration(path: &str) -> bool {
    path.contains("migrations/") || path.ends_with("_migration.py")
}

fn is_label_schema(path: &str) -> bool {
    path == ".github/labels.yml"
        || path.ends_with("/.github/labels.yml")
        || path == "defaults/labels.json"
        || path.ends_with("/defaults/labels.json")
        || path.contains("labels_migrate")
}

fn is_workflow(path: &str) -> bool {
    path.contains(".github/workflows/")
}

/// Lines that make a workflow publish or deploy.
fn publish_patterns() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        [
            r"^\s*release:",
            r"^\s*registry_package:",
            r"^\s*environment:",
            r"types:.*\b(?:released|published)\b",
            r"\b(?:npm|cargo|pnpm|yarn)\s+publish\b",
            r"\bgh\s+release\b",
            r"\bwrangler\s+(?:deploy|publish|pages\s+deploy)\b",
            r"\bdocker\s+push\b",
            r"\btwine\s+upload\b",
            r"pypa/gh-action-pypi-publish|softprops/action-gh-release|docker/build-push-action",
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    })
}

fn publishing_line(text: &str) -> Option<String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .find(|l| publish_patterns().iter().any(|re| re.is_match(l)))
        .map(|l| l.trim().chars().take(100).collect())
}

/// Additive: a new file, or a patch that removes no line.
fn additive(e: &FileEntry) -> Option<bool> {
    if e.status == "added" && e.previous_filename.is_none() {
        return Some(true);
    }
    e.patch
        .as_deref()
        .map(|p| !p.lines().any(|l| l.starts_with('-')))
}

/// Decide over the file list. `only` restricts the decision to the named files (matched on
/// `filename` or `previous_filename`); empty means every changed file. `read_head` returns a
/// file's text at the PR head.
pub(crate) fn decide_files<R>(entries: &[FileEntry], only: &[String], mut read_head: R) -> Verdict
where
    R: FnMut(&str) -> Result<String, String>,
{
    let in_scope = |e: &FileEntry| {
        only.is_empty()
            || only
                .iter()
                .any(|f| *f == e.filename || e.previous_filename.as_deref() == Some(f.as_str()))
    };
    for f in only {
        if !entries
            .iter()
            .any(|e| e.filename == *f || e.previous_filename.as_deref() == Some(f.as_str()))
        {
            return Verdict::Unreadable(format!("{f} is not a changed file of this PR"));
        }
    }
    let mut safe = Vec::new();
    let mut unproven = Vec::new();
    let mut migrations_checked = false;
    for e in entries.iter().filter(|e| in_scope(e)) {
        let prev = e.previous_filename.as_deref();
        let any = |pred: fn(&str) -> bool| pred(&e.filename) || prev.is_some_and(pred);
        if any(is_migration) {
            if !migrations_checked {
                migrations_checked = true;
                if let Err(why) =
                    crate::forge_additive_migrations::decide_entries(entries, &mut read_head)
                {
                    unproven.push(format!("migrations: {why}"));
                }
            }
            if unproven.iter().all(|u| !u.starts_with("migrations:")) {
                safe.push((e.filename.clone(), Proof::Additive));
            }
            continue;
        }
        if any(is_label_schema) {
            match additive(e) {
                Some(true) => safe.push((e.filename.clone(), Proof::Additive)),
                Some(false) => unproven.push(format!(
                    "{}: removes or renames label-schema lines; a revert does not restore relabelled forge state",
                    e.filename
                )),
                None => return Verdict::Unreadable(format!("{}: no patch", e.filename)),
            }
            continue;
        }
        if any(is_workflow) {
            let text = if e.status == "removed" {
                match e.patch.as_deref() {
                    Some(p) => p
                        .lines()
                        .filter_map(|l| l.strip_prefix('-'))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    None => return Verdict::Unreadable(format!("{}: no patch", e.filename)),
                }
            } else {
                match read_head(&e.filename) {
                    Ok(t) => t,
                    Err(why) => {
                        return Verdict::Unreadable(format!("{} at the head: {why}", e.filename))
                    }
                }
            };
            if let Some(line) = publishing_line(&text) {
                unproven.push(format!(
                    "{}: a publishing or deploying workflow (`{line}`); a revert cannot withdraw what it published",
                    e.filename
                ));
                continue;
            }
        }
        let proof = if additive(e) == Some(true) {
            Proof::Additive
        } else {
            Proof::Revertible
        };
        safe.push((e.filename.clone(), proof));
    }
    if unproven.is_empty() {
        Verdict::Safe(safe)
    } else {
        Verdict::Unproven(unproven)
    }
}

/// Parsed `forge revert-safety` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// Pull request number.
    pub pr: u32,
    /// `OWNER/REPO`; `None` resolves it from the cwd.
    pub repo: Option<String>,
    /// The head SHA the caller judged; a PR whose head differs is unreadable (moved).
    pub head: Option<String>,
    /// Restrict the decision to these changed files (empty: every changed file).
    pub files: Vec<String>,
}

fn is_sha(s: &str) -> bool {
    s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn head_sha(gh: &Path, repo: &str, pr: u32) -> Result<String, String> {
    let body = crate::verdict_equivalence::gh_api_checked(
        OP,
        gh,
        None,
        &format!("repos/{repo}/pulls/{pr}"),
    )?;
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    v.pointer("/head/sha")
        .and_then(|s| s.as_str())
        .filter(|s| is_sha(s))
        .map(str::to_string)
        .ok_or_else(|| "PR head sha missing".into())
}

fn run(gh: &Path, repo: &str, args: &Args) -> Verdict {
    let pr = args.pr;
    let head = match head_sha(gh, repo, pr) {
        Ok(h) => h,
        Err(why) => return Verdict::Unreadable(format!("could not read the PR: {why}")),
    };
    if let Some(want) = &args.head {
        if !head.starts_with(want.as_str()) && !want.starts_with(&head) {
            return Verdict::Unreadable(format!("the PR head moved: {head} != {want}"));
        }
    }
    let entries = match forge_pr_diff::list_files(|page| {
        forge_pr_diff::gh_fetch_page(OP, gh, repo, pr, page)
    }) {
        Ok(e) => e,
        Err(ListError::Fetch(why)) => {
            return Verdict::Unreadable(format!("could not read the file list: {why}"))
        }
        Err(ListError::Truncated) => {
            return Verdict::Unreadable("the PR's file list may be truncated".into())
        }
    };
    let mut reader = PrHeadReader::new(OP, gh, repo, pr);
    let verdict = decide_files(&entries, &args.files, |f| reader.read(f));
    match head_sha(gh, repo, pr) {
        Ok(now) if now == head => verdict,
        Ok(now) => Verdict::Unreadable(format!("the PR head moved while reading: {now}")),
        Err(why) => Verdict::Unreadable(format!("could not re-read the PR head: {why}")),
    }
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

/// Handle `loom-daemon forge revert-safety <pr> [--head SHA] [--repo OWNER/REPO] [FILE...]`.
/// Never returns: exits 0 / 1 / [`EX_UNREADABLE`] as documented on the module.
pub fn handle(args: &Args) -> Result<()> {
    let verdict = match forge_pr_diff::resolve_gh_repo(args.repo.as_deref()) {
        Err(RepoError::Invalid) => Verdict::Unreadable("--repo is not a plain OWNER/REPO".into()),
        Err(RepoError::Unresolved(why)) => Verdict::Unreadable(why),
        Ok(_) if args.head.as_deref().is_some_and(|h| !is_sha(h)) => {
            Verdict::Unreadable("--head is not a commit SHA".into())
        }
        Ok((gh, repo)) => run(Path::new(&gh), &repo, args),
    };
    match verdict {
        Verdict::Safe(files) => {
            println!("REVERT_SAFETY=1");
            for (f, proof) in files {
                println!("REVERT_SAFETY_FILE={} {}", one_line(&f), proof.name());
            }
            std::process::exit(0);
        }
        Verdict::Unproven(lines) => {
            println!("REVERT_SAFETY=0");
            for l in lines {
                println!("REVERT_SAFETY_UNPROVEN={}", one_line(&l));
            }
            std::process::exit(1);
        }
        Verdict::Unreadable(why) => {
            println!("REVERT_SAFETY=unknown");
            println!("REVERT_SAFETY_UNPROVEN={}", one_line(&why));
            std::process::exit(EX_UNREADABLE);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn entries(json: serde_json::Value) -> Vec<FileEntry> {
        serde_json::from_value(json).unwrap()
    }

    fn no_read(_: &str) -> Result<String, String> {
        Err("unexpected read".into())
    }

    #[test]
    fn ordinary_and_additive_changes_are_safe() {
        let list = entries(serde_json::json!([
            {"filename": "defaults/hooks/guard-x.sh", "status": "modified", "patch": "@@\n-a\n+b\n"},
            {"filename": "loom-daemon/src/new.rs", "status": "added", "patch": "@@\n+x\n"},
            {"filename": "Cargo.toml", "status": "modified", "patch": "@@\n+[[bin]]\n"},
            {"filename": "old.sh", "status": "removed", "patch": "@@\n-x\n"}
        ]));
        assert_eq!(
            decide_files(&list, &[], no_read),
            Verdict::Safe(vec![
                ("defaults/hooks/guard-x.sh".into(), Proof::Revertible),
                ("loom-daemon/src/new.rs".into(), Proof::Additive),
                ("Cargo.toml".into(), Proof::Additive),
                ("old.sh".into(), Proof::Revertible),
            ])
        );
    }

    #[test]
    fn migrations_must_be_additive_sql() {
        let ok = entries(serde_json::json!([
            {"filename": "db/migrations/0002.sql", "status": "added", "patch": "@@\n+x\n"}
        ]));
        let read = |_: &str| Ok("CREATE TABLE IF NOT EXISTS t (a int);".to_string());
        assert!(matches!(decide_files(&ok, &[], read), Verdict::Safe(_)));
        let drop = |_: &str| Ok("DROP TABLE t;".to_string());
        assert!(matches!(decide_files(&ok, &[], drop), Verdict::Unproven(_)));
        let edited = entries(serde_json::json!([
            {"filename": "db/migrations/0001.sql", "status": "modified", "patch": "@@\n-x\n+y\n"}
        ]));
        assert!(matches!(decide_files(&edited, &[], no_read), Verdict::Unproven(_)));
    }

    #[test]
    fn label_schema_removals_are_unproven() {
        let added = entries(serde_json::json!([
            {"filename": ".github/labels.yml", "status": "modified", "patch": "@@\n+- name: loom:new\n"}
        ]));
        assert!(matches!(decide_files(&added, &[], no_read), Verdict::Safe(_)));
        let renamed = entries(serde_json::json!([
            {"filename": ".github/labels.yml", "status": "modified",
             "patch": "@@\n-- name: loom:old\n+- name: loom:new\n"}
        ]));
        assert!(matches!(decide_files(&renamed, &[], no_read), Verdict::Unproven(_)));
    }

    #[test]
    fn publishing_workflows_are_unproven() {
        let list = entries(serde_json::json!([
            {"filename": ".github/workflows/ci.yml", "status": "modified", "patch": "@@\n+x\n"}
        ]));
        let ci = |_: &str| Ok("on: push\njobs: {t: {steps: [{run: cargo test}]}}\n".to_string());
        assert!(matches!(decide_files(&list, &[], ci), Verdict::Safe(_)));
        for text in [
            "on:\n  release:\n    types: [published]\n",
            "jobs:\n  d:\n    environment: production\n",
            "jobs: {p: {steps: [{run: npm publish}]}}\n",
            "jobs: {p: {steps: [{run: npx wrangler deploy}]}}\n",
        ] {
            let read = |_: &str| Ok(text.to_string());
            assert!(matches!(decide_files(&list, &[], read), Verdict::Unproven(_)), "{text}");
        }
        // A comment naming a publish step does not publish.
        let comment = |_: &str| Ok("# no npm publish here\non: push\njobs: {}\n".to_string());
        assert!(matches!(decide_files(&list, &[], comment), Verdict::Safe(_)));
        // Unreadable head content defers.
        let fail = |_: &str| Err("HTTP 404".to_string());
        assert!(matches!(decide_files(&list, &[], fail), Verdict::Unreadable(_)));
    }

    #[test]
    fn named_files_restrict_the_scope() {
        let list = entries(serde_json::json!([
            {"filename": "package.json", "status": "modified", "patch": "@@\n-a\n+b\n"},
            {"filename": ".github/labels.yml", "status": "modified", "patch": "@@\n-x\n"}
        ]));
        assert_eq!(
            decide_files(&list, &["package.json".into()], no_read),
            Verdict::Safe(vec![("package.json".into(), Proof::Revertible)])
        );
        assert!(matches!(decide_files(&list, &[], no_read), Verdict::Unproven(_)));
        assert!(matches!(
            decide_files(&list, &["nope.txt".into()], no_read),
            Verdict::Unreadable(_)
        ));
    }
}
