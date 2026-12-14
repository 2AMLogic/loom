//! Read exactly one page of formal reviews from the checkout's forge.
//! The dispatch worker owns the budget and the continuation between ticks.

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Cursor {
    GitHub(String),
    Gitea(u32),
}

pub(crate) struct ReviewPage {
    pub records: Vec<Value>,
    pub next: Option<Cursor>,
    pub total: Option<usize>,
}

#[derive(Default)]
pub(crate) struct ReviewListing {
    next: Option<Cursor>,
    cursors: HashSet<Cursor>,
    ids: HashSet<u64>,
    total: Option<usize>,
    pub(crate) records: Vec<Value>,
}

impl ReviewListing {
    /// Reject a moving count, overlapping pages or a looping cursor. An
    /// empty Gitea page ends the walk even when its configured limit is lower
    /// than requested. Check any advertised total against all authors.
    pub(crate) fn read_page(
        &mut self,
        read: impl FnOnce(Option<&Cursor>) -> Option<ReviewPage>,
        keep: impl Fn(&Value) -> bool,
    ) -> Option<bool> {
        let page = read(self.next.as_ref())?;
        if let Some(total) = page.total {
            if self.total.is_some_and(|expected| expected != total) {
                return None;
            }
            self.total = Some(total);
        }
        if let Some(cursor) = &page.next {
            if self.cursors.len() >= 999 || !self.cursors.insert(cursor.clone()) {
                return None;
            }
        }
        for record in page.records {
            if !self.ids.insert(record["id"].as_u64()?) {
                return None;
            }
            if keep(&record) {
                self.records.push(record);
            }
        }
        self.next = page.next;
        if self
            .total
            .is_some_and(|n| self.ids.len() > n || (self.next.is_none() && self.ids.len() != n))
        {
            return None;
        }
        Some(self.next.is_none())
    }
}

/// The complete raw formal-review listing for callers outside a budgeted
/// dispatch tick. Both forges share the worker's page and integrity checks.
#[must_use]
pub fn fetch_review_listing(repo: &str, number: u32, root: &Path) -> Option<Vec<u8>> {
    let mut walk = ReviewListing::default();
    while !walk.read_page(|cursor| fetch_page(repo, number, root, cursor), |_| true)? {}
    serde_json::to_vec(&walk.records).ok()
}

pub(crate) fn fetch_page(
    repo: &str,
    number: u32,
    root: &Path,
    cursor: Option<&Cursor>,
) -> Option<ReviewPage> {
    if crate::gitea_read::on_gitea(root) {
        let page = match cursor {
            None => 1,
            Some(Cursor::Gitea(page)) => *page,
            _ => return None,
        };
        let path = format!("repos/{repo}/pulls/{number}/reviews?limit=50&page={page}");
        let (status, value, total) = crate::gitea_read::read_counted(root, &path).ok()?;
        let Value::Array(mut records) = value else {
            return None;
        };
        if status != 200 {
            return None;
        }
        // Gitea carries dismissals separately from the submitted verdict.
        for review in &mut records {
            if review["dismissed"] == true {
                review["state"] = "DISMISSED".into();
            }
        }
        // The configured page limit may be smaller than requested.
        let next = (!records.is_empty()).then(|| Cursor::Gitea(page + 1));
        return Some(ReviewPage {
            records,
            next,
            total,
        });
    }
    const QUERY: &str = "query($owner:String!, $name:String!, $number:Int!, $endCursor:String) {
        repository(owner:$owner, name:$name) {
            pullRequest(number:$number) {
                reviews(first:100, after:$endCursor) {
                    pageInfo { hasNextPage endCursor }
                    nodes {
                        id:fullDatabaseId state body submitted_at:submittedAt
                        last_edited_at:lastEditedAt authorAssociation author { login __typename }
                    }
                }
            }
        }
    }";
    let (owner, name) = repo.split_once('/')?;
    let query = format!("query={QUERY}");
    let owner = format!("owner={owner}");
    let name = format!("name={name}");
    let number = format!("number={number}");
    let mut args = vec![
        "api", "graphql", "-f", &query, "-f", &owner, "-f", &name, "-F", &number,
    ];
    let after;
    if let Some(cursor) = cursor {
        let Cursor::GitHub(cursor) = cursor else {
            return None;
        };
        after = format!("endCursor={cursor}");
        args.extend(["-f", &after]);
    }
    let out = crate::script_helpers::gh_route::gh_read_for_repo(
        "trust.review_listing",
        &args,
        root,
        repo,
    );
    github_page(&out.ok_output()?.stdout)
}

fn github_page(bytes: &[u8]) -> Option<ReviewPage> {
    let mut response: Value = serde_json::from_slice(bytes).ok()?;
    if response.get("errors").is_some() {
        return None;
    }
    let page = response.pointer_mut("/data/repository/pullRequest/reviews")?;
    let next = if page.pointer("/pageInfo/hasNextPage")?.as_bool()? {
        let cursor = page.pointer("/pageInfo/endCursor")?.as_str()?;
        if cursor.is_empty() {
            return None;
        }
        Some(Cursor::GitHub(cursor.to_owned()))
    } else {
        None
    };
    let mut records = std::mem::take(page.get_mut("nodes")?.as_array_mut()?);
    for node in &mut records {
        // GitHub's BigInt may be a decimal string, including above 2^53.
        let id = node.get("id")?;
        node["id"] = id.as_u64().or_else(|| id.as_str()?.parse().ok())?.into();
    }
    Some(ReviewPage {
        records,
        next,
        total: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_malformed_or_missing_review_page_is_unavailable() {
        for response in [
            json!({}),
            json!({"errors": []}),
            json!({"data": {"repository": {
                "pullRequest": {"reviews": {"pageInfo": {"hasNextPage": true, "endCursor": null}, "nodes": []}}
            }}}),
        ] {
            assert!(github_page(response.to_string().as_bytes()).is_none());
        }
    }
}
