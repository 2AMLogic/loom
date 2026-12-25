//! GitHub adapters for merge-group authorization and the group-aware
//! revocation entry point (#10256, Phase B5 of #9978).
//!
//! [`super::group_authz::revoke_refail_dequeue`] needs two forge reads and
//! writes it could not make on its own: *which* merge-group commits contain a
//! PR, and the commit-status write that re-fails
//! [`REQUIRED_CHECK_CONTEXT`] on each. [`GroupForge`] is that seam;
//! [`GhLifecycleForge`] is the GitHub implementation, and
//! [`revoke_for_transition_groups`] is what the Loom-owned transitions call.
//!
//! A failed withdrawal can leave a previous success effective. Direct mode
//! returns before the first forge call.

use super::authz::{Revocation, REQUIRED_CHECK_CONTEXT};
use super::gh_lifecycle::GhLifecycleForge;
use super::github::safe_detail;
use super::grants::{reason_token, CommentGrantStore, GrantRecord};
use super::group_authz::{
    revoke_refail_dequeue, GroupRevocation, Member, MergeGroup, StatusApi, StatusState,
    STATUS_DESCRIPTION_MAX,
};
use super::lifecycle::{transition_line, Ctx};
use super::mode::MergeMode;
use super::status_command::StatusPost;
use crate::gh_invocation::AccessIntent;
use crate::telemetry::kinds::merge_queue_observed::{
    MergeQueueObservedRecord, QueueEntryObservation,
};

/// Group discovery plus the status write.
pub trait GroupForge: StatusApi {
    /// Every live merge group on the default branch's queue, with its members.
    ///
    /// # Errors
    ///
    /// The queue could not be read or parsed.
    fn groups(&self) -> Result<Vec<MergeGroup>, String>;

    /// State and description of the newest authorization status on `commit`,
    /// only when its creator is attributable to the configured publisher App.
    ///
    /// A status command with no `statusCommandAppId` has no configured App, so
    /// nothing is attributable there; it answers only [`standing_pending`].
    ///
    /// # Errors
    ///
    /// The statuses could not be read or parsed.
    fn latest_writer_status(&self, commit: &str) -> Result<Option<(StatusState, String)>, String>;
}

/// GitHub lists commit statuses newest first. The REST `creator.id` is a user
/// ID, so resolve the App bot's slug to its integration ID before accepting
/// the entry as evidence of a previous write.
///
/// # Errors
///
/// A shape it cannot read, or a status with an unknown state.
pub fn parse_latest_status(
    statuses: &serde_json::Value,
    expected_app: Option<u64>,
    app_for_slug: impl FnOnce(&str) -> Result<u64, String>,
) -> Result<Option<(StatusState, String)>, String> {
    let list = statuses.as_array().ok_or("unexpected statuses shape")?;
    let Some(s) = list.iter().find(|s| {
        s.get("context").and_then(serde_json::Value::as_str) == Some(REQUIRED_CHECK_CONTEXT)
    }) else {
        return Ok(None);
    };
    let Some(expected) = expected_app else {
        return Ok(None);
    };
    if !published_by(s, expected, app_for_slug)? {
        return Ok(None);
    }
    let state = match s.get("state").and_then(serde_json::Value::as_str) {
        Some("success") => StatusState::Success,
        Some("pending") => StatusState::Pending,
        Some("failure" | "error") => StatusState::Failure,
        other => return Err(format!("unknown status state {other:?}")),
    };
    let desc = s
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(Some((state, desc)))
}

