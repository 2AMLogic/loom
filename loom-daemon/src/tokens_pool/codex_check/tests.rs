//! Unit tests for [`super`] — the Codex availability probe (issue #8407).
//!
//! The rollout-log fixtures below are the **captured signal shape** the
//! research AC records: a `token_count` event carrying a `rate_limits` object
//! with `primary`/`secondary` windows. `nested_info_shape` pins the other
//! nesting the CLI has shipped, so a version bump that moves the object does
//! not silently blind the probe.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone, Utc};
use serial_test::serial;

use super::*;
use crate::tokens_pool::account_registry::{AccountId, CredentialKind, InventoryProvenance};
use crate::tokens_pool::health::{record_terminal_at, TerminalClassification};

fn at(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).single().unwrap()
}

fn descriptor(name: &str, dir: &Path, enabled: bool) -> AccountDescriptor {
    AccountDescriptor {
        id: AccountId {
            provider: AccountProvider::Codex,
            name: name.into(),
        },
        credential_kind: CredentialKind::CodexHome,
        credential_reference: dir.to_path_buf(),
        enabled,
        provenance: InventoryProvenance::Shared,
        email: None,
    }
}

/// One `token_count` rollout line in the shape the CLI writes.
fn rollout_line(timestamp: &str, primary_percent: f64, secondary_percent: f64) -> String {
    format!(
        r#"{{"timestamp":"{timestamp}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":10,"output_tokens":5}}}},"rate_limits":{{"primary":{{"used_percent":{primary_percent},"window_minutes":300,"resets_in_seconds":600}},"secondary":{{"used_percent":{secondary_percent},"window_minutes":10080,"resets_in_seconds":86400}}}}}}}}"#
    )
}

/// Pin a file's mtime, so "newest log wins" is deterministic on hosts whose
/// filesystem timestamps are too coarse to separate two writes.
fn set_mtime(path: &Path, epoch_secs: u64) {
    let file = fs::File::options().write(true).open(path).unwrap();
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(epoch_secs);
    file.set_times(fs::FileTimes::new().set_modified(when))
        .unwrap();
}

/// Write a rollout log into `<profile>/sessions/2026/09/21/`.
fn write_rollout(profile: &Path, name: &str, lines: &[String]) -> PathBuf {
    let dir = profile.join("sessions").join("2026").join("09").join("21");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    path
}

// ---------------------------------------------------------------------------
// Signal extraction
// ---------------------------------------------------------------------------

#[test]
fn extracts_both_windows_from_the_captured_event_shape() {
    let text = rollout_line("2026-09-21T10:00:00Z", 42.5, 7.0);
    let snapshot = extract_usage_snapshot(&text, at(0)).unwrap();
    assert_eq!(snapshot.observed_at, at(1_789_984_800)); // 2026-09-21T10:00:00Z
    let primary = snapshot.primary.unwrap();
    assert!((primary.used_fraction - 0.425).abs() < 1e-9);
    assert_eq!(primary.window_minutes, Some(300));
    assert_eq!(primary.resets_at, Some(snapshot.observed_at + Duration::seconds(600)));
    let secondary = snapshot.secondary.unwrap();
    assert!((secondary.used_fraction - 0.07).abs() < 1e-9);
    assert_eq!(secondary.window_minutes, Some(10080));
}

#[test]
fn takes_the_last_reading_and_skips_unparseable_lines() {
    let text = format!(
        "{}\n{{ not json\n{}\n",
        rollout_line("2026-09-21T10:00:00Z", 10.0, 1.0),
        rollout_line("2026-09-21T11:00:00Z", 80.0, 9.0),
    );
    let snapshot = extract_usage_snapshot(&text, at(0)).unwrap();
    assert!((snapshot.primary.unwrap().used_fraction - 0.80).abs() < 1e-9);
}

#[test]
fn nested_info_shape_is_still_found() {
    // The same object one level deeper — the other nesting the CLI has
    // shipped. A fixed-path reader would go blind here; the recursive search
    // must not.
    let text = r#"{"timestamp":"2026-09-21T10:00:00Z","msg":{"type":"token_count","info":{"rate_limits":{"primary":{"used_percent":99.5,"window_minutes":300,"resets_in_seconds":60}}}}}"#;
    let snapshot = extract_usage_snapshot(text, at(0)).unwrap();
    assert!((snapshot.primary.unwrap().used_fraction - 0.995).abs() < 1e-9);
    assert!(snapshot.secondary.is_none());
}

#[test]
fn an_absolute_reset_instant_is_accepted_when_there_is_no_countdown() {
    let text =
        r#"{"rate_limits":{"secondary":{"used_percent":50.0,"resets_at":"2026-09-28T00:00:00Z"}}}"#;
    let snapshot = extract_usage_snapshot(text, at(1_000)).unwrap();
    assert_eq!(
        snapshot.secondary.unwrap().resets_at,
        Some(at(1_790_553_600)) // 2026-09-28T00:00:00Z
    );
}

#[test]
fn a_log_with_no_rate_limits_yields_no_snapshot() {
    let text = r#"{"timestamp":"2026-09-21T10:00:00Z","type":"event_msg","payload":{"type":"agent_message","message":"hello"}}"#;
    assert!(extract_usage_snapshot(text, at(0)).is_none());
}

#[test]
fn a_rate_limits_object_with_no_usable_window_is_not_evidence() {
    let text = r#"{"rate_limits":{"primary":{"window_minutes":300}}}"#;
    assert!(extract_usage_snapshot(text, at(0)).is_none());
}

#[test]
fn latest_usage_snapshot_reads_the_newest_rollout_log() {
    let profile = tempfile::tempdir().unwrap();
    write_rollout(
        profile.path(),
        "rollout-2026-09-21T09-00-00-aaaa.jsonl",
        &[rollout_line("2026-09-21T09:00:00Z", 5.0, 1.0)],
    );
    let newer = write_rollout(
        profile.path(),
        "rollout-2026-09-21T12-00-00-bbbb.jsonl",
        &[rollout_line("2026-09-21T12:00:00Z", 64.0, 3.0)],
    );
    // Make the intended winner unambiguously newest on hosts with coarse
    // mtime resolution.
    set_mtime(&newer, 2_000_000_000);
    let snapshot = latest_usage_snapshot(profile.path()).unwrap();
    assert!((snapshot.primary.unwrap().used_fraction - 0.64).abs() < 1e-9);
}

