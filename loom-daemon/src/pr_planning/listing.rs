//! Paginated conditional REST reads retain author association/type, unlike
//! the reduced issue listing. Cache keys include repo and credential scope.
//! On a Gitea checkout the same pages are read from the Gitea API instead
//! (`crate::gitea_read`, #14939).
use super::*;
use crate::forge_call_stats::{ops, ForgeOp};
use crate::forge_etag_store as store;
use crate::judge_backstop::CiRead;
use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn read(root: &Path, gh: &Path, op: ForgeOp, suffix: &str) -> Result<Value> {
    let repo = std::env::var("LOOM_REPO").ok();
    read_at(&store::resolve_target(Some(root), repo.as_deref()), root, gh, op, suffix)
}

/// [`read`] of an already resolved `target`.
fn read_at(
    target: &store::Target,
    root: &Path,
    gh: &Path,
    op: ForgeOp,
    suffix: &str,
) -> Result<Value> {
    // #12310: the planner's PR-queue and CI reads are discovery.
    let _discovery = crate::gh_invocation::purpose::discovery();
    let url = format!("repos/{}/{}", target.repo.as_deref().unwrap_or("{owner}/{repo}"), suffix);
    // #14939: a Gitea checkout is read through its own API. `gh` cannot
    // resolve the remote, and refuses the `host:port` of its origin as a
    // hostname. The transport is chosen here alone: the planner, the hold
    // checks and the guard decisions downstream see the same pages.
    if crate::gitea_read::on_gitea(root) {
        return crate::gitea_read::read_page(root, &url)
            .map_err(|e| anyhow!("PR queue read failed: {e}"));
    }
    let key = store::cache_key(Some(root), target, &url);
    let path = store::disk_cache_path(&key);
    let sent = store::read_disk_entry(&path);
    // Gateway-first, not exempt (#15103): `fetch_conditional` offers the gateway
    // profile ahead of any reader App, so a `route=direct_read` row here is a
    // fallback. Either the gateway was withdrawn when the read was routed, by
    // any caller's refused or faulted request (#15134), or its own attempt
    // faulted and the read was rerun on a reader; with no live profile in this
    // process (a CLI that adopted no `LOOM_GH_GATEWAY_DIR`) or an unresolved
    // repo, a reader App or the writer serves it. The daemon log's `gateway
    // withdrawn` and `gateway did not answer` lines mark the first case.
    // `defaults/docs/github-authentication.md`, "Reads through a read gateway".
    let (status, response, stderr) = store::fetch_conditional(
        store::ConditionalRead::new("pr_planning", op),
        gh,
        Some(root),
        target,
        &url,
        sent.as_ref().map(|e| e.etag.as_str()),
    )?;
    let body = match response {
        Some(r) if r.status == 304 => {
            sent.ok_or_else(|| anyhow!("PR queue cache missing for 304"))?
                .body
        }
        Some(r) if r.status == 200 && status.success() => {
            if let Some(etag) = r.etag {
                store::write_disk_entry(
                    &path,
                    &store::DiskEntry {
                        etag,
                        body: r.body.clone(),
                    },
                );
            }
            r.body
        }
        _ => return Err(anyhow!("PR queue read failed: {stderr}")),
    };
    serde_json::from_str(&body).context("parse PR queue response")
}

/// Every open PR, newest first: `GET pulls?state=open` (`pr.list-open`).
fn list_open(root: &Path, gh: &Path) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for page in 1.. {
        let value = read(
            root,
            gh,
            ops::PR_LIST_OPEN,
            &format!("pulls?state=open&sort=created&direction=desc&per_page=100&page={page}"),
        )?;
        let batch = value.as_array().context("PR listing must be an array")?;
        rows.extend(batch.iter().cloned());
        if batch.len() < 100 {
            break;
        }
    }
    Ok(rows)
}

/// Whether `judge-fallback-guard.sh` admits this fallback row. The guard owns
/// bot admission, lifetime cap and head dedup; its failure is an error.
fn guard_admits(root: &Path, row: &Value) -> Result<bool> {
    let number = row["number"].as_u64().context("PR number missing")?;
    let output = Command::new(root.join(".loom/scripts/judge-fallback-guard.sh"))
        .current_dir(root)
        .arg(number.to_string())
        .output()
        .context("run Judge fallback guard")?;
    // Velocity is independent of admission, including an empty queue.
    // Keep diagnostics off stdout, which belongs to the queue JSON.
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.lines().any(|line| line == "VELOCITY_ALERT=1") {
        let count = stdout
            .lines()
            .find_map(|line| line.strip_prefix("VELOCITY_COUNT="))
            .unwrap_or("unknown");
        eprintln!(
            "Judge fallback warning for PR #{number}: VELOCITY_ALERT=1 VELOCITY_COUNT={count}"
        );
    }
    match output.status.code() {
        Some(0) => Ok(true),
        Some(10..=12) => Ok(false),
        _ => Err(anyhow!(
            "Judge fallback guard failed for #{number}: {}",
            String::from_utf8_lossy(&output.stderr)
        )),
    }
}

