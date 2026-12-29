//! `loom-daemon forge verdict-gate | verdict-labels` (#10581): the I/O half of
//! [`crate::verdict_gate`], called by `post-verdict.sh` before and after
//! it posts a verdict comment. Also `forge doctor-handback` (#9388), the I/O
//! half of [`crate::doctor_handback`]. Reads and writes go through REST (`gh api`),
//! never GraphQL, so they survive an exhausted GraphQL pool.

use std::path::Path;

use crate::claim_reconciliation::VerdictKind;
use crate::telemetry::trace::journal::forge_output::{has_ambient_context, record_labels};
use crate::verdict_gate::{self as gate, Decision, GateInput};
use anyhow::Result;
use serde_json::Value;

fn verdict_or_exit(cmd: &str, verdict: &str) -> VerdictKind {
    gate::parse_verdict(verdict).unwrap_or_else(|| {
        eprintln!("forge {cmd}: --verdict must be approved or changes-requested, got {verdict:?}");
        std::process::exit(2)
    })
}

/// The `ROLE_ACTIONS` word a verdict's label write journals as (#12362).
const fn journal_action(kind: VerdictKind) -> &'static str {
    match kind {
        VerdictKind::Approved => "approved",
        VerdictKind::ChangesRequested => "changes_requested",
    }
}

/// The PR's label names, live (uncached). `None` when the read failed.
fn read_labels(repo: &str, pr: u64, root: &Path) -> Option<Vec<String>> {
    let path = format!("repos/{repo}/issues/{pr}/labels?per_page=100");
    let out = crate::script_helpers::gh_read("verdict.labels", &["api", &path], root, false);
    let doc = serde_json::from_slice::<Value>(&out.ok_output()?.stdout).ok()?;
    gate::label_names(&doc)
}

/// The PR's label names for a **write-gating read-back** (#15185): the same
/// REST read as [`read_labels`], but every call carries a unique `verify=`
/// query component, so no URL-keyed cache layer between this process and the
/// forge (the gateway relay's ETag cache, a coalescing front) can answer it
/// from a body that predates the writes being verified. In the #15185
/// incident the approving transition's `loom:review-requested` DELETE was
/// lost in flight while the read-back was served a label set that no longer
/// matched the forge, and the resulting exit 0 left `loom:pr` beside
/// `loom:review-requested` for seven hours. GitHub ignores unknown query
/// components, and a cache that has never seen the URL cannot hold a body
/// for it. `None` when the read failed — never a pass (#10605).
fn read_labels_uncached(repo: &str, pr: u64, root: &Path) -> Option<Vec<String>> {
    let nonce = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let path = format!("repos/{repo}/issues/{pr}/labels?per_page=100&verify={nonce}-{pr}");
    let out = crate::script_helpers::gh_read("verdict.labels", &["api", &path], root, false);
    let doc = serde_json::from_slice::<Value>(&out.ok_output()?.stdout).ok()?;
    gate::label_names(&doc)
}

/// `forge verdict-body-check` (#9258): classify the body on stdin. An
/// unreadable stdin is a rejection, never a pass.
pub(crate) fn verdict_body_check() -> Result<()> {
    use std::io::Read;
    let mut body = String::new();
    let result = match std::io::stdin().read_to_string(&mut body) {
        Ok(_) => crate::verdict_body::check(&body),
        Err(_) => Err(crate::verdict_body::Reject::Empty),
    };
    let (line, code) = crate::verdict_body::render(result);
    println!("{line}");
    std::process::exit(code)
}

/// The body-edit history of issue `n` of `repo` (GraphQL `userContentEdits`;
/// REST has no edit time). `None` when the read failed: never a pass (#12714).
///
/// `n` may name a pull request (`Part of #N` often points at one), so the
/// field is read through the `Comment` interface both types implement; an
/// `... on Issue`-only fragment returns no `userContentEdits` for a PR, and
/// that `None` would refuse every approval linking it, for good. `repo` may
/// be another repository than the PR's (#16539): the query is routed to it
/// and its owner and name are the GraphQL variables.
fn read_body_edits(repo: &str, n: u64, root: &Path) -> Option<Vec<gate::BodyEdit>> {
    let (owner, name) = repo.split_once('/')?;
    let query = "query($o:String!,$n:String!,$i:Int!){repository(owner:$o,name:$n){\
                 issueOrPullRequest(number:$i){... on Comment{userContentEdits(first:50){nodes{\
                 editedAt editor{login __typename}}}}}}}";
    let args = [
        "api".to_string(),
        "graphql".into(),
        "-f".into(),
        format!("query={query}"),
        "-f".into(),
        format!("o={owner}"),
        "-f".into(),
        format!("n={name}"),
        "-F".into(),
        format!("i={n}"),
    ];
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let out =
        crate::script_helpers::gh_route::gh_read_for_repo("verdict.body_edits", &argv, root, repo);
    let doc = serde_json::from_slice::<Value>(&out.ok_output()?.stdout).ok()?;
    let nodes = doc
        .pointer("/data/repository/issueOrPullRequest/userContentEdits/nodes")?
        .as_array()?;
    nodes
        .iter()
        .map(|e| {
            let at = chrono::DateTime::parse_from_rfc3339(e.get("editedAt")?.as_str()?).ok()?;
            let kind = e.pointer("/editor/__typename").and_then(Value::as_str);
            Some(gate::BodyEdit {
                at: at.with_timezone(&chrono::Utc),
                editor: e
                    .pointer("/editor/login")
                    .and_then(Value::as_str)
                    .unwrap_or("an unknown editor")
                    .to_string(),
                bot: matches!(kind, Some("Bot" | "Mannequin")),
            })
        })
        .collect()
}

#[cfg(test)]
#[test]
fn body_edits_use_the_named_repositorys_reader() {
    let response = serde_json::json!({
        "data": {"repository": {"issueOrPullRequest": {"userContentEdits": {"nodes": []}}}}
    });
    crate::gh_invocation::test_routing::assert_pooled_query("target/widget", &response, |root| {
        read_body_edits("target/widget", 7, root).is_some_and(|edits| edits.is_empty())
    });
}

/// #16539: a linked issue in ANOTHER repository has its edit history read
/// there — the route names that repository, not the PR's.
#[cfg(test)]
#[test]
fn body_edits_of_a_foreign_issue_route_to_that_repository() {
    let response = serde_json::json!({
        "data": {"repository": {"issueOrPullRequest": {"userContentEdits": {"nodes": [
            {"editedAt": "2026-12-02T15:00:00Z", "editor": {"login": "operator", "__typename": "User"}}
        ]}}}}
    });
    crate::gh_invocation::test_routing::assert_pooled_query("target/upstream", &response, |root| {
        read_body_edits("target/upstream", 42, root)
            .is_some_and(|edits| edits.len() == 1 && edits[0].editor == "operator")
    });
}

/// The issues an approval is checked against for a stale read (#12614): those
/// the PR body links plus every `--issue-body-sha` key, each re-read now, in
/// its own repository — a bare `#N` in the PR's, an `OWNER/REPO#N` in that
/// one (#16539). `None` when the PR itself could not be read.
fn read_review_scope(
    repo: &str,
    pr: u64,
    hashes: &[(gate::IssueRef, String)],
    root: &Path,
) -> Option<ReviewScope> {
    let pr_obj =
        crate::comment_trust::records::fetch_issue_object(repo, &pr.to_string(), root, false)?;
    let body = pr_obj.get("body").and_then(Value::as_str).unwrap_or("");
    let github_issue_urls = gate::github_issue_urls(root);
    let mut declarations = std::collections::BTreeMap::new();
    for (issue, kind) in gate::declared_links(body, github_issue_urls) {
        declarations
            .entry(issue.in_pr_repo(repo))
            .and_modify(|existing: &mut crate::worktree_ops::gh::LinkageKind| {
                *existing = (*existing).min(kind);
            })
            .or_insert(kind);
    }
    Some(ReviewScope {
        declarations: declarations
            .into_iter()
            .map(|(issue, kind)| {
                format!("{}={}", issue.render().to_ascii_lowercase(), kind.as_str())
            })
            .collect(),
        issues: gate::linked_targets(body, hashes, repo, github_issue_urls)
            .into_iter()
            .map(|(gate::IssueRef { repo: name, number }, expected_body_sha)| {
                // Each read goes to the issue's own repository: the PR's for
                // a bare `#N`, the named one otherwise.
                let target_repo = name.as_deref().unwrap_or(repo);
                let ns = number.to_string();
                let obj = crate::comment_trust::records::fetch_issue_object(
                    target_repo,
                    &ns,
                    root,
                    false,
                );
                let comments = crate::comment_trust::records::fetch_trusted_comments(
                    target_repo,
                    &ns,
                    root,
                    false,
                );
                let edits = read_body_edits(target_repo, number, root);
                gate::IssueSnapshot {
                    repo: name,
                    number,
                    expected_body_sha,
                    body: obj.map(|o| {
                        o.get("body")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    }),
                    comments,
                    edits,
                }
            })
            .collect(),
    })
}

#[derive(Default)]
struct ReviewScope {
    declarations: Vec<String>,
    issues: Vec<gate::IssueSnapshot>,
}

/// The evidence needed to rerun the approval gate and its cross-host arbitration.
/// Older approvals without this record require a fresh review.
#[derive(serde::Serialize, serde::Deserialize)]
struct ReviewInputs {
    started: chrono::DateTime<chrono::Utc>,
    issue_body_sha: Vec<String>,
    declarations: Option<Vec<String>>,
    reviewed_issues: Vec<String>,
    sweep: Option<String>,
    acknowledged: Vec<u64>,
    seen_opposite: usize,
    seen_same: u64,
}

// linked_targets orders and deduplicates these by repository and issue number.
fn reviewed_issues(issues: &[gate::IssueSnapshot]) -> Option<Vec<String>> {
    issues
        .iter()
        .map(|issue| {
            let hash = gate::body_sha(issue.body.as_deref()?);
            Some(format!("{}={hash}", issue.render().to_ascii_lowercase()))
        })
        .collect()
}

const INPUT_MARKER: &str = "<!-- loom:review-inputs ";

