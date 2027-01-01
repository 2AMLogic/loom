//! `champion.mergeBatch` resolution and the §3 route matrix (#17954).

use serde_json::json;

use super::*;

fn config(batch: serde_json::Value) -> serde_json::Value {
    json!({ "champion": { "mergeBatch": batch } })
}

#[test]
fn defaults_are_off_with_the_adr_bounds() {
    let s = resolve_from(None, &json!({})).unwrap();
    assert_eq!(s, Settings::default());
    assert!(!s.enabled && !s.configured);
    assert_eq!((s.bounds.min_members, s.bounds.max_members), (3, 8));
    assert_eq!(s.bounds.max_diff_lines, 1500);
    assert_eq!((s.max_age_hours, s.max_consecutive_aborts), (12, 3));
    // A null value is the same as no value.
    assert_eq!(resolve_from(None, &config(json!(null))).unwrap(), s);
}

#[test]
fn explicit_bounds_are_taken_as_written() {
    let s = resolve_from(
        None,
        &config(json!({
            "enabled": true, "minMembers": 2, "maxMembers": 50, "maxDiffLines": 9000,
            "maxAgeHours": 4, "maxConsecutiveAborts": 1
        })),
    )
    .unwrap();
    assert!(s.enabled && s.configured);
    assert_eq!((s.bounds.min_members, s.bounds.max_members), (2, 50));
    assert_eq!(s.bounds.max_diff_lines, 9000);
    assert_eq!((s.max_age_hours, s.max_consecutive_aborts), (4, 1));
}

#[test]
fn an_unknown_key_or_an_invalid_value_is_an_error() {
    for bad in [
        json!({ "enabled": true, "maxMember": 4 }),
        json!({ "enabled": "yes" }),
        json!({ "enabled": true, "minMembers": 0 }),
        json!({ "enabled": true, "minMembers": 1 }),
        json!({ "enabled": true, "minMembers": 5, "maxMembers": 4 }),
        json!({ "enabled": true, "maxMembers": 51 }),
        json!({ "enabled": true, "maxDiffLines": -1 }),
        json!({ "enabled": true, "maxDiffLines": 1.5 }),
        json!({ "enabled": true, "maxAgeHours": 0 }),
        json!({ "enabled": true, "maxAgeHours": "12" }),
        json!({ "enabled": true, "maxConsecutiveAborts": 0 }),
        json!({ "enabled": true, "maxConsecutiveAborts": 5_000_000_000_u64 }),
        json!(true),
        json!([]),
    ] {
        let err = resolve_from(None, &config(bad.clone())).unwrap_err();
        assert!(err.contains("champion.mergeBatch") || err.contains("bounds"), "{bad}: {err}");
    }
}

#[test]
fn the_override_only_turns_batching_off() {
    let on = config(json!({ "enabled": true }));
    for off in ["0", "false", "no", "OFF", " off "] {
        let s = resolve_from(Some(off), &on).unwrap();
        assert!(!s.enabled && s.configured, "{off}");
    }
    // A truthy override changes nothing: it never turns batching on.
    for truthy in ["1", "true", "yes", "on"] {
        assert!(!resolve_from(Some(truthy), &json!({})).unwrap().enabled, "{truthy}");
        assert!(
            !resolve_from(Some(truthy), &config(json!({ "enabled": false })))
                .unwrap()
                .enabled
        );
        assert!(resolve_from(Some(truthy), &on).unwrap().enabled);
    }
    assert!(resolve_from(Some(""), &on).unwrap().enabled);
    assert!(resolve_from(Some("maybe"), &on).unwrap_err().contains(ENV));
    // The override does not hide a broken config.
    assert!(resolve_from(Some("off"), &config(json!({ "bogus": 1 }))).is_err());
}

fn rules() -> Rules {
    Rules {
        queue_methods: Vec::new(),
        merge_commits_allowed: true,
        direct_method: "merge".to_string(),
        authorization_bound: None,
    }
}

fn queue_rules() -> Rules {
    Rules {
        queue_methods: vec![Some("MERGE".to_string())],
        authorization_bound: Some(true),
        ..rules()
    }
}

fn facts(mode: MergeMode, rules: Rules) -> RouteFacts<'static> {
    RouteFacts {
        forge: "github",
        mode: Ok(mode),
        rules: Ok(rules),
        floor: Some("0.21.0"),
        own_version: "0.21.0",
        first_batch_aware: "0.20.217",
    }
}

