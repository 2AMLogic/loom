//! Tests for the `loom.fleet.sync` record (#17854).
//!
//! Pass errors are driven through the real `config_pass` / `roster_half` /
//! `resolve_floor` seams (the in-memory `FakeForge`, no `gh`), so each closed
//! reason is pinned to the wording the pass actually produces, not to a
//! hand-written string. The hold is exercised in the production order: the
//! pass records first, with no exporter, and the exporters start later.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use serde_json::json;

use super::*;
use crate::fleet_state::{Enforcement, StatePass};
use crate::fleet_store::floor::FloorRead;
use crate::fleet_store::test_support::{location, sample_compiled, sample_files, FakeForge};
use crate::fleet_sync::workspace_resync;
use crate::fleet_sync::{
    config_pass, repo_config, resolve_floor, roster_clone, roster_half, AutoApply, ConfigPass,
    FleetSyncStatus, FloorPass, Mode, PassInputs, RosterPass,
};
use crate::observability::ops::capture::{capture, without_global_sink};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 25, 12, 0, 0).unwrap()
}

/// `test_support::sample_files` plus the compiled `fleet.json` of the same
/// store: the only roster, run-state and floor source.
fn files() -> std::collections::BTreeMap<String, String> {
    let mut f = sample_files();
    f.insert("fleet.json".to_string(), sample_compiled().to_string());
    f
}

fn status(pass: &str) -> FleetSyncStatus {
    FleetSyncStatus {
        repo: "acme/fleet".into(),
        reference: "main".into(),
        host: "build-1".into(),
        pass: pass.into(),
        at: at(),
        interval_secs: 300,
        auto_apply: false,
        auto_apply_writes: AutoApply::default(),
        config: ConfigPass {
            commit: Some(COMMIT.into()),
            ..ConfigPass::default()
        },
        roster: RosterPass::default(),
        state: StatePass::default(),
        enforced: Enforcement::Proceed,
        floor: FloorPass::default(),
        workspaces: workspace_resync::WorkspacePass::default(),
        checkouts: Vec::new(),
        checkouts_note: None,
        repo_config: repo_config::RepoConfigPass::default(),
    }
}

fn config_with(forge: &FakeForge, cache: &Path, out: &Path, host: &str) -> ConfigPass {
    config_pass(
        forge,
        cache,
        &location(),
        host,
        &out.join("defaults.json"),
        &out.join(".loom-local/local.json"),
        Mode::Write,
        at(),
    )
}

fn inputs(scratch: &Path) -> PassInputs {
    PassInputs {
        workspace: scratch.join("workspace"),
        location: location(),
        host: "build-1".to_owned(),
        cache: scratch.join("cache"),
        interval: Duration::from_secs(300),
        auto_apply: AutoApply::default(),
        clones: roster_clone::CloneConfig::default(),
    }
}

fn reason(
    status: &FleetSyncStatus,
) -> (FleetSyncOutcome, Option<FleetSyncReason>, Option<FleetSyncStage>) {
    let record = record_for(status).expect("the build's provenance validates");
    (record.outcome, record.reason, record.stage)
}

fn fleet_records(captured: &crate::observability::ops::capture::Captured) -> Vec<FleetSyncRecord> {
    captured
        .records
        .iter()
        .map(|r| match r {
            TelemetryRecord::FleetSync(r) => r.clone(),
            other => panic!("a pass emits only loom.fleet.sync, got {other:?}"),
        })
        .collect()
}

fn held() -> usize {
    hold().lock().unwrap().len()
}

// ------------------------------------------------------------------------
// The classifier
// ------------------------------------------------------------------------

