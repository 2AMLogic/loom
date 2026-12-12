//! End-to-end coverage for threading the in-flight model from the adapter's
//! `LOOM_TERMINAL_RESULT` v2 record into #8058 Phase 2's class-scoped health
//! marks (#8277) — `apply_provider_health_feedback`'s side of the plumbing.
//!
//! Kept in a sibling file rather than an inline `mod tests`, matching the
//! `*_empty_pool_tests.rs` precedent, so the production module stays small
//! enough to hold in view.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use crate::sweep_registry::test_support::fixture_registry;
use chrono::{Local, Timelike};
use tempfile::tempdir;

/// Insert a `codex`-runtime entry with `token` already captured (so
/// [`SweepRegistry::apply_provider_health_feedback`] does not bail on the
/// `UNKNOWN_TOKEN_NAME` guard) and write `log_body` to its log path,
/// under the same dispatch header that the spawner writes.
fn insert_codex_entry_with_log(
    registry: &mut SweepRegistry,
    issue: u32,
    token: &str,
    log_body: &str,
) -> String {
    insert_codex_entry_with_prefixed_log(registry, issue, token, "", log_body)
}

/// [`insert_codex_entry_with_log`], with `log_prefix` written *before* this
/// sweep's `sweep_id=` anchor — i.e. text belonging to an earlier run that
/// happened to share the log file. Nothing there may be attributed to this
/// sweep (#8539: a call site passing the wrong anchor is exactly what this
/// distinguishes).
fn insert_codex_entry_with_prefixed_log(
    registry: &mut SweepRegistry,
    issue: u32,
    token: &str,
    log_prefix: &str,
    log_body: &str,
) -> String {
    let sweep_id = format!("sweep-issue-{issue}-codex-health");
    let log_path = registry.compute_log_path(issue);
    registry.entries.insert(
        sweep_id.clone(),
        SweepInfo {
            token_name: token.to_string(),
            runtime: "codex".into(),
            ..SweepInfo::test_fixture(
                sweep_id.clone(),
                SweepKind::Issue(issue),
                2_147_483_640,
                log_path.clone(),
            )
        },
    );
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    std::fs::write(
        &log_path,
        format!("{log_prefix}==== loom-daemon dispatch: t sweep_id={sweep_id} issue={issue} ====\n{log_body}"),
    )
    .unwrap();
    sweep_id
}

/// A later attempt on the same item and seat can neither create nor mask
/// sandbox feedback for the dispatch being reaped.
#[test]
#[serial_test::serial]
fn a_sandbox_hold_reads_only_the_reaped_dispatch() {
    use crate::tokens_pool::{
        account_inventory, health::inventory_health_snapshot, profile_root_env::ProfileRootEnv,
    };
    let _window = crate::env_test_support::EnvGuard::set(
        crate::runtime_preference::sandbox_hold::HOLD_SECS_ENV,
        "600",
    );
    let profiles = tempdir().unwrap();
    let _root = ProfileRootEnv::set(profiles.path());
    std::fs::create_dir(profiles.path().join("seat")).unwrap();
    let workspace = tempdir().unwrap();
    let (mut registry, _) = fixture_registry(workspace.path());
    let inventory = account_inventory(workspace.path(), AccountProvider::Codex).unwrap();
    let failure = "# LOOM_TERMINAL_RESULT v=2 provider=codex account=seat category=SANDBOX_UNAVAILABLE exit_code=0 model=none\n";
    let success = "# LOOM_TERMINAL_RESULT v=2 provider=codex account=seat category=SUCCESS exit_code=0 model=none\n";
    let ran = format!("exec\n/bin/sh -c pwd in /w\n succeeded in 2ms:\n/w\n{success}");
    for (earlier, later, held) in [
        ("", failure, false),
        (failure, success, true),
        (success, ran.as_str(), true),
        (ran.as_str(), failure, false),
    ] {
        let log =
            format!("{earlier}==== loom-daemon dispatch: t sweep_id=later issue=74 ====\n{later}");
        let sweep = insert_codex_entry_with_log(&mut registry, 74, "seat", &log);
        registry.apply_provider_health_feedback(&sweep, Some(0));
        let now = crate::script_helpers::now_epoch_secs();
        let health = inventory_health_snapshot(workspace.path(), &inventory, now).unwrap();
        assert_eq!(
            health
                .get(&inventory[0].id)
                .is_some_and(|h| !h.is_eligible_at(now)),
            held
        );
    }
}

/// A horizon `days` out from now, as the (instant, refusal-line) pair a test
/// needs: the wall-clock rendering the Codex CLI would print, and the instant
/// the daemon should end up holding the account until.
///
/// Derived from *now* rather than hard-coded so these tests do not start
/// failing once a fixed fixture date drifts into the past — the
/// already-past-horizon rejection in `health::exhaustion_deadline` would
/// otherwise silently turn them into assertions about the fallback cooldown.
fn refusal_naming_a_horizon(days: i64) -> (u64, String) {
    let instant = (Local::now() + chrono::Duration::days(days))
        .with_minute(0)
        .unwrap()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let rendered = instant.format("%B %d, %Y %I:%M %p").to_string();
    let epoch = u64::try_from(instant.timestamp()).unwrap();
    (
        epoch,
        format!(
            "ERROR: You've hit your usage limit. Visit \
             https://chatgpt.com/codex/settings/usage to purchase more credits or try again at \
             {rendered}.\n"
        ),
    )
}

/// #8539 call-site wiring: an exhaustion whose refusal names a reset horizon
/// holds the account until *that* instant, not until `now + cooldown`.
///
/// The end-to-end shape is the point — `codex_reset`'s own unit tests call the
/// parser directly and so cannot catch this call site passing the wrong
/// contents or the wrong anchor.
#[test]
fn provider_health_feedback_honours_the_refusals_own_reset_horizon() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let (expected_epoch, refusal) = refusal_naming_a_horizon(2);
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        74,
        "profile-e",
        &format!(
            "{refusal}# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-e \
             category=TOKEN_EXHAUSTED exit_code=1 model=none\n"
        ),
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-e".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    assert_eq!(
        health.cooldown_until,
        Some(expected_epoch),
        "the hold must end at the horizon the provider itself named"
    );
}

/// Issue #14564: the refusal the CLI actually printed on the fleet used an
/// abbreviated month and an ordinal day (`Nov 25th, 2026 7:44 AM`), which the
/// parser used to reject — so the hold silently fell back to `now + 5h` and the
/// account bounced back into the pool every few hours. End to end, the hold must
/// now end at the provider's instant, not at the fallback cooldown.
#[test]
fn provider_health_feedback_honours_an_ordinal_abbreviated_month_horizon() {
    use chrono::Datelike;

    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    // Six days out, like the observed weekly-limit wall: far past the 5h fallback.
    let instant = (Local::now() + chrono::Duration::days(6))
        .with_minute(0)
        .unwrap()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let day = instant.day();
    let ordinal = match (day % 10, day % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    let rendered =
        format!("{} {day}{ordinal}, {}", instant.format("%b"), instant.format("%Y %-I:%M %p"));
    let expected_epoch = u64::try_from(instant.timestamp()).unwrap();
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        75,
        "profile-ordinal",
        &format!(
            "ERROR: You've hit your usage limit. Visit \
             https://chatgpt.com/codex/settings/usage to purchase more credits or try again at \
             {rendered}.\n# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-ordinal \
             category=TOKEN_EXHAUSTED exit_code=1 model=none\n"
        ),
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-ordinal".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    assert_eq!(
        health.cooldown_until,
        Some(expected_epoch),
        "the hold must end at the provider's own date ({rendered:?}), not now + the fallback cooldown"
    );
}

/// The anchor argument at this call site is load-bearing: a refusal printed by
/// an *earlier* run sharing the log file is outside this sweep's region and
/// must not set its deadline. A call site that passed the whole file (or a
/// wrong anchor) would read that stale horizon and fail here.
#[test]
fn provider_health_feedback_ignores_a_horizon_outside_its_own_region() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let (stale_epoch, stale_refusal) = refusal_naming_a_horizon(30);
    let sweep_id = insert_codex_entry_with_prefixed_log(
        &mut registry,
        75,
        "profile-f",
        &format!("sweep_id=sweep-issue-1-earlier issue=1 ====\n{stale_refusal}"),
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-f \
         category=TOKEN_EXHAUSTED exit_code=1 model=none\n",
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-f".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    let cooldown_until = health
        .cooldown_until
        .expect("an exhaustion sets a cooldown");
    assert_ne!(
        cooldown_until, stale_epoch,
        "the previous run's horizon must not become this sweep's deadline"
    );
}

