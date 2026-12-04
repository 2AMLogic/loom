//! The SigNoz read client: reads from the telemetry store, through the
//! telemetry-reader (#10196 R6, #11357).
//!
//! This is transport only. It knows nothing about what a query selects or
//! what a row means: callers bring their own SQL, their bound parameters and
//! their own row parser. It moved here from `eta/fleet_signoz_refresh.rs` so
//! it survives the ETA subsystem's removal (#11098); nothing in this module
//! may depend on the `eta` module.

use crate::observability::request_headers::{entry_policy, RequestHeaders};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Why a query could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The backend did not answer (connection, timeout, bad endpoint).
    Unavailable(String),
    /// It answered with an error status.
    Refused(String),
}

/// The telemetry-reader (an authenticated query broker): `POST <base>/v1/query`
/// with the statement as the body and each bound value as a `param_<name>`
/// URL parameter.
///
/// It holds **no ClickHouse credential**: the reader runs the statement as
/// the caller's read-only store account, so no Loom component holds a
/// ClickHouse password (#11357, #11178). By default the caller is identified
/// by its network identity alone. When `headers_file` is set (#16173) the
/// reader's own front door credential (an Access service-token pair, a
/// Bearer token, an API-key header) is read from that owner-only file and
/// sent on the request; `X-ClickHouse-*` headers are refused. The base comes
/// from `--endpoint`, `TELEMETRY_READER_URL` or `telemetry.signoz.endpoint`
/// ([`EndpointConfig`]); no address is built in.
#[derive(Debug, Clone)]
pub struct TelemetryReader {
    /// The reader's base, a bare `http(s)://host[:port]`.
    pub endpoint: String,
    /// Per-request timeout.
    pub timeout: std::time::Duration,
    /// Owner-only `Name: value` headers file sent with each request; `None`
    /// sends no authentication header.
    pub headers_file: Option<PathBuf>,
}

/// The reader's one query route, joined onto [`TelemetryReader::endpoint`].
pub const QUERY_PATH: &str = "/v1/query";