/// Mark each Champion hold on its round trip that `role` may work (#11861):
/// out at Doctor, or handed back to Judge, with a standing trusted hold
/// marker — or handed back to Judge after a granted pass on a hold the
/// thread has since released, when the leftover park record is all that
/// keeps it parked (#17778). The one code path for `fetch_queue` and the
/// Judge spawn gates, so the gate never drops a held PR the queue would
/// serve. A comment read that fails is an error (never a guess either way).
fn mark_champion_holds(root: &Path, gh: &Path, role: PrRole, rows: &mut [Value]) -> Result<()> {
    if !matches!(role, PrRole::Doctor | PrRole::Judge) {
        return Ok(());
    }
    let policy = TrustPolicy::for_root(root);
    // #17167: the thrash bound's streak length, read once per queue.
    let thrash_heads = crate::hyperparams::review_thrash_heads(root);
    for row in rows.iter_mut() {
        let labels = row_labels(row);
        let shape = match role {
            PrRole::Doctor => crate::champion_hold::doctor_shape(&labels),
            _ => crate::champion_hold::judge_shape(&labels),
        };
        if shape {
            let number = row["number"].as_u64().context("PR number missing")?;
            let records = trusted_comments(root, gh, number, &policy)?;
            let bodies = crate::comment_trust::records::bodies(&records);
            let block_id = crate::champion_hold::doctor_grant::block_id(row, number);
            let cycle =
                crate::champion_hold::doctor_grant::read(&records, &policy, &block_id).consumed;
            let head = row.pointer("/head/sha").and_then(Value::as_str);
            let released = crate::champion_hold::blocked_release_at(&records);
            row[super::CHAMPION_HOLD_FIELD] = Value::Bool(match role {
                PrRole::Doctor => {
                    !cycle.as_ref().is_some_and(|c| c.stops_doctor_at(head))
                        && crate::champion_hold::doctor_may_work_since_release(
                            &labels,
                            &bodies,
                            row["body"].as_str(),
                            thrash_heads,
                            released,
                        )
                }
                _ => {
                    crate::champion_hold::judge_may_review(&labels, &bodies)
                        || (cycle.is_some_and(|c| c.review_at(head))
                            && crate::champion_hold::grantable_park(
                                row["body"].as_str().unwrap_or_default(),
                                false,
                                released,
                                &crate::champion_hold::hold_releases(&records),
                            ))
                }
            });
        }
    }
    Ok(())
}

