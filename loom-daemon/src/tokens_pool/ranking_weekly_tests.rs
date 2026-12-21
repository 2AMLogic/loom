use super::*;
use crate::tokens_pool::check::AccountResult;

fn account(name: &str, status: &str, s7d: Option<f64>) -> AccountResult {
    let mut result = AccountResult::new(name, status);
    result.s7d_utilization = s7d;
    result
}

fn report(accounts: Vec<AccountResult>) -> ProbeReport {
    ProbeReport {
        ranked_at: "2026-09-27T00:00:00Z".into(),
        accounts,
    }
}

#[test]
fn round_trips_known_weekly_values_and_omits_unknown_ones() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".ranking"), "a|available|0.10\nb|exhausted\n").unwrap();
    let probe = report(vec![
        account("a", "available", Some(0.37)),
        account("b", "exhausted", Some(1.0)),
        account("c", "error", None),
        account("d", "unsupported", Some(0.5)),
    ]);
    write_weekly_utilization_sidecar(&probe, dir.path(), Utc::now()).unwrap();

    let read = read_weekly_utilization_sidecar(dir.path());
    assert_eq!(read.get("a"), Some(&0.37));
    assert_eq!(read.get("b"), Some(&1.0));
    assert_eq!(read.get("c"), None, "an unknown 7d reading must stay absent, not 0");
    assert_eq!(read.get("d"), None, "unsupported rows are omitted like .ranking omits them");
}

#[test]
fn a_measured_zero_is_kept_as_zero() {
    let dir = tempfile::tempdir().unwrap();
    write_weekly_utilization_sidecar(
        &report(vec![account("a", "available", Some(0.0))]),
        dir.path(),
        Utc::now(),
    )
    .unwrap();
    assert_eq!(read_weekly_utilization_sidecar(dir.path()).get("a"), Some(&0.0));
}

#[test]
fn missing_or_malformed_sidecar_degrades_to_empty() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_weekly_utilization_sidecar(dir.path()).is_empty(), "absent file");

    let path = dir.path().join(SIDECAR_FILE_NAME);
    std::fs::write(&path, "not json").unwrap();
    assert!(read_weekly_utilization_sidecar(dir.path()).is_empty(), "invalid JSON");

    std::fs::write(
        &path,
        r#"{"schema":2,"written_at":"2026-09-27T00:00:00Z","accounts":{"a":0.5}}"#,
    )
    .unwrap();
    assert!(read_weekly_utilization_sidecar(dir.path()).is_empty(), "unknown schema");

    std::fs::write(&path, r#"{"schema":1,"written_at":"garbage","accounts":{"a":0.5}}"#).unwrap();
    assert!(read_weekly_utilization_sidecar(dir.path()).is_empty(), "unparseable written_at");
}

#[test]
fn a_bad_value_drops_only_that_account() {
    let dir = tempfile::tempdir().unwrap();
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    std::fs::write(
        dir.path().join(SIDECAR_FILE_NAME),
        format!(r#"{{"schema":1,"written_at":"{now}","accounts":{{"a":0.4,"b":"high","c":-1.0,"d":null}}}}"#),
    )
    .unwrap();
    let read = read_weekly_utilization_sidecar(dir.path());
    assert_eq!(read.len(), 1);
    assert_eq!(read.get("a"), Some(&0.4));
}

#[test]
fn a_ranking_rewritten_after_the_sidecar_makes_it_stale() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".ranking"), "a|available|0.10\n").unwrap();
    // A sidecar stamped well before the `.ranking` beside it describes an
    // older probe: some later writer replaced `.ranking` without it.
    let old = Utc::now() - chrono::Duration::hours(2);
    write_weekly_utilization_sidecar(
        &report(vec![account("a", "available", Some(0.9))]),
        dir.path(),
        old,
    )
    .unwrap();
    assert!(read_weekly_utilization_sidecar(dir.path()).is_empty());
}

/// `tokens_dir` with a `.ranking` and a weekly sidecar written `written_at`.
struct Pool {
    dir: tempfile::TempDir,
}

impl Pool {
    fn new(ranking: &str, report: &ProbeReport, written_at: DateTime<Utc>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".ranking"), ranking).unwrap();
        write_weekly_utilization_sidecar(report, dir.path(), written_at).unwrap();
        Self { dir }
    }
}