impl TelemetryReader {
    /// The request URL: the base's [`QUERY_PATH`] plus every parameter in
    /// `params`, each bound as `param_<name>` (the only query keys the reader
    /// accepts).
    ///
    /// # Errors
    ///
    /// The endpoint is not a bare `http(s)://host[:port]` base (a path, a
    /// query, a fragment or userinfo in it is refused, and never echoed).
    pub fn url_with(&self, params: &[(String, String)]) -> Result<reqwest::Url, ReadError> {
        let bad = |why: &str| ReadError::Unavailable(format!("invalid reader endpoint: {why}"));
        let mut url = reqwest::Url::parse(self.endpoint.trim()).map_err(|e| bad(&e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(bad("not http(s)"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(bad("carries userinfo; the reader takes no credential"));
        }
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(bad(&format!(
                "pass the bare base http(s)://host[:port]; {QUERY_PATH} is added"
            )));
        }
        url.set_path(QUERY_PATH);
        {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in params {
                pairs.append_pair(&format!("param_{name}"), value);
            }
        }
        if params.is_empty() {
            url.set_query(None);
        }
        Ok(url)
    }

    /// Load and vet the configured headers file; `None` when none is set.
    ///
    /// Everything is checked before a request exists, in an order that keeps
    /// the file unopened for a bad endpoint or path: endpoint policy (https
    /// or loopback, no reserved placeholder host), path confinement (no `..`,
    /// outside every repository), owner, then the file's own mode and syntax
    /// ([`RequestHeaders::load`]). Any failure is `Unavailable`: a broken
    /// credential never degrades to an unauthenticated request. No message
    /// here carries text read from the file.
    fn load_headers(&self) -> Result<Option<RequestHeaders>, ReadError> {
        let Some(path) = &self.headers_file else {
            return Ok(None);
        };
        let refuse = |why: String| ReadError::Unavailable(format!("headers file refused: {why}"));
        let endpoint = self.endpoint.trim();
        entry_policy(endpoint, Some(&path.to_string_lossy())).map_err(refuse)?;
        if let Some(host) =
            crate::observability::endpoint_policy::reserved_placeholder_host(endpoint)
        {
            return Err(refuse(format!("the reader endpoint is a placeholder host ({host})")));
        }
        crate::telemetry_join::ensure_external_path(path).map_err(|e| refuse(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(path).map_err(|e| {
                refuse(format!("could not read headers file {}: {e}", path.display()))
            })?;
            // SAFETY: geteuid only reads the caller's effective user id.
            if meta.uid() != unsafe { libc::geteuid() } {
                return Err(refuse(format!(
                    "headers file {} is not owned by the current user",
                    path.display()
                )));
            }
        }
        let headers = RequestHeaders::load(path).map_err(|e| refuse(e.to_string()))?;
        // The reader fronts a read-only broker; a ClickHouse credential here
        // would reopen the direct-store path #11357 closed.
        if let Some(name) = headers
            .names()
            .find(|name| name.starts_with("x-clickhouse-"))
        {
            return Err(refuse(format!(
                "it carries {name}; Loom holds no ClickHouse credential (#11357)"
            )));
        }
        Ok(Some(headers))
    }

    /// `POST` `sql` with `params` bound; the response body.
    ///
    /// # Errors
    ///
    /// The reader is unreachable or answered with an error status, or the
    /// configured headers file was refused (nothing is sent in that case).
    pub fn post_with(&self, sql: &str, params: &[(String, String)]) -> Result<String, ReadError> {
        let url = self.url_with(params)?;
        let headers = self.load_headers()?;
        let timeout = self.timeout;
        let sql = sql.to_string();
        // A private current-thread runtime on its own thread: callers are
        // synchronous (a CLI, or a daemon task's `spawn_blocking`), and this
        // must not depend on — or block — whichever runtime they are in.
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| ReadError::Unavailable(format!("runtime: {e}")))?;
                    runtime.block_on(async move {
                        // No redirects: a redirect could carry the statement
                        // somewhere other than the configured reader.
                        let client = reqwest::Client::builder()
                            .timeout(timeout)
                            .redirect(reqwest::redirect::Policy::none())
                            .build()
                            .map_err(|e| ReadError::Unavailable(format!("client: {e}")))?;
                        let request = client
                            .post(url)
                            .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                            .body(sql);
                        let request = match &headers {
                            Some(headers) => headers.apply(request, None),
                            None => request,
                        };
                        let response = request.send().await.map_err(|e| {
                            ReadError::Unavailable(format!("request failed: {}", e.without_url()))
                        })?;
                        let status = response.status();
                        let body = response.text().await.map_err(|e| {
                            ReadError::Unavailable(format!("body: {}", e.without_url()))
                        })?;
                        if !status.is_success() {
                            let head: String = body.chars().take(200).collect();
                            return Err(ReadError::Refused(format!("HTTP {status}: {head}")));
                        }
                        Ok(body)
                    })
                })
                .join()
                .unwrap_or_else(|_| Err(ReadError::Unavailable("reader thread panicked".into())))
        })
    }
}

/// Where the telemetry-reader is: `TELEMETRY_READER_URL`, else
/// `telemetry.signoz.endpoint` (a `--endpoint` flag overrides both); and the
/// optional owner-only headers file carrying its front-door credential:
/// `TELEMETRY_READER_HEADERS_FILE`, else `telemetry.signoz.headersFile`.
///
/// There is no ClickHouse credential to configure. Every other key under
/// `telemetry.signoz` (the old ClickHouse user and password-file settings)
/// and the retired `autonomous.eta.fleetRefresh.signoz` block are not read;
/// `ignored` names any that are still set, so the caller can say so once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointConfig {
    /// The reader's base, `http(s)://host[:port]`.
    pub endpoint: Option<String>,
    /// The headers file, named (never its contents) so a caller can pass it
    /// to [`TelemetryReader::headers_file`].
    pub headers_file: Option<PathBuf>,
    /// The endpoint paired with the selected headers file before URL overrides.
    headers_endpoint: Option<String>,
    /// Retired keys still present in the configuration (dotted paths).
    pub ignored: Vec<String>,
}

/// The configuration key.
pub const ENDPOINT_CONFIG_KEY: &str = "telemetry.signoz";
/// The environment variable naming the reader's base (the reader clients'
/// convention); it wins over the configuration.
pub const ENDPOINT_ENV: &str = "TELEMETRY_READER_URL";
/// The environment variable naming the reader's owner-only headers file; it
/// wins over the configuration.
pub const HEADERS_FILE_ENV: &str = "TELEMETRY_READER_HEADERS_FILE";
/// The retired ETA-era block, no longer read.
const RETIRED_CONFIG_KEY: &str = "autonomous.eta.fleetRefresh.signoz";

