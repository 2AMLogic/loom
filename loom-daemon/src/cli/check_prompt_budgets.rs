//! `loom-daemon check-prompt-budgets` — a CI cap on the total size of the
//! prompts and skills Loom ships (#17715).
//!
//! Loom builds itself, so each incident tends to add prompt text and nothing
//! made any come out. This caps three directory totals (never single files).
//! The numbers live in [`BUDGET_FILE`]; raising one takes a new reason there.
//!
//! The budgets start with no headroom, so two PRs can each pass and still
//! exceed a limit once both merge. That turns `main` red until someone removes
//! text or raises the number. Each budget is one line, so two PRs that both
//! raise it usually conflict instead of merging silently.
//!
//! Exit codes: `0` = every directory is within its budget; `1` = one is over,
//! or could not be measured, or the budget file is unreadable or invalid.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

const BUDGET_FILE: &str = ".github/prompt-budgets.json";

/// The budget file must name exactly these, so that dropping an entry cannot
/// silently stop a directory being measured.
const BUDGETED_DIRS: [&str; 3] = [
    "defaults/roles/minimal",
    "defaults/.claude/commands",
    "defaults/.agents/skills",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    max_bytes: u64,
    #[serde(default)]
    reason: String,
}

#[derive(clap::Args)]
pub(crate) struct CheckPromptBudgetsArgs {
    /// Repository root to check. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    repo_root: Option<PathBuf>,
}

impl CheckPromptBudgetsArgs {
    pub(crate) fn run(self) -> Result<()> {
        let root = self.repo_root.unwrap_or_else(|| PathBuf::from("."));
        let failures = check(&root)?;
        if failures.is_empty() {
            println!("check-prompt-budgets: OK");
            return Ok(());
        }
        for failure in &failures {
            eprintln!("check-prompt-budgets: FAIL - {failure}");
        }
        std::process::exit(1);
    }
}

/// Print each directory's size and return one message per failure.
fn check(root: &Path) -> Result<Vec<String>> {
    let path = root.join(BUDGET_FILE);
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let budgets: BTreeMap<String, Budget> =
        serde_json::from_str(&text).with_context(|| format!("invalid {BUDGET_FILE}"))?;

    let mut failures: Vec<String> = budgets
        .keys()
        .filter(|dir| !BUDGETED_DIRS.contains(&dir.as_str()))
        .map(|dir| format!("{dir}: {BUDGET_FILE} names a directory this check does not budget"))
        .collect();

    for dir in BUDGETED_DIRS {
        let Some(budget) = budgets.get(dir) else {
            failures.push(format!("{dir}: has no entry in {BUDGET_FILE}"));
            continue;
        };
        if budget.reason.trim().is_empty() {
            failures.push(format!("{dir}: its `reason` in {BUDGET_FILE} is missing or empty"));
        }
        let limit = budget.max_bytes;
        match measure(&root.join(dir)) {
            Err(e) => failures.push(format!("{dir}: cannot be measured: {e}")),
            Ok((0, _)) => failures.push(format!("{dir}: measured zero files")),
            Ok((_, size)) if size > limit => failures.push(format!(
                "{dir}: {size} bytes, over its limit of {limit} bytes. Remove text, or raise \
                 `max_bytes` in {BUDGET_FILE} and replace its `reason` to say why."
            )),
            Ok((files, size)) => println!("{dir}: {size} of {limit} bytes in {files} files"),
        }
    }
    Ok(failures)
}