/// AC #1: a v2 `MODEL_CREDITS_EXHAUSTED` record naming its model produces a
/// `class_cooldowns` entry — not the account-wide `plan_exhausted`
/// cooldown — end to end from the adapter's log line through
/// `apply_provider_health_feedback` and `record_terminal_for_model_with_reset`.
#[test]
fn provider_health_feedback_threads_the_model_into_a_class_scoped_hold() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        70,
        "profile-a",
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-a \
         category=MODEL_CREDITS_EXHAUSTED exit_code=1 model=gpt-5-codex\n",
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-a".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    assert!(
        health.class_cooldowns.contains_key("gpt-5-codex"),
        "the named model class carries its own cooldown: {:?}",
        health.class_cooldowns
    );
    assert!(
        health.cooldown_until.is_none(),
        "a class-scoped hold must not also set the account-wide cooldown"
    );
}

/// AC #2: a record that OMITS the model (v1, or v2's `model=none`) still
/// produces today's account-wide hold — the fail-safe direction #8058
/// requires never regresses.
#[test]
fn provider_health_feedback_with_no_model_stays_account_wide() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        71,
        "profile-b",
        "# LOOM_TERMINAL_RESULT v=1 provider=codex account=profile-b \
         category=MODEL_CREDITS_EXHAUSTED exit_code=1\n",
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-b".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    assert!(
        health.class_cooldowns.is_empty(),
        "no model named ⇒ no class-scoped entry: {:?}",
        health.class_cooldowns
    );
    assert!(
        health.cooldown_until.is_some(),
        "no model named ⇒ falls back to the account-wide cooldown"
    );
}

/// AC #2: an UNRECOGNIZED model name (fails [`health::model_class_of`]'s
/// normalization — here, a stray quote, which the `model=` charset would
/// never emit but the parser deliberately does not validate) degrades to the
/// account-wide hold rather than guessing a class.
///
/// This used to be exercised with `model=gpt-5@pinned`; #8380 made the `model@…`
/// suffix *recognized* (it collapses onto the bare model's class — see
/// `provider_health_feedback_with_a_pinned_model_narrows_to_the_bare_class`
/// below), so the fail-safe path needs an example that is still genuinely
/// unclassifiable.
#[test]
fn provider_health_feedback_with_unrecognized_model_stays_account_wide() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        72,
        "profile-c",
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-c \
         category=MODEL_CREDITS_EXHAUSTED exit_code=1 model=gpt-5\"pinned\n",
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-c".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    assert!(
        health.class_cooldowns.is_empty(),
        "an unrecognized model name must not fabricate a class: {:?}",
        health.class_cooldowns
    );
    assert!(
        health.cooldown_until.is_some(),
        "an unrecognized model name still degrades to the account-wide cooldown"
    );
}

/// #8380: a PINNED/suffixed `model@…` value — the shape `spawn-codex.sh`'s
/// `model=` charset deliberately keeps `@` for — narrows to the bare model's
/// class instead of degrading to the account-wide hold. Without this, a fleet
/// that pins suffixed model IDs got zero benefit from #8058 Phase 2: every
/// credit exhaustion was still a whole-account outage.
#[test]
fn provider_health_feedback_with_a_pinned_model_narrows_to_the_bare_class() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        73,
        "profile-d",
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-d \
         category=MODEL_CREDITS_EXHAUSTED exit_code=1 model=gpt-5-codex@2026-01-01\n",
    );

    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-d".into(),
    };
    let health = tokens_pool::account_health(dir.path(), &id)
        .unwrap()
        .expect("health record written");
    assert_eq!(
        health.class_cooldowns.keys().collect::<Vec<_>>(),
        vec!["gpt-5-codex"],
        "the pinned ID is keyed by its bare class, never by the pin: {:?}",
        health.class_cooldowns
    );
    assert!(
        health.cooldown_until.is_none(),
        "a class-scoped hold must not also set the account-wide cooldown"
    );
}

// ---- #8931: reason-classified `loom.pool.account_marks` at this seam ----

/// The Codex half emits exactly one mark, with the persisted category's
/// reason, and nothing naming the account.
#[test]
fn a_persisted_codex_mark_emits_exactly_one_reason_classified_point() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        71,
        "profile-secret-name",
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-secret-name \
         category=SESSION_LIMIT exit_code=1 model=none\n",
    );
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });
    assert_eq!(captured.metrics.len(), 1, "{:?}", captured.metrics);
    let point = &captured.metrics[0];
    assert_eq!(point.name.as_str(), "loom.pool.account_marks");
    assert_eq!(point.labels["provider"], "codex");
    assert_eq!(point.labels["reason"], "session_limit");
    assert!(!serde_json::to_string(point).unwrap().contains("secret"));
}

/// A Codex outcome that records no hold (`SUCCESS`) emits no mark.
#[test]
fn a_codex_success_emits_no_mark() {
    let profiles = tempdir().unwrap();
    let _profiles = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(profiles.path());
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        72,
        "profile-a",
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-a \
         category=SUCCESS exit_code=0 model=none\n",
    );
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(0));
    });
    assert!(captured.metrics.is_empty(), "{:?}", captured.metrics);
}

/// The native half: a pool-selected OpenCode launch whose harness reported
/// an exhaustion is bad-marked, and emits exactly one `exhausted` point
/// labelled with the pool namespace — never the account.
#[test]
fn a_native_api_key_mark_emits_exactly_one_reason_classified_point() {
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths, registry as keys};
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let pool = paths::per_repo_api_keys_dir(&registry.config.workspace_root);
    keys::add(&pool, "loomtest", "alpha-secret", "LOOM_TEST_KEY_8931", "fake-key", false).unwrap();
    let launch = serde_json::json!({
        "schema": 1, "runtime": "opencode", "provider": "zai-coding-plan",
        "model": "glm-5.3-flash", "profile": "zai-flash", "effort": null,
        "credentialSource": "pool", "credentialProvider": "loomtest",
        "credentialAccount": "alpha-secret", "usage": "native-json-events",
        "billing": "not-measured",
    });
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        73,
        UNKNOWN_TOKEN_NAME,
        &format!(
            "{LAUNCH_RECORD_PREFIX}{launch}\nspawn-worker: runtime=opencode (from config)\n\
             # LOOM_CLI_START runtime=opencode\nError: insufficient balance for this account\n"
        ),
    );
    registry.entries.get_mut(&sweep_id).unwrap().runtime = "opencode".into();
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });
    assert_eq!(captured.metrics.len(), 1, "{:?}", captured.metrics);
    let point = &captured.metrics[0];
    assert_eq!(point.labels["provider"], "loomtest");
    assert_eq!(point.labels["reason"], "exhausted");
    assert!(!serde_json::to_string(point).unwrap().contains("alpha"));
}

