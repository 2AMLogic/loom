//! Champion's `recency` criterion (`champion-pr-merge.md`), in code (#17869).
//!
//! # Why this is not prose
//!
//! The `auto` prompt profile runs Champion on the short contract
//! (`defaults/roles/minimal/champion.md`), which stated the label, CI and
//! hold gates of a merge but not recency. The rule lived only in the long
//! file, so a daemon Champion under `auto` could merge an approved PR that
//! nobody had touched for days: stale on `main`, and older than the drift it
//! would have been rebased through. Merge-risk is a judgement made by reading
//! a diff, so it stays in the prompt; recency is arithmetic over the PR's own
//! dates, so it is decided here once, and the contract only branches on the
//! answer.
//!
//! # The rule
//!
//! A PR is **stale** when more than [`LIMIT_HOURS`] have passed since its last
//! **real activity**, the latest of:
//!
//! - a commit (`commit.committer.date` of the PR's commit listing: a bot
//!   cannot push code on the author's behalf, so a commit is always real);
//! - a **trusted** comment (#9548) that is neither Champion's own output nor
//!   Loom's PR-lease bookkeeping (#6843, #13921). A body containing
//!   `champion:`, `Automated by Champion role` or the `<!-- loom:pr-lease`
//!   record frame is not activity:
//!   Champion's step posts its lease record before it reads the criteria, and
//!   its notices are its own, so counting either would reset the clock on
//!   every tick and the rule could never fire;
//! - the PR's `created_at`, the floor, so a PR with no commit listed and no
//!   comment ages from the day it was opened instead of reading as fresh.
//!
//! `updatedAt` is never read: GitHub bumps it on any write.
//!
//! **The boundary is strictly more than 24 hours**, the criterion as the long
//! file states it. That file's own shell truncates the age to whole hours and
//! fails at `-gt 24`, so it fires from 25 h; this check fires up to an hour
//! sooner, which only routes a PR to Doctor earlier.
//!
//! **A date more than [`SKEW_MINUTES`] ahead of the check is an error**, and
//! so is a stale result from fewer commits than the pull counts.
//!
//! **An input that is missing or cannot be parsed is an error, never a
//! verdict.** The commit or comment that cannot be dated may be the latest
//! activity, and reading it as absent calls a fresh PR stale. The caller
//! exits and merges nothing, as it does for any other failed read.

use chrono::{DateTime, Utc};
use serde_json::Value;

/// The first token of every `champion-hold recency` stdout line.
pub const RECENCY_SENTINEL: &str = "LOOM-CHAMPION-RECENCY";

/// Hours without real activity after which a PR is stale.
pub const LIMIT_HOURS: i64 = 24;

/// Clock skew tolerated on an activity date later than the check. A date
/// further ahead than this says nothing about when the activity happened.
pub const SKEW_MINUTES: i64 = 5;

/// What makes a trusted comment Champion's own bookkeeping rather than
/// activity: its markers, its signature, and Loom's PR-lease records.
const INACTIVE: [&str; 3] = [
    "champion:",
    "Automated by Champion role",
    "<!-- loom:pr-lease",
];

/// Whether a trusted comment body is activity. The long file's test as
/// substrings, with the lease record matched by its comment frame, so prose
/// that merely names the record is still activity.
#[must_use]
pub fn is_activity(body: &str) -> bool {
    !INACTIVE.iter().any(|marker| body.contains(marker))
}

/// Whether a PR is inside the recency window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Real activity within the last [`LIMIT_HOURS`].
    Fresh,
    /// More than [`LIMIT_HOURS`] without real activity: never merged as is.
    Stale,
}

impl State {
    /// The `state=` token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            State::Fresh => "fresh",
            State::Stale => "stale",
        }
    }
}

/// The recency of one PR at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Inside or outside the window.
    pub state: State,
    /// When the last real activity happened, as the forge wrote it. It is the
    /// stale notice's episode key (`champion:stale-pr-notice:<last>`), so one
    /// stretch of inactivity is commented on once.
    pub last: String,
    /// The moment of the check less `last`.
    pub age: chrono::Duration,
}

impl Verdict {
    /// The stdout line: `LOOM-CHAMPION-RECENCY state=<s> pr=<N> last=<RFC 3339>
    /// age=<seconds>`.
    #[must_use]
    pub fn line(&self, pr: u64) -> String {
        format!(
            "{RECENCY_SENTINEL} state={} pr={pr} last={} age={}",
            self.state.as_str(),
            self.last,
            self.age.num_seconds()
        )
    }
}

/// An RFC 3339 field with the text it was read from, or `what` is missing.
fn dated<'a>(
    field: &'a Value,
    what: &'static str,
) -> Result<(DateTime<Utc>, &'a str), &'static str> {
    let raw = field.as_str().filter(|raw| !raw.is_empty()).ok_or(what)?;
    let at = DateTime::parse_from_rfc3339(raw)
        .map_err(|_| what)?
        .with_timezone(&Utc);
    Ok((at, raw))
}

/// The recency of a PR at `now`. `pull` is its REST pull object, `commits` its
/// REST commit listing and `trusted` its trusted comment records, oldest
/// first (`comment_trust`). `Err` names the input that could not be read.
pub fn evaluate(
    pull: &Value,
    commits: &[Value],
    trusted: &[Value],
    now: DateTime<Utc>,
) -> Result<Verdict, &'static str> {
    let null = Value::Null;
    let mut newest = dated(pull.get("created_at").unwrap_or(&null), "created_at")?;
    for commit in commits {
        let at = dated(commit.pointer("/commit/committer/date").unwrap_or(&null), "commit date")?;
        if at.0 > newest.0 {
            newest = at;
        }
    }
    for comment in trusted {
        let body = comment
            .get("body")
            .and_then(Value::as_str)
            .ok_or("comment body")?;
        if !is_activity(body) {
            continue;
        }
        let field = ["created_at", "createdAt"]
            .iter()
            .find_map(|key| comment.get(*key))
            .unwrap_or(&null);
        let at = dated(field, "comment date")?;
        if at.0 > newest.0 {
            newest = at;
        }
    }
    let age = now - newest.0;
    // Only the newest date can be furthest ahead. A misconfigured committer
    // clock would otherwise hold the PR fresh until real time caught up.
    if age < -chrono::Duration::minutes(SKEW_MINUTES) {
        return Err("activity date (in the future)");
    }
    let state = if age > chrono::Duration::hours(LIMIT_HOURS) {
        // The commit listing stops at 250. A commit it left out may be the
        // latest activity, so a cut-short listing can prove fresh, not stale.
        let total = pull.get("commits").and_then(Value::as_u64);
        if total.is_none_or(|total| total > commits.len() as u64) {
            return Err("commits (listing incomplete)");
        }
        State::Stale
    } else {
        State::Fresh
    };
    Ok(Verdict {
        state,
        last: newest.1.to_string(),
        age,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