/// The newest authorization status, when it is `pending` and no creator's
/// newest one is anything else (#17850). `statuses` is the commit's complete
/// listing, newest first.
///
/// This needs no publisher identity: whichever App the publisher or the ruleset
/// is, its standing status is `pending` or absent, so another `pending` would
/// change nothing. `None` otherwise: a `success` or `failure` still standing for
/// any creator, or for one the listing does not name, may be the publisher's.
///
/// # Errors
///
/// A shape it cannot read.
pub fn standing_pending(
    statuses: &serde_json::Value,
) -> Result<Option<(StatusState, String)>, String> {
    let list = statuses.as_array().ok_or("unexpected statuses shape")?;
    let mut rows = list.iter().filter(|s| {
        s.get("context").and_then(serde_json::Value::as_str) == Some(REQUIRED_CHECK_CONTEXT)
    });
    let pending = |s: &serde_json::Value| {
        s.get("state").and_then(serde_json::Value::as_str) == Some("pending")
    };
    let creator =
        |s: &serde_json::Value| s.pointer("/creator/id").and_then(serde_json::Value::as_u64);
    let Some(newest) = rows.next().filter(|s| pending(s)) else {
        return Ok(None);
    };
    let mut seen: std::collections::HashSet<u64> = creator(newest).into_iter().collect();
    for s in rows {
        let id = creator(s);
        // Superseded by the same creator's newer `pending`.
        if id.is_some_and(|id| seen.contains(&id)) {
            continue;
        }
        if !pending(s) {
            return Ok(None);
        }
        seen.extend(id);
    }
    let desc = newest
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    Ok(Some((StatusState::Pending, desc.to_string())))
}

/// Page size and page bound of the commit-status listing. GitHub stores at most
/// 1,000 statuses per commit and context.
const STATUS_PAGE: usize = 100;
const MAX_STATUS_PAGES: usize = 20;

/// Every status on a commit, newest first, via `fetch` (given the page number
/// from 1).
///
/// # Errors
///
/// A failed or unreadable page, or more pages than the bound: a partial listing
/// could hide the publisher's standing status.
fn read_statuses(
    fetch: impl Fn(usize) -> Result<serde_json::Value, String>,
) -> Result<serde_json::Value, String> {
    let mut all = Vec::new();
    for page in 1..=MAX_STATUS_PAGES {
        let serde_json::Value::Array(rows) = fetch(page)? else {
            return Err("unexpected statuses shape".to_string());
        };
        let last = rows.len() < STATUS_PAGE;
        all.extend(rows);
        if last {
            return Ok(serde_json::Value::Array(all));
        }
    }
    Err(format!("more than {MAX_STATUS_PAGES} pages of statuses; listing incomplete"))
}

/// REST status creators carry a bot user ID. Resolve the bot login to its
/// integration ID for both a newly created status and a previously seen one.
fn published_by(
    status: &serde_json::Value,
    expected: u64,
    app_for_slug: impl FnOnce(&str) -> Result<u64, String>,
) -> Result<bool, String> {
    let slug = status
        .pointer("/creator/login")
        .and_then(serde_json::Value::as_str)
        .and_then(|login| login.strip_suffix("[bot]"))
        .filter(|slug| {
            !slug.is_empty() && slug.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    let Some(slug) = slug.filter(|_| {
        status
            .pointer("/creator/type")
            .and_then(serde_json::Value::as_str)
            == Some("Bot")
    }) else {
        return Ok(false);
    };
    Ok(app_for_slug(slug)? == expected)
}

/// Entries carry the group commit (`headCommit`) built for them.
pub const GROUPS_QUERY: &str = "query($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    mergeQueue {
      entries(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { position headCommit { oid } pullRequest { number headRefOid } }
      }
    }
  }
}";

/// Upper bound on pages read (100 entries each). A queue this deep, or a
/// cursor that never advances, is reported as an error rather than read
/// forever.
const MAX_PAGES: usize = 50;

/// One queue entry: position, member, and its group commit if built yet.
pub type Entry = (u64, Member, Option<String>);