#[test]
fn legacy_zai_dispatches_with_identical_records_each_count_once() {
    use crate::api_keys_pool::{bad_marks, paths, registry as keys};
    const T: u64 = 1_800_000_000;
    let clock = bad_marks::test_clock::pin(T);
    let dir = tempdir().unwrap();
    let (mut registry, _) = fixture_registry(dir.path());
    let pool = paths::per_repo_api_keys_dir(&registry.config.workspace_root);
    keys::add(&pool, "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
    let record = r#"# LOOM_LAUNCH {"runtime":"opencode","model":"glm-5","credentialSource":"pool","credentialProvider":"zai","credentialAccount":"alpha"}"#;
    let output = format!("{record}\nError: rate limit reached\n");
    for (issue, now, interval) in [(73, T, 24..=36), (74, T + 40, 48..=72)] {
        let id = insert_codex_entry_with_log(&mut registry, issue, UNKNOWN_TOKEN_NAME, &output);
        registry.entries.get_mut(&id).unwrap().runtime = "opencode".into();
        clock.set(now);
        registry.apply_provider_health_feedback(&id, Some(1));
        let active = || {
            bad_marks::active_mark(&pool, "zai", "alpha", bad_marks::epoch_now())
                .unwrap()
                .unwrap()
        };
        let mark = active();
        assert!(interval.contains(&(mark.resets_at.unwrap() - now)), "{mark:?}");
        clock.set(now + 1);
        registry.apply_provider_health_feedback(&id, Some(1));
        assert_eq!(active(), mark);
    }
}

/// The Claude insta-crash seam (`quarantine.rs`, frozen — its mark now goes
/// through [`SweepRegistry::mark_exhausted_account`]): one mark, classified
/// from the matched signature, never the account name or the banner text.
#[test]
fn a_claude_insta_crash_mark_emits_exactly_one_reason_classified_point() {
    use crate::sweep_registry::test_support::{insert_dead_running_with_log, seed_token_pool};
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    seed_token_pool(dir.path(), "agent-secret-3");
    let sweep_id = insert_dead_running_with_log(
        &mut registry,
        74,
        0,
        "agent-secret-3",
        "loom-daemon dispatch: start\nYou're out of usage credits for this model.\n",
    );
    let (marked, captured) = crate::observability::ops::capture::capture(|| {
        registry.insta_crash_is_account_exhaustion(&sweep_id, 74)
    });
    assert!(marked);
    assert!(crate::tokens_pool::bad_tokens::is_bad(dir.path(), "agent-secret-3"));
    assert_eq!(captured.metrics.len(), 1, "{:?}", captured.metrics);
    let point = &captured.metrics[0];
    assert_eq!(point.labels["provider"], "claude");
    assert_eq!(point.labels["reason"], "model_credits");
    let wire = serde_json::to_string(point).unwrap();
    assert!(!wire.contains("secret") && !wire.contains("usage credits"), "{wire}");
}

/// #13966: a **step** sweep whose exit-time feedback classified the launch's
/// failure Exhausted notes that fact for its own end — so the release says
/// `provider_exhausted` and the item is charged nothing — while an issue
/// sweep's feedback notes nothing (an issue sweep has no step end). The
/// provider line is SYNTHETIC (`insufficient balance`, the #8931 shape); the
/// classifier's verbatim live captures are asserted in `classify.rs`/`ingest`
/// tests, not here.
#[test]
fn a_step_sweep_exiting_on_exhaustion_notes_it_for_its_end() {
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths, registry as keys};
    use crate::step_role::StepRole;
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let pool = paths::per_repo_api_keys_dir(&registry.config.workspace_root);
    keys::add(&pool, "loomtest", "exhaust-seat", "LOOM_TEST_KEY_13966", "fake-key", false).unwrap();
    let launch = serde_json::json!({
        "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
        "credentialSource": "pool", "credentialProvider": "loomtest",
        "credentialAccount": "exhaust-seat",
    });
    let log_body = format!(
        "{LAUNCH_RECORD_PREFIX}{launch}\n# LOOM_CLI_START runtime=opencode\n\
         Error: insufficient balance for this account\n"
    );
    let take =
        |id: &str| crate::sweep_registry::step_spawn::capture::take_step_provider_refusal(id);
    let insert = |registry: &mut SweepRegistry, sweep_id: String, kind, log_path| {
        registry.entries.insert(
            sweep_id.clone(),
            SweepInfo {
                token_name: UNKNOWN_TOKEN_NAME.to_string(),
                runtime: "opencode".into(),
                ..SweepInfo::test_fixture(sweep_id.clone(), kind, 2_147_483_640, log_path)
            },
        );
    };

    // A step sweep: the end is told the seat was exhausted.
    let step_id = "step-builder-13966-1".to_string();
    let step_log = registry.compute_step_log_path(13966, StepRole::Builder);
    std::fs::create_dir_all(step_log.parent().unwrap()).unwrap();
    std::fs::write(&step_log, format!("sweep_id={step_id} issue=13966 ====\n{log_body}")).unwrap();
    insert(
        &mut registry,
        step_id.clone(),
        SweepKind::Step {
            item: 13966,
            role: StepRole::Builder,
        },
        step_log,
    );
    assert_eq!(take(&step_id), None, "nothing noted before the feedback ran");
    registry.apply_provider_health_feedback(&step_id, Some(1));
    assert_eq!(
        take(&step_id),
        Some(ProviderRefusal::Exhausted),
        "the step's end is told the seat was exhausted"
    );
    assert_eq!(take(&step_id), None, "taken once");

    // An issue sweep with the same evidence notes nothing.
    let issue_id = "sweep-issue-13967-exhaust".to_string();
    let issue_log = registry.compute_log_path(13967);
    std::fs::create_dir_all(issue_log.parent().unwrap()).unwrap();
    std::fs::write(&issue_log, format!("sweep_id={issue_id} issue=13967 ====\n{log_body}"))
        .unwrap();
    insert(&mut registry, issue_id.clone(), SweepKind::Issue(13967), issue_log);
    registry.apply_provider_health_feedback(&issue_id, Some(1));
    assert_eq!(take(&issue_id), None, "an issue sweep has no step end to tell");
}

/// #16599: a Builder step sweep on pool seat `loomtest/rate-seat`, whose log
/// region holds one OpenCode launch record followed by `harness_output`.
fn step_sweep_on_rate_seat(dir: &Path, item: u32, harness_output: &str) -> (SweepRegistry, String) {
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths, registry as keys};
    use crate::step_role::StepRole;
    let (mut registry, _record_log) = fixture_registry(dir);
    let pool = paths::per_repo_api_keys_dir(&registry.config.workspace_root);
    keys::add(&pool, "loomtest", "rate-seat", "LOOM_TEST_KEY_16599", "fake-key", false).unwrap();
    let launch = serde_json::json!({
        "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
        "credentialSource": "pool", "credentialProvider": "loomtest",
        "credentialAccount": "rate-seat",
    });
    let sweep_id = format!("step-builder-{item}-1");
    let log = registry.compute_step_log_path(item, StepRole::Builder);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(
        &log,
        format!(
            "sweep_id={sweep_id} issue={item} ====\n{LAUNCH_RECORD_PREFIX}{launch}\n\
             # LOOM_CLI_START runtime=opencode\n{harness_output}"
        ),
    )
    .unwrap();
    registry.entries.insert(
        sweep_id.clone(),
        SweepInfo {
            token_name: UNKNOWN_TOKEN_NAME.to_string(),
            runtime: "opencode".into(),
            ..SweepInfo::test_fixture(
                sweep_id.clone(),
                SweepKind::Step {
                    item,
                    role: StepRole::Builder,
                },
                2_147_483_640,
                log,
            )
        },
    );
    (registry, sweep_id)
}

fn take_refusal(sweep_id: &str) -> Option<ProviderRefusal> {
    crate::sweep_registry::step_spawn::capture::take_step_provider_refusal(sweep_id)
}

/// One completed model step, the shape of each of #16562's eight: the
/// model's text, a tool call and its result, then the step's finish.
fn completed_model_step() -> String {
    [
        r#"{"type":"text","text":"Editing capture.rs"}"#,
        r#"{"type":"tool_use","tool":"loom_edit","input":{"path":"capture.rs"}}"#,
        r#"{"type":"tool_result","tool":"loom_edit","output":"ok"}"#,
        r#"{"type":"step_finish","tool":"loom_edit"}"#,
    ]
    .join("\n")
}

/// #16599: the captured 1302 as the launch's **first** provider response —
/// the harness retried it and died — is carried to the step's end as a
/// rate-limited refusal, and the seat takes the limit's own short mark.
#[test]
fn a_terminal_1302_before_any_output_notes_a_rate_limited_refusal() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let dir = tempdir().unwrap();
    let (registry, sweep_id) =
        step_sweep_on_rate_seat(dir.path(), 16_599, &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n"));
    assert_eq!(take_refusal(&sweep_id), None, "nothing noted before the feedback ran");
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(
        take_refusal(&sweep_id),
        Some(ProviderRefusal::RateLimited),
        "the step's end is told the launch ended on the rate limit"
    );
    assert_eq!(take_refusal(&sweep_id), None, "taken once");
    let [mark] = seat_marks(&crate::api_keys_pool::paths::per_repo_api_keys_dir(
        &registry.config.workspace_root,
    ))
    .try_into()
    .expect("exactly one mark");
    assert!(mark.reason.contains("rate-limited"), "{}", mark.reason);
    assert!(
        mark.resets_at.unwrap() - mark.marked_at <= 60,
        "the limit's short cooldown, not an exhaustion's: {}",
        mark.reason
    );
}