#[test]
fn a_profile_with_no_sessions_directory_yields_no_snapshot() {
    let profile = tempfile::tempdir().unwrap();
    assert!(latest_usage_snapshot(profile.path()).is_none());
}

#[test]
fn the_probe_never_opens_auth_json() {
    // Defense in depth for the secret-free AC: a credential file sitting in
    // the profile root must be invisible to every surface this module
    // produces.
    let profile = tempfile::tempdir().unwrap();
    fs::write(profile.path().join("auth.json"), "recognizable-secret").unwrap();
    write_rollout(
        profile.path(),
        "rollout-2026-09-21T09-00-00-aaaa.jsonl",
        &[rollout_line("2026-09-21T09:00:00Z", 5.0, 1.0)],
    );
    let snapshot = latest_usage_snapshot(profile.path()).unwrap();
    assert!(!format!("{snapshot:?}").contains("recognizable-secret"));
    let account = descriptor("work", profile.path(), true);
    let row = assess_account(&account, None, Some(&snapshot), at(1_789_984_860));
    assert!(!format!("{:?}", row.to_json()).contains("recognizable-secret"));
}

// ---------------------------------------------------------------------------
// Assessment
// ---------------------------------------------------------------------------

/// A snapshot observed at `observed` with the given live-window percentages.
fn snapshot(observed: i64, primary: f64, secondary: f64) -> UsageSnapshot {
    UsageSnapshot {
        observed_at: at(observed),
        primary: Some(RateLimitWindow {
            used_fraction: primary,
            window_minutes: Some(300),
            resets_at: Some(at(observed) + Duration::seconds(600)),
        }),
        secondary: Some(RateLimitWindow {
            used_fraction: secondary,
            window_minutes: Some(10080),
            resets_at: Some(at(observed) + Duration::seconds(86_400)),
        }),
    }
}

#[test]
fn headroom_reads_available_and_carries_the_five_hour_utilization() {
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    let row = assess_account(&account, None, Some(&snapshot(1_000, 0.2, 0.05)), at(1_100));
    assert_eq!(row.status, "available");
    assert_eq!(row.s5h_utilization, Some(0.2));
    assert_eq!(row.s7d_utilization, Some(0.05));
}

#[test]
fn a_window_at_the_ceiling_reads_exhausted_with_its_reset_horizon() {
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    let row = assess_account(&account, None, Some(&snapshot(1_000, 0.30, 1.0)), at(1_100));
    assert_eq!(row.status, "exhausted");
    // `exhausted` binds to the long window, so the reported horizon is the
    // weekly reset — `check::limit_reset`'s own rule, reused not re-derived.
    assert_eq!(row.limit_reset(), Some(iso(at(1_000) + Duration::seconds(86_400)).as_str()));
}

#[test]
fn a_full_five_hour_window_reads_rate_limited_with_the_five_hour_horizon() {
    // The honesty rule: a full 5h window with weekly headroom is a
    // *recoverable* refusal that clears in minutes, so it must not be
    // reported as `exhausted` — which would advertise the days-out weekly
    // reset as this account's return date.
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    let row = assess_account(&account, None, Some(&snapshot(1_000, 1.0, 0.40)), at(1_100));
    assert_eq!(row.status, "rate_limited");
    assert_eq!(row.limit_reset(), Some(iso(at(1_000) + Duration::seconds(600)).as_str()));
}

#[test]
fn the_hold_a_reading_arms_uses_the_same_horizon_the_row_reports() {
    // One derivation, two consumers: the row's advertised reset and the
    // health hold's deadline can never disagree.
    let full_5h = snapshot(1_000, 1.0, 0.40);
    let (constraint, resets_at) = full_5h.constraint_at(at(1_100)).unwrap();
    assert_eq!(constraint, MeasuredConstraint::RateLimited);
    assert_eq!(resets_at, Some(at(1_000) + Duration::seconds(600)));

    let full_weekly = snapshot(1_000, 0.10, 1.0);
    let (constraint, resets_at) = full_weekly.constraint_at(at(1_100)).unwrap();
    assert_eq!(constraint, MeasuredConstraint::Exhausted);
    assert_eq!(resets_at, Some(at(1_000) + Duration::seconds(86_400)));

    assert!(snapshot(1_000, 0.10, 0.10)
        .constraint_at(at(1_100))
        .is_none());
}

#[test]
fn an_expired_reading_is_discarded_rather_than_carried_forward() {
    // The 2026-09 Claude-side trap (#7420) in Codex form: a week-old 100%
    // must not pin a healthy subscription out of rotation. Both windows'
    // resets are long past `now`, so neither is evidence — and since #8539
    // "no evidence" reports as `unknown` rather than borrowing the word
    // `available`, which this module has nothing to back.
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    let row = assess_account(&account, None, Some(&snapshot(1_000, 1.0, 1.0)), at(900_000));
    assert_eq!(row.status, STATUS_UNKNOWN);
    assert_eq!(row.error.as_deref(), Some(STALE_SNAPSHOT_DETAIL));
    assert_eq!(row.s5h_utilization, None);
    assert_eq!(row.s7d_utilization, None);
    // Still fail-open: nothing holds the account, so it stays dispatchable.
    assert!(has_usable_account(&check::build_report(vec![row])));
}

// ---------------------------------------------------------------------------
// #8539 acceptance box 1: "no snapshot recorded yet" is not "available"
// ---------------------------------------------------------------------------

#[test]
fn an_account_with_no_snapshot_at_all_reads_unknown_not_available() {
    // The exact state behind #8539: an enabled account whose profile has
    // never written a rollout log. Before the fix this rendered as a row of
    // dashes labelled `available` — a fully walled pool that looked healthy.
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    let row = assess_account(&account, None, None, at(1_000));
    assert_eq!(row.status, STATUS_UNKNOWN);
    assert_eq!(row.error.as_deref(), Some(NO_SNAPSHOT_DETAIL));
    assert_eq!(row.s5h_utilization, None);
    assert_eq!(row.s7d_utilization, None);
    assert_eq!(row.limit_reset(), None);
}

