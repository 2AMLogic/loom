//! `loom-daemon telemetry-query` — a read-only SQL query through the
//! telemetry-reader (Issue #16173).
//!
//! The general sibling of `telemetry-join` and `telemetry-hold-transitions`,
//! which each hard-code one statement. It lets an agent run a post-deploy
//! check against the telemetry store without a raw `curl`, which would put
//! the reader's credential on argv or in a transcript: the credential is an
//! owner-only headers file read in-process by [`crate::signoz_read`], never
//! an argument. Values are bound as `param_<name>` URL parameters, never
//! interpolated into the statement.
//!
//! The response body is printed verbatim on a `2xx`; every other outcome
//! exits non-zero with a reason that carries no header value.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::signoz_read::{EndpointConfig, ReadError, TelemetryReader};

#[derive(clap::Args)]
pub(crate) struct QueryArgs {
    /// The SQL statement; `-` reads it from stdin. Bind values with
    /// `{name:Type}` placeholders and `--param`.
    #[arg(
        long,
        value_name = "SQL",
        conflicts_with = "sql_file",
        required_unless_present = "sql_file"
    )]
    sql: Option<String>,

    /// Read the SQL statement from this file.
    #[arg(long, value_name = "PATH")]
    sql_file: Option<PathBuf>,

    /// Bind `NAME=VALUE` as the `param_NAME` URL parameter (repeatable;
    /// split on the first `=`).
    #[arg(long = "param", value_name = "NAME=VALUE")]
    params: Vec<String>,

    /// The telemetry-reader's base URL (`http(s)://host[:port]`). Defaults
    /// to `TELEMETRY_READER_URL`, then `telemetry.signoz.endpoint`.
    #[arg(long, value_name = "URL")]
    reader_url: Option<String>,

    /// Owner-only `Name: value` headers file with the reader's credential,
    /// outside every repository. Defaults to `TELEMETRY_READER_HEADERS_FILE`,
    /// then `telemetry.signoz.headersFile`; none configured sends no
    /// authentication header.
    #[arg(long, value_name = "PATH")]
    headers_file: Option<PathBuf>,

    /// Per-request timeout in seconds.
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    timeout: u64,
}

/// Split each `NAME=VALUE` on its first `=`.
fn parse_params(raw: &[String]) -> Result<Vec<(String, String)>> {
    raw.iter()
        .map(|item| {
            let (name, value) = item
                .split_once('=')
                .with_context(|| "--param expects NAME=VALUE (no `=` found)")?;
            if name.is_empty() {
                bail!("--param expects a non-empty NAME before `=`");
            }
            Ok((name.to_string(), value.to_string()))
        })
        .collect()
}

impl QueryArgs {
    /// The statement: `--sql` (`-` is stdin) or `--sql-file`; blank is refused.
    fn load_sql(&self, stdin: &mut dyn Read) -> Result<String> {
        let sql = match (&self.sql, &self.sql_file) {
            (Some(sql), None) if sql == "-" => {
                let mut text = String::new();
                stdin
                    .read_to_string(&mut text)
                    .context("could not read the SQL statement from stdin")?;
                text
            }
            (Some(sql), None) => sql.clone(),
            (None, Some(path)) => std::fs::read_to_string(path)
                .with_context(|| format!("could not read --sql-file {}", path.display()))?,
            _ => bail!("pass exactly one of --sql or --sql-file"),
        };
        if sql.trim().is_empty() {
            bail!("the SQL statement is empty");
        }
        Ok(sql)
    }

    /// Resolve the reader transport: a flag wins over `configured` (the
    /// environment, then configuration).
    ///
    /// A configured headers file is bound to the configured endpoint's
    /// origin. A `--reader-url` naming a different origin (or one with no
    /// configured endpoint to bind to) refuses to inherit it, so the
    /// credential never follows a changed destination; an explicit
    /// `--headers-file` is the caller's own choice of pairing.
    fn reader(&self, configured: EndpointConfig) -> Result<TelemetryReader> {
        let flag_url = self
            .reader_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let inherited = if self.headers_file.is_some() {
            configured.headers_file.clone()
        } else {
            crate::signoz_read::bound_headers_file(flag_url.as_deref(), &configured)?
        };
        let endpoint = flag_url.or(configured.endpoint).ok_or_else(|| {
            anyhow::anyhow!(
                "no telemetry-reader: pass --reader-url, set TELEMETRY_READER_URL, or set \
                 telemetry.signoz.endpoint"
            )
        })?;
        Ok(TelemetryReader {
            endpoint,
            timeout: Duration::from_secs(self.timeout),
            headers_file: self.headers_file.clone().or(inherited),
        })
    }

    /// Run the query and return the reader's response body.
    fn execute(&self, stdin: &mut dyn Read, configured: EndpointConfig) -> Result<String> {
        let sql = self.load_sql(stdin)?;
        let params = parse_params(&self.params)?;
        let reader = self.reader(configured)?;
        reader.post_with(&sql, &params).map_err(|e| match e {
            ReadError::Unavailable(why) => anyhow::anyhow!("telemetry-reader unavailable: {why}"),
            ReadError::Refused(why) => anyhow::anyhow!("telemetry-reader refused the query: {why}"),
        })
    }

    /// Run the query and print the body verbatim.
    ///
    /// # Errors
    ///
    /// A missing or blank statement, a bad `--param`, no resolvable reader, a
    /// refused headers file, or an unreachable or refusing reader.
    pub(crate) fn run(self) -> Result<()> {
        let configured = EndpointConfig::read(Path::new("."));
        let body = self.execute(&mut std::io::stdin(), configured)?;
        print!("{body}");
        Ok(())
    }
}

#[cfg(test)]
#[path = "telemetry_query_tests.rs"]
mod tests;
