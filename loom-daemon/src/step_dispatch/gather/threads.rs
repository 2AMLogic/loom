//! Complete, forge-scoped PR threads. Callers pay for each page from their
//! own tick budget and can share completed observations across phases.

use super::{take_input_read, ThreadEntry, THREAD_TTL};
use crate::comment_trust::records::pages::{RecordListing, RecordPage};
use crate::comment_trust::records::reviews::{self, Cursor, ReviewPage};
use crate::comment_trust::TrustPolicy;
use crate::forge_listing::RestIssue;
use crate::step_dispatch::input_fingerprint::StepInputSkip;
use crate::write_scope::probe::gitea_connection;
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) struct ForgeRepo {
    pub(super) slug: String,
    pub(super) root: PathBuf,
    endpoint: Endpoint,
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum Endpoint {
    GitHub(String),
    Gitea(String),
    Unavailable,
}

/// The API host `gh` resolves for a read or write that names none: `GH_HOST`
/// (GitHub Enterprise), else github.com. The remote URL's host is not it: an
/// SSH alias names no API.
fn gh_host() -> String {
    std::env::var("GH_HOST")
        .ok()
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "github.com".into())
}

impl ForgeRepo {
    /// The repo a tick listed: on the host that listing named, when it named
    /// one (#18139), so every later read of an item asks the same repo.
    pub(super) fn listed(root: &Path, slug: &str, listed: Option<&str>) -> Self {
        let mut repo = Self::new(root, slug);
        if let (Endpoint::GitHub(host), Some(listed)) = (&mut repo.endpoint, listed) {
            listed.clone_into(host);
        }
        repo
    }

    /// Where its reads go when a bare `gh` call would reach another host:
    /// the passes that write through `gh` must then leave the repo alone, as
    /// the write would land on a same-named repo there.
    pub(super) fn elsewhere(&self) -> Option<&str> {
        match &self.endpoint {
            Endpoint::GitHub(host) if *host != gh_host() => Some(host),
            _ => None,
        }
    }

    pub(super) fn github_host(&self) -> Option<&str> {
        match &self.endpoint {
            Endpoint::GitHub(host) => Some(host),
            _ => None,
        }
    }

    pub(super) fn new(root: &Path, slug: &str) -> Self {
        let endpoint = if crate::gitea_read::on_gitea(root) {
            gitea_connection(root)
                .map_or(Endpoint::Unavailable, |cfg| Endpoint::Gitea(cfg.base_url))
        } else {
            Endpoint::GitHub(gh_host())
        };
        Self {
            slug: slug.into(),
            root: root.into(),
            endpoint,
        }
    }

    /// Whether the issue row's update time and comment count change when a
    /// comment is edited. GitHub's do. Gitea's update time does not move on
    /// a comment edit, so a thread cached at a row revision there is good
    /// for [`THREAD_TTL`] only.
    pub(super) fn revision_covers_edits(&self) -> bool {
        matches!(self.endpoint, Endpoint::GitHub(_))
    }

    /// Protected reviews and Doctor grants rely on exclusive PR leases.
    pub(super) fn supports_pr_leases(&self) -> bool {
        matches!(self.endpoint, Endpoint::GitHub(_))
    }

    #[cfg(test)]
    pub(super) fn gitea(root: &Path, slug: &str) -> Self {
        Self {
            slug: slug.into(),
            root: root.into(),
            endpoint: Endpoint::Gitea("http://gitea.invalid".into()),
        }
    }

    #[cfg(test)]
    pub(super) fn github(root: &Path, slug: &str) -> Self {
        Self {
            slug: slug.into(),
            root: root.into(),
            endpoint: Endpoint::GitHub("github.com".into()),
        }
    }

    fn github_read(&self, op: &'static str, path: &str, include: bool) -> Option<String> {
        let Endpoint::GitHub(host) = &self.endpoint else {
            return None;
        };
        let mut args = vec!["api", path, "--hostname", host];
        if include {
            args.push("--include");
        }
        let read = crate::script_helpers::gh_route::gh_read_once_for_repo(
            op, &args, &self.root, &self.slug,
        );
        String::from_utf8(read.ok_output()?.stdout.clone()).ok()
    }