#[test]
fn unknown_never_outranks_a_known_good_reading() {
    // The ranking half of acceptance box 1. `unknown` sorts strictly after
    // `available` (a measured reading always wins) and strictly before every
    // known refusal (it is an absence of evidence, not a refusal).
    assert!(check::status_rank(STATUS_UNKNOWN) > check::status_rank("available"));
    assert!(check::status_rank(STATUS_UNKNOWN) < check::status_rank("rate_limited"));
    assert!(check::status_rank(STATUS_UNKNOWN) < check::status_rank("exhausted"));
    assert!(check::status_rank(STATUS_UNKNOWN) < check::status_rank("blocked"));

    let profile = tempfile::tempdir().unwrap();
    let unmeasured =
        assess_account(&descriptor("quiet", profile.path(), true), None, None, at(1_100));
    let measured = assess_account(
        &descriptor("busy", profile.path(), true),
        None,
        Some(&snapshot(1_000, 0.2, 0.05)),
        at(1_100),
    );
    // `build_report` sorts; the measured account must come first.
    let report = check::build_report(vec![unmeasured, measured]);
    assert_eq!(report.accounts[0].name, "busy");
    assert_eq!(report.accounts[0].status, "available");
    assert_eq!(report.accounts[1].name, "quiet");
    assert_eq!(report.accounts[1].status, STATUS_UNKNOWN);
}

#[test]
fn an_all_unknown_table_says_why_rather_than_reading_as_healthy() {
    let profile = tempfile::tempdir().unwrap();
    let report = check::build_report(vec![
        assess_account(&descriptor("a", profile.path(), true), None, None, at(1_000)),
        assess_account(&descriptor("b", profile.path(), true), None, None, at(1_000)),
    ]);
    let table = format_table(&report);
    assert!(table.contains("2 unknown"), "{table}");
    assert!(!table.contains("available"), "{table}");
    assert!(table.contains("NOT a health claim"), "{table}");
    assert!(table.contains("codex exec"), "{table}");
}

#[test]
fn a_disabled_account_is_skipped_and_a_reauth_hold_is_blocked() {
    let profile = tempfile::tempdir().unwrap();
    let disabled = descriptor("off", profile.path(), false);
    assert_eq!(assess_account(&disabled, None, None, at(1_000)).status, "skipped");

    let workspace = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    health::record_probe_at(
        workspace.path(),
        &account.id,
        health::ProbeOutcome::NotLoggedIn,
        "test",
        1_000,
    )
    .unwrap();
    let stored = health::account_health(workspace.path(), &account.id).unwrap();
    let row = assess_account(&account, stored.as_ref(), None, at(1_100));
    assert_eq!(row.status, "blocked");
    assert_eq!(row.error.as_deref(), Some("reauth_required"));
}

#[test]
fn a_recorded_exhaustion_hold_outranks_a_healthy_reading() {
    let workspace = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);
    record_terminal_at(
        workspace.path(),
        &account.id,
        TerminalClassification::TokenExhausted,
        "adapter_v1",
        1_000,
    )
    .unwrap();
    let stored = health::account_health(workspace.path(), &account.id).unwrap();
    let row = assess_account(&account, stored.as_ref(), Some(&snapshot(900, 0.1, 0.1)), at(1_100));
    assert_eq!(row.status, "exhausted");
    assert_eq!(row.error.as_deref(), Some("plan_exhausted"));
    assert!(row.limit_reset().is_some());
}

/// #8539 acceptance box 3, end to end over the two seams that actually run in
/// production: a dispatch refusal naming a horizon becomes a bad-mark that
/// expires at *that* horizon, `accounts check` reports it in the `Resets at`
/// column, and selection skips the account until then.
#[test]
fn a_refusal_horizon_survives_into_the_row_and_out_of_selection() {
    let workspace = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let account = descriptor("work", profile.path(), true);

    // The refusal the CLI printed, rendered from a chosen instant so the
    // assertion does not depend on the host's wall clock or timezone.
    let now = at(1_789_984_860);
    let horizon = now + Duration::hours(30);
    let refusal = format!(
        "ERROR: You've hit your usage limit. Visit \
         https://chatgpt.com/codex/settings/usage to purchase more credits or try again at {}.",
        horizon
            .with_timezone(&chrono::Local)
            .format("%B %-d, %Y %-I:%M %p")
    );
    let log = format!("sweep_id=current\n# LOOM_ACCOUNT name=work\n{refusal}\n");

    let reset_at = crate::tokens_pool::codex_reset::exhaustion_reset_horizon_in(
        &log,
        TerminalClassification::TokenExhausted,
    )
    .expect("the captured refusal wording names a horizon");
    assert_eq!(reset_at, u64::try_from(horizon.timestamp()).unwrap());

    let now_epoch = u64::try_from(now.timestamp()).unwrap();
    health::record_terminal_for_class_with_reset_at(
        workspace.path(),
        &account.id,
        TerminalClassification::TokenExhausted,
        None,
        Some(reset_at),
        "spawn-codex:v1",
        now_epoch,
    )
    .unwrap();

    // The row: exhausted, with the provider's own horizon — not a blind
    // `now + 5h`, which is what it used to show.
    let stored = health::account_health(workspace.path(), &account.id).unwrap();
    let row = assess_account(&account, stored.as_ref(), None, now + Duration::seconds(60));
    assert_eq!(row.status, "exhausted");
    assert_eq!(row.error.as_deref(), Some("plan_exhausted"));
    assert_eq!(row.limit_reset(), Some(iso(horizon).as_str()));
    assert!(format_table(&check::build_report(vec![row])).contains(&iso(horizon)));

    // Selection skips it for the whole hold, and only for the hold. The 5h
    // default cooldown would have readmitted it ~25h early.
    let inventory = [account.clone()];
    let five_hours_on = now_epoch + 5 * 60 * 60 + 1;
    assert!(
        health::select_healthy_at(
            workspace.path(),
            AccountProvider::Codex,
            &inventory,
            five_hours_on
        )
        .is_err(),
        "the provider's horizon, not the default cooldown, governs readmission"
    );
    assert!(health::select_healthy_at(
        workspace.path(),
        AccountProvider::Codex,
        &inventory,
        reset_at + 1
    )
    .is_ok());
}

// ---------------------------------------------------------------------------
// run_check
// ---------------------------------------------------------------------------

fn registry(workspace: &Path, json: &str) {
    fs::create_dir_all(workspace.join(".loom")).unwrap();
    fs::write(workspace.join(".loom").join("accounts.json"), json).unwrap();
}

