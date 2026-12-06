//! Fetching the pinned source over HTTPS. There is no offline fallback: an
//! unreachable pin is an error, and [`super::check`] turns it into exit 2.

use std::future::Future;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};

use super::Pin;
use crate::fleet_sync::checkout_ff::git;
use std::path::Path;

const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const FETCH_ATTEMPTS: u32 = 3;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const FETCH_BACKOFF: Duration = Duration::from_secs(1);

/// Fetch the file `pin` names, at exactly its commit. Transport errors and
/// 5xx answers are retried; a 404 is final — the pin names something that
/// does not exist.
pub fn fetch_pinned(pin: &Pin) -> Result<Vec<u8>> {
    verify_release_tag(pin, &format!("https://github.com/{}.git", pin.repo))?;
    block_on_thread(fetch_url(pin.raw_url(), FETCH_ATTEMPTS, FETCH_BACKOFF))?
}

/// Git advertises a lightweight tag directly and an annotated tag's target
/// under its peeled ref. Request both exact names in one read.
pub(super) fn verify_release_tag(pin: &Pin, remote: &str) -> Result<()> {
    let tag = format!("refs/tags/{}", pin.tag);
    git::ok_as("vendored_drift", Path::new("."), &["check-ref-format", &tag], FETCH_TIMEOUT)
        .map_err(|_| anyhow!("invalid release tag {}", pin.tag))?;
    let peeled = format!("{tag}^{{}}");
    let listing = git::ok_as(
        "vendored_drift",
        Path::new("."),
        &[
            "ls-remote",
            "--exit-code",
            "--tags",
            "--",
            remote,
            &tag,
            &peeled,
        ],
        FETCH_TIMEOUT,
    )
    .map_err(|_| anyhow!("pin unreachable: cannot resolve tag {} in {}", pin.tag, pin.repo))?;
    let mut refs = listing.lines().filter_map(|row| row.split_once('\t'));
    let (direct, _) = refs
        .clone()
        .find(|(_, name)| *name == tag)
        .ok_or_else(|| anyhow!("pin unreachable: missing tag {tag}"))?;
    let target = refs
        .find(|(_, name)| *name == peeled)
        .map_or(direct, |(sha, _)| sha);
    if target != pin.commit {
        bail!("tag {tag} resolves to {target}, expected {}", pin.commit);
    }
    Ok(())
}

/// GET `url`, up to `attempts` times, sleeping `backoff * attempt` between
/// them. Returns the body on a 2xx.
pub(crate) async fn fetch_url(url: String, attempts: u32, backoff: Duration) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(FETCH_CONNECT_TIMEOUT)
        .build()
        .map_err(|e| anyhow!("building the HTTP client: {e}"))?;
    let user_agent = format!("loom-daemon/{}", env!("CARGO_PKG_VERSION"));
    let mut last = String::from("no attempt made");
    for attempt in 1..=attempts {
        let sent = client
            .get(url.as_str())
            .header(reqwest::header::USER_AGENT, &user_agent)
            .send()
            .await;
        match sent {
            Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                bail!("pin unreachable: {url} answered 404 — no such commit or path");
            }
            Ok(response) => {
                let status = response.status();
                if response
                    .content_length()
                    .is_some_and(|len| len > MAX_SOURCE_BYTES as u64)
                {
                    bail!("{url} is larger than {MAX_SOURCE_BYTES} bytes; refusing it");
                }
                match response.bytes().await {
                    Ok(bytes) if status.is_success() => {
                        if bytes.len() > MAX_SOURCE_BYTES {
                            bail!("{url} is larger than {MAX_SOURCE_BYTES} bytes; refusing it");
                        }
                        return Ok(bytes.to_vec());
                    }
                    Ok(_) => last = format!("HTTP {status}"),
                    Err(e) => last = format!("HTTP {status}: {e}"),
                }
            }
            Err(e) => last = e.to_string(),
        }
        if attempt < attempts {
            tokio::time::sleep(backoff * attempt).await;
        }
    }
    bail!("pin unreachable after {attempts} attempt(s): {url}: {last}")
}

/// Drive `fut` on a scoped thread with its own current-thread runtime, so the
/// fetch works whether the caller is plain sync code or already inside a
/// tokio runtime (the CLI's `#[tokio::main]`).
pub(crate) fn block_on_thread<F>(fut: F) -> Result<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let joined = std::thread::scope(|scope| -> Result<Result<F::Output>> {
        let handle = std::thread::Builder::new()
            .name("vendored-drift-fetch".to_string())
            .spawn_scoped(scope, move || -> Result<F::Output> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| anyhow!("building a tokio runtime: {e}"))?;
                Ok(runtime.block_on(fut))
            })?;
        handle
            .join()
            .map_err(|_| anyhow!("the fetch thread panicked"))
    })?;
    joined
}