fn saved_approval(record: &Value) -> Result<(ReviewInputs, &str, u64)> {
    let body = record["body"].as_str().unwrap_or_default();
    let field = |prefix: &str| {
        let mut fields = body
            .lines()
            .filter_map(|line| line.strip_prefix(prefix)?.strip_suffix(" -->"));
        let value = fields.next()?;
        fields.next().is_none().then_some(value)
    };
    let inputs = field(INPUT_MARKER)
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the original review inputs are unavailable; a fresh Judge review is required"
            )
        })?;
    let nonce = field("<!-- loom:verdict-nonce=")
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .ok_or_else(|| anyhow::anyhow!("the approval has no unique verdict nonce"))?;
    let id = record["id"]
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("the approval has no comment ID"))?;
    Ok((inputs, nonce, id))
}

/// `forge verdict-gate`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verdict_gate(
    pr: u64,
    repo: &str,
    verdict: &str,
    sha: &str,
    overrule: &str,
    window_secs: i64,
    review_started: Option<&str>,
    issue_body_sha: &[String],
    acknowledged_comment: &[u64],
    repair: bool,
) -> Result<()> {
    let kind = verdict_or_exit("verdict-gate", verdict);
    let root = super::forge_identity_cmd::workspace();
    // #14898: capture the reviewed head when the Judge evaluates it, before
    // any write — an unconfirmed or absent `verdict-labels` write then still
    // leaves the evaluated head on the step's evidence, and a later PR tip
    // can never stand in for it. Telemetry only; no forge call.
    crate::observability::pick_journal::record_review(pr, sha);
    let comments = if repair {
        anyhow::ensure!(kind == VerdictKind::Approved, "only approvals have saved review inputs");
        Some(repair_comments(repo, pr, &root).map_err(anyhow::Error::msg)?)
    } else {
        crate::comment_trust::records::fetch_trusted_comments(repo, &pr.to_string(), &root, false)
    };
    let saved = if let Some(records) = comments.as_deref().filter(|_| repair) {
        let record = current_repair_record(records, kind, sha).map_err(anyhow::Error::msg)?;
        Some(saved_approval(record)?)
    } else {
        None
    };
    let issue_body_sha = saved
        .as_ref()
        .map_or(issue_body_sha, |(s, _, _)| &s.issue_body_sha);
    let acknowledged_comment = saved
        .as_ref()
        .map_or(acknowledged_comment, |(s, _, _)| &s.acknowledged);
    let flag_started = review_started.map(|s| {
        chrono::DateTime::parse_from_rfc3339(s.trim())
            .map(|d| d.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| {
                eprintln!("forge verdict-gate: --review-started must be RFC 3339, got {s:?}");
                std::process::exit(2)
            })
    });
    let hashes: Vec<(gate::IssueRef, String)> = issue_body_sha
        .iter()
        .map(|a| {
            gate::parse_issue_body_sha(a).unwrap_or_else(|msg| {
                eprintln!("forge verdict-gate: {msg}");
                std::process::exit(2)
            })
        })
        .collect();
    // The start comes from the dispatch, not the agent (#12714): the agent's
    // value may only move it earlier.
    let dispatch = std::env::var("LOOM_SWEEP_ID")
        .ok()
        .and_then(|id| gate::dispatch_epoch(&id))
        .or_else(|| comments.as_deref().and_then(gate::lease_start));
    let started = saved
        .as_ref()
        .map(|(s, _, _)| s.started)
        .or_else(|| gate::resolve_start(flag_started, dispatch));
    let scope = match (started, kind) {
        (Some(_), VerdictKind::Approved) => read_review_scope(repo, pr, &hashes, &root),
        _ => Some(ReviewScope::default()),
    };
    let labels = read_labels(repo, pr, &root);
    let own_sweep = match &saved {
        Some((inputs, _, _)) => inputs.sweep.clone(),
        None => std::env::var("LOOM_SWEEP_ID").ok(),
    };
    // #16709: the runtime this caller's comment records (the same env value
    // `post-verdict.sh` writes), so a same-head approval from another runtime
    // is not deduped as a repeat.
    let own_runtime = gate::independent::own_runtime();
    let decision = gate::decide(&GateInput {
        verdict: kind,
        sha,
        comments: comments.as_deref(),
        labels: labels.as_deref(),
        overrule,
        resuming_approval: saved.is_some(),
        now: chrono::Utc::now(),
        window_secs,
        review_started: started,
        issues: scope.as_ref().map(|scope| scope.issues.as_slice()),
        own_sweep: own_sweep.as_deref(),
        acknowledged: acknowledged_comment,
        own_runtime: own_runtime.as_deref(),
    });
    if matches!(decision, Decision::Proceed(_)) && (comments.is_none() || labels.is_none()) {
        eprintln!(
            "forge verdict-gate: WARNING — PR #{pr}'s comments or labels could not be read; \
             a changes-requested verdict posts anyway (it cannot merge anything)"
        );
    }
    if let Some((inputs, nonce, id)) = &saved {
        if !matches!(decision, Decision::Refuse(_)) {
            anyhow::ensure!(
                scope.as_ref().is_some_and(|scope| {
                    // Old snapshots prove there were no declarations only if
                    // their complete set of reviewed issues was empty.
                    (inputs.declarations.is_some() || inputs.reviewed_issues.is_empty())
                        && scope.declarations.as_slice()
                            == inputs.declarations.as_deref().unwrap_or_default()
                        && reviewed_issues(&scope.issues).as_ref() == Some(&inputs.reviewed_issues)
                }),
                "linked requirements changed since the original review; a fresh Judge review is required"
            );
            println!("{} PROCEED repair-id={id} repair-nonce={nonce} seen-opposite={} seen-same-max-id={}", gate::GATE_SENTINEL, inputs.seen_opposite, inputs.seen_same);
            return Ok(());
        }
    }
    let (line, code) = decision.render();
    // What this caller's gate saw, for `verdict-reconcile` to compare against.
    let seen = comments
        .as_deref()
        .map_or(0, |c| gate::count_markers(c, sha, opposite_of(kind)));
    let seen_same = comments
        .as_deref()
        .map_or(0, |c| gate::max_marker_id(c, sha, kind));
    println!("{line} seen-opposite={seen} seen-same-max-id={seen_same}");
    if let (VerdictKind::Approved, Decision::Proceed(_), Some(started), Some(scope)) =
        (kind, &decision, started, scope)
    {
        let inputs = ReviewInputs {
            started,
            issue_body_sha: issue_body_sha.to_vec(),
            declarations: Some(scope.declarations),
            reviewed_issues: reviewed_issues(&scope.issues)
                .ok_or_else(|| anyhow::anyhow!("could not record the reviewed issue bodies"))?,
            sweep: gate::independent::token(own_sweep.as_deref()),
            acknowledged: acknowledged_comment.to_vec(),
            seen_opposite: seen,
            seen_same,
        };
        println!("{INPUT_MARKER}{} -->", serde_json::to_string(&inputs)?);
    }
    std::process::exit(code)
}

fn opposite_of(kind: VerdictKind) -> VerdictKind {
    match kind {
        VerdictKind::Approved => VerdictKind::ChangesRequested,
        VerdictKind::ChangesRequested => VerdictKind::Approved,
    }
}

/// `forge verdict-reconcile`: after the post and label transition,
/// re-read the PR and say whether a rival verdict landed at the same head
/// after this caller's gate read (a cross-host race the host lock cannot see).
///
/// A re-read that succeeds without listing this caller's own comment is the
/// forge's read-after-write lag (#15992), so it is re-read with a bounded
/// backoff until the comment shows up ([`gate::reconcile_until_visible`]); a
/// failed read keeps the reader's own #14002 retry and nothing more.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verdict_reconcile(
    pr: u64,
    repo: &str,
    verdict: &str,
    sha: &str,
    seen_opposite: usize,
    seen_same_max_id: u64,
    nonce: &str,
    confirm: bool,
) -> Result<()> {
    let kind = verdict_or_exit("verdict-reconcile", verdict);
    let root = super::forge_identity_cmd::workspace();
    anyhow::ensure!(
        !confirm || (kind == VerdictKind::Approved && !nonce.is_empty()),
        "approval confirmation requires an approved verdict and its original nonce"
    );
    let mut latest = None;
    let (outcome, reads) = gate::reconcile_until_visible(
        || {
            latest = crate::comment_trust::records::fetch_trusted_comments(
                repo,
                &pr.to_string(),
                &root,
                false,
            );
            gate::reconcile(
                kind,
                sha,
                seen_opposite,
                seen_same_max_id,
                nonce,
                latest.as_deref(),
                || read_labels(repo, pr, &root),
            )
        },
        crate::forge_retry::thread_sleep,
    );
    if confirm && matches!(outcome, gate::Reconciled::Stable) {
        if let Err(why) = publish_approval(repo, pr, sha, nonce, &root, latest.as_deref()) {
            println!("{} UNREAD {why}", gate::RECONCILE_SENTINEL);
            std::process::exit(1);
        }
    }
    // The loser of an identical-verdict race withdraws its own comment, so
    // exactly one stands. A failed delete is an unconfirmed state, not a pass.
    if let gate::Reconciled::Duplicate(id) = &outcome {
        let path = format!("repos/{repo}/issues/comments/{id}");
        let deleted = crate::script_helpers::gh_write(
            "verdict.withdraw_comment",
            &["api", "-X", "DELETE", &path],
            &root,
            false,
        )
        .ok_output()
        .is_some();
        if !deleted {
            println!(
                "{} UNREAD duplicate comment {id} could not be withdrawn",
                gate::RECONCILE_SENTINEL
            );
            std::process::exit(1)
        }
    }
    // A comment only a re-read listed gets ` listed-after=N` appended (#16004):
    // a suffix, so `post-verdict.sh`'s prefix matches are unaffected, and only
    // on stdout — stderr noise before the line would break them.
    let (line, code) = outcome.render_after_reads(reads);
    println!("{line}");
    std::process::exit(code)
}

