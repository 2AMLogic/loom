//! Integrity checks shared by paged comment and review listings.

use serde_json::Value;
use std::collections::HashSet;

pub(crate) struct RecordPage<C> {
    pub records: Vec<Value>,
    pub next: Option<C>,
    pub total: Option<usize>,
}

pub(crate) struct RecordListing<C> {
    next: Option<C>,
    cursors: HashSet<C>,
    ids: HashSet<u64>,
    total: Option<usize>,
    pub(crate) records: Vec<Value>,
}

impl<C: Clone + Eq + std::hash::Hash> RecordListing<C> {
    /// Reject a moving count, overlapping pages or a looping cursor. An
    /// advertised total must match the raw count, including untrusted authors.
    pub(crate) fn read_page(
        &mut self,
        read: impl FnOnce(Option<&C>) -> Option<RecordPage<C>>,
        keep: impl Fn(&Value) -> bool,
    ) -> Option<bool> {
        let page = read(self.next.as_ref())?;
        if let Some(total) = page.total {
            if self.total.is_some_and(|expected| expected != total) {
                return None;
            }
            self.total = Some(total);
        }
        if let Some(cursor) = &page.next {
            if self.cursors.len() >= 999 || !self.cursors.insert(cursor.clone()) {
                return None;
            }
        }
        for record in page.records {
            if !self.ids.insert(record["id"].as_u64()?) {
                return None;
            }
            if keep(&record) {
                self.records.push(record);
            }
        }
        self.next = page.next;
        if self
            .total
            .is_some_and(|n| self.ids.len() > n || (self.next.is_none() && self.ids.len() != n))
        {
            return None;
        }
        Some(self.next.is_none())
    }
}

impl<C> Default for RecordListing<C> {
    fn default() -> Self {
        Self {
            next: None,
            cursors: HashSet::new(),
            ids: HashSet::new(),
            total: None,
            records: Vec::new(),
        }
    }
}

impl<C> RecordListing<C> {
    pub(crate) fn has_continuation(&self) -> bool {
        self.next.is_some()
    }

    pub(crate) fn count(&self) -> usize {
        self.ids.len()
    }
}
