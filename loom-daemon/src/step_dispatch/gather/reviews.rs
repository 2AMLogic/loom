//! Trusted review inputs. A partial listing may resume on the next tick,
//! but only its final page makes a fingerprint available to the draw.

use super::{parse_time, take_input_read, ThreadEntry, THREAD_TTL};
use crate::comment_trust::records::reviews::{Cursor, ReviewListing, ReviewPage};
use crate::comment_trust::TrustPolicy;
use crate::forge_listing::RestIssue;
use crate::step_dispatch::input_fingerprint;

use chrono::{DateTime, Utc};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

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
            latest = latest.max(Some(submitted)).max(last_edit);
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

enum ReviewState {
    Reading(ReviewListing),
    Complete(ReviewInputs),
}

impl Default for ReviewState {
    fn default() -> Self {
        Self::Reading(ReviewListing::default())
    }
}

// A row has its own lock so an in-flight page cannot replace another
// reader's newer observation, or block a different PR's request.
type Slot = Arc<Mutex<Option<ThreadEntry<ReviewState>>>>;
type ReviewCache = HashMap<(PathBuf, String, u32), (Instant, Slot)>;

pub(super) fn reviews_for_row(
    root: &Path,
    slug: &str,
    row: &RestIssue,
    budget: &Cell<usize>,
    policy: &TrustPolicy,
    mut read: impl FnMut(Option<&Cursor>) -> Option<ReviewPage>,
) -> Option<ReviewInputs> {
    static CACHE: OnceLock<Mutex<ReviewCache>> = OnceLock::new();
    let key = (root.to_path_buf(), slug.to_owned(), row.number);
    let slot = {
        let mut cache = CACHE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.contains_key(&key) {
            if budget.get() == 0 {
                return None;
            }
            // Drop abandoned walks as well as expired completed observations.
            cache.retain(|_, (at, slot)| at.elapsed() < THREAD_TTL || Arc::strong_count(slot) > 1);
        }
        let (at, slot) = cache
            .entry(key)
            .or_insert_with(|| (Instant::now(), Slot::default()));
        *at = Instant::now();
        Arc::clone(slot)
    };
    let mut slot = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let trust = policy.digest();
    // Taking the entry before I/O drops a failed prefix. A spent budget
    // leaves the cursor in place for the next tick at the same revision.
    let mut entry = slot
        .take()
        .filter(|e| e.matches(row, &trust) && e.read_at.elapsed() < THREAD_TTL)
        .unwrap_or_else(|| ThreadEntry::new(row, &trust, ReviewState::default()));
    if let ReviewState::Reading(walk) = &mut entry.value {
        while take_input_read(budget).is_some() {
            let complete = walk.read_page(&mut read, |record| policy.trusts_json(record))?;
            entry.read_at = Instant::now();
            if complete {
                entry.value = ReviewState::Complete(ReviewInputs::from_records(&walk.records)?);
                break;
            }
        }
    }
    let observed = match &entry.value {
        ReviewState::Complete(reviews) => Some(reviews.clone()),
        ReviewState::Reading(_) => None,
    };
    *slot = Some(entry);
    observed
}

#[cfg(test)]
mod tests;