/// #16599: the same refusal **after useful work**. A Builder that made
/// edits before the 1302 has started work, and still ended on the provider:
/// the end is told the same cause, whatever it then makes of it.
#[test]
fn a_terminal_1302_after_a_completed_model_step_notes_a_rate_limited_refusal() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_600,
        &format!("{}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n", completed_model_step()),
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(
        take_refusal(&sweep_id),
        Some(ProviderRefusal::RateLimited),
        "the step's end is told the launch ended on the rate limit"
    );
}

/// #16599: a structured 429 that carries no reset instant and no exhaustion
/// words — only the status — is the same terminal refusal.
#[test]
fn a_structured_429_with_no_reset_or_exhaustion_signal_is_a_terminal_refusal() {
    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_601,
        "{\"type\":\"error\",\"error\":{\"type\":\"provider.http\",\"message\":\"Provider request failed with HTTP 429\",\"status\":429}}\n",
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(take_refusal(&sweep_id), Some(ProviderRefusal::RateLimited));
}

/// #16599: a 429 the harness retried **past** is not the run's outcome. After
/// a successful model step the refusal is cleared: an exit 0 succeeds (and is
/// never marked), and a later unrelated terminal error keeps its own outcome
/// — the step's end is told nothing, though the seat still takes the rate
/// limit's short mark, exactly as before.
#[test]
fn a_recovered_429_does_not_supply_the_terminal_cause() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let marks_of = |registry: &SweepRegistry| {
        seat_marks(&crate::api_keys_pool::paths::per_repo_api_keys_dir(
            &registry.config.workspace_root,
        ))
    };

    // Recovered, then the role's successful outcome and exit 0.
    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_602,
        &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}\n", completed_model_step()),
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(0));
    assert_eq!(take_refusal(&sweep_id), None, "an exit-0 run succeeds");
    assert!(marks_of(&registry).is_empty(), "an exit-0 run is never marked");

    // Recovered, then an unrelated terminal error and exit 1.
    let unrelated = r#"{"type":"error","error":{"type":"provider.http","message":"Provider request failed with HTTP 500","status":500}}"#;
    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_603,
        &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}\n{unrelated}\n", completed_model_step()),
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(
        take_refusal(&sweep_id),
        None,
        "the unrelated terminal error supplies the outcome"
    );
    let [mark] = marks_of(&registry)
        .try_into()
        .expect("the 429 still marks the seat");
    assert!(mark.reason.contains("rate-limited"), "{}", mark.reason);
}

/// #16599: the cause must be the provider's, in the selected launch. A 429
/// quoted inside a tool result is the agent's transcript (guard 5), and a 429
/// before the last launch record belongs to an earlier launch: neither is
/// this launch's terminal cause, and neither notes a refusal.
#[test]
fn a_429_in_a_tool_result_or_a_previous_launch_supplies_no_cause() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths};

    // Quoted inside a tool result, and the run fails for something else.
    let quoted = serde_json::json!({
        "type": "tool_result",
        "tool": "loom_bash",
        "output": CAPTURED_ZAI_RATE_LIMIT_EVENT,
    });
    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_604,
        &format!("{quoted}\nError: connection reset by peer\n"),
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(take_refusal(&sweep_id), None);
    assert!(
        seat_marks(&paths::per_repo_api_keys_dir(&registry.config.workspace_root)).is_empty(),
        "a quoted banner never marks the seat"
    );

    // An earlier launch's refusal under the same sweep anchor.
    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_605,
        &format!(
            "{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{LAUNCH_RECORD_PREFIX}{}\n\
             # LOOM_CLI_START runtime=opencode\nError: connection reset by peer\n",
            serde_json::json!({
                "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
                "credentialSource": "pool", "credentialProvider": "loomtest",
                "credentialAccount": "rate-seat",
            })
        ),
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(take_refusal(&sweep_id), None, "the selected launch names no rate limit");
    assert!(
        seat_marks(&paths::per_repo_api_keys_dir(&registry.config.workspace_root)).is_empty(),
        "an earlier launch's refusal never marks the seat"
    );
}

/// #16599's controls: the captured 1310 is still an exhaustion, a credential
/// failure still notes nothing and marks nothing, and both still outrank a
/// rate limit in the same output.
#[test]
fn exhaustion_and_credential_failure_keep_their_precedence_over_a_rate_limit() {
    use crate::api_keys_pool::classify::{
        CAPTURED_OPENCODE_AUTH_EVENT, CAPTURED_ZAI_RATE_LIMIT_EVENT,
        CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
    };
    let marks_of = |registry: &SweepRegistry| {
        seat_marks(&crate::api_keys_pool::paths::per_repo_api_keys_dir(
            &registry.config.workspace_root,
        ))
    };

    let dir = tempdir().unwrap();
    let (registry, sweep_id) = step_sweep_on_rate_seat(
        dir.path(),
        16_606,
        &format!("{CAPTURED_ZAI_WEEKLY_LIMIT_EVENT}\n"),
    );
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(take_refusal(&sweep_id), Some(ProviderRefusal::Exhausted));
    let [mark] = marks_of(&registry).try_into().expect("one mark");
    assert!(mark.reason.contains("exhausted"), "{}", mark.reason);
    assert_eq!(mark.model_class, None, "a weekly refusal is account-wide");

    for (item, output) in [
        (16_607, format!("{CAPTURED_OPENCODE_AUTH_EVENT}\n")),
        (
            16_608,
            format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{CAPTURED_OPENCODE_AUTH_EVENT}\n"),
        ),
    ] {
        let dir = tempdir().unwrap();
        let (registry, sweep_id) = step_sweep_on_rate_seat(dir.path(), item, &output);
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
        assert_eq!(take_refusal(&sweep_id), None, "{item}: a credential fault is no refusal");
        assert!(marks_of(&registry).is_empty(), "{item}: never bad-marked");
    }
}

/// `IN_RUN_WATCHES` is process-global and `watch_in_run_exhaustion` prunes
/// watchers whose sweep is not in *its* registry, so two of these tests on
/// parallel threads would drop each other's watcher. Serialise them.
static LIVE_WATCH_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A live native (`opencode`) sweep on the provider’s `live-seat` account.
fn live_native_sweep(
    dir: &Path,
    issue: u32,
    provider: &str,
) -> (SweepRegistry, std::path::PathBuf, SweepId) {
    use crate::api_keys_pool::{ingest::LAUNCH_RECORD_PREFIX, paths, registry as keys};
    let (mut registry, _record_log) = fixture_registry(dir);
    let pool = paths::per_repo_api_keys_dir(&registry.config.workspace_root);
    keys::add(&pool, provider, "live-seat", "LOOM_TEST_KEY_11286", "fake-key", false).unwrap();
    let launch = serde_json::json!({
        "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
        "credentialSource": "pool", "credentialProvider": provider,
        "credentialAccount": "live-seat",
    });
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        issue,
        UNKNOWN_TOKEN_NAME,
        &format!("{LAUNCH_RECORD_PREFIX}{launch}\n# LOOM_CLI_START runtime=opencode\n"),
    );
    registry.entries.get_mut(&sweep_id).unwrap().runtime = "opencode".into();
    (registry, pool, sweep_id)
}

fn append_to_log(registry: &SweepRegistry, sweep_id: &SweepId, line: &str) {
    let log_path = registry.entries[sweep_id].log_path.clone();
    let mut body = std::fs::read_to_string(&log_path).unwrap();
    body.push_str(line);
    std::fs::write(&log_path, body).unwrap();
}

fn seat_marks(pool: &Path) -> Vec<crate::api_keys_pool::BadMark> {
    crate::api_keys_pool::bad_marks::read_marks(pool, "loomtest").unwrap()
}