/// `row`'s label names.
fn row_labels(row: &Value) -> Vec<String> {
    row["labels"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|l| l["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Listing and fallback guard failures are errors, never an empty queue.
/// Fallback review only; no workflow labels or branch mutations occur here.
pub fn fetch_queue(root: &Path, gh: &Path, role: PrRole) -> Result<Vec<Value>> {
    let mut rows = list_open(root, gh)?;
    mark_champion_holds(root, gh, role, &mut rows)?;
    if role == PrRole::Doctor {
        for row in &mut rows {
            if has_label(row, "loom:pr")
                && !has_label(row, "loom:changes-requested")
                && !crate::work_finder::PARK_LABELS
                    .iter()
                    .chain(&["loom:treating"])
                    .any(|l| has_label(row, l))
            {
                let number = row["number"].as_u64().context("PR number missing")?;
                row["mergeable"] = read(root, gh, ops::PR_VIEW_STATE, &format!("pulls/{number}"))?
                    ["mergeable"]
                    .clone();
            }
        }
    }
    let trust = TrustPolicy::for_root(root);
    let mut queue = ordered_queue(rows, role, prefer_human_prs(root), &trust);
    if role == PrRole::Doctor {
        let thrash_heads = crate::hyperparams::review_thrash_heads(root);
        queue.retain(|row| {
            if !crate::work_finder::step_item::needs_orphan_stack_markers(
                &row_labels(row),
                row["base"]["ref"].as_str(),
            ) {
                return true;
            }
            let Some(number) = row["number"].as_u64() else {
                return false;
            };
            match trusted_comments(root, gh, number, &trust) {
                Ok(records) => {
                    let bodies = crate::comment_trust::records::bodies(&records);
                    let held = crate::work_finder::is_blocked_hold(&row_labels(row));
                    crate::orphan_replace::replaced_by(&bodies).is_none()
                        && if held {
                            !crate::champion_hold::doctor_stopped(&bodies, thrash_heads)
                        } else {
                            !crate::champion_hold::doctor_cycle_capped(&bodies)
                        }
                }
                Err(error) => {
                    log::warn!("pr-queue: deferring stacked conflict PR #{number}: {error}");
                    false
                }
            }
        });
    }
    if role == PrRole::Judge {
        let mut guarded = Vec::new();
        let mut reads = 0;
        for row in queue {
            if !judge_admits(root, gh, &row, &trust)? {
                continue;
            }
            // #11971: only the first rows a Judge pass would reach are worth
            // a CI read; past that budget the queue is served as-is. Reads
            // are counted, not served rows: when the top PRs are all pending
            // none is served, and each would otherwise still cost a read.
            if reads < super::ci_gate::CI_SCREENED_ROWS {
                reads += 1;
                if ci_pending_at_head(root, gh, &row) {
                    continue;
                }
            }
            guarded.push(row);
        }
        queue = guarded;
    }
    Ok(queue)
}

/// Every trusted comment on issue/PR `number`, oldest first, through the
/// same conditional pages as the listing (an unchanged page is a free `304`).
fn trusted_comments(
    root: &Path,
    gh: &Path,
    number: u64,
    trust: &TrustPolicy,
) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for page in 1.. {
        let value = read(
            root,
            gh,
            ops::COMMENT_LIST,
            &format!("issues/{number}/comments?per_page=100&page={page}"),
        )?;
        let batch = value
            .as_array()
            .context("comment listing must be an array")?;
        rows.extend(batch.iter().cloned());
        if batch.len() < 100 {
            break;
        }
    }
    Ok(trust.filter(rows))
}

/// Whether the Judge no-verdict backstop holds this workflow row
/// ([`crate::judge_backstop`], #11855): its passes at this head and label set
/// already ended without a verdict often enough. Fails open — an unreadable
/// record list serves the PR — and says why on stderr (stdout is the queue).
fn backstop_holds(root: &Path, gh: &Path, row: &Value, trust: &TrustPolicy) -> bool {
    use crate::judge_backstop as backstop;
    let (Some(number), Some(head)) = (row["number"].as_u64(), row["head"]["sha"].as_str()) else {
        return false;
    };
    if !backstop::enabled() || !has_label(row, backstop::REVIEW_LABEL) {
        return false;
    }
    let labels: Vec<&str> = row["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().or_else(|| l["name"].as_str()))
        .collect();
    let comments = match trusted_comments(root, gh, number, trust) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "Judge backstop: PR #{number} records unreadable ({e:#}); serving it (#11855)"
            );
            return false;
        }
    };
    match backstop::hold_from_comments(&comments, head, &labels, chrono::Utc::now()) {
        Some(until) => {
            eprintln!(
                "Judge backstop: PR #{number} held until {} — its Judge passes at head {} ended \
                 without a verdict (#11855); a push or a change to the PR's `loom:*` label set releases it (re-adding the same label does not)",
                until.to_rfc3339(),
                &head[..head.len().min(12)]
            );
            true
        }
        None => false,
    }
}

