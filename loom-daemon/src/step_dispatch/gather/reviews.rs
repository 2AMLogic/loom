//! Trusted review inputs. A partial listing may resume on the next tick,
//! but only its final page makes a fingerprint available to the draw.

use super::parse_time;
use super::threads::{ThreadCache, ThreadReader};
use crate::comment_trust::records::reviews::{Cursor, ReviewPage};
use crate::forge_listing::RestIssue;
use crate::step_dispatch::input_fingerprint;
use crate::step_dispatch::input_fingerprint::StepInputSkip;

use chrono::{DateTime, Utc};
use std::cell::Cell;
use std::sync::OnceLock;

/// Review identity and ordering evidence from a complete trusted listing.
/// A dismissal can postdate the latest submission.
#[derive(Clone)]
pub(super) struct ReviewInputs {
    pub(super) fingerprint: String,
    latest: Option<DateTime<Utc>>,
    dismissed: bool,
    /// A review from a forge that supplies no edit clock cannot prove that
    /// the hold covered its current body.
    edit_time_unknown: bool,
}

impl ReviewInputs {
    pub(super) fn from_records(records: &[serde_json::Value]) -> Option<Self> {
        let fingerprint = input_fingerprint::trusted_from_reviews(records)?;
        let mut latest = None;
        let mut edit_time_unknown = false;
        for r in records {
            let submitted = parse_time(r.get("submitted_at").and_then(serde_json::Value::as_str))?;
            let last_edit = match r.get("last_edited_at") {
                Some(serde_json::Value::Null) => None,
                Some(value) => Some(parse_time(value.as_str())?),
                None => {
                    edit_time_unknown = true;
                    None
                }
            };
            // Gitea reports a draft's creation as `submitted_at` and the
            // submission itself only in `updated_at`, so a draft written
            // before a hold and submitted after it is newer than the hold.
            let updated = match r.get("updated_at") {
                None | Some(serde_json::Value::Null) => None,
                Some(value) => Some(parse_time(value.as_str())?),
            };
            latest = latest.max(Some(submitted)).max(last_edit).max(updated);
        }
        Some(Self {
            fingerprint,
            latest,
            dismissed: records.iter().any(|r| {
                r["state"]
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("dismissed"))
            }),
            edit_time_unknown,
        })
    }

    /// A dismissal or a timestamp tie reaches the captain. An older review
    /// with no edit clock cannot establish which revision the hold covered.
    pub(super) fn predates(&self, hold: DateTime<Utc>) -> Option<bool> {
        if self.dismissed || self.latest.is_some_and(|at| at >= hold) {
            Some(false)
        } else {
            (!self.edit_time_unknown).then_some(true)
        }
    }
}

pub(super) fn reviews_for_row(
    reader: &ThreadReader<'_>,
    row: &RestIssue,
    budget: &Cell<usize>,
    read: impl FnMut(Option<&Cursor>) -> Option<ReviewPage>,
) -> Option<ReviewInputs> {
    static CACHE: OnceLock<ThreadCache<Cursor, ReviewInputs>> = OnceLock::new();
    CACHE
        .get_or_init(|| ThreadCache::new(true))
        .read(reader, row, budget, read, |mut walk| {
            // An unsubmitted draft the caller can see (its own) is not an
            // input: it has no submission time and no one else can read it.
            walk.records.retain(|r| {
                !r["state"]
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("pending"))
            });
            ReviewInputs::from_records(&walk.records).ok_or(StepInputSkip::NoListing)
        })
        .ok()
}

#[cfg(test)]
mod tests;