/// Decode one page of [`GROUPS_QUERY`]: its entries and the cursor of the
/// next page (`None` on the last). No queue (`mergeQueue: null`) is an empty
/// last page.
///
/// # Errors
///
/// A shape it cannot read, an entry missing its PR, or a `pageInfo` that does
/// not say whether more entries follow (completeness cannot be confirmed).
fn parse_page(data: &serde_json::Value) -> Result<(Vec<Entry>, Option<String>), String> {
    let repo = data
        .pointer("/data/repository")
        .ok_or("unexpected merge-queue shape")?;
    let Some(entries) = repo.pointer("/mergeQueue/entries") else {
        return if repo
            .get("mergeQueue")
            .is_some_and(serde_json::Value::is_null)
        {
            Ok((Vec::new(), None))
        } else {
            Err("unexpected merge-queue shape".to_string())
        };
    };
    let nodes = entries
        .get("nodes")
        .and_then(serde_json::Value::as_array)
        .ok_or("unexpected merge-queue shape")?;
    let has_next = entries
        .pointer("/pageInfo/hasNextPage")
        .and_then(serde_json::Value::as_bool)
        .ok_or("merge queue page without pageInfo; cannot confirm all groups were read")?;
    let next = if has_next {
        Some(
            entries
                .pointer("/pageInfo/endCursor")
                .and_then(serde_json::Value::as_str)
                .ok_or("merge queue page has more entries but no cursor")?
                .to_string(),
        )
    } else {
        None
    };
    let mut out: Vec<Entry> = Vec::new();
    for n in nodes {
        let pr = n
            .pointer("/pullRequest/number")
            .and_then(serde_json::Value::as_u64)
            .and_then(|x| u32::try_from(x).ok())
            .ok_or("queue entry without a PR")?;
        let head = n
            .pointer("/pullRequest/headRefOid")
            .and_then(serde_json::Value::as_str)
            .ok_or("queue entry without a head")?;
        let pos = n
            .get("position")
            .and_then(serde_json::Value::as_u64)
            .ok_or("queue entry without a position")?;
        let commit = n
            .pointer("/headCommit/oid")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        out.push((
            pos,
            Member {
                pr,
                head: head.to_string(),
            },
            commit,
        ));
    }
    Ok((out, next))
}

/// Build the groups from every entry. The group for the entry at position
/// *k* contains the entries at positions `1..=k`, oldest first. An entry with
/// no group commit yet (still being built) has no commit to fail and is
/// skipped as a group, but still counts as a member of the groups behind it.
fn build_groups(mut entries: Vec<Entry>) -> Vec<MergeGroup> {
    entries.sort_by_key(|e| e.0);
    let members: Vec<Member> = entries.iter().map(|e| e.1.clone()).collect();
    entries
        .iter()
        .enumerate()
        .filter_map(|(k, e)| {
            e.2.as_ref().map(|c| MergeGroup {
                commit: c.clone(),
                members: members[..=k].to_vec(),
            })
        })
        .collect()
}

/// What one pass over the queue entries saw (#12667): the entries read, and
/// whether the read reached the last page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRead {
    /// Every entry read, in page order (not yet sorted by position).
    pub entries: Vec<Entry>,
    /// The error that stopped the read, `None` when every page was read.
    pub error: Option<String>,
}

/// Read every page via `fetch` (given the cursor to resume after, `None` for
/// the first page), keeping the entries read before any failure.
fn read_queue(fetch: &dyn Fn(Option<&str>) -> Result<serde_json::Value, String>) -> QueueRead {
    let mut entries: Vec<Entry> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let step = fetch(cursor.as_deref()).and_then(|v| parse_page(&v));
        let (page, next) = match step {
            Ok(ok) => ok,
            Err(e) => {
                return QueueRead {
                    entries,
                    error: Some(e),
                }
            }
        };
        entries.extend(page);
        match next {
            None => {
                return QueueRead {
                    entries,
                    error: None,
                }
            }
            Some(c) if cursor.as_deref() == Some(c.as_str()) => {
                return QueueRead {
                    entries,
                    error: Some("merge queue cursor did not advance".to_string()),
                };
            }
            Some(c) => cursor = Some(c),
        }
    }
    QueueRead {
        entries,
        error: Some(format!(
            "merge queue deeper than {MAX_PAGES} pages; cannot confirm all groups were read"
        )),
    }
}

/// Build the groups from one complete [`QueueRead`]. Discovery is
/// all-or-nothing: a read that failed or could not confirm a later page is an
/// error, never a shorter group list, because
/// [`GroupRevocation::passed_checks_withdrawn`] reads an empty list as
/// "nothing left to withdraw".
///
/// # Errors
///
/// Whatever stopped the read.
fn groups_from_read(read: QueueRead) -> Result<Vec<MergeGroup>, String> {
    match read.error {
        None => Ok(build_groups(read.entries)),
        Some(e) => Err(e),
    }
}