    pub(super) fn base_tip(&self, branch: &str) -> Option<String> {
        let _discovery = crate::gh_invocation::purpose::discovery();
        let mut encoded = String::new();
        for byte in branch.bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                encoded.push(char::from(byte));
            } else {
                use std::fmt::Write as _;
                write!(encoded, "%{byte:02X}").ok()?;
            }
        }
        let branch = encoded;
        let sha = match &self.endpoint {
            Endpoint::Gitea(_) => {
                let path = format!("repos/{}/branches/{branch}", self.slug);
                let (status, value) = crate::gitea_read::read(&self.root, &path).ok()?;
                if status != 200 {
                    return None;
                }
                value.pointer("/commit/id")?.as_str()?.to_ascii_lowercase()
            }
            Endpoint::GitHub(_) => {
                let path = format!("repos/{}/git/ref/heads/{branch}", self.slug);
                let reply = self.github_read("step.base_tip", &path, false)?;
                let value: Value = serde_json::from_str(&reply).ok()?;
                let object = value.get("object")?;
                if object.get("type")?.as_str()? != "commit" {
                    return None;
                }
                object.get("sha")?.as_str()?.to_ascii_lowercase()
            }
            Endpoint::Unavailable => return None,
        };
        (!sha.is_empty()).then_some(sha)
    }

    pub(super) fn is_github(&self) -> bool {
        matches!(self.endpoint, Endpoint::GitHub(_))
    }

    /// Only roster remotes on the listing's own forge name blockers here.
    pub(super) fn remote_slug(&self, url: &str) -> Option<String> {
        let gitea_host;
        let host = match &self.endpoint {
            Endpoint::GitHub(host) => host.as_str(),
            Endpoint::Gitea(base) => {
                gitea_host = crate::forge_cmd::parse_host(base)?;
                &gitea_host
            }
            Endpoint::Unavailable => return None,
        };
        crate::forge_slug::github_slug_from_url(url, host)
    }

    /// A conditional issue read also distinguishes merged and abandoned
    /// PRs. Share the notifier's ETag store and state vocabulary.
    pub(super) fn blocker_state(
        &self,
        gh: &Path,
        slug: &str,
        number: u64,
    ) -> Option<crate::stale_blocked::batch::RefState> {
        use crate::forge_etag_store::{cached_get_at, ConditionalRead, Target};
        let path = format!("repos/{slug}/issues/{number}");
        let _discovery = crate::gh_invocation::purpose::discovery();
        let body = match &self.endpoint {
            Endpoint::GitHub(host) => cached_get_at(
                ConditionalRead::new(
                    "step.blockers",
                    crate::forge_call_stats::ops::ISSUE_VIEW_STATE,
                )
                .item_scoped()
                .deferrable(crate::forge_identity::ReadClass::Hygiene),
                gh,
                Some(&self.root),
                &Target::on_host(slug, host),
                &path,
                "stale-",
            )
            .ok()??,
            Endpoint::Gitea(_) => {
                let (status, value) = crate::gitea_read::read(&self.root, &path).ok()?;
                if status != 200 {
                    return None;
                }
                return super::blockers::gitea_state(&value);
            }
            Endpoint::Unavailable => return None,
        };
        crate::stale_blocked::batch::parse_ref_state(&body).ok()
    }

    /// Resolve a ready issue's declaration on the forge that supplied the
    /// listing. An incomplete read is retried, never treated as no marker.
    pub(super) fn declaration_source(
        &self,
        number: u32,
        policy: &TrustPolicy,
    ) -> Option<super::declarations::Source> {
        use super::declarations::Source;
        let _discovery = crate::gh_invocation::purpose::discovery();
        match &self.endpoint {
            Endpoint::Gitea(_) => {
                let text =
                    crate::gitea_builder::declaration_text(&self.root, Some(&self.slug), number)
                        .ok()?;
                Some(Source::Declared(crate::capability::extract_capability_markers(&text)))
            }
            Endpoint::GitHub(_) => {
                let path = format!("repos/{}/issues/{number}", self.slug);
                let reply = self.github_read("trust.issue_object", &path, false)?;
                Source::github_issue(&serde_json::from_str(&reply).ok()?, policy)
            }
            Endpoint::Unavailable => None,
        }
    }

    pub(super) fn review_page(&self, pr: u32, cursor: Option<&Cursor>) -> Option<ReviewPage> {
        let _discovery = crate::gh_invocation::purpose::discovery();
        if matches!(self.endpoint, Endpoint::Unavailable) {
            return None;
        }
        reviews::fetch_page(&self.slug, pr, &self.root, cursor, self.github_host())
    }

    fn comment_page(&self, pr: u32, page: Option<&u32>) -> Option<RecordPage<u32>> {
        let _discovery = crate::gh_invocation::purpose::discovery();
        let path = format!("repos/{}/issues/{pr}/comments", self.slug);
        match &self.endpoint {
            Endpoint::Gitea(_) if page.is_none() => {
                crate::comment_trust::records::fetch_gitea_comment_page(&self.root, &path)
            }
            Endpoint::GitHub(_) => {
                let page = page.copied().unwrap_or(1);
                let path = format!("{path}?per_page=100&page={page}");
                let reply = self.github_read("trust.comment_listing", &path, true)?;
                let response = crate::forge_listing::parse_http_response(&reply)?;
                if response.status != 200 {
                    return None;
                }
                Some(RecordPage {
                    records: serde_json::from_str(&response.body).ok()?,
                    next: response.next_page.then_some(page + 1),
                    total: None,
                    hidden: false,
                })
            }
            _ => None,
        }
    }
}