/// `(files, bytes)` under `dir`. Symlinks are not followed: like a git blob,
/// one counts as the length of its target path.
fn measure(dir: &Path) -> io::Result<(u64, u64)> {
    let (mut files, mut bytes) = (0, 0);
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            let (f, b) = measure(&entry.path())?;
            files += f;
            bytes += b;
        } else {
            files += 1;
            bytes += meta.len();
        }
    }
    Ok((files, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repo whose three directories each hold 10 bytes, split across a
    /// nested file, with a budget of exactly 10.
    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for dir in BUDGETED_DIRS {
            let nested = tmp.path().join(dir).join("nested");
            fs::create_dir_all(&nested).unwrap();
            fs::write(tmp.path().join(dir).join("a.md"), "1234").unwrap();
            fs::write(nested.join("b.md"), "123456").unwrap();
        }
        write_budgets(tmp.path(), &BUDGETED_DIRS.map(|dir| (dir, r#""why""#)));
        tmp
    }

    fn write_budgets(root: &Path, entries: &[(&str, &str)]) {
        let body: Vec<String> = entries
            .iter()
            .map(|(dir, reason)| format!(r#""{dir}": {{"max_bytes": 10, "reason": {reason}}}"#))
            .collect();
        fs::create_dir_all(root.join(".github")).unwrap();
        fs::write(root.join(BUDGET_FILE), format!("{{{}}}", body.join(",\n"))).unwrap();
    }

    fn only_failure(root: &Path) -> String {
        let failures = check(root).unwrap();
        assert_eq!(failures.len(), 1, "{failures:?}");
        failures[0].clone()
    }

    #[test]
    fn exactly_at_the_limit_passes() {
        assert_eq!(check(repo().path()).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn one_byte_over_fails_and_says_what_to_do() {
        for dir in BUDGETED_DIRS {
            let tmp = repo();
            fs::write(tmp.path().join(dir).join("nested/c.md"), "1").unwrap();
            assert_eq!(
                only_failure(tmp.path()),
                format!(
                    "{dir}: 11 bytes, over its limit of 10 bytes. Remove text, or raise \
                     `max_bytes` in {BUDGET_FILE} and replace its `reason` to say why."
                )
            );
        }
    }

    #[test]
    fn missing_or_empty_reason_fails() {
        for reason in [r#""""#, r#""  ""#] {
            let tmp = repo();
            let mut entries = BUDGETED_DIRS.map(|dir| (dir, r#""why""#));
            entries[1].1 = reason;
            write_budgets(tmp.path(), &entries);
            assert!(only_failure(tmp.path()).contains("missing or empty"));
        }

        let tmp = repo();
        let text = fs::read_to_string(tmp.path().join(BUDGET_FILE)).unwrap();
        let text = text.replacen(r#", "reason": "why""#, "", 1);
        fs::write(tmp.path().join(BUDGET_FILE), text).unwrap();
        assert!(only_failure(tmp.path()).contains("missing or empty"));
    }

    #[test]
    fn missing_directory_fails() {
        let tmp = repo();
        fs::remove_dir_all(tmp.path().join(BUDGETED_DIRS[0])).unwrap();
        assert!(only_failure(tmp.path()).contains("cannot be measured"));
    }

    #[test]
    fn directory_with_no_files_fails() {
        let tmp = repo();
        let dir = tmp.path().join(BUDGETED_DIRS[2]);
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(dir.join("empty")).unwrap();
        assert!(only_failure(tmp.path()).contains("measured zero files"));
    }

    #[test]
    fn entries_must_be_exactly_the_budgeted_directories() {
        let tmp = repo();
        write_budgets(
            tmp.path(),
            &[
                (BUDGETED_DIRS[0], r#""why""#),
                (BUDGETED_DIRS[1], r#""why""#),
            ],
        );
        assert!(only_failure(tmp.path()).contains("has no entry"));

        let mut entries = BUDGETED_DIRS.map(|dir| (dir, r#""why""#)).to_vec();
        entries.push(("defaults/docs", r#""why""#));
        write_budgets(tmp.path(), &entries);
        assert!(only_failure(tmp.path()).contains("does not budget"));
    }

    #[test]
    fn missing_or_malformed_budget_file_is_an_error() {
        let tmp = repo();
        fs::write(tmp.path().join(BUDGET_FILE), "{").unwrap();
        assert!(check(tmp.path()).is_err());
        fs::remove_file(tmp.path().join(BUDGET_FILE)).unwrap();
        assert!(check(tmp.path()).is_err());
    }
}
