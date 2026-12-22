//! The crew side of a burst (#17558) under a controlled clock: what a
//! captain's answer does to the overlay in force, what ends it, and who sees
//! it change.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, TimeZone as _, Utc};
use serde_json::json;
use tempfile::TempDir;

use super::*;

/// `09:00` UTC on the test day.
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 9, 0, 0).unwrap()
}

fn state(id: &str, until: DateTime<Utc>) -> BurstState {
    BurstState {
        interval: id.to_string(),
        until,
        overlay: json!({"autonomous": {"modelFallback": {"enabled": true}}}),
    }
}

/// A scoped workspace with the burst clock pinned to `start()`.
fn workspace() -> (TempDir, TestScope, ClockPin) {
    let root = TempDir::new().unwrap();
    let scope = TestScope::enabled(root.path());
    let pin = pin_now(start());
    (root, scope, pin)
}

#[test]
fn an_answer_puts_the_overlay_in_force_and_one_without_it_ends_it() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    let before = generation();
    assert_eq!(current_for(root), None, "a restarted daemon begins with none");
    assert!(!apply(root, None), "nothing was in force to end");

    let burst = state("20261221T090000Z-1", start() + ChronoDuration::hours(1));
    assert!(apply(root, Some(burst.clone())));
    assert_eq!(current_for(root).as_deref(), Some(&burst));
    assert!(generation() > before, "the config cache keys on the change");
    let at_force = generation();

    // The same answer again confirms and changes nothing.
    assert!(!apply(root, Some(burst.clone())));
    assert_eq!(generation(), at_force);

    // No burst running, or a captain from before #17558: both say `None`.
    assert!(apply(root, None));
    assert_eq!(current_for(root), None);
    assert!(generation() > at_force);
    assert!(!apply(root, None));
}

/// Write `fleet` as the host-local tier of the workspace at `root`.
fn declare_fleet(root: &Path, fleet: &serde_json::Value) {
    let local = root.join(crate::config_resolver::LOCAL_CONFIG_REL);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(local, json!({ "fleet": fleet }).to_string()).unwrap();
}

/// A workspace under `root` whose first resolution happens after its fleet
/// declaration (if any) is written, so each state is read from a cold cache.
fn managed(root: &Path, name: &str, fleet: Option<serde_json::Value>) -> std::path::PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(fleet) = fleet {
        declare_fleet(&dir, &fleet);
    }
    dir
}

/// What the overlay changes, as the workspace's effective config shows it.
fn burst_visible(root: &Path) -> bool {
    let effective = crate::config_resolver::resolve_effective_config(root);
    crate::config_resolver::get_path(&effective, "autonomous.modelFallback.enabled")
        == Some(&json!(true))
}

/// Every scope test reads workspace config: empty the machine tier
/// (`LOOM_CONFIG_DEFAULTS_FILE`) so a fleet host's own cannot decide it. The
/// scope check itself reads no environment, so an exported `LOOM_FLEET_REPO`
/// (B4) cannot either.
fn hermetic() -> crate::env_test_support::EnvGuard {
    crate::env_test_support::EnvGuard::set(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "")
}

/// A burst that raises the role runner's concurrency, as the Judge's probe did.
fn concurrency_burst() -> BurstState {
    BurstState {
        interval: "i-1".into(),
        until: start() + ChronoDuration::hours(1),
        overlay: json!({"autonomous": {"roleRunner": {"maxConcurrent": 8}}}),
    }
}

fn max_concurrent(root: &Path) -> Option<serde_json::Value> {
    let effective = crate::config_resolver::resolve_effective_config(root);
    crate::config_resolver::get_path(&effective, "autonomous.roleRunner.maxConcurrent").cloned()
}

