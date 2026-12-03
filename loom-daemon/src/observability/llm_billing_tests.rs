use super::*;

fn attrs(b: &LlmBilling) -> TraceAttributes {
    let mut a = TraceAttributes::new();
    b.stamp(&mut a);
    a
}

#[test]
fn oauth_pool_claude_is_subscription() {
    let a = attrs(&LlmBilling::for_runtime("claude", None, false));
    assert_eq!(a["llm.billing"], "subscription");
    assert_eq!(a["llm.credential.kind"], "oauth-pool");
    assert!(!a.contains_key("llm.provider.profile"));
}

#[test]
fn codex_seat_is_subscription() {
    let a = attrs(&LlmBilling::for_runtime("codex", None, false));
    assert_eq!(a["llm.billing"], "subscription");
    assert_eq!(a["llm.credential.kind"], "chatgpt-seat");
}

#[test]
fn metered_backstop_is_api_key() {
    let a = attrs(&LlmBilling::for_runtime("claude", Some("quick-cerebras"), true));
    assert_eq!(a["llm.billing"], "api");
    assert_eq!(a["llm.credential.kind"], "api-key");
    assert_eq!(a["llm.provider.profile"], "quick-cerebras");
}

#[test]
fn zai_coding_plan_is_subscription_and_cerebras_is_api() {
    let zai = attrs(&LlmBilling::native(Some("zai-flash"), Some("subscription"), true, "pool"));
    assert_eq!(zai["llm.billing"], "subscription");
    assert_eq!(zai["llm.credential.kind"], "api-key");
    assert_eq!(zai["llm.provider.profile"], "zai-flash");
    // Undeclared + credentialed defaults to metered.
    let cerebras = attrs(&LlmBilling::native(Some("quick-cerebras"), None, true, "env"));
    assert_eq!(cerebras["llm.billing"], "api");
    assert_eq!(cerebras["llm.credential.kind"], "api-key");
    let gateway = attrs(&LlmBilling::native(Some("x"), Some("subscription"), true, "gateway"));
    assert_eq!(gateway["llm.billing"], "subscription");
    assert_eq!(gateway["llm.credential.kind"], "api-key");
    let undeclared = attrs(&LlmBilling::native(Some("x"), None, true, "gateway"));
    assert_eq!(undeclared["llm.billing"], "api");
    assert_eq!(undeclared["llm.credential.kind"], "api-key");
}

/// #16194 (operator ruling 2026-12-01, reversing #10749's gateway rule): the
/// profile's declaration wins and the gateway is only the default. Only a
/// declared `subscription` crosses the gateway unchanged; every other input
/// is `api`/`api-key` exactly as before.
#[test]
fn gateway_route_defaults_to_api_unless_the_profile_declares_subscription() {
    for declared in [
        None,
        Some("api"),
        Some("local"),
        Some("unknown"),
        Some("garbage"),
    ] {
        let b = LlmBilling::native(Some("x"), declared, true, "gateway");
        assert_eq!(b.billing, "api", "{declared:?}");
        assert_eq!(b.credential_kind.as_deref(), Some("api-key"), "{declared:?}");
    }
    let b = LlmBilling::native(Some("x"), Some("subscription"), false, "gateway");
    assert_eq!(b.billing, "subscription");
    assert_eq!(b.credential_kind, None);
}

#[test]
fn local_omits_credential_kind_and_unknown_is_never_guessed() {
    let local = attrs(&LlmBilling::native(Some("lm"), Some("local"), false, "none"));
    assert_eq!(local["llm.billing"], "local");
    assert!(!local.contains_key("llm.credential.kind"));
    let unknown = attrs(&LlmBilling::native(Some("k"), None, false, "none"));
    assert_eq!(unknown["llm.billing"], "unknown");
    assert!(!unknown.contains_key("llm.credential.kind"));
    assert_eq!(
        attrs(&LlmBilling::for_runtime("mystery", None, false))["llm.billing"],
        "unknown"
    );
}

#[test]
fn parse_rejects_free_text() {
    assert!(LlmBilling::parse("sk-secret", None, None).is_none());
    let b = LlmBilling::parse("api", Some("/home/x/token"), None).unwrap();
    assert_eq!(b.credential_kind, None);
}

#[test]
fn launches_that_disagree_on_billing_agree_on_unknown() {
    let sub = LlmBilling::for_runtime("claude", None, false);
    let api = LlmBilling::native(Some("quick-cerebras"), None, true, "pool");
    assert_eq!(LlmBilling::agreed([sub.clone(), api]), LlmBilling::unknown());
    assert_eq!(LlmBilling::agreed([]), LlmBilling::unknown());
    assert_eq!(LlmBilling::agreed([sub.clone(), sub.clone()]), sub);
    // An unstamped launch is unknown, so it never yields to a stamped one.
    let unstamped = LlmBilling::of_launch(&TraceAttributes::new());
    assert_eq!(LlmBilling::agreed([sub, unstamped]), LlmBilling::unknown());
}

#[test]
fn agreed_keeps_only_the_shared_kind_and_profile() {
    let a = LlmBilling::native(Some("quick-cerebras"), None, true, "pool");
    let b = LlmBilling::native(Some("gemini-flash"), None, true, "pool");
    let agreed = LlmBilling::agreed([a, b]);
    assert_eq!(agreed.billing, "api");
    assert_eq!(agreed.credential_kind.as_deref(), Some("api-key"));
    assert_eq!(agreed.profile, None);
}

/// #14167: the pool kind is the per-run attribution the issue asks for, so
/// the gateway's span `keep_keys` must forward it — before this, every
/// runtime stamped it and the collector stripped it, which is exactly why
/// the fleet's `loom.runtime.run` rows had no pool attribution.
///
/// #16195: the same held for the other two keys this module owns, so a store
/// fed through the collector could not group spend by billing class or by
/// profile. The allowlist is asserted against `KEYS` as a whole: a class is
/// only a split once the store can group by it.
#[test]
fn the_collector_keeps_every_billing_key_on_runtime_spans() {
    let config = include_str!("../../../defaults/observability/collector/config.yaml");
    let mut current = String::new();
    let mut span_allowlist = None;
    for line in config.lines() {
        if let Some(name) = line.trim().strip_prefix("- context: ") {
            current = name.trim().to_string();
        }
        if current == "span" && line.contains("keep_keys(") {
            span_allowlist = Some(line);
        }
    }
    let Some(line) = span_allowlist else {
        panic!("the collector config declares no span keep_keys allowlist");
    };
    let quoted: Vec<&str> = line.split('"').collect();
    for key in KEYS {
        assert!(
            quoted.contains(key),
            "{key} is dropped at export; the span keep_keys must list it"
        );
    }
}
