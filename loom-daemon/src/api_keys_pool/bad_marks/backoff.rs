//! Per-key transient refusal history and idempotent launch-log ingestion.
use super::*;
use crate::api_keys_pool::{classify::Classification, reset};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
mod deferred;
use deferred::Receipt;

const HISTORY: usize = 7; // From the seventh refusal even the minimum jitter reaches the cap.
const MAX_DELAY_SECS: u64 = 900;
const LOCAL_REASON: &str = "rate-limited (local Z.ai exponential backoff)";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Streak {
    recent: Vec<HistoryEntry>,
    // Refusal count immediately before the retained history.
    prefix_failures: usize,
    // The healthy proxy success already incorporated into this history.
    #[serde(default)]
    applied_proxy_success_ms: u64,
    // The latest successful answer covering each allowance. The reset of
    // the key-wide count only needs time, but releases also need scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scoped_successes: Vec<ScopedSuccess>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    provisional: Vec<Change>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    launches: BTreeMap<String, LaunchLog>,
}

// Exit scans in order. Live polling can observe a later exhaustion or success
// while leaving an intervening 429 undecided until exit.
#[derive(Clone, Default, Serialize, Deserialize)]
struct LaunchLog {
    replay_from: usize,
    lines: BTreeMap<usize, LogPosition>,
}

#[derive(Clone, Serialize, Deserialize)]
struct LogPosition {
    at_ms: u64,
    // None until the response has an attributable outcome. Additional bytes
    // on an applied response can refine its deadline at the same instant.
    end: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hold: Option<HorizonUpdate>,
}

#[derive(Clone, Serialize, Deserialize)]
enum HistoryEntry {
    Success {
        success_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<(String, usize)>,
    },
    Response {
        at_ms: u64,
        class: Option<String>,
        #[serde(deserialize_with = "read_jitter")]
        jitter: i32,
        origin: Option<(String, usize)>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        superseded: bool,
    },
}

impl HistoryEntry {
    fn origin(&self) -> Option<&(String, usize)> {
        match self {
            Self::Success { origin, .. } | Self::Response { origin, .. } => origin.as_ref(),
        }
    }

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
            Self::Success { .. } => 0,
            _ => failures.saturating_add(1),
        }
    }

    fn at_ms(&self) -> u64 {
        match self {
            Self::Response { at_ms, .. } => *at_ms,
            Self::Success { success_ms, .. } => *success_ms,
        }
    }
}

// Replay positions are kept for the lifetime of the account: a retained log
// can be replayed for as long as its file exists (`logs.retentionDays` is
// configurable), and a forgotten position would let identical bytes impose a
// fresh cooldown. Compaction into `replay_from` bounds their size.

fn read_jitter<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    Ok(i32::deserialize(deserializer)?.clamp(-20, 20))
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
    (nominal * (100 + jitter_percent) as u64 / 100).min(MAX_DELAY_SECS)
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    forget: bool,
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

/// Install queued observations if the lock is available. When contended, use
/// the projected marks, including provider deadlines and maximum local jitter.
pub(super) fn effective_marks(root: &Path) -> Result<Vec<BadMark>, String> {
    let mut pool = effective_pool(root)?;
    let now = epoch_now();
    let accounts: std::collections::BTreeSet<_> = pool
        .marks
        .iter()
        .filter(|m| m.is_automatic() && m.is_active_at(now))
        .map(|m| m.name.clone())
        .collect();
    for name in accounts {
        validate_account(&name)?;
        // A healthy proxy publishes on the account path without taking the
        // pool lock. Weigh those answers with exactly the writer's scope,
        // history and displaced-operator rules, even for installed marks.
        if let Some((journal, _)) = plan(root, &pool, &name, None, None, &[], || 20, None)? {
            journal.apply_to(&mut pool);
        }
    }
    Ok(pool.marks)
}

pub(super) fn marks_for_release(root: &Path) -> Result<Vec<BadMark>, String> {
    Ok(effective_pool(root)?.marks)
}

fn effective_pool(root: &Path) -> Result<PoolMarks, String> {
    if !deferred::ids(root)?.is_empty()
        || pending_path(root).try_exists().map_err(|e| e.to_string())?
    {
        if let Some(_lock) = MkdirLock::try_acquire_for_journal(&lock_path(root, "zai"))? {
            recover_pending(root)?;
        } else {
            return projected_pool(root);
        }
    }
    read_state(root)
}

fn projected_pool(root: &Path) -> Result<PoolMarks, String> {
    let path = pending_path(root);
    // A receipt can move through the journal into the marks array while the
    // lock holder works. Verify the same inputs bracket the state and receipt
    // reads so a published hold is either projected or already in the array.
    for _ in 0..4 {
        let ids = deferred::ids(root)?;
        let pending = read_bytes(&path)?;
        let pool = read_state(root)?;
        let receipts = ids
            .iter()
            .map(|&id| deferred::read_receipt(root, id).map(|receipt| (id, receipt)))
            .collect::<Result<Vec<_>, _>>()?;
        if pending == read_bytes(&path)? && ids == deferred::ids(root)? {
            let pending = decode_json(&path, pending)?;
            return project(root, pool, pending, receipts);
        }
    }
    Err("Z.ai marks changed during selection; retry".into())
}

