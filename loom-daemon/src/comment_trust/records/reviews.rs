//! Read exactly one page of formal reviews from the checkout's forge.
//! The dispatch worker owns the budget and the continuation between ticks.

use std::path::Path;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Cursor {
    GitHub(String),
    Gitea(u32),
}

pub(crate) type ReviewPage = super::pages::RecordPage<Cursor>;
type ReviewListing = super::pages::RecordListing<Cursor>;

/// Drafts and reviewer assignments occupy slots in a forge page before
/// the reviewer has submitted anything.
pub(crate) fn is_unsubmitted(review: &Value) -> bool {
    review["state"].as_str().is_some_and(|state| {
        ["PENDING", "REQUEST_REVIEW"]
            .iter()
            .any(|s| state.trim().eq_ignore_ascii_case(s))
    })
}

/// The complete raw formal-review listing for callers outside a budgeted
/// dispatch tick. Both forges share the worker's page and integrity checks.
#[must_use]
pub fn fetch_review_listing(repo: &str, number: u32, root: &Path) -> Option<Vec<u8>> {
    let mut walk = ReviewListing::default();
    while !walk.read_page(|cursor| fetch_page(repo, number, root, cursor, None), |_| true)? {}
    serde_json::to_vec(&walk.records).ok()
}

pub(crate) fn fetch_page(
    repo: &str,
    number: u32,
    root: &Path,
    cursor: Option<&Cursor>,
    budgeted_github_host: Option<&str>,
) -> Option<ReviewPage> {
    if budgeted_github_host.is_none() && crate::gitea_read::on_gitea(root) {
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
            if review["dismissed"] == true && !is_unsubmitted(review) {
                review["state"] = "DISMISSED".into();
            }
        }
        // The total counts every review, including another reviewer's
        // unsubmitted draft, which this caller is not shown. Gitea pages the
        // full set and filters afterwards, and its configured page limit may
        // be smaller than requested, so the walk ends where the total is
        // covered, not at a short or empty page. Without a total, an empty
        // page is the only end there is.
        let hidden = total.is_some();
        let next = (hidden || !records.is_empty()).then(|| Cursor::Gitea(page + 1));
        return Some(ReviewPage {
            records,
            next,
            total,
            hidden,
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
    use crate::script_helpers::gh_route::{gh_read_for_repo, gh_read_once_for_repo};
    let out = if let Some(host) = budgeted_github_host {
        args.extend(["--hostname", host]);
        gh_read_once_for_repo("trust.review_listing", &args, root, repo)
    } else {
        gh_read_for_repo("trust.review_listing", &args, root, repo)
    };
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
        hidden: false,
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
