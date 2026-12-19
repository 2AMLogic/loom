#![allow(clippy::unwrap_used)]

use super::*;
use crate::telemetry::ops::{MetricKind, MetricValue};
use std::io::Write as _;

/// Real shapes from a 1.18.31 `opencode.log`: `bootstrapping` carries a
/// `directory=` tail, `init` is bare, and `initialized` is a different line.
const RUN_A: &str = "timestamp=2026-11-22T18:52:53.604Z level=INFO run=20bf9f6c message=bootstrapping directory=/w\n";
const RUN_A_INIT: &str =
    "timestamp=2026-11-22T18:53:01.904Z level=INFO run=20bf9f6c message=init\n";
const INITIALIZED: &str =
    "timestamp=2026-11-22T18:53:02.659Z level=INFO run=20bf9f6c message=initialized\n";

fn line(run: &str, message: &str, at: &str) -> String {
    format!("timestamp={at} level=INFO run={run} message={message}\n")
}

fn setup() -> (tempfile::TempDir, PathBuf, Sampler) {
    let temp = tempfile::tempdir().unwrap();
    let log = temp.path().join("opencode.log");
    std::fs::write(&log, "").unwrap();
    let started = SystemTime::now() - Duration::from_secs(3600);
    (temp, log, Sampler::starting_at(started))
}

#[test]
fn pairs_bootstrapping_with_init_by_run_and_ignores_initialized() {
    let (_temp, log, mut sampler) = setup();
    std::fs::write(&log, format!("{RUN_A}{INITIALIZED}{RUN_A_INIT}")).unwrap();
    let done = sampler.poll([log.clone()]);
    assert_eq!(done.len(), 1, "initialized is not init: {done:?}");
    assert!((done[0].seconds - 8.3).abs() < 0.01, "{}", done[0].seconds);
}

#[test]
fn interleaved_runs_pair_by_id_not_by_order() {
    let (_temp, log, mut sampler) = setup();
    let text = format!(
        "{}{}{}{}",
        line("a", "bootstrapping directory=/x", "2026-12-01T00:00:00.000Z"),
        line("b", "bootstrapping directory=/y", "2026-12-01T00:00:00.500Z"),
        line("a", "init", "2026-12-01T00:00:02.000Z"),
        line("b", "init", "2026-12-01T00:00:01.000Z"),
    );
    std::fs::write(&log, text).unwrap();
    let mut done = sampler.poll([log]);
    done.sort_by(|x, y| x.seconds.total_cmp(&y.seconds));
    assert_eq!(done.len(), 2);
    assert!((done[0].seconds - 0.5).abs() < 1e-9);
    assert!((done[1].seconds - 2.0).abs() < 1e-9);
}

#[test]
fn a_bootstrap_without_init_is_held_until_it_arrives() {
    let (_temp, log, mut sampler) = setup();
    std::fs::write(&log, RUN_A).unwrap();
    assert!(sampler.poll([log.clone()]).is_empty(), "no init yet");
    std::fs::write(&log, format!("{RUN_A}{RUN_A_INIT}")).unwrap();
    // The second write replaced the file with the same first line, so the
    // cursor is still valid for the appended init line.
    let done = sampler.poll([log]);
    assert_eq!(done.len(), 1);
}

#[test]
fn a_partial_last_line_is_next_polls() {
    let (_temp, log, mut sampler) = setup();
    let whole = format!("{RUN_A}{RUN_A_INIT}");
    std::fs::write(&log, &whole[..whole.len() - 7]).unwrap();
    assert!(sampler.poll([log.clone()]).is_empty());
    std::fs::write(&log, &whole).unwrap();
    let done = sampler.poll([log]);
    assert_eq!(done.len(), 1);
}