fn publish_approval(
    repo: &str,
    pr: u64,
    sha: &str,
    nonce: &str,
    root: &Path,
    comments: Option<&[Value]>,
) -> Result<(), String> {
    let marker = format!("<!-- loom:verdict-nonce={nonce} -->");
    let mut matches = comments.unwrap_or_default().iter().filter_map(|record| {
        let body = record["body"].as_str()?;
        let id = record["id"].as_u64()?;
        body.lines()
            .any(|line| line == marker)
            .then_some((id, body, record))
    });
    let (id, body, record) = matches
        .next()
        .filter(|_| matches.next().is_none())
        .ok_or("could not uniquely identify the approval comment")?;
    if !gate::latest_marker_for(std::slice::from_ref(record), sha)
        .is_some_and(|marker| marker.verdict == VerdictKind::Approved)
    {
        return Err("the approval comment does not name the reviewed head".into());
    }
    let Some(confirmed_body) = gate::independent::confirm_approval(body) else {
        return Ok(()); // A confirmed or legacy approval already records its runtime.
    };
    let (_, labels) = verify_mutable_pr(repo, pr, sha, root)?;
    let problems = gate::label_problems(VerdictKind::Approved, &labels);
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    let path = format!("repos/{repo}/issues/comments/{id}");
    let value = format!("body={confirmed_body}");
    let write = crate::script_helpers::gh_write(
        "verdict.confirm_approval",
        &["api", "-X", "PATCH", &path, "-f", &value],
        root,
        false,
    );
    let published = write
        .ok_output()
        .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok())
        .is_some_and(|doc| doc["body"].as_str() == Some(&confirmed_body));
    published
        .then_some(())
        .ok_or_else(|| "could not verify the approval comment update".into())
}

/// The REST pull object on the configured forge. `None` when unreadable.
pub(crate) fn read_pull(repo: &str, pr: u64, root: &Path) -> Option<Value> {
    read_pull_path(&format!("repos/{repo}/pulls/{pr}"), root)
}

fn read_pull_path(path: &str, root: &Path) -> Option<Value> {
    if crate::gitea_read::on_gitea(root) {
        let (status, doc) = crate::gitea_read::read(root, path).ok()?;
        return (status == 200).then_some(doc);
    }
    crate::script_helpers::gh_read("verdict.proof_head", &["api", path], root, false)
        .ok_output()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
}

/// The issue row supplies Gitea's early label check and a fallback count when
/// the pull omits its comment count.
fn read_proof_issue(repo: &str, pr: u64, root: &Path) -> Option<Value> {
    if crate::gitea_read::on_gitea(root) {
        let (status, doc) =
            crate::gitea_read::read(root, &format!("repos/{repo}/issues/{pr}")).ok()?;
        return (status == 200).then_some(doc);
    }
    crate::comment_trust::records::fetch_issue_object(repo, &pr.to_string(), root, false)
}

fn comment_count(row: &Value) -> Option<usize> {
    usize::try_from(row["comments"].as_u64()?).ok()
}

/// The PR's trusted comments on the configured forge. Validate the full
/// listing, including IDs from untrusted authors, before using it as proof.
pub(crate) fn read_trusted_comments<'a>(
    repo: &str,
    pr: u64,
    root: &Path,
    pull_count: Option<usize>,
    issue_row: impl FnOnce() -> Option<&'a Value>,
) -> Option<Vec<Value>> {
    use crate::comment_trust::records::{
        self,
        pages::{RecordListing, RecordPage},
    };

    let page = if crate::gitea_read::on_gitea(root) {
        records::fetch_gitea_comment_page(root, &format!("repos/{repo}/issues/{pr}/comments"))?
    } else {
        // gh follows pagination. Check IDs across all its pages together.
        let bytes = records::fetch_comment_listing(repo, &pr.to_string(), root, false)?;
        RecordPage {
            records: crate::comment_trust::parse_listing(&bytes)?,
            next: None,
            total: None,
            hidden: false,
        }
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    // Only a listing with neither count needs the issue fallback. A failed
    // fallback read cannot establish that the issue omitted its count.
    let row_count = if page.total.is_none() && pull_count.is_none() {
        comment_count(issue_row()?)
    } else {
        pull_count
    };
    let mut listing = RecordListing::default();
    listing.read_page(|_| Some(page), |record| policy.trusts_json(record))?;
    listing.into_complete_comments(row_count)
}

/// Whether the dispatcher's queue-membership read confirms `pr` is in the merge
/// queue. Direct mode, Gitea, and an unreadable answer are all "not confirmed".
fn in_merge_queue(repo: &str, pr: u64, root: &Path) -> bool {
    use crate::forge_merge_queue::mode::{resolve_merge_mode, MergeMode};
    if !matches!(resolve_merge_mode(root).map(|m| m.mode), Ok(MergeMode::Queue))
        || crate::gitea_read::on_gitea(root)
    {
        return false;
    }
    let Ok(pr) = u32::try_from(pr) else {
        return false;
    };
    let gh = crate::script_helpers::gh_cmd(root);
    crate::forge_merge_queue::github::GhQueueApi::new(&gh.to_string_lossy(), repo)
        .ok()
        .and_then(|api| api.membership(&[pr]).get(&pr).copied())
        .unwrap_or(false)
}

/// Resolve the dispatcher's issue links against live issue state. A PR can
/// name a closed issue or another PR, neither of which supplies issue holds.
pub(crate) fn live_linked_labels(
    repo: &str,
    pr: u64,
    pull: Option<&Value>,
    root: &Path,
) -> std::result::Result<crate::work_finder::step_item::LinkedIssueLabels, String> {
    use crate::forge_pull_listing::RestPull;
    use crate::work_finder::step_item::{branch_metadata_unverified, LinkedIssueLabels};
    use crate::worktree_ops::linked_pr_listing::{link_facts, linked_issues};
    use serde::Deserialize;
    let pull = pull
        .filter(|p| {
            p["number"].as_u64() == Some(pr)
                && p.get("body").is_some()
                && p["head"]["ref"].as_str().is_some_and(|s| !s.is_empty())
                && (p.pointer("/head/repo") == Some(&Value::Null)
                    || p.pointer("/head/repo/full_name")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()))
        })
        .and_then(|p| RestPull::deserialize(p).ok())
        .ok_or_else(|| format!("PR #{pr}'s issue links could not be read"))?;
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let (same_repo, untrusted) = link_facts(&pull, repo, &policy);
    let links = linked_issues(
        repo,
        pull.body.as_deref(),
        pull.head_ref.as_deref(),
        same_repo,
        untrusted,
        gate::github_issue_urls(root),
    );
    let mut issues = Vec::new();
    for &number in links.keys() {
        let unread = || format!("linked issue #{number}'s state or labels could not be read");
        let issue = crate::comment_trust::records::fetch_issue_object(
            repo,
            &number.to_string(),
            root,
            false,
        )
        .filter(|i| i["number"].as_u64() == Some(u64::from(number)))
        .ok_or_else(unread)?;
        if issue["pull_request"].is_object() || issue["state"] == "closed" {
            continue;
        }
        if issue["state"] != "open" || !issue["pull_request"].is_null() {
            return Err(unread());
        }
        let labels = gate::label_names(&issue).ok_or_else(unread)?;
        issues.push((number, labels));
    }
    Ok(LinkedIssueLabels::new(
        issues.iter().map(|(n, labels)| (*n, labels.as_slice())),
        Some(&links),
        branch_metadata_unverified(&pull),
    ))
}

