//! #18047: an ordinary Judge pass that ended without a verdict, on the
//! captain's ledger ([`crate::fleet_dispatch::no_verdict`]) as well as on its
//! released lease comment, and the per-head bound's count over both.

use super::*;
use crate::fleet_dispatch::no_verdict::same_pass;
use crate::fleet_dispatch::no_verdict_client as ledger;
use crate::fleet_dispatch::proto::NoVerdictPass;
use crate::judge_backstop::{self as rules, NoVerdict, PassRole, Review};
use crate::sweep_registry::step_lease_owner::role_lease_fields;

/// Whether `record` is the pass the ledger keeps: a Judge's own release of an
/// ordinary first review, with no gate refusal. Reaped passes, protected
/// second reviews and Doctor passes are still read from the comments alone.
fn kept(record: &NoVerdict) -> bool {
    record.role == PassRole::Judge
        && record.review == Review::First
        && record.refused.is_none()
        && record.reaped.is_none()
}

/// The ledger's passes that no trusted row in `rows` already speaks for: a
/// row that records the same pass (the caller counts it) or one an operator
/// cleared. Pure.
fn unseen(passes: Vec<NoVerdictPass>, rows: &[RoleLeaseRow]) -> Vec<NoVerdictPass> {
    let seen: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let record = rules::parse(&row.body).or_else(|| rules::parse_cleared(&row.body))?;
            let fields = role_lease_fields(&row.body)?;
            (record.role == PassRole::Judge && record.refused.is_none())
                .then_some((record.head, (fields.host, fields.sweep, row.id)))
        })
        .collect();
    passes
        .into_iter()
        .filter(|p| {
            !seen
                .iter()
                .any(|(head, key)| p.head.eq_ignore_ascii_case(head) && same_pass(p.key(), *key))
        })
        .collect()
}

impl Ctx {
    /// Give the captain the pass this identity's released row `id` records.
    /// The captain counts a repeated one once, so a retried release, or the
    /// daemon's reap after one that was cut short, sends it again. Never the
    /// exit code: the comment still records the pass.
    pub(super) fn keep_pass(&self, id: u64, record: &NoVerdict) {
        let Ok(repo) = &self.gh.write_repo else {
            return;
        };
        if !kept(record) {
            return;
        }
        let pass = NoVerdictPass {
            head: record.head.clone(),
            labels: record.labels.clone(),
            lease_host: self.me.host.clone(),
            sweep: self.me.sweep.clone(),
            lease: id,
            at: (self.now)(),
        };
        if let Err(why) = ledger::record(&self.gh.root, repo, self.pr(), &pass) {
            self.say(&format!(
                "the captain did not record this no-verdict pass ({why}); the released lease \
                 comment does (#18047)"
            ));
        }
    }

    /// The captain's passes at `head` that `rows` do not show, and that are
    /// not the one this release just recorded on row `own`.
    pub(super) fn kept_passes(
        &self,
        rows: &[RoleLeaseRow],
        head: &str,
        own: u64,
    ) -> Vec<(DateTime<Utc>, NoVerdict)> {
        let Ok(repo) = &self.gh.write_repo else {
            return Vec::new();
        };
        let passes = match ledger::read(&self.gh.root, repo, self.pr(), head) {
            Ok(passes) => passes.unwrap_or_default(),
            Err(why) => {
                self.say(&format!(
                    "the captain's no-verdict passes could not be read ({why}); counting the \
                     lease comments alone (#18047)"
                ));
                return Vec::new();
            }
        };
        let me = (self.me.host.as_str(), self.me.sweep.as_str(), own);
        unseen(passes, rows)
            .into_iter()
            .filter(|p| self.me.role != Role::Judge || !same_pass(p.key(), me))
            .map(|p| {
                let record = NoVerdict {
                    head: p.head.to_ascii_lowercase(),
                    labels: p.labels,
                    refused: None,
                    reaped: None,
                    role: PassRole::Judge,
                    review: Review::First,
                };
                (p.at, record)
            })
            .collect()
    }
}

/// `backstop-clear`'s share of the ledger: the same PR, head and window as
/// the comments it rewrites. `Err` when the captain may still count them.
pub(super) fn clear(gh: &Gh, pr: u64, head: &str) -> Result<(), String> {
    let Ok(repo) = &gh.write_repo else {
        return Ok(());
    };
    ledger::clear(&gh.root, repo, pr, head)
        .map(|_| ())
        .map_err(|why| {
            format!(
                "the comments are cleared, but the captain's no-verdict passes may not be \
                 ({why}); run it again with --pr {pr} (#18047)"
            )
        })
}
