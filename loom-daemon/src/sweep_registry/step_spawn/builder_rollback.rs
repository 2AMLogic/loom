//! A refused Builder claim's rollback (#12822).
//!
//! `pre_claim_builder_step` writes before it can know it has won: the label
//! flip, then its lease comment, whose forge order is the cross-host mutex
//! (#12133). A refusal after those writes (`claim_lost`, `claim_unverified`)
//! used to leave the lease behind. It sat live on the issue with no Builder
//! behind it, so `forge check-claim` and a peer that read it stood down: both
//! yielded, nobody ran (loom-ui#5377, #5408).
//!
//! The rollback undoes only what this step wrote, and never a peer's:
//!
//! - **Lease**: this step's own lease comment is edited into a
//!   `loom:lease-yield` record for its `host`/`sweep` pair (#18064), so the
//!   release creates no second comment. A yield rather than a delete keeps the
//!   audit trail, and every reader, older daemons included, already excludes a
//!   yielded pair. A lease that cannot be found or edited gets the yield posted
//!   as a new comment instead.
//! - **Label**: restored `loom:building` -> `loom:issue` only when a fresh read
//!   shows no peer lease live. Behind a peer's lease (`claim_lost`) the label
//!   is the winner's claim and stays. If the order cannot be read, the label
//!   stays too: fail closed, as the claim itself does.
//!
//! The outcome token lands on the `loom.dispatch.step` span as
//! `loom.dispatch.claim_rollback`.
//!
//! The other refusals that reach `unwind_step_claim(.., claimed = false)` after
//! a Builder pre-claim write nothing of their own: `label_flip_failed` fails
//! before any write, and `roll_paused` / `claimed` / `no_token_pool` happen
//! before the pre-claim or (`roll_paused` in the unlocked path) before the
//! Builder's pre-claim runs. A spawn failure after a won claim and a confirmed
//! terminal child also yield their own issue lease (#14482). The existing
//! step restore path still decides readiness, independently of that yield.

use super::*;
use crate::gh_invocation::AccessIntent;
use crate::sweep_registry::guards::LeaseComment;

/// Why a Builder claim was refused after its lease write.
pub(super) enum Loss {
    /// A peer's earlier lease holds the issue.
    Peer { host: String, sweep: String },
    /// The lease could not be written, or the order could not be read.
    Unverified,
}

/// The rollback outcome token for what was done. Pure.
pub(super) fn outcome(yielded: Option<bool>, restored: Option<bool>) -> &'static str {
    match (yielded, restored) {
        (Some(false), _) | (_, Some(false)) => "failed",
        (Some(true), Some(true)) => "both",
        (Some(true), None) => "lease_yielded",
        (None, Some(true)) => "label_restored",
        (None, None) => "none",
    }
}

impl SweepRegistry {
    /// Yield only this confirmed-finished Builder's issue lease. Read the same
    /// trusted lease/yield records as admission: a repeat is a no-op, and an
    /// unreadable or failed write leaves freshness protection in force.
    pub(crate) fn yield_finished_builder_lease(
        &self,
        item: u32,
        sweep_id: &str,
        reason: &'static str,
    ) -> bool {
        use crate::forge_check_claim::{
            issue_lease_comments_jq, lease_comments_query_suffix, live_leases_by_freshness,
            parse_lease_rows,
        };

        let Some((owner, repo)) = self.resolve_owner_repo() else {
            log::warn!("Builder step {sweep_id} on #{item}: lease-yield repository unresolved; retaining lease protection");
            return false;
        };
        let now = Utc::now();
        let ttl_minutes = crate::claim_reconciliation::resolve_lease_ttl_minutes();
        let query = lease_comments_query_suffix(now, ttl_minutes);
        let gh = self.resolved_gh();
        let read = self
            .gh_inv("guard.finished_builder_lease", AccessIntent::Read, &gh)
            .args([
                "api",
                &format!("repos/{owner}/{repo}/issues/{item}/comments{query}"),
                "--paginate",
                "--jq",
                &issue_lease_comments_jq(),
            ]);
        let Some(output) = self
            .run_counted(read)
            .ok()
            .flatten()
            .filter(|o| o.status.success())
        else {
            log::warn!("Builder step {sweep_id} on #{item}: lease-yield read failed; retaining lease protection");
            return false;
        };
        let policy = crate::comment_trust::TrustPolicy::for_root(&self.config.workspace_root);
        let rows =
            parse_lease_rows(&String::from_utf8_lossy(&policy.trusted_ndjson(&output.stdout)));
        let own = (self.published_host_id(), sweep_id.to_string());
        if !live_leases_by_freshness(&rows, Utc::now(), ttl_minutes).contains(&own) {
            return true;
        }
        let comments = Self::parse_lease_comments_json(&policy.trusted_ndjson(&output.stdout));
        self.release_builder_lease(
            item,
            sweep_id,
            Some(&comments),
            "terminal",
            "terminal",
            &format!("the Builder step is confirmed finished ({reason})."),
        )
    }

