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
//! - **Workflows**: compare complete blobs at the merge base and pinned head. An identical YAML
//!   event stream proves the executable definition survived a presentation-only edit. Other changes can trigger
//!   external actions with lasting effects, including a publisher behind a script or reusable job.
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

use anyhow::Result;
use serde_saphyr::granit_parser::Event;

use crate::forge_pr_diff::{self, FileEntry, ListError, RepoError};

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

fn is_label_registry(path: &str) -> bool {
    path == "defaults/labels.json" || path.ends_with("/defaults/labels.json")
}

/// Count the `retired` records at head that are not byte-for-byte present at the merge base
/// (`None`: the file is new, so every record counts). A missing `retired` key is empty.
fn new_retirements(base: Option<&str>, head: &str) -> Result<usize, String> {
    fn records(text: &str, side: &str) -> Result<Vec<serde_json::Value>, String> {
        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|_| format!("unparseable registry {side}"))?;
        match v.get("retired") {
            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::Array(a)) => Ok(a.clone()),
            Some(_) => Err(format!("`retired` is not a list {side}")),
        }
    }
    let old = match base {
        Some(text) => records(text, "at merge base")?,
        None => Vec::new(),
    };
    let new = records(head, "at head")?;
    Ok(new.iter().filter(|r| !old.contains(r)).count())
}

fn is_workflow(path: &str) -> bool {
    path.contains(".github/workflows/")
}

/// Keep node types, notation, tags, and anchor bindings when comparing workflow events.
fn same_workflow_event(left: &Event<'_>, right: &Event<'_>) -> bool {
    use Event::*;

    if left.anchor_id() != right.anchor_id() || left.tag() != right.tag() {
        return false;
    }
    match (left, right) {
        (StreamStart { .. }, StreamStart { .. })
        | (StreamEnd { .. }, StreamEnd { .. })
        | (DocumentEnd { .. }, DocumentEnd { .. })
        | (SequenceEnd { .. }, SequenceEnd { .. })
        | (MappingEnd { .. }, MappingEnd { .. }) => true,
        (
            DocumentStart {
                explicit, version, ..
            },
            DocumentStart {
                explicit: other_explicit,
                version: other_version,
                ..
            },
        ) => explicit == other_explicit && version == other_version,
        (Alias { anchor_id: a, .. }, Alias { anchor_id: b, .. }) => a == b,
        (
            Scalar { value, style, .. },
            Scalar {
                value: other_value,
                style: other_style,
                ..
            },
        ) => value == other_value && style.kind() == other_style.kind(),
        (SequenceStart { style: a, .. }, SequenceStart { style: b, .. })
        | (MappingStart { style: a, .. }, MappingStart { style: b, .. }) => a == b,
        // A new or unexpected event cannot establish equivalence.
        _ => false,
    }
}