/// #11286 item 3: a live native sweep's seat is marked while the run is still
/// going — before any exit — and the exit-time ingest that then finds the
/// same mark covering it emits no second `loom.pool.account_marks` point.
/// The provider line is SYNTHETIC (no real Z.ai capture exists).
#[test]
fn a_live_native_sweep_is_marked_in_run_and_counted_once() {
    use crate::api_keys_pool::bad_marks;
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 75, "loomtest");
    let marked = || {
        bad_marks::is_bad_for_class(&pool, "loomtest", "live-seat", None, bad_marks::epoch_now())
            .unwrap()
    };

    // Nothing yet: the run is healthy.
    registry.watch_in_run_exhaustion(&sweep_id);
    assert!(!marked());

    // The provider says the plan is gone while the run is still live.
    append_to_log(&registry, &sweep_id, "Error: insufficient balance for this account\n");
    let ((), live) = crate::observability::ops::capture::capture(|| {
        registry.watch_in_run_exhaustion(&sweep_id);
        registry.watch_in_run_exhaustion(&sweep_id);
    });
    assert!(marked(), "marked before the run exits");
    assert_eq!(live.metrics.len(), 1, "{:?}", live.metrics);

    let ((), exit) = crate::observability::ops::capture::capture(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });
    assert!(exit.metrics.is_empty(), "{:?}", exit.metrics);
}

const WATCHED_AT: u64 = 1_791_590_400;
const WEEKLY_TRAILER: &str = "Retry-After: 120\r\n\r\n";

fn watch_zai_exhaustion(
    dir: &Path,
    prefix: &str,
    trailer: &str,
) -> (SweepRegistry, std::path::PathBuf, SweepId) {
    let (registry, pool, sweep_id) = live_native_sweep(dir, 16600, "zai");
    let body = r#"{"error":{"code":"1310","message":"Weekly/Monthly Limit Exhausted."}}"#;
    append_to_log(&registry, &sweep_id, &format!(
        "{prefix}HTTP/1.1 429 Too Many Requests\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n{trailer}", body.len()
    ));
    registry.watch_in_run_exhaustion(&sweep_id);
    (registry, pool, sweep_id)
}

fn zai_deadline(pool: &Path, model: &str) -> Option<u64> {
    use crate::api_keys_pool::bad_marks;
    bad_marks::active_mark_for_class(pool, "zai", "live-seat", Some(model), bad_marks::epoch_now())
        .unwrap()
        .and_then(|mark| mark.resets_at)
}

#[test]
fn zai_late_trailer_revises_the_watched_account_wide_hold() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for exit in [0, 1] {
        let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
        let dir = tempdir().unwrap();
        let (registry, pool, sweep_id) = watch_zai_exhaustion(dir.path(), "", "");
        assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 21_600));
        clock.set(WATCHED_AT + 10);
        append_to_log(&registry, &sweep_id, WEEKLY_TRAILER);
        registry.watch_in_run_exhaustion(&sweep_id);
        assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 120));
        clock.set(WATCHED_AT + 121);
        assert_eq!(zai_deadline(&pool, "other-model"), None);
        registry.apply_provider_health_feedback(&sweep_id, Some(exit));
        assert_eq!(zai_deadline(&pool, "other-model"), None);
    }
}

#[test]
fn zai_live_watch_preserves_a_legacy_proxys_deadline() {
    use crate::api_keys_pool::bad_marks;
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    let until = WATCHED_AT + 120;
    bad_marks::escalate_bad_until_for_class(
        &pool,
        "zai",
        "live-seat",
        "exhausted (classified at the egress proxy)",
        until,
        None,
        WATCHED_AT,
    )
    .unwrap();
    append_to_log(&registry, &sweep_id, concat!(
        "# LOOM_EGRESS_PROXY launch=legacy upstream=https://example.invalid bind=127.0.0.1:1 base_url=http://127.0.0.1:1 header=authorization-bearer\n",
        "Error: Weekly/Monthly Limit Exhausted.\n",
    ));
    registry.watch_in_run_exhaustion(&sweep_id);
    assert_eq!(zai_deadline(&pool, "other-model"), Some(until));
    // The proxy may omit its exit usage record (for example, a killed launch).
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(zai_deadline(&pool, "other-model"), Some(until));
}

#[test]
fn zai_live_watch_applies_both_scopes_in_one_poll() {
    use crate::api_keys_pool::bad_marks;
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let model_hold = "Error: Usage limit reached for 5 hour (1308)\nRetry-After: 240\n";
    let (registry, pool, sweep_id) = watch_zai_exhaustion(dir.path(), model_hold, WEEKLY_TRAILER);
    assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 120));
    clock.set(WATCHED_AT + 121);
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 240));
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 240));
    assert_eq!(zai_deadline(&pool, "other-model"), None);
    clock.set(WATCHED_AT + 180);
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 240));
}

#[test]
fn zai_exit_does_not_restart_a_rate_limit_seen_before_a_live_exhaustion() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = watch_zai_exhaustion(
        dir.path(),
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\n\r\n",
        WEEKLY_TRAILER,
    );
    assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 120));
    clock.set(WATCHED_AT + 300);
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), None);
}

const HTTP_RATE_LIMIT: &str =
    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\n\r\n";

const HTTP_CHAT_RESPONSE: &str = r#"{"choices":[{"message":{"role":"assistant","content":"Weekly/Monthly Limit Exhausted."},"finish_reason":"stop"}]}"#;

#[test]
fn zai_http_success_keeps_its_headers_across_polls() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    for split_headers in [false, true] {
        let dir = tempdir().unwrap();
        let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
        append_to_log(
            &registry,
            &sweep_id,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nError: none\r\n",
        );
        if split_headers {
            registry.watch_in_run_exhaustion(&sweep_id);
        }
        append_to_log(
            &registry,
            &sweep_id,
            &format!("Content-Length: {}\r\n\r\n{HTTP_CHAT_RESPONSE}\n", HTTP_CHAT_RESPONSE.len()),
        );
        registry.watch_in_run_exhaustion(&sweep_id);
        assert_eq!(zai_deadline(&pool, "other-model"), None);
        registry.apply_provider_health_feedback(&sweep_id, Some(0));
        assert_eq!(zai_deadline(&pool, "other-model"), None);
    }
}

#[test]
fn zai_live_http_success_resets_backoff_before_another_launch_refuses() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (mut registry, pool, success) = live_native_sweep(dir.path(), 16600, "zai");
    let log = std::fs::read_to_string(&registry.entries[&success].log_path).unwrap();
    let (_, launch) = log.split_once('\n').unwrap();
    let refuse = |registry: &mut SweepRegistry, issue| {
        let id = insert_codex_entry_with_log(
            registry,
            issue,
            UNKNOWN_TOKEN_NAME,
            &format!("{launch}\nError: rate limit reached\n"),
        );
        registry.entries.get_mut(&id).unwrap().runtime = "opencode".into();
        registry.apply_provider_health_feedback(&id, Some(1));
    };
    refuse(&mut registry, 16601);
    clock.set(WATCHED_AT + 40);
    append_to_log(
        &registry,
        &success,
        &format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{HTTP_CHAT_RESPONSE}\n",
            HTTP_CHAT_RESPONSE.len()
        ),
    );
    registry.watch_in_run_exhaustion(&success);

    let at = WATCHED_AT + 41;
    clock.set(at);
    refuse(&mut registry, 16602);
    let until = zai_deadline(&pool, "glm-5.3-flash").unwrap();
    assert!((at + 24..=at + 36).contains(&until), "deadline was {}", until - at);
    registry.apply_provider_health_feedback(&success, Some(0));
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(until));
}

