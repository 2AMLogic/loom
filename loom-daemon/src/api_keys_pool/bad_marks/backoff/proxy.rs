//! The proxy stages its response before replying. Live and exit ingestion
//! stage launch observations when the writer is busy. Selection honors all
//! receipts and retries the normal pool writer.
use super::*;
use std::fs;
use std::io::ErrorKind;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
struct ResponseReceipt {
    workspace: PathBuf,
    account: String,
    generation: String,
    class: Option<String>,
    #[serde(flatten)]
    evidence: EvidenceBatch,
}

// Keep the existing `response` field for receipts written by the proxy.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum EvidenceBatch {
    Response(ZaiResponse),
    Launch(LaunchBatch),
}

#[derive(Deserialize, Serialize)]
struct LaunchBatch {
    id: String,
    file: Option<PathBuf>,
    retention_secs: u64,
    events: Vec<(usize, ZaiObservation)>,
}

impl EvidenceBatch {
    fn at_ms(&self) -> u64 {
        match self {
            Self::Response(response) => response.at_ms(),
            Self::Launch(batch) => batch.events.first().map_or(0, |(_, event)| event.at_ms()),
        }
    }

    fn with_observations<T>(
        &self,
        apply: impl FnOnce(Option<LaunchSource<'_>>, &[(usize, ZaiObservation)]) -> T,
    ) -> T {
        match self {
            Self::Response(response) => apply(None, &[(0, ZaiObservation::Response(*response))]),
            Self::Launch(batch) => apply(
                Some(LaunchSource {
                    id: &batch.id,
                    file: batch.file.as_deref(),
                    retention_secs: batch.retention_secs,
                }),
                &batch.events,
            ),
        }
    }
}

pub(in crate::api_keys_pool) struct AppliedResponse {
    pub workspace: PathBuf,
    pub account: String,
    pub class: Option<String>,
    pub recovery: Option<(u64, ReleaseOutcome)>,
    pub reports: Vec<(Classification, BadMark)>,
}

fn directory(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".proxy-responses")
}

fn path(root: &Path, id: Uuid) -> PathBuf {
    directory(root).join(id.to_string())
}

pub(in crate::api_keys_pool) enum PreparedResponse {
    Staged(Uuid),
    Committed(Option<AppliedResponse>),
}

pub(in crate::api_keys_pool) fn prepare_proxy_response(
    site: &crate::api_keys_pool::fleet::Site,
    account: &str,
    generation: Uuid,
    class: Option<&str>,
    response: ZaiResponse,
) -> Result<PreparedResponse, String> {
    validate_account(account)?;
    let id = Uuid::new_v4();
    let receipt = receipt(site, account, generation, class, EvidenceBatch::Response(response));
    match stage_receipt(&site.root, id, &receipt) {
        Ok(()) => Ok(PreparedResponse::Staged(id)),
        Err(error) => {
            // A failed atomic write did not publish the receipt. Apply the
            // same typed observation directly under the normal marks lock.
            log::warn!("api-keys pool: {error}; committing the Z.ai response directly");
            let apply = || {
                let _lock = lock_store(&site.root, "zai")?;
                apply_locked(&site.root, id, receipt)
            };
            apply()
                .map(PreparedResponse::Committed)
                .map_err(|commit| format!("{error}; direct commit failed: {commit}"))
        }
    }
}

pub(in crate::api_keys_pool) fn stage_launch_responses(
    site: &crate::api_keys_pool::fleet::Site,
    account: &str,
    generation: Uuid,
    class: Option<&str>,
    launch: LaunchSource<'_>,
    events: &[(usize, ZaiObservation)],
) -> Result<(), String> {
    validate_account(account)?;
    let receipt = receipt(
        site,
        account,
        generation,
        class,
        EvidenceBatch::Launch(LaunchBatch {
            id: launch.id.to_owned(),
            file: launch.file.map(Path::to_owned),
            retention_secs: launch.retention_secs,
            events: events.to_vec(),
        }),
    );
    stage_receipt(&site.root, Uuid::new_v4(), &receipt)
}

fn receipt(
    site: &crate::api_keys_pool::fleet::Site,
    account: &str,
    generation: Uuid,
    class: Option<&str>,
    evidence: EvidenceBatch,
) -> ResponseReceipt {
    ResponseReceipt {
        workspace: site.workspace.clone(),
        account: account.to_owned(),
        generation: generation.to_string(),
        class: class.map(str::to_owned),
        evidence,
    }
}

fn stage_receipt(root: &Path, id: Uuid, receipt: &ResponseReceipt) -> Result<(), String> {
    let dir = directory(root);
    // Registration already created the provider directory. Do not recreate
    // a pool removed while this request was in flight.
    match fs::create_dir(&dir) {
        Ok(()) => {
            restrict_dir(&dir);
            if let Ok(parent) = fs::File::open(provider_dir(root, "zai")) {
                let _ = parent.sync_all();
            }
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
    }
    let body = serde_json::to_vec(receipt).map_err(|e| e.to_string())?;
    crate::fs_util::write_atomic_in_existing_dir(
        &path(root, id),
        &body,
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: true,
        },
    )
    .map_err(|e| format!("cannot persist Z.ai response receipt: {e}"))
}

