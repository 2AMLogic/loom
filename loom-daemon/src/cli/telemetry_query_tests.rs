//! `telemetry-query`: argument shape, statement loading, `--param` binding and
//! a run against a loopback listener (no network, AWS or SigNoz).

use super::*;
use crate::cli::whole_cli_parse::try_parse_cli;
use std::io::{BufRead, BufReader, Cursor, Write};

fn args() -> QueryArgs {
    QueryArgs {
        sql: Some("SELECT 1".into()),
        sql_file: None,
        params: Vec::new(),
        reader_url: None,
        headers_file: None,
        timeout: 10,
    }
}

#[test]
fn flags_parse_and_a_statement_is_required() {
    assert!(try_parse_cli(&["loom-daemon", "telemetry-query"]).is_err());
    assert!(try_parse_cli(&[
        "loom-daemon",
        "telemetry-query",
        "--sql",
        "SELECT 1",
        "--sql-file",
        "q.sql"
    ])
    .is_err());
    assert!(try_parse_cli(&[
        "loom-daemon",
        "telemetry-query",
        "--sql",
        "SELECT {v:String}",
        "--param",
        "v=1",
        "--param",
        "w=a=b",
        "--reader-url",
        "https://reader.internal:14341",
        "--headers-file",
        "/home/me/.config/loom/telemetry-reader-headers",
        "--timeout",
        "5",
    ])
    .is_ok());
    assert!(try_parse_cli(&["loom-daemon", "telemetry-query", "--sql-file", "q.sql"]).is_ok());
}

#[test]
fn params_split_on_the_first_equals_and_need_a_name() {
    let raw = |items: &[&str]| items.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        parse_params(&raw(&["a=b=c", "empty="])).unwrap(),
        [
            ("a".to_string(), "b=c".to_string()),
            ("empty".to_string(), String::new())
        ]
    );
    assert!(parse_params(&raw(&["no-equals"])).is_err());
    assert!(parse_params(&raw(&["=value"])).is_err());
}

#[test]
fn the_statement_comes_from_sql_stdin_or_a_file_and_blank_is_refused() {
    assert_eq!(args().load_sql(&mut Cursor::new("")).unwrap(), "SELECT 1");

    let stdin = QueryArgs {
        sql: Some("-".into()),
        ..args()
    };
    assert_eq!(stdin.load_sql(&mut Cursor::new("SELECT 2\n")).unwrap(), "SELECT 2\n");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("q.sql");
    std::fs::write(&path, "SELECT 3").unwrap();
    let file = QueryArgs {
        sql: None,
        sql_file: Some(path),
        ..args()
    };
    assert_eq!(file.load_sql(&mut Cursor::new("")).unwrap(), "SELECT 3");

    for blank in ["", "  \n\t"] {
        let blank_sql = QueryArgs {
            sql: Some(blank.into()),
            ..args()
        };
        assert!(blank_sql.load_sql(&mut Cursor::new("")).is_err());
    }
    let blank_stdin = QueryArgs {
        sql: Some("-".into()),
        ..args()
    };
    assert!(blank_stdin.load_sql(&mut Cursor::new(" \n")).is_err());
}

/// What a loopback listener received: request line, lower-cased headers, body.
type Received = (String, Vec<(String, String)>, String);

/// Serve one request on a loopback port; yields the request line, the
/// lower-cased headers and the body it received.
fn serve_once(
    status: &'static str,
    reply: &'static str,
) -> (String, std::thread::JoinHandle<Received>) {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            let (k, v) = line.split_once(':').unwrap();
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        let len: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .map_or(0, |(_, v)| v.parse().unwrap());
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        let mut stream = stream;
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        (request_line.trim_end().to_string(), headers, String::from_utf8(body).unwrap())
    });
    (base, handle)
}

#[cfg(unix)]
fn write_headers(dir: &Path, text: &str, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("telemetry-reader-headers");
    std::fs::write(&path, text).unwrap();
    // Explicit, so the test does not depend on the process umask.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn a_query_runs_against_a_loopback_reader_with_bound_params_and_the_headers_file() {
    let dir = tempfile::tempdir().unwrap();
    let headers = write_headers(dir.path(), "Authorization: Bearer tok-1234\n", 0o600);
    let (base, server) = serve_once("200 OK", "{\"n\":7}\n");
    let query = QueryArgs {
        sql: Some("SELECT {v:String} AS n FORMAT JSONEachRow".into()),
        params: vec!["v=a=b".into()],
        reader_url: Some(base),
        headers_file: Some(headers),
        ..args()
    };
    let body = query
        .execute(&mut Cursor::new(""), EndpointConfig::default())
        .unwrap();
    assert_eq!(body, "{\"n\":7}\n");
    let (request_line, headers, sent) = server.join().unwrap();
    assert_eq!(request_line, "POST /v1/query?param_v=a%3Db HTTP/1.1");
    assert_eq!(sent, "SELECT {v:String} AS n FORMAT JSONEachRow");
    assert!(
        headers.contains(&("authorization".to_string(), "Bearer tok-1234".to_string())),
        "{headers:?}"
    );
}

#[test]
fn an_unset_reader_fails_closed_naming_the_variable() {
    let err = args()
        .execute(&mut Cursor::new(""), EndpointConfig::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("TELEMETRY_READER_URL"), "{err}");
}