#[test]
fn a_shrunken_file_is_read_again_from_the_start() {
    let (_temp, log, mut sampler) = setup();
    std::fs::write(&log, format!("{RUN_A}{RUN_A_INIT}")).unwrap();
    assert_eq!(sampler.poll([log.clone()]).len(), 1);
    // Rotation: a new file grows from empty under the same name.
    std::fs::write(&log, "").unwrap();
    assert!(sampler.poll([log.clone()]).is_empty());
    std::fs::write(&log, format!("{RUN_A}{RUN_A_INIT}")).unwrap();
    assert_eq!(sampler.poll([log]).len(), 1, "the new file is a new history");
}

#[test]
fn an_init_before_its_bootstrapping_is_not_a_duration() {
    let (_temp, log, mut sampler) = setup();
    std::fs::write(
        &log,
        format!(
            "{}{}",
            line("a", "bootstrapping directory=/x", "2026-12-01T00:00:05.000Z"),
            line("a", "init", "2026-12-01T00:00:01.000Z"),
        ),
    )
    .unwrap();
    assert!(sampler.poll([log]).is_empty());
}

#[test]
fn a_large_file_first_seen_is_history_and_only_appends_are_read() {
    let (_temp, log, mut sampler) = setup();
    let filler = line("f", "service=init pad", "2026-12-01T00:00:00.000Z");
    let mut text = String::new();
    while text.len() as u64 <= FRESH_FILE_BYTES {
        text.push_str(&filler);
    }
    text.push_str(RUN_A);
    text.push_str(RUN_A_INIT);
    std::fs::write(&log, &text).unwrap();
    assert!(
        sampler.poll([log.clone()]).is_empty(),
        "a file over FRESH_FILE_BYTES on first sight is not replayed"
    );
    std::fs::write(
        &log,
        format!(
            "{text}{}{}",
            line("b", "bootstrapping directory=/y", "2026-12-01T00:00:10.000Z"),
            line("b", "init", "2026-12-01T00:00:11.250Z"),
        ),
    )
    .unwrap();
    let done = sampler.poll([log]);
    assert_eq!(done.len(), 1);
    assert!((done[0].seconds - 1.25).abs() < 1e-9);
}

#[test]
fn a_small_file_from_before_the_daemon_is_not_recounted() {
    let (_temp, log, mut sampler) = setup();
    std::fs::write(&log, format!("{RUN_A}{RUN_A_INIT}")).unwrap();
    let old = SystemTime::now() - Duration::from_secs(7200);
    File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert!(sampler.poll([log.clone()]).is_empty(), "an earlier daemon's launch is history");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(
            format!(
                "{}{}",
                line("c", "bootstrapping directory=/z", "2026-12-01T00:00:00.000Z"),
                line("c", "init", "2026-12-01T00:00:00.750Z"),
            )
            .as_bytes(),
        )
        .unwrap();
    let done = sampler.poll([log]);
    assert_eq!(done.len(), 1, "only the append is new");
    assert!((done[0].seconds - 0.75).abs() < 1e-9);
}

#[test]
fn a_vanished_log_is_forgotten() {
    let (temp, log, mut sampler) = setup();
    std::fs::write(&log, RUN_A).unwrap();
    assert!(sampler.poll([log.clone()]).is_empty());
    assert!(sampler.files.contains_key(&log));
    drop(std::fs::remove_file(&log));
    assert!(sampler.poll([log.clone()]).is_empty());
    assert!(!sampler.files.contains_key(&log), "a reaped launch is dropped");
    // And it can come back as a new file.
    std::fs::write(&log, format!("{RUN_A}{RUN_A_INIT}")).unwrap();
    assert_eq!(sampler.poll([log]).len(), 1);
    drop(temp);
}