/// A workspace with two provisioned codex profiles, `alpha` and `beta`.
fn two_account_workspace() -> (tempfile::TempDir, tempfile::TempDir) {
    let workspace = tempfile::tempdir().unwrap();
    let profiles = tempfile::tempdir().unwrap();
    fs::create_dir(profiles.path().join("alpha")).unwrap();
    fs::create_dir(profiles.path().join("beta")).unwrap();
    registry(
        workspace.path(),
        r#"{"version":1,"accounts":[
            {"provider":"codex","name":"alpha","credential_kind":"codex_home","credential_reference":"alpha","enabled":true},
            {"provider":"codex","name":"beta","credential_kind":"codex_home","credential_reference":"beta","enabled":true}
        ]}"#,
    );
    (workspace, profiles)
}

#[test]
#[serial]
fn a_host_with_no_codex_profiles_reports_an_empty_report() {
    let workspace = tempfile::tempdir().unwrap();
    let profiles = tempfile::tempdir().unwrap();
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let (report, effects) =
        run_check(workspace.path(), CheckOptions::default(), at(1_000)).unwrap();
    assert!(report.accounts.is_empty());
    assert_eq!(effects.ranking_written, None);
}

#[test]
#[serial]
fn ranking_mode_writes_the_provider_namespaced_file_in_the_shared_format() {
    let (workspace, profiles) = two_account_workspace();
    write_rollout(
        &profiles.path().join("alpha"),
        "rollout-a.jsonl",
        &[rollout_line("2026-09-21T10:00:00Z", 3.0, 1.0)],
    );
    write_rollout(
        &profiles.path().join("beta"),
        "rollout-b.jsonl",
        &[rollout_line("2026-09-21T10:00:00Z", 100.0, 100.0)],
    );
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let now = at(1_789_984_860); // one minute after the readings above
    let (report, effects) = run_check(
        workspace.path(),
        CheckOptions {
            write_ranking: true,
            live: false,
        },
        now,
    )
    .unwrap();

    assert_eq!(effects.ranking_written, Some(ranking_path(workspace.path())));
    let text = fs::read_to_string(ranking_path(workspace.path())).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    // `available` sorts ahead of `exhausted`, and every row is the shared
    // `name|status|5h_util|limit_reset` shape.
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("alpha|available|0.03"));
    assert!(lines[1].starts_with("beta|exhausted|1.00|"));
    assert_eq!(report.accounts.len(), 2);
    assert_eq!(effects.marked_exhausted, vec!["beta".to_string()]);
    assert!(!text.contains("auth"));
}

#[cfg(unix)]
#[test]
#[serial]
fn ranking_uses_only_account_local_rollouts_for_reports_and_holds() {
    use std::os::unix::fs::symlink;

    let options = CheckOptions {
        write_ranking: true,
        live: false,
    };
    let observed = "2026-09-21T10:00:00Z";
    let now = at(1_789_984_860);
    let now_epoch = u64::try_from(now.timestamp()).unwrap();
    for directory_link in [true, false] {
        let (workspace, profiles) = two_account_workspace();
        let shared = profiles.path().join("shared");
        let borrowed = write_rollout(
            &shared,
            "rollout-borrowed.jsonl",
            &[rollout_line(observed, 100.0, 100.0)],
        );
        let alpha_sessions = profiles.path().join("alpha/sessions");
        if directory_link {
            symlink(shared.join("sessions"), alpha_sessions).unwrap();
        } else {
            fs::create_dir_all(&alpha_sessions).unwrap();
            symlink(&borrowed, alpha_sessions.join("rollout-borrowed.jsonl")).unwrap();
        }
        let beta = profiles.path().join("beta");
        let local =
            write_rollout(&beta, "rollout-local.jsonl", &[rollout_line(observed, 3.0, 0.0)]);
        set_mtime(&local, now_epoch - 60);
        symlink(&borrowed, local.with_file_name("rollout-newer.jsonl")).unwrap();
        let _profile_root =
            crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
        let alpha = AccountId {
            provider: AccountProvider::Codex,
            name: "alpha".into(),
        };

        let (report, effects) = run_check(workspace.path(), options, now).unwrap();
        let alpha_row = report
            .accounts
            .iter()
            .find(|row| row.name == "alpha")
            .unwrap();
        let beta_row = report
            .accounts
            .iter()
            .find(|row| row.name == "beta")
            .unwrap();
        let alpha_json = alpha_row.to_json_at(now);
        assert_eq!(alpha_row.status, STATUS_UNKNOWN, "directory link: {directory_link}");
        assert_eq!(alpha_json.get("5h_utilization"), Some(&serde_json::Value::Null));
        assert_eq!(alpha_json.get("7d_utilization"), Some(&serde_json::Value::Null));
        let table = format_table(&report);
        let alpha_line = table
            .lines()
            .find(|line| line.starts_with("alpha"))
            .unwrap();
        assert_eq!(
            alpha_line.split_whitespace().take(4).collect::<Vec<_>>(),
            ["alpha", "-", "-", STATUS_UNKNOWN]
        );
        assert_eq!(beta_row.status, "available");
        assert_eq!(beta_row.s7d_utilization, Some(0.0));
        assert_eq!(weekly_utilization_at(&beta, now_epoch), Some(0.0));
        assert!(effects.marked_exhausted.is_empty());
        assert!(health::account_health(workspace.path(), &alpha)
            .unwrap()
            .is_none());
        let ranking = fs::read_to_string(ranking_path(workspace.path())).unwrap();
        assert!(ranking.lines().any(|line| line == "alpha|unknown"));

        let until = now_epoch + 3_600;
        health::record_availability_at(
            workspace.path(),
            &alpha,
            AvailabilityOutcome::Exhausted {
                until,
                observed_at: now_epoch - 600,
            },
            AVAILABILITY_PROVENANCE,
            now_epoch - 600,
        )
        .unwrap();
        // Even newer borrowed headroom cannot clear alpha's recorded hold.
        fs::write(&borrowed, rollout_line(observed, 3.0, 5.0)).unwrap();
        let (report, effects) = run_check(workspace.path(), options, now).unwrap();
        let alpha_row = report
            .accounts
            .iter()
            .find(|row| row.name == "alpha")
            .unwrap();
        assert_eq!(alpha_row.status, "exhausted");
        assert_eq!(alpha_row.s7d_utilization, None);
        assert!(effects.cleared.is_empty());
        let stored = health::account_health(workspace.path(), &alpha)
            .unwrap()
            .unwrap();
        assert_eq!(stored.cooldown_until, Some(until));
        let ranking = fs::read_to_string(ranking_path(workspace.path())).unwrap();
        assert!(ranking
            .lines()
            .any(|line| line.starts_with("alpha|exhausted|")));
    }
}