#[test]
fn zai_live_opencode_parts_reset_only_once_per_response() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (mut registry, pool, success) = live_native_sweep(dir.path(), 16600, "zai");
    let log = std::fs::read_to_string(&registry.entries[&success].log_path).unwrap();
    let (_, launch) = log.split_once('\n').unwrap();
    let refuse = |registry: &mut SweepRegistry, issue| {
        let id = insert_codex_entry_with_log(
            registry,
            issue,
            UNKNOWN_TOKEN_NAME,
            &format!("{launch}\nError: rate limit reached\n"),
        );
        registry.entries.get_mut(&id).unwrap().runtime = "opencode".into();
        registry.apply_provider_health_feedback(&id, Some(1));
    };
    let part = "{\"type\":\"text\",\"part\":{\"messageID\":\"one-response\",\"text\":\"ok\"}}\n";
    append_to_log(&registry, &success, part);
    registry.watch_in_run_exhaustion(&success);
    clock.set(WATCHED_AT + 1);
    refuse(&mut registry, 16601);

    clock.set(WATCHED_AT + 40);
    append_to_log(&registry, &success, part);
    registry.watch_in_run_exhaustion(&success);
    let at = WATCHED_AT + 41;
    clock.set(at);
    refuse(&mut registry, 16602);
    let until = zai_deadline(&pool, "glm-5.3-flash").unwrap();
    assert!((at + 48..=at + 72).contains(&until), "deadline was {}", until - at);
    registry.apply_provider_health_feedback(&success, Some(0));
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(until));
}

#[test]
fn zai_live_401_preserves_an_earlier_responses_observation_time() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    for rate_limit in [
        HTTP_RATE_LIMIT,
        "HTTP/1.1 429 Too Many Requests\nRetry-After: 60\n",
    ] {
        clock.set(WATCHED_AT);
        let dir = tempdir().unwrap();
        let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
        append_to_log(&registry, &sweep_id, rate_limit);
        append_to_log(
            &registry,
            &sweep_id,
            "{\"type\":\"error\",\"error\":{\"status\":401,\"message\":\"invalid API key\"}}\n",
        );
        registry.watch_in_run_exhaustion(&sweep_id);
        clock.set(WATCHED_AT + 300);
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
        assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), None);
    }
}

#[test]
fn zai_contended_live_write_is_nonblocking_and_keeps_its_original_deadline() {
    use crate::api_keys_pool::bad_marks;
    use crate::tokens_pool::locking::MkdirLock;
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = bad_marks::test_clock::pin(WATCHED_AT);
    for exits_before_retry in [false, true] {
        clock.set(WATCHED_AT);
        let dir = tempdir().unwrap();
        let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
        append_to_log(&registry, &sweep_id, HTTP_RATE_LIMIT);
        let hold = MkdirLock::acquire(&pool.join("zai/.bad_accounts.lock")).unwrap();
        let started = std::time::Instant::now();
        registry.watch_in_run_exhaustion(&sweep_id);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(hold);

        clock.set(WATCHED_AT + 20);
        if !exits_before_retry {
            registry.watch_in_run_exhaustion(&sweep_id);
        }
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
        assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 60));
    }
}

#[test]
fn zai_live_exhaustion_is_selectable_only_after_its_original_deadline() {
    use crate::api_keys_pool::{bad_marks, select::select_api_key_for};
    use crate::tokens_pool::locking::MkdirLock;

    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    let body = r#"{"error":{"code":"1310","message":"Weekly/Monthly Limit Exhausted."}}"#;
    let refusal = format!(
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: {}\r\n\r\n{body}\n",
        body.len()
    );
    let lock = MkdirLock::acquire(&pool.join("zai/.bad_accounts.lock")).unwrap();
    append_to_log(&registry, &sweep_id, &refusal);
    registry.watch_in_run_exhaustion(&sweep_id);
    clock.set(WATCHED_AT + 1);
    let select = || {
        select_api_key_for(
            &registry.config.workspace_root,
            "zai",
            None,
            Some("glm-5.3-flash"),
            None,
        )
    };
    assert!(select().is_err(), "selection sees the staged live exhaustion");
    drop(lock);
    assert!(select().is_err(), "selection commits it before another watcher poll");
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 120));
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    clock.set(WATCHED_AT + 119);
    assert!(select().is_err());
    clock.set(WATCHED_AT + 120);
    assert_eq!(select().unwrap().name, "live-seat");
}

#[test]
fn zai_exit_keeps_a_contended_refusal_visible_until_it_commits() {
    use crate::api_keys_pool::{bad_marks, select::select_api_key_for};
    use crate::tokens_pool::locking::MkdirLock;

    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    const DIAGNOSTIC: &str = "fake-provider-diagnostic";
    let refusal = HTTP_RATE_LIMIT
        .replace("Content-Length:", &format!("X-Diagnostics: {DIAGNOSTIC}\r\nContent-Length:"));
    append_to_log(&registry, &sweep_id, &refusal);
    let lock = MkdirLock::acquire(&pool.join("zai/.bad_accounts.lock")).unwrap();
    registry.watch_in_run_exhaustion(&sweep_id);
    clock.set(WATCHED_AT + 5);
    registry.apply_provider_health_feedback(&sweep_id, Some(1));

    let workspace = registry.config.workspace_root.clone();
    drop(registry);
    clock.set(WATCHED_AT + 6);
    let select = |model| select_api_key_for(&workspace, "zai", None, Some(model), None);
    assert!(select("glm-5.3-flash").is_err(), "selection must see the pending hold");
    assert!(select("glm-5.4").is_ok(), "another model class can use the key");
    let receipts = std::fs::read_dir(pool.join("zai/.proxy-responses"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert!(!receipts.is_empty(), "the refusal has a durable batch");
    for receipt in receipts {
        assert!(!std::fs::read_to_string(receipt)
            .unwrap()
            .contains(DIAGNOSTIC));
    }
    drop(lock);

    clock.set(WATCHED_AT + 59);
    assert!(select("glm-5.3-flash").is_err());
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 60));
    assert_eq!(
        std::fs::read_dir(pool.join("zai/.proxy-responses"))
            .unwrap()
            .count(),
        0
    );
    clock.set(WATCHED_AT + 60);
    assert_eq!(select("glm-5.3-flash").unwrap().name, "live-seat");
}

#[test]
fn review_zai_exit_batch_does_not_restart_an_expired_queued_refusal() {
    use crate::api_keys_pool::{bad_marks, select::select_api_key_for};
    use crate::tokens_pool::locking::MkdirLock;
    use serde_json::json;

    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    let success = json!({
        "type": "text", "timestamp": WATCHED_AT * 1000,
        "part": {"messageID": "first-response", "text": "ok"}
    });
    append_to_log(&registry, &sweep_id, &format!("{success}\n"));
    registry.watch_in_run_exhaustion(&sweep_id);
    let lock = MkdirLock::acquire(&pool.join("zai/.bad_accounts.lock")).unwrap();

    clock.set(WATCHED_AT + 10);
    append_to_log(&registry, &sweep_id, HTTP_RATE_LIMIT);
    registry.watch_in_run_exhaustion(&sweep_id);
    clock.set(WATCHED_AT + 71);
    let select = || {
        select_api_key_for(
            &registry.config.workspace_root,
            "zai",
            None,
            Some("glm-5.3-flash"),
            None,
        )
    };
    assert_eq!(select().unwrap().name, "live-seat");
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    let projected = select();
    drop(lock);
    let committed = select();
    assert!(projected.is_ok(), "queued exit replay rearmed the hold: {projected:?}");
    assert!(committed.is_ok(), "committing queued replay rearmed the hold: {committed:?}");
    assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), None);
}

#[test]
fn review_zai_operator_can_unblock_queued_evidence_without_releasing_other_scopes() {
    use crate::api_keys_pool::{bad_marks, select::select_api_key_for};
    use crate::tokens_pool::locking::MkdirLock;

    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    bad_marks::mark_bad_for_class(&pool, "zai", "live-seat", "manual hold", None, Some("glm-5.4"))
        .unwrap();
    let lock = MkdirLock::acquire(&pool.join("zai/.bad_accounts.lock")).unwrap();

    let body = r#"{"error":{"code":"1308","message":"Usage limit reached for 5 hour."}}"#;
    let refusal = format!(
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1800\r\nContent-Length: {}\r\n\r\n{body}\n",
        body.len()
    );
    append_to_log(&registry, &sweep_id, &refusal);
    registry.watch_in_run_exhaustion(&sweep_id);
    let select =
        |class| select_api_key_for(&registry.config.workspace_root, "zai", None, Some(class), None);
    assert!(select("glm-5.3-flash").is_err());
    drop(lock);

    bad_marks::unmark_for_class(&pool, "zai", "live-seat", Some("glm-5.3-flash")).unwrap();
    assert_eq!(select("glm-5.3-flash").unwrap().name, "live-seat");
    assert!(select("glm-5.4").is_err());
    clock.set(WATCHED_AT + 1);
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(select("glm-5.3-flash").unwrap().name, "live-seat");
    assert!(select("glm-5.4").is_err());
}