/// The `merge.queue.observed` record for one read (#12667), `None` when the
/// build provenance is not valid. Built from the full entry list, not from
/// [`build_groups`], which drops an entry with no group commit yet.
///
/// A read that failed before any entry was read is `unknown`, never an empty
/// queue; one that failed later is `observed` with `complete = false`.
#[must_use]
pub fn observed_record(
    read: &QueueRead,
    observed_at: chrono::DateTime<chrono::Utc>,
    loom: crate::telemetry::provenance::Provenance,
) -> Option<MergeQueueObservedRecord> {
    if !loom.is_valid() {
        return None;
    }
    let unknown = read.error.is_some() && read.entries.is_empty();
    let mut entries: Vec<QueueEntryObservation> = if unknown {
        Vec::new()
    } else {
        read.entries
            .iter()
            .map(|(position, member, commit)| QueueEntryObservation {
                position: *position,
                pr: member.pr,
                head: member.head.clone(),
                has_group_commit: commit.is_some(),
            })
            .collect()
    };
    entries.sort_by_key(|e| e.position);
    Some(MergeQueueObservedRecord {
        state: if unknown { "unknown" } else { "observed" }.to_owned(),
        complete: read.error.is_none(),
        order: entries.iter().map(|e| e.pr).collect(),
        entries,
        observed_at,
        loom,
    })
}

/// Emit `read` as a `merge.queue.observed` record. A no-op without an ops sink.
fn emit_observed(read: &QueueRead) {
    if let Some(record) = observed_record(
        read,
        chrono::Utc::now(),
        crate::telemetry::provenance::Provenance::current(),
    ) {
        crate::observability::ops::emit_record(
            crate::telemetry::TelemetryRecord::MergeQueueObserved(record),
        );
    }
}

impl GhLifecycleForge {
    /// The status write, via `forge.mergeQueue.statusCommand` when set (no
    /// fallback to the writer token, #12679) and `gh api` otherwise.
    fn write_status(
        &self,
        pr: Option<u32>,
        commit: &str,
        state: StatusState,
        description: &str,
    ) -> Result<(), String> {
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("refusing to post a status to non-sha {commit:?}"));
        }
        let state = match state {
            StatusState::Success => "success",
            StatusState::Pending => "pending",
            StatusState::Failure => "failure",
        };
        let desc: String = description.chars().take(STATUS_DESCRIPTION_MAX).collect();
        let result = self.write_status_inner(pr, commit, state, &desc);
        self.record_attempt(
            "post_status",
            if result.is_ok() {
                "post_ok"
            } else {
                "post_failed"
            },
            pr,
            Some(commit),
        );
        result
    }

    /// Read the newest `loom/merge-authorization` status on `commit` back and
    /// require it to carry `state` and be attributable to the bound App.
    fn confirm_broker_write(&self, commit: &str, state: &str) -> Result<(), String> {
        let expected = match state {
            "success" => StatusState::Success,
            "pending" => StatusState::Pending,
            _ => StatusState::Failure,
        };
        match self.latest_writer_status(commit)? {
            Some((seen, _)) if seen == expected => Ok(()),
            _ => Err(format!(
                "broker status write on {commit} could not be confirmed: the newest \
                 `{REQUIRED_CHECK_CONTEXT}` status is not `{state}` from the bound publisher App"
            )),
        }
    }

    fn write_status_inner(
        &self,
        pr: Option<u32>,
        commit: &str,
        state: &str,
        desc: &str,
    ) -> Result<(), String> {
        match self.status_command() {
            Err(e) => return Err(e.clone()),
            Ok(Some(cmd)) => {
                cmd.post(
                    self.command_root(),
                    &StatusPost {
                        repo: &self.nwo(),
                        sha: commit,
                        context: REQUIRED_CHECK_CONTEXT,
                        state,
                        description: desc,
                        pr,
                    },
                )?;
                // A bound route (`statusCommandAppId`) must prove the broker
                // published as the ruleset-bound App: a zero exit alone could
                // leave an earlier authorization from the bound App standing.
                if cmd.app_id.is_some() {
                    self.confirm_broker_write(commit, state)?;
                }
                return Ok(());
            }
            Ok(None) => {}
        }
        let expected = self
            .publisher_app_id
            .ok_or("no verified direct publisher App ID")?;
        let text = self.ok_in(
            self.command_root(),
            "merge_queue.post_status",
            AccessIntent::Write,
            &[
                "api".into(),
                "-X".into(),
                "POST".into(),
                format!("repos/{}/statuses/{commit}", self.nwo()),
                "-f".into(),
                format!("state={state}"),
                "-f".into(),
                format!("context={REQUIRED_CHECK_CONTEXT}"),
                "-f".into(),
                format!("description={desc}"),
            ],
        )?;
        let status: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("unparseable status POST response: {e}"))?;
        if status["context"] != REQUIRED_CHECK_CONTEXT || status["state"] != state {
            return Err(
                "status POST response did not confirm the requested context and state".into()
            );
        }
        if !published_by(&status, expected, |slug| self.app_for_slug(slug))? {
            return Err(format!("status POST response did not confirm publisher App {expected}"));
        }
        Ok(())
    }
}