/// An issue worktree of the workspace at `root`.
fn worktree(root: &Path) -> std::path::PathBuf {
    let dir = root.join(".loom").join("worktrees").join("issue-1");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The dispatch root's burst covers the workspaces of the dispatching fleet,
/// and only those (#17558), through the production scope check in
/// `current_for`. Every candidate except `unmanaged` is in the cached roster;
/// of those, one declaring no store and one declaring the same store at the
/// same ref are covered, while a second fleet, the same store at another ref,
/// and an unusable declaration keep their baseline. Each state is read cold,
/// so "same fleet" and "no store" cannot pass for each other, and the edits at
/// the end are read warm.
#[test]
#[serial_test::serial(loom_config_env)]
fn a_burst_only_applies_to_workspaces_of_the_dispatching_fleet() {
    let _env = hermetic();
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    declare_fleet(root, &json!({"repo": "example/first"}));
    let unbound = managed(root, "unbound", None);
    let same = managed(root, "same", Some(json!({"repo": "example/first", "ref": "main"})));
    let other = managed(root, "other", Some(json!({"repo": "example/second"})));
    let other_ref =
        managed(root, "other-ref", Some(json!({"repo": "example/first", "ref": "next"})));
    let unusable = managed(root, "unusable", Some(json!({"repo": "not a store"})));
    let unmanaged = managed(root, "unmanaged", None);
    let roster = vec![
        unbound.clone(),
        same.clone(),
        other.clone(),
        other_ref.clone(),
        unusable.clone(),
    ];
    record_roster(root, Some(roster));

    for dir in [
        root,
        &*unbound,
        &*same,
        &*other,
        &*other_ref,
        &*unusable,
        &*unmanaged,
    ] {
        assert!(!burst_visible(dir), "baseline before the burst: {}", dir.display());
    }
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));

    assert!(current_for(root).is_some(), "the dispatch root is the burst's own");
    assert!(current_for(&unbound).is_some(), "a roster member declaring no store");
    assert!(current_for(&same).is_some(), "the same store at the same ref");
    assert_eq!(current_for(&other), None, "a second fleet keeps its baseline");
    assert_eq!(current_for(&other_ref), None, "the same store at another ref");
    assert_eq!(current_for(&unusable), None, "an undeterminable fleet gets none");
    assert_eq!(current_for(&unmanaged), None, "not in the roster: not the fleet's");
    for dir in [root, &*unbound, &*same] {
        assert!(burst_visible(dir), "in force for {}", dir.display());
    }
    for dir in [&*other, &*other_ref, &*unusable, &*unmanaged] {
        assert!(!burst_visible(dir), "baseline kept for {}", dir.display());
    }

    // Warm cache: pointing a covered workspace at the other fleet is seen on
    // the next read, and so is pointing it back.
    declare_fleet(&same, &json!({"repo": "example/second", "ref": "main"}));
    assert_eq!(current_for(&same), None);
    assert!(!burst_visible(&same));
    declare_fleet(&same, &json!({"repo": "example/first"}));
    assert!(current_for(&same).is_some());
    assert!(burst_visible(&same));
    assert!(current_for(root).is_some(), "the first fleet retains the burst");
}

/// B5, the Judge's probe: the dispatch root declares `example/first`, and a
/// sibling workspace the roster does not manage declares nothing. Only the
/// roster's workspaces (and their issue worktrees) see the overlay's
/// `maxConcurrent: 8`; the unmanaged sibling and its worktree keep baseline.
#[test]
#[serial_test::serial(loom_config_env)]
fn an_unmanaged_workspace_declaring_nothing_keeps_its_baseline() {
    let _env = hermetic();
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    declare_fleet(root, &json!({"repo": "example/first"}));
    let member = managed(root, "member", None);
    let unmanaged = managed(root, "unmanaged", None);
    record_roster(root, Some(vec![member.clone()]));
    assert!(apply(root, Some(concurrency_burst())));

    assert_eq!(max_concurrent(root), Some(json!(8)));
    assert_eq!(max_concurrent(&member), Some(json!(8)));
    assert_eq!(max_concurrent(&worktree(&member)), Some(json!(8)));
    assert_eq!(max_concurrent(&worktree(root)), Some(json!(8)));
    assert_eq!(current_for(&unmanaged), None);
    assert_eq!(max_concurrent(&unmanaged), None, "the probe saw 8 here");
    assert_eq!(max_concurrent(&worktree(&unmanaged)), None);
}