/// `forge verdict-proof` (#16709, read-only): are there approvals from two
/// different runtimes at the PR's live head, read from its trusted comments?
/// See [`gate::independent::prove`]; exits 0 COMPLETE (or NOOP under
/// `--protected-second-review`), 10 INCOMPLETE, 1 UNREAD.
pub(crate) fn verdict_proof(
    pr: u64,
    repo: Option<&str>,
    sha: Option<&str>,
    protected_second_review: bool,
    for_runtime: Option<&str>,
) -> Result<()> {
    // No `--repo` (Champion's `distinct-runtime-approvals` seam, #16712): the
    // checkout's own vetted origin, as `doctor-handback` resolves it.
    let cwd = std::env::current_dir()?;
    let repo = match crate::write_scope::may_write_from(&cwd, repo) {
        crate::write_scope::Verdict::Allow(nwo) => nwo,
        crate::write_scope::Verdict::Deny(why) => {
            println!(
                "{} UNREAD pr={pr} the repository could not be resolved: {why}",
                gate::independent::PROOF_SENTINEL
            );
            std::process::exit(1)
        }
    };
    let repo = repo.as_str();
    let mut root = super::forge_identity_cmd::workspace();
    // #17858: the proof weighs App reviews under the policy and trust of the
    // repository that supplied the PR, never the invoking checkout's.
    if protected_second_review {
        root = crate::role_runner::ratification_policy::target_workspace(&root, repo)
            .unwrap_or_else(|why| {
                println!(
                    "{} UNREAD pr={pr} the review policy could not be read: {why:#}",
                    gate::independent::PROOF_SENTINEL
                );
                std::process::exit(1)
            });
    }
    // Gitea exposes the early labels on its issue row. Keep that snapshot so
    // a later count check can reuse it; other paths only fetch it on demand.
    let issue = std::cell::LazyCell::new(|| read_proof_issue(repo, pr, &root));
    if protected_second_review {
        let labels = if crate::gitea_read::on_gitea(&root) {
            issue.as_ref().and_then(gate::label_names)
        } else {
            read_labels(repo, pr, &root)
        };
        if let Some((line, code)) = labels
            .as_deref()
            .and_then(|labels| gate::independent::ordinary_approval_noop(repo, pr, labels))
        {
            println!("{line}");
            std::process::exit(code)
        }
    }
    let pull = read_pull(repo, pr, &root);
    let head = pull.as_ref().and_then(|d| {
        d.pointer("/head/sha")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let labels = pull
        .as_ref()
        .filter(|doc| doc.is_object())
        .and_then(gate::label_names);
    let pr_body = pull
        .as_ref()
        .and_then(|d| d.get("body"))
        .and_then(Value::as_str);
    let comments =
        read_trusted_comments(repo, pr, &root, pull.as_ref().and_then(comment_count), || {
            issue.as_ref()
        });
    let (line, code) = if protected_second_review {
        let thrash_heads = crate::hyperparams::review_thrash_heads(&root);
        let extra_skip_labels = crate::work_finder::resolve_extra_skip_labels_with_config(
            &crate::work_finder::read_work_finder_config(&root),
        );
        let owns_judge_lease = labels
            .as_ref()
            .is_some_and(|labels| labels.iter().any(|label| label == "loom:reviewing"))
            && comments
                .as_deref()
                .is_some_and(super::pr_lease::owns_judge_lease);
        let stop_history = comments.as_deref().map(|comments| {
            crate::role_runner::ratification_policy::stop_history(&root, repo, pr, comments)
        });
        if let Some(Err(why)) = &stop_history {
            println!(
                "{} UNREAD pr={pr} the key review history could not be read: {why:#}",
                gate::independent::PROOF_SENTINEL
            );
            std::process::exit(1)
        }
        let stop_history = stop_history.and_then(Result::ok).flatten();
        gate::independent::protected_second_review(
            &gate::independent::ProtectedSecondReview {
                stop_history: stop_history.as_deref(),
                repo,
                pr,
                pr_state: pull
                    .as_ref()
                    .and_then(|d| d.get("state"))
                    .and_then(Value::as_str),
                comments: comments.as_deref(),
                live_head: head.as_deref(),
                expected_sha: sha,
                labels: labels.as_deref(),
                extra_skip_labels: &extra_skip_labels,
                owns_judge_lease,
                supports_independent_review: !crate::gitea_read::on_gitea(&root),
                pr_body,
                for_runtime,
                thrash_heads,
            },
            || live_linked_labels(repo, pr, pull.as_ref(), &root),
            || in_merge_queue(repo, pr, &root),
        )
    } else {
        let proof = gate::independent::prove(comments.as_deref(), head.as_deref(), sha);
        // The proof never claims more than the labels do: an approval whose label
        // transition did not hold (post-verdict.sh exit 8) leaves no `loom:pr`.
        let proof = gate::independent::with_labels(proof, labels.as_deref());
        proof.render(repo, pr)
    };
    println!("{line}");
    std::process::exit(code)
}

/// `forge verdict-labels`.
pub(crate) fn verdict_labels(
    pr: u64,
    repo: &str,
    verdict: &str,
    sha: &str,
    repair: bool,
    posted_comment_id: Option<u64>,
    withdraw_approval: bool,
) -> Result<()> {
    let kind = verdict_or_exit("verdict-labels", verdict);
    let root = super::forge_identity_cmd::workspace();
    anyhow::ensure!(
        (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "--sha must name the reviewed commit (7–40 hex digits)"
    );
    let sha = sha.to_ascii_lowercase();
    // Resolve older callers' abbreviated SHAs once, including for the repair hint.
    let pin = if sha.len() == 40 {
        sha
    } else {
        verify_mutable_pr(repo, pr, &sha, &root)
            .map_err(anyhow::Error::msg)?
            .0
    };
    if withdraw_approval {
        anyhow::ensure!(kind == VerdictKind::Approved, "only approvals can be withdrawn");
        withdraw_unconfirmed_approval(repo, pr, &pin, &root).map_err(anyhow::Error::msg)?;
        return Ok(());
    }
    if repair && kind == VerdictKind::Approved {
        // Run the same CI, review-feedback, stale-input and post-label arbitration
        // as the original approval, resuming the comment instead of posting again.
        let records = repair_comments(repo, pr, &root).map_err(anyhow::Error::msg)?;
        current_repair_record(&records, kind, &pin).map_err(anyhow::Error::msg)?;
        verify_mutable_pr(repo, pr, &pin, &root).map_err(anyhow::Error::msg)?;
        let me = std::env::current_exe()?;
        let mut writer = std::process::Command::new(root.join(".loom/scripts/post-verdict.sh"));
        writer
            .current_dir(&root)
            .env("LOOM_REPO", repo)
            .env("LOOM_DAEMON_SELF_BIN", &me);
        if std::env::var_os("LOOM_DAEMON_BIN").is_none() {
            writer.env("LOOM_DAEMON_BIN", me);
        }
        let status = writer
            .args([&pr.to_string(), "approved", &pin, "--repair"])
            .status()?;
        anyhow::ensure!(status.success(), "approval repair refused or incomplete");
        println!("{} OK {}", gate::LABELS_SENTINEL, gate::transition(kind).0.join(","));
        return Ok(());
    }
    match apply_labels(pr, repo, kind, &pin, &root, repair, posted_comment_id) {
        Ok(()) => {
            // Telemetry only (#12362): the verdict the run observed, from this
            // write; no forge call.
            crate::observability::pick_journal::record_verdict(
                pr,
                journal_action(kind),
                Some(&pin),
            );
            println!("{} OK {}", gate::LABELS_SENTINEL, gate::transition(kind).0.join(","));
            Ok(())
        }
        Err(problems) => {
            eprintln!(
                "forge verdict-labels: PR #{pr}'s {} label transition did not hold: {}.",
                kind.marker_token(),
                problems.join("; ")
            );
            if !repair {
                eprintln!("  Repair: {}", gate::repair_command(pr, repo, kind, &pin));
            }
            std::process::exit(1)
        }
    }
}

/// A delayed repair must yield to newer workflow activity, even if no new
/// verdict or commit has landed yet.
fn repair_comments(repo: &str, pr: u64, root: &Path) -> Result<Vec<Value>, String> {
    let pull = read_pull(repo, pr, root);
    let issue = std::cell::LazyCell::new(|| read_proof_issue(repo, pr, root));
    read_trusted_comments(repo, pr, root, pull.as_ref().and_then(comment_count), || issue.as_ref())
        .ok_or_else(|| "could not verify the trusted verdict comments".to_string())
}

fn current_repair_record<'a>(
    comments: &'a [Value],
    kind: VerdictKind,
    sha: &str,
) -> Result<&'a Value, String> {
    use super::pr_lease::{parse_record, Record, Role};
    use crate::claim_reconciliation::ci_gate_recovery::RECOVERY_MARKER_PREFIX;
    let (marker, record) = gate::latest_marker_record_for(comments, sha)
        .ok_or_else(|| format!("no trusted verdict was found at {sha}"))?;
    if marker.verdict != kind {
        return Err(format!(
            "the newest trusted verdict at {sha} is {}",
            marker.verdict.marker_token()
        ));
    }
    // IDs preserve forge order even for events in the same second. A released
    // lease keeps its original comment ID, so it still shows who came later.
    let verdict_id = record["id"].as_u64();
    let recovery = format!("{RECOVERY_MARKER_PREFIX}{sha} -->");
    for comment in comments.iter().filter(|c| c["id"].as_u64() > verdict_id) {
        let body = comment["body"].as_str().unwrap_or_default();
        if matches!(
            parse_record(body),
            Some(Record::Lease(holder) | Record::Released(holder))
                if matches!(holder.role, Role::Judge | Role::Doctor)
        ) {
            return Err("a later Judge or Doctor claim superseded this repair".into());
        }
        if body.lines().next() == Some(recovery.as_str()) {
            return Err(format!("CI recovery returned {sha} to the review queue"));
        }
    }
    Ok(record)
}

/// Verify workflow state from one uncached pull read before modifying a verdict.
/// Once resolved, use the full SHA so a later push sharing its prefix is refused.
fn verify_mutable_pr(
    repo: &str,
    pr: u64,
    expected: &str,
    root: &Path,
) -> Result<(String, Vec<String>), String> {
    let nonce = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let path = format!("repos/{repo}/pulls/{pr}?verify={nonce}");
    let pull = read_pull_path(&path, root).ok_or("could not verify the live PR state")?;
    if pull["state"].as_str() != Some("open") {
        return Err("the PR is not open".into());
    }
    let live = pull["head"]["sha"]
        .as_str()
        .filter(|sha| crate::merge_pr::sequence::is_full_sha(sha))
        .ok_or_else(|| format!("could not verify the live head against {expected}"))?;
    if !live.starts_with(expected) {
        return Err(format!("PR head moved from {expected} to {live}"));
    }
    let labels = gate::label_names(&pull["labels"]).ok_or("could not verify the live PR labels")?;
    if crate::work_finder::is_frozen(&labels)
        || crate::work_finder::is_operator_hold(&labels)
        || labels
            .iter()
            .any(|label| label.starts_with("loom:operator"))
    {
        return Err("the PR is frozen or held by the operator".into());
    }
    Ok((live.to_string(), labels))
}

fn add_labels(endpoint: &str, labels: &[&str], root: &Path) -> crate::cmd_out::CmdOutcome {
    let fields: Vec<String> = labels.iter().map(|l| format!("labels[]={l}")).collect();
    let mut args = vec!["api", "-X", "POST", endpoint];
    for field in &fields {
        args.extend(["-f", field]);
    }
    crate::script_helpers::gh_write("verdict.add_labels", &args, root, false)
}

fn remove_label(endpoint: &str, label: &str, root: &Path) {
    let path = format!("{endpoint}/{}", label.replace(':', "%3A"));
    let _ = crate::script_helpers::gh_write(
        "verdict.remove_label",
        &["api", "-X", "DELETE", &path],
        root,
        false,
    );
}

/// Keep the review actionable even when the forge acknowledges a lost write.
/// Leave any standing approval in place if we cannot verify a replacement queue.
fn withdraw_unconfirmed_approval(
    repo: &str,
    pr: u64,
    sha: &str,
    root: &Path,
) -> Result<(), String> {
    let endpoint = format!("repos/{repo}/issues/{pr}/labels");
    let queued = |labels: &[String]| labels.iter().any(|l| l == "loom:review-requested");
    for attempt in 0..VERIFY_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(VERIFY_RETRY_PAUSE);
        }
        let (_, mut labels) = verify_mutable_pr(repo, pr, sha, root)?;
        if !queued(&labels) {
            let _ = add_labels(&endpoint, &["loom:review-requested"], root);
            (_, labels) = verify_mutable_pr(repo, pr, sha, root)?;
        }
        if !queued(&labels) {
            continue;
        }
        if labels.iter().any(|l| l == "loom:pr") {
            remove_label(&endpoint, "loom:pr", root);
            (_, labels) = verify_mutable_pr(repo, pr, sha, root)?;
        }
        if queued(&labels) && !labels.iter().any(|l| l == "loom:pr") {
            return Ok(());
        }
    }
    Err("could not verify both the review queue and withdrawal of loom:pr".into())
}

/// How many times [`apply_labels`] reads the labels back before a mismatching
/// set is reported as a failed transition (#15185). The first read-back is
/// the #10605 verify; the extras re-issue the removals a lost DELETE left
/// behind, so a transiently lost write is healed inside the same verdict
/// transaction instead of exiting 8 for a human to repair.
const VERIFY_ATTEMPTS: usize = 3;
/// Pause between [`VERIFY_ATTEMPTS`]' read-backs, giving the forge a moment
/// to settle before the next read.
const VERIFY_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(400);