impl StatusApi for GhLifecycleForge {
    fn post_status(
        &self,
        commit: &str,
        state: StatusState,
        description: &str,
    ) -> Result<(), String> {
        self.write_status(None, commit, state, description)
    }

    fn post_pr_status(
        &self,
        pr: u32,
        commit: &str,
        state: StatusState,
        description: &str,
    ) -> Result<(), String> {
        self.write_status(Some(pr), commit, state, description)
    }

    fn begin_handoff(&self, pr: u32, head: &str) {
        self.set_handoff(pr, head);
    }

    fn can_post_statuses(&self) -> Result<(), String> {
        let result = self.can_post_statuses_inner();
        self.record_attempt(
            "probe_status",
            if result.is_ok() {
                "probe_ok"
            } else {
                "probe_refused"
            },
            None,
            None,
        );
        result
    }

    fn broker_unavailable(&self, why: &str) -> bool {
        // #16588: a refused route (no command resolves for this target from
        // this context) or a configured broker that failed its probe.
        self.status_command().is_err() || why.starts_with(BROKER_PROBE_REFUSED)
    }
}

/// How [`GhLifecycleForge`]'s probe refusal of a *configured* broker begins
/// (#16588): the prefix [`StatusApi::broker_unavailable`] recognises.
pub(super) const BROKER_PROBE_REFUSED: &str = "the status command refused its dry-run probe:";

impl GhLifecycleForge {
    fn app_for_slug(&self, slug: &str) -> Result<u64, String> {
        let text = self.ok_in(
            self.command_root(),
            "merge_queue.status_publisher",
            AccessIntent::Read,
            &["api".into(), format!("apps/{slug}")],
        )?;
        let app: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("unparseable publisher App: {e}"))?;
        app["id"]
            .as_u64()
            .ok_or_else(|| "publisher App has no id".to_string())
    }

    fn can_post_statuses_inner(&self) -> Result<(), String> {
        // A configured poster replaces the writer App's permission as the gate.
        match self.status_command() {
            Err(e) => return Err(e.clone()),
            Ok(Some(cmd)) => {
                return cmd
                    .probe(self.command_root(), &self.nwo(), REQUIRED_CHECK_CONTEXT)
                    .map_err(|e| format!("{BROKER_PROBE_REFUSED} {e}"));
            }
            Ok(None) => {}
        }
        self.publisher_app_id
            .ok_or("no verified direct publisher App ID")?;
        // When the installation permission cannot be read, the POST still
        // has to confirm the configured publisher.
        match crate::merge_group_ci::eligibility::writer_statuses(
            self.gh(),
            self.command_root(),
            self.owner(),
        ) {
            Some(level) if level != "write" => Err(format!(
                "the writer App's installation has `statuses: {level}`; posting the \
                 `{REQUIRED_CHECK_CONTEXT}` status needs `statuses: write` — nothing was \
                 granted or revoked"
            )),
            _ => Ok(()),
        }
    }
}

