//! `lease pr` beside a record-only claim (#18065).
//!
//! With `fleetDispatch.recordOnlyClaims` a Curator's or a promotion's claim
//! is the captain's record alone: the forge holds no lease comment for it, so
//! a claimant that reads only the forge cannot see it. `claim` and `check`
//! therefore ask the record too, for the two roles that can be held so:
//!
//! - **The step's own session** finds the record-only file beside its lease
//!   file ([`crate::pr_lease_reap::record_only_for`]): the claim is its own,
//!   nothing is posted, and `check` says `held-self`. A peer's live lease
//!   comment still comes first.
//! - **Anyone else** (an attended session, a by-hand claim) stands down when
//!   the record holds the item record-only for the same role. `claim` asks
//!   twice: before the post, so no comment is created, and after it, so a
//!   grant made in between is not missed. The captain grants before the
//!   step's pre-claim reads the thread, so either that read sees this
//!   claimant's comment or this second question sees the grant.
//! - **No answer**, on a host with the switch on: a claim with no `--step`
//!   waits (exit 5), as the daemon's own claim of such a step does. With the
//!   switch off the forge decides, as before. A `--step` claim is the
//!   daemon's pre-claim, which already has the captain's answer.

use std::path::Path;

use super::{Ctx, Role};
use crate::fleet_dispatch::worker::{self, Held};
use crate::step_role::StepRole;

/// What the captain's record means for one claimant who is not the step it
/// was granted to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Record {
    /// Nothing the forge does not already show.
    Clear,
    /// The item is held record-only, for the host named when one is.
    Held(Option<String>),
    /// The captain could not say, and this host must not assume.
    Unknown,
}

/// Read `held` (the captain's answer, or none) for a claimant of `role`.
/// `wait` is whether an unanswered question stops this claimant. Pure.
pub(super) fn judge(held: Option<&Held>, role: Role, wait: bool) -> Record {
    match held {
        Some(Held::Row {
            host,
            step,
            record_only: true,
            ..
        }) if step
            .parse::<StepRole>()
            .is_ok_and(|s| s.role_name() == role.as_str()) =>
        {
            Record::Held(host.clone())
        }
        None | Some(Held::Rebuilding) if wait => Record::Unknown,
        _ => Record::Clear,
    }
}

/// Whether a claim of this role and `--step` can collide with a record-only
/// one: a Curator's, or a Champion's that is not a merge.
fn applies(role: Role, step: Option<StepRole>) -> bool {
    matches!(role, Role::Curator | Role::Champion) && step != Some(StepRole::ChampionMerge)
}

/// A by-hand or in-session `lease pr` may run in a managed repo whose own
/// config says nothing about fleet dispatch, which is a property of the host:
/// read it from the daemon's workspace then, as the daemon does. Called once
/// by the verbs' production entry, never by a test's context.
pub(super) fn adopt_host_root(role: Role, root: &Path) {
    if !matches!(role, Role::Curator | Role::Champion) || worker::endpoint(root).is_some() {
        return;
    }
    let daemon = std::env::var_os(crate::ram_scope_limit::DAEMON_WORKSPACE_ENV)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(super::super::common::primary_workspace_root_from_daemon);
    if let Some(daemon) = daemon.filter(|d| worker::endpoint(d).is_some()) {
        worker::set_host_root(&daemon);
    }
}

impl Ctx {
    /// Whether this claimant is the step the record-only grant went to.
    pub(super) fn owns_record(&self) -> bool {
        crate::pr_lease_reap::record_only_for(
            self.lease_file.as_deref(),
            self.pr(),
            self.me.role.as_str(),
        )
    }

    /// What the captain's record says to this claimant ([`Record`]). Asks
    /// nothing for a role that is never held record-only, for the daemon's
    /// own pre-claim (`--lease-deferred`, which holds the grant) and outside
    /// fleet mode.
    pub(super) fn captain_record(&self) -> Record {
        let root = &self.gh.root;
        if self.common.lease_deferred
            || !applies(self.me.role, self.common.step)
            || worker::host_endpoint(root).is_none()
        {
            return Record::Clear;
        }
        let Ok(item) = u32::try_from(self.pr()) else {
            return Record::Clear;
        };
        let wait = self.common.step.is_none() && worker::record_only_enabled(root);
        judge(worker::held(root, item).as_ref(), self.me.role, wait)
    }

    /// The stand-down of a claim the record refuses: its line and exit code.
    /// `None` when the claim may go on.
    pub(super) fn captain_refusal(&self) -> Option<i32> {
        match self.captain_record() {
            Record::Clear => None,
            Record::Held(host) => {
                self.say(&format!(
                    "PEER_LEASE the captain's record holds the {} claim (host={}), with no lease \
                     comment (#18065) — stand down",
                    self.me.role.as_str(),
                    host.as_deref().unwrap_or("unnamed"),
                ));
                Some(super::EXIT_PEER)
            }
            Record::Unknown => {
                self.say(
                    "the captain could not say who holds this item, and record-only claims are \
                     on (#18065) — no claim taken, try again later",
                );
                Some(super::EXIT_UNVERIFIED)
            }
        }
    }

    /// `check`'s lines and exit code when the record, not the thread, decides
    /// (the thread shows no live lease of this role). `None` otherwise.
    pub(super) fn record_check(&self) -> Option<(Vec<String>, i32)> {
        if self.owns_record() {
            return Some((vec!["PR_LEASE_STATE=held-self".to_string()], super::EXIT_HELD));
        }
        match self.captain_record() {
            Record::Clear => None,
            Record::Held(host) => {
                let mut lines = vec!["PR_LEASE_STATE=held-peer".to_string()];
                if let Some(host) = host {
                    lines.push(format!("PR_LEASE_HOLDER_HOST={host}"));
                }
                Some((lines, super::EXIT_PEER))
            }
            Record::Unknown => {
                Some((vec!["PR_LEASE_STATE=unknown".to_string()], super::EXIT_UNVERIFIED))
            }
        }
    }
}