/// Apply the verdict's base label transition and verify that it held
/// (#10605, #15185). The verdict label lands first: a failure there leaves
/// the existing queue/claim labels in place, never a verdict with no label.
/// Each removal is then a lone REST `DELETE` whose individual result is not
/// consultable — a 404 is the documented no-op for a label the PR does not
/// carry, so success and a silently lost write look alike here. What decides
/// is the read-back loop: [`read_labels_uncached`] names every removal still
/// present, those `DELETE`s are re-issued and the labels re-read, and only a
/// read-back that matches [`gate::transition`] is a pass. After
/// [`VERIFY_ATTEMPTS`] attempts the mismatching problems are returned —
/// `post-verdict.sh` turns them into its exit 8 with the repair command, so
/// a transition can no longer end as a silent exit 0 with a
/// self-contradictory label set.
fn apply_labels(
    pr: u64,
    repo: &str,
    kind: VerdictKind,
    sha: &str,
    root: &Path,
    repair: bool,
    posted_comment_id: Option<u64>,
) -> Result<(), Vec<String>> {
    let pin = if repair || posted_comment_id.is_some() {
        match repair_pin(repo, pr, kind, sha, root, posted_comment_id) {
            Ok(id) => Some(id),
            Err(reason) => {
                println!("{} UNCHANGED", gate::LABELS_SENTINEL);
                return Err(vec![reason]);
            }
        }
    } else {
        None
    };
    let mut wrote = false;
    let mut result = write_label_transition(pr, repo, kind, sha, root, pin, &mut wrote);
    if let (true, Some(old), Err(problems)) = (wrote, pin, &mut result) {
        if let Err(why) = restore_repair_winner(repo, pr, sha, root, kind, old) {
            problems.push(why);
        }
    }
    result
}

fn repair_pin(
    repo: &str,
    pr: u64,
    kind: VerdictKind,
    sha: &str,
    root: &Path,
    expected_id: Option<u64>,
) -> Result<u64, String> {
    let records = repair_comments(repo, pr, root)?;
    let record = current_repair_record(&records, kind, sha)?;
    let id = record["id"]
        .as_u64()
        .ok_or("the verdict has no comment ID")?;
    if expected_id.is_some_and(|expected| expected != id) {
        return Err("a different verdict superseded this repair".into());
    }
    Ok(id)
}

/// A rival can finish between the check and the DELETE. If a repair already
/// wrote, reapply the newer verdict through the same fenced transition.
fn restore_repair_winner(
    repo: &str,
    pr: u64,
    sha: &str,
    root: &Path,
    old_kind: VerdictKind,
    old_id: u64,
) -> Result<(), String> {
    let records = repair_comments(repo, pr, root)?;
    let winner = opposite_of(old_kind);
    let (marker, record) = gate::latest_marker_record_for(&records, sha)
        .ok_or("could not verify the verdict after the partial repair")?;
    let Some(id) = record["id"].as_u64().filter(|id| *id > old_id) else {
        return Ok(());
    };
    if marker.verdict != winner
        || (winner == VerdictKind::Approved
            && gate::independent::approval_pending(record["body"].as_str().unwrap_or_default()))
    {
        return Ok(());
    }
    let mut wrote = false;
    write_label_transition(pr, repo, winner, sha, root, Some(id), &mut wrote)
        .map_err(|problems| format!("could not restore the newer verdict: {}", problems.join("; ")))
}

fn write_label_transition(
    pr: u64,
    repo: &str,
    kind: VerdictKind,
    sha: &str,
    root: &Path,
    repair_id: Option<u64>,
    wrote: &mut bool,
) -> Result<(), Vec<String>> {
    // The issue-label API has no expected-head parameter. Fence each mutation
    // and the successful read-back, including after a lost DELETE is retried.
    let check = || {
        if repair_id.is_some() {
            repair_pin(repo, pr, kind, sha, root, repair_id).map_err(|e| vec![e])?;
        }
        verify_mutable_pr(repo, pr, sha, root)
            .map(|_| ())
            .map_err(|e| vec![e])
    };
    let (add, remove) = gate::transition(kind);
    let base = format!("repos/{repo}/issues/{pr}/labels");
    let before = if has_ambient_context() {
        read_labels_uncached(repo, pr, root)
    } else {
        None
    };
    // Add first: a failure after this point leaves the verdict label on,
    // never a verdict with no label (#10605).
    // Never delete the source/claim labels unless the add landed: a failed
    // POST followed by the DELETEs would drop the PR out of its queue with
    // no verdict label to replace it.
    if let Err(e) = check() {
        println!("{} UNCHANGED", gate::LABELS_SENTINEL);
        return Err(e);
    }
    let add_result = add_labels(&base, add, root);
    if !add_result.succeeded() {
        let error = add_result.stderr_trimmed();
        let status = crate::gh_invocation::accounting::stderr_status(&error)
            .or_else(|| error.trim().strip_prefix("HTTP ")?.parse().ok());
        *wrote = !matches!(status, Some(400 | 401 | 403 | 404 | 405 | 410 | 422 | 429));
        if !*wrote {
            println!("{} UNCHANGED", gate::LABELS_SENTINEL);
        }
        return Err(vec![format!(
            "the {} label could not be added; the existing queue/claim labels were left in place",
            kind.marker_token()
        )]);
    }
    *wrote = true;
    // A DELETE of a label the PR does not carry is a 404; the read-back below
    // is what decides success, so the individual results are not consulted.
    let mut problems = Vec::new();
    for attempt in 0..VERIFY_ATTEMPTS {
        for l in remove {
            check()?;
            remove_label(&base, l, root);
        }
        if attempt > 0 {
            std::thread::sleep(VERIFY_RETRY_PAUSE);
        }
        problems = match read_labels_uncached(repo, pr, root) {
            Some(labels) => {
                if let Some(before) = &before {
                    let has = |state: &[String], l: &str| state.iter().any(|name| name == l);
                    let added = add
                        .iter()
                        .copied()
                        .filter(|l| !has(before, l) && has(&labels, l))
                        .map(str::to_owned)
                        .collect();
                    let removed = remove
                        .iter()
                        .copied()
                        .filter(|l| has(before, l) && !has(&labels, l))
                        .map(str::to_owned)
                        .collect();
                    record_labels(pr, added, removed);
                }
                gate::label_problems(kind, &labels)
            }
            None => vec!["the labels could not be re-read to verify the transition".to_string()],
        };
        if problems.is_empty() {
            return check();
        }
    }
    Err(problems)
}

/// Whether a `gh` failure is an authentication refusal: the session
/// credential expired mid-step (#14165). Matched on the forge's own status
/// spelling, not a bare `401`, so a PR number in an unrelated message cannot
/// class itself as a credential failure.
fn is_github_auth(out: &crate::cmd_out::CmdOutcome) -> bool {
    let stderr = out.stderr_trimmed();
    stderr.contains("HTTP 401") || stderr.contains("status: 401") || stderr.contains("status 401")
}

/// [`crate::doctor_handback::Forge`] over REST (`gh api`, uncached).
struct GhHandback<'a> {
    repo: String,
    pr: u64,
    labels: String,
    observed_labels: Option<Vec<String>>,
    pull: String,
    root: &'a Path,
    held_gh: std::path::PathBuf,
    /// The claim's `--watch-pid`, so the held route resolves the claim's lease
    /// identity even when the session PID is not exported.
    watch_pid: Option<u32>,
    /// #14165: which forge call failed and why (a 401 classed as
    /// `[github_auth]`), so a `FAILED` outcome names the call instead of a
    /// generic "could not be read".
    failure: Option<String>,
    /// The pushed head the hand-back's logic confirmed from a read (#16102):
    /// what the Doctor route journals, as the head of a hand-back that held
    /// or of one that then answered `FAILED` (#17555, [`journal_handback`]).
    confirmed_head: Option<String>,
    cycle_grant_id: Option<u64>,
}

pub(crate) mod held_review;

#[cfg(test)]
mod contained_handback_tests;

impl GhHandback<'_> {
    fn label_applied(&mut self, label: &str, added: bool) {
        let Some(labels) = &mut self.observed_labels else {
            return;
        };
        let present = labels.iter().any(|l| l == label);
        if added && !present {
            labels.push(label.to_owned());
            record_labels(self.pr, vec![label.to_owned()], vec![]);
        } else if !added && present {
            labels.retain(|l| l != label);
            record_labels(self.pr, vec![], vec![label.to_owned()]);
        }
    }

    /// Record a named forge-call failure (#14165).
    fn note(&mut self, call: &str, out: &crate::cmd_out::CmdOutcome) {
        let mut why = out.failure_reason(call);
        if is_github_auth(out) {
            why.push_str(" [github_auth]");
        }
        self.failure = Some(why);
    }
}

