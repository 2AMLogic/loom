//! The worker's side of the captain's no-verdict ledger
//! ([`super::no_verdict`], #18047): record a Judge pass, read a head's
//! passes, clear them.
//!
//! `Ok(None)` means there is no ledger to ask: this host is not in fleet
//! mode, or the captain is from before the ledger (`404`). `Err` means there
//! may be one and it did not answer. The released lease comments stay a
//! source of their own, so a caller goes on with them either way. Nothing
//! here feeds the claim fallback hysteresis.

use std::path::Path;
use std::time::Instant;

use serde::de::DeserializeOwned;
use serde::Serialize;

use super::client::{self, CallError, CallFacts};
use super::proto::{
    AckResponse, NoVerdictClearRequest, NoVerdictClearResponse, NoVerdictPass,
    NoVerdictReadRequest, NoVerdictReadResponse, NoVerdictRequest, NO_VERDICT_CLEAR_PATH,
    NO_VERDICT_PATH, NO_VERDICT_READ_PATH,
};
#[cfg(not(test))]
use super::worker;

/// The captain's url and this host's id, in fleet mode. A test names its own
/// ([`set_test_captain`]): a fleet host's config would send it to the real
/// captain.
#[cfg(not(test))]
fn captain(root: &Path) -> Option<(String, String)> {
    Some((worker::host_endpoint(root)?, worker::host_id()))
}

#[cfg(test)]
fn captain(_root: &Path) -> Option<(String, String)> {
    TEST_CAPTAIN.with(|c| c.borrow().clone())
}

#[cfg(test)]
thread_local! {
    static TEST_CAPTAIN: std::cell::RefCell<Option<(String, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// This thread's captain `url`, called as `host_id`; `None` for no fleet mode.
#[cfg(test)]
pub(crate) fn set_test_captain(captain: Option<(String, String)>) {
    TEST_CAPTAIN.with(|c| *c.borrow_mut() = captain);
}

/// Record `pass` on PR `item` of `repo`. `Some(true)`: it is a new record.
///
/// # Errors
///
/// The captain gave no usable answer; the pass may not be recorded.
pub fn record(
    root: &Path,
    repo: &str,
    item: u64,
    pass: &NoVerdictPass,
) -> Result<Option<bool>, CallError> {
    let Some((url, host_id)) = captain(root) else {
        return Ok(None);
    };
    let request = NoVerdictRequest {
        host_id,
        repo: repo.to_string(),
        item,
        head: pass.head.clone(),
        labels: pass.labels.clone(),
        lease_host: pass.lease_host.clone(),
        sweep: pass.sweep.clone(),
        lease: pass.lease,
    };
    let answer = call(&url, NO_VERDICT_PATH, repo, item, &request, |a: &AckResponse| {
        a.server_epoch.clone()
    })?;
    Ok(answer.map(|a| !a.known))
}

/// Every pass the captain has on PR `item` of `repo` at `head`.
///
/// # Errors
///
/// The captain gave no usable answer.
pub fn read(
    root: &Path,
    repo: &str,
    item: u64,
    head: &str,
) -> Result<Option<Vec<NoVerdictPass>>, CallError> {
    let Some((url, host_id)) = captain(root) else {
        return Ok(None);
    };
    let request = NoVerdictReadRequest {
        host_id,
        repo: repo.to_string(),
        item,
        head: head.to_string(),
    };
    let answer =
        call(&url, NO_VERDICT_READ_PATH, repo, item, &request, |a: &NoVerdictReadResponse| {
            a.server_epoch.clone()
        })?;
    Ok(answer.map(|a| a.passes))
}

/// Clear the in-window passes on PR `item` of `repo` at `head`; how many.
///
/// # Errors
///
/// The captain gave no usable answer; the passes may stand.
pub fn clear(root: &Path, repo: &str, item: u64, head: &str) -> Result<Option<u64>, CallError> {
    let Some((url, host_id)) = captain(root) else {
        return Ok(None);
    };
    let request = NoVerdictClearRequest {
        host_id,
        repo: repo.to_string(),
        item,
        head: head.to_string(),
    };
    let answer = call(
        &url,
        NO_VERDICT_CLEAR_PATH,
        repo,
        item,
        &request,
        |a: &NoVerdictClearResponse| a.server_epoch.clone(),
    )?;
    Ok(answer.map(|a| a.cleared))
}

/// One call and its span.
fn call<Req, Resp>(
    url: &str,
    endpoint: &'static str,
    repo: &str,
    item: u64,
    request: &Req,
    epoch: impl FnOnce(&Resp) -> String,
) -> Result<Option<Resp>, CallError>
where
    Req: Serialize + Clone + Send + Sync + 'static,
    Resp: DeserializeOwned + Send + 'static,
{
    let started = Instant::now();
    let answer = client::post_blocking::<Req, Resp>(url, endpoint, request);
    let mut facts = CallFacts {
        endpoint,
        latency: started.elapsed(),
        repo: Some(repo.to_string()),
        item: Some(item),
        step: Some(crate::step_role::StepRole::Judge.as_str().to_string()),
        ..CallFacts::default()
    };
    match &answer {
        Ok(a) => {
            facts.status = Some(200);
            facts.result = client::RESULT_OK;
            facts.server_epoch = Some(epoch(a));
        }
        Err(e) => {
            facts.status = e.status();
            facts.result = client::RESULT_ERROR;
            facts.reason = Some(e.token().to_string());
        }
    }
    client::record(&facts);
    match answer {
        Ok(a) => Ok(Some(a)),
        Err(CallError::Status(404)) => Ok(None),
        Err(e) => Err(e),
    }
}