/// With no roster recorded (a crew without a fleet store, or before its first
/// roster pass), only the dispatch root is covered. A roster recorded for
/// another workspace proves nothing for this one, and a failed pass that
/// forgets the roster returns every other workspace to baseline.
#[test]
#[serial_test::serial(loom_config_env)]
fn with_no_roster_only_the_dispatch_root_is_covered() {
    let _env = hermetic();
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    let sibling = managed(root, "sibling", None);
    assert!(apply(root, Some(concurrency_burst())));

    assert_eq!(max_concurrent(root), Some(json!(8)));
    assert_eq!(max_concurrent(&worktree(root)), Some(json!(8)));
    assert_eq!(current_for(&sibling), None, "no roster: no membership proof");
    assert_eq!(max_concurrent(&sibling), None);

    record_roster(&sibling, Some(vec![sibling.clone()]));
    assert_eq!(current_for(&sibling), None, "a roster synced for another workspace");

    let before = generation();
    record_roster(root, Some(vec![sibling.clone()]));
    assert!(generation() > before, "cadence subscribers follow a membership change");
    assert_eq!(max_concurrent(&sibling), Some(json!(8)));

    record_roster(root, None);
    assert_eq!(current_for(&sibling), None, "a failed roster pass forgets it");
    assert_eq!(max_concurrent(&sibling), None);
    assert_eq!(max_concurrent(root), Some(json!(8)), "the dispatch root keeps its burst");
}

/// A malformed `local.json` reads as declaring nothing, so it must not be
/// what admits a workspace: an unmanaged one with a corrupt host-local tier
/// stays at baseline (the Judge's non-blocking note 1).
#[test]
#[serial_test::serial(loom_config_env)]
fn a_corrupt_local_config_on_an_unmanaged_workspace_is_not_covered() {
    let _env = hermetic();
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    declare_fleet(root, &json!({"repo": "example/first"}));
    let member = managed(root, "member", None);
    let corrupt = managed(root, "corrupt", None);
    let local = corrupt.join(crate::config_resolver::LOCAL_CONFIG_REL);
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    std::fs::write(&local, r#"{"fleet": {"repo": "example/second"}"#).unwrap();
    record_roster(root, Some(vec![member.clone()]));
    assert!(apply(root, Some(concurrency_burst())));

    assert_eq!(max_concurrent(&member), Some(json!(8)));
    assert_eq!(current_for(&corrupt), None);
    assert_eq!(max_concurrent(&corrupt), None);
}

/// The scope rule itself, over roster membership and every combination of
/// declared identities.
#[test]
fn burst_scope_is_decided_by_membership_and_the_two_declared_fleets() {
    let at = |repo: &str, reference: &str| {
        anyhow::Ok(Some(crate::fleet_store::StoreLocation {
            repo: repo.into(),
            reference: reference.into(),
        }))
    };
    let unbound = || anyhow::Ok(None);
    let unusable = || Err(anyhow::anyhow!("not OWNER/REPO"));

    // Not a roster member: never covered, whatever either side declares.
    assert!(!burst_covers(false, &at("a/b", "main"), &unbound()));
    assert!(!burst_covers(false, &unbound(), &unbound()));
    assert!(!burst_covers(false, &at("a/b", "main"), &at("a/b", "main")));
    // A member declaring no store is covered whatever the dispatch root declares.
    assert!(burst_covers(true, &at("a/b", "main"), &unbound()));
    assert!(burst_covers(true, &unbound(), &unbound()));
    assert!(burst_covers(true, &unusable(), &unbound()));
    // A member declaring a store needs the dispatch root's identical one.
    assert!(burst_covers(true, &at("a/b", "main"), &at("a/b", "main")));
    assert!(!burst_covers(true, &at("a/b", "main"), &at("a/c", "main")));
    assert!(!burst_covers(true, &at("a/b", "main"), &at("a/b", "next")));
    assert!(!burst_covers(true, &unbound(), &at("a/b", "main")));
    assert!(!burst_covers(true, &unusable(), &at("a/b", "main")));
    // An undeterminable workspace fleet is never covered.
    assert!(!burst_covers(true, &at("a/b", "main"), &unusable()));
    assert!(!burst_covers(true, &unbound(), &unusable()));
}

#[test]
fn an_overlay_whose_deadline_passed_or_that_is_not_an_object_is_none() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    // The worker's clock is already past the deadline the captain named.
    assert!(!apply(root, Some(state("i-1", start()))));
    assert!(!apply(root, Some(state("i-1", start() - ChronoDuration::seconds(1)))));
    assert_eq!(current_for(root), None);

    // An overlay that is not an object would replace the whole tree under a
    // deep merge: it is refused, never applied.
    let scalar = BurstState {
        interval: "i-2".into(),
        until: start() + ChronoDuration::hours(1),
        overlay: json!("strong"),
    };
    assert!(!apply(root, Some(scalar)));
    assert_eq!(current_for(root), None);
}