pub(super) struct ThreadReader<'a> {
    pub(super) repo: &'a ForgeRepo,
    pub(super) policy: &'a TrustPolicy,
    pub(super) trust: &'a str,
    pub(super) tick: Instant,
}

struct Reading<C> {
    walk: RecordListing<C>,
    // A failed continuation starts over to avoid mixing snapshots. After
    // that failure, read at most one page per tick until this walk completes,
    // leaving budget for other PRs even if the same page keeps failing.
    paced: bool,
    // A partial walk whose row changed starts over too. Its first tick reads
    // one page and leaves the rest of the budget to other PRs, so a row that
    // changes every tick cannot take every read of every tick. If the row
    // then holds still, the walk continues at full pace.
    yield_once: bool,
    attempted_at: Option<Instant>,
}

impl<C> Default for Reading<C> {
    fn default() -> Self {
        Self {
            walk: RecordListing::default(),
            paced: false,
            yield_once: false,
            attempted_at: None,
        }
    }
}

enum State<C, T> {
    Reading(Reading<C>),
    Complete(T),
}

// Each PR has its own lock, so an in-flight page cannot replace a newer
// observation or block another PR's read behind the cache map.
type Slot<C, T> = Arc<Mutex<Option<ThreadEntry<State<C, T>>>>>;
type Entries<C, T> = HashMap<(ForgeRepo, u32), (Instant, Slot<C, T>)>;

pub(super) struct ThreadCache<C, T> {
    entries: Mutex<Entries<C, T>>,
    expire_complete: bool,
}

impl<C: Clone + Eq + std::hash::Hash, T: Clone> ThreadCache<C, T> {
    pub(super) fn new(expire_complete: bool) -> Self {
        Self {
            entries: Mutex::default(),
            expire_complete,
        }
    }

    /// Last time this row had budget available. A cache lookup after the
    /// budget ran out does not count as a turn.
    pub(super) fn last_turn(&self, repo: &ForgeRepo, pr: u32) -> Option<Instant> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(repo.clone(), pr))
            .map(|(at, _)| *at)
    }

    fn valid(
        &self,
        entry: &ThreadEntry<State<C, T>>,
        reader: &ThreadReader<'_>,
        row: &RestIssue,
    ) -> bool {
        entry.matches(row, reader.trust)
            && (entry.read_at.elapsed() < super::thread_ttl()
                || (!self.expire_complete
                    && reader.repo.revision_covers_edits()
                    && matches!(entry.value, State::Complete(_))))
    }

    fn cached(&self, reader: &ThreadReader<'_>, row: &RestIssue) -> Option<T> {
        let slot = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(reader.repo.clone(), row.number))
            .map(|(_, slot)| Arc::clone(slot))?;
        let entry = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = entry.as_ref().filter(|e| self.valid(e, reader, row))?;
        match &entry.value {
            State::Complete(value) => Some(value.clone()),
            State::Reading(_) => None,
        }
    }

    pub(super) fn read(
        &self,
        reader: &ThreadReader<'_>,
        row: &RestIssue,
        budget: &Cell<usize>,
        mut read: impl FnMut(Option<&C>) -> Option<RecordPage<C>>,
        finish: impl FnOnce(RecordListing<C>) -> Result<T, StepInputSkip>,
    ) -> Result<T, StepInputSkip> {
        let key = (reader.repo.clone(), row.number);
        let slot = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !entries.contains_key(&key) {
                if budget.get() == 0 {
                    return Err(StepInputSkip::NoListing);
                }
                entries.retain(|_, (at, slot)| {
                    at.elapsed() < THREAD_TTL || Arc::strong_count(slot) > 1
                });
            }
            let (at, slot) = entries
                .entry(key)
                .or_insert_with(|| (Instant::now(), Slot::default()));
            if budget.get() > 0 {
                *at = Instant::now();
            }
            Arc::clone(slot)
        };
        let mut slot = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entry = match slot.take() {
            Some(entry) if self.valid(&entry, reader, row) => entry,
            prior => {
                let mut reading = Reading::default();
                if let Some(entry) = prior.filter(|e| e.read_at.elapsed() < THREAD_TTL) {
                    if let State::Reading(old) = entry.value {
                        // A new revision invalidates the data, while a failing
                        // walk still yields budget to other rows on its retry.
                        // A walk that lost a prefix to the new revision yields
                        // for this tick.
                        reading.paced = old.paced;
                        reading.yield_once = old.walk.has_continuation();
                        reading.attempted_at = old.attempted_at;
                    }
                }
                ThreadEntry::new(row, reader.trust, State::Reading(reading))
            }
        };
        let observed = match &mut entry.value {
            State::Complete(value) => Ok(value.clone()),
            State::Reading(reading) => {
                let before = budget.get();
                let result = reading.advance(reader, budget, &mut read, finish);
                if budget.get() < before {
                    entry.read_at = Instant::now();
                }
                match result {
                    Ok(value) => {
                        entry.value = State::Complete(value.clone());
                        Ok(value)
                    }
                    Err(reason) => Err(reason),
                }
            }
        };
        *slot = Some(entry);
        observed
    }
}