#[test]
fn each_pass_wording_maps_to_its_closed_reason() {
    let cases = [
        (
            "could not reach the forge for acme/fleet: gh api repos/acme/fleet/commits/main was \
             shed: no reader can serve acme/fleet and minting a bootstrap reader failed: no \
             private key — fix the reader setup",
            FleetSyncReason::ReaderBootstrapFailed,
        ),
        (
            "could not reach the forge for acme/fleet: gh api repos/acme/fleet/commits/main was \
             shed: no reader can serve acme/fleet (the writer is never used for reads, #12394)",
            FleetSyncReason::ReaderUnavailable,
        ),
        (
            "could not reach the forge for acme/fleet: gh api repos/acme/fleet/commits/main \
             failed before an HTTP response: dial tcp: i/o timeout",
            FleetSyncReason::ForgeUnreachable,
        ),
        (
            "could not reach the forge for acme/fleet: failed to invoke gh: No such file or \
             directory",
            FleetSyncReason::ForgeUnreachable,
        ),
        (
            "forge answered HTTP 401 resolving acme/fleet @ main: Bad credentials",
            FleetSyncReason::ForgeRefused,
        ),
        (
            "the machine tier is disabled (LOOM_PRIVATE_DEFAULTS is set to the empty string)",
            FleetSyncReason::MachineTierDisabled,
        ),
        (
            "+ add      app                       /srv/src/app (weight 5): saving \
             /home/op/.loom/workspaces.json: permission denied",
            FleetSyncReason::WriteFailed,
        ),
        ("something no marker claims", FleetSyncReason::Other),
        (
            "reading /home/op/.loom/fleet-store/manifest.json: stream did not contain valid UTF-8",
            FleetSyncReason::Other,
        ),
    ];
    for (error, expected) in cases {
        assert_eq!(classify(error), expected, "{error}");
    }
}

#[test]
fn a_cached_fetch_failure_keeps_the_class_and_loses_the_text() {
    let forge = FakeForge::new(files());
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    config_with(&forge, cache.path(), out.path(), "build-1");

    forge.offline.set(true);
    let cached = config_with(&forge, cache.path(), out.path(), "build-1");
    assert!(cached.cached);
    assert_eq!(cached.error, None);
    assert_eq!(cached.cached_reason, Some(FleetSyncReason::ForgeUnreachable));
    // The text the class came from is not kept on the pass.
    let json = serde_json::to_string(&cached).unwrap();
    assert!(!json.contains("cached_reason"), "{json}");
    assert!(!json.contains("unreachable"), "{json}");
    let same_but_live = ConfigPass {
        cached_reason: None,
        ..cached.clone()
    };
    assert_eq!(
        serde_json::to_string(&cached).unwrap(),
        serde_json::to_string(&same_but_live).unwrap(),
        "the status file is byte-identical whatever the classified reason"
    );
}

// ------------------------------------------------------------------------
// One record per finished pass, through the real pass seams
// ------------------------------------------------------------------------

#[test]
fn a_fetch_failure_with_no_cache_is_exactly_one_error_record() {
    // The transport fails before any HTTP exchange — in production no forge
    // call exists for the `fleet_store` spans to show.
    let forge = FakeForge::new(files());
    forge.offline.set(true);
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let config = config_with(&forge, cache.path(), out.path(), "build-1");
    assert!(config.error.is_some());
    assert!(!config.cached);

    let mut status = status("startup");
    status.config = config;
    let ((), captured) = capture(|| emit_pass(&status));
    let records = fleet_records(&captured);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.outcome, FleetSyncOutcome::Error);
    assert_eq!(record.reason, Some(FleetSyncReason::ForgeUnreachable));
    assert_eq!(record.stage, Some(FleetSyncStage::Config));
    assert!(!record.cached);
    assert_eq!(record.commit, None, "no commit was read, so none is claimed");
    assert_eq!(record.store_repo, "acme/fleet");
    assert_eq!(record.pass, "startup");
    assert_eq!(record.at, status.at);
}