#[test]
#[serial]
fn selection_lands_on_the_healthy_account_after_the_probe_marks_the_other() {
    // AC3: two accounts, one measured at its ceiling — consecutive
    // selections must all land on the healthy one, and neither the refusal
    // nor the choice may involve the Claude pool.
    let (workspace, profiles) = two_account_workspace();
    write_rollout(
        &profiles.path().join("alpha"),
        "rollout-a.jsonl",
        &[rollout_line("2026-09-21T10:00:00Z", 3.0, 1.0)],
    );
    write_rollout(
        &profiles.path().join("beta"),
        "rollout-b.jsonl",
        &[rollout_line("2026-09-21T10:00:00Z", 100.0, 100.0)],
    );
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let now = at(1_789_984_860);
    run_check(
        workspace.path(),
        CheckOptions {
            write_ranking: true,
            live: false,
        },
        now,
    )
    .unwrap();

    let inventory =
        crate::tokens_pool::account_inventory(workspace.path(), AccountProvider::Codex).unwrap();
    let now_epoch = u64::try_from(now.timestamp()).unwrap();
    for _ in 0..4 {
        let chosen = health::select_healthy_at(
            workspace.path(),
            AccountProvider::Codex,
            &inventory,
            now_epoch,
        )
        .unwrap();
        assert_eq!(chosen.id.name, "alpha");
    }
}

#[test]
#[serial]
fn rereading_an_exhausted_rollout_preserves_its_observation_time() {
    let (workspace, profiles) = two_account_workspace();
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let timestamp = "2026-09-21T10:00:00Z";
    let observed = timestamp.parse::<DateTime<Utc>>().unwrap();
    write_rollout(
        &profiles.path().join("alpha"),
        "rollout-a.jsonl",
        &[rollout_line(timestamp, 100.0, 100.0)],
    );
    let options = CheckOptions {
        write_ranking: true,
        live: false,
    };
    let epoch = u64::try_from(observed.timestamp()).unwrap();
    for elapsed in [1, 120] {
        run_check(workspace.path(), options, observed + chrono::Duration::seconds(elapsed))
            .unwrap();
        let holds = health::live_codex_holds(workspace.path(), epoch + 120).unwrap();
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0].learned_at, Some(epoch));
        assert_eq!(holds[0].cooldown_until, epoch + 86400);
    }

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "alpha".into(),
    };
    health::record_availability_at(
        workspace.path(),
        &id,
        AvailabilityOutcome::Available {
            observed_at: epoch + 60,
        },
        "quota",
        epoch + 121,
    )
    .unwrap();
    run_check(workspace.path(), options, observed + chrono::Duration::seconds(122)).unwrap();
    assert!(health::live_codex_holds(workspace.path(), epoch + 122).is_none());
}

#[test]
#[serial]
fn both_accounts_exhausted_produces_the_codex_scoped_refusal() {
    let (workspace, profiles) = two_account_workspace();
    for name in ["alpha", "beta"] {
        write_rollout(
            &profiles.path().join(name),
            "rollout-both.jsonl",
            &[rollout_line("2026-09-21T10:00:00Z", 100.0, 100.0)],
        );
    }
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let now = at(1_789_984_860);
    run_check(
        workspace.path(),
        CheckOptions {
            write_ranking: true,
            live: false,
        },
        now,
    )
    .unwrap();
    let inventory =
        crate::tokens_pool::account_inventory(workspace.path(), AccountProvider::Codex).unwrap();
    let error = health::select_healthy_at(
        workspace.path(),
        AccountProvider::Codex,
        &inventory,
        u64::try_from(now.timestamp()).unwrap(),
    )
    .unwrap_err();
    let rendered = format!("{error:#}");
    assert!(rendered.contains("Codex"), "{rendered}");
    assert!(!rendered.contains(".loom/tokens"), "{rendered}");
}

#[test]
#[serial]
fn a_bare_check_writes_nothing() {
    let (workspace, profiles) = two_account_workspace();
    write_rollout(
        &profiles.path().join("beta"),
        "rollout-b.jsonl",
        &[rollout_line("2026-09-21T10:00:00Z", 100.0, 100.0)],
    );
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let (report, effects) =
        run_check(workspace.path(), CheckOptions::default(), at(1_789_984_860)).unwrap();
    assert_eq!(report.accounts.len(), 2);
    assert!(effects.marked_exhausted.is_empty());
    assert!(!ranking_path(workspace.path()).exists());
    assert!(!workspace.path().join(".loom/account-health.json").exists());
}

// ---------------------------------------------------------------------------
// Health feedback contract
// ---------------------------------------------------------------------------

#[test]
fn a_newer_headroom_reading_releases_a_probe_written_hold() {
    let workspace = tempfile::tempdir().unwrap();
    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "work".into(),
    };
    health::record_availability_at(
        workspace.path(),
        &id,
        AvailabilityOutcome::Exhausted {
            until: 5_000,
            observed_at: 1_000,
        },
        AVAILABILITY_PROVENANCE,
        1_000,
    )
    .unwrap();
    let effect = health::record_availability_at(
        workspace.path(),
        &id,
        AvailabilityOutcome::Available { observed_at: 2_000 },
        AVAILABILITY_PROVENANCE,
        2_100,
    )
    .unwrap();
    assert_eq!(effect, health::AvailabilityEffect::ClearedExhaustionHold);
    let stored = health::account_health(workspace.path(), &id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.cooldown_until, None);
}

