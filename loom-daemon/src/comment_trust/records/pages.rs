//! Integrity checks shared by paged comment and review listings.

use serde_json::Value;
use std::collections::HashSet;

pub(crate) struct RecordPage<C> {
    pub records: Vec<Value>,
    pub next: Option<C>,
    pub total: Option<usize>,
    /// `total` also counts records this caller is not shown (another
    /// reviewer's unsubmitted draft on Gitea). The forge pages the full set
    /// and filters each page afterwards, so a page can come back short or
    /// empty before the listing ends.
    pub hidden: bool,
}

pub(crate) struct RecordListing<C> {
    next: Option<C>,
    cursors: HashSet<C>,
    ids: HashSet<u64>,
    total: Option<usize>,
    /// Pages read, and the most records one of them returned.
    pages: usize,
    widest: usize,
    pub(crate) records: Vec<Value>,
}

impl<C: Clone + Eq + std::hash::Hash> RecordListing<C> {
    /// Reject a moving count, overlapping pages or a looping cursor. An
    /// advertised total must match the raw count, including untrusted authors.
    ///
    /// A total that counts hidden records ([`RecordPage::hidden`]) bounds the
    /// raw count instead, and decides where the listing ends: the forge's
    /// page size is at least the widest page seen, so once that many records
    /// per page read cover the total, every underlying page has been asked.
    /// An empty page before that point is not the end.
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
        let page_len = page.records.len();
        for record in page.records {
            if !self.ids.insert(record["id"].as_u64()?) {
                return None;
            }
            if keep(&record) {
                self.records.push(record);
            }
        }
        self.pages += 1;
        self.widest = self.widest.max(page_len);
        if let (true, Some(total)) = (page.hidden, self.total) {
            if self.ids.len() > total {
                return None;
            }
            let covered = self.pages.saturating_mul(self.widest.max(1)) >= total;
            self.next = if covered { None } else { Some(page.next?) };
            return Some(covered);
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
            pages: 0,
            widest: 0,
            records: Vec::new(),
        }
    }
}

impl<C> RecordListing<C> {
    pub(crate) fn has_continuation(&self) -> bool {
        self.next.is_some()
    }

    /// Finish an issue comment listing. Its endpoint total takes precedence:
    /// Gitea's issue count can also include formal reviews. Without a total,
    /// compare the available row count against every distinct ID, including
    /// comments excluded by the trust policy.
    pub(crate) fn into_complete_comments(self, row_count: Option<usize>) -> Option<Vec<Value>> {
        if self.has_continuation()
            || self
                .total
                .or(row_count)
                .is_some_and(|n| n != self.ids.len())
        {
            return None;
        }
        Some(self.records)
    }
}