impl<C: Clone + Eq + std::hash::Hash> Reading<C> {
    fn advance<T>(
        &mut self,
        reader: &ThreadReader<'_>,
        budget: &Cell<usize>,
        read: &mut impl FnMut(Option<&C>) -> Option<RecordPage<C>>,
        finish: impl FnOnce(RecordListing<C>) -> Result<T, StepInputSkip>,
    ) -> Result<T, StepInputSkip> {
        if self.attempted_at == Some(reader.tick) {
            return Err(StepInputSkip::NoListing);
        }
        while take_input_read(budget).is_some() {
            self.attempted_at = Some(reader.tick);
            let had_prefix = self.walk.has_continuation();
            match self
                .walk
                .read_page(&mut *read, |record| reader.policy.trusts_json(record))
            {
                Some(true) => {
                    let result = finish(std::mem::take(&mut self.walk));
                    self.paced |= result.is_err() && had_prefix;
                    return result;
                }
                Some(false) if self.paced || std::mem::take(&mut self.yield_once) => break,
                Some(false) => {}
                None => {
                    self.walk = RecordListing::default();
                    self.paced |= had_prefix;
                    self.yield_once = false;
                    break;
                }
            }
        }
        Err(StepInputSkip::NoListing)
    }
}

/// `things` with the threads that last had comment-read budget longest ago
/// first, and those that never had any ahead of them (`pr` names a thing's
/// thread). Every pass that walks threads against a shared page budget reads
/// in this order, so a thread that spends a whole tick's budget is behind
/// the ones it kept waiting on the next tick. Only the read order changes.
pub(super) fn in_comment_turn_order<T>(
    repo: &ForgeRepo,
    things: impl IntoIterator<Item = T>,
    pr: impl Fn(&T) -> Option<u32>,
) -> Vec<T> {
    let mut things: Vec<T> = things.into_iter().collect();
    things.sort_by_cached_key(|thing| pr(thing).and_then(|pr| comments().last_turn(repo, pr)));
    things
}

fn comments() -> &'static ThreadCache<u32, Vec<Value>> {
    static COMMENTS: OnceLock<ThreadCache<u32, Vec<Value>>> = OnceLock::new();
    COMMENTS.get_or_init(|| ThreadCache::new(false))
}

impl ThreadReader<'_> {
    pub(super) fn cached_comments(&self, row: &RestIssue) -> Option<Vec<Value>> {
        comments().cached(self, row)
    }

    pub(super) fn comments(
        &self,
        row: &RestIssue,
        budget: &Cell<usize>,
    ) -> Result<Vec<Value>, StepInputSkip> {
        self.comment_pages(row, budget, |page| self.repo.comment_page(row.number, page))
    }

    /// The thread behind a release whose label and record are written
    /// through `gh` (the no-change hold). Only a thread `gh` itself supplied
    /// is offered: a record read from another forge would be answered with a
    /// write the client sends elsewhere, where a 404 reads as done. On any
    /// other forge the thread is unread and the hold stands.
    pub(super) fn comments_written_through_gh(
        &self,
        row: &RestIssue,
        budget: &Cell<usize>,
    ) -> Option<Vec<Value>> {
        self.pages_written_through_gh(row, budget, |page| self.repo.comment_page(row.number, page))
    }

    pub(super) fn pages_written_through_gh(
        &self,
        row: &RestIssue,
        budget: &Cell<usize>,
        read: impl FnMut(Option<&u32>) -> Option<RecordPage<u32>>,
    ) -> Option<Vec<Value>> {
        if !self.repo.is_github() || self.repo.elsewhere().is_some() {
            return None;
        }
        self.comment_pages(row, budget, read).ok()
    }

    pub(super) fn comment_pages(
        &self,
        row: &RestIssue,
        budget: &Cell<usize>,
        read: impl FnMut(Option<&u32>) -> Option<RecordPage<u32>>,
    ) -> Result<Vec<Value>, StepInputSkip> {
        comments().read(self, row, budget, read, |walk| {
            walk.into_complete_comments(row.comments.map(|n| n as usize))
                .ok_or(StepInputSkip::CountMismatch)
        })
    }
}
