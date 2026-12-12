//! Per-key transient refusal history and idempotent launch-log ingestion.
use super::*;
use crate::api_keys_pool::{classify::Classification, live_watch::file_identity, reset};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod proxy;
pub(in crate::api_keys_pool) use proxy::{
    apply_proxy_response, prepare_proxy_response, replay_responses, selection_marks,
    AppliedResponse, PreparedResponse,
};
pub(in crate::api_keys_pool) use proxy::{replay_account_locked, stage_launch_responses};

const HISTORY: usize = 7; // From the seventh refusal even the minimum jitter reaches the cap.
const MAX_DELAY_SECS: u64 = 900;
const LOCAL_REASON: &str = "rate-limited (local Z.ai exponential backoff)";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Streak {
    recent: Vec<HistoryEntry>,
    // Refusal count immediately before the retained history.
    prefix_failures: usize,
    // The latest successful answer covering each allowance. The reset of
    // the key-wide count only needs time, but releases also need scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scoped_successes: Vec<ScopedSuccess>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    provisional: Vec<Change>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    launches: BTreeMap<String, LaunchLog>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    proxy_holds: Vec<HorizonUpdate>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    #[serde(rename = "applied_proxy")]
    applied_receipts: BTreeSet<String>,
}

pub(super) fn decode_history(value: serde_json::Value) -> Result<Streak, serde_json::Error> {
    #[derive(Deserialize)]
    struct CountedHistory {
        failures: usize,
        #[serde(default)]
        last_success_ms: u64,
        #[serde(default)]
        recent_refusals_ms: Vec<u64>,
        #[serde(default)]
        cursors: BTreeMap<String, usize>,
    }
    if value.get("failures").is_none() {
        // Deserialize directly so serde_json can decode the numeric keys
        // inside each launch's line map.
        return serde_json::from_value(value);
    }
    let CountedHistory {
        failures,
        last_success_ms,
        recent_refusals_ms,
        cursors,
    } = serde_json::from_value(value)?;
    let mut streak = Streak {
        prefix_failures: failures.saturating_sub(recent_refusals_ms.len()),
        ..Streak::default()
    };
    if last_success_ms != 0 {
        streak.insert(HistoryEntry::Success {
            success_ms: last_success_ms,
            origin: None,
        });
    }
    for at_ms in recent_refusals_ms {
        // The old marks already carry these responses' deadlines and scopes.
        streak.insert(HistoryEntry::Response {
            at_ms,
            class: None,
            jitter: 0,
            origin: None,
            superseded: true,
        });
    }
    for (id, line) in cursors {
        streak.launches.insert(
            id,
            LaunchLog {
                replay_from: line.saturating_add(1),
                expires_at: epoch_now()
                    .saturating_add(crate::worktree_ops::clean::DEFAULT_LOG_RETENTION_DAYS * 86400),
                ..LaunchLog::default()
            },
        );
    }
    Ok(streak)
}

// Exit scans in order. Live polling can observe a later exhaustion or success
// while leaving an intervening 429 undecided until exit.
#[derive(Clone, Default, Serialize, Deserialize)]
struct LaunchLog {
    replay_from: usize,
    expires_at: u64,
    file: Option<RetainedLog>,
    lines: BTreeMap<usize, LogPosition>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RetainedLog {
    path: PathBuf,
    identity: Option<(u64, u64)>,
}

impl RetainedLog {
    fn open(path: &Path) -> Option<Self> {
        let path = std::path::absolute(path).ok()?;
        let identity = file_identity(&path.metadata().ok()?);
        Some(Self { path, identity })
    }

