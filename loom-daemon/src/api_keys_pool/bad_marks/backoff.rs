//! Per-key transient refusal history and idempotent launch-log ingestion.
use super::*;
use crate::api_keys_pool::{classify::Classification, reset};
use crate::tokens_pool::locking::STALE_LOCK_THRESHOLD;
use serde::{Deserialize, Serialize};
mod deferred;
use deferred::Receipt;

const HISTORY: usize = 7; // From the seventh refusal even the minimum jitter reaches the cap.
const LOCAL_REASON: &str = "rate-limited (local Z.ai exponential backoff)";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Streak {
    failures: usize,
    #[serde(default)]
    last_success_ms: u64,
    #[serde(default, rename = "recent_refusals_ms")]
    recent: Vec<HistoryEntry>,
    // The count immediately before the retained history. Older stores saved
    // only the total and their last few refusals.
    #[serde(default)]
    prefix_failures: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    provisional: Vec<Change>,
    // The last response in a launch may still acquire a body or trailers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    log_holds: BTreeMap<String, HorizonUpdate>,
    cursors: BTreeMap<String, Cursor>,
    // An in-run exhaustion may arrive before exit processes the responses
    // preceding it. Give it a cursor without advancing past that prefix.
    #[serde(default, skip_serializing_if = "WatchedLogs::is_empty")]
    watched: WatchedLogs,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct WatchedLogs {
    cursors: BTreeMap<String, Cursor>,
    holds: BTreeMap<String, HorizonUpdate>,
    // Earlier live responses have become independent holds. Exit can still
    // encounter an unobserved response between any two of these positions.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    settled: BTreeMap<String, Vec<usize>>,
    // First observation times for responses whose outcome is left to exit
    // ingest. Recording their time must not advance either response cursor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deferred_at: BTreeMap<String, BTreeMap<usize, u64>>,
}

impl WatchedLogs {
    fn is_empty(&self) -> bool {
        self.cursors.is_empty() && self.deferred_at.is_empty()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum HistoryEntry {
    // Earlier stores retained only timestamps. They still contribute to the streak.
    Legacy(u64),
    Success {
        success_ms: u64,
        // Earlier stores may already have folded refusals after this reset
        // into their prefix, before the first timestamp they retained.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        omitted_after: Option<usize>,
    },
    Response {
        at_ms: u64,
        class: Option<String>,
        jitter: i32,
        origin: Option<(String, usize)>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        superseded: bool,
    },
}

impl HistoryEntry {
    fn local_mark(&self, name: &str, failures: usize) -> Option<BadMark> {
        let Self::Response {
            at_ms,
            class,
            jitter,
            superseded: false,
            ..
        } = self
        else {
            return None;
        };
        Some(BadMark {
            name: name.to_owned(),
            reason: LOCAL_REASON.to_owned(),
            marked_at: at_ms / 1000,
            resets_at: Some((at_ms / 1000).saturating_add(delay(failures, *jitter))),
            model_class: class.clone(),
            observed_at: Some(at_ms / 1000),
            operator: None,
        })
    }

    fn advance(&self, failures: usize) -> usize {
        match self {
            Self::Success { omitted_after, .. } => omitted_after.unwrap_or(0),
            _ => failures.saturating_add(1),
        }
    }

    fn at_ms(&self) -> u64 {
        match self {
            Self::Legacy(t)
            | Self::Response { at_ms: t, .. }
            | Self::Success { success_ms: t, .. } => *t,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Cursor {
    Legacy(usize),
    Response { line: usize, end: usize, at_ms: u64 },
}

/// How long after its last response a launch's replay position is kept: the
/// default launch-log retention (30 days), since identical bytes can be
/// replayed until the log is deleted. A
/// replay past the maximum hold plus this grace cannot change a live mark.
const CURSOR_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;

impl Cursor {
    fn expired(&self, now: u64) -> bool {
        matches!(self, Self::Response { at_ms, .. } if at_ms / 1000 + CURSOR_RETENTION_SECS < now)
    }

    fn line(&self) -> usize {
        match self {
            Self::Legacy(line) | Self::Response { line, .. } => *line,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusalObservation {
    New,
    LiveExhaustion,
    RefineOnly,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum ZaiResponse {
    Success {
        at_ms: u64,
    },
    Refusal {
        at_ms: u64,
    },
    Hold {
        at_ms: u64,
        until: u64,
        kind: Classification,
        source: reset::CooldownSource,
    },
}

#[derive(Clone)]
pub(crate) enum ZaiObservation {
    Response(ZaiResponse),
    LogSeen {
        at_ms: u64,
    },
    LogSuccess {
        at_ms: u64,
        live: bool,
    },
    LogResponse {
        observation: RefusalObservation,
        at_ms: u64,
        class: Classification,
        evidence: String,
        window: Option<u64>,
    },
}

fn delay(failures: usize, jitter_percent: i32) -> u64 {
    let nominal = 30_u64 << failures.min(6);
    (nominal * (100 + jitter_percent) as u64 / 100).min(900)
}

#[derive(Clone, Serialize, Deserialize)]
struct Change {
    before: Option<BadMark>,
    after: Option<BadMark>,
}

impl Change {
    fn class(&self) -> Option<&str> {
        self.after
            .as_ref()
            .or(self.before.as_ref())
            .and_then(|m| m.model_class.as_deref())
    }

    // Compare both sides under the pool lock. A legacy daemon or an operator
    // may have edited this scope since this change was prepared.
    fn replace(&self, marks: &mut Vec<BadMark>, name: &str, reverse: bool) -> bool {
        let (expected, replacement) = if reverse {
            (&self.after, &self.before)
        } else {
            (&self.before, &self.after)
        };
        let index = marks
            .iter()
            .position(|m| m.name == name && m.model_class.as_deref() == self.class());
        if index.map(|i| &marks[i]) != expected.as_ref() {
            return false;
        }
        match (index, replacement) {
            (Some(i), Some(mark)) => marks[i] = mark.clone(),
            (Some(i), None) => {
                marks.remove(i);
            }
            (None, Some(mark)) => marks.push(mark.clone()),
            (None, None) => return false,
        }
        true
    }
}

fn changes(name: &str, before: &[BadMark], after: &[BadMark]) -> Vec<Change> {
    let scopes: std::collections::BTreeSet<_> = before
        .iter()
        .chain(after)
        .filter(|m| m.name == name)
        .map(|m| &m.model_class)
        .collect();
    scopes
        .into_iter()
        .filter_map(|class| {
            let get = |marks: &[BadMark]| {
                marks
                    .iter()
                    .find(|m| m.name == name && &m.model_class == class)
                    .cloned()
            };
            let (before, after) = (get(before), get(after));
            (before != after).then_some(Change { before, after })
        })
        .collect()
}

// Prepare just this account and the affected scopes. A large unrelated mark need
// not fit in the journal. Both data files can be installed again after a crash.
#[derive(Serialize, Deserialize)]
struct Pending {
    account: String,
    streak: Streak,
    changes: Vec<Change>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<u128>,
}

pub(super) fn state_path(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".bad_accounts.backoff.json")
}

pub(super) fn pending_path(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".bad_accounts.backoff.pending.json")
}

pub(super) fn state_exists(root: &Path) -> bool {
    state_path(root).exists() || pending_path(root).exists() || deferred::dir(root).exists()
}

/// Successes can reset a future streak or shorten an existing hold. With the
/// lock free, install whatever is pending and return `None` (the committed
/// files are then authoritative). While a peer holds the lock, compute the
/// answer it will install, in memory and without writing: the journal and
/// every queued receipt, scoped by account and model class exactly as an
/// installation would. Returns the full effective marks in that case.
pub(super) fn recover_for_read(root: &Path) -> Result<Option<Vec<BadMark>>, String> {
    let ids = deferred::ids(root)?;
    let pending = pending_path(root).try_exists().map_err(|e| e.to_string())?;
    if ids.is_empty() && !pending {
        return Ok(None);
    }
    if let Ok(Some(_lock)) = MkdirLock::try_acquire(&lock_path(root, "zai"), STALE_LOCK_THRESHOLD) {
        recover_pending(root)?;
        return Ok(None);
    }
    let mut pool = read_state(root)?;
    // Journal first: it is the oldest uninstalled write and owns its receipt.
    let mut consumed = None;
    if let Some(journal) = read_json::<Pending>(&pending_path(root))? {
        consumed = journal.receipt;
        apply_in_memory(&mut pool, journal);
    }
    for id in ids {
        if Some(id) == consumed {
            continue;
        }
        let Some(receipt) = deferred::read_receipt(root, id)? else {
            continue;
        };
        if !is_registered(root, "zai", &receipt.account)? {
            continue;
        }
        // Withhold conservatively: assume the longest jitter a real
        // installation could choose.
        if let Some((journal, _)) = plan(
            root,
            &mut pool,
            &receipt.account,
            receipt.class.as_deref(),
            None,
            &[(0, ZaiObservation::Response(receipt.response))],
            || 20,
            None,
        ) {
            apply_in_memory(&mut pool, journal);
        }
    }
    Ok(Some(pool.marks))
}

fn apply_in_memory(pool: &mut PoolMarks, pending: Pending) {
    for change in pending.changes {
        change.replace(&mut pool.marks, &pending.account, false);
    }
    pool.backoff.insert(pending.account, pending.streak);
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| format!("invalid JSON in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

type Accounts = BTreeMap<String, Streak>;

pub(super) fn read_state(root: &Path) -> Result<PoolMarks, String> {
    #[cfg(test)]
    tests::STATE_READS.set(tests::STATE_READS.get() + 1);
    let mut pool = read_pool_marks(root, "zai")?;
    if let Some(accounts) = read_json(&state_path(root))? {
        pool.backoff = accounts;
    }
    Ok(pool)
}

pub(super) fn write_state(root: &Path, accounts: &Accounts) -> Result<(), String> {
    write_secret(&state_path(root), &serde_json::to_string(accounts).map_err(|e| e.to_string())?)
}

pub(super) fn forget(root: &Path, name: &str) -> Result<(), String> {
    let mut accounts = read_state(root)?.backoff;
    if accounts.remove(name).is_some() {
        write_state(root, &accounts)?;
    }
    Ok(())
}

pub(super) fn recover_pending(root: &Path) -> Result<(), String> {
    recover_journal(root)?;
    deferred::recover(root)
}

fn recover_journal(root: &Path) -> Result<(), String> {
    if let Some(pending) = read_json(&pending_path(root))? {
        install(root, pending)?;
    }
    Ok(())
}

impl Pending {
    fn reconcile(&mut self, marks: &[BadMark], releases: &[Release], now: u64) -> bool {
        let mut changed = false;
        let released = |mark: &BadMark| {
            releases
                .iter()
                .any(|r| mark.released_by(&r.name, r.model_class.as_deref(), r.released_at))
        };
        for change in &mut self.changes {
            let current = marks
                .iter()
                .find(|m| m.name == self.account && m.model_class.as_deref() == change.class());
            let superseded = change.after.as_ref().is_some_and(&released);
            if !superseded
                && (current == change.before.as_ref() || current == change.after.as_ref())
            {
                continue;
            }

            // An independent write owns its own deadline. Combine automatic
            // evidence by scope and horizon, using the same release ordering
            // as a live observation. Preserve a displaced operator hold.
            let mut merged: Vec<_> = current
                .and_then(|mark| {
                    if released(mark) {
                        mark.operator.as_deref().filter(|m| m.is_active_at(now))
                    } else {
                        Some(mark)
                    }
                })
                .cloned()
                .into_iter()
                .collect();
            let merge = |marks: &mut Vec<BadMark>, candidate: Option<&BadMark>| {
                if let Some(mark) = candidate.filter(|m| m.is_automatic() && m.is_active_at(now)) {
                    update_mark(marks, releases, mark.clone(), now, Evidence::Distinct);
                }
            };
            let layer = self
                .streak
                .provisional
                .iter_mut()
                .find(|p| p.class() == change.class());
            if let Some(layer) = layer {
                merge(&mut merged, layer.before.as_ref());
                layer.before = merged.first().cloned();
                merge(&mut merged, change.after.as_ref());
                layer.after = merged.first().cloned();
            } else {
                merge(&mut merged, change.after.as_ref());
            }
            change.before = current.cloned();
            change.after = merged.pop();
            changed = true;
        }
        self.streak.provisional.retain(|p| p.before != p.after);
        if changed {
            self.changes.retain(|p| p.before != p.after);
        }
        changed
    }
}

fn install(root: &Path, mut pending: Pending) -> Result<(), String> {
    let mut pool = read_state(root)?;
    // A legacy daemon may have written or released a hold since prepare.
    // Persist the reconciled journal before either data file changes, so
    // another interruption can replay it with the same independent holds.
    if !pending.changes.is_empty() {
        // Unknown releases leave holds in effect. Installing a journal does
        // not rewrite the release store.
        let releases = read_releases(root, "zai").unwrap_or_default();
        if pending.reconcile(&pool.marks, &releases, epoch_now()) {
            save_pending(root, &pending)?;
        }
    }
    let mut changed = false;
    for change in pending.changes {
        changed |= change.replace(&mut pool.marks, &pending.account, false);
    }
    if changed || pool.combined {
        pool.marks
            .sort_by(|a, b| (&a.name, &a.model_class).cmp(&(&b.name, &b.model_class)));
        write_marks(root, "zai", &pool.marks)?;
    }
    pool.backoff.insert(pending.account, pending.streak);
    write_state(root, &pool.backoff)?;
    if let Some(id) = pending.receipt {
        deferred::remove(root, id)?;
    }
    let path = pending_path(root);
    std::fs::remove_file(&path).map_err(|e| format!("cannot finish {}: {e}", path.display()))
}

pub(crate) fn observe_zai(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    response: ZaiResponse,
    queued: impl FnOnce(),
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    validate_account(name)?;
    if !is_registered(root, "zai", name)? {
        return Err(format!("no such account zai/{name}"));
    }
    let id = uuid::Uuid::new_v4().as_u128();
    let receipt = Receipt {
        account: name.to_owned(),
        class: model_class.map(str::to_owned),
        response,
    };
    // Persist the answer before allowing the proxy to finish its reply.
    // Only the consumer takes a pool lock, so selection can also recover
    // the receipt if this proxy exits as soon as the client disconnects.
    receipt.save(root, id)?;
    queued();
    let (at_ms, kind) = match response {
        ZaiResponse::Success { .. } => return Ok(Vec::new()),
        ZaiResponse::Refusal { at_ms } => (at_ms, Classification::RateLimited),
        ZaiResponse::Hold { at_ms, kind, .. } => (at_ms, kind),
    };
    let _lock = MkdirLock::acquire(&lock_path(root, "zai"))?;
    recover_journal(root)?;
    if let Some(writes) = deferred::drain(root, Some(id))? {
        return Ok(writes);
    }
    // Another reader applied this receipt. Publish its surviving automatic
    // hold with the original deadline, without advancing the streak again.
    let mark = read_pool_marks(root, "zai")?.marks.into_iter().find(|m| {
        m.name == name
            && m.model_class.as_deref() == model_class
            && m.observed_at == Some(at_ms / 1000)
            && m.is_active_at(epoch_now())
            && m.reason.starts_with(kind.label())
    });
    Ok(mark
        .map(|m| (kind, MarkWrite::Written(m)))
        .into_iter()
        .collect())
}

pub(crate) fn observe_zai_launch(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    launch: &str,
    events: &[(usize, ZaiObservation)],
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    observe(root, name, model_class, Some(launch), events, random_jitter)
}

pub(crate) fn try_observe_zai_launch(
    root: &Path,
    name: &str,
    model_class: Option<&str>,
    launch: &str,
    events: &[(usize, ZaiObservation)],
) -> Result<Option<Vec<(Classification, MarkWrite)>>, String> {
    if events.is_empty() {
        return Ok(Some(Vec::new()));
    }
    validate_account(name)?;
    if !is_registered(root, "zai", name)? {
        return Err(format!("no such account zai/{name}"));
    }
    let Some(_lock) = MkdirLock::try_acquire(&lock_path(root, "zai"), STALE_LOCK_THRESHOLD)? else {
        return Ok(None);
    };
    recover_pending(root)?;
    observe_locked(root, name, model_class, Some(launch), events, random_jitter, None).map(Some)
}

fn random_jitter() -> i32 {
    (uuid::Uuid::new_v4().as_u128() % 41) as i32 - 20
}

#[derive(Clone, Serialize, Deserialize)]
struct HorizonUpdate {
    kind: Classification,
    at_ms: u64,
    marked_at: u64,
    until: u64,
    class: Option<String>,
    reason: String,
}

impl HorizonUpdate {
    fn apply(
        &self,
        name: &str,
        marks: &mut Vec<BadMark>,
        releases: &[Release],
        now: u64,
    ) -> (Classification, MarkWrite) {
        let mark = BadMark {
            name: name.to_owned(),
            reason: self.reason.clone(),
            marked_at: self.marked_at,
            resets_at: Some(self.until),
            model_class: self.class.clone(),
            observed_at: Some(self.at_ms / 1000),
            operator: None,
        };
        (self.kind, update_mark(marks, releases, mark, now, Evidence::Distinct))
    }
}

impl Streak {
    fn restore_independent(&mut self, name: &str, marks: &mut Vec<BadMark>) {
        // Earlier sidecars had the response clock, scope and jitter, but no
        // saved projection. Identify only deadlines those observations produced.
        if self.prefix_failures.is_none() {
            self.prefix_failures = Some(self.failures.saturating_sub(self.recent.len()));
            let (_, local_marks) = self.local_holds(name);
            for mark in marks.iter().filter(|m| m.reason == LOCAL_REASON) {
                let matches = local_marks.iter().any(|local| {
                    local.model_class == mark.model_class && local.resets_at == mark.resets_at
                });
                if matches {
                    self.provisional.push(Change {
                        before: mark.operator.as_deref().cloned(),
                        after: Some(mark.clone()),
                    });
                }
            }
        }
        for previous in std::mem::take(&mut self.provisional) {
            if !previous.replace(marks, name, true) {
                // That scope was changed outside this transaction (e.g. unblock).
                // Its old responses count toward the streak but no longer own a hold.
                for r in &mut self.recent {
                    if let HistoryEntry::Response {
                        class, superseded, ..
                    } = r
                    {
                        if class.as_deref() == previous.class() {
                            *superseded = true;
                        }
                    }
                }
                for holds in [&mut self.log_holds, &mut self.watched.holds] {
                    holds.retain(|_, hold| hold.class.as_deref() != previous.class());
                }
            }
        }
    }

    fn local_holds(&self, name: &str) -> (usize, Vec<BadMark>) {
        let mut failures = self.prefix_failures.unwrap_or_default();
        let mut marks = Vec::new();
        for entry in &self.recent {
            if let Some(mark) = entry.local_mark(name, failures) {
                marks.push(mark);
            }
            failures = entry.advance(failures);
        }
        (failures, marks)
    }

    fn insert(&mut self, entry: HistoryEntry) {
        let at_ms = entry.at_ms();
        let i = self.recent.partition_point(|e| e.at_ms() <= at_ms);
        if matches!(entry, HistoryEntry::Success { .. }) {
            // A later delivery can put a refusal between two successes.
            // Only resets at the same instant are interchangeable.
            if matches!(self.recent[..i].last(), Some(HistoryEntry::Success { success_ms, .. }) if *success_ms == at_ms)
            {
                return;
            }
            self.last_success_ms = self.last_success_ms.max(at_ms);
        } else if at_ms < self.last_success_ms
            && self
                .recent
                .first()
                .is_none_or(|e| self.last_success_ms < e.at_ms())
        {
            // The reset and everything before it have aged out of the history.
            return;
        }
        self.recent.insert(i, entry);
    }

    fn prune(&mut self, now: u64) {
        // Bound the per-launch replay state by the same clock as `recent`.
        let mut dropped = Vec::new();
        for map in [&mut self.cursors, &mut self.watched.cursors] {
            map.retain(|id, c| {
                let keep = !c.expired(now);
                if !keep {
                    dropped.push(id.clone());
                }
                keep
            });
        }
        for id in dropped {
            if !self.cursors.contains_key(&id) && !self.watched.cursors.contains_key(&id) {
                // A provider deadline outlives its replay cursor; it is
                // dropped only once it has itself expired.
                for holds in [&mut self.log_holds, &mut self.watched.holds] {
                    if holds.get(&id).is_some_and(|h| h.until <= now) {
                        holds.remove(&id);
                    }
                }
                self.watched.settled.remove(&id);
            }
        }
        // A seen-but-undecided response only matters until its time passes.
        self.watched.deferred_at.retain(|_, times| {
            times.retain(|_, at_ms| *at_ms / 1000 + CURSOR_RETENTION_SECS >= now);
            !times.is_empty()
        });
        // Older sidecars coalesced consecutive successes, keeping the last
        // timestamp separately. Restore it if it can separate a live hold
        // or two retained events whose order determines the current streak.
        let last = self.last_success_ms;
        if last > 0
            && (last / 1000 + 900 > now || self.recent.first().is_some_and(|e| e.at_ms() <= last))
        {
            let i = self.recent.partition_point(|e| e.at_ms() < last);
            if !self.recent[i..]
                .iter()
                .take_while(|e| e.at_ms() == last)
                .any(|e| matches!(e, HistoryEntry::Success { .. }))
            {
                let omitted_after = if i == 0 {
                    self.prefix_failures.replace(0).filter(|&n| n > 0)
                } else {
                    None
                };
                self.recent.insert(
                    i,
                    HistoryEntry::Success {
                        success_ms: last,
                        omitted_after,
                    },
                );
            }
        }
        // Beyond the maximum hold, only the count can affect selection. Keep
        // enough preceding refusals and intervening resets to reprice a late
        // event at the edge of that window.
        let expired = self
            .recent
            .partition_point(|e| e.at_ms() / 1000 + 900 <= now);
        let prefix = self.prefix_failures.get_or_insert(0);
        for entry in self.recent.drain(..expired.saturating_sub(2 * HISTORY)) {
            *prefix = entry.advance(*prefix);
        }
    }

    fn apply(
        &mut self,
        line: usize,
        event: &ZaiObservation,
        launch: Option<&str>,
        class: Option<&str>,
        jitter: &impl Fn() -> i32,
        updates: &mut Vec<HorizonUpdate>,
    ) -> bool {
        if let ZaiObservation::LogSeen { at_ms } = event {
            let Some(id) = launch else {
                return false;
            };
            if self.cursors.get(id).is_some_and(|c| line <= c.line())
                || self
                    .watched
                    .cursors
                    .get(id)
                    .is_some_and(|c| line == c.line())
                || self
                    .watched
                    .settled
                    .get(id)
                    .is_some_and(|lines| lines.binary_search(&line).is_ok())
            {
                return false;
            }
            let times = self.watched.deferred_at.entry(id.to_owned()).or_default();
            if let std::collections::btree_map::Entry::Vacant(position) = times.entry(line) {
                position.insert(*at_ms);
                return true;
            }
            return false;
        }
        let (mut at_ms, end) = match event {
            ZaiObservation::Response(
                ZaiResponse::Success { at_ms }
                | ZaiResponse::Refusal { at_ms }
                | ZaiResponse::Hold { at_ms, .. },
            ) => (*at_ms, line),
            ZaiObservation::LogSuccess { at_ms, .. } => (*at_ms, line),
            ZaiObservation::LogResponse {
                at_ms, evidence, ..
            } => (*at_ms, evidence.len()),
            ZaiObservation::LogSeen { .. } => unreachable!(),
        };
        let mut continuation = false;
        let mut previous_hold = None;
        let observation = match event {
            ZaiObservation::LogResponse { observation, .. } => *observation,
            ZaiObservation::LogSuccess { live: true, .. } => RefusalObservation::LiveExhaustion,
            _ => RefusalObservation::New,
        };
        let watched_line = launch
            .and_then(|id| self.watched.cursors.get(id))
            .map(Cursor::line);
        let live = observation == RefusalObservation::LiveExhaustion;
        let settled = launch
            .and_then(|id| self.watched.settled.get(id))
            .is_some_and(|lines| lines.binary_search(&line).is_ok());
        if settled || (live && watched_line.is_some_and(|last| line < last)) {
            return false;
        }
        let watched = watched_line == Some(line)
            || (live
                && launch.is_some_and(|id| self.cursors.get(id).is_none_or(|c| c.line() < line)));
        let (cursors, holds) = if watched {
            (&mut self.watched.cursors, &mut self.watched.holds)
        } else {
            (&mut self.cursors, &mut self.log_holds)
        };
        if let Some(id) = launch {
            if let Some(original) = self
                .watched
                .deferred_at
                .get(id)
                .and_then(|times| times.get(&line))
            {
                at_ms = *original;
            }
            match cursors.get(id) {
                Some(Cursor::Legacy(last)) if line <= *last => return false,
                Some(Cursor::Response {
                    line: last,
                    end: seen,
                    at_ms: original,
                }) if line <= *last => {
                    if line < *last || end <= *seen {
                        return false;
                    }
                    at_ms = *original;
                    continuation = true;
                }
                _ if observation == RefusalObservation::RefineOnly => return false,
                _ => {}
            }
            previous_hold = holds.remove(id);
            if !continuation {
                updates.extend(previous_hold.take());
                if let Some(last) = watched_line.filter(|_| watched) {
                    self.watched
                        .settled
                        .entry(id.to_owned())
                        .or_default()
                        .push(last);
                }
            }
            cursors.insert(id.to_owned(), Cursor::Response { line, end, at_ms });
            if let Some(times) = self.watched.deferred_at.get_mut(id) {
                if watched {
                    times.remove(&line);
                } else {
                    times.retain(|&position, _| position > line);
                }
                if times.is_empty() {
                    self.watched.deferred_at.remove(id);
                }
            }
        }
        let origin = launch.map(|id| (id.to_owned(), line));
        match event {
            ZaiObservation::LogSuccess { .. }
            | ZaiObservation::Response(ZaiResponse::Success { .. }) => {
                self.insert(HistoryEntry::Success {
                    success_ms: at_ms,
                    omitted_after: None,
                });
                return true;
            }
            ZaiObservation::Response(ZaiResponse::Hold {
                until,
                kind,
                source,
                ..
            }) => {
                updates.push(HorizonUpdate {
                    kind: *kind,
                    at_ms,
                    marked_at: epoch_now(),
                    until: *until,
                    class: class.map(str::to_owned),
                    reason: format!(
                        "{} (classified at the egress proxy; {})",
                        kind.label(),
                        source.label()
                    ),
                });
                return true;
            }
            ZaiObservation::LogResponse {
                class: kind,
                evidence,
                window,
                ..
            } => {
                let at = at_ms / 1000;
                let Some((cooldown, source)) =
                    reset::resolve_cooldown(*kind, evidence, at, *window)
                else {
                    return true;
                };
                if !source.uses_zai_backoff("zai", *kind) {
                    if continuation {
                        self.recent.retain(|entry| {
                            !matches!(entry, HistoryEntry::Response { origin: id, .. } if *id == origin)
                        });
                    }
                    let scope = super::super::classify::mark_scope_class(*kind, evidence, class);
                    let hold = HorizonUpdate {
                        kind: *kind,
                        at_ms,
                        marked_at: previous_hold
                            .as_ref()
                            .map_or_else(epoch_now, |h| h.marked_at),
                        until: at.saturating_add(cooldown),
                        class: scope.map(str::to_owned),
                        reason: format!(
                            "{} (classified from the launch log; {})",
                            kind.label(),
                            source.label()
                        ),
                    };
                    if let Some(id) = launch {
                        holds.insert(id.to_owned(), hold);
                    } else {
                        updates.push(hold);
                    }
                    return true;
                }
            }
            ZaiObservation::Response(ZaiResponse::Refusal { .. }) => {}
            ZaiObservation::LogSeen { .. } => unreachable!(),
        }
        if !continuation {
            self.insert(HistoryEntry::Response {
                at_ms,
                class: class.map(str::to_owned),
                jitter: jitter(),
                origin,
                superseded: false,
            });
        }
        true
    }
}

fn observe(
    root: &Path,
    name: &str,
    class: Option<&str>,
    launch: Option<&str>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    validate_account(name)?;
    let _lock = lock_registered(root, "zai", name)?;
    observe_locked(root, name, class, launch, events, jitter, None)
}

fn observe_locked(
    root: &Path,
    name: &str,
    class: Option<&str>,
    launch: Option<&str>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
    receipt: Option<u128>,
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    let mut pool = read_state(root)?;
    let Some((pending, writes)) =
        plan(root, &mut pool, name, class, launch, events, jitter, receipt)
    else {
        return Ok(Vec::new());
    };
    commit(root, pending)?;
    Ok(writes)
}

/// Compute the journal for these events against `pool` without writing.
/// Returns `None` when nothing changed.
#[allow(clippy::too_many_arguments)]
fn plan(
    root: &Path,
    pool: &mut PoolMarks,
    name: &str,
    class: Option<&str>,
    launch: Option<&str>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
    receipt: Option<u128>,
) -> Option<(Pending, Vec<(Classification, MarkWrite)>)> {
    let mut marks = std::mem::take(&mut pool.marks);
    let before_all = marks.clone();
    marks.retain(|m| m.name == name);
    let mut streak = pool.backoff.get(name).cloned().unwrap_or_default();
    let now = epoch_now();
    let before = marks.clone();
    streak.restore_independent(name, &mut marks);
    streak.prune(now);
    let mut updates = Vec::new();
    let mut changed = false;
    for (line, event) in events {
        changed |= streak.apply(*line, event, launch, class, &jitter, &mut updates);
    }
    if !changed {
        pool.marks = before_all;
        return None;
    }
    let releases = std::cell::LazyCell::new(|| read_releases(root, "zai").unwrap_or_default());
    let mut writes = Vec::new();
    for update in updates.into_iter().filter(|u| u.until > now) {
        writes.push(update.apply(name, &mut marks, &releases, now));
    }
    // Project both kinds of revisable evidence over independent holds. A
    // continuation can replace its own deadline while the other responses
    // keep theirs, even when those deadlines are currently hidden.
    let independent = marks.clone();
    for holds in [&mut streak.log_holds, &mut streak.watched.holds] {
        holds.retain(|_, hold| hold.until > now);
        for hold in holds.values() {
            writes.push(hold.apply(name, &mut marks, &releases, now));
        }
    }
    let (failures, local) = streak.local_holds(name);
    streak.failures = failures;
    for mark in local.into_iter().filter(|m| m.is_active_at(now)) {
        writes.push((
            Classification::RateLimited,
            update_mark(&mut marks, &releases, mark, now, Evidence::Distinct),
        ));
    }
    streak.provisional = changes(name, &independent, &marks);
    let changes = changes(name, &before, &marks);
    // Publish only final visible writes. Replaying the same provisional hold
    // while composing another scope must not publish it a second time.
    writes.retain(|(_, write)| {
        matches!(write, MarkWrite::Written(m)
        if changes.iter().any(|c| c.after.as_ref() == Some(m)))
    });
    pool.marks = before_all;
    Some((
        Pending {
            account: name.to_owned(),
            streak,
            changes,
            receipt,
        },
        writes,
    ))
}

/// A provider-directed automatic write (e.g. from the proxy) may be hidden by
/// a longer provisional hold today but outlive its corrected deadline tomorrow.
pub(super) fn record_independent(
    root: &Path,
    marks: &mut Vec<BadMark>,
    requested: &BadMark,
    releases: &[Release],
    now: u64,
) -> Result<Option<MarkWrite>, String> {
    let Some(mut accounts) = read_json::<Accounts>(&state_path(root))? else {
        return Ok(None);
    };
    let Some(mut streak) = accounts.remove(&requested.name) else {
        return Ok(None);
    };
    let current = marks
        .iter()
        .find(|m| m.name == requested.name && m.model_class == requested.model_class);
    let Some(layer) = streak
        .provisional
        .iter_mut()
        .find(|c| c.after.is_some() && c.after.as_ref() == current)
    else {
        return Ok(None);
    };
    let result = update_mark(marks, releases, requested.clone(), now, Evidence::PossiblyRepeated);
    let (MarkWrite::Written(visible) | MarkWrite::AlreadyCovered(visible)) = &result else {
        return Ok(Some(result));
    };
    let mut independent = layer.before.clone().into_iter().collect();
    update_mark(&mut independent, releases, requested.clone(), now, Evidence::PossiblyRepeated);
    let baseline = independent.pop();
    if layer.before != baseline || layer.after.as_ref() != Some(visible) {
        layer.before = baseline;
        let before = layer.after.replace(visible.clone());
        let changes = (before != layer.after)
            .then(|| Change {
                before,
                after: layer.after.clone(),
            })
            .into_iter()
            .collect();
        commit(
            root,
            Pending {
                account: requested.name.clone(),
                streak,
                changes,
                receipt: None,
            },
        )?;
    }
    Ok(Some(result))
}

fn commit(root: &Path, pending: Pending) -> Result<(), String> {
    save_pending(root, &pending)?;
    install(root, pending)
}

fn save_pending(root: &Path, pending: &Pending) -> Result<(), String> {
    write_secret(&pending_path(root), &serde_json::to_string(pending).map_err(|e| e.to_string())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_keys_pool::registry;

    #[test]
    fn review_queued_second_refusal_remains_ineligible_while_lock_is_held() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T - 100);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let eligible = || registry::list_provider(root, "zai").unwrap()[0].selectable();
        observe(
            root,
            "alpha",
            Some("glm-5"),
            None,
            &[(
                0,
                ZaiObservation::Response(ZaiResponse::Refusal {
                    at_ms: (T - 100) * 1000,
                }),
            )],
            || 0,
        )
        .unwrap();
        clock.set(T);
        assert!(eligible());
        Receipt {
            account: "alpha".into(),
            class: Some("glm-5".into()),
            response: ZaiResponse::Refusal { at_ms: T * 1000 },
        }
        .save(root, 7)
        .unwrap();
        clock.set(T + 40);
        let peer = MkdirLock::try_acquire(&lock_path(root, "zai"), STALE_LOCK_THRESHOLD)
            .unwrap()
            .unwrap();
        let eligible_busy = eligible();
        drop(peer);
        let deadline = active_mark_for_class(root, "zai", "alpha", Some("glm-5"), T + 40)
            .unwrap()
            .unwrap()
            .resets_at
            .unwrap();
        assert!((48..=72).contains(&(deadline - T)));
        assert!(
            !eligible_busy,
            "key was eligible at T+40 during contention, full mark ends at T+{}",
            deadline - T
        );
    }

    #[test]
    fn review_pending_log_journal_keeps_refused_account_ineligible() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let blocked = marks_path(root, "zai");
        let events = [
            (1, ZaiObservation::Response(ZaiResponse::Refusal { at_ms: T * 1000 })),
            (
                2,
                ZaiObservation::LogResponse {
                    observation: RefusalObservation::New,
                    at_ms: T * 1000,
                    class: Classification::RateLimited,
                    evidence: "Retry-After: 1800".into(),
                    window: None,
                },
            ),
        ];
        let write = observe(root, "alpha", Some("glm-5"), Some("launch"), &events, || {
            std::fs::create_dir(&blocked).unwrap();
            0
        });
        assert!(write.is_err());
        assert!(pending_path(root).is_file());
        std::fs::remove_dir(&blocked).unwrap();
        clock.set(T + 100);
        let peer = MkdirLock::try_acquire(&lock_path(root, "zai"), STALE_LOCK_THRESHOLD)
            .unwrap()
            .unwrap();
        let eligible_busy = registry::list_provider(root, "zai").unwrap()[0].selectable();
        drop(peer);
        let after = active_mark_for_class(root, "zai", "alpha", Some("glm-5"), T + 100)
            .unwrap()
            .unwrap();
        assert_eq!(after.resets_at, Some(T + 1800));
        assert!(
            !eligible_busy,
            "key was eligible with 1700 seconds remaining on its prepared hold"
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_io_error_on_real_receipt_preserves_eligibility_information() {
        use std::os::unix::fs::PermissionsExt;
        const T: u64 = 1_800_000_000;
        let _clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        Receipt {
            account: "alpha".into(),
            class: Some("glm-5".into()),
            response: ZaiResponse::Hold {
                at_ms: T * 1000,
                until: T + 1800,
                kind: Classification::RateLimited,
                source: reset::CooldownSource::ProviderReset,
            },
        }
        .save(root, 9)
        .unwrap();
        let receipt = deferred::dir(root).join(uuid::Uuid::from_u128(9).to_string());
        let original = std::fs::metadata(&receipt).unwrap().permissions();
        std::fs::set_permissions(&receipt, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            std::fs::read(&receipt).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let eligible_on_io_error = registry::list_provider(root, "zai").unwrap()[0].selectable();
        std::fs::set_permissions(&receipt, original).unwrap();
        let full = active_mark_for_class(root, "zai", "alpha", Some("glm-5"), T)
            .unwrap()
            .unwrap();
        assert_eq!(full.resets_at, Some(T + 1800));
        assert!(
            !eligible_on_io_error,
            "key was available for a real, temporarily unreadable 1800-second provider hold"
        );
    }

    thread_local! {
        pub(super) static STATE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn listing_eight_accounts_validates_the_history_once_even_if_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for i in 0..8 {
            registry::add(root, "zai", &format!("account-{i}"), "TEST_KEY", "fake-key", false)
                .unwrap();
        }
        let history = Streak {
            cursors: (0..10_000)
                .map(|i| (format!("launch-{i}"), Cursor::Legacy(i)))
                .collect(),
            ..Default::default()
        };
        write_state(root, &Accounts::from([("account-0".into(), history)])).unwrap();
        for valid in [true, false] {
            if !valid {
                write_secret(&state_path(root), "{").unwrap();
            }
            STATE_READS.set(0);
            let accounts = registry::list_provider(root, "zai").unwrap();
            assert_eq!(STATE_READS.get(), 1);
            assert_eq!(accounts.len(), 8);
            assert!(accounts.iter().all(|a| a.selectable() == valid));
        }
    }

    #[test]
    fn per_key_sequence_survives_expiry_and_resets_on_success() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for account in ["alpha", "beta"] {
            registry::add(root, "zai", account, "TEST_KEY", "fake-key", false).unwrap();
        }
        let mut now = 1_800_000_000;
        let clock = test_clock::pin(now);
        let refusal = |account, now| match observe(
            root,
            account,
            Some("glm-5"),
            None,
            &[(0, ZaiObservation::Response(ZaiResponse::Refusal { at_ms: now * 1000 }))],
            || 0,
        )
        .unwrap()
        .pop()
        .unwrap()
        .1
        {
            MarkWrite::Written(mark) => mark.resets_at.unwrap() - now,
            other => panic!("unexpected {other:?}"),
        };
        for expected in [30, 60, 120, 240, 480, 900, 900] {
            assert_eq!(refusal("alpha", now), expected);
            now += expected + 1;
            clock.set(now);
        }
        assert_eq!(refusal("beta", now), 30);
        observe_zai(root, "alpha", None, ZaiResponse::Success { at_ms: now * 1000 }, || {})
            .unwrap();
        now += 31;
        clock.set(now);
        assert_eq!(refusal("alpha", now), 30);
        assert_eq!(refusal("beta", now), 60);
        let strong = mark_bad(root, "zai", "alpha", "weekly exhaustion", Some(86400)).unwrap();
        observe_zai(
            root,
            "alpha",
            Some("glm-5"),
            ZaiResponse::Refusal { at_ms: now * 1000 },
            || {},
        )
        .unwrap();
        assert!(read_marks(root, "zai").unwrap().contains(&strong));
    }

    #[test]
    fn concurrent_refusals_preserve_the_stronger_mark_and_both_increments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        const NOW: u64 = 1_800_000_000;
        let clock = test_clock::pin(NOW);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _clock = test_clock::pin(NOW);
                    barrier.wait();
                    observe_zai(
                        root,
                        "alpha",
                        Some("glm-5"),
                        ZaiResponse::Refusal { at_ms: NOW * 1000 },
                        || {},
                    )
                    .unwrap();
                });
            }
            barrier.wait();
            mark_bad(root, "zai", "alpha", "weekly exhaustion", Some(86400)).unwrap();
        });
        let mark = active_mark_for_class(root, "zai", "alpha", Some("glm-5"), NOW)
            .unwrap()
            .unwrap();
        assert_eq!(mark.resets_at, Some(NOW + 86400));
        clock.set(NOW + 86401);
        let now = epoch_now();
        let write = observe(
            root,
            "alpha",
            Some("glm-5"),
            None,
            &[(0, ZaiObservation::Response(ZaiResponse::Refusal { at_ms: now * 1000 }))],
            || 0,
        )
        .unwrap();
        assert!(
            matches!(write.last(), Some((_, MarkWrite::Written(mark))) if mark.resets_at == Some(now + 120))
        );
    }

    #[test]
    fn replay_completes_either_failed_pool_write_at_the_original_deadline() {
        const T: u64 = 1_800_000_000;
        for fail_marks in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let clock = test_clock::pin(T);
            registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
            let blocked = if fail_marks {
                marks_path(root, "zai")
            } else {
                state_path(root)
            };
            let events = |at_ms| {
                [
                    (1, ZaiObservation::Response(ZaiResponse::Refusal { at_ms })),
                    (
                        2,
                        ZaiObservation::LogResponse {
                            observation: RefusalObservation::New,
                            at_ms,
                            class: Classification::RateLimited,
                            evidence: "Retry-After: 1800".to_owned(),
                            window: None,
                        },
                    ),
                ]
            };
            // Inject the filesystem fault after reading the pool, before installing either file.
            assert!(observe(
                root,
                "alpha",
                Some("glm-5"),
                Some("launch"),
                &events(T * 1000),
                || {
                    std::fs::create_dir(&blocked).unwrap();
                    0
                }
            )
            .is_err());
            assert!(pending_path(root).is_file());
            std::fs::remove_dir(&blocked).unwrap();
            clock.set(T + 100);
            observe_zai_launch(root, "alpha", Some("glm-5"), "launch", &events((T + 100) * 1000))
                .unwrap();
            let mark = active_mark(root, "zai", "alpha", T + 100).unwrap().unwrap();
            assert_eq!(mark.resets_at, Some(T + 1800));
            assert!(!pending_path(root).exists());
            let accounts: Accounts = read_json(&state_path(root)).unwrap().unwrap();
            assert_eq!(accounts["alpha"].failures, 1);
        }
    }

    #[test]
    fn journal_reconciles_provider_deadline_with_legacy_marks_and_releases() {
        const T: u64 = 1_800_000_000;
        for (seconds, released, expected) in [
            (Some(60), false, Some(T + 1800)),
            (Some(2400), false, Some(T + 2400)),
            (Some(60), true, None),
            (None, true, None),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let clock = test_clock::pin(T);
            registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
            let blocked = marks_path(root, "zai");
            let events = [
                (1, ZaiObservation::Response(ZaiResponse::Refusal { at_ms: T * 1000 })),
                (
                    2,
                    ZaiObservation::LogResponse {
                        observation: RefusalObservation::New,
                        at_ms: T * 1000,
                        class: Classification::RateLimited,
                        evidence: "Retry-After: 1800".into(),
                        window: None,
                    },
                ),
            ];
            assert!(observe(root, "alpha", Some("glm"), Some("launch"), &events, || {
                std::fs::create_dir(&blocked).unwrap();
                0
            })
            .is_err());
            assert!(pending_path(root).is_file());
            std::fs::remove_dir(&blocked).unwrap();
            if let Some(seconds) = seconds {
                let legacy = BadMark {
                    name: "alpha".into(),
                    reason: "legacy writer".into(),
                    model_class: Some("glm".into()),
                    marked_at: T + 1,
                    observed_at: Some(T + 1),
                    resets_at: Some(T + seconds),
                    operator: None,
                };
                write_marks(root, "zai", &[legacy]).unwrap();
            }
            if released {
                write_releases(
                    root,
                    "zai",
                    &[Release {
                        name: "alpha".into(),
                        model_class: Some("glm".into()),
                        released_at: T + 2,
                    }],
                )
                .unwrap();
            }
            clock.set(T + 62);
            for _ in 0..2 {
                observe_zai_launch(root, "alpha", Some("glm"), "launch", &events).unwrap();
                let mark = active_mark(root, "zai", "alpha", T + 62).unwrap();
                assert_eq!(mark.and_then(|m| m.resets_at), expected);
            }
            assert!(!pending_path(root).exists());
            assert_eq!(read_state(root).unwrap().backoff["alpha"].failures, 1);
        }
    }

    #[test]
    fn restoring_an_older_sidecars_success_keeps_its_post_reset_count() {
        // Four refusals after the last success, only the last two timestamped.
        let mut streak: Streak = serde_json::from_value(serde_json::json!({
            "failures": 4, "last_success_ms": 10_000, "prefix_failures": 2,
            "recent_refusals_ms": [13_000, 14_000], "cursors": {},
        }))
        .unwrap();
        streak.prune(16);
        streak.insert(HistoryEntry::Legacy(9_000));
        assert_eq!(streak.local_holds("alpha").0, 4);
    }

    #[test]
    fn foreign_or_corrupt_queue_entries_do_not_stall_marks_reads() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let queue = deferred::dir(root);
        std::fs::create_dir_all(&queue).unwrap();
        std::fs::write(queue.join("notes.txt"), "stray").unwrap();
        let corrupt = uuid::Uuid::new_v4().to_string();
        std::fs::write(queue.join(&corrupt), "{not json").unwrap();
        assert_eq!(deferred::ids(root).unwrap().len(), 1);
        assert!(read_marks(root, "zai").unwrap().is_empty());
        deferred::recover(root).unwrap();
    }

    #[test]
    fn queued_responses_keep_their_account_scope_and_original_deadline() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        const T: u64 = 1_800_000_000;
        let _clock = test_clock::pin(T + 50);
        for account in ["alpha", "beta"] {
            registry::add(root, "zai", account, "TEST_KEY", "fake-key", false).unwrap();
        }
        // Both requests timed out before the pool was writable. The local
        // hold has since expired, but still counts toward alpha's next one.
        for (id, account, response) in [
            (1, "alpha", ZaiResponse::Refusal { at_ms: T * 1000 }),
            (
                2,
                "beta",
                ZaiResponse::Hold {
                    at_ms: T * 1000,
                    until: T + 1800,
                    kind: Classification::RateLimited,
                    source: reset::CooldownSource::ProviderReset,
                },
            ),
        ] {
            Receipt {
                account: account.into(),
                class: Some("glm-5".into()),
                response,
            }
            .save(root, id)
            .unwrap();
        }
        for _ in 0..2 {
            let marks = read_marks(root, "zai").unwrap();
            assert_eq!(marks.len(), 1);
            assert_eq!(marks[0].name, "beta");
            assert_eq!(marks[0].model_class.as_deref(), Some("glm-5"));
            assert_eq!(marks[0].observed_at, Some(T));
            assert_eq!(marks[0].resets_at, Some(T + 1800));
        }
        assert!(deferred::ids(root).unwrap().is_empty());
        observe_zai(
            root,
            "alpha",
            Some("glm-5"),
            ZaiResponse::Refusal {
                at_ms: (T + 50) * 1000,
            },
            || {},
        )
        .unwrap();
        let next = active_mark(root, "zai", "alpha", T + 50).unwrap().unwrap();
        assert!((48..=72).contains(&(next.resets_at.unwrap() - (T + 50))));
    }

    #[test]
    fn contended_read_withholds_only_the_refused_account_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        const T: u64 = 1_800_000_000;
        let _clock = test_clock::pin(T + 1);
        for account in ["alpha", "beta"] {
            registry::add(root, "zai", account, "TEST_KEY", "fake-key", false).unwrap();
        }
        Receipt {
            account: "alpha".into(),
            class: None,
            response: ZaiResponse::Refusal { at_ms: T * 1000 },
        }
        .save(root, 1)
        .unwrap();
        let _peer = MkdirLock::try_acquire(&lock_path(root, "zai"), STALE_LOCK_THRESHOLD)
            .unwrap()
            .unwrap();
        let started = std::time::Instant::now();
        let marks = read_marks(root, "zai").unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].name, "alpha");
        // The first refusal's nominal 30s plus the longest (+20%) jitter.
        assert_eq!(marks[0].resets_at, Some(T + 36));
    }

    #[test]
    fn replay_positions_expire_with_the_history() {
        let mut streak: Streak = serde_json::from_str(r#"{"failures":0,"cursors":{}}"#).unwrap();
        const T: u64 = 1_800_000_000;
        for (id, at) in [("old", T - 2 * CURSOR_RETENTION_SECS), ("new", T)] {
            let cursor = Cursor::Response {
                line: 1,
                end: 1,
                at_ms: at * 1000,
            };
            streak.cursors.insert(id.into(), cursor);
        }
        streak.prune(T + 1);
        assert_eq!(streak.cursors.keys().collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn jitter_endpoints_and_hard_cap() {
        assert_eq!((delay(0, -20), delay(0, 20)), (24, 36));
        assert_eq!((delay(3, -20), delay(3, 20)), (192, 288));
        assert_eq!(delay(5, 20), 900);
        assert_eq!(delay(255, -20), 900);
    }
}
