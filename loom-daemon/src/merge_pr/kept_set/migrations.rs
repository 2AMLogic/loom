//! The additive-migrations carve-out (#13102) as the kept-set gate reads it:
//! the same opt-in `champion.standingAuthorizations[]` class Champion's
//! `critical-files` criterion evaluates, for the kept-set files alone.
//!
//! The class lifts only the two migration entries of the kept set. Anything
//! this reader cannot evaluate (an unknown condition, a regex Rust does not
//! support, a glob form it does not match) makes the class not apply.

use regex::Regex;
use serde_json::Value;

use super::{is_kept, Pull};
use crate::fleet_sync::workspace_resync::waiver::{self, glob};
use crate::forge_pr_diff::FileEntry;

/// The kept-set entries the class may lift.
const LIFTED: [&str; 2] = ["*migrations/*", "*_migration.py"];

/// The id of the first class that covers every kept-set file of the PR.
///
/// `read` returns a file's text at the PR head; `ci_green` whether every check
/// at the head is green.
pub(crate) fn additive_class(
    classes: &Value,
    pull: &Pull,
    files: &[FileEntry],
    read: &dyn Fn(&str) -> Result<String, String>,
    ci_green: &dyn Fn() -> bool,
) -> Option<String> {
    let hits: Vec<&FileEntry> = files.iter().filter(|f| names(f).any(is_kept)).collect();
    let only_migrations = hits.iter().all(|f| {
        names(f).all(|n| {
            waiver::KEPT_SET
                .iter()
                .filter(|p| glob(p, n))
                .all(|p| LIFTED.contains(p))
        })
    });
    if hits.is_empty() || !only_migrations {
        return None;
    }
    let class = classes
        .as_array()?
        .iter()
        .filter(|c| c.get("additiveMigrations") == Some(&Value::Bool(true)))
        .find_map(|c| covers(c, pull, &hits, read, ci_green))?;
    crate::forge_additive_migrations::decide_entries(files, read)
        .is_ok()
        .then_some(class)
}

fn names(f: &FileEntry) -> impl Iterator<Item = &str> {
    std::iter::once(f.filename.as_str()).chain(f.previous_filename.as_deref())
}

fn covers(
    class: &Value,
    pull: &Pull,
    hits: &[&FileEntry],
    read: &dyn Fn(&str) -> Result<String, String>,
    ci_green: &dyn Fn() -> bool,
) -> Option<String> {
    // These opt-ins require proofs for Cargo.toml or workflow files that
    // an additive SQL proof cannot supply. Skip malformed flags as well.
    if !matches!(class.get("lockedDepsOnly"), None | Some(Value::Null | Value::Bool(false)))
        || ["checkWorkflowWriteAll", "checkWorkflowSecrets"]
            .iter()
            .any(|key| !matches!(class.get(*key), None | Some(Value::Bool(false))))
        || !matches!(class.get("criticalFilesOnly"), None | Some(Value::Null | Value::Bool(_)))
    {
        return None;
    }
    let id = class.get("id")?.as_str().filter(|s| !s.is_empty())?;
    let patterns = strings(class, "filePatterns")?;
    let conditions = strings(class, "conditions")?;
    let excludes =
        strings(class, "excludeFilePatterns").or_else(|| absent(class, "excludeFilePatterns"))?;
    let forbidden = regexes(class, "forbiddenDiffPatterns")?;
    let privileged = regexes(class, "privilegedContentPatterns")?;
    // Champion matches these with bash, which knows more than `*`.
    if patterns.is_empty()
        || conditions.is_empty()
        || excludes.iter().any(|p| p.contains(['?', '[', '\\']))
    {
        return None;
    }
    let matched = hits.iter().all(|f| {
        names(f)
            .all(|n| patterns.iter().any(|p| glob(p, n)) && !excludes.iter().any(|p| glob(p, n)))
    });
    let clean_diff = forbidden.is_empty()
        || hits.iter().all(|f| {
            f.patch.as_deref().is_some_and(|patch| {
                patch
                    .lines()
                    .filter_map(|l| l.strip_prefix(['+', '-']))
                    .all(|l| !forbidden.iter().any(|r| r.is_match(l)))
            })
        });
    let clean_content = || {
        privileged.is_empty()
            || hits.iter().all(|f| {
                read(&f.filename).is_ok_and(|text| {
                    !text
                        .lines()
                        .any(|l| privileged.iter().any(|r| r.is_match(l)))
                })
            })
    };
    let conditions_hold = || {
        conditions.iter().all(|c| match c.as_str() {
            "judgeApproval" => pull.has("loom:pr"),
            "greenCi" => ci_green(),
            "authorIsDependabot" => pull.author_is_bot && pull.author == "dependabot[bot]",
            _ => false,
        })
    };
    (matched && clean_diff && clean_content() && conditions_hold()).then(|| id.to_string())
}

/// `key` as a list of strings; `None` when absent or anything else.
fn strings(class: &Value, key: &str) -> Option<Vec<String>> {
    class
        .get(key)?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// The empty list, when `key` is not set at all.
fn absent(class: &Value, key: &str) -> Option<Vec<String>> {
    class.get(key).is_none_or(Value::is_null).then(Vec::new)
}

fn regexes(class: &Value, key: &str) -> Option<Vec<Regex>> {
    strings(class, key)
        .or_else(|| absent(class, key))?
        .iter()
        .map(|p| Regex::new(p).ok())
        .collect()
}