/// Compare the parsed definitions rather than looking for names of publishers.
/// A comment in a `run: |` block is part of the shell scalar and remains in the comparison.
fn same_workflow(base: &str, head: &str) -> Result<bool, String> {
    use serde_saphyr::granit_parser::{Options, Parser};
    let mut options = Options::default();
    options.set_emit_comments(false);
    let mut old = Parser::new_from_str_with_options(base, options.clone());
    let mut new = Parser::new_from_str_with_options(head, options);
    loop {
        let left = old
            .next()
            .transpose()
            .map_err(|_| "unparseable workflow at merge base")?;
        let right = new
            .next()
            .transpose()
            .map_err(|_| "unparseable workflow at head")?;
        match (left, right) {
            (Some((a, _)), Some((b, _))) if same_workflow_event(&a, &b) => {}
            (None, None) => return Ok(true),
            _ => return Ok(false),
        }
    }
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
pub(crate) fn decide_files<B, R>(
    entries: &[FileEntry],
    only: &[String],
    mut read_base: B,
    mut read_head: R,
) -> Verdict
where
    B: FnMut(&str) -> Result<String, String>,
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
                Some(true) if is_label_registry(&e.filename) => {
                    // A purely additive patch can still add a retirement record, and applying
                    // one relabels live issues and PRs, which a revert does not restore.
                    let base = if e.status == "modified" && prev.is_none() {
                        match read_base(&e.filename) {
                            Ok(text) => Some(text),
                            Err(why) => {
                                return Verdict::Unreadable(format!(
                                    "{} at merge base: {why}",
                                    e.filename
                                ))
                            }
                        }
                    } else {
                        None
                    };
                    let head = match read_head(&e.filename) {
                        Ok(text) => text,
                        Err(why) => {
                            return Verdict::Unreadable(format!("{} at head: {why}", e.filename))
                        }
                    };
                    match new_retirements(base.as_deref(), &head) {
                        Ok(0) => safe.push((e.filename.clone(), Proof::Additive)),
                        Ok(n) => unproven.push(format!(
                            "{}: adds or changes {n} retirement record(s); applying them relabels live forge state, which a revert does not restore",
                            e.filename
                        )),
                        Err(why) => return Verdict::Unreadable(format!("{}: {why}", e.filename)),
                    }
                }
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
            if e.status == "modified" && prev.is_none() {
                let base = match read_base(&e.filename) {
                    Ok(text) => text,
                    Err(why) => {
                        return Verdict::Unreadable(format!("{} at merge base: {why}", e.filename))
                    }
                };
                let head = match read_head(&e.filename) {
                    Ok(text) => text,
                    Err(why) => {
                        return Verdict::Unreadable(format!("{} at head: {why}", e.filename))
                    }
                };
                match same_workflow(&base, &head) {
                    Ok(true) => {
                        safe.push((e.filename.clone(), Proof::Revertible));
                        continue;
                    }
                    Ok(false) => {}
                    Err(why) => return Verdict::Unreadable(format!("{}: {why}", e.filename)),
                }
            }
            unproven.push(format!(
                "{}: workflow execution may change; reversal of its external effects is unproven",
                e.filename
            ));
            continue;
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

fn pr_refs(gh: &Path, repo: &str, pr: u32) -> Result<(String, String), String> {
    let body = crate::verdict_equivalence::gh_api_checked(
        OP,
        gh,
        None,
        &format!("repos/{repo}/pulls/{pr}"),
    )?;
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    let sha = |pointer| {
        v.pointer(pointer)
            .and_then(|v| v.as_str())
            .filter(|s| is_sha(s))
            .map(str::to_owned)
            .ok_or_else(|| format!("missing PR {pointer}"))
    };
    Ok((sha("/head/sha")?, sha("/base/sha")?))
}

fn run(gh: &Path, repo: &str, args: &Args) -> Verdict {
    let pr = args.pr;
    let (head, base) = match pr_refs(gh, repo, pr) {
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
    let mut merge_base = None;
    let verdict = decide_files(
        &entries,
        &args.files,
        |f| {
            let sha = merge_base
                .get_or_insert_with(|| forge_pr_diff::merge_base(OP, gh, repo, &base, &head));
            forge_pr_diff::read_at(OP, gh, repo, f, sha.as_ref().map_err(Clone::clone)?)
        },
        |f| forge_pr_diff::read_at(OP, gh, repo, f, &head),
    );
    match pr_refs(gh, repo, pr) {
        Ok((h, b)) if h == head && b == base => verdict,
        Ok(_) => Verdict::Unreadable("the PR head or base moved while reading".into()),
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
            decide_files(&list, &[], no_read, no_read),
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
        assert!(matches!(decide_files(&ok, &[], no_read, read), Verdict::Safe(_)));
        let drop = |_: &str| Ok("DROP TABLE t;".to_string());
        assert!(matches!(decide_files(&ok, &[], no_read, drop), Verdict::Unproven(_)));
        let edited = entries(serde_json::json!([
            {"filename": "db/migrations/0001.sql", "status": "modified", "patch": "@@\n-x\n+y\n"}
        ]));
        assert!(matches!(decide_files(&edited, &[], no_read, no_read), Verdict::Unproven(_)));
    }

    #[test]
    fn label_schema_removals_are_unproven() {
        let added = entries(serde_json::json!([
            {"filename": ".github/labels.yml", "status": "modified", "patch": "@@\n+- name: loom:new\n"}
        ]));
        assert!(matches!(decide_files(&added, &[], no_read, no_read), Verdict::Safe(_)));
        let renamed = entries(serde_json::json!([
            {"filename": ".github/labels.yml", "status": "modified",
             "patch": "@@\n-- name: loom:old\n+- name: loom:new\n"}
        ]));
        assert!(matches!(decide_files(&renamed, &[], no_read, no_read), Verdict::Unproven(_)));
    }

    #[test]
    fn publishing_workflows_are_unproven() {
        let list = entries(serde_json::json!([
            {"filename": ".github/workflows/ci.yml", "status": "modified", "patch": "@@\n+x\n"}
        ]));
        let script = "jobs:\n  a:\n    steps:\n      - run: |\n          echo 1\n";
        assert!(!same_workflow(script, &script.replace("echo 1", "echo 2")).unwrap());
        let publisher = include_str!("../../.github/workflows/version-bump-on-merge.yml");
        let plain = |_: &str| Ok("on: push\njobs: {}\n".into());
        for head in [
            publisher,
            "jobs: {release: {uses: org/publisher/.github/workflows/run.yml@v1}}",
            "jobs: {ci: {steps: [{run: ./check.sh}]}}",
        ] {
            let changed = |_: &str| Ok(head.to_string());
            assert!(matches!(decide_files(&list, &[], plain, changed), Verdict::Unproven(_)));
        }
        let comment = |_: &str| Ok("on: push  # updated instructions\njobs: {}\n".into());
        assert!(matches!(decide_files(&list, &[], plain, comment), Verdict::Safe(_)));
        assert!(matches!(decide_files(&list, &[], plain, no_read), Verdict::Unreadable(_)));
        assert!(matches!(decide_files(&list, &[], no_read, plain), Verdict::Unreadable(_)));
    }

    #[test]
    fn workflow_comparison_preserves_yaml_node_properties() {
        let workflow = "on: [push]\nenv: {A: &a first, B: &b second, PICK: *a, FLAG: true}\n";
        assert!(same_workflow(workflow, &format!("# comment\n{workflow}")).unwrap());
        for changed in [
            workflow.replace("PICK: *a", "PICK: *b"),
            workflow.replace("FLAG: true", "FLAG: 'true'"),
            workflow.replace("FLAG: true", "FLAG: !!str true"),
        ] {
            assert!(!same_workflow(workflow, &changed).unwrap(), "{changed}");
        }
    }

    #[test]
    fn retirement_records_are_unproven_but_new_active_labels_are_safe() {
        let list = entries(serde_json::json!([
            {"filename": "defaults/labels.json", "status": "modified", "patch": "@@\n+x\n"}
        ]));
        let base =
            |_: &str| Ok(r#"{"labels":[],"retired":[{"name":"a","owned":true}]}"#.to_string());
        let retire = |_: &str| {
            Ok(
                r#"{"labels":[],"retired":[{"name":"a","owned":true},{"name":"b","owned":true}]}"#
                    .to_string(),
            )
        };
        let new_label = |_: &str| {
            Ok(r#"{"labels":[{"name":"loom:new"}],"retired":[{"name":"a","owned":true}]}"#
                .to_string())
        };
        let edited =
            |_: &str| Ok(r#"{"labels":[],"retired":[{"name":"a","owned":false}]}"#.to_string());
        assert!(matches!(decide_files(&list, &[], base, retire), Verdict::Unproven(_)));
        assert!(matches!(decide_files(&list, &[], base, edited), Verdict::Unproven(_)));
        assert!(matches!(decide_files(&list, &[], base, new_label), Verdict::Safe(_)));
        let broken = |_: &str| Ok("{".to_string());
        assert!(matches!(decide_files(&list, &[], base, broken), Verdict::Unreadable(_)));
        let added = entries(serde_json::json!([
            {"filename": "defaults/labels.json", "status": "added", "patch": "@@\n+x\n"}
        ]));
        assert!(matches!(decide_files(&added, &[], no_read, retire), Verdict::Unproven(_)));
    }

    #[test]
    fn named_files_restrict_the_scope() {
        let list = entries(serde_json::json!([
            {"filename": "package.json", "status": "modified", "patch": "@@\n-a\n+b\n"},
            {"filename": ".github/labels.yml", "status": "modified", "patch": "@@\n-x\n"}
        ]));
        assert_eq!(
            decide_files(&list, &["package.json".into()], no_read, no_read),
            Verdict::Safe(vec![("package.json".into(), Proof::Revertible)])
        );
        assert!(matches!(decide_files(&list, &[], no_read, no_read), Verdict::Unproven(_)));
        assert!(matches!(
            decide_files(&list, &["nope.txt".into()], no_read, no_read),
            Verdict::Unreadable(_)
        ));
    }
}