#[test]
fn an_error_status_from_the_forge_is_refused() {
    let forge = FakeForge::new(files());
    forge.fail_status.set(Some(401));
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let config = config_with(&forge, cache.path(), out.path(), "build-1");
    assert_eq!(
        reason(&FleetSyncStatus {
            config,
            ..status("timer")
        })
        .1,
        Some(FleetSyncReason::ForgeRefused)
    );
}

#[test]
fn an_unknown_host_and_a_store_that_does_not_parse_are_named() {
    let forge = FakeForge::new(files());
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let unknown = config_with(&forge, cache.path(), out.path(), "build-99");
    assert_eq!(
        reason(&FleetSyncStatus {
            config: unknown,
            ..status("timer")
        }),
        (
            FleetSyncOutcome::Error,
            Some(FleetSyncReason::HostNotInStore),
            Some(FleetSyncStage::Config)
        )
    );

    let mut broken = files();
    broken.insert("fleet.json".to_string(), "{not json".to_string());
    let forge = FakeForge::new(broken);
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let config = config_with(&forge, cache.path(), out.path(), "build-1");
    assert_eq!(
        reason(&FleetSyncStatus {
            config,
            ..status("timer")
        })
        .1,
        Some(FleetSyncReason::ContentRejected)
    );
}

#[test]
fn a_cached_pass_is_exactly_one_ok_record_that_says_so_and_why() {
    let forge = FakeForge::new(files());
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let warm = config_with(&forge, cache.path(), out.path(), "build-1");
    assert_eq!(warm.error, None);
    assert!(!warm.cached);
    assert_eq!(warm.cached_reason, None);

    forge.offline.set(true);
    let mut status = status("timer");
    status.config = config_with(&forge, cache.path(), out.path(), "build-1");
    let ((), captured) = capture(|| emit_pass(&status));
    let records = fleet_records(&captured);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.outcome, FleetSyncOutcome::Ok);
    assert!(record.cached);
    assert_eq!(record.reason, Some(FleetSyncReason::ForgeUnreachable));
    assert_eq!(record.stage, Some(FleetSyncStage::Config));
    assert_eq!(record.commit.as_deref(), Some(forge.commit().as_str()));
}

#[test]
fn a_live_pass_is_exactly_one_ok_record_with_the_commit_read() {
    let forge = FakeForge::new(files());
    let cache = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let mut status = status("timer");
    status.config = config_with(&forge, cache.path(), out.path(), "build-1");
    assert_eq!(status.config.error, None);

    let ((), captured) = capture(|| emit_pass(&status));
    let records = fleet_records(&captured);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.outcome, FleetSyncOutcome::Ok);
    assert!(!record.cached);
    assert_eq!(record.reason, None);
    assert_eq!(record.stage, None);
    assert_eq!(record.commit.as_deref(), Some(forge.commit().as_str()));
    assert_eq!(record.pass, "timer");
    assert_eq!(record.host, "build-1");
    assert_eq!(record.store_repo, "acme/fleet");
    assert!(record.has_provenance());
}

#[test]
fn a_roster_failure_is_named_at_the_roster_stage() {
    let scratch = tempfile::tempdir().unwrap();
    let inputs = inputs(scratch.path());
    let forge = FakeForge::new(files());
    let live = ConfigPass::default();
    // The registry path is a directory: loading it fails before any fetch.
    let (registry, _) =
        roster_half(&inputs, &forge, &live, (Mode::Check, Mode::Check, false), at(), || {
            Ok(scratch.path().to_path_buf())
        });
    assert!(registry.error.is_some());
    assert_eq!(
        reason(&FleetSyncStatus {
            roster: registry,
            ..status("timer")
        }),
        (
            FleetSyncOutcome::Error,
            Some(FleetSyncReason::RegistryUnreadable),
            Some(FleetSyncStage::Roster)
        )
    );

    // The config half was live, so the roster is asked; the forge is now gone.
    forge.offline.set(true);
    let (shed, _) =
        roster_half(&inputs, &forge, &live, (Mode::Check, Mode::Check, false), at(), || {
            Ok(scratch.path().join("registry.json"))
        });
    assert_eq!(
        reason(&FleetSyncStatus {
            roster: shed,
            ..status("timer")
        })
        .1,
        Some(FleetSyncReason::ForgeUnreachable)
    );
}