#[test]
fn a_failed_contact_sets_the_overlay_aside_until_an_answer_confirms_one() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    assert!(!contact_failed(root), "nothing was in force");

    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    assert!(contact_failed(root));
    assert_eq!(current_for(root), None, "a missed answer never keeps it active");
    assert!(!contact_failed(root));

    // The next answer that carries the burst puts it back.
    assert!(apply(root, Some(state("i-1", start() + ChronoDuration::hours(1)))));
    assert!(current_for(root).is_some());
}

/// The acceptance the issue names: at the worker's own `now >= until` new
/// work uses the baseline even with a warm cache and no further reply — the
/// read itself lapses the overlay, whatever became of the captain.
#[test]
fn the_overlay_lapses_on_read_at_its_deadline_with_no_further_reply() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    let armed = generation();

    set_now(start() + ChronoDuration::hours(1) - ChronoDuration::seconds(1));
    assert!(current_for(root).is_some(), "the last second is still the burst");

    set_now(start() + ChronoDuration::hours(1));
    assert_eq!(current_for(root), None, "at exactly `until` it is over");
    assert!(generation() > armed, "the config cache must not keep serving it");
    assert_eq!(current_for(root), None, "and it stays over");
}

#[tokio::test]
async fn subscribers_see_every_change() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    let mut changes = subscribe();
    assert!(!apply(root, None), "nothing changed, nothing to publish");
    assert!(!changes.has_changed().unwrap(), "no change since subscribing");

    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    assert!(changes.has_changed().unwrap());
    assert!(changes.changed().await.is_ok());
    assert!(!changes.has_changed().unwrap(), "seen");

    assert!(contact_failed(root));
    assert!(changes.changed().await.is_ok());
}

/// A deadline is kept by a timer too, not only by the next read: the
/// cadence of a role loop that is asleep returns at `until`.
#[tokio::test(start_paused = true)]
async fn the_deadline_ends_the_overlay_on_the_instant_with_no_further_reply() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    let armed = generation();

    tokio::time::sleep(Duration::from_secs(3599)).await;
    assert!(current_for(root).is_some(), "the last second is still the burst");
    assert_eq!(generation(), armed);

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(current_for(root), None, "the timer lapsed it at `until`");
    assert!(generation() > armed);
}

/// An extension moves the deadline: the timer armed for the old one finds a
/// later one in force and leaves it alone.
#[tokio::test(start_paused = true)]
async fn an_extended_deadline_outlives_the_timer_armed_for_the_old_one() {
    let (root, _scope, _pin) = workspace();
    let root = root.path();
    apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));
    let extended = state("i-1", start() + ChronoDuration::minutes(90));
    assert!(apply(root, Some(extended.clone())), "a later deadline is a change");
    assert_eq!(current_for(root).as_deref(), Some(&extended));

    tokio::time::sleep(Duration::from_secs(3601)).await;
    assert!(current_for(root).is_some(), "the old deadline lapsed nothing");

    tokio::time::sleep(Duration::from_secs(1801)).await;
    assert_eq!(current_for(root), None, "the extended one did");
}

