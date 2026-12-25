//! The harness must never connect to a freshly started daemon exactly once
//! (#17690).
//!
//! `TestDaemon::start()` returns as soon as the socket *file* exists, but the
//! daemon's `bind(2)` creates that file and its `listen(2)` is a separate
//! syscall (mio's `UnixListener::bind_addr`). In between, the path exists and
//! `connect(2)` returns `ECONNREFUSED`. `test_reject_malicious_json` hit that
//! window in CI (`Rust Integration Tests (3/3)`, PR #17677) because it was the
//! one test connecting with a bare `UnixStream::connect`; it now goes through
//! `common::connect_stream`, the retry `TestClient::connect` always had.
//!
//! The window is reproduced on demand instead of by racing a real daemon: bind
//! a `UnixListener` and drop it. The socket file stays behind and refuses every
//! connect until something rebinds the path, so the first attempt is refused by
//! construction and the outcome never depends on scheduler timing.
//!
//! expect/unwrap are acceptable here since tests should panic on failure.
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

mod common;

use std::io;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{connect_stream, TestClient};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// How long the stand-in daemon takes to go from "socket file exists" to
/// "listening". Any positive value reproduces the window; this one lands after
/// the first three attempts (t = 0, 50 and 150 ms), so the retry is exercised
/// more than once, and far inside `connect_stream`'s 6.35s budget.
const LISTEN_DELAY: Duration = Duration::from_millis(200);

/// The contract for a daemon that never accepts. `connect_stream` gives up no
/// later than the bound — and no sooner than the floor: its budget is sized
/// for a daemon descheduled between `bind` and `listen` under a loaded,
/// process-per-test nextest run (#4385), so a harness that gives up sooner
/// reintroduces that flake. The schedule is 50ms doubling across 8 attempts,
/// 6.35s of backoff in all; the margins only keep the assertion from pinning
/// it to the millisecond.
const GIVE_UP_FLOOR: Duration = Duration::from_secs(5);
const GIVE_UP_BOUND: Duration = Duration::from_secs(7);

/// Put `socket` in the daemon's between-`bind`-and-`listen` state: the file
/// exists, nothing listens on it, and every connect is refused — until
/// something removes the file and binds again.
fn refuse_connects(socket: &Path) {
    drop(StdUnixListener::bind(socket).expect("bind a listener to leave its file behind"));
    let error = StdUnixStream::connect(socket)
        .expect_err("a dropped listener's socket file must refuse connects");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused, "{error}");
}

/// Stand in for the daemon finishing startup: after [`LISTEN_DELAY`], rebind
/// the path, accept one connection and answer its request line with `reply`.
async fn late_daemon(socket: PathBuf, reply: &'static str) {
    tokio::time::sleep(LISTEN_DELAY).await;
    std::fs::remove_file(&socket).expect("remove the refusing socket file");
    let listener = UnixListener::bind(&socket).expect("rebind as the listening daemon");
    let (stream, _) = listener
        .accept()
        .await
        .expect("accept the connect that was retried");
    let (reader, mut writer) = stream.into_split();
    let mut request = String::new();
    BufReader::new(reader)
        .read_line(&mut request)
        .await
        .expect("read the request line");
    assert!(!request.is_empty(), "the client closed without sending a request");
    writer
        .write_all(reply.as_bytes())
        .await
        .expect("write the reply");
    writer
        .write_all(b"\n")
        .await
        .expect("write the reply newline");
}

/// The raw-stream path `test_reject_malicious_json` connects through must get
/// past the window a single connect misses.
#[tokio::test(flavor = "current_thread")]
async fn connect_stream_retries_past_a_socket_file_that_is_not_listening_yet() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    refuse_connects(&socket);

    // Control: the unretried connect that test used to make fails here, every
    // time. This is the CI failure, reproduced on demand.
    let single = tokio::net::UnixStream::connect(&socket).await;
    assert_eq!(
        single.expect_err("a single connect must be refused").kind(),
        io::ErrorKind::ConnectionRefused
    );

    // Spawned before the connect, so the daemon is already "starting up". On a
    // current-thread runtime it cannot run — let alone listen — until this
    // task yields, and `connect_stream` yields only after its first attempt.
    let daemon = tokio::spawn(late_daemon(socket.clone(), r#"{"type":"Pong"}"#));

    let mut stream = connect_stream(&socket)
        .await
        .expect("a refused connect must be retried until the daemon listens");

    // The retry landed on the late listener: a request round-trips.
    stream
        .write_all(b"{\"type\":\"Ping\"}\n")
        .await
        .expect("write a request");
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .await
        .expect("read the reply");
    assert_eq!(reply.trim_end(), r#"{"type":"Pong"}"#);

    daemon.await.expect("the stand-in daemon finished");
}

/// `TestClient::connect` shares that retry, so every other test that starts a
/// daemon is covered by the same fix.
#[tokio::test(flavor = "current_thread")]
async fn test_client_connect_retries_past_the_same_window() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    refuse_connects(&socket);

    let daemon = tokio::spawn(late_daemon(socket.clone(), r#"{"type":"Pong"}"#));
    let mut client = TestClient::connect(&socket)
        .await
        .expect("TestClient::connect must retry until the daemon listens");
    client
        .ping()
        .await
        .expect("the late daemon answers Ping through the retried connection");

    daemon.await.expect("the stand-in daemon finished");
}

/// A daemon that never accepts must fail the test within a bound, and say so —
/// but only after the retry budget is spent, not at the first refusal.
///
/// `connect_stream`'s backoff is `tokio::time::sleep`, so a paused clock
/// advances through it instantly while still counting it: the give-up time is
/// checked against the schedule itself, with none of a loaded runner's noise.
#[tokio::test(start_paused = true)]
async fn connect_stream_gives_up_within_a_bound_when_nothing_ever_listens() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    refuse_connects(&socket);

    let started = tokio::time::Instant::now();
    let error = connect_stream(&socket)
        .await
        .expect_err("a socket nothing listens on must not connect");
    let gave_up_after = started.elapsed();

    assert!(
        (GIVE_UP_FLOOR..=GIVE_UP_BOUND).contains(&gave_up_after),
        "connect_stream gave up after {gave_up_after:?}, outside the \
         {GIVE_UP_FLOOR:?}..={GIVE_UP_BOUND:?} contract"
    );
    let message = format!("{error:#}");
    assert!(message.contains("never accepted"), "{message}");
    assert!(
        message.contains(&socket.display().to_string()),
        "the error must name the socket: {message}"
    );
    assert_eq!(
        error
            .root_cause()
            .downcast_ref::<io::Error>()
            .map(io::Error::kind),
        Some(io::ErrorKind::ConnectionRefused),
        "the last refusal must ride along as the cause: {message}"
    );
}