#[test]
fn a_malformed_floor_is_named_at_the_floor_stage() {
    let floor = resolve_floor(
        Ok(FloorRead::Malformed {
            source: "fleet.json",
            detail: "got `1.2`".into(),
        }),
        None,
    );
    assert!(floor.error.is_some());
    assert_eq!(
        reason(&FleetSyncStatus {
            floor,
            ..status("timer")
        }),
        (
            FleetSyncOutcome::Error,
            Some(FleetSyncReason::FloorMalformed),
            Some(FleetSyncStage::Floor)
        )
    );
}

#[test]
fn a_per_repo_tier_write_failure_is_named_at_its_stage() {
    let mut status = status("timer");
    status.repo_config = repo_config::RepoConfigPass {
        error: Some("per-repo fleet tier for app: could not write /x: permission denied".into()),
        failures: 1,
        ..repo_config::RepoConfigPass::default()
    };
    assert_eq!(
        reason(&status),
        (
            FleetSyncOutcome::Error,
            Some(FleetSyncReason::WriteFailed),
            Some(FleetSyncStage::RepoConfig)
        )
    );
}

#[test]
fn a_disabled_machine_tier_is_an_error_that_made_no_forge_call_at_all() {
    // The text `run_pass` records when `private_defaults_path()` is `None`:
    // no fetch, no `gh`, so no `fleet_store` span either.
    let mut status = status("startup");
    status.config = ConfigPass {
        error: Some(format!(
            "the machine tier is disabled ({} is set to the empty string)",
            crate::config_resolver::PRIVATE_DEFAULTS_ENV
        )),
        commit: None,
        ..ConfigPass::default()
    };
    let ((), captured) = capture(|| emit_pass(&status));
    let records = fleet_records(&captured);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, FleetSyncOutcome::Error);
    assert_eq!(records[0].reason, Some(FleetSyncReason::MachineTierDisabled));
    assert_eq!(records[0].stage, Some(FleetSyncStage::Config));
    assert_eq!(records[0].commit, None);
}

#[test]
fn the_first_errored_half_names_the_stage_so_a_fetch_failure_is_not_read_as_a_floor_error() {
    // A failed fetch with no cache errors the config, roster and floor halves
    // alike; the cause is the fetch, and the record says so.
    let forge = FakeForge::new(files());
    forge.offline.set(true);
    let scratch = tempfile::tempdir().unwrap();
    let inputs = inputs(scratch.path());
    let mut status = status("timer");
    status.config = config_with(&forge, &inputs.cache, scratch.path(), "build-1");
    let (roster, _) = roster_half(
        &inputs,
        &forge,
        &status.config,
        (Mode::Check, Mode::Check, false),
        at(),
        || Ok(scratch.path().join("registry.json")),
    );
    status.roster = roster;
    status.floor = resolve_floor(
        Err("no cached snapshot of acme/fleet @ main in /home/op/.loom".into()),
        None,
    );
    assert!(status.errored());
    assert_eq!(
        reason(&status),
        (
            FleetSyncOutcome::Error,
            Some(FleetSyncReason::ForgeUnreachable),
            Some(FleetSyncStage::Config)
        )
    );
}

#[test]
fn a_cached_floor_error_is_an_error_and_the_cache_is_still_reported() {
    let mut status = status("timer");
    status.config.cached = true;
    status.config.cached_reason = Some(FleetSyncReason::ReaderUnavailable);
    status.floor = resolve_floor(
        Ok(FloorRead::Malformed {
            source: "fleet.json",
            detail: "got `x`".into(),
        }),
        None,
    );
    assert_eq!(
        reason(&status).1,
        Some(FleetSyncReason::FloorMalformed),
        "an error outranks the cached note"
    );
    assert!(record_for(&status).unwrap().cached);
}