/// The Judge role-runner gate on a non-empty labeled listing (#11855): is
/// there a row `pr-queue --role judge` would actually serve — a labeled row
/// the no-verdict backstop does not hold, or a guard-admitted fallback row?
/// Stops at the first one, so a repository with servable work pays for one
/// row's record read.
pub fn has_judge_work(root: &Path, gh: &Path) -> Result<bool> {
    let (prefer, trust) = (prefer_human_prs(root), TrustPolicy::for_root(root));
    let mut rows = list_open(root, gh)?;
    // #11861: a Champion hold handed back by Doctor is Judge work.
    mark_champion_holds(root, gh, PrRole::Judge, &mut rows)?;
    for row in ordered_queue(rows, PrRole::Judge, prefer, &trust) {
        if judge_admits(root, gh, &row, &trust)? && !ci_pending_at_head(root, gh, &row) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether Judge's queue admits an ordered row before the CI read: a
/// fallback row its guard admits, or a workflow row the no-verdict backstop
/// does not hold. One rule for `fetch_queue` and [`has_judge_work`].
fn judge_admits(root: &Path, gh: &Path, row: &Value, trust: &TrustPolicy) -> Result<bool> {
    if row["mode"] == "fallback" {
        guard_admits(root, row)
    } else {
        Ok(!backstop_holds(root, gh, row, trust))
    }
}

/// Whether CI is still running at this row's head (#11971,
/// [`super::ci_gate`]): Judge would only release it. Unreadable, or a row
/// with no head, is not pending. Says why on stderr (stdout is the queue).
fn ci_pending_at_head(root: &Path, gh: &Path, row: &Value) -> bool {
    let (Some(number), Some(head)) = (row["number"].as_u64(), row["head"]["sha"].as_str()) else {
        return false;
    };
    let base = row["base"]["ref"].as_str();
    let pending = ci_pending_on_base(root, gh, head, base);
    if pending {
        eprintln!(
            "Judge CI gate: PR #{number} skipped — CI is still running at head {} (#11971); \
             it is served once CI concludes or a check fails (#15946)",
            &head[..head.len().min(12)]
        );
    }
    pending
}

/// The current head of PR `number` and whether CI is still running young at
/// it, with what the gate read ([`CiGateReading`]): the step draw's Judge
/// spawn gate (#15972) refuses on [`CiGateReading::pending_head`]. A head
/// that already has a completed failure a Judge can read mid-run is not
/// pending either (#15946, the `ci_gate` rule). The gather's per-tick hold
/// reads only the first few heads in item order and draws the rest unread, so
/// a Judge step about to spawn asks for its own head first — one conditional
/// `pulls/{number}` read for the head, then the per-head rule and cache
/// ([`ci_gate_on_base`]). Unreadable is not pending, like every read here,
/// and neither is CI pending past the 6 h cap: stuck CI is reviewed (the
/// `ci_gate` rule, [`ci_pending`]).
///
/// The base branch's required contexts count too (#16721): one that has not
/// registered on the head holds it like young pending CI, for the same 6 h
/// from when CI began there, because the Judge's `wait-checks` snapshot
/// waits on it ([`super::ci_gate::ci_gate_required`]).
pub fn ci_pending_head(root: &Path, gh: &Path, number: u32) -> CiGateReading {
    let pr = read(root, gh, ops::PR_VIEW_STATE, &format!("pulls/{number}")).ok();
    let head = pr
        .as_ref()
        .and_then(|pr| pr.get("head")?.get("sha")?.as_str())
        .map(str::to_string);
    let base = pr
        .as_ref()
        .and_then(|pr| pr.get("base")?.get("ref")?.as_str());
    let facts = match &head {
        Some(sha) => ci_gate_on_base(root, gh, sha, base),
        None => CiGateFacts::default(),
    };
    CiGateReading { head, facts }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CiGateReading {
    pub head: Option<String>,
    pub facts: CiGateFacts,
}

impl CiGateReading {
    #[must_use]
    pub fn pending_head(&self) -> Option<&str> {
        self.facts
            .pending()
            .then_some(self.head.as_deref())
            .flatten()
    }
}

/// [`ci_pending_at_sha`] for a PR into `base`, whose required contexts are
/// read ([`required_contexts_on`]) and held on while missing (#16721).
/// `None` reads no required set: [`ci_pending_at_sha`] itself. Cached apart
/// from it, so the draw's cheaper answer never stands in for this one.
pub fn ci_pending_on_base(root: &Path, gh: &Path, sha: &str, base: Option<&str>) -> bool {
    ci_gate_on_base(root, gh, sha, base).pending()
}

pub fn ci_gate_on_base(root: &Path, gh: &Path, sha: &str, base: Option<&str>) -> CiGateFacts {
    let Some(base) = base.filter(|b| !b.is_empty()) else {
        return ci_gate_at_sha(root, gh, sha);
    };
    super::ci_gate::cached(root, &format!("{sha}@{base}"), || {
        let required = required_contexts_on(root, gh, base);
        super::ci_gate::ci_gate_required(sha, chrono::Utc::now(), &required, |kind, path| {
            let op = match kind {
                CiRead::CheckRuns => ops::CI_CHECK_RUNS_FOR_SHA,
                CiRead::CommitStatus => ops::CI_COMMIT_STATUS,
            };
            read(root, gh, op, path).ok()
        })
    })
}

/// The status-check contexts the rulesets in force on `base` require
/// (`rules/branches/{base}`, the conditional read), reused for
/// [`super::ci_gate::REQUIRED_TTL`]; empty when unreadable. Classic branch
/// protection is not read here (a GraphQL read with no ETag on every spawn);
/// a context only it requires is not held on, as before #16721.
fn required_contexts_on(root: &Path, gh: &Path, base: &str) -> Vec<String> {
    super::ci_gate::required_cached(root, base, || {
        let v = read(
            root,
            gh,
            ops::PROTECTION_READ_EFFECTIVE_RULES,
            &format!("rules/branches/{base}"),
        )
        .ok()?;
        crate::merge_pr::stale_checks::fetch::ruleset_contexts(&v.to_string()).ok()
    })
}

/// Whether CI is still running at head `sha` of the repository at `root`
/// ([`super::ci_gate`]'s rule: pending, started under 6 h ago), through the
/// per-head cache. Unreadable is not pending. The one read behind both the
/// role-runner gate above and the step draw's Judge hold (#12042).
pub fn ci_pending_at_sha(root: &Path, gh: &Path, sha: &str) -> bool {
    ci_gate_at_sha(root, gh, sha).pending()
}

/// The per-head cache key of `sha` in the repo `slug` on `host`, apart from
/// the checkout's own (`origin`'s) answer for the same head (#18139).
pub(crate) fn ci_key_on(host: &str, slug: &str, sha: &str) -> String {
    format!("{sha}@{host}/{slug}").to_ascii_lowercase()
}

/// Whether [`ci_pending_at_sha`] at `root` asks the repo `slug` on `host`: it
/// reads `LOOM_REPO`, else `origin`, which need not be the repo a tick listed
/// (#18139).
pub(crate) fn ci_reads_reach(root: &Path, host: &str, slug: &str) -> bool {
    let repo = std::env::var("LOOM_REPO").ok();
    let target = store::resolve_target(Some(root), repo.as_deref());
    store::host_scope(&target).eq_ignore_ascii_case(host)
        && target
            .repo
            .is_some_and(|own| own.eq_ignore_ascii_case(slug))
}

/// [`ci_pending_at_sha`] of the repo `slug` on `host` rather than `origin`'s,
/// cached under [`ci_key_on`] (#18139).
pub(crate) fn ci_pending_on(root: &Path, gh: &Path, host: &str, slug: &str, sha: &str) -> bool {
    let target = store::Target::on_host(slug, host);
    super::ci_gate::cached(root, &ci_key_on(host, slug, sha), || {
        super::ci_gate::ci_gate(sha, chrono::Utc::now(), |kind, path| {
            read_at(&target, root, gh, ci_op(kind), path).ok()
        })
    })
    .pending()
}

fn ci_op(kind: CiRead) -> ForgeOp {
    match kind {
        CiRead::CheckRuns => ops::CI_CHECK_RUNS_FOR_SHA,
        CiRead::CommitStatus => ops::CI_COMMIT_STATUS,
    }
}

pub fn ci_gate_at_sha(root: &Path, gh: &Path, sha: &str) -> CiGateFacts {
    super::ci_gate::cached(root, sha, || {
        super::ci_gate::ci_gate(sha, chrono::Utc::now(), |kind, path| {
            let op = match kind {
                CiRead::CheckRuns => ops::CI_CHECK_RUNS_FOR_SHA,
                CiRead::CommitStatus => ops::CI_COMMIT_STATUS,
            };
            read(root, gh, op, path).ok()
        })
    })
}

/// Judge's role-runner gate on an empty labeled listing (#9389): is there a
/// guard-admitted fallback PR that joins a busy queue — trusted interactive
/// (preference on) or [`workflow_shaped`] (always)? The predicate runs on the
/// one cached listing before the guard, so a repo with no such PR runs no
/// guard at all, and the first admitted row settles it.
pub fn has_judge_fallback(root: &Path, gh: &Path) -> Result<bool> {
    let (prefer, trust) = (prefer_human_prs(root), TrustPolicy::for_root(root));
    let mut rows = list_open(root, gh)?;
    mark_champion_holds(root, gh, PrRole::Judge, &mut rows)?;
    for row in ordered_queue(rows, PrRole::Judge, prefer, &trust) {
        if row["mode"] == "fallback"
            && joins_busy_queue(&row, prefer, &trust)
            && guard_admits(root, &row)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