#[test]
fn a_stale_headroom_reading_never_releases_a_newer_hold() {
    let workspace = tempfile::tempdir().unwrap();
    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "work".into(),
    };
    record_terminal_at(
        workspace.path(),
        &id,
        TerminalClassification::TokenExhausted,
        "adapter_v1",
        2_000,
    )
    .unwrap();
    let effect = health::record_availability_at(
        workspace.path(),
        &id,
        AvailabilityOutcome::Available { observed_at: 1_000 },
        AVAILABILITY_PROVENANCE,
        2_100,
    )
    .unwrap();
    assert_eq!(effect, health::AvailabilityEffect::Unchanged);
    let stored = health::account_health(workspace.path(), &id)
        .unwrap()
        .unwrap();
    assert!(stored.cooldown_until.is_some_and(|until| until > 2_000));
}

#[test]
fn an_availability_reading_never_shortens_an_existing_hold_or_clears_a_reauth_one() {
    let workspace = tempfile::tempdir().unwrap();
    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "work".into(),
    };
    health::record_availability_at(
        workspace.path(),
        &id,
        AvailabilityOutcome::Exhausted {
            until: 9_000,
            observed_at: 1_000,
        },
        AVAILABILITY_PROVENANCE,
        1_000,
    )
    .unwrap();
    health::record_availability_at(
        workspace.path(),
        &id,
        AvailabilityOutcome::Exhausted {
            until: 3_000,
            observed_at: 1_100,
        },
        AVAILABILITY_PROVENANCE,
        1_100,
    )
    .unwrap();
    let stored = health::account_health(workspace.path(), &id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.cooldown_until, Some(9_000));

    let reauth = AccountId {
        provider: AccountProvider::Codex,
        name: "dead".into(),
    };
    health::record_probe_at(
        workspace.path(),
        &reauth,
        health::ProbeOutcome::NotLoggedIn,
        "test",
        1_000,
    )
    .unwrap();
    let effect = health::record_availability_at(
        workspace.path(),
        &reauth,
        AvailabilityOutcome::Available { observed_at: 2_000 },
        AVAILABILITY_PROVENANCE,
        2_100,
    )
    .unwrap();
    assert_eq!(effect, health::AvailabilityEffect::Unchanged);
    let stored = health::account_health(workspace.path(), &reauth)
        .unwrap()
        .unwrap();
    assert_eq!(stored.reason, health::HealthReason::ReauthRequired);
}

#[test]
fn ranking_file_state_reports_absence_then_presence() {
    let workspace = tempfile::tempdir().unwrap();
    assert_eq!(ranking_file_state(workspace.path()), (false, None));
    fs::create_dir_all(workspace.path().join(".loom")).unwrap();
    fs::write(ranking_path(workspace.path()), "work|available\n").unwrap();
    let (present, age) = ranking_file_state(workspace.path());
    assert!(present);
    assert!(age.unwrap() < 60);
}

// ---------------------------------------------------------------------------
// #8963: snapshot parsing of the codex-cli 0.156 shape
// ---------------------------------------------------------------------------

/// A real codex-cli 0.156 `token_count` line (identity removed): the weekly
/// window as `primary`, `secondary: null`, and an integer-epoch `resets_at`.
const CLI_0156_LINE: &str = r#"{"timestamp":"2026-09-23T16:56:22.026Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":43.0,"window_minutes":10080,"resets_at":1790713159},"secondary":null,"plan_type":"pro"}}}"#;

#[test]
fn a_weekly_primary_snapshot_is_the_long_window_with_its_integer_reset() {
    let fallback = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let snap = extract_usage_snapshot(CLI_0156_LINE, fallback).expect("snapshot");
    assert!(snap.primary.is_none(), "a 10080-minute window is not the 5h slot (#8963)");
    let weekly = snap.secondary.expect("weekly window");
    assert!((weekly.used_fraction - 0.43).abs() < 1e-9);
    assert_eq!(
        weekly.resets_at,
        Utc.timestamp_opt(1_790_713_159, 0).single(),
        "an integer-epoch resets_at is parsed, not dropped (#8963)"
    );
    // With a known reset the window stops being live once it passes, so a
    // week-old 100% can no longer pin an account.
    assert!(!weekly.is_live_at(Utc.timestamp_opt(1_790_713_160, 0).unwrap()));
}

#[test]
fn a_newest_rollout_without_rate_limits_does_not_hide_an_older_snapshot() {
    let profile = tempfile::tempdir().unwrap();
    let day = profile.path().join("sessions/2026/09/23");
    fs::create_dir_all(&day).unwrap();
    let older = day.join("rollout-2026-09-23T16-55-50-a.jsonl");
    fs::write(&older, format!("{CLI_0156_LINE}\n")).unwrap();
    // A newer session that ended before its first model turn.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let newer = day.join("rollout-2026-09-23T17-00-00-b.jsonl");
    fs::write(&newer, "{\"type\":\"session_meta\",\"payload\":{}}\n").unwrap();
    let snap = latest_usage_snapshot(profile.path()).expect("the older snapshot is found (#8963)");
    assert!(snap.secondary.is_some());
}

#[test]
fn slot_by_duration_keeps_the_position_of_a_window_with_no_stated_length() {
    let w = |fraction: f64| RateLimitWindow {
        used_fraction: fraction,
        window_minutes: None,
        resets_at: None,
    };
    let (short, long) = slot_by_duration(Some(w(0.1)), Some(w(0.2)));
    assert_eq!(short.map(|w| w.used_fraction), Some(0.1));
    assert_eq!(long.map(|w| w.used_fraction), Some(0.2));
}

// ---------------------------------------------------------------------------
// --live reset credits (#16308)
// ---------------------------------------------------------------------------

/// A live transport that answers each host-managed profile with its own
/// app-server reply, and refuses the container seam.
struct HostReplies(std::collections::HashMap<String, String>);

impl crate::tokens_pool::codex_probe::ProbeTransport for HostReplies {
    fn host_program(
        &self,
        profile: &Path,
        _: &str,
    ) -> Result<crate::tokens_pool::session_lifecycle::ExecOutput> {
        let name = profile.file_name().and_then(|n| n.to_str()).unwrap();
        Ok(crate::tokens_pool::session_lifecycle::ExecOutput {
            success: true,
            unavailable: false,
            timed_out: false,
            exit_code: Some(0),
            output: self.0[name].clone(),
        })
    }