    /// Undo this step's pre-claim writes, then return `refusal` carrying the
    /// rollback's outcome. Best effort: a rollback that fails still returns the
    /// original refusal, and the outcome says `failed`.
    pub(super) fn roll_back_builder_claim(
        &mut self,
        item: u32,
        sweep_id: &str,
        wrote_lease: bool,
        loss: &Loss,
        episode_start: DateTime<Utc>,
        mut refusal: StepRefusal,
    ) -> StepRefusal {
        let yielded = wrote_lease.then(|| self.release_refused_lease(item, sweep_id, loss));
        let restored = match loss {
            Loss::Peer { .. } => None,
            Loss::Unverified => self
                .no_peer_lease_live(item, sweep_id, episode_start)
                .then(|| {
                    let ok = self.restore_label_to_ready(item).is_ok();
                    self.note_label_flip(item);
                    ok
                }),
        };
        let token = outcome(yielded, restored);
        log::info!(
            "sweep_registry: Builder claim on #{item} refused ({}): rollback {token} (#12822)",
            refusal.reason
        );
        refusal.claim = Some(Box::new(lease::ClaimFacts {
            outcome: "lease_order",
            exit_code: None,
            claim_ms: u64::try_from((Utc::now() - episode_start).num_milliseconds().max(0))
                .unwrap_or(0),
            stderr_tail: None,
            rollback: Some(token),
        }));
        refusal
    }

    /// Whether a fresh read shows no lease but this step's own live on the
    /// issue. `false` when the read fails: unknown is not "none".
    fn no_peer_lease_live(&self, item: u32, sweep_id: &str, episode_start: DateTime<Utc>) -> bool {
        let Some(comments) = self.read_order_lease_comments(item) else {
            return false;
        };
        let host = self.published_host_id();
        let live = lease_episode::in_episode(
            self,
            &comments,
            lease_episode::created_cutoff(episode_start),
            lease_episode::renewal_cutoff(episode_start),
        );
        live.iter()
            .all(|c| c.host == host && c.sweep_id == sweep_id)
    }

    /// Release this step's own lease behind a refused claim. `true` when the
    /// forge took the yield record. The peer's lease is never touched.
    fn release_refused_lease(&self, item: u32, sweep_id: &str, loss: &Loss) -> bool {
        let (earliest_host, earliest_sweep, why) = match loss {
            Loss::Peer { host, sweep } => (
                host.as_str(),
                sweep.as_str(),
                format!(
                    "a lease from sweep `{sweep}` on host `{host}` is earlier in the forge's \
                     comment order. The `loom:building` label is left alone: it is that \
                     claimant's."
                ),
            ),
            Loss::Unverified => (
                "unverified",
                "unverified",
                "its claim could not be verified, so no Builder was launched.".to_string(),
            ),
        };
        // Unread (`None`) posts the yield: the release must not depend on it.
        let comments = self.read_lease_comments(item);
        self.release_builder_lease(
            item,
            sweep_id,
            comments.as_deref(),
            earliest_host,
            earliest_sweep,
            &why,
        )
    }