fn project(
    root: &Path,
    mut pool: PoolMarks,
    pending: Option<Pending>,
    receipts: Vec<(u128, Option<Receipt>)>,
) -> Result<PoolMarks, String> {
    // Journal first: it is the oldest uninstalled write and owns its receipt.
    let mut consumed = None;
    if let Some(mut journal) = pending {
        consumed = journal.receipt;
        journal.reconcile_with_store(root, &pool);
        journal.apply_to(&mut pool);
    }
    for (id, receipt) in receipts {
        let Some(receipt) = receipt.filter(|_| Some(id) != consumed) else {
            continue;
        };
        if !is_registered(root, "zai", &receipt.account)? {
            continue;
        }
        // Withhold conservatively: assume the longest jitter a real
        // installation could choose.
        if let Some((journal, _)) = plan(
            root,
            &pool,
            &receipt.account,
            receipt.class.as_deref(),
            None,
            &[(0, ZaiObservation::Response(receipt.response))],
            || 20,
            None,
        )? {
            journal.apply_to(&mut pool);
        }
    }
    Ok(pool)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    decode_json(path, read_bytes(path)?)
}

fn decode_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    bytes: Option<Vec<u8>>,
) -> Result<Option<T>, String> {
    bytes
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|_| format!("invalid JSON in {}", path.display()))
        })
        .transpose()
}

fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

type Accounts = BTreeMap<String, Streak>;

struct PoolMarks {
    marks: Vec<BadMark>,
    backoff: Accounts,
    legacy: Option<LegacyAccounts>,
}

/// Streaks as an earlier revision stored them inside the marks object.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum LegacyStreak {
    Current(Streak),
    Counted {
        failures: usize,
        #[serde(default)]
        last_success_ms: u64,
        #[serde(default)]
        recent_refusals_ms: Vec<u64>,
        #[serde(default)]
        cursors: BTreeMap<String, usize>,
    },
}

pub(super) type LegacyAccounts = BTreeMap<String, LegacyStreak>;

impl LegacyStreak {
    fn restore(&self, current: &mut Streak) {
        match self {
            Self::Current(old) => current.merge_replay_positions(old.launches.clone()),
            Self::Counted {
                failures,
                last_success_ms,
                recent_refusals_ms,
                cursors,
            } => {
                for (launch, &last_line) in cursors {
                    let log = current.launches.entry(launch.clone()).or_default();
                    log.replay_from = log.replay_from.max(last_line.saturating_add(1));
                }
                // An interrupted older migration can leave the initial count
                // in the sidecar or journal without the timestamps it represents.
                // Once older events have been folded into the prefix, that newer
                // count is authoritative. Pruning leaves 2 * HISTORY old entries.
                let expired = current.recent.partition_point(|e| {
                    (e.at_ms() / 1000).saturating_add(MAX_DELAY_SECS) <= epoch_now()
                });
                if current.prefix_failures != *failures || expired >= 2 * HISTORY {
                    return;
                }
                current.prefix_failures = failures.saturating_sub(recent_refusals_ms.len());
                let mut history = Vec::new();
                if *last_success_ms != 0 && !current.recent.iter().any(|e|
                    matches!(e, HistoryEntry::Success { success_ms, .. } if success_ms == last_success_ms)) {
                    history.push(HistoryEntry::Success { success_ms: *last_success_ms, origin: None });
                }
                // The old marks already own their chosen scopes and horizons.
                // These refusals only contribute to the price of later responses.
                history.extend(
                    recent_refusals_ms
                        .iter()
                        .map(|&at_ms| HistoryEntry::Response {
                            at_ms,
                            class: None,
                            jitter: 0,
                            origin: None,
                            superseded: true,
                        }),
                );
                if !history.is_empty() {
                    history.append(&mut current.recent);
                    history.sort_by_key(HistoryEntry::at_ms);
                    current.recent = history;
                }
            }
        }
    }

    fn to_streak(&self) -> Streak {
        match self {
            Self::Current(old) => old.clone(),
            Self::Counted { failures, .. } => {
                let mut streak = Streak {
                    prefix_failures: *failures,
                    ..Streak::default()
                };
                self.restore(&mut streak);
                streak
            }
        }
    }
}

fn read_state(root: &Path) -> Result<PoolMarks, String> {
    #[cfg(test)]
    tests::STATE_READS.set(tests::STATE_READS.get() + 1);
    let MarksFile { marks, legacy } = read_marks_file(root, "zai")?;
    let backoff = read_accounts(root, legacy.as_ref())?;
    #[cfg(test)]
    if let Some(after_read) = tests::AFTER_STATE_READ.take() {
        after_read();
    }
    Ok(PoolMarks {
        marks,
        backoff,
        legacy,
    })
}

fn read_accounts(root: &Path, legacy: Option<&LegacyAccounts>) -> Result<Accounts, String> {
    use std::collections::btree_map::Entry;

    let mut backoff: Accounts = read_json(&state_path(root))?.unwrap_or_default();
    for (name, old) in legacy.into_iter().flatten() {
        match backoff.entry(name.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(old.to_streak());
            }
            Entry::Occupied(mut entry) => {
                old.restore(entry.get_mut());
            }
        }
    }
    Ok(backoff)
}

/// Move streaks saved in the object-shaped marks file to the sibling file.
pub(super) fn migrate_legacy(root: &Path) -> Result<(), String> {
    if let Some(legacy) = read_marks_file(root, "zai")?
        .legacy
        .filter(|legacy| !legacy.is_empty())
    {
        write_state(root, &read_accounts(root, Some(&legacy))?)?;
    }
    Ok(())
}

fn write_state(root: &Path, accounts: &Accounts) -> Result<(), String> {
    write_secret(&state_path(root), &serde_json::to_string(accounts).map_err(|e| e.to_string())?)
}