    fn container_program(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<crate::tokens_pool::session_lifecycle::ExecOutput>> {
        panic!("a host-managed profile is probed on the host")
    }
}

/// A live reply: an authenticated account, then an id-3 reply whose `result`
/// is `result` — the shape codex-cli 0.171.0 answers, with
/// `rateLimitResetCredits` beside `rateLimits` (#16308).
fn live_reply(result: &str) -> String {
    format!(
        "{{\"id\":2,\"result\":{{\"account\":{{\"type\":\"chatgpt\"}}}}}}\n\
         {{\"id\":3,\"result\":{result}}}\n"
    )
}

/// A used 5 h window resetting after the tests' `now`, as a live `result`;
/// `reset_credits` is appended beside `rateLimits` where the CLI puts it.
fn measured_result(reset_credits: &str) -> String {
    format!(
        r#"{{"rateLimits":{{"primary":{{"usedPercent":10,"windowDurationMins":300,"resetsAt":1798264504}}}}{reset_credits}}}"#
    )
}

/// `accounts check --live --json`'s account rows, by name.
fn live_rows(
    workspace: &Path,
    profiles: &Path,
    replies: &[(&str, String)],
) -> serde_json::Map<String, serde_json::Value> {
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles);
    let transport = HostReplies(
        replies
            .iter()
            .map(|(name, reply)| ((*name).to_string(), reply.clone()))
            .collect(),
    );
    let now = at(1_789_984_860);
    let (report, _) = run_check_with(
        workspace,
        CheckOptions {
            live: true,
            ..CheckOptions::default()
        },
        now,
        &transport,
    )
    .unwrap();
    report.to_json_at(now)["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["name"].as_str().unwrap().to_string(), row.clone()))
        .collect()
}

#[test]
#[serial]
fn a_live_check_reports_each_accounts_reset_credits_and_earliest_expiry() {
    let (workspace, profiles) = two_account_workspace();
    // alpha: two available credits, the later one listed first.
    const EXPIRES: i64 = 1_798_264_504;
    let alpha = live_reply(&measured_result(&format!(
        r#","rateLimitResetCredits":{{"availableCount":2,"credits":[{{"id":"c-secret-1","status":"available","expiresAt":{},"title":"Full reset","description":"private text"}},{{"id":"c-secret-2","status":"available","expiresAt":{}}}]}}"#,
        EXPIRES + 90_000,
        EXPIRES
    )));
    // beta: no credit available — a measured zero, so no expiry.
    let beta = live_reply(&measured_result(
        r#","rateLimitResetCredits":{"availableCount":0,"credits":[]}"#,
    ));
    let rows = live_rows(workspace.path(), profiles.path(), &[("alpha", alpha), ("beta", beta)]);
    assert_eq!(rows["alpha"]["status"], "available");
    assert_eq!(rows["alpha"]["reset_credits"], serde_json::json!(2));
    assert_eq!(rows["alpha"]["reset_credit_expires_at"], serde_json::json!(EXPIRES));
    assert_eq!(rows["beta"]["reset_credits"], serde_json::json!(0));
    assert!(rows["beta"].get("reset_credit_expires_at").is_none());
    // The credits' own details never reach the output.
    let text = serde_json::Value::Object(rows).to_string();
    for private in ["secret", "Full reset", "private text"] {
        assert!(!text.contains(private), "{text}");
    }
}

#[test]
#[serial]
fn reset_credit_keys_are_absent_when_unknown_and_on_the_rollout_path() {
    let (workspace, profiles) = two_account_workspace();
    // alpha: an older CLI whose reply carries no `rateLimitResetCredits`.
    let older_cli = live_reply(&measured_result(""));
    // beta: signed out, so the limits read errors and nothing is known.
    let signed_out =
        "{\"id\":2,\"result\":{\"account\":null}}\n{\"id\":3,\"error\":{\"code\":-32600}}\n"
            .to_string();
    let rows =
        live_rows(workspace.path(), profiles.path(), &[("alpha", older_cli), ("beta", signed_out)]);
    assert_eq!(rows["alpha"]["status"], "available");
    assert_eq!(rows["beta"]["status"], STATUS_UNKNOWN);
    for row in rows.values() {
        assert!(row.get("reset_credits").is_none(), "{row}");
        assert!(row.get("reset_credit_expires_at").is_none(), "{row}");
    }
    // The rollout path has no credit data: the keys stay absent, not `0`.
    write_rollout(
        &profiles.path().join("alpha"),
        "rollout-a.jsonl",
        &[rollout_line("2026-09-21T10:00:00Z", 3.0, 1.0)],
    );
    let _profile_root = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let now = at(1_789_984_860);
    let (report, _) = run_check_with(
        workspace.path(),
        CheckOptions::default(),
        now,
        &HostReplies(std::collections::HashMap::new()),
    )
    .unwrap();
    let json = report.to_json_at(now);
    assert_eq!(json["accounts"][0]["name"], "alpha");
    assert_eq!(json["accounts"][0]["status"], "available");
    for row in json["accounts"].as_array().unwrap() {
        assert!(row.get("reset_credits").is_none(), "{row}");
        assert!(row.get("reset_credit_expires_at").is_none(), "{row}");
    }
}

#[test]
fn snapshot_cursor_reads_only_appended_bytes_skips_unchanged_and_resets_on_truncation() {
    use std::io::Write as _;

    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("alpha");
    let first_line = rollout_line("2026-09-21T10:00:00Z", 15.0, 4.0);
    let path = write_rollout(&profile, "rollout-cursor.jsonl", std::slice::from_ref(&first_line));
    let initial_len = std::fs::metadata(&path).unwrap().len();
    let mtime = at(1_789_984_800);
    let cache = Mutex::new(SnapshotCursorCache::default());

    // 1. First read populates the cursor.
    let s1 = snapshot_for_rollout_in(&cache, &path, mtime).unwrap();
    assert!((s1.primary.unwrap().used_fraction - 0.15).abs() < 1e-9);
    {
        let guard = cache.lock().unwrap();
        assert_eq!(guard.opens, 1);
        assert_eq!(guard.payload_bytes, initial_len);
    }

    // 2. Unchanged file: never opened (chmod 000 + open count check).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let s_unchanged = snapshot_for_rollout_in(&cache, &path, mtime).unwrap();
    assert_eq!(s_unchanged, s1);
    assert_eq!(cache.lock().unwrap().opens, 1, "unchanged rollout must not be opened");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    // An appended noise line preserves the snapshot. Only its payload is parsed.
    let noise = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\"}}\n";
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(noise.as_bytes()).unwrap();
    }
    let s_after_noise = snapshot_for_rollout_in(&cache, &path, mtime).unwrap();
    assert_eq!(s_after_noise, s1);
    {
        let guard = cache.lock().unwrap();
        assert_eq!(guard.opens, 2);
        assert_eq!(guard.payload_bytes, initial_len + noise.len() as u64);
    }