// ------------------------------------------------------------------------
// No raw text, path or store content reaches the record
// ------------------------------------------------------------------------

#[test]
fn no_error_text_path_or_store_content_reaches_the_record() {
    const MARKER: &str = "MARKER_ghp_SECRET123";
    let mut status = status("timer");
    status.config.error = Some(format!("writing /home/op/.loom/{MARKER}: {MARKER}"));
    status.roster.error = Some(format!("reading /home/op/.loom/workspaces.json: {MARKER}"));
    status
        .roster
        .drift
        .push(format!("+ add app /srv/src/{MARKER}"));
    status.config.tiers = vec![crate::fleet_sync::TierReport {
        tier: "machine tier".into(),
        path: PathBuf::from(format!("/home/op/{MARKER}/defaults.json")),
        drifted: true,
        wrote: false,
        detail: Some(format!("{MARKER} \"privateKeyPath\": \"/keys/{MARKER}.pem\"")),
    }];
    status.floor.error = Some(format!("fleet.json: malformed `loom_min_version`: {MARKER}"));
    status.repo_config.error = Some(format!("per-repo fleet tier for {MARKER}: {MARKER}"));
    let before = serde_json::to_string(&status).unwrap();

    let record = record_for(&status).unwrap();
    let body = serde_json::to_string(&record).unwrap();
    for forbidden in [
        MARKER,
        "/home/op",
        ".loom",
        "ghp_",
        "privateKeyPath",
        "defaults.json",
    ] {
        assert!(!body.contains(forbidden), "{forbidden} leaked into {body}");
    }
    // Every string the record carries is one of the closed values.
    assert_eq!(record.pass, "timer");
    assert_eq!(record.host, "build-1");
    assert_eq!(record.store_repo, "acme/fleet");
    assert_eq!(record.commit.as_deref(), Some(COMMIT));
    assert_eq!(record.reason, Some(FleetSyncReason::WriteFailed));
    assert_eq!(record.stage, Some(FleetSyncStage::Config));
    // The pass itself keeps its text, for the daemon log and `status`.
    assert_eq!(serde_json::to_string(&status).unwrap(), before);
    assert!(status.config.error.as_deref().unwrap().contains(MARKER));
}

// ------------------------------------------------------------------------
// Export is best effort
// ------------------------------------------------------------------------

#[test]
#[serial_test::serial(fleet_sync_telemetry)]
fn exporting_never_changes_the_pass_or_its_snapshot() {
    let mut status = status("timer");
    status.config.error = Some("could not reach the forge for acme/fleet".into());
    let before = status.clone();
    let json = serde_json::to_string(&status).unwrap();

    let ((), captured) = capture(|| emit_pass(&status));
    assert_eq!(fleet_records(&captured).len(), 1);
    assert_eq!(status, before);

    // No OTLP exporter: nothing is exported, nothing is held once released.
    reset_for_test();
    without_global_sink(|| release_held());
    without_global_sink(|| emit_pass(&status));
    assert_eq!(held(), 0);
    assert_eq!(status, before);
    assert_eq!(serde_json::to_string(&status).unwrap(), json);
}

// ------------------------------------------------------------------------
// The startup record is held for the exporters, in that order
// ------------------------------------------------------------------------

#[test]
#[serial_test::serial(fleet_sync_telemetry)]
fn the_startup_record_is_held_until_the_exporters_start_then_reaches_the_queue_in_order() {
    reset_for_test();
    // 1. The pass runs before any observer exists: no sink, nothing exported.
    without_global_sink(|| {
        emit_pass(&status("startup"));
        emit_pass(&status("timer"));
    });
    assert_eq!(held(), 2);

    // 2. The observers start; the held records reach the exporter queue.
    let ((), captured) = capture(release_held);
    let records = fleet_records(&captured);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].pass, "startup");
    assert_eq!(records[1].pass, "timer");
    assert_eq!(held(), 0);

    // 3. From here a record goes straight to the queue, held or not.
    let ((), captured) = capture(|| emit_pass(&status("timer")));
    assert_eq!(fleet_records(&captured).len(), 1);
    assert_eq!(held(), 0);
}