    /// Turn this step's lease into a `loom:lease-yield` record: edit its own
    /// comment among `comments`, or post the record when there is none to edit
    /// or the edit fails, so a lease is never left looking live (#18064).
    fn release_builder_lease(
        &self,
        item: u32,
        sweep_id: &str,
        comments: Option<&[LeaseComment]>,
        earliest_host: &str,
        earliest_sweep: &str,
        why: &str,
    ) -> bool {
        let host = self.published_host_id();
        let body = format!(
            "<!-- loom:lease-yield host={host} sweep={sweep_id} earliest_host={earliest_host} \
             earliest_sweep={earliest_sweep} -->\n\
             This Builder step's lease (sweep `{sweep_id}` on host `{host}`) is released and no \
             Builder runs for it: {why} (#12822)",
        );
        let body = self.dashboard_comment_body(item, &body);
        self.stop_builder_lease_renewer(item, sweep_id);
        if self.edit_own_lease_comment(item, sweep_id, comments.unwrap_or_default(), &body) {
            return true;
        }
        let gh = self.resolved_gh();
        let comment = self
            .gh_inv("guard.step_lease_yield", AccessIntent::Write, &gh)
            .arg("issue")
            .arg("comment")
            .arg(item.to_string())
            .args(crate::claim_reconciliation::gh_call::loom_repo_flag())
            .arg("--body")
            .arg(body);
        match self.run_counted(comment) {
            Ok(Some(output)) if output.status.success() => true,
            Ok(Some(output)) => {
                log::warn!(
                    "step lease-yield for #{item} exited {:?}: {}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                false
            }
            Ok(None) => {
                log::warn!("step lease-yield for #{item} timed out, killed");
                false
            }
            Err(e) => {
                log::warn!("step lease-yield for #{item} failed: {e}");
                false
            }
        }
    }

    /// Stop this step's own renewal loop before its lease comment is edited: a
    /// loop mid-cycle would otherwise PATCH the old lease body back over the
    /// release. Local only, and best effort.
    fn stop_builder_lease_renewer(&self, item: u32, sweep_id: &str) {
        use crate::cli::lease_renewer::{self, Store};

        let store = Store::from_env();
        if !store.dir.is_dir() {
            return;
        }
        let root = &self.config.workspace_root;
        let repo = lease_renewer::repo_identity(
            std::env::var("LOOM_REPO").ok().as_deref(),
            &std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()),
        );
        // The sweep id names this step alone, whichever host id it published.
        if let Err(e) = lease_renewer::end_owners(
            &store,
            &repo,
            u64::from(item),
            None,
            Some(sweep_id),
            &lease_renewer::owner_is_live,
            &lease_renewer::terminate,
        ) {
            log::warn!("Builder step {sweep_id} on #{item}: could not stop its renewer: {e:#}");
        }
    }

    /// Replace this step's own lease comment with `body`. Only a lease naming
    /// this host and this sweep is a candidate. `false` when none is listed or
    /// the forge does not take the edit.
    fn edit_own_lease_comment(
        &self,
        item: u32,
        sweep_id: &str,
        comments: &[LeaseComment],
        body: &str,
    ) -> bool {
        let host = self.published_host_id();
        let Some(id) = comments
            .iter()
            .filter(|c| c.host == host && c.sweep_id == sweep_id)
            .map(|c| c.id)
            .max()
        else {
            return false;
        };
        let Some((owner, repo)) = self.resolve_owner_repo() else {
            return false;
        };
        let path = format!("repos/{owner}/{repo}/issues/comments/{id}");
        let field = format!("body={body}");
        let patch = [
            "api",
            "-X",
            "PATCH",
            path.as_str(),
            "-f",
            field.as_str(),
            "--silent",
        ];
        let gh = self.resolved_gh();
        let edit = self
            .gh_inv("guard.step_lease_release", AccessIntent::Write, &gh)
            .args(patch);
        match self.run_counted(edit) {
            Ok(Some(output)) if output.status.success() => true,
            other => {
                log::warn!(
                    "Builder step {sweep_id} on #{item}: lease comment {id} not edited ({}); \
                     posting the yield instead",
                    match other {
                        Ok(Some(output)) =>
                            String::from_utf8_lossy(&output.stderr).trim().to_string(),
                        Ok(None) => "timed out".to_string(),
                        Err(e) => e.to_string(),
                    }
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::outcome;

    #[test]
    fn the_outcome_names_what_was_undone() {
        assert_eq!(outcome(None, None), "none");
        assert_eq!(outcome(Some(true), None), "lease_yielded");
        assert_eq!(outcome(None, Some(true)), "label_restored");
        assert_eq!(outcome(Some(true), Some(true)), "both");
        assert_eq!(outcome(Some(false), None), "failed");
        assert_eq!(outcome(Some(true), Some(false)), "failed");
    }
}