impl GroupForge for GhLifecycleForge {
    fn latest_writer_status(&self, commit: &str) -> Result<Option<(StatusState, String)>, String> {
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("not a commit sha: {commit:?}"));
        }
        let v = read_statuses(|page| {
            let text = self.ok(
                "merge_queue.latest_status",
                AccessIntent::Read,
                &[
                    "api".into(),
                    format!(
                        "repos/{}/commits/{commit}/statuses?per_page={STATUS_PAGE}&page={page}",
                        self.nwo()
                    ),
                ],
            )?;
            serde_json::from_str(&text).map_err(|e| format!("unparseable statuses: {e}"))
        })?;
        if matches!(self.status_command(), Ok(Some(cmd)) if cmd.app_id.is_none()) {
            return standing_pending(&v);
        }
        parse_latest_status(&v, self.publisher_app_id, |slug| self.app_for_slug(slug))
    }

    fn groups(&self) -> Result<Vec<MergeGroup>, String> {
        // #12667: the one existing entries read also reports what it saw,
        // on transition (never on a timer); no extra forge call.
        let read = read_queue(&|after| {
            let mut args: Vec<String> = vec![
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={GROUPS_QUERY}"),
                "-f".into(),
                format!("owner={}", self.owner()),
                "-f".into(),
                format!("name={}", self.repo_name()),
            ];
            if let Some(c) = after {
                args.push("-f".into());
                args.push(format!("after={c}"));
            }
            let text = self.ok("merge_queue.groups", AccessIntent::Read, &args)?;
            let v: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| format!("unparseable queue: {e}"))?;
            if let Some(errs) = v.get("errors").filter(|e| !e.is_null()) {
                return Err(safe_detail(&errs.to_string()));
            }
            Ok(v)
        });
        emit_observed(&read);
        groups_from_read(read)
    }
}

/// Revoke, re-fail every live merge group containing `pr`, then dequeue,
/// before a Loom-owned transition. `None` in direct mode (nothing read or
/// written). Group discovery or a status write failing is reported through
/// [`GroupRevocation::refailed`], never swallowed.
#[must_use]
pub fn revoke_for_transition_groups(
    ctx: &Ctx<'_>,
    groups: &dyn GroupForge,
    pr: u32,
    reason: &str,
) -> Option<GroupRevocation> {
    if ctx.mode == MergeMode::Direct {
        return None;
    }
    let token = format!("revoked-{}", reason_token(reason));
    let store = CommentGrantStore::new(ctx.forge, &token, ctx.now);
    let before = store.record(pr).unwrap_or(GrantRecord::None);
    let rev = revoke_refail_dequeue(
        ctx.mode,
        ctx.execution_enabled,
        ctx.queue,
        &store,
        groups,
        &|| groups.groups(),
        &|| ctx.forge.snapshot(pr).map(|s| s.head_sha),
        pr,
    );
    if rev.revocation.grant_revoked.is_ok() {
        ctx.removed_event(pr, &before, token, None);
    }
    Some(rev)
}

