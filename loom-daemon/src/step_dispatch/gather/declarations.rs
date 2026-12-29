//! What each ready item declares it needs (#17963), read per item when the
//! listing row cannot say. A transport may omit bodies (the fleet mirror does
//! not promise them), so only an item whose own read failed is deferred.

use super::threads::{ForgeRepo, ThreadReader};
use super::{
    has, thread_ttl, trusted_declarations, unread_declaration, ThreadEntry, EXTERNAL_THREAD_READS,
    ISSUE,
};
use crate::capability::CapabilityDeclaration;
use crate::comment_trust::Author;
use crate::forge_listing::RestIssue;
use crate::work_finder::step_item;
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Single-issue reads one gather may spend on ready rows without a body.
/// Successful reads are cached, so a longer queue converges over passes.
const BODYLESS_ISSUE_READS: usize = 20;

type IssueCache = HashMap<(ForgeRepo, u32), ThreadEntry<Option<Value>>>;

fn issue_cache() -> &'static Mutex<IssueCache> {
    static CACHE: OnceLock<Mutex<IssueCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// The issue as its own read answers it: cached at the row's revision, else
/// read against `budget`. `None` when it is still unread.
fn read_issue(threads: &ThreadReader<'_>, row: &RestIssue, budget: &Cell<usize>) -> Option<Value> {
    let key = (threads.repo.clone(), row.number);
    let cache = || {
        issue_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some(entry) = cache().get(&key).filter(|e| {
        e.matches(row, threads.trust)
            && (e.read_at.elapsed() < thread_ttl() || threads.repo.revision_covers_edits())
    }) {
        if entry.value.is_some() {
            return entry.value.clone();
        }
    }
    budget.set(budget.get().checked_sub(1)?);
    let issue = threads.repo.issue(row.number);
    cache().insert(key, ThreadEntry::new(row, threads.trust, issue.clone()));
    issue
}

/// The declarations of `rows`. A trusted opener's body declares; on anybody
/// else's issue the trusted comments do.
pub(super) fn read(
    rows: &[RestIssue],
    threads: &ThreadReader<'_>,
) -> HashMap<u32, CapabilityDeclaration> {
    let mut declarations = trusted_declarations(rows, threads.policy);
    let issue_budget = Cell::new(BODYLESS_ISSUE_READS);
    let comment_budget = Cell::new(EXTERNAL_THREAD_READS);
    let mut ready: Vec<&RestIssue> = rows
        .iter()
        .filter(|r| !r.is_pull_request && has(&r.labels, ISSUE))
        .collect();
    // Never-attempted reads go first, so failing ones cannot take every
    // pass's budget.
    {
        let cache = issue_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ready.sort_by_cached_key(|r| {
            cache
                .get(&(threads.repo.clone(), r.number))
                .map(|e| e.read_at)
        });
    }
    for row in super::threads::in_comment_turn_order(threads.repo, ready, |r| Some(r.number)) {
        let trusted_row = threads
            .policy
            .trusts(&Author::new(row.author.as_deref(), row.author_association.as_deref()));
        let mut comment_count = row.comments;
        if row.body.is_none() {
            let Some(issue) = read_issue(threads, row, &issue_budget) else {
                declarations.insert(row.number, unread_declaration());
                continue;
            };
            if threads.policy.trusts_json(&issue) {
                let body = issue["body"].as_str().unwrap_or_default();
                declarations.insert(row.number, step_item::declared_capability_set(body));
                continue;
            }
            declarations.remove(&row.number);
            comment_count = issue["comments"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .or(comment_count);
        } else if trusted_row {
            continue;
        }
        if comment_count == Some(0) {
            continue;
        }
        let declaration = match threads.comments(row, &comment_budget) {
            Ok(comments) => {
                let trusted = threads.policy.filter(comments);
                step_item::declared_capability_set(&crate::capability::comment_declarations(
                    &crate::comment_trust::records::bodies(&trusted),
                ))
            }
            Err(_) => unread_declaration(),
        };
        declarations.insert(row.number, declaration);
    }
    declarations
}