#[test]
fn zai_live_and_exit_ignore_quota_text_in_partial_and_complete_http_success() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    for appended in [
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
        concat!(
            "data: ",
            r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":"Weekly/Monthly Limit Exhausted."}}]}"#,
            "\r\n\r\n"
        ),
        concat!(
            "data: ",
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "\r\n\r\ndata: [DONE]\r\n\r\n"
        ),
    ] {
        append_to_log(&registry, &sweep_id, appended);
        registry.watch_in_run_exhaustion(&sweep_id);
        assert_eq!(zai_deadline(&pool, "other-model"), None);
    }
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(zai_deadline(&pool, "other-model"), None);
}

#[test]
fn zai_restarted_watch_preserves_deferred_deadlines_and_dates_new_responses() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    const RATE_LIMIT: &str =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\n\r\n";
    for poll_after_restart in [false, true] {
        clock.set(WATCHED_AT);
        let dir = tempdir().unwrap();
        let (registry, pool, sweep_id) =
            watch_zai_exhaustion(dir.path(), RATE_LIMIT, WEEKLY_TRAILER);
        assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 120));
        drop(forget_in_run_watch(&sweep_id));

        clock.set(WATCHED_AT + 300);
        if poll_after_restart {
            registry.watch_in_run_exhaustion(&sweep_id);
        }
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
        assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), None);
        assert_eq!(zai_deadline(&pool, "other-model"), None);

        clock.set(WATCHED_AT + 310);
        append_to_log(&registry, &sweep_id, RATE_LIMIT);
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
        assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 370));
    }
}

#[test]
fn zai_live_watch_ignores_bytes_and_refusals_outside_its_dispatch() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), 16600, "zai");
    let log = &registry.entries[&sweep_id].log_path;
    let launch = std::fs::read(log).unwrap();
    let mut bytes = vec![b'x'; crate::api_keys_pool::live_watch::MAX_READ_PER_POLL as usize];
    bytes[0] = 0xff;
    bytes.extend_from_slice(b"\nError: Weekly/Monthly Limit Exhausted.\n");
    bytes.extend_from_slice(&launch);
    bytes.extend_from_slice(b"Error: Weekly/Monthly Limit Exhausted.\nRetry-After: 120\n");
    bytes.extend_from_slice(b"==== loom-daemon dispatch: t sweep_id=other issue=16600 ====\n");
    bytes.extend_from_slice(b"Error: Weekly/Monthly Limit Exhausted.\n");
    std::fs::write(log, bytes).unwrap();
    registry.watch_in_run_exhaustion(&sweep_id);
    assert_eq!(zai_deadline(&pool, "other-model"), None);
    registry.watch_in_run_exhaustion(&sweep_id);
    assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 120));
    clock.set(WATCHED_AT + 121);
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    assert_eq!(zai_deadline(&pool, "other-model"), None);
}

#[test]
fn zai_new_refusal_after_a_watched_exhaustion_uses_its_own_time() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = watch_zai_exhaustion(dir.path(), "", WEEKLY_TRAILER);
    assert_eq!(zai_deadline(&pool, "other-model"), Some(WATCHED_AT + 120));
    clock.set(WATCHED_AT + 300);
    append_to_log(
        &registry,
        &sweep_id,
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 0\r\n\r\n",
    );
    for _ in 0..2 {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
        assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), Some(WATCHED_AT + 360));
        assert_eq!(zai_deadline(&pool, "other-model"), None);
    }
}

#[test]
fn zai_busy_watcher_dates_each_appended_response_before_exit() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let clock = crate::api_keys_pool::bad_marks::test_clock::pin(WATCHED_AT);
    for retry_live in [false, true] {
        clock.set(WATCHED_AT);
        let dir = tempdir().unwrap();
        let (registry, pool, id) = live_native_sweep(dir.path(), 16600, "zai");
        let lock = pool.join("zai/.bad_accounts.lock");
        std::fs::create_dir(&lock).unwrap();
        for (offset, retry) in [(0, 5), (10, 60)] {
            clock.set(WATCHED_AT + offset);
            append_to_log(&registry, &id, &format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {retry}\r\nContent-Length: 0\r\n\r\n"
            ));
            registry.watch_in_run_exhaustion(&id);
        }
        clock.set(WATCHED_AT + 80);
        std::fs::remove_dir(lock).unwrap();
        if retry_live {
            registry.watch_in_run_exhaustion(&id);
        }
        registry.apply_provider_health_feedback(&id, Some(1));
        assert_eq!(zai_deadline(&pool, "glm-5.3-flash"), None);
    }
}

#[test]
fn zai_live_cursor_leaves_earlier_refusals_for_exit_ingest() {
    use crate::api_keys_pool::bad_marks;
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _clock = bad_marks::test_clock::pin(WATCHED_AT);
    let dir = tempdir().unwrap();
    let transient = serde_json::json!({"type":"error", "timestamp":(WATCHED_AT-1)*1000,
        "error":{"status":429,"message":"rate limit"}});
    let (registry, pool, sweep_id) =
        watch_zai_exhaustion(dir.path(), &format!("{transient}\n"), WEEKLY_TRAILER);
    let marks = || bad_marks::read_marks(&pool, "zai").unwrap();
    assert_eq!(marks().len(), 1);
    assert_eq!(marks()[0].model_class, None);
    registry.apply_provider_health_feedback(&sweep_id, Some(1));
    let earlier = marks()
        .into_iter()
        .find(|m| m.model_class.is_some())
        .unwrap();
    assert_eq!(earlier.observed_at, Some(WATCHED_AT - 1));
    assert!((WATCHED_AT + 23..=WATCHED_AT + 35).contains(&earlier.resets_at.unwrap()));
}

/// Mark a live sweep in-run at `T`, move the clock to `exit_at`, run the exit
/// feedback, and return (in-run mark, marks after exit, exit metric count).
fn mark_live_then_exit(
    issue: u32,
    provider_line: &str,
    exit_at: impl FnOnce(u64) -> u64,
) -> (crate::api_keys_pool::BadMark, Vec<crate::api_keys_pool::BadMark>, usize) {
    use crate::api_keys_pool::bad_marks::test_clock;
    const T: u64 = 1_791_590_400;
    let dir = tempdir().unwrap();
    let (registry, pool, sweep_id) = live_native_sweep(dir.path(), issue, "loomtest");
    let clock = test_clock::pin(T);
    registry.watch_in_run_exhaustion(&sweep_id);
    append_to_log(&registry, &sweep_id, provider_line);
    let ((), live) = crate::observability::ops::capture::capture(|| {
        registry.watch_in_run_exhaustion(&sweep_id);
    });
    assert_eq!(live.metrics.len(), 1, "{:?}", live.metrics);
    let [in_run] = seat_marks(&pool)
        .try_into()
        .expect("exactly one in-run mark");
    assert_eq!(in_run.marked_at, T);

    clock.set(exit_at(in_run.resets_at.expect("a timed hold")));
    let ((), exit) = crate::observability::ops::capture::capture(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });
    (in_run, seat_marks(&pool), exit.metrics.len())
}

/// #11286 (Judge P2): the exit pass runs a reaper tick or more after the
/// in-run mark. Re-reading the same evidence must reuse the deadline the
/// watcher wrote — not `exit time + window`, which would push the hold out
/// and record a second `loom.pool.account_marks` point.
#[test]
fn an_exit_after_the_in_run_mark_keeps_its_deadline_and_counts_once() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (in_run, after, exit_metrics) =
        mark_live_then_exit(76, "Error: insufficient balance for this account\n", |_| {
            1_791_590_400 + 120
        });
    assert_eq!(in_run.resets_at, Some(1_791_590_400 + 6 * 3600), "default horizon from T");
    assert_eq!(after, vec![in_run], "deadline unchanged, mark not rewritten");
    assert_eq!(exit_metrics, 0, "a single metric point across both checks");
}