pub(in crate::api_keys_pool) fn apply_proxy_response(
    root: &Path,
    id: Uuid,
) -> Result<Option<AppliedResponse>, String> {
    let _lock = lock_store(root, "zai")?;
    let Some(response) = read_json(&path(root, id), "Z.ai response receipt")? else {
        return Ok(None);
    };
    apply_locked(root, id, response)
}

fn receipt_ids(root: &Path) -> Result<Vec<Uuid>, String> {
    let dir = directory(root);
    let files = match fs::read_dir(&dir) {
        Ok(files) => files,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
    };
    let mut ids = Vec::new();
    for entry in files {
        let name = entry
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .file_name();
        if let Some(id) = name.to_str().and_then(|name| Uuid::parse_str(name).ok()) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn read_receipts(root: &Path, ids: Vec<Uuid>) -> (Vec<(Uuid, ResponseReceipt)>, Option<String>) {
    let mut observations = Vec::new();
    let mut unreadable = None;
    for id in ids {
        match read_json::<ResponseReceipt>(&path(root, id), "Z.ai response receipt") {
            Ok(Some(response)) => observations.push((id, response)),
            Ok(None) => {} // The writer committed before this read.
            Err(error) => unreadable = Some(error),
        }
    }
    (observations, unreadable)
}

fn ordered_receipts(root: &Path, ids: Vec<Uuid>) -> (Vec<(Uuid, ResponseReceipt)>, Option<String>) {
    let (mut receipts, unreadable) = read_receipts(root, ids);
    preserve_first_observations(&mut receipts);
    receipts.sort_by_key(|(id, receipt)| (receipt.evidence.at_ms(), *id));
    (receipts, unreadable)
}

fn preserve_first_observations(receipts: &mut [(Uuid, ResponseReceipt)]) {
    // An exit scan can sort ahead of a live batch because its first event
    // is earlier, yet give a later estimate for a refusal both batches saw.
    // Give every copy the earliest time before either can advance the cursor.
    let mut launches = BTreeMap::<_, Vec<_>>::new();
    for (_, receipt) in receipts {
        if let EvidenceBatch::Launch(batch) = &mut receipt.evidence {
            launches
                .entry((&receipt.account, &receipt.generation, &receipt.class, &batch.id))
                .or_default()
                .push(&mut batch.events);
        }
    }
    for batches in launches.into_values().filter(|batches| batches.len() > 1) {
        let mut first_seen = BTreeMap::<usize, u64>::new();
        for (line, event) in batches.iter().flat_map(|events| events.iter()) {
            let at_ms = event.at_ms();
            first_seen
                .entry(*line)
                .and_modify(|earliest| *earliest = (*earliest).min(at_ms))
                .or_insert(at_ms);
        }
        for (line, event) in batches.into_iter().flatten() {
            match event {
                ZaiObservation::LogSeen { at_ms }
                | ZaiObservation::LogSuccess { at_ms, .. }
                | ZaiObservation::LogResponse { at_ms, .. } => *at_ms = first_seen[line],
                ZaiObservation::Response(_) => {}
            }
        }
    }
}

// Called under the pool writer lock after the caller tried to replay the
// queue. If a receipt survived that attempt, stage the new batch too so an
// exit scan cannot advance its cursor past the first-observed timestamps.
pub(super) fn has_queued_launch(root: &Path, launch: &str) -> bool {
    let Ok(ids) = receipt_ids(root) else {
        return false;
    };
    read_receipts(root, ids).0.iter().any(|(_, receipt)| {
        matches!(&receipt.evidence, EvidenceBatch::Launch(batch) if batch.id == launch)
    })
}

/// Eligibility includes durable refusals even while the writer lock is
/// busy. Use the same reducer and jitter as the commit.
/// A staged success can resolve another staged refusal, but cannot release
/// a hold already committed to the compatibility array until it commits.
pub(in crate::api_keys_pool) fn selection_marks(root: &Path) -> Result<Vec<BadMark>, String> {
    let mut ids = receipt_ids(root)?;
    while !ids.is_empty() {
        let (mut store, _) = MarksStore::load_zai(root)?;
        let count = ids.len();
        let (receipts, unreadable) = ordered_receipts(root, ids);
        if let Some(error) = unreadable {
            return Err(error);
        }
        if receipts.len() < count {
            // Each missing receipt committed before its unlink. Refresh
            // the snapshot before relying on those committed marks.
            ids = receipts.into_iter().map(|(id, _)| id).collect();
            continue;
        }
        let mut marks = store.marks.clone();
        let releases = read_releases(root, "zai").unwrap_or_default();
        for (id, receipt) in receipts {
            if store
                .accounts
                .get(&receipt.account)
                .is_some_and(|s| s.applied_receipts.contains(&id.to_string()))
                || !receipt.is_current(root)?
            {
                continue;
            }
            receipt.evidence.with_observations(|launch, events| {
                store.project(
                    &receipt.account,
                    receipt.class.as_deref(),
                    launch,
                    events,
                    || jitter_for(id),
                    &releases,
                )
            });
        }
        let now = epoch_now();
        for mark in store
            .marks
            .into_iter()
            .filter(|mark| mark.is_automatic() && mark.is_active_at(now))
        {
            update_mark(&mut marks, &[], mark, now, Evidence::Distinct);
        }
        return Ok(marks);
    }
    store::read_zai_marks(root)
}

impl ResponseReceipt {
    fn is_current(&self, root: &Path) -> Result<bool, String> {
        let generation =
            Uuid::parse_str(&self.generation).map_err(|_| "invalid Z.ai registration")?;
        current_zai_registration(root, &self.account, generation)
    }
}

/// Only consider already-published observations. A writer which publishes
/// concurrently either commits its own observation or leaves it for the
/// next visit. Selection never waits on the pool lock.
pub(in crate::api_keys_pool) fn replay_responses(
    root: &Path,
) -> Result<Vec<AppliedResponse>, String> {
    let ids = receipt_ids(root)?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let Some(_lock) = MkdirLock::try_acquire(
        &lock_path(root, "zai"),
        crate::tokens_pool::locking::STALE_LOCK_THRESHOLD,
    )?
    else {
        return Ok(Vec::new());
    };
    let (receipts, unreadable) = ordered_receipts(root, receipt_ids(root)?);
    if let Some(error) = unreadable {
        log::warn!("api-keys pool: {error}");
    }
    Ok(receipts
        .into_iter()
        .filter_map(|(id, observation)| match apply_locked(root, id, observation) {
            Ok(applied) => applied,
            Err(error) => {
                log::warn!("api-keys pool: could not replay Z.ai response receipt: {error}");
                None
            }
        })
        .collect())
}

/// Reconcile an operator's target account while holding the pool writer lock.
pub(in crate::api_keys_pool) fn replay_account_locked(
    root: &Path,
    account: &str,
    applied: &mut Vec<AppliedResponse>,
) -> Result<(), String> {
    let (receipts, unreadable) = ordered_receipts(root, receipt_ids(root)?);
    if let Some(error) = unreadable {
        return Err(error);
    }
    for (id, receipt) in receipts
        .into_iter()
        .filter(|(_, receipt)| receipt.account == account)
    {
        applied.extend(apply_locked(root, id, receipt)?);
    }
    Ok(())
}

fn apply_locked(
    root: &Path,
    id: Uuid,
    observation: ResponseReceipt,
) -> Result<Option<AppliedResponse>, String> {
    let current = observation.is_current(root)?;
    let ResponseReceipt {
        workspace,
        account,
        class,
        evidence,
        ..
    } = observation;
    let applied = if current {
        let mut store = MarksStore::read(root, "zai")?;
        let recovery = match evidence {
            EvidenceBatch::Response(ZaiResponse::Success { at_ms }) => {
                let release = Release {
                    name: account.clone(),
                    model_class: class.clone(),
                    released_at: at_ms / 1000,
                };
                let outcome = release.outcome(&store.marks, epoch_now());
                Some((release, outcome))
            }
            _ => None,
        };
        let streak = store.accounts.entry(account.clone()).or_default();
        streak.applied_receipts.retain(|id| {
            Uuid::parse_str(id).is_ok_and(|id| path(root, id).try_exists().unwrap_or(true))
        });
        if streak.applied_receipts.insert(id.to_string()) {
            // Older readers use the releases file to order fleet evidence.
            // Record a release before the cursor can make this retry a no-op.
            if let Some((release, ReleaseOutcome::Cleared(_))) = &recovery {
                let mut releases = read_releases(root, "zai")?;
                record_release(&mut releases, release.clone());
                write_releases(root, "zai", &releases)?;
            }
            let writes = evidence.with_observations(|launch, events| {
                store.observe(root, &account, class.as_deref(), launch, events, || jitter_for(id))
            })?;
            Some(AppliedResponse {
                workspace,
                account,
                class,
                recovery: recovery.map(|(release, outcome)| (release.released_at, outcome)),
                reports: writes.reports,
            })
        } else {
            None
        }
    } else {
        None
    };
    // Sync the unlink before the next mutation can discard the committed ID.
    match fs::remove_file(path(root, id)) {
        Ok(()) => {
            if let Ok(dir) = fs::File::open(directory(root)) {
                let _ = dir.sync_all();
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => log::warn!("api-keys pool: could not remove applied Z.ai response receipt: {e}"),
    }
    Ok(applied)
}
