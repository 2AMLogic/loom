//! What each ready item declares it needs (#17963), read per item when the
//! listing omits its body or the evidence needed to trust its opener.

use super::threads::{ForgeRepo, ThreadReader};
use super::{
    has, thread_ttl, trusted_declarations, unread_declaration, ThreadEntry, EXTERNAL_THREAD_READS,
    ISSUE,
};
use crate::capability::CapabilityDeclaration;
use crate::comment_trust::{Author, TrustPolicy};
use crate::forge_listing::RestIssue;
use crate::work_finder::step_item;
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Single-issue reads one gather may spend resolving incomplete ready rows.
/// Successful reads are cached, so a longer queue converges over passes.
const ISSUE_READS: usize = 20;

#[derive(Clone)]
pub(super) enum Source {
    Declared(CapabilityDeclaration),
    Comments(Option<u32>),
}

impl Source {
    /// A listing may omit authorship. Only treat the marker as an outsider's
    /// when the listing can establish that, otherwise ask the issue endpoint.
    fn listed(row: &RestIssue, threads: &ThreadReader<'_>) -> Option<Self> {
        let declaration = step_item::declared_capability_set(row.body.as_deref()?);
        if declaration.is_empty() && row.comments == Some(0) {
            return Some(Self::Declared(declaration));
        }
        if !threads.repo.is_github() {
            // Gitea uses effective repository permission for authorship.
            return None;
        }
        let author = Author::new(row.author.as_deref(), row.author_association.as_deref());
        Self::github(declaration, row.comments, &author, threads.policy, false)
    }

    pub(super) fn github_issue(issue: &Value, policy: &TrustPolicy) -> Option<Self> {
        let body = match issue.get("body")? {
            Value::String(body) => body.as_str(),
            Value::Null => "",
            _ => return None,
        };
        let declaration = step_item::declared_capability_set(body);
        let author = Author::from_json(issue);
        let count = issue["comments"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok());
        Self::github(declaration, count, &author, policy, issue.get("user") == Some(&Value::Null))
    }

    fn github(
        declaration: CapabilityDeclaration,
        count: Option<u32>,
        author: &Author,
        policy: &TrustPolicy,
        deleted_opener: bool,
    ) -> Option<Self> {
        if policy.trusts(author) {
            return Some(Self::Declared(declaration));
        }
        // A deleted opener is known to be untrusted. An incomplete reply
        // cannot settle who wrote a marker; retry on a later gather.
        if !declaration.is_empty()
            && !deleted_opener
            && (author.login.is_none()
                || author
                    .association
                    .as_deref()
                    .is_none_or(|a| a.trim().is_empty()))
        {
            return None;
        }
        Some(Self::Comments(count))
    }
}

type IssueCache = HashMap<(ForgeRepo, u32), ThreadEntry<Option<Source>>>;

fn issue_cache() -> &'static Mutex<IssueCache> {
    static CACHE: OnceLock<Mutex<IssueCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// The issue as its own read answers it: cached at the row's revision, else
/// read against `budget`. `None` when it is still unread.
fn read_issue(threads: &ThreadReader<'_>, row: &RestIssue, budget: &Cell<usize>) -> Option<Source> {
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
    let issue = threads.repo.declaration_source(row.number, threads.policy);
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
    let issue_budget = Cell::new(ISSUE_READS);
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
        let source =
            Source::listed(row, threads).or_else(|| read_issue(threads, row, &issue_budget));
        let declaration = match source {
            Some(Source::Declared(declaration)) => declaration,
            Some(Source::Comments(count)) if count.or(row.comments) == Some(0) => {
                CapabilityDeclaration::default()
            }
            Some(Source::Comments(_)) => match threads.comments(row, &comment_budget) {
                Ok(trusted) => {
                    step_item::declared_capability_set(&crate::capability::comment_declarations(
                        &crate::comment_trust::records::bodies(&trusted),
                    ))
                }
                Err(_) => unread_declaration(),
            },
            None => unread_declaration(),
        };
        declarations.insert(row.number, declaration);
    }
    declarations
}