#[test]
fn crew_refuses_the_whole_answer_and_keeps_its_own_deadline_limit() {
    let (root, _scope, _pin) = workspace();
    let valid = state("i-1", start() + ChronoDuration::hours(24));
    let mut beyond_limit = valid.clone();
    beyond_limit.until += ChronoDuration::nanoseconds(1);
    let mut unknown_key = valid.clone();
    unknown_key.overlay["fleetDispatch"] = json!({"url": "http://other"});
    let mut out_of_range = valid.clone();
    out_of_range.overlay["autonomous"]["roleRunner"] = json!({"maxConcurrent": 400});

    for invalid in [unknown_key, out_of_range, beyond_limit] {
        assert!(apply(root.path(), Some(valid.clone())), "the exact limit is valid");
        let logs = crate::test_log_capture::capture_logs(|| {
            assert!(apply(root.path(), Some(invalid)));
        });
        assert!(logs
            .iter()
            .any(|(lvl, msg)| *lvl == log::Level::Warn && msg.contains("rejected")));
        assert_eq!(current_for(root.path()), None);
        assert_eq!(endpoint(root.path()).as_deref(), Some(TEST_CAPTAIN));
        let config = crate::config_resolver::resolve_effective_config(root.path());
        assert!(config
            .pointer("/autonomous/modelFallback/enabled")
            .is_none());
    }
}

/// #17560: what the crew reports is what it applies — to the daemon's
/// status, to each dispatch tick, and on each launch's span.
mod reported {
    use super::*;
    use crate::config_resolver::resolve_launch_config;
    use crate::telemetry::trace::{
        SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext,
    };

    fn view(id: &str, until: DateTime<Utc>) -> BurstView {
        BurstView {
            active: true,
            interval: Some(id.to_string()),
            until: Some(until),
        }
    }

    /// A `loom.runtime.run` span as `prepare_worker` builds one: its
    /// `loom.burst.active` is the fact of the launch's own configuration.
    fn run_span(launched: DateTime<Utc>, burst: bool) -> SpanRecord {
        let mut attributes = TraceAttributes::new();
        attributes.insert(ACTIVE_ATTRIBUTE.into(), if burst { "true" } else { "false" }.into());
        SpanRecord {
            context: TraceContext::derived("runtime.run", &[&launched.to_rfc3339()]),
            parent_span_id: None,
            name: SpanName::RuntimeRun,
            started_at: launched,
            ended_at: launched,
            status: SpanStatus::Ok,
            attributes,
            events: Vec::new(),
            links: Vec::new(),
        }
    }

    /// The status view: active with the deadline the crew applies once the
    /// captain's answer arrives; baseline after an off update, and at the
    /// crew's own `now == until` with no further reply from the captain.
    #[test]
    #[serial_test::serial(loom_config_env)]
    fn the_view_is_the_overlay_in_force_then_baseline_by_off_or_by_the_clock() {
        let _env = hermetic();
        let (root, _scope, _pin) = workspace();
        let root = root.path();
        assert_eq!(view_for(root), BurstView::default(), "a restarted daemon begins at baseline");

        let until = start() + ChronoDuration::hours(1);
        apply(root, Some(state("20261221T090000Z-1", until)));
        assert_eq!(
            view_for(root),
            view("20261221T090000Z-1", until),
            "active, with the absolute deadline the crew applies"
        );

        // The captain's off update.
        apply(root, None);
        assert_eq!(view_for(root), BurstView::default(), "no active deadline after off");

        // Natural expiry: the clock reaches `until` and no reply follows.
        apply(root, Some(state("20261221T090000Z-2", until)));
        set_now(until - ChronoDuration::seconds(1));
        assert_eq!(view_for(root), view("20261221T090000Z-2", until), "the last second");
        set_now(until);
        assert_eq!(view_for(root), BurstView::default(), "at exactly `until` it is over");
        assert_eq!(view_for(root), BurstView::default(), "and it stays over");
    }

    /// An uncovered workspace reads as baseline on an active crew host, by
    /// the production scope rule.
    #[test]
    #[serial_test::serial(loom_config_env)]
    fn an_uncovered_workspace_reads_baseline_on_an_active_host() {
        let _env = hermetic();
        let (root, _scope, _pin) = workspace();
        let root = root.path();
        declare_fleet(root, &json!({"repo": "example/first"}));
        let member = managed(root, "member", None);
        let other = managed(root, "other", Some(json!({"repo": "example/second"})));
        let unmanaged = managed(root, "unmanaged", None);
        record_roster(root, Some(vec![member.clone(), other.clone()]));
        apply(root, Some(state("i-1", start() + ChronoDuration::hours(1))));

        assert!(view_for(root).active, "the dispatch root");
        assert!(view_for(&member).active, "a roster member declaring no store");
        assert_eq!(view_for(&other), BurstView::default(), "a second fleet's workspace");
        assert_eq!(view_for(&unmanaged), BurstView::default(), "not the fleet's");
    }

