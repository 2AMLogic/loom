//! Opt-in real Collector contract: cargo test -p loom-daemon --test collector_fanout -- --ignored --nocapture
//! Needs Docker, curl and the pinned image. Owns uniquely named containers/network.
#[path = "common/hub_image.rs"]
mod hub_image;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct TempDir(PathBuf);
impl TempDir {
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn unique_id() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}
fn tempdir() -> TempDir {
    let path = std::env::temp_dir().join(format!("loom-fanout-{}", unique_id()));
    fs::create_dir(&path).unwrap();
    TempDir(path)
}

const IMAGE: &str = "otel/opentelemetry-collector-contrib:0.161.0@sha256:fd328de2552466ad78385e1b1289c3f2402b1c45f265b252aab1955b42845ac1";
const CONFIG: &str = include_str!("../../defaults/observability/collector/config.yaml");

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("Docker required");
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct Trial {
    dir: TempDir,
    network: String,
    containers: Vec<String>,
}
impl Drop for Trial {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for name in &self.containers {
                if let Ok(out) = Command::new("docker")
                    .args(["logs", "--tail", "40", name])
                    .output()
                {
                    eprintln!(
                        "{name}: {}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            }
        }
        for name in &self.containers {
            let _ = Command::new("docker").args(["rm", "-f", name]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}
impl Trial {
    fn new() -> Self {
        let trial = Self {
            dir: tempdir(),
            network: format!("loom-fanout-{}", unique_id()),
            containers: vec![],
        };
        docker(&["network", "create", &trial.network]);
        for (name, value) in [
            ("loom_ingest_key", "fixture-loom-key"),
            ("clickstack_ingest_key", "fixture-clickstack-key"),
        ] {
            fs::write(trial.dir.path().join(name), format!("{value}\n")).unwrap();
        }
        trial
    }
    fn start(&mut self, suffix: &str, config: &str, alias: &str) -> String {
        let name = format!("{}-{suffix}", self.network);
        let config_file = self.dir.path().join(format!("{suffix}.yaml"));
        fs::write(&config_file, config).unwrap();
        let data = self.dir.path().join(suffix);
        fs::create_dir_all(&data).unwrap();
        self.containers.push(name.clone());
        docker(&[
            "run",
            "-d",
            "--name",
            &name,
            "--network",
            &self.network,
            "--network-alias",
            alias,
            "--user",
            "0:0",
            "--memory",
            "256m",
            "--shm-size",
            "1m",
            "-p",
            "127.0.0.1::4318",
            "-p",
            "127.0.0.1::8888",
            "-v",
            &format!("{}:/etc/config.yaml:ro", config_file.display()),
            "-v",
            &format!("{}:/run/secrets:ro", self.dir.path().display()),
            "-v",
            &format!("{}:/var/lib/otelcol", data.display()),
            &hub_image::resolve(IMAGE),
            "--config=/etc/config.yaml",
        ]);
        name
    }
    fn endpoint(&self, name: &str, port: &str) -> String {
        format!("http://{}", docker(&["port", name, port]))
    }
    fn contents(&self, sink: &str) -> String {
        fs::read_to_string(self.dir.path().join(sink).join("data.json")).unwrap_or_default()
    }
    fn wait_for(&self, sink: &str, needle: &str) {
        for _ in 0..300 {
            if self.contents(sink).contains(needle) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        for container in &self.containers {
            eprintln!("{}", docker(&["logs", container]));
        }
        panic!("{sink} did not receive {needle}: {}", self.contents(sink));
    }
}

fn sink_config(auth: bool) -> String {
    let auth_extensions = if auth {
        "  bearertokenauth/backend:\n    scheme: \"\"\n    token: fixture-clickstack-key\n"
    } else {
        ""
    };
    let auth_receiver = if auth {
        "        auth:\n          authenticator: bearertokenauth/backend\n"
    } else {
        ""
    };
    format!("extensions:\n  health_check: {{}}\n{auth_extensions}receivers:\n  otlp:\n    protocols:\n      http:\n        endpoint: 0.0.0.0:4318\n{auth_receiver}exporters:\n  file:\n    path: /var/lib/otelcol/data.json\n    flush_interval: 100ms\nservice:\n  extensions: [{}]\n  pipelines:\n    logs:\n      receivers: [otlp]\n      exporters: [file]\n    metrics:\n      receivers: [otlp]\n      exporters: [file]\n    traces:\n      receivers: [otlp]\n      exporters: [file]\n", if auth { "health_check, bearertokenauth/backend" } else { "health_check" })
}

fn fixture(signal: &str, id: &str) -> String {
    // All call sites supply fixed ASCII IDs or repeated 'x', never user strings.
    assert!(id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
    let resource = r#"{"attributes":[{"key":"service.name","value":{"stringValue":"loom-daemon"}},{"key":"host.id","value":{"stringValue":"fixture-host"}},{"key":"secret","value":{"stringValue":"MUST-NOT-EXPORT"}}]}"#;
    let attrs = format!(
        r#"[{{"key":"loom.sweep_id","value":{{"stringValue":"{id}"}}}},{{"key":"loom.repo.visibility","value":{{"stringValue":"private"}}}},{{"key":"authorization","value":{{"stringValue":"MUST-NOT-EXPORT"}}}},{{"key":"loom.detail","value":{{"stringValue":"MUST-NOT-EXPORT"}}}}]"#
    );
    let identity = r#""traceId":"00112233445566778899aabbccddeeff","spanId":"0011223344556677""#;
    let (resource_key, scope_key, records_key, record) = match signal {
        "logs" => (
            "resourceLogs",
            "scopeLogs",
            "logRecords",
            format!(
                r#"{{"timeUnixNano":"1790000000000000000","body":{{"stringValue":"{id}"}},{identity},"attributes":{attrs}}}"#
            ),
        ),
        "traces" => (
            "resourceSpans",
            "scopeSpans",
            "spans",
            format!(
                r#"{{{identity},"name":"{id}","startTimeUnixNano":"1790000000000000000","endTimeUnixNano":"1790000001000000000","attributes":{attrs}}}"#
            ),
        ),
        "metrics" => (
            "resourceMetrics",
            "scopeMetrics",
            "metrics",
            format!(
                r#"{{"name":"{id}","gauge":{{"dataPoints":[{{"timeUnixNano":"1790000000000000000","asDouble":42.5,"attributes":{attrs}}}]}}}}"#
            ),
        ),
        _ => panic!("unknown signal"),
    };
    format!(
        r#"{{"{resource_key}":[{{"resource":{resource},"{scope_key}":[{{"{records_key}":[{record}]}}]}}]}}"#
    )
}
/// One `(scrub class, sentinel secret)` pair for the #8825 redaction
/// contract. Every value is a synthetic fixture string — never a real
/// credential — shaped to match exactly one class in the gateway's
/// `transform/ci_log_redaction` stage.
///
/// The AWS access-key sentinel is **assembled** rather than written out:
/// GitHub's own push protection matches `AKIA[0-9A-Z]{16}` on the literal and
/// refuses the push even for an obviously synthetic fixture (verified
/// 2026-09-25 — the first push of this file was rejected). It still *is* that
/// shape at runtime, which is what the gateway is being tested against.
const SCRUB_SENTINELS: &[(&str, &str)] = &[
    ("authorization", "Authorization: token LOOMFIXTUREauthheadervalue"),
    ("bearer-token", "Bearer LOOMFIXTUREbearertoken0123456789"),
    ("github-token", "ghp_LOOMFIXTUREAAAAAAAAAAAAAAAAAAAAAAAA"),
    ("github-token", "github_pat_LOOMFIXTURE0000000000AAAAAAAAAA"),
    ("anthropic-key", "sk-ant-api03-LOOMFIXTUREAAAAAAAAAAAA"),
    ("api-key", "api_key=sk-LOOMFIXTUREAAAAAAAAAAAAAAAA"),
    ("aws-access-key-id", concat!("AKI", "A", "LOOMFIXTUREAAAAA")),
    (
        "aws-secret-access-key",
        "aws_secret_access_key=LOOMFIXTUREaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ),
    ("credential", "password=LOOMFIXTUREpassword"),
];

/// A build-log line the scrubber must leave byte-identical: it mentions
/// tokens and secrets in prose, which is not the same thing as carrying one.
const CLEAN_LOG_LINE: &str =
    "2026-09-25T09:00:00.0000000Z ##[group]Run cargo test --workspace -- --nocapture";

/// A `ci.job.log` OTLP logs payload whose body is `text`. The
/// `loom.ci.chunk_index` attribute is the predicate the gateway's scrub stage
/// is scoped by, so it is what makes this batch a job-log batch at all.
fn ci_log_fixture(text: &str) -> String {
    let body = serde_json_escape(text);
    let resource = r#"{"attributes":[{"key":"service.name","value":{"stringValue":"loom-daemon"}},{"key":"host.id","value":{"stringValue":"fixture-host"}}]}"#;
    let attrs = r#"[{"key":"loom.repo","value":{"stringValue":"fixture-org/alpha"}},{"key":"loom.repo.visibility","value":{"stringValue":"private"}},{"key":"loom.ci.run_id","value":{"intValue":"1001"}},{"key":"loom.ci.job_id","value":{"intValue":"10011"}},{"key":"loom.ci.job","value":{"stringValue":"build"}},{"key":"loom.ci.chunk_index","value":{"intValue":"0"}},{"key":"loom.ci.chunk_count","value":{"intValue":"1"}},{"key":"loom.ci.log_bytes_total","value":{"intValue":"4096"}},{"key":"loom.ci.truncated","value":{"boolValue":false}},{"key":"loom.ci.unlisted","value":{"stringValue":"MUST-NOT-EXPORT"}}]"#;
    format!(
        r#"{{"resourceLogs":[{{"resource":{resource},"scopeLogs":[{{"logRecords":[{{"timeUnixNano":"1790000000000000000","eventName":"ci.job.log","body":{{"stringValue":"{body}"}},"attributes":{attrs}}}]}}]}}]}}"#
    )
}

/// Minimal JSON string escaping for the fixture bodies (ASCII, newlines).
fn serde_json_escape(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '"' => "\\\"".to_string(),
            '\\' => "\\\\".to_string(),
            '\n' => "\\n".to_string(),
            '\r' => "\\r".to_string(),
            c => c.to_string(),
        })
        .collect()
}

/// Synthetic (input, exported body) pairs shared by the producer and gateway.
const SESSION_OUTPUT_URL_FIXTURE: &[(&str, &str)] = &[
    (
        "x postgres://u:pw123456@localhost:5432/db y",
        "x postgres://u:[REDACTED:url-userinfo]@localhost:5432/db y",
    ),
    (
        "x postgres://u:pw123456@localhost/db y",
        "x postgres://u:[REDACTED:url-userinfo]@localhost/db y",
    ),
    (
        "x postgres://u:pw123456@db.example.com:5432/db y",
        "x postgres://u:[REDACTED:url-userinfo]@db.example.com:5432/db y",
    ),
    (
        "x postgres://u:pw123456@db.example.com/db y",
        "x postgres://u:[REDACTED:url-userinfo]@db.example.com/db y",
    ),
    // #17544: the password holds a literal `@`. It is replaced in full and
    // the host after the LAST `@` survives. Stopping at the first one left
    // `KE` behind, or let `email` take `KE@db.example.com` for an address.
    (
        "x postgres://u:FA@KE@localhost:5432/db y",
        "x postgres://u:[REDACTED:url-userinfo]@localhost:5432/db y",
    ),
    (
        "x postgres://u:FA@KE@localhost/db y",
        "x postgres://u:[REDACTED:url-userinfo]@localhost/db y",
    ),
    (
        "x postgres://u:FA@KE@db.example.com:5432/db y",
        "x postgres://u:[REDACTED:url-userinfo]@db.example.com:5432/db y",
    ),
    (
        "x postgres://u:FA@KE@db.example.com/db y",
        "x postgres://u:[REDACTED:url-userinfo]@db.example.com/db y",
    ),
    // A pathless URL in single quotes beside another quoted value holding
    // an `@`. The search for the last `@` stops at the closing quote, so the
    // host and port stay and the neighbour is not taken for the destination.
    (
        "['redis://u:FAKE@localhost:6379','@nightly']",
        "['redis://u:[REDACTED:url-userinfo]@localhost:6379','@nightly']",
    ),
    (
        "['redis://u:FA@KE@localhost:6379','@nightly']",
        "['redis://u:[REDACTED:url-userinfo]@localhost:6379','@nightly']",
    ),
    // The same bound whatever the delimiter: backtick quotes, a quoted
    // neighbour whose `@` does not lead it, no quotes at all before `,@`,
    // an apostrophe in the username, and a v1 token marker for a username
    // with no opening quote.
    (
        "`postgres://u:FA@KE@localhost:6379`,`@nightly`",
        "`postgres://u:[REDACTED:url-userinfo]@localhost:6379`,`@nightly`",
    ),
    (
        "'redis://u:FAKE@localhost:6379','ops@nightly'",
        "'redis://u:[REDACTED:url-userinfo]@localhost:6379','ops@nightly'",
    ),
    (
        "redis://u:FAKE@localhost:6379,@nightly",
        "redis://u:[REDACTED:url-userinfo]@localhost:6379,@nightly",
    ),
    (
        "['postgres://o'u:pw123456@localhost','@tag']",
        "['postgres://o'u:[REDACTED:url-userinfo]@localhost','@tag']",
    ),
    (
        "https://[REDACTED:github-token]:pw123456@localhost','@nightly'",
        "https://[REDACTED:github-token]:[REDACTED:url-userinfo]@localhost','@nightly'",
    ),
    // A password holding an `@` and then a delimiter is replaced in full:
    // ending it at the comma would export `KE,pw123456`.
    (
        "x postgres://u:FA@KE,pw123456@localhost:5432/db y",
        "x postgres://u:[REDACTED:url-userinfo]@localhost:5432/db y",
    ),
    (
        "mail someone@example.com or read postgres://localhost:5432/db",
        "mail [REDACTED:email] or read postgres://localhost:5432/db",
    ),
    (
        "before password=postgres://u:pw123456@localhost/private-link after",
        "before [REDACTED:credential] after",
    ),
    (
        "before password=\"postgres://o'neil:pw123456@[::1]/private-link?a=1&b=2\" after",
        "before [REDACTED:credential]\" after",
    ),
    (
        "password='postgres://u:pw123456@localhost/private-link',mode='read'",
        "[REDACTED:credential]',mode='read'",
    ),
    (
        "postgres://o'n(e)il:p'ass(word):123@localhost/db",
        "postgres://o'n(e)il:[REDACTED:url-userinfo]@localhost/db",
    ),
    // A v1 producer has already scrubbed a token in the username. The
    // gateway must preserve that marker and redact the adjacent password.
    (
        "https://[REDACTED:github-token]:pw123456@localhost/private",
        "https://[REDACTED:github-token]:[REDACTED:url-userinfo]@localhost/private",
    ),
    (
        "https://example.org?filter=tag:release@local",
        "https://example.org?filter=tag:release@local",
    ),
    ("https://example.org#tag:release@local", "https://example.org#tag:release@local"),
];

/// A `session.output` OTLP logs batch with one record per `body`. The
/// `loom.session.output.event_id` attribute is the predicate the gateway's
/// `transform/session_output_redaction` stage is scoped by, so it is what
/// makes this batch a session.output batch at all.
fn session_output_batch(bodies: &[&str]) -> String {
    let resource = r#"{"attributes":[{"key":"service.name","value":{"stringValue":"loom-daemon"}},{"key":"host.id","value":{"stringValue":"fixture-host"}}]}"#;
    let records: Vec<String> = bodies
        .iter()
        .enumerate()
        .map(|(index, body)| {
            let attrs = format!(
                r#"[{{"key":"loom.session.output.event_id","value":{{"stringValue":"fixture-{index}"}}}}]"#
            );
            let body = serde_json_escape(body);
            format!(
                r#"{{"timeUnixNano":"1790000000000000000","eventName":"session.output","body":{{"stringValue":"{body}"}},"attributes":{attrs}}}"#
            )
        })
        .collect();
    format!(
        r#"{{"resourceLogs":[{{"resource":{resource},"scopeLogs":[{{"logRecords":[{}]}}]}}]}}"#,
        records.join(",")
    )
}

struct Response {
    status: u16,
    body: String,
}
impl Response {
    fn success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}
fn http(url: &str, body: Option<&str>, key: &str) -> Response {
    let mut command = Command::new("curl");
    command.args([
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--write-out",
        "\\n%{http_code}",
        url,
    ]);
    if body.is_some() {
        command.args([
            "-H",
            "Content-Type: application/json",
            "-H",
            &format!("Authorization: Bearer {key}"),
            "--data-binary",
            "@-",
        ]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("curl required");
    if let Some(body) = body {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, status) = text.rsplit_once('\n').unwrap_or(("", "0"));
    Response {
        status: status.trim().parse().unwrap_or(0),
        body: body.to_owned(),
    }
}
fn send(endpoint: &str, signal: &str, id: &str, key: &str) -> Response {
    http(&format!("{endpoint}/v1/{signal}"), Some(&fixture(signal, id)), key)
}
fn ready(endpoint: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while std::time::Instant::now() < deadline {
        if http(&format!("{endpoint}/v1/logs"), None, "").status != 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("collector did not start at {endpoint}");
}

#[test]
#[ignore = "requires Docker; starts three isolated pinned Collector containers"]
fn three_signals_fan_out_auth_redact_and_survive_outage_restart() {
    if !hub_image::available(IMAGE) {
        return;
    }
    let mut trial = Trial::new();
    let a = trial.start("clickstack", &sink_config(true), "clickstack-collector");
    let b = trial.start("signoz", &sink_config(false), "signoz-otel-collector");
    // Same production config; smaller memory budget for this low-volume fixture.
    let config = CONFIG
        .replace("limit_mib: 384", "limit_mib: 160")
        .replace("spike_limit_mib: 96", "spike_limit_mib: 32");
    ready(&trial.endpoint(&a, "4318"));
    ready(&trial.endpoint(&b, "4318"));
    let gateway = trial.start("gateway", &config, "gateway");
    let mut endpoint = trial.endpoint(&gateway, "4318");
    ready(&endpoint);
    assert_eq!(send(&endpoint, "logs", "unauthorized-record", "wrong-key").status, 401);
    let rejected = send(&endpoint, "logs", "rejected", "reflected-secret-canary").body;
    assert!(!rejected.contains("reflected-secret-canary"));
    for signal in ["logs", "metrics", "traces"] {
        let id = format!("baseline-{signal}");
        assert!(send(&endpoint, signal, &id, "fixture-loom-key").success());
        trial.wait_for("clickstack", &id);
        trial.wait_for("signoz", &id);
    }
    for sink in ["clickstack", "signoz"] {
        let data = trial.contents(sink);
        assert!(!data.contains("MUST-NOT-EXPORT"));
        assert!(!data.contains("unauthorized-record"));
        assert!(!data.contains("fixture-loom-key"));
        assert!(data.contains("00112233445566778899aabbccddeeff"));
        assert!(data.contains("42.5"));
        assert!(data.contains("1790000000000000000"));
    }
    for (down, down_suffix, healthy_suffix) in
        [(&a, "clickstack", "signoz"), (&b, "signoz", "clickstack")]
    {
        docker(&["stop", "-t", "2", down]);
        for signal in ["logs", "metrics", "traces"] {
            let id = format!("outage-{down_suffix}-{signal}");
            assert!(send(&endpoint, signal, &id, "fixture-loom-key").success());
            trial.wait_for(healthy_suffix, &id);
        }
        // Abrupt termination exercises persistent queues, not graceful draining.
        docker(&["kill", &gateway]);
        docker(&["start", &gateway]);
        // Docker can reassign an ephemeral host port across stop/start.
        endpoint = trial.endpoint(&gateway, "4318");
        ready(&endpoint);
        docker(&["start", down]);
        for signal in ["logs", "metrics", "traces"] {
            trial.wait_for(down_suffix, &format!("outage-{down_suffix}-{signal}"));
        }
    }
    let metrics = http(&format!("{}/metrics", trial.endpoint(&gateway, "8888")), None, "").body;
    assert!(metrics.contains("otelcol_exporter_sent_spans"));
    assert!(metrics.contains("otlp_http/clickstack"));
    assert!(metrics.contains("otlp_http/signoz"));
}

fn positive_counter(text: &str, prefix: &str) -> bool {
    text.lines()
        .filter(|line| line.starts_with(prefix) && line.contains("otlp_http/clickstack"))
        .any(|line| {
            line.split_whitespace()
                .last()
                .and_then(|v| v.parse::<f64>().ok())
                .is_some_and(|v| v > 0.0)
        })
}

fn wait_counter(trial: &Trial, gateway: &str, prefix: &str) {
    let endpoint = format!("{}/metrics", trial.endpoint(gateway, "8888"));
    for _ in 0..300 {
        let text = http(&endpoint, None, "").body;
        if positive_counter(&text, prefix) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("missing positive collector counter {prefix}");
}

#[test]
#[ignore = "requires Docker; isolated queue/storage/credential fault injections"]
fn queue_retry_storage_and_credentials_fail_visibly() {
    if !hub_image::available(IMAGE) {
        return;
    }
    let mut trial = Trial::new();
    let config = CONFIG
        .replace("limit_mib: 384", "limit_mib: 160")
        .replace("spike_limit_mib: 96", "spike_limit_mib: 32")
        .replace("queue_size: 1000", "queue_size: 2")
        .replace("max_elapsed_time: 600s", "max_elapsed_time: 2s")
        .replace("max_interval: 10s", "max_interval: 1s");
    // No destinations exist: capacity is finite, then retry deadlines expire.
    let gateway = trial.start("faults", &config, "gateway");
    let endpoint = trial.endpoint(&gateway, "4318");
    ready(&endpoint);
    for n in 0..20 {
        let _ = send(&endpoint, "logs", &format!("overflow-{n}"), "fixture-loom-key");
    }
    wait_counter(&trial, &gateway, "otelcol_exporter_enqueue_failed_log_records");
    wait_counter(&trial, &gateway, "otelcol_exporter_send_failed_log_records");
    std::thread::sleep(Duration::from_secs(3));
    let retry_logs = Command::new("docker")
        .args(["logs", &gateway])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&retry_logs.stderr)
            .to_lowercase()
            .contains("dropping data"),
        "retry expiration must be reported as discarded data"
    );
    docker(&["stop", "-t", "2", &gateway]);

    // Permanent backend 401 must show a send failure, not remain silently healthy.
    let sink = trial.start("authsink", &sink_config(true), "clickstack-collector");
    ready(&trial.endpoint(&sink, "4318"));
    fs::write(trial.dir.path().join("clickstack_ingest_key"), "wrong-backend-key\n").unwrap();
    let auth_gateway = trial.start("authfault", &config, "auth-gateway");
    let endpoint = trial.endpoint(&auth_gateway, "4318");
    ready(&endpoint);
    assert!(send(&endpoint, "logs", "rejected-by-backend", "fixture-loom-key").success());
    wait_counter(&trial, &auth_gateway, "otelcol_exporter_send_failed_log_records");
    assert!(!trial.contents("authsink").contains("rejected-by-backend"));
    docker(&["stop", "-t", "2", &auth_gateway]);

    // A 1-MiB private tmpfs fills before the 1000-request limit. This exercises
    // actual persistent-store write errors without filling the host filesystem.
    let disk_config = CONFIG
        .replace("/var/lib/otelcol", "/dev/shm")
        .replace("limit_mib: 384", "limit_mib: 160")
        .replace("spike_limit_mib: 96", "spike_limit_mib: 32")
        .replace("http://clickstack-collector:4318", "http://missing-clickstack:4318");
    let disk_gateway = trial.start("diskfault", &disk_config, "disk-gateway");
    let endpoint = trial.endpoint(&disk_gateway, "4318");
    ready(&endpoint);
    let body = "x".repeat(65536);
    for _ in 0..50 {
        let _ = send(&endpoint, "logs", &body, "fixture-loom-key");
    }
    wait_counter(&trial, &disk_gateway, "otelcol_exporter_enqueue_failed_log_records");
    // Logs must never dump ingress/egress key values even while reporting faults.
    for name in &trial.containers {
        let out = Command::new("docker")
            .args(["logs", name])
            .output()
            .unwrap();
        let logs = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!logs.contains("fixture-loom-key"));
        assert!(!logs.contains("wrong-backend-key"));
    }
}

/// Issue #8825 acceptance criterion 2, the half that needs a real Collector:
/// a synthesized `ci.job.log` batch carrying one sentinel per scrub class
/// must arrive at **both** sinks with every sentinel replaced by its
/// `[REDACTED:<class>]` marker and **zero raw secret bytes** anywhere in the
/// exported output.
///
/// Both halves of that are asserted on purpose: absence alone would also pass
/// if the gateway simply dropped the record, which is a different (and also
/// wrong) outcome, so the marker must be present too. A clean build-log line
/// in the same batch must survive byte-identical — a scrubber that eats
/// ordinary log text is useless for the job this exists to do.
#[test]
#[ignore = "requires Docker; starts three isolated pinned Collector containers"]
fn ci_job_log_bodies_are_scrubbed_at_the_gateway_before_both_sinks() {
    if !hub_image::available(IMAGE) {
        return;
    }
    let mut trial = Trial::new();
    let a = trial.start("clickstack", &sink_config(true), "clickstack-collector");
    let b = trial.start("signoz", &sink_config(false), "signoz-otel-collector");
    let config = CONFIG
        .replace("limit_mib: 384", "limit_mib: 160")
        .replace("spike_limit_mib: 96", "spike_limit_mib: 32");
    ready(&trial.endpoint(&a, "4318"));
    ready(&trial.endpoint(&b, "4318"));
    let gateway = trial.start("gateway", &config, "gateway");
    let endpoint = trial.endpoint(&gateway, "4318");
    ready(&endpoint);

    // One chunk body: a liveness marker, the clean line, then one line per
    // sentinel — exactly the shape a real job log has.
    let mut lines = vec![
        "ci-log-redaction-canary".to_string(),
        CLEAN_LOG_LINE.to_string(),
    ];
    for (class, sentinel) in SCRUB_SENTINELS {
        lines.push(format!("2026-09-25T09:00:01.0000000Z [{class}] {sentinel}"));
    }
    let body = lines.join("\n");
    let response =
        http(&format!("{endpoint}/v1/logs"), Some(&ci_log_fixture(&body)), "fixture-loom-key");
    assert!(response.success(), "gateway refused the ci.job.log batch: {}", response.body);

    for sink in ["clickstack", "signoz"] {
        trial.wait_for(sink, "ci-log-redaction-canary");
        let data = trial.contents(sink);
        for (class, sentinel) in SCRUB_SENTINELS {
            assert!(
                !data.contains(sentinel),
                "{sink}: raw {class} secret survived the gateway: {sentinel}"
            );
            assert!(
                data.contains(&format!("[REDACTED:{class}]")),
                "{sink}: no [REDACTED:{class}] marker — a dropped record is not a redacted one"
            );
        }
        // A clean build-log line is forwarded untouched.
        assert!(
            data.contains(CLEAN_LOG_LINE),
            "{sink}: a clean build-log line was mangled by the scrubber"
        );
        // No regression in the general allowlist: an attribute outside the
        // reviewed `loom.ci.*` set is still stripped, on this kind too.
        assert!(!data.contains("MUST-NOT-EXPORT"));
        assert!(!data.contains("loom.ci.unlisted"));
        // The identity attributes a reconstruction query needs did survive.
        assert!(data.contains("loom.ci.chunk_index"));
        assert!(data.contains("loom.ci.job_id"));
    }
}

/// Issue #8825, no Docker: the scrub-class list in the collector config and
/// `CI_LOG_SCRUB_CLASSES` in the daemon must name the same set, in the same
/// order, and every statement must be scoped to `ci.job.log` alone.
///
/// This is the "fail closed on an unlisted pattern" half of the design made
/// mechanical: a new secret family cannot be added to one side only, and a
/// statement cannot quietly lose its scope guard and start rewriting another
/// kind's body.
#[test]
fn gateway_scrubs_exactly_the_declared_ci_log_classes() {
    use loom_daemon::telemetry::ci::{CI_LOG_CHUNK_MARKER_KEY, CI_LOG_SCRUB_CLASSES};

    let all_statements: Vec<&str> = CONFIG
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("replace_pattern(body,"))
        .collect();
    assert!(
        all_statements.len() >= CI_LOG_SCRUB_CLASSES.len(),
        "the collector has fewer body-rewriting statements than declared scrub classes"
    );
    let guard = format!("attributes[\"{CI_LOG_CHUNK_MARKER_KEY}\"] != nil and IsString(body)");
    // #9764 added `session.output`, a second kind whose body is foreign text
    // and which therefore has its own scrub stage with its own class list. The
    // "cannot quietly lose its scope guard" protection below is what actually
    // matters, so it is generalised rather than dropped: every body rewrite
    // must be scoped to exactly one KNOWN kind, and an unguarded statement —
    // which would rewrite every kind's body — still fails.
    const SESSION_OUTPUT_GUARD: &str =
        r#"attributes["loom.session.output.event_id"] != nil and IsString(body)"#;
    const STEP_STDERR_GUARD: &str =
        r#"attributes["loom.step.stderr.redaction"] != nil and IsString(body)"#;
    let mut statements: Vec<&str> = Vec::new();
    for statement in &all_statements {
        let ci = statement.contains(&guard);
        let session_output = statement.contains(SESSION_OUTPUT_GUARD);
        let step_stderr = statement.contains(STEP_STDERR_GUARD);
        assert_eq!(
            [ci, session_output, step_stderr]
                .into_iter()
                .filter(|matched| *matched)
                .count(),
            1,
            "a body rewrite must be scoped to exactly one kind's records \
             (ci.job.log, session.output, or step.stderr), not zero and not multiple: {statement}"
        );
        if ci {
            statements.push(statement);
        }
    }
    assert!(
        !statements.is_empty(),
        "no statement carried the ci.job.log guard — the guard text changed, and an \
         empty scan would make the class comparison below vacuously pass"
    );
    // A class may need more than one pattern, so consecutive repeats
    // collapse; the class ORDER is load-bearing and compared exactly.
    let mut classes: Vec<String> = Vec::new();
    for statement in &statements {
        let start = statement
            .find("[REDACTED:")
            .expect("every body rewrite replaces with a [REDACTED:<class>] marker");
        let end = statement[start..].find(']').expect("a closed marker") + start;
        let class = statement[start + "[REDACTED:".len()..end].to_string();
        if classes.last() != Some(&class) {
            classes.push(class);
        }
    }
    assert_eq!(
        classes,
        CI_LOG_SCRUB_CLASSES
            .iter()
            .map(|c| (*c).to_string())
            .collect::<Vec<String>>(),
        "the collector's scrub classes and CI_LOG_SCRUB_CLASSES disagree"
    );

    // The stage must run, and must run before the shared allowlist: a secret
    // has to be gone before any later stage can copy or export its body.
    let pipeline = CONFIG
        .lines()
        .find(|line| {
            line.trim()
                .starts_with("processors: [memory_limiter, transform/")
        })
        .expect("logs pipeline processors line");
    let scrub = pipeline
        .find("transform/ci_log_redaction")
        .expect("transform/ci_log_redaction must be in the logs pipeline");
    let privacy = pipeline
        .find("transform/privacy")
        .expect("transform/privacy must be in the logs pipeline");
    assert!(scrub < privacy, "the scrub stage must precede transform/privacy: {pipeline}");

    // The exception is named where a reviewer reading the allowlist will see
    // it, not only in a commit message.
    assert!(
        CONFIG.contains("`ci.job.log` (#8825) carries a GitHub Actions job"),
        "config.yaml must state the ci.job.log body exception beside the allowlist"
    );
}

/// Issue #9764, no Docker: the `session.output` analog of
/// `gateway_scrubs_exactly_the_declared_ci_log_classes` above. The producer's
/// `redact::classes()` (`telemetry::kinds::session_output::redact`) and the
/// gateway's `transform/session_output_redaction` stage must each scrub the
/// same classes, in the same order — this is the parity check the #9844
/// review flagged as missing: a class added to one side only would
/// previously go undetected (e.g. `private-key`, present in the producer's
/// 11 classes but absent from the gateway's statements).
#[test]
fn gateway_scrubs_exactly_the_declared_session_output_classes() {
    use loom_daemon::telemetry::kinds::session_output::redact::SESSION_OUTPUT_SCRUB_CLASSES;

    let all_statements: Vec<&str> = CONFIG
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("replace_pattern(body,"))
        .collect();
    assert!(
        all_statements.len() >= SESSION_OUTPUT_SCRUB_CLASSES.len(),
        "the collector has fewer body-rewriting statements than declared session.output scrub classes"
    );
    // The collector expands every `${NAME}` in a config value as an
    // environment variable before OTTL sees the string, so a capture-group
    // reference in a replacement has to arrive as `$${N}`. Unescaped, the
    // gateway refuses to load this file at all — found against the pinned
    // 0.161.0 while adding `url-userinfo` (#17521), and a Docker-only test
    // would not say so until the daily run.
    for statement in &all_statements {
        assert!(
            !statement.replace("$$", "").contains("${"),
            "a bare ${{NAME}} in the collector config is an environment-variable reference, \
             not a capture group; write it as $${{N}}: {statement}"
        );
    }
    const SESSION_OUTPUT_GUARD: &str =
        r#"attributes["loom.session.output.event_id"] != nil and IsString(body)"#;
    let statements: Vec<&str> = all_statements
        .iter()
        .copied()
        .filter(|statement| statement.contains(SESSION_OUTPUT_GUARD))
        .collect();
    assert!(
        !statements.is_empty(),
        "no statement carried the session.output guard — the guard text changed, and an \
         empty scan would make the class comparison below vacuously pass"
    );
    // A class may need more than one pattern, so consecutive repeats
    // collapse; the class ORDER is load-bearing and compared exactly.
    let mut classes = Vec::new();
    for statement in &statements {
        // A pattern can also mention a marker from a previous producer.
        let (_, replacement) = statement
            .rsplit_once(r#"", ""#)
            .expect("replacement argument");
        let (_, marker) = replacement
            .split_once("[REDACTED:")
            .expect("replacement marker");
        let (class, _) = marker.split_once(']').expect("a closed marker");
        classes.push(class);
    }
    classes.dedup();
    assert_eq!(
        classes, SESSION_OUTPUT_SCRUB_CLASSES,
        "the collector's session.output scrub classes and SESSION_OUTPUT_SCRUB_CLASSES disagree"
    );

    // The stage must run, and must run before the shared allowlist: a secret
    // has to be gone before any later stage can copy or export its body.
    let pipeline = CONFIG
        .lines()
        .find(|line| {
            line.trim()
                .starts_with("processors: [memory_limiter, transform/")
        })
        .expect("logs pipeline processors line");
    let scrub = pipeline
        .find("transform/session_output_redaction")
        .expect("transform/session_output_redaction must be in the logs pipeline");
    let privacy = pipeline
        .find("transform/privacy")
        .expect("transform/privacy must be in the logs pipeline");
    assert!(scrub < privacy, "the scrub stage must precede transform/privacy: {pipeline}");
}

/// Issue #16734, no Docker: `step.stderr` carries the bounded, producer-scrubbed
/// stderr tail of a failed step; `transform/step_stderr_redaction` re-applies
/// the full `SESSION_OUTPUT_SCRUB_CLASSES` set in exact order before `transform/privacy`.
#[test]
fn gateway_scrubs_exactly_the_declared_step_stderr_classes() {
    use loom_daemon::telemetry::kinds::session_output::redact::SESSION_OUTPUT_SCRUB_CLASSES;

    let all_statements: Vec<&str> = CONFIG
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("replace_pattern(body,"))
        .collect();
    const STEP_STDERR_GUARD: &str =
        r#"attributes["loom.step.stderr.redaction"] != nil and IsString(body)"#;
    let statements: Vec<&str> = all_statements
        .iter()
        .copied()
        .filter(|statement| statement.contains(STEP_STDERR_GUARD))
        .collect();
    assert!(!statements.is_empty());
    let mut classes: Vec<String> = Vec::new();
    for statement in &statements {
        // A pattern can also mention a marker (`url-userinfo`), so read the
        // class from the replacement argument, as the session.output test does.
        let (_, replacement) = statement
            .rsplit_once(r#"", ""#)
            .expect("replacement argument");
        let (_, marker) = replacement
            .split_once("[REDACTED:")
            .expect("every body rewrite replaces with a [REDACTED:<class>] marker");
        let (class, _) = marker.split_once(']').expect("a closed marker");
        let class = class.to_string();
        if classes.last() != Some(&class) {
            classes.push(class);
        }
    }
    assert_eq!(
        classes,
        SESSION_OUTPUT_SCRUB_CLASSES
            .iter()
            .map(|c| (*c).to_string())
            .collect::<Vec<String>>(),
        "the collector's step.stderr scrub classes and SESSION_OUTPUT_SCRUB_CLASSES disagree"
    );
    let pipeline = CONFIG
        .lines()
        .find(|line| {
            line.trim()
                .starts_with("processors: [memory_limiter, transform/")
        })
        .expect("logs pipeline processors line");
    let scrub = pipeline
        .find("transform/step_stderr_redaction")
        .expect("transform/step_stderr_redaction must be in the logs pipeline");
    let privacy = pipeline
        .find("transform/privacy")
        .expect("transform/privacy must be in the logs pipeline");
    assert!(scrub < privacy, "the scrub stage must precede transform/privacy: {pipeline}");
}

/// Issue #17521 and #17544, no Docker: the producer half of the URL-password
/// contract, on the same fixture the gateway test below sends. The producer
/// must turn each raw body into the expected one, and must leave an expected
/// body alone — that is what a body from this producer then looks like at the
/// gateway, which re-scrubs it.
#[test]
fn session_output_url_passwords_are_scrubbed_by_the_producer() {
    use loom_daemon::telemetry::kinds::session_output::redact;

    for (raw, expected) in SESSION_OUTPUT_URL_FIXTURE {
        assert_eq!(redact::scrub(raw), *expected, "producer: {raw}");
        assert_eq!(redact::scrub(expected), *expected, "producer re-scrubbed: {expected}");
    }
}

/// Issue #17521 and #17544, the half that needs a real Collector: a **raw**
/// synthetic `session.output` body — one no producer has scrubbed — must leave
/// the gateway's `transform/session_output_redaction` stage with the URL password
/// replaced by its `[REDACTED:url-userinfo]` marker and the scheme, host,
/// port, path and surrounding text intact, on a single-label host and on a
/// dotted one, with a password holding a literal `@` included. A body the
/// producer already scrubbed must arrive byte-identical
/// at **both** sinks: the gateway re-scrubs, it never rewrites a second time.
///
/// The parity test above compares class names and order only. This is what
/// checks the rewritten body itself, so a pattern that is listed, ordered and
/// never matches still fails here.
#[test]
#[ignore = "requires Docker; starts three isolated pinned Collector containers"]
fn session_output_url_passwords_are_scrubbed_at_the_gateway() {
    use loom_daemon::telemetry::kinds::session_output::redact;

    if !hub_image::available(IMAGE) {
        return;
    }
    let mut trial = Trial::new();
    let a = trial.start("clickstack", &sink_config(true), "clickstack-collector");
    let b = trial.start("signoz", &sink_config(false), "signoz-otel-collector");
    let config = CONFIG
        .replace("limit_mib: 384", "limit_mib: 160")
        .replace("spike_limit_mib: 96", "spike_limit_mib: 32");
    ready(&trial.endpoint(&a, "4318"));
    ready(&trial.endpoint(&b, "4318"));
    let gateway = trial.start("gateway", &config, "gateway");
    let endpoint = trial.endpoint(&gateway, "4318");
    ready(&endpoint);

    // One record per body: `raw-N` reaches the gateway exactly as written,
    // `producer-N` after the producer's own scrub. The prefix is what tells
    // the two apart in the sink, so a rewritten record cannot be mistaken for
    // a dropped one.
    let mut bodies = vec!["session-output-url-userinfo-canary".to_string()];
    for (index, (raw, _)) in SESSION_OUTPUT_URL_FIXTURE.iter().enumerate() {
        bodies.push(format!("raw-{index} {raw}"));
        bodies.push(format!("producer-{index} {}", redact::scrub(raw)));
    }
    let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
    let response = http(
        &format!("{endpoint}/v1/logs"),
        Some(&session_output_batch(&bodies)),
        "fixture-loom-key",
    );
    assert!(
        response.success(),
        "gateway refused the session.output batch: {}",
        response.body
    );

    for sink in ["clickstack", "signoz"] {
        trial.wait_for(sink, "session-output-url-userinfo-canary");
        let data = trial.contents(sink);
        assert!(
            !data.contains("pw123456"),
            "{sink}: a URL password survived the gateway: {data}"
        );
        assert!(
            !data.contains("FA@KE"),
            "{sink}: the part of a URL password after its `@` survived the gateway: {data}"
        );
        assert!(
            !data.contains("FAKE"),
            "{sink}: the password of a quoted URL survived the gateway: {data}"
        );
        for (index, (_, expected)) in SESSION_OUTPUT_URL_FIXTURE.iter().enumerate() {
            for source in ["raw", "producer"] {
                let body = serde_json::to_string(&format!("{source}-{index} {expected}")).unwrap();
                assert!(data.contains(&body), "{sink}: missing complete body {body}: {data}");
            }
        }
    }
}

/// Issue #8824 fan-out contract, no Docker: the gateway's `transform/privacy`
/// allowlists must forward every CI attribute and metric label the poller
/// emits — and, for the `loom.ci.*` namespace, nothing else. A key the
/// gateway strips makes a SigNoz CI query silently return zero rows.
#[test]
fn gateway_forwards_exactly_the_ci_telemetry_vocabulary() {
    use loom_daemon::telemetry::ci::{
        CI_LOG_ATTRIBUTE_KEYS, CI_METRIC_LABEL_KEYS, CI_SPAN_ATTRIBUTE_KEYS,
    };
    use std::collections::BTreeSet;
    fn keep(context: &str) -> BTreeSet<String> {
        let mut current = "";
        let mut keys = BTreeSet::new();
        for line in CONFIG.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("- context:") {
                current = rest.trim();
            }
            if current == context && line.contains("keep_keys(") {
                keys.extend(line.split('"').skip(1).step_by(2).map(str::to_owned));
            }
        }
        keys
    }
    let ci = |keys: BTreeSet<String>| -> BTreeSet<String> {
        keys.into_iter()
            .filter(|k| k.starts_with("loom.ci."))
            .collect()
    };
    let owned =
        |keys: &[&str]| -> BTreeSet<String> { keys.iter().map(|k| (*k).to_owned()).collect() };
    for key in CI_LOG_ATTRIBUTE_KEYS {
        assert!(keep("log").contains(*key), "log keep_keys drops {key}");
    }
    for key in CI_SPAN_ATTRIBUTE_KEYS {
        assert!(keep("span").contains(*key), "span keep_keys drops {key}");
    }
    for label in CI_METRIC_LABEL_KEYS {
        assert!(keep("datapoint").contains(*label), "datapoint keep_keys drops {label}");
    }
    assert_eq!(ci(keep("log")), owned(CI_LOG_ATTRIBUTE_KEYS));
    assert_eq!(ci(keep("span")), owned(CI_SPAN_ATTRIBUTE_KEYS));
}

/// Issue #9440: the gateway must forward the `tokens_status` pair, because the
/// pair's only job is to make an *absent* `loom.tokens_in` readable. A
/// `keep_keys` allowlist that strips them leaves a failed sweep's record
/// looking exactly as ambiguous as it did before #9440 — the token counters
/// arrive, the explanation for their absence does not, and a lifecycle-cost
/// query silently undercounts again.
#[test]
fn gateway_forwards_the_tokens_status_pair() {
    let log_keys = {
        let mut current = "";
        let mut keys = Vec::new();
        for line in CONFIG.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("- context:") {
                current = rest.trim();
            }
            if current == "log" && line.contains("keep_keys(") {
                keys.extend(line.split('"').skip(1).step_by(2).map(str::to_owned));
            }
        }
        keys
    };
    for key in ["loom.tokens_status", "loom.tokens_status_reason"] {
        assert!(
            log_keys.iter().any(|k| k == key),
            "log keep_keys drops {key}; an absent loom.tokens_in becomes unreadable again"
        );
    }
    // Stated beside the allowlist, so a reviewer reading the list sees why the
    // two keys are there rather than having to find this test.
    assert!(
        CONFIG.contains("sweep.outcome (#9440) adds loom.tokens_status"),
        "config.yaml must state why the #9440 status pair is allowlisted"
    );
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