    // An appended rate_limits line updates the snapshot and matches a full parse.
    let second_line = rollout_line("2026-09-21T11:00:00Z", 62.5, 9.0);
    let second_bytes = format!("{second_line}\n");
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(second_bytes.as_bytes()).unwrap();
    }
    let s_after_append = snapshot_for_rollout_in(&cache, &path, mtime).unwrap();
    let full_text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(s_after_append, extract_usage_snapshot(&full_text, mtime).unwrap());
    assert!((s_after_append.primary.unwrap().used_fraction - 0.625).abs() < 1e-9);
    {
        let guard = cache.lock().unwrap();
        assert_eq!(guard.opens, 3);
        assert_eq!(
            guard.payload_bytes,
            initial_len + noise.len() as u64 + second_bytes.len() as u64
        );
    }

    // 4. Truncated file (size < cursor): resets and re-reads from byte 0.
    let shorter = format!("{}\n", rollout_line("2026-09-21T12:00:00Z", 5.0, 1.0));
    assert!((shorter.len() as u64) < std::fs::metadata(&path).unwrap().len());
    std::fs::write(&path, &shorter).unwrap();
    let s_after_trunc = snapshot_for_rollout_in(&cache, &path, mtime).unwrap();
    assert_eq!(s_after_trunc, extract_usage_snapshot(&shorter, mtime).unwrap());
    assert!((s_after_trunc.primary.unwrap().used_fraction - 0.05).abs() < 1e-9);
    assert_eq!(cache.lock().unwrap().opens, 4);
}

#[test]
fn longer_rewrites_replace_or_clear_the_cached_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let line = rollout_line("2026-09-21T10:00:00Z", 15.0, 4.0);
    let path = write_rollout(tmp.path(), "rollout-rewrite.jsonl", std::slice::from_ref(&line));
    let cache = Mutex::new(SnapshotCursorCache::default());
    let mtime = at(1_789_984_800);
    assert!(snapshot_for_rollout_in(&cache, &path, mtime).is_some());

    // Changing 4% to 49% grows the same file by one byte.
    let updated = rollout_line("2026-09-21T10:00:00Z", 15.0, 49.0);
    fs::write(&path, format!("{updated}\n")).unwrap();
    let expected = extract_usage_snapshot(&updated, mtime).unwrap();
    assert_eq!(snapshot_for_rollout_in(&cache, &path, mtime), Some(expected));

    // The next, still longer rewrite contains no reading at all.
    let replacement = format!(r#"{{"message":"{}"}}"#, "x".repeat(updated.len()));
    fs::write(&path, format!("{replacement}\n")).unwrap();
    assert_eq!(snapshot_for_rollout_in(&cache, &path, mtime), None);
    assert_eq!(snapshot_for_rollout_in(&cache, &path, mtime), None);
    assert_eq!(cache.lock().unwrap().opens, 3);
}

#[test]
fn rewrite_before_unchanged_padding_refreshes_weekly_selection() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path();
    let ts = "2026-09-21T10:00:00Z";
    let padding = format!(r#"{{"message":"{}"}}"#, "x".repeat(100));
    let path = write_rollout(
        profile,
        "rollout-padded.jsonl",
        &[rollout_line(ts, 0., 14.), padding.clone()],
    );
    let now = 1_789_984_800;
    assert_eq!(weekly_utilization_at(profile, now), Some(0.14));
    fs::write(path, format!("{}\n{padding}\n{{}}\n", rollout_line(ts, 0., 94.))).unwrap();
    assert_eq!(weekly_utilization_at(profile, now), Some(0.94));
}

#[test]
fn weekly_reading_expires_at_the_tail_cut_for_large_and_small_appends() {
    use std::io::Write as _;
    for chunks in [1, 9] {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path();
        let ts = "2026-09-21T10:00:00Z";
        let now = 1_789_984_800;
        let older = write_rollout(profile, "rollout-older.jsonl", &[rollout_line(ts, 0., 36.)]);
        set_mtime(&older, now - 60);
        let newer = write_rollout(profile, "rollout-newer.jsonl", &[rollout_line(ts, 0., 14.)]);
        let mut f = fs::OpenOptions::new().append(true).open(newer).unwrap();
        assert_eq!(weekly_utilization_at(profile, now), Some(0.14));
        let noise = "{}\n".repeat(90_000 / chunks);
        for _ in 0..chunks {
            f.write_all(noise.as_bytes()).unwrap();
            let expected = if f.metadata().unwrap().len() > MAX_TAIL_BYTES {
                0.36
            } else {
                0.14
            };
            assert_eq!(weekly_utilization_at(profile, now), Some(expected));
        }
    }
}

#[test]
fn growing_rollout_refreshes_a_reading_timed_by_the_file() {
    use std::io::Write as _;
    let tmp = tempfile::tempdir().unwrap();
    let epoch = 1_789_984_800;
    let line = rollout_line("no timestamp", 2., 14.);
    let path = write_rollout(tmp.path(), "rollout-mtime.jsonl", &[line]);
    set_mtime(&path, epoch);
    let before = latest_usage_snapshot(tmp.path()).unwrap();
    assert_eq!(before.observed_at, at(epoch as i64));
    writeln!(fs::OpenOptions::new().append(true).open(&path).unwrap(), "{{}}").unwrap();
    set_mtime(&path, epoch + 60);
    let after = latest_usage_snapshot(tmp.path()).unwrap();
    assert_eq!(
        after,
        extract_usage_snapshot(&fs::read_to_string(path).unwrap(), at(epoch as i64 + 60)).unwrap()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn append_io_includes_cursor_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let line = rollout_line("2026-09-21T10:00:00Z", 15., 4.);
    let path = write_rollout(tmp.path(), "rollout-sample.jsonl", &[line]);
    let cache = Mutex::new(SnapshotCursorCache::default());
    crate::observability::ops::quota::tail::assert_bounded_append_io(&path, || {
        assert!(snapshot_for_rollout_in(&cache, &path, at(1_789_984_800)).is_some());
    });
}