impl crate::doctor_handback::Forge for GhHandback<'_> {
    fn record_grant_head(&mut self, head: &str) -> Result<(), String> {
        if let Some(grant) = self.cycle_grant_id {
            self.record_cycle_handback(grant, head)?;
        }
        Ok(())
    }

    fn held_approval(&mut self, expected_head: &str) -> Option<crate::doctor_handback::Outcome> {
        held_review::doctor(self, expected_head)
    }

    fn read(&mut self) -> Option<crate::doctor_handback::Snapshot> {
        // One `pulls/{n}` read carries both labels and head, so they agree.
        let out = crate::script_helpers::gh_read(
            "verdict.handback_read",
            &["api", &self.pull],
            self.root,
            false,
        );
        if !out.succeeded() {
            self.note("pull read (labels+head)", &out);
            return None;
        }
        let doc = match serde_json::from_slice::<Value>(&out.ok_output()?.stdout) {
            Ok(doc) => doc,
            Err(_) => {
                self.failure =
                    Some("pull read (labels+head): the body could not be parsed as JSON".into());
                return None;
            }
        };
        match crate::doctor_handback::snapshot_from_pull(&doc) {
            Some(s) => {
                self.observed_labels = Some(s.labels.clone());
                Some(s)
            }
            None => {
                self.failure = Some(
                    "pull read (labels+head): the head SHA or labels were absent from the body"
                        .into(),
                );
                None
            }
        }
    }
    fn pushed_head(&mut self, head: &str) {
        self.confirmed_head = Some(head.to_string());
    }
    fn add(&mut self, label: &str) -> bool {
        let field = format!("labels[]={label}");
        let argv = ["api", "-X", "POST", &self.labels, "-f", &field];
        let out = crate::script_helpers::gh_write("verdict.handback_add", &argv, self.root, false);
        if out.succeeded() {
            self.label_applied(label, true);
        } else {
            self.note(&format!("label add {label}"), &out);
        }
        out.succeeded()
    }
    fn remove(&mut self, label: &str) -> bool {
        let path = format!("{}/{}", self.labels, label.replace(':', "%3A"));
        let out = crate::script_helpers::gh_write(
            "verdict.handback_remove",
            &["api", "-X", "DELETE", &path],
            self.root,
            false,
        );
        if out.succeeded() {
            self.label_applied(label, false);
        } else {
            self.note(&format!("label remove {label}"), &out);
        }
        out.succeeded()
    }
    fn rejected_at(&mut self, head: &str) -> Option<bool> {
        let comments = match crate::comment_trust::records::fetch_trusted_comments(
            &self.repo,
            &self.pr.to_string(),
            self.root,
            false,
        ) {
            Some(c) => c,
            None => {
                self.failure = Some(
                    "the trusted-comment read for the rejection check failed (retried, \
                         per-call deadline 30s)"
                        .into(),
                );
                return None;
            }
        };
        Some(gate::count_markers(&comments, head, VerdictKind::ChangesRequested) > 0)
    }
    fn rejected_precedes_claim(&mut self, head: &str) -> Option<bool> {
        let comments = match crate::comment_trust::records::fetch_trusted_comments(
            &self.repo,
            &self.pr.to_string(),
            self.root,
            false,
        ) {
            Some(c) => c,
            None => {
                self.failure = Some(
                    "the trusted-comment read for the rejection claim-time check failed \
                         (retried, per-call deadline 30s)"
                        .into(),
                );
                return None;
            }
        };
        let gh_bin = crate::gh_invocation::gh_bin();
        let claimed_at = crate::claim_reconciliation::forge::fetch_claim_labeled_at(
            Path::new(&gh_bin),
            self.root,
            u32::try_from(self.pr).ok()?,
            crate::doctor_handback::CLAIM,
        )?;
        crate::doctor_handback::rejection_precedes_claim(&comments, head, claimed_at)
    }
}

/// #14165: the per-PR lock must not outlive a terminated hand-back. The
/// holder's path is published here — leaked, because the signal handler reads
/// it without any lock — the moment the lock is taken; a SIGTERM/SIGINT
/// removes the directory, restores the default disposition and re-raises, so
/// the caller still sees the signal's exit status rather than a clean one.
static HELD_LOCK: std::sync::atomic::AtomicPtr<std::ffi::c_char> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Publish the held lock's path for the signal path (#14165).
fn publish_held_lock(path: &Path) {
    if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
        HELD_LOCK.store(
            Box::into_raw(c.into_boxed_c_str()).cast(),
            std::sync::atomic::Ordering::Release,
        );
    }
}

/// Retract the published path. Called *before* the normal-path release, so a
/// signal landing in between can at worst skip one release (the stale reap
/// covers it), never delete a successor's freshly acquired lock.
fn unpublish_held_lock() {
    HELD_LOCK.store(std::ptr::null_mut(), std::sync::atomic::Ordering::Release);
}

/// Remove the published lock directory. The body the signal handler runs —
/// async-signal-safe (one atomic load and `rmdir`), so no locks are taken.
fn release_held_lock() {
    let p = HELD_LOCK.load(std::sync::atomic::Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: the pointer is a leaked CString published by
        // `publish_held_lock`; `rmdir` only reads it.
        unsafe { libc::rmdir(p) };
    }
}

#[cfg(unix)]
extern "C" fn on_termination(sig: libc::c_int) {
    release_held_lock();
    // SAFETY: restore the default disposition, then re-raise, so the exit
    // status reflects the signal the caller sent.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Catch SIGTERM/SIGINT for the hand-back's lifetime (#14165).
fn install_termination_release() {
    #[cfg(unix)]
    for sig in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only touches the atomic-published path and
        // async-signal-safe syscalls.
        if unsafe { libc::signal(sig, on_termination as *const () as libc::sighandler_t) }
            == libc::SIG_ERR
        {
            return;
        }
    }
}

/// #14165: `true` once the answer line is about to print, so the deadline
/// watchdog never races a completing hand-back into a second line.
static ANSWERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Fail the verb inside its own budget (#14165): a watchdog thread prints the
/// named deadline line and exits when the hand-back has not answered within
/// the budget, instead of leaving a caller's shorter wrapper to kill it
/// silently mid-write. Default 300 s.
fn arm_deadline_watchdog(deadline_secs: Option<u64>) {
    use crate::doctor_handback as hb;
    let secs = deadline_secs.unwrap_or(300);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(secs));
        if ANSWERED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        release_held_lock();
        println!("{}", hb::deadline_exceeded_line(secs));
        std::process::exit(hb::EXIT_FAILED);
    });
}

/// Journal the outcome and any confirmed pushed head independently (#17555).
/// A race or a failed label check can still confirm the SHA. A same-SHA
/// hand-back (#13936) has no repaired head to name. `--recover-held` runs on
/// behalf of the staleness guard outside the Doctor step.
pub(crate) fn journal_handback(
    pr: u64,
    outcome: &crate::doctor_handback::Outcome,
    confirmed_head: Option<&str>,
    recover_held: bool,
) {
    use crate::doctor_handback::Outcome;
    use crate::observability::pick_journal;
    if recover_held {
        return;
    }
    let action = match outcome {
        Outcome::HandedBack | Outcome::HeldReview | Outcome::AlreadyAdvanced(_) => {
            pick_journal::HANDBACK_SUCCEEDED_ACTION
        }
        Outcome::Raced(_) => pick_journal::HANDBACK_RACED_ACTION,
        Outcome::Failed(_) if confirmed_head.is_some() => pick_journal::HANDBACK_FAILED_ACTION,
        _ => return,
    };
    pick_journal::record_handback(pr, action, confirmed_head);
}

/// `forge doctor-handback` (#9388). Held under the per-PR verdict lock so a
/// same-host `post-verdict.sh` cannot interleave; the re-read covers other hosts.
/// Self-bounded (#14165): every forge call has a per-call deadline, the lock
/// wait is bounded, and the whole run answers within `--deadline-secs`.
pub(crate) fn doctor_handback(
    pr: u64,
    repo: Option<&str>,
    expected_head: &str,
    deadline_secs: Option<u64>,
    recover_held: bool,
    watch_pid: Option<u32>,
    cycle_grant_id: Option<u64>,
) -> Result<()> {
    use crate::doctor_handback as hb;
    if expected_head.trim().is_empty() {
        eprintln!("forge doctor-handback: --expected-head-sha must be the SHA you pushed");
        std::process::exit(2)
    }
    let cwd = std::env::current_dir()?;
    let repo = match crate::write_scope::may_write_from(&cwd, repo) {
        crate::write_scope::Verdict::Allow(nwo) => nwo,
        crate::write_scope::Verdict::Deny(why) => {
            println!("{} FAILED may not write: {why}", hb::SENTINEL);
            std::process::exit(hb::EXIT_FAILED)
        }
    };
    let invoking = super::forge_identity_cmd::workspace();
    let root = crate::role_runner::ratification_policy::target_workspace(&invoking, &repo)
        .unwrap_or_else(|why| {
            println!("{} FAILED the review workspace could not be resolved: {why:#}", hb::SENTINEL);
            std::process::exit(hb::EXIT_FAILED)
        });
    if root != invoking {
        // The target checkout can select a different writer credential.
        if let crate::write_scope::Verdict::Deny(why) =
            crate::write_scope::may_write_from(&root, Some(&repo))
        {
            println!("{} FAILED may not write from the review workspace: {why}", hb::SENTINEL);
            std::process::exit(hb::EXIT_FAILED);
        }
    }
    install_termination_release();
    arm_deadline_watchdog(deadline_secs);
    let outcome = handback_under_lock(
        &Handback {
            pr,
            expected_head,
            deadline_secs,
            recover_held,
            watch_pid,
            cycle_grant_id,
        },
        &repo,
        &root,
    );
    ANSWERED.store(true, std::sync::atomic::Ordering::SeqCst);
    let (line, code) = outcome.render();
    println!("{line}");
    std::process::exit(code)
}

/// One hand-back invocation, as [`doctor_handback`] parsed it.
struct Handback<'a> {
    pr: u64,
    expected_head: &'a str,
    deadline_secs: Option<u64>,
    recover_held: bool,
    watch_pid: Option<u32>,
    cycle_grant_id: Option<u64>,
}

/// The hand-back under the per-PR verdict lock, as an outcome the caller
/// prints and exits with ([`doctor_handback`]). Split off so a test can run
/// the real lock, grant and label path in a child process and read the answer
/// (#17921).
fn handback_under_lock(
    handback: &Handback<'_>,
    repo: &str,
    root: &Path,
) -> crate::doctor_handback::Outcome {
    use crate::doctor_handback as hb;
    let Handback {
        pr,
        expected_head,
        deadline_secs,
        recover_held,
        watch_pid,
        cycle_grant_id,
    } = *handback;
    let lock = lock_path(pr, repo);
    let env_wait = std::env::var("LOOM_VERDICT_LOCK_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(90);
    // Bound the lock wait by the overall budget (#14165): waiting past it can
    // only end in the watchdog's exit, which names less than this refusal does.
    let wait = std::time::Duration::from_secs(deadline_secs.unwrap_or(300))
        .min(std::time::Duration::from_secs(env_wait));
    match acquire_lock(&lock, wait) {
        Ok(()) => {
            publish_held_lock(&lock);
            let mut forge = GhHandback::new(repo.to_owned(), pr, root);
            forge.watch_pid = watch_pid;
            forge.cycle_grant_id = cycle_grant_id;
            let outcome = if recover_held {
                held_review::recover_cli(&mut forge, expected_head)
            } else {
                hb::run(&mut forge, expected_head)
            };
            unpublish_held_lock();
            let _ = std::fs::remove_dir(&lock);
            let outcome = match (outcome, forge.failure) {
                (hb::Outcome::Failed(why), Some(named)) => {
                    hb::Outcome::Failed(format!("{why}; {named}"))
                }
                (outcome, _) => outcome,
            };
            journal_handback(pr, &outcome, forge.confirmed_head.as_deref(), recover_held);
            outcome
        }
        Err(LockError::Held(holder_age)) => hb::lock_held_outcome(pr, holder_age, wait),
        Err(LockError::Unavailable(err)) => hb::lock_unavailable_outcome(pr, &lock, &err),
    }
}

/// The lock directory for one PR (`owner/name` flattened, so it is one path
/// component). Its root is [`crate::doctor_handback::VERDICT_LOCK_DIR_ENV`],
/// else `$HOME/.loom/locks/post-verdict`.
fn lock_path(pr: u64, repo: &str) -> std::path::PathBuf {
    use crate::doctor_handback::VERDICT_LOCK_DIR_ENV;
    let base = std::env::var_os(VERDICT_LOCK_DIR_ENV).map_or_else(
        || {
            Path::new(&std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into()))
                .join(".loom/locks/post-verdict")
        },
        Into::into,
    );
    base.join(format!("{}-{pr}", repo.replace('/', "_")))
}