pub(super) fn forget(root: &Path, name: &str, keep_operator: bool) -> Result<(), String> {
    // Remove the lightweight success file even for a key that never refused.
    match std::fs::remove_file(success_path(root, name)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot forget Z.ai success history: {e}")),
    }
    let pool = read_state(root)?;
    let operator: Vec<_> = pool
        .marks
        .iter()
        .filter(|m| keep_operator && m.name == name)
        .filter_map(|m| {
            if m.is_automatic() {
                m.operator.as_deref()
            } else {
                Some(m)
            }
        })
        .cloned()
        .collect();
    let changes = changes(name, &pool.marks, &operator);
    if !changes.is_empty() || pool.backoff.contains_key(name) {
        // Retire the old combined file in the same transaction as the account.
        // A retry after installing just the sidecar must not re-import its cursors.
        commit(
            root,
            Pending {
                account: name.to_owned(),
                streak: Streak::default(),
                forget: true,
                changes,
                receipt: None,
            },
        )?;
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
    // Selection under contention and installation after a crash must resolve a
    // competing legacy write or release against the same snapshot.
    fn reconcile_with_store(&mut self, root: &Path, pool: &PoolMarks) -> bool {
        if self.changes.is_empty() {
            return false;
        }
        let mut releases = read_releases(root, "zai").unwrap_or_default();
        releases.extend(self.streak.releases(&self.account));
        self.reconcile(&pool.marks, &releases, epoch_now())
    }

    fn apply_to(mut self, pool: &mut PoolMarks) -> bool {
        let mut changed = false;
        for change in self.changes {
            changed |= change.replace(&mut pool.marks, &self.account, false);
        }
        if self.forget {
            pool.backoff.remove(&self.account);
            return changed;
        }
        if let Some(legacy) = &pool.legacy {
            if let Some(old) = legacy.get(&self.account) {
                old.restore(&mut self.streak);
            }
            if let Some(saved) = pool.backoff.remove(&self.account) {
                self.streak.merge_replay_positions(saved.launches);
            }
        }
        pool.backoff.insert(self.account, self.streak);
        changed
    }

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
    if pending.reconcile_with_store(root, &pool) {
        save_pending(root, &pending)?;
    }
    let receipt = pending.receipt;
    let changed = pending.apply_to(&mut pool);
    // Save every account's migrated state before dropping the combined file.
    // Keep the journal until both files are installed, including on a retry.
    write_state(root, &pool.backoff)?;
    if changed || pool.legacy.is_some() {
        pool.marks
            .sort_by(|a, b| (&a.name, &a.model_class).cmp(&(&b.name, &b.model_class)));
        write_marks_array(root, "zai", &pool.marks)?;
    }
    if let Some(id) = receipt {
        deferred::remove(root, id)?;
    }
    let path = pending_path(root);
    std::fs::remove_file(&path).map_err(|e| format!("cannot finish {}: {e}", path.display()))
}

fn success_path(root: &Path, name: &str) -> PathBuf {
    provider_dir(root, "zai")
        .join(".bad_accounts.backoff.success")
        .join(name)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ScopedSuccess {
    at_ms: u64,
    class: Option<String>,
}

/// Earlier builds stored timestamps alone, either one or in an array.
fn noted_successes(path: &Path) -> Result<Vec<ScopedSuccess>, String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Times {
        Scoped(Vec<ScopedSuccess>),
        Recent(Vec<u64>),
        Latest(u64),
    }
    let times = match read_json(path)? {
        Some(Times::Scoped(successes)) => return Ok(successes),
        Some(Times::Recent(times)) => times,
        Some(Times::Latest(at_ms)) => vec![at_ms],
        None => return Ok(Vec::new()),
    };
    Ok(times
        .into_iter()
        .map(|at_ms| ScopedSuccess { at_ms, class: None })
        .collect())
}

pub(crate) fn published_zai_releases(root: &Path, name: &str) -> Result<Vec<Release>, String> {
    validate_account(name)?;
    Ok(noted_successes(&success_path(root, name))?
        .into_iter()
        .map(|success| Release {
            name: name.to_owned(),
            model_class: success.class,
            released_at: success.at_ms / 1000,
        })
        .collect())
}

// The caller holds the account lock. Keep every reset in the local cooldown
// window and the latest older one per scope, since provider holds can last
// longer. Out-of-order answers go through the receipt queue so an imported
// timestamp cannot hide them.
fn note_success(root: &Path, name: &str, success: ScopedSuccess) -> Result<bool, String> {
    let path = success_path(root, name);
    let dir = path.parent().expect("success file has a parent");
    let io_error = |e: std::io::Error| format!("cannot record Z.ai success time: {e}");
    let mut times = noted_successes(&path)?;
    if let Some(latest) = times.last() {
        if success.at_ms <= latest.at_ms {
            return Ok(success == *latest);
        }
    }
    times.push(success);
    let cutoff = epoch_now()
        .saturating_sub(MAX_DELAY_SECS)
        .saturating_mul(1000);
    let expired = times.partition_point(|success| success.at_ms <= cutoff);
    let latest: BTreeMap<_, _> = times[..expired]
        .iter()
        .map(|success| (success.class.as_deref(), success.at_ms))
        .collect();
    let retained: Vec<_> = times
        .iter()
        .filter(|success| {
            success.at_ms > cutoff || latest.get(&success.class.as_deref()) == Some(&success.at_ms)
        })
        .collect();
    let mut tmp = tempfile::Builder::new()
        .prefix(crate::fs_util::STAGING_PREFIX)
        .rand_bytes(crate::fs_util::STAGING_RAND_LEN)
        .tempfile_in(dir)
        .map_err(io_error)?;
    serde_json::to_writer(&mut tmp, &retained).map_err(|e| e.to_string())?;
    tmp.persist(&path).map_err(|e| io_error(e.error))?;
    Ok(true)
}

pub(crate) fn observe_zai(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
    model_class: Option<&str>,
    response: ZaiResponse,
    queued: impl FnOnce(),
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    validate_account(name)?;
    let account = lock_zai_account(root, name)?;
    check_zai_registration(root, name, generation)?;
    let mut migrate = false;
    if let ZaiResponse::Success { at_ms } = response {
        migrate = combined_marks_file(root)?;
        let success = ScopedSuccess {
            at_ms,
            class: model_class.map(str::to_owned),
        };
        // Publish successful evidence on the per-account path even when
        // an earlier refusal is still waiting for the store lock.
        if !migrate && note_success(root, name, success)? {
            drop(account);
            queued();
            return Ok(Vec::new());
        }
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
    drop(account);
    queued();
    let (at_ms, kind) = match response {
        ZaiResponse::Success { .. } => {
            // A rollback reader can only use the bare array. Complete the
            // migration now if possible; a busy writer leaves a queued reset.
            if migrate {
                if let Some(_lock) = MkdirLock::try_acquire_for_journal(&lock_path(root, "zai"))? {
                    recover_pending(root)?;
                }
            }
            return Ok(Vec::new());
        }
        ZaiResponse::Refusal { at_ms } => (at_ms, Classification::RateLimited),
        ZaiResponse::Hold { at_ms, kind, .. } => (at_ms, kind),
    };
    let _lock = MkdirLock::acquire_for_journal(&lock_path(root, "zai"))?;
    recover_journal(root)?;
    if let Some(writes) = deferred::drain(root, Some(id))? {
        return Ok(writes);
    }
    check_zai_registration(root, name, generation)?;
    // Another reader applied this receipt. Publish its surviving automatic
    // hold with the original deadline, without advancing the streak again.
    let mark = read_pool_marks(root, "zai")?.into_iter().find(|m| {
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
    generation: uuid::Uuid,
    model_class: Option<&str>,
    launch: &str,
    events: &[(usize, ZaiObservation)],
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    observe(root, name, generation, model_class, Some(launch), events, random_jitter)
}

pub(crate) fn try_observe_zai_launch(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
    model_class: Option<&str>,
    launch: &str,
    events: &[(usize, ZaiObservation)],
) -> Result<Option<Vec<(Classification, MarkWrite)>>, String> {
    if events.is_empty() {
        return Ok(Some(Vec::new()));
    }
    validate_account(name)?;
    let Some(_lock) = MkdirLock::try_acquire_for_journal(&lock_path(root, "zai"))? else {
        return Ok(None);
    };
    if !current_zai_registration(root, name, generation)? {
        // A retired batch cannot become current on a retry. Consume it so
        // later observations in the same watcher can still be persisted.
        return Ok(Some(Vec::new()));
    }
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
    fn record_success(&mut self, at_ms: u64, class: Option<&str>, origin: Option<(String, usize)>) {
        self.insert(HistoryEntry::Success {
            success_ms: at_ms,
            origin,
        });
        if let Some(previous) = self
            .scoped_successes
            .iter_mut()
            .find(|s| s.class.as_deref() == class)
        {
            previous.at_ms = previous.at_ms.max(at_ms);
        } else {
            self.scoped_successes.push(ScopedSuccess {
                at_ms,
                class: class.map(str::to_owned),
            });
        }
    }

    /// A later line in the same launch is stronger ordering evidence than
    /// the poll time assigned to undated output, including within one tick.
    fn recover_earlier_lines(&mut self, launch: &str, line: usize, at_ms: u64) {
        let mut reordered = false;
        for entry in &mut self.recent {
            if let HistoryEntry::Response {
                at_ms: seen,
                origin: Some((from, n)),
                superseded,
                ..
            } = entry
            {
                if from == launch && *n < line {
                    reordered |= *seen > at_ms;
                    *seen = (*seen).min(at_ms);
                    *superseded = true;
                }
            }
        }
        if reordered {
            self.recent.sort_by_key(HistoryEntry::at_ms);
        }
        if let Some(log) = self.launches.get_mut(launch) {
            for (_, pos) in log.lines.range_mut(..line) {
                pos.hold = None;
            }
        }
    }

    fn releases<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Release> + 'a {
        self.scoped_successes.iter().map(|success| Release {
            name: name.to_owned(),
            model_class: success.class.clone(),
            released_at: success.at_ms / 1000,
        })
    }

    fn merge_replay_positions(&mut self, saved: BTreeMap<String, LaunchLog>) {
        for (launch, old) in saved {
            let log = self.launches.entry(launch).or_default();
            log.replay_from = log.replay_from.max(old.replay_from);
        }
    }

    fn restore_independent(&mut self, name: &str, marks: &mut Vec<BadMark>) {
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
                for pos in self
                    .launches
                    .values_mut()
                    .flat_map(|log| log.lines.values_mut())
                {
                    if pos
                        .hold
                        .as_ref()
                        .is_some_and(|hold| hold.class.as_deref() == previous.class())
                    {
                        pos.hold = None;
                    }
                }
            }
        }
    }

    fn local_holds(&self, name: &str) -> Vec<BadMark> {
        let mut failures = self.prefix_failures;
        let mut marks = Vec::new();
        for entry in &self.recent {
            if let Some(mark) = entry.local_mark(name, failures) {
                marks.push(mark);
            }
            failures = entry.advance(failures);
        }
        marks
    }

    fn insert(&mut self, entry: HistoryEntry) {
        let at_ms = entry.at_ms();
        let mut i = self.recent.partition_point(|e| e.at_ms() <= at_ms);
        if let Some((launch, line)) = entry.origin() {
            let start = self.recent[..i].partition_point(|e| e.at_ms() < at_ms);
            if let Some(later) = self.recent[start..i]
                .iter()
                .position(|e| e.origin().is_some_and(|(id, n)| id == launch && n > line))
            {
                i = start + later;
            }
        } else if matches!(entry, HistoryEntry::Success { .. })
            && matches!(self.recent[..i].last(), Some(HistoryEntry::Success { success_ms, .. }) if *success_ms == at_ms)
        {
            return;
        }
        self.recent.insert(i, entry);
    }

    fn prune(&mut self, now: u64) {
        // Beyond the maximum hold, only the count can affect selection. Keep
        // enough preceding refusals and intervening resets to reprice a late
        // event at the edge of that window.
        let expired = self
            .recent
            .partition_point(|e| (e.at_ms() / 1000).saturating_add(MAX_DELAY_SECS) <= now);
        let prefix = &mut self.prefix_failures;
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
            let Some(id) = launch else { return false };
            let log = self.launches.entry(id.to_owned()).or_default();
            if line >= log.replay_from {
                if let std::collections::btree_map::Entry::Vacant(pos) = log.lines.entry(line) {
                    pos.insert(LogPosition {
                        at_ms: *at_ms,
                        end: None,
                        hold: None,
                    });
                    return true;
                }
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
        // A live poll can persist the success before exit determines whether
        // an earlier HTTP response was a refusal. Its log position still
        // proves that refusal recovered, even within one clock tick.
        let following_success = launch.and_then(|id| {
            self.recent.iter().find_map(|e| match e {
                HistoryEntry::Success {
                    success_ms,
                    origin: Some((launch, n)),
                } if launch == id && *n > line => Some(*success_ms),
                _ => None,
            })
        });
        let mut position = None;
        if let Some(id) = launch {
            let log = self.launches.entry(id.to_owned()).or_default();
            if line < log.replay_from {
                return false;
            }
            let previous = log.lines.get(&line);
            if observation == RefusalObservation::RefineOnly
                && previous.and_then(|p| p.end).is_none()
            {
                return false;
            }
            // A complete scan has visited every earlier line. Its cursor
            // covers replay. Active holds retain their origin until recovery
            // or expiry, even when a later scan supplies the success.
            let advanced =
                observation != RefusalObservation::LiveExhaustion && line > log.replay_from;
            if advanced {
                log.replay_from = line;
            }
            let pos = log.lines.entry(line).or_insert(LogPosition {
                at_ms,
                end: None,
                hold: None,
            });
            if pos.end.is_some_and(|seen| end <= seen) {
                return advanced;
            }
            at_ms = pos.at_ms.min(at_ms);
            if let Some(upper) = following_success {
                at_ms = at_ms.min(upper);
            }
            pos.at_ms = at_ms;
            continuation = pos.end.replace(end).is_some();
            previous_hold = pos.hold.take();
            position = Some(pos);
        }
        let origin = launch.map(|id| (id.to_owned(), line));
        match event {
            ZaiObservation::LogSuccess { .. }
            | ZaiObservation::Response(ZaiResponse::Success { .. }) => {
                if let Some(id) = launch {
                    self.recover_earlier_lines(id, line, at_ms);
                }
                self.record_success(at_ms, class, origin);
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
                    if following_success.is_some() {
                        return true;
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
                    if let Some(pos) = position {
                        pos.hold = Some(hold);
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
                superseded: following_success.is_some(),
            });
        }
        true
    }
}

fn observe(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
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
    check_zai_registration(root, name, generation)?;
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
    let pool = read_state(root)?;
    let Some((pending, writes)) = plan(root, &pool, name, class, launch, events, jitter, receipt)?
    else {
        return Ok(Vec::new());
    };
    commit(root, pending)?;
    Ok(writes)
}

type PlannedWrite = (Pending, Vec<(Classification, MarkWrite)>);

/// Compute the journal for these events against `pool` without writing.
/// Returns `None` when nothing changed.
#[allow(clippy::too_many_arguments)]
fn plan(
    root: &Path,
    pool: &PoolMarks,
    name: &str,
    class: Option<&str>,
    launch: Option<&str>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
    receipt: Option<u128>,
) -> Result<Option<PlannedWrite>, String> {
    let successes = noted_successes(&success_path(root, name))?;
    if events.is_empty()
        && successes.last().is_none_or(|last| {
            last.at_ms
                <= pool
                    .backoff
                    .get(name)
                    .map_or(0, |streak| streak.applied_proxy_success_ms)
        })
    {
        return Ok(None);
    }
    let before: Vec<_> = pool
        .marks
        .iter()
        .filter(|m| m.name == name)
        .cloned()
        .collect();
    let mut marks = before.clone();
    let mut streak = pool.backoff.get(name).cloned().unwrap_or_default();
    let first = successes.partition_point(|s| s.at_ms <= streak.applied_proxy_success_ms);
    let new = &successes[first..];
    let mut changed = !new.is_empty();
    if let Some(latest) = new.last() {
        for success in new {
            streak.record_success(success.at_ms, success.class.as_deref(), None);
        }
        streak.applied_proxy_success_ms = latest.at_ms;
    }
    let now = epoch_now();
    streak.restore_independent(name, &mut marks);
    streak.prune(now);
    let mut updates = Vec::new();
    for (line, event) in events {
        changed |= streak.apply(*line, event, launch, class, &jitter, &mut updates);
    }
    if !changed {
        return Ok(None);
    }
    let mut releases = read_releases(root, "zai").unwrap_or_default();
    marks.retain_mut(|mark| {
        let recovered = streak
            .scoped_successes
            .iter()
            .any(|success| mark.released_by(name, success.class.as_deref(), success.at_ms / 1000));
        if recovered {
            let Some(operator) = mark.operator.take().filter(|m| m.is_active_at(now)) else {
                return false;
            };
            *mark = *operator;
        }
        true
    });
    releases.extend(streak.releases(name));
    let mut writes = Vec::new();
    for update in updates.into_iter().filter(|u| u.until > now) {
        writes.push(update.apply(name, &mut marks, &releases, now));
    }
    // Project both kinds of revisable evidence over independent holds. A
    // continuation can replace its own deadline while the other responses
    // keep theirs, even when those deadlines are currently hidden.
    let independent = marks.clone();
    for log in streak.launches.values_mut() {
        log.lines.retain(|line, pos| {
            if let Some(hold) = &pos.hold {
                if hold.until > now {
                    writes.push(hold.apply(name, &mut marks, &releases, now));
                } else {
                    pos.hold = None;
                }
            }
            *line >= log.replay_from || pos.hold.is_some()
        });
    }
    for mark in streak
        .local_holds(name)
        .into_iter()
        .filter(|m| m.is_active_at(now))
    {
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
    Ok(Some((
        Pending {
            account: name.to_owned(),
            streak,
            forget: false,
            changes,
            receipt,
        },
        writes,
    )))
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
                forget: false,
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
    use crate::tokens_pool::locking::STALE_LOCK_THRESHOLD;

    #[test]
    fn selection_sees_a_success_after_either_an_installed_or_a_queued_hold() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T);
        for installed in [true, false] {
            clock.set(T);
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
            let class = Some("glm-5");
            Receipt {
                account: "alpha".into(),
                class: class.map(str::to_owned),
                response: ZaiResponse::Hold {
                    at_ms: T * 1000,
                    until: T + 1800,
                    kind: Classification::RateLimited,
                    source: reset::CooldownSource::ProviderReset,
                },
            }
            .save(root, 1)
            .unwrap();
            let lock = MkdirLock::acquire_for_journal(&lock_path(root, "zai")).unwrap();
            if installed {
                recover_pending(root).unwrap();
            }
            let eligible = || registry::list_provider(root, "zai").unwrap()[0].selectable();
            assert!(!eligible());
            clock.set(T + 2);
            observe_zai(
                root,
                "alpha",
                uuid::Uuid::nil(),
                class,
                ZaiResponse::Success {
                    at_ms: (T + 2) * 1000,
                },
                || {},
            )
            .unwrap();
            assert!(eligible(), "installed={installed}");
            drop(lock);
            assert!(eligible(), "after unlock, installed={installed}");
        }
    }

    #[test]
    fn selection_keeps_a_provider_hold_installed_during_its_read() {
        const T: u64 = 1_800_000_000;
        let _clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let lock = MkdirLock::acquire_for_journal(&lock_path(root, "zai")).unwrap();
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
        .save(root, 1)
        .unwrap();
        let path = root.to_path_buf();
        AFTER_STATE_READ.set(Some(Box::new(move || {
            recover_pending(&path).unwrap();
            drop(lock);
        })));

        let mark = active_mark_for_class(root, "zai", "alpha", Some("glm-5"), T).unwrap();
        assert_eq!(mark.and_then(|mark| mark.resets_at), Some(T + 1800));
    }

    #[test]
    fn account_removal_can_retry_after_a_busy_pool_and_resets_the_replacement_streak() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let refuse = |t| {
            let writes = observe(
                root,
                "alpha",
                registry::zai_generation(root, "alpha").unwrap(),
                Some("glm-5"),
                None,
                &[(0, ZaiObservation::Response(ZaiResponse::Refusal { at_ms: t * 1000 }))],
                || 0,
            )
            .unwrap();
            let [(_, MarkWrite::Written(mark))] = writes.as_slice() else {
                panic!("expected a refusal at {t}: {writes:?}");
            };
            mark.resets_at.unwrap() - t
        };
        for i in 0..6 {
            clock.set(T + i * 901);
            refuse(epoch_now());
        }
        clock.set(T + 6 * 901);
        let lock = MkdirLock::acquire_for_journal(&lock_path(root, "zai")).unwrap();
        assert!(registry::remove(root, "zai", "alpha").is_err());
        assert!(registry::read_credential(root, "zai", "alpha").is_ok());
        drop(lock);
        registry::remove(root, "zai", "alpha").unwrap();
        registry::add(root, "zai", "alpha", "TEST_KEY", "replacement-fake-key", false).unwrap();
        assert_eq!(refuse(epoch_now()), 30);
    }

    #[test]
    fn a_failed_retirement_blocks_registration_until_cleanup_can_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let blocked = success_path(root, "alpha");
        std::fs::create_dir(&blocked).unwrap();

        assert!(registry::remove(root, "zai", "alpha").is_err());
        assert!(registry::read_credential(root, "zai", "alpha").is_err());
        let accounts = registry::list_provider(root, "zai").unwrap();
        assert_eq!(accounts.len(), 1);
        assert!(!accounts[0].selectable());
        for force in [false, true] {
            assert!(registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", force).is_err());
        }

        std::fs::remove_dir(blocked).unwrap();
        registry::remove(root, "zai", "alpha").unwrap();
        assert!(registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).is_ok());
    }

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
            uuid::Uuid::nil(),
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
        let write = observe(
            root,
            "alpha",
            uuid::Uuid::nil(),
            Some("glm-5"),
            Some("launch"),
            &events,
            || {
                std::fs::create_dir(&blocked).unwrap();
                0
            },
        );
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
        pub(super) static AFTER_STATE_READ: std::cell::Cell<Option<AfterStateRead>> = const { std::cell::Cell::new(None) };
    }

    type AfterStateRead = Box<dyn FnOnce()>;

    #[test]
    fn listing_eight_accounts_validates_the_history_once_even_if_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for i in 0..8 {
            registry::add(root, "zai", &format!("account-{i}"), "TEST_KEY", "fake-key", false)
                .unwrap();
        }
        let history = Streak {
            launches: (0..10_000)
                .map(|i| (format!("launch-{i}"), LaunchLog::default()))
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
    fn proxy_success_does_not_need_to_install_a_refused_keys_reset() {
        const T: u64 = 1_800_000_000;
        let _clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for name in ["alpha", "beta"] {
            registry::add(root, "zai", name, "TEST_KEY", "fake-key", false).unwrap();
        }
        let success = |name, at_ms| {
            observe_zai(root, name, uuid::Uuid::nil(), None, ZaiResponse::Success { at_ms }, || {})
                .unwrap();
        };
        for i in 0..20 {
            success("alpha", T * 1000 + i);
        }
        assert!(!state_path(root).exists());
        assert!(!pending_path(root).exists());
        assert!(deferred::ids(root).unwrap().is_empty());

        // The refusal is visible to the client, but still waiting for the pool lock.
        let peer = MkdirLock::acquire(&lock_path(root, "zai")).unwrap();
        Receipt {
            account: "alpha".into(),
            class: None,
            response: ZaiResponse::Refusal {
                at_ms: T * 1000 + 20,
            },
        }
        .save(root, 1)
        .unwrap();
        STATE_READS.set(0);
        for i in 21..41 {
            success("beta", T * 1000 + i);
            success("alpha", T * 1000 + i);
        }
        assert_eq!(STATE_READS.get(), 0, "success consulted the full marks store");
        assert_eq!(deferred::ids(root).unwrap(), [1], "only the refusal was queued");
        drop(peer);
        read_marks(root, "zai").unwrap();
        let pool = read_state(root).unwrap();
        assert!(matches!(
            pool.backoff["alpha"].recent.last(),
            Some(HistoryEntry::Success { success_ms, .. }) if *success_ms == T * 1000 + 40
        ));
        success("alpha", T * 1000 + 42);
        assert!(deferred::ids(root).unwrap().is_empty());
    }

    #[test]
    fn healthy_proxy_history_upgrades_the_scalar_and_keeps_the_window_boundary() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let file = success_path(root, "alpha");
        write_secret(&file, &((T - 10) * 1000).to_string()).unwrap();
        let success = |t| {
            observe_zai(
                root,
                "alpha",
                uuid::Uuid::nil(),
                None,
                ZaiResponse::Success { at_ms: t * 1000 },
                || {},
            )
            .unwrap()
        };
        success(T);
        let times = || {
            noted_successes(&file)
                .unwrap()
                .into_iter()
                .map(|success| success.at_ms)
                .collect::<Vec<_>>()
        };
        assert_eq!(times(), [(T - 10) * 1000, T * 1000]);
        clock.set(T + MAX_DELAY_SECS + 1);
        success(T + MAX_DELAY_SECS + 1);
        assert_eq!(times(), [T * 1000, (T + MAX_DELAY_SECS + 1) * 1000]);
        // Both success times were already imported when an older proxy responds.
        let later = T + MAX_DELAY_SECS;
        let refuse = |t| {
            observe(
                root,
                "alpha",
                uuid::Uuid::nil(),
                Some("test"),
                None,
                &[(0, ZaiObservation::Response(ZaiResponse::Refusal { at_ms: t * 1000 }))],
                || 0,
            )
            .unwrap()
        };
        refuse(later - 10);
        success(later - 5);
        refuse(later);
        assert_eq!(
            active_mark(root, "zai", "alpha", later + 1)
                .unwrap()
                .unwrap()
                .resets_at,
            Some(later + 30)
        );
        registry::remove(root, "zai", "alpha").unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn a_scoped_success_outside_the_local_window_still_releases_a_provider_deadline() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        let success = |class, t| {
            observe_zai(
                root,
                "alpha",
                uuid::Uuid::nil(),
                Some(class),
                ZaiResponse::Success { at_ms: t * 1000 },
                || {},
            )
            .unwrap();
        };
        success("glm-5", T);
        clock.set(T + MAX_DELAY_SECS + 1);
        success("other", epoch_now());

        let older = (T - 10) * 1000;
        for (class, released) in [("glm-5", true), ("unrelated", false)] {
            let writes = observe(
                root,
                "alpha",
                uuid::Uuid::nil(),
                Some(class),
                None,
                &[(
                    0,
                    ZaiObservation::Response(ZaiResponse::Hold {
                        at_ms: older,
                        until: T + 1790,
                        kind: Classification::RateLimited,
                        source: reset::CooldownSource::ProviderReset,
                    }),
                )],
                || 0,
            )
            .unwrap();
            assert_eq!(writes.is_empty(), released);
        }
    }

    #[test]
    fn an_expired_late_refusal_does_not_extend_the_streak_past_proxy_success() {
        const T: u64 = 1_800_000_000;
        let _clock = test_clock::pin(T);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
        observe_zai(
            root,
            "alpha",
            uuid::Uuid::nil(),
            None,
            ZaiResponse::Success { at_ms: T * 1000 },
            || {},
        )
        .unwrap();
        // An unproxied launch reports a refusal from two minutes before.
        observe_zai(
            root,
            "alpha",
            uuid::Uuid::nil(),
            Some("old"),
            ZaiResponse::Refusal {
                at_ms: (T - 120) * 1000,
            },
            || {},
        )
        .unwrap();
        let writes = observe_zai(
            root,
            "alpha",
            uuid::Uuid::nil(),
            Some("new"),
            ZaiResponse::Refusal {
                at_ms: T * 1000 + 1,
            },
            || {},
        )
        .unwrap();
        let [(_, MarkWrite::Written(mark))] = writes.as_slice() else {
            panic!("expected one written mark")
        };
        assert!((24..=36).contains(&(mark.resets_at.unwrap() - T)), "{mark:?}");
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
            uuid::Uuid::nil(),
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
        observe_zai(
            root,
            "alpha",
            uuid::Uuid::nil(),
            None,
            ZaiResponse::Success { at_ms: now * 1000 },
            || {},
        )
        .unwrap();
        now += 31;
        clock.set(now);
        assert_eq!(refusal("alpha", now), 30);
        assert_eq!(refusal("beta", now), 60);
        let strong = mark_bad(root, "zai", "alpha", "weekly exhaustion", Some(86400)).unwrap();
        observe_zai(
            root,
            "alpha",
            uuid::Uuid::nil(),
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
                        uuid::Uuid::nil(),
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
            uuid::Uuid::nil(),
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
                uuid::Uuid::nil(),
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
            observe_zai_launch(
                root,
                "alpha",
                uuid::Uuid::nil(),
                Some("glm-5"),
                "launch",
                &events((T + 100) * 1000),
            )
            .unwrap();
            let mark = active_mark(root, "zai", "alpha", T + 100).unwrap().unwrap();
            assert_eq!(mark.resets_at, Some(T + 1800));
            assert!(!pending_path(root).exists());
            let accounts: Accounts = read_json(&state_path(root)).unwrap().unwrap();
            assert!(matches!(accounts["alpha"].recent.as_slice(), [HistoryEntry::Response { .. }]));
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
            assert!(observe(
                root,
                "alpha",
                uuid::Uuid::nil(),
                Some("glm"),
                Some("launch"),
                &events,
                || {
                    std::fs::create_dir(&blocked).unwrap();
                    0
                }
            )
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
            let peer = MkdirLock::acquire(&lock_path(root, "zai")).unwrap();
            let projected = active_mark_for_class(root, "zai", "alpha", Some("glm"), T + 62)
                .unwrap()
                .and_then(|mark| mark.resets_at);
            assert!(pending_path(root).is_file());
            drop(peer);
            assert_eq!(
                projected, expected,
                "contended selection must honor the reconciled horizon"
            );
            for _ in 0..2 {
                observe_zai_launch(
                    root,
                    "alpha",
                    uuid::Uuid::nil(),
                    Some("glm"),
                    "launch",
                    &events,
                )
                .unwrap();
                let mark = active_mark(root, "zai", "alpha", T + 62).unwrap();
                assert_eq!(mark.and_then(|m| m.resets_at), expected);
            }
            assert!(!pending_path(root).exists());
            assert!(matches!(
                read_state(root).unwrap().backoff["alpha"].recent.as_slice(),
                [HistoryEntry::Response { .. }]
            ));
        }
    }

    #[test]
    fn stored_jitter_is_bounded_before_computing_a_deadline() {
        for (stored, expected) in [(i32::MIN, 24), (i32::MAX, 36)] {
            let raw = serde_json::json!({"Response": {
                "at_ms": 1000, "class": null, "origin": null, "jitter": stored
            }});
            let entry: HistoryEntry = serde_json::from_value(raw).unwrap();
            assert_eq!(entry.local_mark("alpha", 0).unwrap().resets_at, Some(1 + expected));
        }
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
        assert!(!queue.join(corrupt).exists());
        assert!(queue.join("notes.txt").is_file());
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
            uuid::Uuid::nil(),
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
        STATE_READS.set(0);
        let marks = read_marks(root, "zai").unwrap();
        assert_eq!(STATE_READS.get(), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].name, "alpha");
        // The first refusal's nominal 30s plus the longest (+20%) jitter.
        assert_eq!(marks[0].resets_at, Some(T + 36));
    }

    #[test]
    fn replay_positions_outlive_any_log_retention() {
        let mut streak = Streak::default();
        const T: u64 = 1_800_000_000;
        let mut log = LaunchLog::default();
        log.lines.insert(
            1,
            LogPosition {
                at_ms: (T - 90 * 24 * 60 * 60) * 1000,
                end: Some(1),
                hold: None,
            },
        );
        streak.launches.insert("old".into(), log);
        streak.prune(T);
        assert_eq!(streak.launches.keys().collect::<Vec<_>>(), ["old"]);
    }

    #[test]
    fn jitter_endpoints_and_hard_cap() {
        assert_eq!((delay(0, -20), delay(0, 20)), (24, 36));
        assert_eq!((delay(3, -20), delay(3, 20)), (192, 288));
        assert_eq!(delay(5, 20), 900);
        assert_eq!(delay(255, -20), 900);
    }
}