    fn still_exists(&self) -> bool {
        match self.path.metadata() {
            Ok(meta) => file_identity(&meta) == self.identity,
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    }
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

fn read_jitter<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    Ok(i32::deserialize(deserializer)?.clamp(-20, 20))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::api_keys_pool) enum RefusalObservation {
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

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::api_keys_pool) enum ZaiObservation {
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
        evidence: reset::CooldownEvidence,
        evidence_len: usize,
        account_wide: bool,
        window: Option<u64>,
    },
}

impl ZaiResponse {
    fn at_ms(self) -> u64 {
        match self {
            Self::Success { at_ms } | Self::Refusal { at_ms } | Self::Hold { at_ms, .. } => at_ms,
        }
    }
}

impl ZaiObservation {
    pub(in crate::api_keys_pool) fn log_refusal(
        observation: RefusalObservation,
        at_ms: u64,
        class: Classification,
        text: &str,
    ) -> Self {
        Self::LogResponse {
            observation,
            at_ms,
            class,
            evidence: reset::CooldownEvidence::from_text(class, text),
            evidence_len: text.len(),
            account_wide: class == Classification::Exhausted
                && super::super::classify::exhaustion_is_account_wide(text),
            window: None,
        }
    }

    fn at_ms(&self) -> u64 {
        match self {
            Self::Response(response) => response.at_ms(),
            Self::LogSeen { at_ms }
            | Self::LogSuccess { at_ms, .. }
            | Self::LogResponse { at_ms, .. } => *at_ms,
        }
    }
}

fn delay(failures: usize, jitter_percent: i32) -> u64 {
    let nominal = 30_u64 << failures.min(6);
    (nominal * (100 + jitter_percent) as u64 / 100).min(MAX_DELAY_SECS)
}

pub(super) fn forget(root: &Path, name: &str, keep_operator: bool) -> Result<(), String> {
    let mut store = MarksStore::read(root, "zai")?;
    let removed = store.accounts.remove(name).is_some();
    if removed || store.marks.iter().any(|m| m.name == name) {
        store.marks.retain_mut(|mark| {
            if mark.name != name {
                return true;
            }
            if keep_operator {
                if !mark.is_automatic() {
                    return true;
                }
                if let Some(operator) = mark.operator.take() {
                    *mark = *operator;
                    return true;
                }
            }
            false
        });
        store.save(root, "zai")?;
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ScopedSuccess {
    at_ms: u64,
    class: Option<String>,
}

impl ScopedSuccess {
    pub(super) fn release(&self, name: &str) -> Release {
        Release {
            name: name.to_owned(),
            model_class: self.class.clone(),
            released_at: self.at_ms / 1000,
        }
    }
}

#[cfg(test)]
pub(crate) fn observe_zai(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
    model_class: Option<&str>,
    response: ZaiResponse,
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    observe(
        root,
        name,
        generation,
        model_class,
        None,
        &[(0, ZaiObservation::Response(response))],
        random_jitter,
    )
}

/// Buffer-only callers have no file to inspect. Their cursors use the
/// workspace's log-retention window; file-backed callers can prove that a
/// log kept beyond that window is still replayable.
#[derive(Clone, Copy)]
pub(in crate::api_keys_pool) struct LaunchSource<'a> {
    pub id: &'a str,
    pub file: Option<&'a Path>,
    pub retention_secs: u64,
}

pub(in crate::api_keys_pool) fn try_observe_zai_launch(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
    model_class: Option<&str>,
    launch: LaunchSource<'_>,
    events: &[(usize, ZaiObservation)],
) -> Result<Option<ZaiWrites>, String> {
    if events.is_empty() {
        return Ok(Some(ZaiWrites::default()));
    }
    validate_account(name)?;
    let Some(_lock) = MkdirLock::try_acquire(
        &lock_path(root, "zai"),
        crate::tokens_pool::locking::STALE_LOCK_THRESHOLD,
    )?
    else {
        return Ok(None);
    };
    if !current_zai_registration(root, name, generation)? {
        // A retired batch cannot become current on a retry. Consume it so
        // later observations in the same watcher can still be persisted.
        return Ok(Some(ZaiWrites::default()));
    }
    if proxy::has_queued_launch(root, launch.id) {
        return Ok(None);
    }
    MarksStore::read(root, "zai")?
        .observe(root, name, model_class, Some(launch), events, random_jitter)
        .map(Some)
}

#[derive(Default)]
pub(in crate::api_keys_pool) struct ZaiWrites {
    pub visible: Vec<(Classification, MarkWrite)>,
    pub reports: Vec<(Classification, BadMark)>,
}

fn jitter_for(id: uuid::Uuid) -> i32 {
    (id.as_u128() % 41) as i32 - 20
}

// Selection and the writer must agree even before a deferred launch is committed.
fn launch_jitter(id: &str, line: usize) -> i32 {
    use sha2::{Digest, Sha256};

    let hash = Sha256::new()
        .chain_update(id.as_bytes())
        .chain_update((line as u64).to_le_bytes())
        .finalize();
    i32::from(u16::from_le_bytes([hash[0], hash[1]]) % 41) - 20
}

fn random_jitter() -> i32 {
    jitter_for(uuid::Uuid::new_v4())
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
    fn dominates(&self, other: &Self) -> bool {
        self.class == other.class && self.at_ms >= other.at_ms && self.until >= other.until
    }

    fn mark(&self, name: &str) -> BadMark {
        BadMark {
            name: name.to_owned(),
            reason: self.reason.clone(),
            marked_at: self.marked_at,
            resets_at: Some(self.until),
            model_class: self.class.clone(),
            observed_at: Some(self.at_ms / 1000),
            operator: None,
        }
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

    fn recovered(&self, class: Option<&str>, at_ms: u64) -> bool {
        self.scoped_successes.iter().any(|success| {
            success.at_ms > at_ms && recovery_covers(success.class.as_deref(), class)
        })
    }

    pub(super) fn known_automatic_mark(&self, stored: &BadMark) -> Option<&BadMark> {
        self.provisional
            .iter()
            .filter_map(|change| change.after.as_ref())
            .find(|known| known.is_automatic() && Change::matches_stored(stored, known))
    }

    fn restore_independent(&mut self, name: &str, marks: &mut Vec<BadMark>) {
        for previous in std::mem::take(&mut self.provisional) {
            if !previous.restore(marks, name) {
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
                self.proxy_holds
                    .retain(|hold| hold.class.as_deref() != previous.class());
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

    /// Rebuild the visible marks from the independent holds and retained responses.
    fn project_holds(
        &mut self,
        name: &str,
        marks: &mut Vec<BadMark>,
        releases: &[Release],
        now: u64,
    ) -> Vec<(Classification, MarkWrite)> {
        marks.retain_mut(|mark| {
            let recovered = self.scoped_successes.iter().any(|success| {
                mark.released_by(name, success.class.as_deref(), success.at_ms / 1000)
            });
            if recovered {
                let Some(operator) = mark.operator.take().filter(|m| m.is_active_at(now)) else {
                    return false;
                };
                *mark = *operator;
            }
            true
        });
        let independent = marks.clone();
        // A continuation can replace its own deadline. Other responses
        // keep theirs even when those deadlines are hidden by a longer hold.
        let successes = &self.scoped_successes;
        let applies = |hold: &HorizonUpdate| {
            hold.until > now
                && !successes.iter().any(|success| {
                    success.at_ms > hold.at_ms
                        && recovery_covers(success.class.as_deref(), hold.class.as_deref())
                })
        };
        self.proxy_holds.retain(applies);
        for log in self.launches.values_mut() {
            log.lines.retain(|line, pos| {
                if pos.hold.as_ref().is_some_and(|hold| !applies(hold)) {
                    pos.hold = None;
                }
                *line >= log.replay_from || pos.hold.is_some()
            });
        }
        let holds = self.reportable_holds(name, releases, now);
        let writes = holds
            .into_iter()
            .map(|(kind, mark)| (kind, update_mark(marks, releases, mark, now, Evidence::Distinct)))
            .collect();
        self.provisional = changes(&independent, marks);
        writes
    }

    fn reportable_holds(
        &self,
        name: &str,
        releases: &[Release],
        now: u64,
    ) -> Vec<(Classification, BadMark)> {
        self.proxy_holds
            .iter()
            .chain(
                self.launches
                    .values()
                    .flat_map(|log| log.lines.values().filter_map(|pos| pos.hold.as_ref())),
            )
            .map(|hold| (hold.kind, hold.mark(name)))
            .chain(
                self.local_holds(name)
                    .into_iter()
                    .map(|mark| (Classification::RateLimited, mark)),
            )
            .filter(|(_, mark)| {
                mark.is_active_at(now)
                    && !releases.iter().any(|release| {
                        mark.released_by(
                            &release.name,
                            release.model_class.as_deref(),
                            release.released_at,
                        )
                    })
            })
            .collect()
    }

    fn local_holds(&self, name: &str) -> Vec<BadMark> {
        let mut failures = self.prefix_failures;
        let mut marks = Vec::new();
        for entry in &self.recent {
            if let Some(mark) = entry.local_mark(name, failures) {
                if !self.recovered(mark.model_class.as_deref(), entry.at_ms()) {
                    marks.push(mark);
                }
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

    fn prune(&mut self, now: u64, current_log: Option<&str>) -> bool {
        let count = self.launches.len();
        self.launches.retain(|id, log| {
            Some(id.as_str()) == current_log
                || log.expires_at > now
                || log
                    .lines
                    .values()
                    .any(|pos| pos.hold.as_ref().is_some_and(|hold| hold.until > now))
                || log.file.as_ref().is_some_and(RetainedLog::still_exists)
        });
        // Beyond the maximum hold, only the count can affect selection. Keep
        // enough preceding refusals and intervening resets to reprice a late
        // event at the edge of that window.
        let expired = self
            .recent
            .partition_point(|e| (e.at_ms() / 1000).saturating_add(MAX_DELAY_SECS) <= now);
        let prefix = &mut self.prefix_failures;
        let folded = expired.saturating_sub(2 * HISTORY);
        for entry in self.recent.drain(..folded) {
            *prefix = entry.advance(*prefix);
        }
        count != self.launches.len() || folded > 0
    }

    fn apply(
        &mut self,
        line: usize,
        event: &ZaiObservation,
        launch: Option<&str>,
        class: Option<&str>,
        jitter: &impl Fn() -> i32,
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
        let mut at_ms = event.at_ms();
        let end = match event {
            ZaiObservation::LogResponse { evidence_len, .. } => *evidence_len,
            _ => line,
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
                let hold = HorizonUpdate {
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
                };
                // A newer answer with at least the same deadline subsumes an
                // older one. Otherwise either may survive a delayed recovery.
                if !self
                    .proxy_holds
                    .iter()
                    .any(|existing| existing.dominates(&hold))
                {
                    self.proxy_holds
                        .retain(|existing| !hold.dominates(existing));
                    self.proxy_holds.push(hold);
                }
                return true;
            }
            ZaiObservation::LogResponse {
                class: kind,
                evidence,
                account_wide,
                window,
                ..
            } => {
                let at = at_ms / 1000;
                let Some((cooldown, source)) = evidence.resolve(*kind, at, *window) else {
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
                    let scope = if *account_wide { None } else { class };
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
                jitter: origin
                    .as_ref()
                    .map_or_else(jitter, |(id, line)| launch_jitter(id, *line)),
                origin,
                superseded: following_success.is_some(),
            });
        }
        true
    }
}

#[cfg(test)]
fn observe(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
    class: Option<&str>,
    launch: Option<LaunchSource<'_>>,
    events: &[(usize, ZaiObservation)],
    jitter: impl Fn() -> i32,
) -> Result<Vec<(Classification, MarkWrite)>, String> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    validate_account(name)?;
    let _lock = lock_registered(root, "zai", name)?;
    check_zai_registration(root, name, generation)?;
    MarksStore::read(root, "zai")?
        .observe(root, name, class, launch, events, jitter)
        .map(|writes| writes.visible)
}

impl MarksStore {
    fn observe(
        mut self,
        root: &Path,
        name: &str,
        class: Option<&str>,
        launch: Option<LaunchSource<'_>>,
        events: &[(usize, ZaiObservation)],
        jitter: impl Fn() -> i32,
    ) -> Result<ZaiWrites, String> {
        let releases = read_releases(root, "zai").unwrap_or_default();
        let Some(writes) = self.project(name, class, launch, events, jitter, &releases) else {
            return Ok(ZaiWrites::default());
        };
        self.save(root, "zai")?;
        Ok(writes)
    }

    fn project(
        &mut self,
        name: &str,
        class: Option<&str>,
        launch: Option<LaunchSource<'_>>,
        events: &[(usize, ZaiObservation)],
        jitter: impl Fn() -> i32,
        releases: &[Release],
    ) -> Option<ZaiWrites> {
        let before: Vec<_> = self
            .marks
            .iter()
            .filter(|m| m.name == name)
            .cloned()
            .collect();
        let mut marks = before.clone();
        let mut streak = self.accounts.remove(name).unwrap_or_default();
        let now = epoch_now();
        streak.restore_independent(name, &mut marks);
        let report_key = |kind: Classification, mark: &BadMark| {
            (kind.label(), mark.model_class.clone(), mark.observed_at, mark.resets_at)
        };
        let mut reported: std::collections::HashSet<_> = streak
            .reportable_holds(name, releases, now)
            .iter()
            .map(|(kind, mark)| report_key(*kind, mark))
            .collect();
        let pruned = streak.prune(now, launch.map(|source| source.id));
        let mut changed = false;
        for (line, event) in events {
            changed |= streak.apply(*line, event, launch.map(|source| source.id), class, &jitter);
        }
        if let Some(source) = launch {
            if let Some(log) = streak.launches.get_mut(source.id) {
                // Learn a real path even if a buffer-only reader saw this log first.
                if log.file.is_none() && source.file.is_some() {
                    log.file = source.file.and_then(RetainedLog::open);
                    changed |= log.file.is_some();
                }
                if changed {
                    log.expires_at = now.saturating_add(source.retention_secs);
                }
            }
        }
        if !changed && !pruned {
            streak.provisional = changes(&marks, &before);
            self.accounts.insert(name.to_owned(), streak);
            return None;
        }
        let mut writes = streak.project_holds(name, &mut marks, releases, now);
        let changes = changes(&before, &marks);
        // Live feedback describes changes to the local effective marks.
        writes.retain(|(_, write)| {
            matches!(write, MarkWrite::Written(m)
        if changes.iter().any(|c| c.after.as_ref() == Some(m)))
        });
        // The captain also needs newly learned refusals hidden under longer
        // deadlines. A later recovery might clear only the older refusal.
        let mut reports = streak.reportable_holds(name, releases, now);
        reports.retain(|(kind, mark)| reported.insert(report_key(*kind, mark)));
        self.marks.retain(|m| m.name != name);
        self.marks.extend(marks);
        self.accounts.insert(name.to_owned(), streak);
        Some(ZaiWrites {
            visible: writes,
            reports,
        })
    }
}

impl MarksStore {
    pub(super) fn reconcile_release(&mut self, release: &Release, releases: &[Release], now: u64) {
        let Some(streak) = self.accounts.get_mut(&release.name) else {
            release.clear_marks(&mut self.marks, now);
            return;
        };
        let mut marks: Vec<_> = self
            .marks
            .extract_if(.., |mark| mark.name == release.name)
            .collect();
        // The released visible mark may have displaced a separate hold.
        // Restore the independent layer before applying the recovery, then
        // project again so a newer refusal can regain its own deadline.
        streak.restore_independent(&release.name, &mut marks);
        release.clear_marks(&mut marks, now);
        streak.project_holds(&release.name, &mut marks, releases, now);
        self.marks.extend(marks);
    }

    /// Keep a provider-directed deadline underneath a provisional local hold,
    /// even when only a later correction makes that deadline visible.
    pub(super) fn record_mark(
        &mut self,
        mark: BadMark,
        releases: &[Release],
        now: u64,
    ) -> (MarkWrite, bool) {
        let current = self
            .marks
            .iter()
            .find(|m| m.name == mark.name && m.model_class == mark.model_class);
        let layer = self
            .accounts
            .get_mut(&mark.name)
            .filter(|_| mark.is_automatic())
            .and_then(|streak| {
                streak
                    .provisional
                    .iter_mut()
                    .find(|c| c.after.is_some() && c.after.as_ref() == current)
            });
        let result =
            update_mark(&mut self.marks, releases, mark.clone(), now, Evidence::PossiblyRepeated);
        let mut changed = matches!(result, MarkWrite::Written(_));
        if let (Some(layer), MarkWrite::Written(visible) | MarkWrite::AlreadyCovered(visible)) =
            (layer, &result)
        {
            let mut independent: Vec<_> = layer.before.clone().into_iter().collect();
            update_mark(&mut independent, releases, mark, now, Evidence::PossiblyRepeated);
            let baseline = independent.pop();
            changed |= layer.before != baseline || layer.after.as_ref() != Some(visible);
            layer.before = baseline;
            layer.after = Some(visible.clone());
        }
        (result, changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_keys_pool::registry;

    #[test]
    fn a_delayed_proxy_success_clears_only_the_deadline_that_preceded_it() {
        const T: u64 = 1_800_000_000;
        let clock = test_clock::pin(T);
        let class = Some("glm-5");
        let response = |at, until| ZaiResponse::Hold {
            at_ms: (T + at) * 1000,
            until: T + until,
            kind: Classification::RateLimited,
            source: reset::CooldownSource::ProviderReset,
        };
        let success = ZaiResponse::Success {
            at_ms: (T + 5) * 1000,
        };
        let long = response(0, 1800);
        let short = response(10, 70);
        for order in [
            [long, short, success],
            [long, success, short],
            [short, long, success],
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            registry::add(root, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
            clock.set(T + 11);
            for response in order {
                observe_zai(root, "alpha", uuid::Uuid::nil(), class, response).unwrap();
            }
            let mark = active_mark_for_class(root, "zai", "alpha", class, T + 69)
                .unwrap()
                .unwrap();
            assert_eq!(mark.resets_at, Some(T + 70));
            assert_eq!(mark.observed_at, Some(T + 10));
            assert!(active_mark_for_class(root, "zai", "alpha", class, T + 70)
                .unwrap()
                .is_none());
        }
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
        let lock = MkdirLock::acquire(&lock_path(root, "zai")).unwrap();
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
        let blocked = marks_path(root, "zai");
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
    fn replay_cursors_follow_log_retention_without_forgetting_the_streak() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("kept.log");
        std::fs::write(&file, "").unwrap();
        let mut streak = Streak {
            prefix_failures: 3,
            ..Streak::default()
        };
        for (id, path) in [("kept", RetainedLog::open(&file)), ("buffer", None)] {
            streak.launches.insert(
                id.into(),
                LaunchLog {
                    expires_at: 10,
                    file: path,
                    ..LaunchLog::default()
                },
            );
        }
        assert!(!streak.prune(9, None));
        assert!(streak.prune(10, None));
        assert_eq!(streak.launches.keys().collect::<Vec<_>>(), ["kept"]);
        std::fs::remove_file(file).unwrap();
        assert!(streak.prune(11, None));
        assert!(streak.launches.is_empty());
        assert_eq!(streak.prefix_failures, 3);
    }

    #[test]
    fn jitter_endpoints_and_hard_cap() {
        assert_eq!((delay(0, -20), delay(0, 20)), (24, 36));
        assert_eq!((delay(3, -20), delay(3, 20)), (192, 288));
        assert_eq!(delay(5, 20), 900);
        assert_eq!(delay(255, -20), 900);
    }
}