/// Why [`acquire_lock`] refused.
#[derive(Debug)]
enum LockError {
    /// Another verdict holds the lock; carries the held directory's age when it
    /// could be read (#14165).
    Held(Option<std::time::Duration>),
    /// The lock directory cannot be created at all (read-only filesystem,
    /// permission denied, a parent that is not a directory): waiting cannot
    /// help, so this is reported at once and never as contention (#14617).
    Unavailable(std::io::Error),
}

/// Take the lock: `mkdir` is the atomic step. A holder that never released
/// (crashed) is reaped once its directory is older than [`LOCK_STALE`].
/// `Err(Held(age))` names the contention refusal for the caller's message
/// (#14165); `Err(Unavailable(e))` is a lock that could never be taken, refused
/// without waiting (#14617).
fn acquire_lock(dir: &Path, wait: std::time::Duration) -> Result<(), LockError> {
    const LOCK_STALE: std::time::Duration = std::time::Duration::from_secs(300);
    if let Some(parent) = dir.parent() {
        // Another verdict may create the parent first; only a parent that is
        // still missing afterwards makes the lock unavailable.
        if let Err(err) = std::fs::create_dir_all(parent) {
            if !parent.is_dir() {
                return Err(LockError::Unavailable(err));
            }
        }
    }
    let deadline = std::time::Instant::now() + wait;
    loop {
        match std::fs::create_dir(dir) {
            Ok(()) => return Ok(()),
            // The only contention signal: someone else's lock is there.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(LockError::Unavailable(err)),
        }
        let age = std::fs::metadata(dir)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_some_and(|age| age > LOCK_STALE) {
            let _ = std::fs::remove_dir(dir);
            continue;
        }
        if std::time::Instant::now() >= deadline {
            return Err(LockError::Held(age));
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// `forge verdict-lock`.
pub(crate) fn verdict_lock(action: &str, pr: u64, repo: &str) -> Result<()> {
    let dir = lock_path(pr, repo);
    match action {
        "acquire" => {
            let wait = std::env::var("LOOM_VERDICT_LOCK_WAIT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(90);
            match acquire_lock(&dir, std::time::Duration::from_secs(wait)) {
                Ok(()) => Ok(()),
                Err(LockError::Held(holder_age)) => {
                    let age = holder_age.map_or_else(
                        || "an unknown age".to_string(),
                        |a| format!("{:.0}s", a.as_secs_f32()),
                    );
                    eprintln!(
                        "forge verdict-lock: lock held (holder age {age}); could not take {} \
                         within {wait}s; another verdict on PR #{pr} is in flight",
                        dir.display()
                    );
                    std::process::exit(9)
                }
                Err(LockError::Unavailable(err)) => {
                    eprintln!(
                        "forge verdict-lock: cannot create the lock directory {}: {err}; no other \
                         verdict holds it, so waiting would not help (set {} to a writable \
                         directory)",
                        dir.display(),
                        crate::doctor_handback::VERDICT_LOCK_DIR_ENV
                    );
                    std::process::exit(1)
                }
            }
        }
        "release" => {
            let _ = std::fs::remove_dir(&dir);
            Ok(())
        }
        other => {
            eprintln!("forge verdict-lock: action must be acquire or release, got {other:?}");
            std::process::exit(2)
        }
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_held_lock_is_refused_until_released() {
        let dir = std::env::temp_dir().join(format!("loom-vlock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lock = dir.join("owner_repo-1");
        assert!(acquire_lock(&lock, Duration::from_millis(0)).is_ok());
        assert!(
            acquire_lock(&lock, Duration::from_millis(300)).is_err(),
            "held: second caller times out"
        );
        std::fs::remove_dir(&lock).unwrap();
        assert!(acquire_lock(&lock, Duration::from_millis(0)).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_lock_names_the_holders_age() {
        let lock = std::env::temp_dir().join(format!("loom-vlock-age-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&lock);
        std::fs::create_dir(&lock).unwrap();
        match acquire_lock(&lock, Duration::from_millis(0)) {
            Err(LockError::Held(Some(age))) => {
                assert!(age.as_nanos() > 0, "the holder's age must be reported");
            }
            other => panic!("a held lock must refuse with its age, got {other:?}"),
        }
        std::fs::remove_dir(&lock).unwrap();
    }

    #[test]
    fn an_uncreatable_lock_parent_is_refused_at_once_not_as_contention() {
        // A parent beneath a regular file fails portably (ENOTDIR) and does not
        // depend on the test user's privileges (#14617).
        let file = std::env::temp_dir().join(format!("loom-vlock-file-{}", std::process::id()));
        std::fs::write(&file, b"not a directory").unwrap();
        let lock = file.join("locks").join("owner_repo-1");
        let started = std::time::Instant::now();
        let outcome = acquire_lock(&lock, Duration::from_secs(30));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "an unavailable lock must not wait out the contention deadline"
        );
        match outcome {
            Err(LockError::Unavailable(err)) => {
                let (line, code) =
                    crate::doctor_handback::lock_unavailable_outcome(9, &lock, &err).render();
                assert_eq!(code, crate::doctor_handback::EXIT_FAILED);
                assert!(line.contains("owner_repo-1"), "the path must be named: {line}");
                assert!(line.contains(&err.to_string()), "the OS error must be named: {line}");
                assert!(!line.contains("lock held"), "not contention wording: {line}");
            }
            other => panic!("an uncreatable parent must be Unavailable, got {other:?}"),
        }
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_termination_signal_releases_the_held_lock() {
        let lock = std::env::temp_dir().join(format!("loom-vlock-sig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&lock);
        std::fs::create_dir(&lock).unwrap();
        publish_held_lock(&lock);
        // The handler's body, exactly as a SIGTERM would run it (#14165).
        release_held_lock();
        assert!(!lock.exists(), "the held lock must be gone after the signal path");
        // Unpublished, a later signal must remove nothing — not even a
        // successor's lock at the same path.
        std::fs::create_dir(&lock).unwrap();
        unpublish_held_lock();
        release_held_lock();
        assert!(lock.exists(), "an unpublished path must not be removed");
        std::fs::remove_dir(&lock).unwrap();
    }

    /// A `gh` that died with a 401, the shape an expired session credential
    /// produces mid-step (#14165).
    fn gh_401() -> crate::cmd_out::CmdOutcome {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "echo 'gh: HTTP 401: Bad credentials' >&2; exit 1"])
            .stdin(std::process::Stdio::null());
        crate::cmd_out::run_command(cmd, Duration::from_secs(10))
    }

    #[test]
    fn a_401_is_classified_as_github_auth_and_names_the_call() {
        let tmp = std::env::temp_dir();
        let out = gh_401();
        assert!(is_github_auth(&out), "an HTTP 401 must class as github_auth");
        let mut forge = GhHandback::new("owner/name".into(), 1, &tmp);
        forge.note("pull read (labels+head)", &out);
        let named = forge.failure.expect("the failure must be recorded");
        assert!(named.contains("pull read"), "the failing call must be named: {named}");
        assert!(named.contains("[github_auth]"), "a 401 must be classed: {named}");
        // A bare 401 inside an unrelated message must NOT class (#4013 say).
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "echo 'PR #4013 not found' >&2; exit 1"])
            .stdin(std::process::Stdio::null());
        let other = crate::cmd_out::run_command(cmd, Duration::from_secs(10));
        assert!(!is_github_auth(&other), "a PR number is not a credential refusal");
    }

    #[test]
    fn the_lock_wait_and_deadline_reasons_render() {
        let (line, code) = crate::doctor_handback::lock_held_outcome(
            7,
            Some(Duration::from_secs(41)),
            Duration::from_secs(90),
        )
        .render();
        assert_eq!(code, crate::doctor_handback::EXIT_FAILED);
        assert!(line.contains("lock held"), "{line}");
        assert!(line.contains("41s"), "the holder's age must be named: {line}");
        assert!(line.contains("90s"), "{line}");
        let line = crate::doctor_handback::deadline_exceeded_line(300);
        assert!(line.starts_with(crate::doctor_handback::SENTINEL), "{line}");
        assert!(line.contains("deadline of 300s"), "{line}");
    }
}

#[cfg(test)]
mod handback_journal_tests {
    use super::*;
    use crate::doctor_handback::Outcome;
    use crate::observability::pick_journal::{self, JournalEntry};

    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";

    fn journaled(f: impl FnOnce()) -> Vec<JournalEntry> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        pick_journal::set_test_journal(Some(path.clone()));
        f();
        pick_journal::set_test_journal(None);
        pick_journal::parse(&std::fs::read_to_string(&path).unwrap_or_default())
    }

    #[test]
    fn a_hand_back_journals_its_outcome_and_optional_head() {
        for (outcome, action, head) in [
            (Outcome::HandedBack, "handback_succeeded", Some(HEAD)),
            (Outcome::HeldReview, "handback_succeeded", Some(HEAD)),
            (
                Outcome::AlreadyAdvanced(vec!["loom:review-requested".into()]),
                "handback_succeeded",
                Some(HEAD),
            ),
            (Outcome::HandedBack, "handback_succeeded", None),
            (Outcome::Raced(vec!["loom:pr".into()]), "handback_raced", Some(HEAD)),
            (Outcome::Raced(vec!["loom:changes-requested".into()]), "handback_raced", None),
        ] {
            let entries = journaled(|| journal_handback(7, &outcome, head, false));
            assert!(
                matches!(
                    entries.as_slice(),
                    [JournalEntry::Applied { number: 7, is_pr: true, action: recorded, by, head_sha, .. }]
                        if recorded == action && by == "doctor-handback" && head_sha.as_deref() == head
                ),
                "{outcome:?}: {entries:?}"
            );
        }
    }

    /// #17555: a `FAILED` that came after the re-read confirmed the pushed
    /// head keeps that head, under its own action — never as a hand-back
    /// that held. A `FAILED` that confirmed none (a held lock, an unreadable
    /// PR, a same-SHA hand-back) has none to keep.
    #[test]
    fn a_failed_hand_back_journals_the_head_it_confirmed_under_its_own_action() {
        let failed =
            Outcome::Failed("the hand-back did not hold: still carries loom:treating".into());
        let entries = journaled(|| journal_handback(7, &failed, Some(HEAD), false));
        assert!(
            matches!(
                entries.as_slice(),
                [JournalEntry::Applied { number: 7, is_pr: true, action, by, head_sha: Some(sha), .. }]
                    if action == "handback_failed" && by == "doctor-handback" && sha == HEAD
            ),
            "{entries:?}"
        );
        let entries = journaled(|| journal_handback(7, &failed, None, false));
        assert!(entries.is_empty(), "{entries:?}");
    }

    #[test]
    fn nothing_else_journals_a_hand_back() {
        // Stood down before, or without, a head it confirmed as the pushed one.
        for outcome in [
            Outcome::NoHeldReview,
            Outcome::ClaimLost,
            Outcome::HeadMoved(HEAD.into()),
        ] {
            for head in [Some(HEAD), None] {
                let entries = journaled(|| journal_handback(7, &outcome, head, false));
                assert!(entries.is_empty(), "{outcome:?} {head:?}: {entries:?}");
            }
        }
        // The staleness guard's `--recover-held` runs outside any Doctor step.
        for outcome in [
            Outcome::HandedBack,
            Outcome::HeldReview,
            Outcome::Failed("interrupted".into()),
        ] {
            let entries = journaled(|| journal_handback(7, &outcome, Some(HEAD), true));
            assert!(entries.is_empty(), "{outcome:?}: {entries:?}");
        }
    }
}

#[cfg(test)]
mod labels_verify_tests {
    use super::*;
    use serial_test::serial;

    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    const MOVED: &str = "ed058db8c14e7dd4e87bf17efb554bca0d57c05b";

    /// A stateful fake forge for the label transition (#15185): one `gh`
    /// whose `state` file holds the PR's label names, updated by the POST and
    /// by every DELETE that is not scenario-dropped. A dropped DELETE exits
    /// 0 with the state untouched — a write silently lost in flight, exactly
    /// the shape the incident's timeline shows (no `unlabeled` event, the
    /// label still on the PR, the caller none the wiser).
    fn fake_gh(dir: &Path) -> std::path::PathBuf {
        let bin = dir.join("fake-gh.sh");
        std::fs::write(
            &bin,
            r#"#!/usr/bin/env bash
D="${LOOM_LABELS_FAKE_DIR:?}"
printf '%s\n' "$*" >> "$D/gh.log"
labels_json() {
  printf '['
  first=1
  while IFS= read -r l; do
    (( first )) || printf ','
    first=0
    printf '{"name":"%s"}' "$l"
  done < "$D/state"
  printf ']'
}
if [[ "$*" == *"repos/o/r/pulls/7?verify="* ]]; then
  printf '{"state":"open","head":{"sha":"%s"},"labels":' "$(cat "$D/head")"
  labels_json
  printf '}\n'
  exit 0
fi
if [[ "$*" == *" -X POST repos/o/r/issues/7/labels"* ]]; then
  [[ -f "$D/post-fail" ]] && { echo "HTTP 502" >&2; exit 1; }
  prev=""
  for a in "$@"; do
    if [[ "$prev" == "-f" && "$a" == "labels[]="* ]]; then
      l="${a#labels[]=}"
      grep -Fxq "$l" "$D/state" 2>/dev/null || printf '%s\n' "$l" >> "$D/state"
    fi
    prev="$a"
  done
  echo '{}'
  exit 0
fi
if [[ "$*" == *" -X DELETE repos/o/r/issues/7/labels/"* ]]; then
  label="$(printf '%s' "$*" | sed -e 's#.*/labels/##' -e 's/%3A/:/g')"
  if [[ "$label" == "loom:review-requested" ]]; then
    if [[ -f "$D/drop-review-requested-always" ]]; then exit 0; fi
    if [[ -f "$D/drop-review-requested-once" && ! -f "$D/dropped" ]]; then
      touch "$D/dropped"
      exit 0
    fi
  fi
  grep -Fxv "$label" "$D/state" > "$D/state.t" 2>/dev/null && mv "$D/state.t" "$D/state"
  exit 0
fi
if [[ "$*" == *"repos/o/r/issues/7/labels?per_page=100&verify="* ]]; then
  if [[ -f "$D/dropped" && -f "$D/push-on-readback" ]]; then
    mv "$D/push-on-readback" "$D/head"
  fi
  [[ -f "$D/labels-read-fail" ]] && { echo "HTTP 502" >&2; exit 1; }
  labels_json
  exit 0
fi
echo "fake-gh: no route for: $*" 1>&2
exit 1
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// The incident's pre-state: queued for review, under review.
    fn fixture(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join(name);
        std::fs::create_dir(&fake).unwrap();
        std::fs::write(fake.join("state"), "loom:review-requested\nloom:reviewing\n").unwrap();
        std::fs::write(fake.join("head"), HEAD).unwrap();
        let gh = fake_gh(&fake);
        std::env::set_var("LOOM_GH_BIN", &gh);
        std::env::set_var("LOOM_LABELS_FAKE_DIR", &fake);
        (dir, fake)
    }

    fn teardown(_fake: &Path) {
        std::env::remove_var("LOOM_GH_BIN");
        std::env::remove_var("LOOM_LABELS_FAKE_DIR");
    }

    fn log(fake: &Path) -> String {
        std::fs::read_to_string(fake.join("gh.log")).unwrap_or_default()
    }

    fn deletions_of(fake: &Path, label: &str) -> usize {
        log(fake)
            .lines()
            .filter(|l| l.contains("-X DELETE") && l.contains(&format!("labels/{label}")))
            .count()
    }

    #[test]
    #[serial(loom_config_env)]
    fn a_lost_delete_is_healed_inside_the_transaction() {
        let (dir, fake) = fixture("heal");
        std::fs::write(fake.join("drop-review-requested-once"), "").unwrap();
        let out = apply_labels(7, "o/r", VerdictKind::Approved, HEAD, dir.path(), false, None);
        teardown(&fake);
        assert!(out.is_ok(), "{out:?}");
        let state = std::fs::read_to_string(fake.join("state")).unwrap();
        assert_eq!(state, "loom:pr\n", "the transition held on the forge");
        assert!(
            deletions_of(&fake, "loom%3Areview-requested") >= 2,
            "the lost DELETE was re-issued: {}",
            log(&fake)
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn a_push_before_the_retry_preserves_the_new_heads_queue_label() {
        let (dir, fake) = fixture("retry-after-push");
        std::fs::write(fake.join("drop-review-requested-once"), "").unwrap();
        std::fs::write(fake.join("push-on-readback"), MOVED).unwrap();
        let out = apply_labels(7, "o/r", VerdictKind::Approved, HEAD, dir.path(), false, None);
        teardown(&fake);
        assert!(out.unwrap_err().join(" ").contains(MOVED));
        assert_eq!(deletions_of(&fake, "loom%3Areview-requested"), 1);
        assert!(std::fs::read_to_string(fake.join("state"))
            .unwrap()
            .contains("loom:review-requested"));
    }

    #[test]
    #[serial(loom_config_env)]
    fn an_unreadable_or_moved_head_refuses_the_first_label_write() {
        let (dir, fake) = fixture("unverified");
        for live in ["", "846ed44", MOVED] {
            std::fs::write(fake.join("head"), live).unwrap();
            assert!(apply_labels(
                7,
                "o/r",
                VerdictKind::ChangesRequested,
                HEAD,
                dir.path(),
                false,
                None
            )
            .is_err());
        }
        teardown(&fake);
        assert!(!log(&fake).contains("-X "), "no label mutations: {}", log(&fake));
    }

    #[test]
    #[serial(loom_config_env)]
    fn a_never_converging_transition_fails_loudly() {
        let (dir, fake) = fixture("stuck");
        std::fs::write(fake.join("drop-review-requested-always"), "").unwrap();
        let out = apply_labels(7, "o/r", VerdictKind::Approved, HEAD, dir.path(), false, None);
        teardown(&fake);
        let problems = out.expect_err("the label set never matched");
        assert!(
            problems
                .iter()
                .any(|p| p == "still carries loom:review-requested"),
            "{problems:?}"
        );
        let reads = log(&fake)
            .lines()
            .filter(|l| l.contains("labels?per_page=100&verify="))
            .count();
        assert_eq!(reads, VERIFY_ATTEMPTS, "every attempt read the labels back");
    }

    #[test]
    #[serial(loom_config_env)]
    fn every_verifying_read_carries_a_cache_defeating_component() {
        let (dir, fake) = fixture("nonce");
        let out = apply_labels(7, "o/r", VerdictKind::Approved, HEAD, dir.path(), false, None);
        teardown(&fake);
        assert!(out.is_ok(), "{out:?}");
        let argv = log(&fake);
        let reads = argv
            .lines()
            .filter(|l| l.contains("/labels?"))
            .collect::<Vec<_>>();
        assert!(!reads.is_empty(), "the labels were read back");
        assert!(
            reads.iter().all(|l| l.contains("&verify=")),
            "no URL-keyed cache can answer a unique URL: {reads:?}"
        );
    }

    #[test]
    #[serial(loom_config_env)]
    fn a_failed_add_never_touches_the_removals() {
        let (dir, fake) = fixture("addfail");
        std::fs::write(fake.join("post-fail"), "").unwrap();
        let out = apply_labels(7, "o/r", VerdictKind::Approved, HEAD, dir.path(), false, None);
        teardown(&fake);
        let problems = out.expect_err("a failed add is a failed transition");
        assert!(problems.iter().any(|p| p.contains("could not be added")), "{problems:?}");
        assert_eq!(deletions_of(&fake, "loom%3A"), 0, "no removal was issued");
    }

    #[test]
    fn the_incidents_label_set_is_self_contradictory() {
        let after = ["loom:pr", "loom:review-requested"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            gate::label_problems(VerdictKind::Approved, &after),
            vec!["still carries loom:review-requested"]
        );
    }
}