fn configured_reader() -> EndpointConfig {
    EndpointConfig::resolve(
        &serde_json::json!({"telemetry": {"signoz": {
            "endpoint": "https://configured.internal:14341",
            "headersFile": "/configured/headers"
        }}}),
        None,
    )
}

#[cfg(unix)]
#[test]
fn a_flag_wins_over_the_configured_endpoint_and_headers_file() {
    let configured = configured_reader();
    let reader = QueryArgs {
        reader_url: Some(" http://127.0.0.1:1 ".into()),
        headers_file: Some(PathBuf::from("/flag/headers")),
        ..args()
    }
    .reader(configured.clone())
    .unwrap();
    assert_eq!(reader.endpoint, "http://127.0.0.1:1");
    assert_eq!(reader.headers_file.as_deref(), Some(Path::new("/flag/headers")));
    let reader = args().reader(configured).unwrap();
    assert_eq!(reader.endpoint, "https://configured.internal:14341");
    assert_eq!(reader.headers_file.as_deref(), Some(Path::new("/configured/headers")));
}

#[cfg(unix)]
#[test]
fn a_refused_headers_file_fails_closed_without_sending_or_echoing_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let headers = write_headers(dir.path(), "X-ClickHouse-Key: s3cret-ch-password\n", 0o600);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let query = QueryArgs {
        reader_url: Some(format!("http://{}", listener.local_addr().unwrap())),
        headers_file: Some(headers),
        ..args()
    };
    let err = query
        .execute(&mut Cursor::new(""), EndpointConfig::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("x-clickhouse-key"), "{err}");
    assert!(!err.contains("s3cret"), "{err}");
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "a refused headers file must not reach the network"
    );
}

#[test]
fn a_reader_error_status_is_a_failure_with_its_answer() {
    let (base, server) = serve_once("403 Forbidden", "unknown_caller");
    let query = QueryArgs {
        reader_url: Some(base),
        ..args()
    };
    let err = query
        .execute(&mut Cursor::new(""), EndpointConfig::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("403") && err.contains("unknown_caller"), "{err}");
    server.join().unwrap();
}

#[test]
fn the_configured_headers_file_is_bound_to_the_configured_origin() {
    let configured = configured_reader();
    let with_url = |url: &str| QueryArgs {
        reader_url: Some(url.into()),
        ..args()
    };
    // A different host, port or scheme withholds the credential: an error,
    // never an unauthenticated or credentialed request elsewhere.
    for other in [
        "https://other.example:14341",
        "https://configured.internal:9",
        "http://configured.internal:14341",
    ] {
        let err = with_url(other)
            .reader(configured.clone())
            .unwrap_err()
            .to_string();
        assert!(err.contains("different origin"), "{other}: {err}");
    }
    // The same origin keeps it, as does an explicit --headers-file.
    let reader = with_url(" https://configured.internal:14341 ")
        .reader(configured.clone())
        .unwrap();
    assert_eq!(reader.headers_file.as_deref(), Some(Path::new("/configured/headers")));
    let reader = QueryArgs {
        headers_file: Some(PathBuf::from("/flag/headers")),
        ..with_url("https://other.example:14341")
    }
    .reader(configured.clone())
    .unwrap();
    assert_eq!(reader.headers_file.as_deref(), Some(Path::new("/flag/headers")));
    // No configured endpoint to bind to: the inherited file is refused too.
    let headers_only = EndpointConfig::resolve(
        &serde_json::json!({"telemetry": {"signoz": {"headersFile": "/configured/headers"}}}),
        None,
    );
    assert!(with_url("https://other.example")
        .reader(headers_only)
        .is_err());
    // With no configured headers file there is nothing to withhold.
    let none = EndpointConfig::default();
    assert!(with_url("https://other.example")
        .reader(none)
        .unwrap()
        .headers_file
        .is_none());
}

#[test]
fn an_environment_url_override_preserves_the_headers_files_original_origin() {
    let config = serde_json::json!({"telemetry": {"signoz": {
        "endpoint": "https://configured.internal",
        "headersFile": "/configured/headers"
    }}});
    let other = "https://override.internal";
    let inherited = EndpointConfig::resolve_with_headers(&config, Some(other), Some("  "));
    assert!(args()
        .reader(inherited.clone())
        .unwrap_err()
        .to_string()
        .contains("different origin"));

    // The final URL determines whether the inherited credential may be used.
    let original = QueryArgs {
        reader_url: Some("https://configured.internal:443".into()),
        ..args()
    };
    let reader = original.reader(inherited).unwrap();
    assert_eq!(reader.headers_file.as_deref(), Some(Path::new("/configured/headers")));

    let unbound =
        serde_json::json!({"telemetry": {"signoz": {"headersFile": "/configured/headers"}}});
    assert!(args()
        .reader(EndpointConfig::resolve(&unbound, Some(other)))
        .is_err());

    let paired = EndpointConfig::resolve_with_headers(&config, Some(other), Some("/env/headers"));
    assert!(original.reader(paired.clone()).is_err());
    let reader = args().reader(paired).unwrap();
    assert_eq!(reader.endpoint, other);
    assert_eq!(reader.headers_file.as_deref(), Some(Path::new("/env/headers")));
}