/// The same for a provider's relative `retry-after`: it is relative to when
/// it was printed, which the watcher saw, not to when the run exited.
#[test]
fn an_exit_replaying_a_relative_retry_after_keeps_its_deadline() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (in_run, after, exit_metrics) = mark_live_then_exit(
        77,
        "Error: insufficient balance for this account; Retry-After: 3600\n",
        |_| 1_791_590_400 + 300,
    );
    assert_eq!(in_run.resets_at, Some(1_791_590_400 + 3600), "{}", in_run.reason);
    assert!(in_run.reason.contains("provider-reported reset"), "{}", in_run.reason);
    assert_eq!(after, vec![in_run]);
    assert_eq!(exit_metrics, 0);
}

/// An exit after the in-run hold already lapsed replays old evidence: it
/// must not open a fresh hold (nor count one).
#[test]
fn an_exit_after_the_in_run_deadline_opens_no_fresh_hold() {
    let _serial = LIVE_WATCH_TESTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (in_run, after, exit_metrics) =
        mark_live_then_exit(78, "Error: insufficient balance for this account\n", |deadline| {
            deadline + 60
        });
    assert_eq!(after, vec![in_run], "the lapsed mark is not renewed");
    assert_eq!(exit_metrics, 0);
}

// ---- #15824: the shared Codex core covers this path too ----

/// #15824: the v3 `requested_model` warning (#14121) and the v4
/// `effort`/`tier` line (#14141) landed only in the role-tick copy of the
/// Codex bridge, so sweeps and steps — which come through here — never logged
/// them. Both now come from the shared core, under this path's own prefix.
#[test]
fn provider_health_feedback_logs_the_dropped_pin_and_the_applied_speed_settings() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        79,
        "profile-pin",
        "# LOOM_TERMINAL_RESULT v=3 provider=codex account=profile-pin \
         category=TOKEN_EXHAUSTED exit_code=1 model=none requested_model=gpt-5-codex\n",
    );

    let logs = crate::test_log_capture::capture_logs(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });

    let dropped: Vec<&String> = logs
        .iter()
        .filter(|(level, msg)| {
            *level == log::Level::Warn && msg.contains("dropped the pinned model")
        })
        .map(|(_, msg)| msg)
        .collect();
    assert_eq!(dropped.len(), 1, "{logs:?}");
    assert!(
        dropped[0].starts_with("sweep_registry: ") && dropped[0].contains("'gpt-5-codex'"),
        "{}",
        dropped[0]
    );
    // A v3 record carries no speed settings: nothing may claim it applied any.
    assert!(logs.iter().all(|(_, msg)| !msg.contains("applied effort=")), "{logs:?}");

    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        80,
        "profile-speed",
        "# LOOM_TERMINAL_RESULT v=4 provider=codex account=profile-speed \
         category=TOKEN_EXHAUSTED exit_code=1 model=none effort=high tier=fast\n",
    );

    let logs = crate::test_log_capture::capture_logs(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });

    let applied: Vec<&String> = logs
        .iter()
        .filter(|(level, msg)| {
            *level == log::Level::Info && msg.contains("applied effort=high tier=fast")
        })
        .map(|(_, msg)| msg)
        .collect();
    assert_eq!(applied.len(), 1, "{logs:?}");
    assert!(
        applied[0].starts_with("sweep_registry: ") && applied[0].contains(&sweep_id),
        "{}",
        applied[0]
    );
    assert!(
        logs.iter()
            .all(|(_, msg)| !msg.contains("dropped the pinned model")),
        "{logs:?}"
    );
    // The record still lands as account health, as every other record does.
    let id = AccountId {
        provider: AccountProvider::Codex,
        name: "profile-speed".into(),
    };
    assert!(
        tokens_pool::account_health(dir.path(), &id)
            .unwrap()
            .is_some_and(|health| health.cooldown_until.is_some()),
        "a v4 TOKEN_EXHAUSTED record still holds the account"
    );
}

/// The shared core's mismatch guard is this path's too: a record naming an
/// account the sweep did not spawn against is ignored under the sweep prefix
/// and writes no health for anyone.
#[test]
fn provider_health_feedback_ignores_a_record_for_another_account() {
    let dir = tempdir().unwrap();
    let (mut registry, _record_log) = fixture_registry(dir.path());
    let sweep_id = insert_codex_entry_with_log(
        &mut registry,
        81,
        "profile-spawned",
        "# LOOM_TERMINAL_RESULT v=2 provider=codex account=profile-other \
         category=TOKEN_EXHAUSTED exit_code=1 model=none\n",
    );

    let logs = crate::test_log_capture::capture_logs(|| {
        registry.apply_provider_health_feedback(&sweep_id, Some(1));
    });

    let ignored: Vec<&String> = logs
        .iter()
        .filter(|(_, msg)| msg.contains("ignored mismatched Codex terminal feedback"))
        .map(|(_, msg)| msg)
        .collect();
    assert_eq!(ignored.len(), 1, "{logs:?}");
    assert!(
        ignored[0].starts_with("sweep_registry: ") && ignored[0].contains(&sweep_id),
        "{}",
        ignored[0]
    );
    for name in ["profile-spawned", "profile-other"] {
        let id = AccountId {
            provider: AccountProvider::Codex,
            name: name.into(),
        };
        assert!(
            tokens_pool::account_health(dir.path(), &id)
                .unwrap()
                .is_none(),
            "a mismatched record must write no health for {name}"
        );
    }
}

/// #16599: the bridge reads only the requested dispatch's own section of an
/// append-mode log. A tool result echoing `sweep_id=<id>` must not hide the
/// current launch, and a later dispatch's refusal is not this one's.
#[test]
fn the_bridge_reads_only_the_requested_dispatchs_section() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    use crate::api_keys_pool::ingest::LAUNCH_RECORD_PREFIX;
    let marker = crate::sweep_registry::DISPATCH_HEADER_MARKER;
    let launch = |_: ()| {
        format!(
            "{LAUNCH_RECORD_PREFIX}{}",
            serde_json::json!({
                "schema": 1, "runtime": "opencode", "model": "glm-5.3-flash",
                "credentialSource": "pool", "credentialProvider": "loomtest",
                "credentialAccount": "rate-seat",
            })
        )
    };
    let write = |registry: &SweepRegistry, sweep_id: &str, item: u32, body: String| {
        let log = registry.entries.get(sweep_id).unwrap().log_path.clone();
        std::fs::write(&log, body).unwrap();
        let _ = item;
    };

    // (a) A tool result that prints this sweep's own ID, then the 1302.
    let dir = tempdir().unwrap();
    let (registry, id) = step_sweep_on_rate_seat(dir.path(), 16_610, "");
    write(
        &registry,
        &id,
        16_610,
        format!(
            "{marker} sweep_id={id} item=16610\n{}\n# LOOM_CLI_START runtime=opencode\n\
             {{\"type\":\"tool_result\",\"output\":\"sweep_id={id}\"}}\n\
             {CAPTURED_ZAI_RATE_LIMIT_EVENT}\n",
            launch(())
        ),
    );
    registry.apply_provider_health_feedback(&id, Some(1));
    assert_eq!(
        take_refusal(&id),
        Some(ProviderRefusal::RateLimited),
        "echoed id hid the launch"
    );

    // (b) The requested dispatch ended on a 500; the NEXT dispatch's 1302 is
    // not its refusal.
    let dir = tempdir().unwrap();
    let (registry, id) = step_sweep_on_rate_seat(dir.path(), 16_611, "");
    write(
        &registry,
        &id,
        16_611,
        format!(
            "{marker} sweep_id={id} item=16611\n{}\n\
             {{\"type\":\"error\",\"error\":{{\"status\":500}}}}\n\
             {marker} sweep_id=step-builder-16611-2 item=16611\n{}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n",
            launch(()),
            launch(())
        ),
    );
    registry.apply_provider_health_feedback(&id, Some(1));
    assert_eq!(take_refusal(&id), None, "a later dispatch's refusal was read as this one's");
}