#[test]
fn points_are_cumulative_buckets_plus_sum_and_max() {
    use crate::telemetry::ops::MetricName;
    assert!(points(&[]).is_empty(), "an interval with none emits nothing");
    let bootstraps: Vec<Bootstrap> = [0.2, 0.9, 3.0, 7.5, 45.0, 600.0]
        .into_iter()
        .map(|seconds| Bootstrap { seconds })
        .collect();
    let out = points(&bootstraps);
    let bucket = |le: &str| {
        out.iter()
            .find(|p| p.name == MetricName::NativeOpencodeBootstrapBucket && p.labels["le"] == le)
            .unwrap_or_else(|| panic!("no bucket {le}: {out:?}"))
    };
    assert_eq!(bucket("1").value, MetricValue::Int(2));
    assert_eq!(bucket("5").value, MetricValue::Int(3));
    assert_eq!(bucket("20").value, MetricValue::Int(4));
    assert_eq!(bucket("60").value, MetricValue::Int(5));
    assert_eq!(bucket(INF_LABEL).value, MetricValue::Int(6));
    let sum = out
        .iter()
        .find(|p| p.name == MetricName::NativeOpencodeBootstrapSeconds)
        .unwrap();
    assert_eq!(sum.value, MetricValue::Double(656.6));
    let max = out
        .iter()
        .find(|p| p.name == MetricName::NativeOpencodeBootstrapSecondsMax)
        .unwrap();
    assert_eq!(max.value, MetricValue::Double(600.0));
    assert_eq!(MetricName::NativeOpencodeBootstrapBucket.kind(), MetricKind::DeltaCounter);
    assert_eq!(MetricName::NativeOpencodeBootstrapSeconds.kind(), MetricKind::DeltaCounter);
    assert_eq!(MetricName::NativeOpencodeBootstrapSecondsMax.kind(), MetricKind::Gauge);
}

#[test]
fn log_paths_sit_beside_the_usage_stores() {
    let dbs = vec![
        PathBuf::from("/h/.loom/opt/opencode-1.18.31/xdg/data/opencode/opencode.db"),
        PathBuf::from("/h/native-tools/ws/launch/data/opencode/opencode.db"),
    ];
    assert_eq!(
        log_paths(&dbs),
        vec![
            PathBuf::from("/h/.loom/opt/opencode-1.18.31/xdg/data/opencode/log/opencode.log"),
            PathBuf::from("/h/native-tools/ws/launch/data/opencode/log/opencode.log"),
        ]
    );
}

#[test]
fn the_sampled_logs_exist_on_a_launch_shaped_layout() {
    // The reader's paths are the ones a guarded launch writes: `data/opencode/`
    // under the per-launch directory holds both the store and the log.
    let base = tempfile::tempdir().unwrap();
    let launch = base.path().join("ws/launch");
    std::fs::create_dir_all(launch.join("data/opencode/log")).unwrap();
    std::fs::write(launch.join("data/opencode/opencode.db"), "").unwrap();
    let log = launch.join("data/opencode/log/opencode.log");
    std::fs::write(&log, format!("{RUN_A}{RUN_A_INIT}")).unwrap();
    // A launch that wrote a log but no store yet is still sampled.
    let storeless = base.path().join("ws/storeless");
    std::fs::create_dir_all(storeless.join("data/opencode/log")).unwrap();
    std::fs::write(storeless.join("data/opencode/log/opencode.log"), RUN_A).unwrap();
    let logs = logs_for(Vec::new(), Some(base.path()));
    assert_eq!(
        logs,
        vec![
            log.clone(),
            storeless.join("data/opencode/log/opencode.log")
        ]
    );
    let mut sampler = Sampler::starting_at(SystemTime::now() - Duration::from_secs(60));
    assert_eq!(sampler.poll(logs).len(), 1);
}

#[test]
fn a_pinned_store_narrows_the_logs_to_its_own() {
    let base = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(base.path().join("ws/launch/data/opencode/log")).unwrap();
    std::fs::write(base.path().join("ws/launch/data/opencode/log/opencode.log"), RUN_A).unwrap();
    assert_eq!(logs_for(Vec::new(), Some(base.path())).len(), 1);
    // An operator's pin is honoured before anything is discovered, as the
    // usage readers honour it.
    assert_eq!(
        log_paths(&[PathBuf::from("/pinned/opencode.db")]),
        vec![PathBuf::from("/pinned/log/opencode.log")]
    );
}