/// Audit line for a transition comment, including the group re-fail result
/// and the residual window when a passed check could not be withdrawn.
#[must_use]
pub fn group_transition_line(rev: &GroupRevocation) -> String {
    let base = transition_line(&Revocation {
        grant_revoked: rev.revocation.grant_revoked.clone(),
        dequeue: rev.revocation.dequeue.clone(),
    });
    let tail = if rev.passed_checks_withdrawn() {
        format!("{rev}")
    } else {
        format!("{rev}; a fully passed group could still merge it (residual window)")
    };
    format!("{base} Merge groups: {tail}.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(pos: u64, pr: u64, commit: Option<&str>) -> serde_json::Value {
        json!({"position": pos, "headCommit": commit.map(|c| json!({"oid": c})),
               "pullRequest": {"number": pr, "headRefOid": format!("{pr:040x}")}})
    }

    #[test]
    fn group_k_contains_entries_one_through_k_in_position_order() {
        let c1 = "1".repeat(40);
        let c2 = "2".repeat(40);
        let data = json!({"data": {"repository": {"mergeQueue": {"entries": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
            node(2, 20, Some(&c2)), node(1, 10, Some(&c1))]}}}}});
        let g = groups_from_read(read_queue(&|_| Ok(data.clone()))).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].commit, c1);
        assert_eq!(g[0].members.iter().map(|m| m.pr).collect::<Vec<_>>(), [10]);
        assert_eq!(g[1].members.iter().map(|m| m.pr).collect::<Vec<_>>(), [10, 20]);
    }

    fn row(state: &str, creator: Option<u64>) -> serde_json::Value {
        json!({"context": REQUIRED_CHECK_CONTEXT, "state": state, "description": state,
               "creator": creator.map(|id| json!({"id": id}))})
    }

    #[test]
    fn pending_stands_only_when_no_creator_shows_anything_else() {
        let stands = |rows: &[serde_json::Value]| {
            standing_pending(&json!(rows))
                .unwrap()
                .map(|(state, _)| state)
        };
        let (p, ok) = (Some(StatusState::Pending), "success");
        let other = json!({"context": "ci", "state": ok, "creator": {"id": 1}});
        assert_eq!(stands(&[other.clone(), row("pending", Some(1))]), p);
        assert_eq!(stands(&[row("pending", None), row("pending", Some(2))]), p);
        // Superseded by the same creator's newer pending.
        assert_eq!(stands(&[row("pending", Some(1)), row(ok, Some(1))]), p);
        for rows in [
            vec![],
            vec![other],
            vec![row(ok, Some(1)), row("pending", Some(1))],
            vec![row("failure", Some(1))],
            // Another creator's pending hides a standing success or failure.
            vec![row("pending", Some(2)), row(ok, Some(1))],
            vec![row("pending", Some(2)), row("failure", Some(1))],
            // An unnamed creator cannot be shown to be superseded.
            vec![row("pending", Some(1)), row(ok, None)],
            vec![row("pending", None), row(ok, None)],
        ] {
            assert_eq!(stands(&rows), None, "{rows:?}");
        }
        assert!(standing_pending(&json!({})).is_err());
    }

    #[test]
    fn the_status_listing_is_read_whole_or_not_at_all() {
        let full = vec![row("pending", Some(1)); STATUS_PAGE];
        let two = read_statuses(|page| {
            Ok(if page == 1 {
                json!(full)
            } else {
                json!([row("success", Some(2))])
            })
        })
        .unwrap();
        assert_eq!(standing_pending(&two).unwrap(), None, "page 2 was read");
        assert!(read_statuses(|page| if page == 1 {
            Ok(json!(full))
        } else {
            Err("boom".to_string())
        })
        .is_err());
        assert!(read_statuses(|_| Ok(json!(full))).is_err(), "past the page bound");
    }

    #[test]
    fn entry_without_commit_is_a_member_but_not_a_group() {
        let c2 = "2".repeat(40);
        let data = json!({"data": {"repository": {"mergeQueue": {"entries": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
            node(1, 10, None), node(2, 20, Some(&c2))]}}}}});
        let g = groups_from_read(read_queue(&|_| Ok(data.clone()))).unwrap();
        assert_eq!(g.len(), 1);
        assert!(g[0].contains(10) && g[0].contains(20));
    }

    #[test]
    fn no_queue_is_no_groups_and_garbage_is_an_error() {
        let none = json!({"data": {"repository": {"mergeQueue": null}}});
        let read = |v: serde_json::Value| groups_from_read(read_queue(&|_| Ok(v.clone())));
        assert!(read(none).unwrap().is_empty());
        assert!(read(json!({"data": {}})).is_err());
        assert!(read(json!({"data": {"repository": {"mergeQueue": {}}}})).is_err());
        let bad = json!({"data": {"repository": {"mergeQueue": {"entries": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
            {"position": 1, "pullRequest": {}}]}}}}});
        assert!(read(bad).is_err());
    }

    fn page(nodes: &[serde_json::Value], next: Option<&str>) -> serde_json::Value {
        json!({"data": {"repository": {"mergeQueue": {"entries": {
            "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
            "nodes": nodes}}}}})
    }

    #[test]
    fn multi_page_queue_yields_cumulative_groups_across_pages() {
        let (c1, c2, c3) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        let p1 = page(&[node(1, 10, Some(&c1)), node(2, 20, Some(&c2))], Some("cur1"));
        let p2 = page(&[node(3, 30, Some(&c3))], None);
        let seen = std::cell::RefCell::new(Vec::new());
        let g = groups_from_read(read_queue(&|after| {
            seen.borrow_mut().push(after.map(str::to_string));
            Ok(if after.is_none() {
                p1.clone()
            } else {
                p2.clone()
            })
        }))
        .unwrap();
        assert_eq!(*seen.borrow(), [None, Some("cur1".to_string())]);
        assert_eq!(g.len(), 3);
        assert_eq!(g[2].members.iter().map(|m| m.pr).collect::<Vec<_>>(), [10, 20, 30]);
        assert!(g[2].contains(30));
    }

    #[test]
    fn later_page_failure_is_an_error_not_a_shorter_group_list() {
        let c1 = "1".repeat(40);
        let p1 = page(&[node(1, 10, Some(&c1))], Some("cur1"));
        let r = groups_from_read(read_queue(&|after| match after {
            None => Ok(p1.clone()),
            Some(_) => Err("boom".to_string()),
        }));
        assert_eq!(r.unwrap_err(), "boom");
    }

    #[test]
    fn unconfirmable_or_runaway_pagination_is_an_error() {
        let c1 = "1".repeat(40);
        // Missing pageInfo cannot confirm completeness.
        let no_info = json!({"data": {"repository": {"mergeQueue": {"entries": {
            "nodes": [node(1, 10, Some(&c1))]}}}}});
        assert!(groups_from_read(read_queue(&|_| Ok(no_info.clone()))).is_err());
        // A cursor that never advances.
        let stuck = page(&[node(1, 10, Some(&c1))], Some("same"));
        let e = groups_from_read(read_queue(&|_| Ok(stuck.clone()))).unwrap_err();
        assert!(e.contains("did not advance"), "{e}");
        // hasNextPage without a cursor.
        let nocur = json!({"data": {"repository": {"mergeQueue": {"entries": {
            "pageInfo": {"hasNextPage": true, "endCursor": null}, "nodes": []}}}}});
        assert!(groups_from_read(read_queue(&|_| Ok(nocur.clone()))).is_err());
    }

    fn prov() -> crate::telemetry::provenance::Provenance {
        crate::telemetry::provenance::Provenance {
            version: "0.19.1".into(),
            revision: "9d8e226ce0123456789abcdef0123456789abcde".into(),
            tree_state: "clean".into(),
            complete: true,
        }
    }

    #[test]
    fn observed_record_orders_entries_and_keeps_the_unbuilt_tail() {
        let c1 = "1".repeat(40);
        let p = page(&[node(2, 20, None), node(1, 10, Some(&c1))], None);
        let read = read_queue(&|_| Ok(p.clone()));
        let r = observed_record(&read, chrono::Utc::now(), prov()).unwrap();
        assert_eq!((r.state.as_str(), r.complete), ("observed", true));
        assert_eq!(r.order, [10, 20]);
        assert!(r.entries[0].has_group_commit && !r.entries[1].has_group_commit);
    }

    #[test]
    fn later_page_failure_is_incomplete_and_first_page_failure_is_unknown() {
        let c1 = "1".repeat(40);
        let p1 = page(&[node(1, 10, Some(&c1))], Some("cur1"));
        let partial = read_queue(&|after| match after {
            None => Ok(p1.clone()),
            Some(_) => Err("boom".to_string()),
        });
        let r = observed_record(&partial, chrono::Utc::now(), prov()).unwrap();
        assert_eq!((r.state.as_str(), r.complete, r.order.clone()), ("observed", false, vec![10]));

        let failed = read_queue(&|_| Err("boom".to_string()));
        let r = observed_record(&failed, chrono::Utc::now(), prov()).unwrap();
        assert_eq!((r.state.as_str(), r.complete), ("unknown", false));
        assert!(r.order.is_empty() && r.entries.is_empty());
    }

    #[test]
    fn a_null_queue_is_observed_empty_not_unknown() {
        let none = json!({"data": {"repository": {"mergeQueue": null}}});
        let read = read_queue(&|_| Ok(none.clone()));
        let r = observed_record(&read, chrono::Utc::now(), prov()).unwrap();
        assert_eq!((r.state.as_str(), r.complete), ("observed", true));
        assert!(r.order.is_empty());
    }

    #[test]
    fn invalid_provenance_is_not_exported_and_the_read_count_is_unchanged() {
        let p = page(&[], None);
        let calls = std::cell::Cell::new(0);
        let read = read_queue(&|_| {
            calls.set(calls.get() + 1);
            Ok(p.clone())
        });
        let mut bad = prov();
        bad.revision = String::new();
        assert!(observed_record(&read, chrono::Utc::now(), bad).is_none());
        // Observing is a pure function of the read: it makes no fetch of its own.
        assert_eq!(calls.get(), 1);
    }
}