#[test]
fn the_sidecar_carries_each_readings_seven_day_reset() {
    let dir = tempfile::tempdir().unwrap();
    let mut a = account("a", "available", Some(0.37));
    a.s7d_reset = Some("2026-12-28T00:00:00Z".into());
    let mut b = account("b", "exhausted", Some(1.0));
    b.s7d_reset = Some("2026-12-27T00:00:00Z".into());
    let mut unmeasured = account("c", "error", None);
    unmeasured.s7d_reset = Some("2026-12-29T00:00:00Z".into());
    write_weekly_utilization_sidecar(&report(vec![a, b, unmeasured]), dir.path(), Utc::now())
        .unwrap();

    let sidecar = read_sidecar(dir.path()).unwrap();
    assert_eq!(sidecar.accounts["a"].reset, Some("2026-12-28T00:00:00Z".parse().unwrap()));
    assert_eq!(sidecar.accounts["b"].reset, Some("2026-12-27T00:00:00Z".parse().unwrap()));
    assert_eq!(sidecar.accounts.get("c"), None, "no reading, no row");
    // The utilisation map the collector reads is unchanged by the new key.
    let utils = read_weekly_utilization_sidecar(dir.path());
    assert_eq!(utils.get("a"), Some(&0.37));
    assert_eq!(utils.get("c"), None);

    // A sidecar from before the key, and an unparseable reset, read as no
    // reset known: never one borrowed from the 5h window.
    let path = dir.path().join(SIDECAR_FILE_NAME);
    std::fs::write(
        &path,
        r#"{"schema":1,"written_at":"2026-12-21T00:00:00Z","accounts":{"a":0.4}}"#,
    )
    .unwrap();
    assert_eq!(read_sidecar(dir.path()).unwrap().accounts["a"].reset, None);
    std::fs::write(
        &path,
        r#"{"schema":1,"written_at":"2026-12-21T00:00:00Z","accounts":{"a":0.4},"resets":{"a":"soon"}}"#,
    )
    .unwrap();
    assert_eq!(read_sidecar(dir.path()).unwrap().accounts["a"].reset, None);
    assert!(
        read_weekly_utilization_sidecar(dir.path()).contains_key("a"),
        "the reading stands"
    );
}

#[test]
fn observing_a_pool_joins_the_ranking_to_the_sidecar() {
    let now = Utc::now();
    // A 5h reading with no 7d reading is unknown, not low.
    let pool = Pool::new(
        "a|available|0.10|2026-12-21T06:00:00Z\nb|exhausted|0.90|2026-12-27T00:00:00Z\n# a comment\n",
        &report(vec![account("b", "exhausted", Some(0.95))]),
        now,
    );
    let observed = observe_pool(pool.dir.path()).unwrap();
    use chrono::DurationRound as _;
    assert_eq!(observed.observed_at, now.duration_trunc(chrono::Duration::seconds(1)).unwrap());
    assert_eq!(
        observed.accounts,
        vec![
            PoolAccount {
                name: "a".into(),
                weekly_utilization: None,
                weekly_reset: None,
            },
            PoolAccount {
                name: "b".into(),
                weekly_utilization: Some(0.95),
                weekly_reset: None,
            },
        ]
    );

    // Nothing to weigh: no sidecar, no `.ranking`, an empty one, or a
    // sidecar superseded by a newer `.ranking`.
    let bare = tempfile::tempdir().unwrap();
    assert!(observe_pool(bare.path()).is_none(), "no sidecar and no ranking");
    std::fs::write(bare.path().join(".ranking"), "a|available|0.10\n").unwrap();
    assert!(observe_pool(bare.path()).is_none(), "no sidecar beside a ranking");
    let empty = tempfile::tempdir().unwrap();
    write_weekly_utilization_sidecar(
        &report(vec![account("a", "available", Some(0.2))]),
        empty.path(),
        now,
    )
    .unwrap();
    assert!(observe_pool(empty.path()).is_none(), "no ranking");
    std::fs::write(empty.path().join(".ranking"), "\n").unwrap();
    assert!(observe_pool(empty.path()).is_none(), "a ranking naming no account");
    let stale = Pool::new(
        "a|available|0.10\n",
        &report(vec![account("a", "available", Some(0.2))]),
        now - chrono::Duration::hours(2),
    );
    std::fs::write(stale.dir.path().join(".ranking"), "a|available|0.11\n").unwrap();
    assert!(observe_pool(stale.dir.path()).is_none(), "superseded by a newer .ranking");
}