impl EndpointConfig {
    /// Resolve from an effective config document and the value of
    /// [`ENDPOINT_ENV`] (`None` or blank: unset). Reads no headers-file
    /// environment value; see [`Self::resolve_with_headers`].
    #[must_use]
    pub fn resolve(config: &Value, env: Option<&str>) -> Self {
        Self::resolve_with_headers(config, env, None)
    }

    /// Resolve from an effective config document, the value of
    /// [`ENDPOINT_ENV`] and the value of [`HEADERS_FILE_ENV`] (`None` or
    /// blank: unset).
    #[must_use]
    pub fn resolve_with_headers(
        config: &Value,
        endpoint_env: Option<&str>,
        headers_env: Option<&str>,
    ) -> Self {
        let block = |path: &str| {
            path.split('.')
                .try_fold(config, |node, key| node.get(key))
                .cloned()
        };
        let neutral = block(ENDPOINT_CONFIG_KEY);
        let configured = neutral
            .as_ref()
            .and_then(|b| b.get("endpoint"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let endpoint = endpoint_env
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(configured);
        let headers_env = headers_env.map(str::trim).filter(|s| !s.is_empty());
        let headers_configured = neutral
            .as_ref()
            .and_then(|b| b.get("headersFile"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // A URL from the environment can select a new reader, but only a
        // headers file selected there can be paired with that override.
        let headers_endpoint = if headers_env.is_some() {
            endpoint
        } else {
            configured
        };
        let mut ignored = Vec::new();
        if let Some(Value::Object(block)) = &neutral {
            ignored.extend(
                block
                    .keys()
                    .filter(|key| !matches!(key.as_str(), "endpoint" | "headersFile"))
                    .map(|key| format!("{ENDPOINT_CONFIG_KEY}.{key}")),
            );
        }
        if block(RETIRED_CONFIG_KEY).is_some() {
            ignored.push(RETIRED_CONFIG_KEY.to_string());
        }
        EndpointConfig {
            endpoint: endpoint.map(String::from),
            headers_file: headers_env.or(headers_configured).map(PathBuf::from),
            headers_endpoint: headers_endpoint.map(String::from),
            ignored,
        }
    }

    /// Resolve from `repo_root`'s effective Loom configuration and the
    /// process environment.
    #[must_use]
    pub fn read(repo_root: &Path) -> Self {
        Self::resolve_with_headers(
            &crate::config_resolver::resolve_effective_config(repo_root),
            std::env::var(ENDPOINT_ENV).ok().as_deref(),
            std::env::var(HEADERS_FILE_ENV).ok().as_deref(),
        )
    }
}

#[cfg(test)]
#[path = "signoz_read_tests.rs"]
mod tests;

/// Whether two reader URLs share one origin (scheme, host, port). An
/// unparseable or opaque URL never matches.
#[must_use]
pub fn same_origin(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a.trim()), reqwest::Url::parse(b.trim())) {
        (Ok(a), Ok(b)) => a.origin().is_tuple() && a.origin() == b.origin(),
        _ => false,
    }
}

/// The configured headers file a command may send to its reader, given an
/// optional `--reader-url` override.
///
/// A config-file credential belongs to the config-file endpoint. An
/// environment-supplied credential belongs to the endpoint selected by the
/// environment and configuration. Compare that origin with the final reader.
///
/// # Errors
///
/// The selected reader has no matching origin for the inherited headers file.
pub fn bound_headers_file(
    flag_url: Option<&str>,
    configured: &EndpointConfig,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(headers) = &configured.headers_file else {
        return Ok(None);
    };
    let endpoint = flag_url.or(configured.endpoint.as_deref()).ok_or_else(|| {
        anyhow::anyhow!("no telemetry-reader: set --reader-url, TELEMETRY_READER_URL or telemetry.signoz.endpoint")
    })?;
    anyhow::ensure!(
        configured
            .headers_endpoint
            .as_deref()
            .is_some_and(|bound| same_origin(endpoint, bound)),
        "the selected reader has a different origin or the headers file has no bound endpoint"
    );
    Ok(Some(headers.clone()))
}