#[test]
#[serial_test::serial(fleet_sync_telemetry)]
fn with_observability_off_the_held_records_are_dropped_and_nothing_is_held_again() {
    reset_for_test();
    without_global_sink(|| emit_pass(&status("startup")));
    assert_eq!(held(), 1);
    // `release_held` with no sink to hand to.
    without_global_sink(release_held);
    assert_eq!(held(), 0);
    without_global_sink(|| emit_pass(&status("timer")));
    assert_eq!(held(), 0);
}

#[test]
#[serial_test::serial(fleet_sync_telemetry)]
fn the_hold_is_bounded_and_keeps_what_it_already_holds() {
    reset_for_test();
    without_global_sink(|| emit_pass(&status("startup")));
    for _ in 0..HOLD_CAPACITY + 3 {
        without_global_sink(|| emit_pass(&status("timer")));
    }
    let held_records = hold().lock().unwrap().clone();
    assert_eq!(held_records.len(), HOLD_CAPACITY);
    assert_eq!(held_records.front().unwrap().pass, "startup");
}

// ------------------------------------------------------------------------
// A pass that does not finish
// ------------------------------------------------------------------------

#[test]
fn a_panicked_or_capped_pass_is_an_error_record_without_a_commit() {
    let scratch = tempfile::tempdir().unwrap();
    let inputs = inputs(scratch.path());
    let ((), captured) = capture(|| {
        emit_unfinished(&inputs, "startup", at(), FleetSyncReason::StartupTimeout);
        emit_unfinished(&inputs, "timer", at(), FleetSyncReason::PassPanicked);
    });
    let records = fleet_records(&captured);
    assert_eq!(records.len(), 2);
    for (record, pass, reason) in [
        (&records[0], "startup", FleetSyncReason::StartupTimeout),
        (&records[1], "timer", FleetSyncReason::PassPanicked),
    ] {
        assert_eq!(record.pass, pass);
        assert_eq!(record.outcome, FleetSyncOutcome::Error);
        assert_eq!(record.reason, Some(reason));
        assert_eq!(record.stage, Some(FleetSyncStage::Pass));
        assert!(!record.cached);
        assert_eq!(record.commit, None);
        assert_eq!(record.store_repo, "acme/fleet");
        assert_eq!(record.host, "build-1");
        assert_eq!(record.at, at());
    }
}

#[test]
fn the_record_round_trips_with_and_without_its_optional_fields() {
    let full = record_for(&FleetSyncStatus {
        config: ConfigPass {
            error: Some("x".into()),
            ..ConfigPass::default()
        },
        ..status("timer")
    })
    .unwrap();
    let json = serde_json::to_string(&full).unwrap();
    assert_eq!(serde_json::from_str::<FleetSyncRecord>(&json).unwrap(), full);
    let bare = record_for(&FleetSyncStatus {
        config: ConfigPass::default(),
        ..status("timer")
    })
    .unwrap();
    assert_eq!(bare.commit, None);
    let wire = serde_json::to_value(TelemetryRecord::FleetSync(bare.clone())).unwrap();
    assert_eq!(
        serde_json::from_value::<TelemetryRecord>(wire.clone()).unwrap(),
        TelemetryRecord::FleetSync(bare)
    );
    assert_eq!(wire["kind"], json!("loom.fleet.sync"));
    for absent in ["reason", "stage", "commit"] {
        assert!(wire.get(absent).is_none(), "{absent}: {wire}");
    }
}
