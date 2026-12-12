//! The proxy records typed observations before delivering the HTTP reply.
//! A pool lock timeout or launcher exit leaves the observation for exit ingest
//! or the next selector. Both consume it through the normal pool writer.
use super::*;
use std::fs;
use std::io::ErrorKind;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
struct ProxyResponse {
    workspace: PathBuf,
    account: String,
    generation: String,
    class: Option<String>,
    response: ZaiResponse,
}

pub(in crate::api_keys_pool) struct AppliedProxyResponse {
    pub workspace: PathBuf,
    pub account: String,
    pub class: Option<String>,
    pub recovery: Option<(u64, ReleaseOutcome)>,
    pub writes: Vec<(Classification, MarkWrite)>,
}

fn directory(root: &Path) -> PathBuf {
    provider_dir(root, "zai").join(".proxy-responses")
}

fn path(root: &Path, id: Uuid) -> PathBuf {
    directory(root).join(id.to_string())
}

pub(crate) fn stage_proxy_response(
    site: &crate::api_keys_pool::fleet::Site,
    account: &str,
    generation: Uuid,
    class: Option<&str>,
    response: ZaiResponse,
) -> Result<Uuid, String> {
    validate_account(account)?;
    let root = &site.root;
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
    let id = Uuid::new_v4();
    let body = serde_json::to_vec(&ProxyResponse {
        workspace: site.workspace.clone(),
        account: account.to_owned(),
        generation: generation.to_string(),
        class: class.map(str::to_owned),
        response,
    })
    .map_err(|e| e.to_string())?;
    crate::fs_util::write_atomic_in_existing_dir(
        &path(root, id),
        &body,
        crate::fs_util::AtomicOpts {
            private: true,
            sync_dir: true,
        },
    )
    .map_err(|e| format!("cannot persist Z.ai proxy response: {e}"))?;
    Ok(id)
}

pub(in crate::api_keys_pool) fn apply_proxy_response(
    root: &Path,
    id: Uuid,
) -> Result<Option<AppliedProxyResponse>, String> {
    let _lock = lock_store(root, "zai")?;
    let Some(response) = read_json(&path(root, id), "Z.ai proxy response")? else {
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

fn read_receipts(root: &Path, ids: Vec<Uuid>) -> (Vec<(Uuid, ProxyResponse)>, Option<String>) {
    let mut observations = Vec::new();
    let mut unreadable = None;
    for id in ids {
        match read_json::<ProxyResponse>(&path(root, id), "Z.ai proxy response") {
            Ok(Some(response)) => observations.push((id, response)),
            Ok(None) => {} // The writer committed before this read.
            Err(error) => unreadable = Some(error),
        }
    }
    observations.sort_by_key(|(id, receipt)| {
        let at_ms = match receipt.response {
            ZaiResponse::Success { at_ms }
            | ZaiResponse::Refusal { at_ms }
            | ZaiResponse::Hold { at_ms, .. } => at_ms,
        };
        (at_ms, *id)
    });
    (observations, unreadable)
}

/// Eligibility includes durable refusals even while the writer lock is
/// busy. Use the same reducer and receipt-specific jitter as the commit.
/// A staged success can resolve another staged refusal, but cannot release
/// a hold already committed to the compatibility array until it commits.
pub(in crate::api_keys_pool) fn selection_marks(root: &Path) -> Result<Vec<BadMark>, String> {
    let mut ids = receipt_ids(root)?;
    while !ids.is_empty() {
        let (mut store, _) = MarksStore::load_zai(root)?;
        let count = ids.len();
        let (receipts, unreadable) = read_receipts(root, ids);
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
                .is_some_and(|s| s.applied_proxy.contains(&id.to_string()))
                || !receipt.is_current(root)?
            {
                continue;
            }
            store.project(
                &receipt.account,
                receipt.class.as_deref(),
                None,
                &[(0, ZaiObservation::Response(receipt.response))],
                || jitter_for(id),
                &releases,
            );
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

impl ProxyResponse {
    fn is_current(&self, root: &Path) -> Result<bool, String> {
        let generation =
            Uuid::parse_str(&self.generation).map_err(|_| "invalid Z.ai registration")?;
        current_zai_registration(root, &self.account, generation)
    }
}

/// Only consider already-published observations. A writer which publishes
/// concurrently either commits its own observation or leaves it for the
/// next visit. Selection never waits on the pool lock.
pub(in crate::api_keys_pool) fn replay_proxy_responses(
    root: &Path,
) -> Result<Vec<AppliedProxyResponse>, String> {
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
    let (receipts, unreadable) = read_receipts(root, ids);
    if let Some(error) = unreadable {
        log::warn!("api-keys pool: {error}");
    }
    Ok(receipts
        .into_iter()
        .filter_map(|(id, observation)| match apply_locked(root, id, observation) {
            Ok(applied) => applied,
            Err(error) => {
                log::warn!("api-keys pool: could not replay Z.ai proxy response: {error}");
                None
            }
        })
        .collect())
}

fn apply_locked(
    root: &Path,
    id: Uuid,
    observation: ProxyResponse,
) -> Result<Option<AppliedProxyResponse>, String> {
    let current = observation.is_current(root)?;
    let ProxyResponse {
        workspace,
        account,
        class,
        response,
        ..
    } = observation;
    let applied = if current {
        let mut store = MarksStore::read(root, "zai")?;
        let recovery = match response {
            ZaiResponse::Success { at_ms } => {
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
        streak.applied_proxy.retain(|id| {
            Uuid::parse_str(id).is_ok_and(|id| path(root, id).try_exists().unwrap_or(true))
        });
        if streak.applied_proxy.insert(id.to_string()) {
            // Older readers use the releases file to order fleet evidence.
            // Record a release before the cursor can make this retry a no-op.
            if let Some((release, ReleaseOutcome::Cleared(_))) = &recovery {
                let mut releases = read_releases(root, "zai")?;
                record_release(&mut releases, release.clone());
                write_releases(root, "zai", &releases)?;
            }
            let writes = store.observe(
                root,
                &account,
                class.as_deref(),
                None,
                &[(0, ZaiObservation::Response(response))],
                || jitter_for(id),
            )?;
            Some(AppliedProxyResponse {
                workspace,
                account,
                class,
                recovery: recovery.map(|(release, outcome)| (release.released_at, outcome)),
                writes,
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
        Err(e) => log::warn!("api-keys pool: could not remove applied Z.ai proxy response: {e}"),
    }
    Ok(applied)
}