#[test]
fn the_two_supported_routes() {
    assert_eq!(route(&facts(MergeMode::Direct, rules())), Ok(Route::Direct));
    assert_eq!(route(&facts(MergeMode::Queue, queue_rules())), Ok(Route::Queue));
}

#[test]
fn the_mode_and_the_queue_rule_must_agree() {
    let err = route(&facts(MergeMode::Direct, queue_rules())).unwrap_err();
    assert!(err.contains("bypass"), "{err}");
    let err = route(&facts(MergeMode::Queue, rules())).unwrap_err();
    assert!(err.contains("no `merge_queue` rule"), "{err}");
}

#[test]
fn a_queue_needs_the_merge_method_and_the_app_binding() {
    for method in [Some("SQUASH"), Some("REBASE"), None] {
        let wrong = Rules {
            queue_methods: vec![Some("MERGE".to_string()), method.map(str::to_string)],
            ..queue_rules()
        };
        let err = route(&facts(MergeMode::Queue, wrong)).unwrap_err();
        assert!(err.contains("not `MERGE`"), "{err}");
    }
    for (bound, says) in [
        (Some(false), "not a required check"),
        (None, "could not be read"),
    ] {
        let unbound = Rules {
            authorization_bound: bound,
            ..queue_rules()
        };
        let err = route(&facts(MergeMode::Queue, unbound)).unwrap_err();
        assert!(err.contains(says), "{err}");
    }
}

#[test]
fn only_a_merge_commit_lands_a_batch() {
    let no_merge_commits = Rules {
        merge_commits_allowed: false,
        ..rules()
    };
    assert!(route(&facts(MergeMode::Direct, no_merge_commits)).is_err());
    for method in ["squash", "rebase"] {
        let other = Rules {
            direct_method: method.to_string(),
            ..rules()
        };
        let err = route(&facts(MergeMode::Direct, other)).unwrap_err();
        assert!(err.contains(method), "{err}");
    }
}

#[test]
fn unreadable_inputs_and_other_forges_are_refused() {
    let unreadable = RouteFacts {
        rules: Err("HTTP 403".to_string()),
        ..facts(MergeMode::Direct, rules())
    };
    assert!(route(&unreadable).unwrap_err().contains("HTTP 403"));
    let bad_mode = RouteFacts {
        mode: Err("invalid merge mode \"queued\"".to_string()),
        ..facts(MergeMode::Direct, rules())
    };
    assert!(route(&bad_mode).unwrap_err().contains("queued"));
    for forge in ["gitea", "gitlab", ""] {
        let other = RouteFacts {
            forge,
            ..facts(MergeMode::Direct, rules())
        };
        assert!(route(&other).unwrap_err().contains("not supported"), "{forge}");
    }
}

#[test]
fn the_fleet_floor_must_exclude_every_daemon_without_batch_support() {
    let with = |floor: Option<&'static str>, own: &'static str| RouteFacts {
        floor,
        own_version: own,
        ..facts(MergeMode::Direct, rules())
    };
    // Missing, unreadable, below the first batch-aware daemon, or below the
    // deciding daemon: refused.
    for (floor, own) in [
        (None, "0.21.0"),
        (Some(""), "0.21.0"),
        (Some("latest"), "0.21.0"),
        (Some("0.21"), "0.21.0"),
        // A build of `main` carries the release number of a daemon without
        // batch support: its own version is not enough.
        (Some("0.20.216"), "0.20.216"),
        (Some("0.20.9"), "0.20.9"),
        (Some("0.20.300"), "0.21.0"),
    ] {
        assert!(route(&with(floor, own)).is_err(), "{floor:?} / {own}");
    }
    let low = route(&with(Some("0.20.216"), "0.20.216")).unwrap_err();
    assert!(low.contains("at least 0.20.217"), "{low}");
    // Numeric, not lexical: 0.20.217 is above 0.20.216 and 0.20.99 is not.
    assert_eq!(route(&with(Some("0.20.217"), "0.20.217")), Ok(Route::Direct));
    assert_eq!(route(&with(Some("v0.22.0"), "0.21.4")), Ok(Route::Direct));
    // A first version that cannot be read refuses rather than admitting all.
    let unknown_first = RouteFacts {
        first_batch_aware: "next",
        ..with(Some("0.22.0"), "0.21.4")
    };
    assert!(route(&unknown_first).is_err());
    assert!(route(&with(Some("0.20.99"), "0.20.99")).is_err());
}