    /// A launch's span fact comes from the configuration that launch
    /// resolved, and survives the edges: a run held open across activation
    /// or deactivation keeps its own value through completion and the
    /// sanitizer, while the next launch reports the new state.
    #[test]
    #[serial_test::serial(loom_config_env)]
    fn a_launch_keeps_the_burst_fact_of_its_own_configuration_across_the_edges() {
        let _env = hermetic();
        let (root, _scope, _pin) = workspace();
        let root = root.path();
        let until = start() + ChronoDuration::hours(1);
        let overlay_on = |config: &serde_json::Value| {
            crate::config_resolver::get_path(config, "autonomous.modelFallback.enabled")
                == Some(&json!(true))
        };

        // Before activation: baseline, and the flag says so with the config.
        let (config, before) = resolve_launch_config(root);
        assert!(!before && !overlay_on(&config));
        let early = run_span(start(), before);

        // Activation: a launch under the overlay resolves it and reports it.
        apply(root, Some(state("i-1", until)));
        let (config, under) = resolve_launch_config(root);
        assert!(under && overlay_on(&config), "the flag is the configuration's");
        let held = run_span(start() + ChronoDuration::minutes(1), under);

        // The captain turns it off while that run is still open.
        apply(root, None);
        let (config, after) = resolve_launch_config(root);
        assert!(!after && !overlay_on(&config));
        let next = run_span(start() + ChronoDuration::minutes(2), after);

        // The same again by the clock: a run launched under the overlay and
        // completed after its deadline still reports the overlay.
        apply(root, Some(state("i-2", until)));
        let (config, late) = resolve_launch_config(root);
        assert!(late && overlay_on(&config));
        let spanning = run_span(start() + ChronoDuration::minutes(3), late);
        set_now(until);
        let (config, expired) = resolve_launch_config(root);
        assert!(!expired && !overlay_on(&config));
        let after_expiry = run_span(until, expired);

        let completed_at = until + ChronoDuration::hours(1);
        for (span, value) in [
            (&early, "false"),
            (&held, "true"),
            (&next, "false"),
            (&spanning, "true"),
            (&after_expiry, "false"),
        ] {
            let open = SpanRecord {
                ended_at: completed_at,
                ..span.clone()
            };
            open.validate().expect("a well-formed span");
            let completed = open.bounded();
            assert_eq!(completed.name, SpanName::RuntimeRun);
            assert_eq!(
                completed
                    .attributes
                    .get(ACTIVE_ATTRIBUTE)
                    .map(String::as_str),
                Some(value),
                "a run launched at {} reports {value}",
                span.started_at
            );
        }
    }

    /// The attribute survives the span sanitizer and the Collector's privacy
    /// filter, and carries nothing but the boolean.
    #[test]
    fn the_active_attribute_survives_the_sanitizer_and_the_collector() {
        let kept = run_span(start(), true).bounded().attributes;
        assert_eq!(kept.get(ACTIVE_ATTRIBUTE).map(String::as_str), Some("true"));
        assert_eq!(kept.len(), 1, "nothing else rides the key: {kept:?}");

        // A burst key the sanitizer was never given is dropped: only the
        // boolean rides a launch.
        let mut extra = run_span(start(), true);
        extra
            .attributes
            .insert("loom.burst.overlay".into(), "{\"autonomous\":{}}".into());
        let kept = extra.bounded().attributes;
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept.get(ACTIVE_ATTRIBUTE).map(String::as_str), Some("true"));

        const CONFIG: &str = include_str!("../../../defaults/observability/collector/config.yaml");
        let span_keep = CONFIG
            .lines()
            .find(|l| l.contains("keep_keys(attributes, [") && l.contains("\"loom.burst.skip\""))
            .expect("the collector's span keep_keys line");
        assert!(span_keep.contains("\"loom.burst.active\""), "the collector drops it");
    }
}
