//! Tests for [`super`] — post-hoc automatic bad-marking from a launch log
//! (#8424 item 1), including the auth-vs-exhaustion split (item 5) and the
//! model-class scoping of an automatic mark (item 3).

use super::*;
use crate::api_keys_pool::classify::CAPTURED_OPENCODE_AUTH_EVENT;
use crate::api_keys_pool::{paths, registry, select};

const PROVIDER: &str = "loomtest";
const ANCHOR: &str = "==== loom-daemon dispatch: sweep_id=sweep-issue-8424-1 ====";
/// A fixed instant for the tests that pin the bad-mark clock (2026-10-08).
const T0: u64 = 1_791_500_000;

/// A workspace with `names` registered under [`PROVIDER`] in its per-repo
/// pool — the same layout `worker_spawn::credential` selects from.
fn workspace(names: &[&str]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = paths::per_repo_api_keys_dir(tmp.path());
    for name in names {
        registry::add(&root, PROVIDER, name, "LOOM_TEST_KEY_8424", "fake-key", false).unwrap();
    }
    tmp
}

fn pool_root(workspace: &Path) -> std::path::PathBuf {
    paths::per_repo_api_keys_dir(workspace)
}

/// The exact line `worker_spawn::run` writes before `exec`ing a native
/// harness (same keys, same order).
fn launch_line(source: &str, account: Option<&str>, model: &str) -> String {
    format!(
        "{LAUNCH_RECORD_PREFIX}{}",
        serde_json::json!({
            "schema": 1,
            "runtime": "opencode",
            "provider": "zai-coding-plan",
            "model": model,
            "profile": "zai-flash",
            "effort": null,
            "credentialSource": source,
            "credentialProvider": if source == "pool" { Some(PROVIDER) } else { None },
            "credentialAccount": account,
            "usage": "native-json-events",
            "billing": "not-measured",
        })
    )
}

/// A whole retained log: dispatch anchor, Loom's markers, then the harness's
/// own output.
fn log(source: &str, account: Option<&str>, model: &str, harness_output: &str) -> String {
    format!(
        "{ANCHOR}\n{}\nspawn-worker: runtime=opencode (from config)\n# LOOM_CLI_START \
         runtime=opencode\n{harness_output}\n",
        launch_line(source, account, model)
    )
}

fn active(workspace: &Path, name: &str, class: Option<&str>) -> Option<BadMark> {
    bad_marks::active_mark_for_class(
        &pool_root(workspace),
        PROVIDER,
        name,
        class,
        bad_marks::epoch_now(),
    )
    .unwrap()
}

/// The acceptance criterion for item 1: a real failed spawn's log results in
/// an automatic `mark_bad` call, and the account drops out of selection.
#[test]
fn an_exhaustion_in_a_launch_log_bad_marks_the_pool_account_automatically() {
    let tmp = workspace(&["alpha", "beta"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        "Error: insufficient balance for this account",
    );

    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.provider, PROVIDER);
    assert_eq!(feedback.account, "alpha");
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert!(feedback.mark.is_some(), "{}", feedback.detail);
    assert!(feedback.detail.contains("bad-marked"), "{}", feedback.detail);

    // It is a real mark, and selection now skips the marked account.
    assert!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).is_some());
    let chosen = select::select_api_key_for(
        tmp.path(),
        PROVIDER,
        Some("LOOM_TEST_KEY_8424"),
        Some("glm-5.3-flash"),
        None,
    )
    .unwrap();
    assert_eq!(chosen.name, "beta");
}

/// The proxy's own immediate mark for `alpha`, written with the real
/// cooldown its classification carries (60s rate-limited, 6h exhausted).
fn proxy_mark(workspace: &Path, classification: Classification) -> BadMark {
    bad_marks::mark_bad_for_class(
        &pool_root(workspace),
        PROVIDER,
        "alpha",
        &format!("{} (classified at the egress proxy)", classification.label()),
        classification.default_cooldown_secs(),
        Some("glm-5.3-flash"),
    )
    .unwrap()
}

/// #8699 AC2's double-mark guard, same-strength case: the egress proxy
/// already marked this exact `(account, class)` as exhausted (6h) at request
/// time, so the exit-code pass over a log that also reads "exhausted" finds a
/// mark that already covers its horizon and leaves it alone.
///
/// The clock is pinned (#10955) so this is the same-second case; the next
/// test pins the writes a second (and ~90s) apart on purpose (#9847).
#[test]
fn an_equally_strong_proxy_mark_is_not_rewritten_by_the_exit_code_path() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha", "beta"]);
    let proxy = proxy_mark(tmp.path(), Classification::Exhausted);

    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();

    assert_eq!(feedback.mark, Some(proxy.clone()));
    assert!(feedback.detail.contains("already bad-marked"), "{}", feedback.detail);
    assert_eq!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).unwrap(), proxy);
    assert!(active(tmp.path(), "beta", Some("glm-5.3-flash")).is_none());
}

/// The other side of the second boundary (#10955 / #9847): an equally long
/// proxy mark written an earlier second -- or, as in production, a minute or
/// so earlier -- is still equally strong, so it is left alone rather than
/// rewritten with a slid horizon.
#[test]
fn an_equally_long_proxy_mark_from_an_earlier_second_is_left_alone() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha", "beta"]);
    let proxy = proxy_mark(tmp.path(), Classification::Exhausted);
    assert_eq!(proxy.marked_at, T0);

    // One second later, and again ~90s later (the realistic proxy -> exit-code gap).
    for later in [T0 + 1, T0 + 90] {
        clock.set(later);
        let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
        let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();

        assert_eq!(feedback.mark, Some(proxy.clone()));
        assert!(feedback.detail.contains("already bad-marked"), "{}", feedback.detail);
        assert_eq!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).unwrap(), proxy);
    }
}

/// The upgrade case still holds when the weaker mark is backdated: strength
/// is compared, so a 60s `rate-limited` mark never covers a 6h exhaustion.
#[test]
fn a_backdated_rate_limited_mark_is_still_upgraded_to_exhausted() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    let weak = proxy_mark(tmp.path(), Classification::RateLimited);
    clock.set(T0 + 30);
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let mark = feedback.mark.unwrap();
    assert_ne!(mark, weak);
    assert_eq!(mark.marked_at, T0 + 30);
    assert_eq!(mark.resets_at, Some(T0 + 30 + 6 * 3600));
    assert!(feedback.detail.contains("from the launch log"), "{}", feedback.detail);
}

/// The duplicate window is bounded (#9847): an equally strong mark that has
/// mostly run out is not a duplicate of a fresh exhaustion signal, so the
/// fresh signal re-arms the full horizon instead of letting the account back
/// into rotation minutes later.
#[test]
fn a_mostly_elapsed_equally_strong_mark_is_re_armed_by_a_fresh_signal() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    let stale = proxy_mark(tmp.path(), Classification::Exhausted);
    let later = T0 + 5 * 3600;
    clock.set(later);
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let mark = feedback.mark.unwrap();
    assert_ne!(mark, stale);
    assert_eq!(mark.resets_at, Some(later + 6 * 3600));
    assert_eq!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).unwrap(), mark);
}

/// #8699 Judge finding: a bare 429 marks `rate-limited` (the proxy's real
/// 60s) first-error-wins; when the retained log then proves exhaustion, the
/// exit-code pass must UPGRADE to the 6h mark — not skip because "some" mark
/// is active, which returned an exhausted account to rotation after 60s.
#[test]
fn an_exhausted_log_upgrades_a_weaker_rate_limited_proxy_mark() {
    let tmp = workspace(&["alpha", "beta"]);
    let proxy = proxy_mark(tmp.path(), Classification::RateLimited);
    assert_eq!(proxy.resets_at, Some(proxy.marked_at + 60));

    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();

    let upgraded = feedback.mark.expect("an exhaustion must be marked");
    assert_ne!(upgraded, proxy);
    assert!(upgraded.reason.contains("exhausted"), "{}", upgraded.reason);
    assert!(upgraded.resets_at.unwrap() >= proxy.marked_at + 6 * 3600);
    assert!(feedback.detail.contains("bad-marked"), "{}", feedback.detail);
    assert!(!feedback.detail.contains("already"), "{}", feedback.detail);
    assert_eq!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).unwrap(), upgraded);
}

/// The other direction, which also covers two concurrent unproxied launches
/// on one account: a weaker rate-limit signal arriving after a 6h exhaustion
/// mark must never shorten it.
#[test]
fn a_rate_limited_log_never_downgrades_a_stronger_exhausted_mark() {
    let tmp = workspace(&["alpha"]);
    let strong = proxy_mark(tmp.path(), Classification::Exhausted);

    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "warning: rate limit hit");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();

    assert_eq!(feedback.classification, Classification::RateLimited);
    assert_eq!(feedback.mark, Some(strong.clone()));
    assert!(feedback.detail.contains("already bad-marked"), "{}", feedback.detail);
    assert_eq!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).unwrap(), strong);
}

/// Account-wide and class-scoped evidence have independent deadlines and
/// recoveries even when a broader hold already blocks the account.
#[test]
fn escalate_respects_mark_scope() {
    let tmp = workspace(&["alpha"]);
    let root = pool_root(tmp.path());
    bad_marks::mark_bad(&root, PROVIDER, "alpha", "wide", Some(6 * 3600)).unwrap();
    let written = bad_marks::escalate_bad_for_class(
        &root,
        PROVIDER,
        "alpha",
        "x",
        Some(60),
        Some("glm-5.3"),
        bad_marks::epoch_now(),
    )
    .unwrap();
    assert!(matches!(written, bad_marks::MarkWrite::Written(_)), "{written:?}");

    let tmp = workspace(&["alpha"]);
    let root = pool_root(tmp.path());
    bad_marks::mark_bad_for_class(&root, PROVIDER, "alpha", "cls", Some(6 * 3600), Some("glm-5.3"))
        .unwrap();
    let written = bad_marks::escalate_bad_for_class(
        &root,
        PROVIDER,
        "alpha",
        "wide",
        Some(60),
        None,
        bad_marks::epoch_now(),
    )
    .unwrap();
    assert!(matches!(written, bad_marks::MarkWrite::Written(_)), "{written:?}");
}

/// #8424 item 5 / AC 5, end to end: the real captured `provider.auth` 401
/// event is surfaced as a credential failure and the account is **not**
/// marked, so no exhaustion reset horizon is applied to a healthy key.
#[test]
fn the_captured_401_event_is_surfaced_but_never_bad_marked() {
    let tmp = workspace(&["alpha"]);
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", CAPTURED_OPENCODE_AUTH_EVENT);

    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::CredentialFailure);
    assert!(feedback.mark.is_none());
    assert!(feedback.detail.contains("NOT bad-marked"), "{}", feedback.detail);

    // No mark of any scope exists, and the account stays selectable.
    assert!(active(tmp.path(), "alpha", None).is_none());
    assert_eq!(bad_marks::read_marks(&pool_root(tmp.path()), PROVIDER).unwrap(), Vec::new());
    assert!(select::select_api_key(tmp.path(), PROVIDER, None).is_ok());
}

/// Guard 1: a credential the operator exported for a one-off run is never
/// bad-marked, even on an identical exhaustion.
#[test]
fn an_env_supplied_credential_is_never_marked() {
    let tmp = workspace(&["alpha"]);
    let contents = log("env", None, "glm-5.3-flash", "Error: insufficient balance");
    assert!(ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).is_none());
    assert_eq!(bad_marks::read_marks(&pool_root(tmp.path()), PROVIDER).unwrap(), Vec::new());
}

/// Guard 3: a run the harness completed is not evidence about an allowance,
/// however many rate-limit banners its log quotes.
#[test]
fn an_exit_zero_run_is_never_marked() {
    let tmp = workspace(&["alpha"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        "warning: rate limit hit, retrying\nall done",
    );
    assert!(ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(0)).is_none());
    // The same log with a failing exit IS ingested.
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::RateLimited);
}

/// Region scoping: a previous launch's failure in the same append-only log is
/// never attributed to this run.
#[test]
fn a_previous_launchs_failure_is_not_attributed_to_this_run() {
    let tmp = workspace(&["alpha"]);
    let old = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let fresh_anchor = "==== loom-daemon dispatch: sweep_id=sweep-issue-8424-2 ====";
    let contents = format!(
        "{old}{fresh_anchor}\n{}\nall done\n",
        launch_line("pool", Some("alpha"), "glm-5.3-flash")
    );
    assert!(ingest_launch_log(tmp.path(), &contents, fresh_anchor, Some(1)).is_none());
    // An anchor that never appears is no opinion, not "read the whole file".
    assert!(ingest_launch_log(tmp.path(), &contents, "sweep_id=absent", Some(1)).is_none());
    assert_eq!(bad_marks::read_marks(&pool_root(tmp.path()), PROVIDER).unwrap(), Vec::new());
}

#[test]
fn an_unrecognised_failure_is_no_opinion() {
    let tmp = workspace(&["alpha"]);
    for output in [
        "connection reset by peer",
        "",
        "panicked at src/main.rs:429:13",
    ] {
        let contents = log("pool", Some("alpha"), "glm-5.3-flash", output);
        assert!(
            ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).is_none(),
            "{output:?}"
        );
    }
    // A log with no launch record at all is likewise no opinion.
    let bare = format!("{ANCHOR}\nError: insufficient balance\n");
    assert!(ingest_launch_log(tmp.path(), &bare, ANCHOR, Some(1)).is_none());
}

/// #8521: the anchored region is the run's **entire transcript**, so the
/// agent's own words are in it. Both native harnesses are launched in a JSON
/// event mode (`pi --print --mode json`, `opencode run --format json`, see
/// `worker_spawn::harness`), which is what makes the agent's prose separable:
/// it arrives inside non-`error` events. An agent that quotes an exhaustion
/// phrase — this repo's own `judge.md` GraphQL rate-limit signature table
/// holds three of the classifier's needles verbatim — and then exits nonzero
/// must NOT bad-mark the account it ran on.
#[test]
fn an_exhaustion_needle_in_the_agents_own_transcript_never_bad_marks() {
    let tmp = workspace(&["alpha"]);
    let transcript = [
        r#"{"type":"text","text":"judge.md's signature table lists quota exceeded, rate limit and too many requests as the GraphQL exhaustion signatures."}"#,
        r#"{"type":"tool_use","tool":"loom_read","input":{"path":"judge.md"}}"#,
        r#"{"type":"step_finish","tool":"loom_read"}"#,
        // The harness's own statement of what went wrong is unrelated: a 403
        // is deliberately left unclassified (see `classify_error_event`).
        r#"{"type":"error","error":{"type":"provider.http","status":403}}"#,
    ]
    .join("\n");
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", &transcript);

    assert!(
        ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).is_none(),
        "the agent's own transcript must not be read as the provider speaking"
    );
    assert_eq!(bad_marks::read_marks(&pool_root(tmp.path()), PROVIDER).unwrap(), Vec::new());
    assert!(active(tmp.path(), "alpha", None).is_none());
    assert!(select::select_api_key(tmp.path(), PROVIDER, None).is_ok());
}

/// The other half of #8521: narrowing the prose fallback must not cost a true
/// positive. Each of these is the provider/harness speaking, not the agent.
#[test]
fn a_genuine_provider_signal_still_bad_marks_after_the_transcript_narrowing() {
    // 1. Plain adapter/CLI stderr prose — not part of any event stream.
    let tmp = workspace(&["alpha"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        "{\"type\":\"text\",\"text\":\"starting work\"}\nError: insufficient balance",
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert!(feedback.mark.is_some(), "{}", feedback.detail);

    // 2. A structured error event the classifier reads structurally.
    let tmp = workspace(&["alpha"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        r#"{"type":"error","error":{"type":"provider.http","status":402}}"#,
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert!(feedback.mark.is_some(), "{}", feedback.detail);

    // 3. An error event whose *status* is unrecognised but whose message is
    //    the provider's own words: an error event is the harness speaking, so
    //    its prose is still read.
    let tmp = workspace(&["alpha"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        r#"{"type":"error","error":{"type":"provider.http","message":"quota exceeded for coding plan","status":400}}"#,
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert!(feedback.mark.is_some(), "{}", feedback.detail);

    // 4. A raw provider error body echoed into the log: JSON, but not a
    //    harness event at all (no `type`), so it is provider text.
    let tmp = workspace(&["alpha"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        r#"{"error":{"code":"1113","message":"balance exhausted"}}"#,
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert!(feedback.mark.is_some(), "{}", feedback.detail);
}

/// #16599: the feedback says whether the rate limit **ended** the launch,
/// read in order from the selected launch's own output. An earlier launch's
/// 429 in the same region is not this one's, an exit-0 run is no evidence,
/// and the flag is never set for any other classification.
#[test]
fn a_rate_limit_is_terminal_only_in_the_selected_launch_of_a_failed_run() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let tmp = workspace(&["alpha"]);
    let feedback = |harness_output: &str, exit: Option<i32>| {
        ingest_launch_log(
            tmp.path(),
            &log("pool", Some("alpha"), "glm-5.3-flash", harness_output),
            ANCHOR,
            exit,
        )
    };

    // Terminal: the refusal is the launch's first and last provider word.
    let first = feedback(CAPTURED_ZAI_RATE_LIMIT_EVENT, Some(1)).unwrap();
    assert_eq!(first.classification, Classification::RateLimited);
    assert!(first.terminal_rate_limit, "{}", first.detail);

    // Recovered from: a model step follows the banner. Same classification,
    // same short mark — but not what ended the run.
    let recovered = feedback(
        &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{{\"type\":\"text\",\"text\":\"done\"}}"),
        Some(1),
    )
    .unwrap();
    assert_eq!(recovered.classification, Classification::RateLimited);
    assert!(!recovered.terminal_rate_limit, "{}", recovered.detail);
    assert!(recovered.mark.is_some(), "the seat still takes the short mark");

    // An exit-0 run is never evidence about an allowance (guard 3).
    assert!(feedback(CAPTURED_ZAI_RATE_LIMIT_EVENT, Some(0)).is_none());

    // An earlier launch's refusal in the same region: the selected (last)
    // record's own output names no rate limit, so there is no opinion at all.
    let earlier = format!(
        "{ANCHOR}\n{}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}\nError: connection reset by peer\n",
        launch_line("pool", Some("alpha"), "glm-5.3-flash"),
        launch_line("pool", Some("alpha"), "glm-5.3-flash"),
    );
    assert!(ingest_launch_log(tmp.path(), &earlier, ANCHOR, Some(1)).is_none());

    // Other classifications never carry the flag.
    let exhausted = feedback("Error: insufficient balance", Some(1)).unwrap();
    assert_eq!(exhausted.classification, Classification::Exhausted);
    assert!(!exhausted.terminal_rate_limit);
    let refused = feedback(CAPTURED_OPENCODE_AUTH_EVENT, Some(1)).unwrap();
    assert_eq!(refused.classification, Classification::CredentialFailure);
    assert!(!refused.terminal_rate_limit);
}

/// #16599: a structured 429 in the same launch never masks a stronger cause,
/// in either order — quota exhaustion and a credential failure both outrank it.
#[test]
fn a_structured_429_never_masks_exhaustion_or_a_credential_failure() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT;
    let tmp = workspace(&["alpha"]);
    let s429 = r#"{"type":"error","error":{"status":429}}"#;
    let prose401 = "Error: HTTP 401 Unauthorized";
    let classify_of = |output: String| {
        ingest_launch_log(
            tmp.path(),
            &log("pool", Some("alpha"), "glm-5.3-flash", &output),
            ANCHOR,
            Some(1),
        )
        .unwrap()
    };
    for output in [
        format!("{CAPTURED_ZAI_WEEKLY_LIMIT_EVENT}\n{s429}"),
        format!("{s429}\n{CAPTURED_ZAI_WEEKLY_LIMIT_EVENT}"),
    ] {
        let f = classify_of(output.clone());
        assert_eq!(f.classification, Classification::Exhausted, "{output}");
        assert!(!f.terminal_rate_limit, "{output}");
    }
    for output in [format!("{prose401}\n{s429}"), format!("{s429}\n{prose401}")] {
        let f = classify_of(output.clone());
        assert_eq!(f.classification, Classification::CredentialFailure, "{output}");
        assert!(!f.terminal_rate_limit, "{output}");
    }
}

#[test]
fn a_kimi_tool_message_cannot_supply_an_opencode_terminal_refusal() {
    let tmp = workspace(&["alpha"]);
    let kimi_launch = launch_line("pool", Some("alpha"), "kimi").replace("opencode", "kimi");
    let quoted = r#"{"role":"tool","tool_call_id":"c1","content":"HTTP 429 Too Many Requests"}"#;
    let input = format!("{ANCHOR}\n{kimi_launch}\n{quoted}");
    let feedback = ingest_launch_log(tmp.path(), &input, ANCHOR, Some(1));
    assert!(!feedback.is_some_and(|f| f.terminal_rate_limit));
}

/// #8424 item 3 through the automatic path: the mark is scoped to the model
/// the launch record names, so the same account stays selectable for another
/// model class.
#[test]
fn an_automatic_mark_is_scoped_to_the_launch_records_model_class() {
    let tmp = workspace(&["alpha"]);
    let contents = log("pool", Some("alpha"), "glm-5.3-flash#high", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.model_class.as_deref(), Some("glm-5.3-flash"));
    assert_eq!(feedback.mark.unwrap().model_class.as_deref(), Some("glm-5.3-flash"));

    assert!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).is_some());
    assert!(active(tmp.path(), "alpha", Some("glm-5")).is_none());
    // The only account in the pool is still selectable for the other class…
    assert_eq!(
        select::select_api_key_for(
            tmp.path(),
            PROVIDER,
            Some("LOOM_TEST_KEY_8424"),
            Some("glm-5"),
            None
        )
        .unwrap()
        .name,
        "alpha"
    );
    // …and is not, for the marked one.
    assert!(select::select_api_key_for(
        tmp.path(),
        PROVIDER,
        Some("LOOM_TEST_KEY_8424"),
        Some("glm-5.3-flash"),
        None
    )
    .is_err());
}

/// With no usable model in the record, the automatic mark is account-wide —
/// never silently narrowed to a class nothing named.
#[test]
fn without_a_usable_model_the_automatic_mark_is_account_wide() {
    let tmp = workspace(&["alpha"]);
    let contents = log("pool", Some("alpha"), "   ", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.model_class, None);
    assert!(feedback.detail.contains("account-wide"), "{}", feedback.detail);
    for class in [None, Some("glm-5"), Some("glm-5.3-flash")] {
        assert!(active(tmp.path(), "alpha", class).is_some(), "{class:?}");
    }
}

/// 2026-11-16T16:49:39Z / 11:07:07Z — the captures' own `date` headers, so
/// the provider-named reset instants are still in the future (#15572).
const ZAI_WEEKLY_SEEN: u64 = 1_794_847_779;
const ZAI_FIVE_HOUR_SEEN: u64 = 1_794_827_227;

/// #15572 AC1 through the log path: a weekly/monthly refusal seen on class
/// `glm-5.3-flash` is the account's, so the mark carries no `modelClass` and
/// selection skips the account for a *different* class too.
#[test]
fn a_weekly_refusal_in_a_launch_log_marks_the_account_wide() {
    let _clock = bad_marks::test_clock::pin(ZAI_WEEKLY_SEEN);
    let tmp = workspace(&["alpha", "beta"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        crate::api_keys_pool::classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert_eq!(feedback.model_class, None);
    assert!(feedback.detail.contains("account-wide"), "{}", feedback.detail);
    let mark = feedback.mark.expect("marked");
    assert_eq!(mark.model_class, None, "{mark:?}");

    for class in [None, Some("glm-5.3-flash"), Some("glm-5.4")] {
        assert!(active(tmp.path(), "alpha", class).is_some(), "{class:?}");
    }
    // A launch for the other class no longer re-selects the weekly-capped account.
    let chosen = select::select_api_key_for(
        tmp.path(),
        PROVIDER,
        Some("LOOM_TEST_KEY_8424"),
        Some("glm-5.4"),
        None,
    )
    .unwrap();
    assert_eq!(chosen.name, "beta");
}

/// #15572 AC2: the 5-hour refusal keeps the launch's class scope (existing
/// behaviour, pinned), so the account stays selectable for another class.
#[test]
fn a_five_hour_refusal_in_a_launch_log_stays_class_scoped() {
    let _clock = bad_marks::test_clock::pin(ZAI_FIVE_HOUR_SEEN);
    let tmp = workspace(&["alpha"]);
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        crate::api_keys_pool::classify::CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT,
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert_eq!(feedback.model_class.as_deref(), Some("glm-5.3-flash"));
    assert_eq!(feedback.mark.unwrap().model_class.as_deref(), Some("glm-5.3-flash"));
    assert!(active(tmp.path(), "alpha", Some("glm-5.3-flash")).is_some());
    assert!(active(tmp.path(), "alpha", Some("glm-5.4")).is_none());
}

/// #15572 AC4: a class mark already on the account is not cleared by the new
/// account-wide weekly mark — both are recorded — and health reports the
/// account `exhausted`.
#[test]
fn a_weekly_mark_coexists_with_an_existing_class_mark() {
    let _clock = bad_marks::test_clock::pin(ZAI_WEEKLY_SEEN);
    let tmp = workspace(&["alpha"]);
    let root = pool_root(tmp.path());
    bad_marks::mark_bad_for_class(
        &root,
        PROVIDER,
        "alpha",
        "earlier 5-hour refusal",
        Some(30 * 86_400),
        Some("glm-5"),
    )
    .unwrap();
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        crate::api_keys_pool::classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_some(), "{}", feedback.detail);

    let marks = bad_marks::read_marks(&root, PROVIDER).unwrap();
    let scopes: Vec<Option<&str>> = marks.iter().map(|m| m.model_class.as_deref()).collect();
    assert!(scopes.contains(&Some("glm-5")), "class mark was cleared: {scopes:?}");
    assert!(scopes.contains(&None), "no account-wide mark written: {scopes:?}");

    let health = select::health(tmp.path(), Some(PROVIDER)).unwrap();
    assert_eq!(health[0].exhausted, 1, "{health:?}");
}

/// The last launch record in a region wins: a re-dispatch inside one sweep
/// must mark the account the failing launch actually used.
#[test]
fn the_last_launch_record_in_the_region_wins() {
    let tmp = workspace(&["alpha", "beta"]);
    let contents = format!(
        "{ANCHOR}\n{}\nretrying on another account\n{}\nError: insufficient balance\n",
        launch_line("pool", Some("alpha"), "glm-5.3-flash"),
        launch_line("pool", Some("beta"), "glm-5.3-flash"),
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.account, "beta");
    assert!(active(tmp.path(), "alpha", None).is_none());
    assert!(active(tmp.path(), "beta", None).is_some());
}

#[test]
fn a_retry_uses_only_its_own_refusal_and_reset() {
    use crate::api_keys_pool::classify::{
        CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT, CAPTURED_ZAI_RATE_LIMIT_EVENT,
        CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
    };

    let _clock = bad_marks::test_clock::pin(ZAI_FIVE_HOUR_SEEN);
    let class = "glm-5.3-flash";
    let retry = format!(
        "{}\n{}\n",
        log("pool", Some("alpha"), class, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT),
        launch_line("pool", Some("beta"), class),
    );
    assert!(classify_launch_log(&retry, ANCHOR, Some(1)).is_none());

    // The five-hour capture resets after 171s. The rate limit names no
    // reset, so beta gets its default 60s even though alpha named a reset.
    for (event, classification, cooldown) in [
        (CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT, Classification::Exhausted, 171),
        (CAPTURED_ZAI_RATE_LIMIT_EVENT, Classification::RateLimited, 60),
    ] {
        let tmp = workspace(&["alpha", "beta"]);
        let contents = format!("{retry}{event}\n");
        let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
        assert_eq!(feedback.account, "beta");
        assert_eq!(feedback.classification, classification);
        let mark = active(tmp.path(), "beta", Some(class)).expect("class mark for beta");
        assert_eq!(mark.model_class.as_deref(), Some(class));
        assert_eq!(mark.resets_at, Some(ZAI_FIVE_HOUR_SEEN + cooldown));
        assert!(active(tmp.path(), "beta", Some("glm-5.4")).is_none());
    }
}

/// Marking an account that is no longer registered fails the write, and that
/// failure is reported rather than panicking or changing the outcome.
#[test]
fn a_failed_write_is_reported_not_propagated() {
    let tmp = workspace(&[]);
    let contents = log("pool", Some("ghost"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none());
    assert!(feedback.detail.contains("could not bad-mark"), "{}", feedback.detail);
}

#[test]
fn the_path_wrapper_treats_an_unreadable_log_as_no_opinion() {
    let tmp = workspace(&["alpha"]);
    let missing = tmp.path().join("never-written.log");
    assert!(ingest_launch_log_at(tmp.path(), &missing, ANCHOR, Some(1)).is_none());

    let written = tmp.path().join("worker.log");
    std::fs::write(
        &written,
        log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance"),
    )
    .unwrap();
    let feedback = ingest_launch_log_at(tmp.path(), &written, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.account, "alpha");
}

/// An empty anchor means "this whole log is one launch" — the shape a caller
/// with a per-launch `--log` file has.
#[test]
fn an_empty_anchor_reads_the_whole_log() {
    let tmp = workspace(&["alpha"]);
    let contents = format!(
        "{}\nError: insufficient balance\n",
        launch_line("pool", Some("alpha"), "glm-5.3-flash")
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, "", Some(1)).unwrap();
    assert_eq!(feedback.account, "alpha");
}

#[test]
fn parse_launch_record_reads_the_pool_namespace_not_the_harness_provider() {
    let record = parse_launch_record(&launch_line("pool", Some("alpha"), "glm-5")).unwrap();
    assert_eq!(record.provider.as_deref(), Some(PROVIDER));
    assert!(record.is_pool_selected());
    assert_eq!(record.account.as_deref(), Some("alpha"));
    assert_eq!(record.model.as_deref(), Some("glm-5"));

    // A malformed record is simply not a record.
    assert!(parse_launch_record("# LOOM_LAUNCH {not json").is_none());
    assert!(parse_launch_record("nothing here").is_none());
}

/// The three scan properties every reader of the record depends on (issue
/// #8612): line-anchored, last-wins, and stopping at the last line that parses
/// as JSON even when that record says nothing about the caller's own keys.
#[test]
fn last_launch_record_body_is_line_anchored_last_wins_and_stops_at_valid_json() {
    let real = launch_line("pool", Some("alpha"), "glm-5.3");

    // Line-anchored: a mid-line mention of the marker is not the record.
    let mentioned = format!(
        "{real}\nagent transcript: a line starting with \"{LAUNCH_RECORD_PREFIX}\" holds it\n"
    );
    let body = last_launch_record_body(&mentioned).unwrap();
    assert!(body.starts_with('{'), "{body}");
    assert_eq!(parse_launch_record(&mentioned).unwrap().account.as_deref(), Some("alpha"));

    // Last-wins, and a malformed line-start candidate falls back to an earlier
    // one rather than ending the scan.
    let re_exec = format!("{real}\n{}\n", launch_line("pool", Some("beta"), "glm-5.3"));
    assert_eq!(parse_launch_record(&re_exec).unwrap().account.as_deref(), Some("beta"));
    assert_eq!(
        parse_launch_record(&format!("{real}\n# LOOM_LAUNCH {{not json\n"))
            .unwrap()
            .account
            .as_deref(),
        Some("alpha"),
    );

    // A VALID last record ends the scan even when it carries none of the keys
    // a given caller reads — reaching further back would attribute an older
    // launch's keys to this one. The caller says `None` instead.
    let then_keyless = format!("{real}\n# LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"pi\"}}\n");
    assert!(parse_launch_record(&then_keyless)
        .unwrap()
        .credential_source
        .is_empty());
    assert!(last_launch_record_body("nothing here").is_none());
}

/// The detail line is safe to log: it names the account, never key material.
#[test]
fn the_detail_line_never_carries_key_material() {
    let tmp = workspace(&["alpha"]);
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(!feedback.detail.contains("fake-key"), "{}", feedback.detail);
    assert!(!format!("{feedback:?}").contains("fake-key"), "{feedback:?}");
}

/// #8563 acceptance criterion: a Kimi credential failure/exhaustion must
/// never bad-mark a Claude or Codex account. The three pools are
/// structurally separate stores keyed by provider (this pool's own
/// `<provider>/.bad_accounts.json`, Claude's `.loom/tokens/.bad_tokens`,
/// Codex's `.loom/account-health.json`) and `ingest_launch_log`'s only
/// filesystem write is [`bad_marks::mark_bad_for_class`] scoped to whatever
/// `credentialProvider` the launch record names — so this pins that in one
/// test rather than leaving it to hold only by inspection. The Kimi account
/// and the (never-created) Claude/Codex accounts deliberately share a name,
/// so a name collision across pools cannot masquerade as isolation.
#[test]
fn a_kimi_failure_never_touches_the_claude_or_codex_pools() {
    use crate::api_keys_pool::classify::{
        CAPTURED_KIMI_NO_MODEL_CONFIGURED, CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED,
    };
    use crate::tokens_pool::account_registry::{AccountId, AccountProvider};

    const KIMI: &str = "kimi";
    let tmp = tempfile::tempdir().unwrap();
    let root = paths::per_repo_api_keys_dir(tmp.path());
    registry::add(&root, KIMI, "alpha", "KIMI_MODEL_API_KEY", "fake-kimi-secret", false).unwrap();

    let launch_kimi = |harness_output: &str| {
        format!(
            "{ANCHOR}\n{LAUNCH_RECORD_PREFIX}{}\n{harness_output}\n",
            serde_json::json!({
                "schema": 1,
                "runtime": "kimi",
                "provider": "moonshot",
                "model": "kimi-k2",
                "profile": "example-kimi-moonshot-api",
                "effort": null,
                "credentialSource": "pool",
                "credentialProvider": KIMI,
                "credentialAccount": "alpha",
                "usage": "native-json-events",
                "billing": "not-measured",
            })
        )
    };

    // Both real Kimi captures — the credential failure and the exhausted
    // rate-limit ladder — are ingested against the same account name.
    for output in [
        CAPTURED_KIMI_NO_MODEL_CONFIGURED,
        CAPTURED_KIMI_RATE_LIMIT_EXHAUSTED,
    ] {
        let contents = launch_kimi(output);
        let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1));
        assert!(feedback.is_some(), "{output:?} should classify");
    }

    // The only write landed in this pool's own per-provider file...
    assert!(bad_marks::read_marks(&pool_root(tmp.path()), KIMI).is_ok());
    // ...and nothing ever reached Claude's or Codex's separate stores, which
    // this isolated workspace never had a reason to create.
    assert!(!tmp
        .path()
        .join(".loom")
        .join("tokens")
        .join(".bad_tokens")
        .exists());
    assert!(!tmp
        .path()
        .join(".loom")
        .join("account-health.json")
        .exists());
    assert!(!crate::tokens_pool::bad_tokens::is_bad(tmp.path(), "alpha"));
    assert!(crate::tokens_pool::health::account_health(
        tmp.path(),
        &AccountId {
            provider: AccountProvider::Codex,
            name: "alpha".to_string()
        }
    )
    .unwrap()
    .is_none());
}

/// #11286 acceptance 2: a seat that hit its weekly cap is not selected again
/// before its configured reset — the 6 h default no longer returns it early.
#[test]
fn a_weekly_capped_seat_stays_out_until_its_configured_window() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    super::super::limits::set_exhaustion_window(
        &pool_root(tmp.path()),
        PROVIDER,
        "alpha",
        Some(7 * 86_400),
    )
    .unwrap();
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let mark = feedback.mark.expect("marked");
    assert_eq!(mark.resets_at, Some(T0 + 7 * 86_400));
    assert!(feedback.detail.contains("configured plan window"), "{}", feedback.detail);
    clock.set(T0 + 6 * 3600 + 1);
    assert!(
        active(tmp.path(), "alpha", Some("glm-5.3-flash")).is_some(),
        "still held after 6h"
    );
    clock.set(T0 + 7 * 86_400 + 1);
    assert!(
        active(tmp.path(), "alpha", Some("glm-5.3-flash")).is_none(),
        "free after the window"
    );
}

/// #14932: the same weekly horizon, declared in the workspace's config rather
/// than in the host's limits file — an automatic mark reads the merged window.
#[test]
fn a_weekly_capped_seat_stays_out_for_a_config_declared_window() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    std::fs::create_dir_all(tmp.path().join(".loom")).unwrap();
    std::fs::write(
        tmp.path().join(".loom").join("config.json"),
        serde_json::json!({
            "runtimes": {
                "apiKeyLimits": { PROVIDER: { "alpha": { "exhaustionWindowSecs": 7 * 86_400 } } }
            }
        })
        .to_string(),
    )
    .unwrap();
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", "Error: insufficient balance");
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let mark = feedback.mark.expect("marked");
    assert_eq!(mark.resets_at, Some(T0 + 7 * 86_400));
    assert!(feedback.detail.contains("configured plan window"), "{}", feedback.detail);
    clock.set(T0 + 6 * 3600 + 1);
    assert!(
        active(tmp.path(), "alpha", Some("glm-5.3-flash")).is_some(),
        "still held after the 6h default"
    );
}

/// #11286: a reset instant the provider printed beats both the configured
/// window and the default. The provider line is SYNTHETIC / UNVERIFIED (no
/// real Z.ai exhausted output has been captured).
#[test]
fn a_provider_reported_reset_sets_the_horizon_and_the_agents_quote_never_does() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    super::super::limits::set_exhaustion_window(
        &pool_root(tmp.path()),
        PROVIDER,
        "alpha",
        Some(7 * 86_400),
    )
    .unwrap();
    let reset = T0 + 5 * 3600;
    let output = format!(
        "{{\"type\":\"text\",\"text\":\"it said reset_at {}\"}}\n\
         {{\"error\":{{\"message\":\"insufficient balance\",\"reset_at\":{reset}}}}}",
        T0 + 86_400
    );
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", &output);
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let mark = feedback.mark.expect("marked");
    assert_eq!(mark.resets_at, Some(reset));
    assert!(mark.reason.contains("provider-reported reset"), "{}", mark.reason);
}

#[test]
fn review_replay_at_one_day_does_not_rearm_an_unchanged_launch_log() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let contents = zai_launch("retained-launch", "opencode", "Error: rate limit reached");
    let ingest = || {
        ingest_launch_log(tmp.path(), &contents, "", Some(1))
            .unwrap()
            .mark
    };
    let first = ingest().unwrap().resets_at.unwrap();
    assert!((24..=36).contains(&(first - T0)));
    clock.set(T0 + 86_401);
    let replay = ingest().and_then(|m| m.resets_at);
    assert_eq!(
        replay.map(|t| t - (T0 + 86_401)),
        None,
        "seconds imposed by identical retained log"
    );
}

#[test]
fn review_other_model_cannot_release_a_three_day_retry_after() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let select = || {
        select::select_api_key_for(tmp.path(), "zai", Some("TEST_KEY"), Some("glm-5"), None)
            .ok()
            .map(|selected| selected.name)
    };
    let original =
        zai_launch("first-run", "opencode", "Error: rate limit reached\nRetry-After: 259200");
    let hold = ingest_launch_log(tmp.path(), &original, "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert_eq!(hold.resets_at, Some(T0 + 259_200));
    clock.set(T0 + 86_401);
    assert_eq!(select(), None);
    let unrelated =
        zai_launch("second-run", "opencode", "Error: rate limit reached").replace("glm-5", "glm-4");
    assert!(ingest_launch_log(tmp.path(), &unrelated, "", Some(1))
        .unwrap()
        .mark
        .is_some());
    assert_eq!(select(), None, "glm-5 should still be held for 172799s");
}

fn zai_workspace() -> tempfile::TempDir {
    let tmp = workspace(&[]);
    registry::add(&pool_root(tmp.path()), "zai", "alpha", "TEST_KEY", "fake-key", false).unwrap();
    tmp
}

#[test]
fn zai_damaged_history_withholds_an_unverifiable_exhausted_key() {
    use crate::api_keys_pool::{
        classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT, select::select_api_key_for,
    };
    let _clock = bad_marks::test_clock::pin(ZAI_WEEKLY_SEEN);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    registry::add(&root, "zai", "beta", "TEST_KEY", "fake-key", false).unwrap();
    let state = paths::provider_dir(&root, "zai").join(bad_marks::BAD_MARKS_FILE);
    std::fs::write(&state, "{").unwrap();
    let contents = zai_launch("weekly", "opencode", CAPTURED_ZAI_WEEKLY_LIMIT_EVENT);
    let ingest = || ingest_launch_log(tmp.path(), &contents, "", Some(1)).unwrap();
    let feedback = ingest();
    assert_eq!(feedback.classification, Classification::Exhausted);
    assert!(feedback.detail.contains("valid bad-marks file"), "{}", feedback.detail);
    let select = || select_api_key_for(tmp.path(), "zai", Some("TEST_KEY"), Some("glm-5"), None);
    assert!(select().is_err());
    assert_eq!(std::fs::read_to_string(&state).unwrap(), "{");

    std::fs::write(&state, "[]").unwrap();
    let mark = ingest().mark.unwrap();
    assert_eq!(mark.model_class, None);
    assert_eq!(mark.resets_at, Some(ZAI_WEEKLY_SEEN + 3748));
    assert_eq!(select().unwrap().name, "beta");
}

#[test]
fn zai_transient_refusal_then_log_replay_after_expiry() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let contents =
        log("pool", Some("alpha"), "glm-5", CAPTURED_ZAI_RATE_LIMIT_EVENT).replace(PROVIDER, "zai");
    let first = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert!((T0 + 24..=T0 + 36).contains(&first.resets_at.unwrap()), "{first:?}");
    clock.set(T0 + 37);
    assert!(ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1))
        .unwrap()
        .mark
        .is_none());
}

#[test]
fn zai_cursor_survives_a_retained_log_and_is_collected_after_rotation() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    std::fs::write(tmp.path().join(".loom/config.json"), r#"{"logs":{"retentionDays":1}}"#)
        .unwrap();
    let file = tmp.path().join("worker.log");
    let refusal = "Error: rate limit reached";
    std::fs::write(&file, zai_launch("first", "opencode", refusal)).unwrap();
    let ingest = || {
        ingest_launch_log_at(tmp.path(), &file, "", Some(1))
            .unwrap()
            .mark
    };
    assert!(ingest().is_some());

    clock.set(T0 + 2 * 86400);
    let second = zai_launch("second", "opencode", refusal);
    let second_mark = ingest_launch_log(tmp.path(), &second, "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert!((48..=72).contains(&(second_mark.resets_at.unwrap() - bad_marks::epoch_now())));
    clock.set(T0 + 2 * 86400 + 73);
    assert!(ingest().is_none(), "the first log still exists beyond retention");

    std::fs::rename(&file, tmp.path().join("archived.log")).unwrap();
    std::fs::write(&file, zai_launch("third", "opencode", refusal)).unwrap();
    let third = ingest().unwrap();
    assert!((96..=144).contains(&(third.resets_at.unwrap() - bad_marks::epoch_now())));
    let saved: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            pool_root(tmp.path())
                .join("zai")
                .join(bad_marks::BACKOFF_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    let cursors = saved["accounts"]["alpha"]["launches"].as_object().unwrap();
    #[cfg(unix)] // Inode identity distinguishes the replacement at the same path.
    assert!(!cursors.contains_key("first"));
    assert!(cursors.contains_key("second"));
    assert!(cursors.contains_key("third"));
}

/// A daemon that predates backoff state parses the marks file as a bare array
/// and treats anything else as unverifiable for the whole pool, so the file
/// must stay an array once a streak has been saved.
#[test]
fn zai_backoff_state_keeps_marks_file_a_bare_array() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let contents =
        log("pool", Some("alpha"), "glm-5", CAPTURED_ZAI_RATE_LIMIT_EVENT).replace(PROVIDER, "zai");
    ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let root = pool_root(tmp.path());
    let dir = crate::api_keys_pool::paths::provider_dir(&root, "zai");
    let body = std::fs::read_to_string(dir.join(bad_marks::BAD_MARKS_FILE)).unwrap();
    let legacy: Vec<serde_json::Value> = serde_json::from_str(&body).expect("bare array");
    assert_eq!(legacy.len(), 1, "{body}");
    assert!(legacy[0].get("backoff").is_none());
    let old_marks: Vec<BadMark> = serde_json::from_str(&body).unwrap();
    assert!(old_marks[0].is_active_at(T0));
    assert!(!old_marks[0].is_active_at(T0 + 37));
    assert_eq!(bad_marks::read_marks(&root, "zai").unwrap().len(), 1);
}

#[test]
fn zai_log_replay_survives_a_legacy_writer_replacing_the_marks_array() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    registry::add(&root, "zai", "beta", "TEST_KEY", "fake-key", false).unwrap();
    let file = root.join("zai").join(bad_marks::BAD_MARKS_FILE);
    std::fs::write(&file, r#"{"marks":[],"backoff":{}}"#).unwrap();
    assert!(bad_marks::read_marks(&root, "zai").unwrap().is_empty());

    let log = zai_launch("directed", "opencode", "Error: rate limit reached\nRetry-After: 1800");
    let replay = || {
        ingest_launch_log(tmp.path(), &log, "", Some(1))
            .unwrap()
            .mark
    };
    assert_eq!(replay().unwrap().resets_at, Some(T0 + 1800));
    clock.set(T0 + 1801);
    assert!(replay().is_none());

    // An older mark-bad writer reads and serializes only Vec<BadMark> and
    // modifies beta. No custom fields from the previous array survive.
    let mut legacy: Vec<BadMark> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    legacy.push(BadMark {
        name: "beta".into(),
        reason: "operator hold".into(),
        marked_at: T0 + 1801,
        resets_at: None,
        model_class: None,
        observed_at: None,
        operator: None,
    });
    std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(replay().is_none(), "the identical log cannot restart its hold");
    assert!(bad_marks::active_mark(&root, "zai", "beta", T0 + 1801)
        .unwrap()
        .is_some());
}

#[test]
fn a_legacy_rewrite_of_an_active_hold_preserves_scoped_recovery() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    registry::add(&root, "zai", "beta", "TEST_KEY", "fake-key", false).unwrap();
    let refusal =
        zai_launch("directed", "opencode", "Error: rate limit reached\nRetry-After: 1800");
    ingest_launch_log(tmp.path(), &refusal, "", Some(1)).unwrap();
    let file = root.join("zai").join(bad_marks::BAD_MARKS_FILE);
    let mut rows: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    // v0.20.59 retains these five fields when updating an unrelated account.
    rows[0].as_object_mut().unwrap().retain(|key, _| {
        matches!(key.as_str(), "name" | "reason" | "modelClass" | "markedAt" | "resetsAt")
    });
    rows.push(
        serde_json::json!({"name":"beta","markedAt":T0,"reason":"maintenance","resetsAt":null}),
    );
    std::fs::write(file, serde_json::to_vec(&rows).unwrap()).unwrap();
    clock.set(T0 + 5);
    let success = zai_launch("recovered", "opencode", r#"{"type":"text","part":{"text":"OK"}}"#);
    assert!(ingest_launch_log(tmp.path(), &success, "", Some(0)).is_none());
    assert!(bad_marks::active_mark(&root, "zai", "alpha", T0 + 5)
        .unwrap()
        .is_none());
    assert_eq!(
        bad_marks::active_mark(&root, "zai", "beta", T0 + 5)
            .unwrap()
            .unwrap()
            .reason,
        "maintenance"
    );
}

#[test]
fn malformed_outer_history_withholds_the_pool_when_a_refusal_cannot_be_recorded() {
    let tmp = zai_workspace();
    let file = pool_root(tmp.path())
        .join("zai")
        .join(bad_marks::BACKOFF_FILE);
    std::fs::write(&file, r#"{"accounts":[]}"#).unwrap();
    let refusal =
        zai_launch("directed", "opencode", "Error: rate limit reached\nRetry-After: 1800");
    let feedback = ingest_launch_log(tmp.path(), &refusal, "", Some(1)).unwrap();
    assert!(feedback.detail.contains("not a valid Z.ai backoff file"), "{}", feedback.detail);
    assert!(
        select::select_api_key_for(tmp.path(), "zai", Some("TEST_KEY"), Some("glm-5"), None)
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(file).unwrap(), r#"{"accounts":[]}"#);
}

#[test]
fn damaged_history_on_beta_does_not_stop_ingest_on_alpha() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    registry::add(&root, "zai", "beta", "TEST_KEY", "fake-key", false).unwrap();
    let dir = root.join("zai");
    std::fs::write(
        dir.join(bad_marks::BAD_MARKS_FILE),
        r#"[{"name":"beta","reason":"expired","markedAt":1,"resetsAt":2,"backoff":{}}]"#,
    )
    .unwrap();
    let log = zai_launch("first", "opencode", "Error: rate limit reached\nRetry-After: 1800");
    assert_eq!(
        ingest_launch_log(tmp.path(), &log, "", Some(1))
            .unwrap()
            .mark
            .unwrap()
            .resets_at,
        Some(T0 + 1800),
    );
    std::fs::write(dir.join(bad_marks::BACKOFF_FILE), r#"{"accounts":{"beta":{}}}"#).unwrap();
    let log = zai_launch("second", "opencode", "Error: rate limit reached\nRetry-After: 3600");
    assert_eq!(
        ingest_launch_log(tmp.path(), &log, "", Some(1))
            .unwrap()
            .mark
            .unwrap()
            .resets_at,
        Some(T0 + 3600),
    );
}

fn launch_with_generation(log: &str, generation: uuid::Uuid) -> String {
    let (header, output) = log.split_once('\n').unwrap();
    let mut record: Value =
        serde_json::from_str(header.strip_prefix(LAUNCH_RECORD_PREFIX).unwrap()).unwrap();
    record["credentialGeneration"] = generation.to_string().into();
    format!("{LAUNCH_RECORD_PREFIX}{record}\n{output}")
}

#[cfg(unix)]
#[test]
fn zai_rotation_isolates_history_and_replayed_launches_for_each_replacement_path() {
    use crate::api_keys_pool::sync::{sync, SyncOptions};

    let clock = bad_marks::test_clock::pin(T0);
    for method in ["force", "sync", "remove-add"] {
        clock.set(T0);
        let tmp = zai_workspace();
        let root = pool_root(tmp.path());
        let refused = |log: &str| {
            ingest_launch_log(tmp.path(), log, "", Some(1))
                .unwrap()
                .mark
        };
        let old =
            zai_launch("old-hold", "opencode", "HTTP/1.1 429 Too Many Requests\nRetry-After: 1800");
        assert_eq!(refused(&old).unwrap().resets_at, Some(T0 + 1800));
        for i in 0..6 {
            clock.set(T0 + 1801 + 901 * i);
            refused(&zai_launch(&format!("old-{i}"), "opencode", "Error: rate limit reached"))
                .unwrap();
        }
        match method {
            "force" => {
                registry::add(&root, "zai", "alpha", "TEST_KEY", "fake-new-key", true).unwrap();
            }
            "sync" => {
                let file = tmp.path().join("source");
                std::fs::write(&file, "zai/alpha\tTEST_KEY=fake-new-key\n").unwrap();
                let source = format!("cmd:cat '{}'", file.display());
                let outcome = sync(&SyncOptions {
                    root: &root,
                    source: &source,
                    dry_run: false,
                    prune: false,
                })
                .unwrap();
                assert_eq!(outcome.plan.updated, ["zai/alpha"]);
            }
            _ => {
                registry::remove(&root, "zai", "alpha").unwrap();
                registry::add(&root, "zai", "alpha", "TEST_KEY", "fake-new-key", false).unwrap();
            }
        }
        let key =
            select::select_api_key_for(tmp.path(), "zai", Some("TEST_KEY"), None, None).unwrap();
        assert!(!key.generation.is_nil());
        assert!(refused(&old).is_none(), "{method} accepted a retired launch");
        let current = launch_with_generation(
            &zai_launch("new", "opencode", "Error: rate limit reached"),
            key.generation,
        );
        let mark = refused(&current).unwrap();
        assert!(
            (24..=36).contains(&(mark.resets_at.unwrap() - bad_marks::epoch_now())),
            "{method}: {mark:?}"
        );
        registry::add(&root, "zai", "alpha", "TEST_KEY", "fake-new-key", true).unwrap();
        assert_eq!(registry::zai_generation(&root, "alpha").unwrap(), key.generation);
        assert_eq!(refused(&current), Some(mark));
    }
}

#[test]
fn zai_delayed_refusals_retain_the_intervening_healthy_proxy_success() {
    let clock = bad_marks::test_clock::pin(T0 + 10);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    for t in [T0, T0 + 10] {
        bad_marks::observe_zai(
            &root,
            "alpha",
            uuid::Uuid::nil(),
            Some("glm-5.1"),
            bad_marks::ZaiResponse::Success { at_ms: t * 1000 },
        )
        .unwrap();
    }
    for (id, t) in [("before", T0 - 10), ("between", T0 + 5)] {
        let event = serde_json::json!({"type":"error","timestamp":t * 1000,
            "error":{"status":429,"message":"rate limit"}});
        let log = zai_launch(id, "opencode", &event.to_string());
        let mark = ingest_launch_log(tmp.path(), &log, "", Some(1))
            .unwrap()
            .mark
            .unwrap();
        assert!((24..=36).contains(&(mark.resets_at.unwrap() - t)), "{id}: {mark:?}");
    }
    clock.set(T0 + 5 + 37);
    assert!(bad_marks::active_mark_for_class(&root, "zai", "alpha", Some("glm-5"), T0 + 42)
        .unwrap()
        .is_none());
}

#[test]
fn invalid_marks_store_withholds_keys_and_preserves_the_file() {
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    let marks = paths::provider_dir(&root, "zai").join(bad_marks::BAD_MARKS_FILE);
    let object = r#"{"unrelated":true}"#;
    std::fs::write(&marks, object).unwrap();
    assert!(bad_marks::read_marks(&root, "zai").is_err());
    assert!(bad_marks::mark_bad(&root, "zai", "alpha", "hold", Some(30)).is_err());
    assert_eq!(std::fs::read_to_string(marks).unwrap(), object);
}

#[test]
fn zai_identical_log_refusals_count_separately_and_success_resets_once() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT as REFUSAL;
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let log = log("pool", Some("alpha"), "glm-5", REFUSAL).replace(PROVIDER, "zai");
    let two = format!("{log}{REFUSAL}\n");
    let ingest = |log| {
        ingest_launch_log(tmp.path(), log, ANCHOR, Some(1))
            .unwrap()
            .mark
    };
    let second = ingest(&two).unwrap();
    assert!((48..=72).contains(&(second.resets_at.unwrap() - T0)), "{second:?}");
    clock.set(T0 + 80);
    assert!(ingest(&two).is_none());
    let three = format!("{two}{REFUSAL}\n");
    let third = ingest(&three).unwrap();
    assert!((96..=144).contains(&(third.resets_at.unwrap() - (T0 + 80))));
    let recovered = format!("{three}{{\"type\":\"text\",\"part\":{{\"text\":\"OK\"}}}}\n");
    assert!(ingest_launch_log(tmp.path(), &recovered, ANCHOR, Some(0)).is_none());
    clock.set(T0 + 300);
    assert!(ingest(&three).is_none());
    let next = format!("{recovered}{REFUSAL}\n");
    let first = ingest(&next).unwrap();
    assert!((24..=36).contains(&(first.resets_at.unwrap() - (T0 + 300))));
}

#[test]
fn zai_provider_deadlines_take_precedence_over_local_backoff() {
    use crate::api_keys_pool::classify::{
        CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT, CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
    };
    let _clock = bad_marks::test_clock::pin(ZAI_FIVE_HOUR_SEEN);
    for (event, expected, scoped) in [
        (
            r#"{"error":{"status":429,"message":"rate limit","retry-after":1800}}"#,
            1800,
            true,
        ),
        (CAPTURED_ZAI_FIVE_HOUR_LIMIT_EVENT, 171, true),
        (
            CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
            ZAI_WEEKLY_SEEN + 3748 - ZAI_FIVE_HOUR_SEEN,
            false,
        ),
    ] {
        let tmp = zai_workspace();
        let contents = log("pool", Some("alpha"), "glm-5", event).replace(PROVIDER, "zai");
        let mark = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1))
            .unwrap()
            .mark
            .unwrap();
        assert_eq!(mark.resets_at, Some(ZAI_FIVE_HOUR_SEEN + expected), "{mark:?}");
        assert_eq!(mark.model_class.is_some(), scoped);
    }
}

#[test]
fn zai_retry_after_on_a_separate_line_is_applied_only_to_its_response() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT as REFUSAL;
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let contents =
        log("pool", Some("alpha"), "glm-5", "Error: rate limit reached\nRetry-After: 1800")
            .replace(PROVIDER, "zai");
    let directed = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert_eq!(directed.resets_at, Some(T0 + 1800));
    // A distinct response with the same header starts its own 1,800 seconds.
    clock.set(T0 + 10);
    let contents = format!("{contents}Error: rate limit reached\nRetry-After: 1800\n");
    let next_deadline = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert_eq!(next_deadline.resets_at, Some(T0 + 1810));
    clock.set(T0 + 1811);
    assert!(ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1))
        .unwrap()
        .mark
        .is_none());
    let next = format!("{contents}{REFUSAL}\n");
    let mark = ingest_launch_log(tmp.path(), &next, ANCHOR, Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert!((24..=36).contains(&(mark.resets_at.unwrap() - (T0 + 1811))));
}

fn zai_launch(id: &str, runtime: &str, event: &str) -> String {
    let record = serde_json::json!({
        "credentialSource": "pool", "credentialProvider": "zai", "credentialAccount": "alpha",
        "model": "glm-5", "runtime": runtime, "launchId": id,
    });
    format!("{LAUNCH_RECORD_PREFIX}{record}\n{event}\n")
}

#[test]
fn zai_opencode_turn_resets_once_across_interleaved_launches() {
    for message_ids in [false, true] {
        let clock = bad_marks::test_clock::pin(T0);
        let tmp = zai_workspace();
        let event = |kind: &str, message: &str| {
            let mut part = serde_json::json!({});
            if message_ids {
                part["messageID"] = message.into();
            }
            serde_json::json!({"type": kind, "sessionID": "session", "part": part}).to_string()
        };
        let mut log = zai_launch(
            "assistant",
            "opencode",
            r#"{"type":"text","sessionID":"session","part":{"text":"OK"}}"#,
        );
        let ingest = |log: &str| ingest_launch_log(tmp.path(), log, "", Some(0));
        let refuse = |id| {
            let log = zai_launch(id, "opencode", "Error: rate limit reached");
            let mark = ingest_launch_log(tmp.path(), &log, "", Some(1))
                .unwrap()
                .mark
                .unwrap();
            mark.resets_at.unwrap() - bad_marks::epoch_now()
        };
        assert!(ingest(&log).is_none());
        clock.set(T0 + 1);
        assert!((24..=36).contains(&refuse("refused")));
        clock.set(T0 + 5);
        let local = zai_launch("tool-only", "opencode", &event("tool_result", "other"));
        assert!(ingest(&local).is_none());
        for kind in ["tool_result", "text", "step_finish"] {
            log.push_str(&event(kind, "first"));
            log.push('\n');
            assert!(ingest(&log).is_none());
        }
        clock.set(T0 + 60);
        let second = refuse("again");
        assert!((48..=72).contains(&second), "second refusal lasted {second}s");
        clock.set(T0 + 140);
        if !message_ids {
            log.push_str(&event("step_start", "next"));
            log.push('\n');
        }
        log.push_str(&event("text", "next"));
        assert!(ingest(&log).is_none());
        clock.set(T0 + 141);
        assert!((24..=36).contains(&refuse("after-next-turn")));
    }
}

#[test]
fn zai_opencode_success_before_a_401_resets_once_and_preserves_the_diagnosis() {
    let tmp = zai_workspace();
    let clock = bad_marks::test_clock::pin(T0);
    let refuse = |id| {
        let log = zai_launch(id, "opencode", "Error: rate limit reached");
        let mark = ingest_launch_log(tmp.path(), &log, "", Some(1))
            .unwrap()
            .mark
            .unwrap();
        mark.resets_at.unwrap() - bad_marks::epoch_now()
    };
    let mixed = zai_launch(
        "mixed",
        "opencode",
        &format!(
            "{{\"type\":\"text\",\"part\":{{\"text\":\"OK\"}}}}\n{CAPTURED_OPENCODE_AUTH_EVENT}"
        ),
    );
    let diagnose = || {
        let feedback = ingest_launch_log(tmp.path(), &mixed, "", Some(1)).unwrap();
        assert_eq!(feedback.classification, Classification::CredentialFailure);
        assert!(feedback.mark.is_none());
    };
    assert!((24..=36).contains(&refuse("before")));
    clock.set(T0 + 40);
    diagnose();
    clock.set(T0 + 41);
    let first = refuse("after");
    assert!((24..=36).contains(&first), "first refusal after success lasted {first}s");
    clock.set(T0 + 80);
    diagnose();
    clock.set(T0 + 81);
    assert!((48..=72).contains(&refuse("after-replay")));
}

#[test]
fn zai_framed_http_body_counts_once_and_a_new_error_owns_its_headers() {
    let _clock = bad_marks::test_clock::pin(T0);
    let structured = r#"{"type":"error","error":{"status":429}}"#;
    for (first, rest) in [
        ("HTTP/1.1 429 Too Many Requests", "Content-Type: application/json\n\n{\"error\":{\"code\":\"1302\",\"message\":\"Rate limit reached for requests\"}}"),
        (structured, r#"{"type":"error","error":{"status":503,"responseHeaders":{"Retry-After":"1800"}}}"#),
        (structured, "{\"type\":\"error\",\"error\":{\"status\":503}}\nRetry-After: 1800"),
    ] {
        let tmp = zai_workspace();
        let log = zai_launch("framed", "opencode", first);
        let ingest = |output: &str| ingest_launch_log(tmp.path(), output, "", Some(1)).unwrap().mark.unwrap();
        let mark = ingest(&log);
        assert!((T0 + 24..=T0 + 36).contains(&mark.resets_at.unwrap()), "{mark:?}");
        assert_eq!(ingest(&format!("{log}{rest}\n")), mark);
    }
}

#[test]
fn zai_framed_typed_error_is_one_refusal() {
    let _clock = bad_marks::test_clock::pin(T0);
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited"}}"#;
    let length = format!("cOnTeNt-LeNgTh: {}", body.len());
    for (newline, header) in [
        ("\r\n", length.as_str()),
        ("\n", length.as_str()),
        ("\n", "Content-Type: application/json"),
    ] {
        let tmp = zai_workspace();
        let complete = zai_launch(
            "typed",
            "opencode",
            &format!("HTTP/1.1 429 Too Many Requests{newline}{header}{newline}{newline}{body}"),
        );
        let (partial, _) = complete.split_once(body).unwrap();
        let ingest = |log: &str| {
            ingest_launch_log(tmp.path(), log, "", Some(1))
                .unwrap()
                .mark
                .unwrap()
        };
        let first = ingest(partial);
        assert!((T0 + 24..=T0 + 36).contains(&first.resets_at.unwrap()));
        assert_eq!(ingest(&complete), first);
        let next = format!("{complete}{body}{newline}");
        let second = ingest(&next);
        assert!((T0 + 48..=T0 + 72).contains(&second.resets_at.unwrap()), "{second:?}");
        assert_eq!(ingest(&next), second);
    }
}

#[test]
fn zai_refusal_before_a_401_counts_once_in_batch_and_incremental_ingest() {
    for incremental in [false, true] {
        let tmp = zai_workspace();
        let clock = bad_marks::test_clock::pin(T0);
        let refusal = zai_launch("mixed", "opencode", "Error: rate limit reached");
        if incremental {
            assert!(ingest_launch_log(tmp.path(), &refusal, "", Some(1))
                .unwrap()
                .mark
                .is_some());
        }
        let log = format!("{refusal}{CAPTURED_OPENCODE_AUTH_EVENT}\n");
        for _ in 0..2 {
            let feedback = ingest_launch_log(tmp.path(), &log, "", Some(1)).unwrap();
            assert_eq!(feedback.classification, Classification::CredentialFailure);
            assert!(feedback.mark.is_none());
        }
        clock.set(T0 + 40);
        let next = zai_launch("next", "opencode", "Error: rate limit reached");
        let mark = ingest_launch_log(tmp.path(), &next, "", Some(1))
            .unwrap()
            .mark
            .unwrap();
        assert!((48..=72).contains(&(mark.resets_at.unwrap() - (T0 + 40))), "{mark:?}");
    }
}

#[test]
fn zai_chunked_429_counts_once_across_partial_reads_and_trailers() {
    let _clock = bad_marks::test_clock::pin(T0);
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited"}}"#;
    for newline in ["\r\n", "\n"] {
        let tmp = zai_workspace();
        let header = format!(
            "HTTP/1.1 429 Too Many Requests{newline}Transfer-Encoding: Chunked{newline}{newline}"
        );
        let (left, right) = body.split_at(23);
        let prefix = zai_launch("chunks", "opencode", "").trim_end().to_owned() + "\n" + &header;
        let ingest = |log: &str| {
            ingest_launch_log(tmp.path(), log, "", Some(1))
                .unwrap()
                .mark
                .unwrap()
        };
        let first = ingest(&prefix);
        let partial = format!(
            "{prefix}{:x};ext=a{newline}{left}{newline}{:x}{newline}",
            left.len(),
            right.len()
        );
        assert_eq!(ingest(&partial), first);
        let complete = format!("{partial}{right}{newline}0{newline}X-End: yes{newline}{newline}");
        assert_eq!(ingest(&complete), first);
        assert!((T0 + 24..=T0 + 36).contains(&first.resets_at.unwrap()));
        let next = format!("{complete}{body}{newline}");
        assert!((T0 + 48..=T0 + 72).contains(&ingest(&next).resets_at.unwrap()));

        let tmp = zai_workspace();
        let single = format!("{prefix}{:x}{newline}{body}{newline}0{newline}", body.len());
        let first = ingest_launch_log(tmp.path(), &single, "", Some(1))
            .unwrap()
            .mark
            .unwrap();
        assert!((T0 + 24..=T0 + 36).contains(&first.resets_at.unwrap()));
        let single = format!("{single}Retry-After: 1800{newline}{newline}");
        let mark = ingest_launch_log(tmp.path(), &single, "", Some(1))
            .unwrap()
            .mark
            .unwrap();
        assert_eq!(mark.resets_at, Some(T0 + 1800));
    }
}

#[test]
fn zai_chunked_exhaustion_trailer_corrects_only_its_own_hold() {
    let clock = bad_marks::test_clock::pin(T0);
    let body = r#"{"error":{"code":"1310","message":"Weekly/Monthly Limit Exhausted."}}"#;
    let header = "HTTP/1.1 429 Too Many Requests\r\nTransfer-Encoding: chunked\r\n\r\n";
    let partial =
        zai_launch("weekly", "opencode", &format!("{header}{:x}\r\n{body}\r\n0\r", body.len()));
    let complete = format!("{partial}Retry-After: 120\r\n\r\n");

    for (incremental, independent) in [(false, None), (true, None), (true, Some(240))] {
        clock.set(T0);
        let tmp = zai_workspace();
        let ingest = |log: &str| {
            ingest_launch_log_since(tmp.path(), log, "", Some(1), Some(T0))
                .unwrap()
                .mark
                .unwrap()
        };
        if incremental {
            assert_eq!(ingest(&partial).resets_at, Some(T0 + 21_600));
        }
        if let Some(seconds) = independent {
            ingest(&zai_launch(
                "independent",
                "opencode",
                &format!("HTTP/1.1 429 Too Many Requests\nRetry-After: {seconds}\n{body}"),
            ));
        }
        clock.set(T0 + 1);
        let deadline = T0 + independent.unwrap_or(120);
        let mark = ingest(&complete);
        assert_eq!(mark.resets_at, Some(deadline));
        assert_eq!(mark.model_class, None);
        assert_eq!(ingest(&complete), mark);
        assert!(bad_marks::active_mark_for_class(
            &pool_root(tmp.path()),
            "zai",
            "alpha",
            Some("glm-5-flash"),
            deadline + 1,
        )
        .unwrap()
        .is_none());
    }
}

#[test]
fn zai_success_with_unreadable_releases_keeps_the_pool_selectable() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    registry::add(&root, "zai", "beta", "TEST_KEY", "fake-key", false).unwrap();
    let releases = root.join("zai/.released_accounts.json");
    std::fs::write(&releases, "{").unwrap();
    let check_selectable = || {
        let pool = registry::list_provider(&root, "zai").unwrap();
        assert_eq!(pool.len(), 2);
        assert!(pool.iter().all(|a| a.selectable()));
    };
    let ingest = |id, event, exit| {
        ingest_launch_log(tmp.path(), &zai_launch(id, "opencode", event), "", Some(exit))
    };
    let success = r#"{"type":"text","part":{"text":"OK"}}"#;
    check_selectable();
    assert!(ingest("initial-success", success, 0).is_none());
    check_selectable();
    ingest("first", "Error: rate limit reached", 1)
        .unwrap()
        .mark
        .unwrap();
    clock.set(T0 + 40);
    assert!(ingest("success", success, 0).is_none());
    check_selectable();
    let mark = ingest("next", "Error: rate limit reached", 1)
        .unwrap()
        .mark
        .unwrap();
    assert!((T0 + 64..=T0 + 76).contains(&mark.resets_at.unwrap()), "{mark:?}");
    assert_eq!(std::fs::read_to_string(releases).unwrap(), "{");
}

#[test]
fn zai_completed_http_generation_resets_once_even_when_ingested_in_parts() {
    let clock = bad_marks::test_clock::pin(T0);
    let json = r#"{"object":"chat.completion","choices":[{"message":{"role":"assistant","content":"OK"},"finish_reason":"stop"}]}"#;
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"OK\"}}]}\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\r\n",
        "data: [DONE]\r\n\r\n",
    );
    for (framing, media, body) in [
        (Some("length"), "application/json", json),
        (Some("chunked"), "application/json", json),
        (Some("chunked"), "text/event-stream", stream),
        (Some("length"), "text/event-stream", stream),
        (None, "text/event-stream", stream),
    ] {
        clock.set(T0);
        let tmp = zai_workspace();
        let refuse = |id| {
            let log = zai_launch(id, "opencode", "Error: rate limit reached");
            let mark = ingest_launch_log(tmp.path(), &log, "", Some(1))
                .unwrap()
                .mark
                .unwrap();
            mark.resets_at.unwrap() - bad_marks::epoch_now()
        };
        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {media}\r\n");
        let frame = |body: &str| {
            if framing.is_none() {
                format!("{header}\r\n{body}")
            } else if framing == Some("chunked") {
                format!(
                    "{header}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
                    body.len()
                )
            } else {
                format!("{header}Content-Length: {}\r\n\r\n{body}\n", body.len())
            }
        };
        let first = refuse("first");
        assert!((24..=36).contains(&first));
        clock.set(T0 + 40);
        let health = zai_launch("health", "opencode", &frame(r#"{"status":"ok"}"#));
        assert!(ingest_launch_log(tmp.path(), &health, "", Some(0)).is_none());
        if media == "text/event-stream" {
            for invalid in [
                "data: [DONE]\r\n\r\n",
                stream.split("data: [DONE]").next().unwrap(),
                &stream.replace("\"stop\"", "\"error\""),
            ] {
                let log = zai_launch("incomplete-stream", "opencode", &frame(invalid));
                assert!(ingest_launch_log(tmp.path(), &log, "", Some(0)).is_none());
            }
        }
        let generation = zai_launch("generation", "opencode", &frame(body));
        let partial_len = body.find("[DONE]").unwrap_or(body.len() - 1);
        let incomplete = &generation[..generation.find(body).unwrap() + partial_len];
        assert!(ingest_launch_log(tmp.path(), incomplete, "", Some(0)).is_none());
        assert!((48..=72).contains(&refuse("after-partial")));
        clock.set(T0 + 120);
        assert!(ingest_launch_log(tmp.path(), &generation, "", Some(0)).is_none());
        let first = refuse("after-complete");
        assert!((24..=36).contains(&first), "refusal after HTTP generation lasted {first}s");
        clock.set(T0 + 160);
        assert!(ingest_launch_log(tmp.path(), &generation, "", Some(0)).is_none());
        assert!((48..=72).contains(&refuse("after-replay")));
    }
}

#[test]
fn zai_success_on_another_class_resets_the_streak_in_either_delivery_order() {
    let _clock = bad_marks::test_clock::pin(T0 + 4);
    for reverse in [false, true] {
        let tmp = zai_workspace();
        let refusal = zai_launch("refused", "opencode", "Error: rate limit reached");
        let success = |id| {
            zai_launch(id, "opencode", r#"{"type":"text","part":{"text":"OK"}}"#)
                .replace("glm-5", "model-b")
        };
        let mut history = [
            (refusal, 1, T0),
            (success("ok"), 0, T0 + 1),
            (success("ok2"), 0, T0 + 3),
        ];
        if reverse {
            history.reverse();
        }
        for (log, exit, at) in history {
            let _ = ingest_launch_log_since(tmp.path(), &log, "", Some(exit), Some(at));
        }
        let mark = bad_marks::active_mark_for_class(
            &pool_root(tmp.path()),
            "zai",
            "alpha",
            Some("glm-5"),
            T0 + 4,
        )
        .unwrap()
        .expect("the other model's success leaves this class held");
        assert!((T0 + 24..=T0 + 36).contains(&mark.resets_at.unwrap()));
        for (id, at) in [("between", T0 + 2), ("next", T0 + 4)] {
            let log = zai_launch(id, "opencode", "Error: rate limit reached").replace("glm-5", id);
            let next = ingest_launch_log_since(tmp.path(), &log, "", Some(1), Some(at))
                .unwrap()
                .mark
                .unwrap();
            assert!((at + 24..=at + 36).contains(&next.resets_at.unwrap()), "{next:?}");
        }
    }
}

#[test]
fn zai_older_launch_reprices_the_later_refusal_on_its_own_class() {
    let _clock = bad_marks::test_clock::pin(T0 + 1);
    for order in [[0, 1], [1, 0]] {
        let tmp = zai_workspace();
        for i in order {
            let class = ["model-a", "model-b"][i];
            let contents =
                zai_launch(class, "opencode", "Error: rate limit reached").replace("glm-5", class);
            ingest_launch_log_since(tmp.path(), &contents, "", Some(1), Some(T0 + i as u64))
                .unwrap();
        }
        for (class, range) in [
            ("model-a", T0 + 24..=T0 + 36),
            ("model-b", T0 + 1 + 48..=T0 + 1 + 72),
        ] {
            let mark = bad_marks::active_mark_for_class(
                &pool_root(tmp.path()),
                "zai",
                "alpha",
                Some(class),
                T0 + 1,
            )
            .unwrap()
            .unwrap();
            assert!(range.contains(&mark.resets_at.unwrap()), "{order:?}: {mark:?}");
        }
    }
}

#[test]
fn zai_appended_retry_after_is_anchored_to_the_original_response() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let contents = zai_launch("partial", "opencode", "Error: rate limit reached");
    let ingest = |log: &str| {
        ingest_launch_log(tmp.path(), log, "", Some(1))
            .unwrap()
            .mark
    };
    assert!((T0 + 24..=T0 + 36).contains(&ingest(&contents).unwrap().resets_at.unwrap()));
    clock.set(T0 + 50);
    let continued = format!("{contents}Retry-After: 1800\n");
    assert_eq!(ingest(&continued).unwrap().resets_at, Some(T0 + 1800));
    clock.set(T0 + 1801);
    assert!(ingest(&continued).is_none());
    let next = ingest(&zai_launch("next", "opencode", "Error: rate limit reached")).unwrap();
    assert!((T0 + 1801 + 24..=T0 + 1801 + 36).contains(&next.resets_at.unwrap()));
}

#[test]
fn zai_short_provider_correction_replaces_only_its_own_provisional_deadline() {
    let clock = bad_marks::test_clock::pin(T0);
    for (independent, arrived_first) in [(false, false), (true, true), (true, false)] {
        clock.set(T0);
        let tmp = zai_workspace();
        let ingest = |log: &str| {
            ingest_launch_log(tmp.path(), log, "", Some(1))
                .unwrap()
                .mark
        };
        let partial = zai_launch("partial", "opencode", "Error: rate limit reached");
        let other =
            zai_launch("independent", "opencode", "Error: rate limit reached\nRetry-After: 15");
        if independent && arrived_first {
            ingest(&other);
        }
        assert!((T0 + 24..=T0 + 36).contains(&ingest(&partial).unwrap().resets_at.unwrap()));
        if independent && !arrived_first {
            ingest(&other);
        }
        clock.set(T0 + 2);
        let complete = format!("{partial}Retry-After: 5\n");
        let deadline = T0 + if independent { 15 } else { 5 };
        assert_eq!(ingest(&complete).unwrap().resets_at, Some(deadline));
        clock.set(deadline);
        assert!(ingest(&complete).is_none());
    }

    // The proxy's provider-directed writer also contributes an independent
    // deadline, even when it is initially hidden by the local one.
    clock.set(T0);
    let tmp = zai_workspace();
    let partial = zai_launch("proxied-peer", "opencode", "Error: rate limit reached");
    ingest_launch_log(tmp.path(), &partial, "", Some(1)).unwrap();
    bad_marks::escalate_bad_until_for_class(
        &pool_root(tmp.path()),
        "zai",
        "alpha",
        "provider Retry-After",
        T0 + 15,
        Some("glm-5"),
        T0,
    )
    .unwrap();
    let corrected = ingest_launch_log(tmp.path(), &format!("{partial}Retry-After: 5"), "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert_eq!(corrected.resets_at, Some(T0 + 15));

    // A header can first arrive after its own deadline but while the local
    // provisional hold is still active.
    clock.set(T0);
    let tmp = zai_workspace();
    let partial = zai_launch("expired", "opencode", "Error: rate limit reached");
    ingest_launch_log(tmp.path(), &partial, "", Some(1)).unwrap();
    clock.set(T0 + 10);
    assert!(ingest_launch_log(tmp.path(), &format!("{partial}Retry-After: 5"), "", Some(1))
        .unwrap()
        .mark
        .is_none());
}

#[test]
fn zai_delayed_success_reprices_the_later_models_existing_mark() {
    let _clock = bad_marks::test_clock::pin(T0 + 10);
    for later_success_seen in [false, true] {
        let tmp = zai_workspace();
        let later = zai_launch("later", "opencode", "Error: rate limit reached")
            .replace("glm-5", "model-b");
        let ingest = |log: &str, at| {
            ingest_launch_log_since(tmp.path(), log, "", Some(1), Some(at))
                .unwrap()
                .mark
                .unwrap()
        };
        ingest(&zai_launch("before", "opencode", "Error: rate limit reached"), T0);
        let second = ingest(&later, T0 + 2);
        let second_delay = second.resets_at.unwrap() - (T0 + 2);
        assert!((48..=72).contains(&second_delay));
        let success = |id| {
            zai_launch(id, "opencode", r#"{"type":"text","part":{"text":"OK"}}"#)
                .replace("glm-5", "model-c")
        };
        if later_success_seen {
            assert!(ingest_launch_log_since(
                tmp.path(),
                &success("newer"),
                "",
                Some(0),
                Some(T0 + 5)
            )
            .is_none());
        }
        assert!(ingest_launch_log_since(tmp.path(), &success("late"), "", Some(0), Some(T0 + 1))
            .is_none());
        let repriced = ingest(&later, T0 + 10);
        assert_eq!(repriced.resets_at, Some(T0 + 2 + second_delay / 2));
        assert_eq!(repriced.model_class.as_deref(), Some("model-b"));
        assert_eq!(repriced.observed_at, Some(T0 + 2));
    }
}

#[test]
fn pi_terminal_refusals_count_each_request_once_on_live_and_exit_scans() {
    use crate::api_keys_pool::live_watch::LiveWatch;
    let _clock = bad_marks::test_clock::pin(T0 + 5);
    for (attempts, live) in [(1, false), (4, false), (4, true)] {
        let tmp = zai_workspace();
        let mut output = String::new();
        for attempt in 0..attempts {
            let message = serde_json::json!({
                "role":"assistant", "provider":"zai", "model":"glm-5",
                "timestamp":(T0 + attempt) * 1000, "stopReason":"error",
                "errorMessage":r#"429: {"code":"1302","message":"Rate limit reached for requests"}"#
            });
            // Pi repeats the failed message in turn_end and agent_end.
            for event in [
                serde_json::json!({"type":"message_end","message":message}),
                serde_json::json!({"type":"turn_end","message":message}),
                serde_json::json!({"type":"agent_end","messages":[message]}),
            ] {
                output.push_str(&format!("{event}\n"));
            }
        }
        let log = zai_launch("pi-retries", "pi", &output);
        let mark = || {
            bad_marks::active_mark(&pool_root(tmp.path()), "zai", "alpha", T0 + 5)
                .unwrap()
                .unwrap()
        };
        let live_mark = live.then(|| {
            let path = tmp.path().join("pi.log");
            std::fs::write(&path, &log).unwrap();
            let mut watch = LiveWatch::new("");
            watch.poll(&path);
            watch
                .take_zai_evidence(&path)
                .unwrap()
                .try_persist(tmp.path())
                .unwrap();
            mark()
        });
        assert!(ingest_launch_log(tmp.path(), &log, "", Some(0)).is_none());
        let after = mark();
        let seen = T0 + 5;
        let nominal = 30 << (attempts - 1);
        assert_eq!(after.observed_at, Some(seen));
        assert!((nominal * 8 / 10..=nominal * 12 / 10).contains(&(after.resets_at.unwrap() - seen)));
        if let Some(live_mark) = live_mark {
            assert_eq!(after, live_mark);
        }
        assert!(ingest_launch_log(tmp.path(), &log, "", Some(0)).is_none());
        assert_eq!(mark(), after);
    }
}

#[test]
fn zai_pi_preserves_the_provider_deadline_in_its_terminal_error() {
    use crate::api_keys_pool::live_watch::LiveWatch;
    let clock = bad_marks::test_clock::pin(T0);
    for live in [false, true] {
        let tmp = zai_workspace();
        clock.set(T0 + 38);
        let event = serde_json::json!({
            "type": "message_end",
            "message": {
                "role": "assistant", "provider": "zai", "timestamp": T0 * 1000,
                "stopReason": "error",
                "errorMessage": r#"429: {"code":"1302","message":"Rate limit reached for requests","retry_after":1800}"#
            }
        });
        let log = zai_launch("pi-with-retry", "pi", &event.to_string());
        if live {
            let path = tmp.path().join("pi.log");
            std::fs::write(&path, &log).unwrap();
            let mut watch = LiveWatch::new("");
            watch.poll(&path);
            watch
                .take_zai_evidence(&path)
                .unwrap()
                .try_persist(tmp.path())
                .unwrap();
            clock.set(T0 + 75);
        }
        ingest_launch_log(tmp.path(), &log, "", Some(1)).unwrap();
        let root = pool_root(tmp.path());
        let mark = |now| bad_marks::active_mark(&root, "zai", "alpha", now).unwrap();
        let until = T0 + 38 + 1800;
        let held = mark(until - 1).expect("Pi's provider deadline is still active");
        assert_eq!(held.observed_at, Some(T0 + 38));
        assert_eq!(held.resets_at, Some(until));
        assert!(mark(until).is_none());
    }
}

#[test]
fn zai_pi_cooldown_starts_when_the_terminal_refusal_is_observed() {
    use crate::api_keys_pool::live_watch::LiveWatch;
    let clock = bad_marks::test_clock::pin(T0);
    for live in [false, true] {
        let tmp = zai_workspace();
        let event = serde_json::json!({
            "type": "message_end",
            "message": {
                "role": "assistant", "provider": "zai", "timestamp": T0 * 1000,
                "stopReason": "error",
                "errorMessage": r#"429: {"code":"1302","message":"Rate limit reached for requests"}"#
            }
        });
        let log = zai_launch("slow-pi", "pi", &event.to_string());
        let reply = T0 + 38;
        clock.set(reply);
        if live {
            let path = tmp.path().join("pi.log");
            std::fs::write(&path, &log).unwrap();
            let mut watch = LiveWatch::new("");
            watch.poll(&path);
            watch
                .take_zai_evidence(&path)
                .unwrap()
                .try_persist(tmp.path())
                .unwrap();
        } else {
            let _ = ingest_launch_log(tmp.path(), &log, "", Some(0));
        }
        let root = pool_root(tmp.path());
        let mark = |now| bad_marks::active_mark(&root, "zai", "alpha", now).unwrap();
        let first = mark(reply + 1).expect("the slow request must still be held after its reply");
        assert_eq!(first.observed_at, Some(reply));
        let until = first.resets_at.unwrap();
        assert!((reply + 24..=reply + 36).contains(&until));

        clock.set(reply + 20);
        let _ = ingest_launch_log(tmp.path(), &log, "", Some(0));
        assert_eq!(mark(reply + 20), Some(first));
        assert!(mark(until).is_none());
    }
}

#[test]
fn zai_pi_completed_assistant_response_resets_the_key() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let refuse = |id| {
        ingest_launch_log(
            tmp.path(),
            &zai_launch(id, "pi", "Error: rate limit reached"),
            "",
            Some(1),
        )
        .unwrap()
        .mark
        .unwrap()
        .resets_at
        .unwrap()
            - bad_marks::epoch_now()
    };
    assert!((24..=36).contains(&refuse("first")));
    clock.set(T0 + 40);
    for (role, reason) in [
        ("user", "stop"),
        ("assistant", "error"),
        ("assistant", "aborted"),
    ] {
        let event = serde_json::json!({"type":"message_end","message":{"role":role,"provider":"zai","stopReason":reason,"usage":{"input":1,"output":0}}});
        assert!(ingest_launch_log(
            tmp.path(),
            &zai_launch(reason, "pi", &event.to_string()),
            "",
            Some(0)
        )
        .is_none());
    }
    assert!((48..=72).contains(&refuse("second")));
    clock.set(T0 + 120);
    let success = r#"{"type":"message_end","message":{"role":"assistant","provider":"zai","stopReason":"stop","usage":{"input":3,"output":2}}}"#;
    assert!(ingest_launch_log(tmp.path(), &zai_launch("ok", "pi", success), "", Some(0)).is_none());
    assert!((24..=36).contains(&refuse("third")));
}

#[test]
fn review_zai_opencode_uses_retry_after_in_serialized_response_body() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let mut event: serde_json::Value = serde_json::from_str(CAPTURED_ZAI_RATE_LIMIT_EVENT).unwrap();
    event["timestamp"] = (T0 * 1000).into();
    let data = &mut event["error"]["data"];
    let mut body: serde_json::Value =
        serde_json::from_str(data["responseBody"].as_str().unwrap()).unwrap();
    body["error"]["retry_after"] = 1800.into();
    data["responseBody"] = body.to_string().into();

    let log = zai_launch("native-error", "opencode", &event.to_string());
    let mark = ingest_launch_log(tmp.path(), &log, "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert_eq!(mark.resets_at, Some(T0 + 1800));
    let select = || {
        crate::api_keys_pool::select::select_api_key_for(
            tmp.path(),
            "zai",
            None,
            Some("glm-5"),
            None,
        )
    };
    clock.set(T0 + 37);
    assert!(select().is_err());
    clock.set(T0 + 1800);
    assert_eq!(select().unwrap().name, "alpha");
}

#[test]
fn review_zai_pi_only_recovers_on_a_completion_from_zai() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let log =
        zai_launch("refusal", "opencode", "HTTP/1.1 429 Too Many Requests\nRetry-After: 1800");
    let mark = ingest_launch_log(tmp.path(), &log, "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert_eq!(mark.resets_at, Some(T0 + 1800));

    clock.set(T0 + 11);
    for (id, provider) in [
        ("switched", Some("openai")),
        ("unattributed", None),
        ("matching", Some("zai")),
    ] {
        let mut event = serde_json::json!({"type":"message_end","message":{
            "role":"assistant","stopReason":"stop","model":"glm-5",
            "usage":{"input":3,"output":2}
        }});
        if let Some(provider) = provider {
            event["message"]["provider"] = provider.into();
        }
        let log = zai_launch(id, "pi", &event.to_string());
        assert!(ingest_launch_log(tmp.path(), &log, "", Some(0)).is_none());
        let held = bad_marks::active_mark_for_class(
            &pool_root(tmp.path()),
            "zai",
            "alpha",
            Some("glm-5"),
            bad_marks::epoch_now(),
        )
        .unwrap();
        if provider == Some("zai") {
            assert!(held.is_none());
        } else {
            assert_eq!(
                held.and_then(|mark| mark.resets_at),
                Some(T0 + 1800),
                "{id} must leave the Z.ai hold in place",
            );
        }
    }
}

#[test]
fn zai_late_success_preserves_only_the_refusals_that_followed_it() {
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let refuse = |id, at| {
        ingest_launch_log_since(
            tmp.path(),
            &zai_launch(id, "opencode", "Error: rate limit reached"),
            "",
            Some(1),
            Some(at),
        )
        .unwrap()
        .mark
    };
    assert!(refuse("before-success", T0).is_some());
    clock.set(T0 + 100);
    assert!(refuse("after-success", T0 + 100).is_some());
    clock.set(T0 + 200);
    let success = zai_launch("ok", "opencode", r#"{"type":"text","part":{"text":"OK"}}"#);
    assert!(ingest_launch_log_since(tmp.path(), &success, "", Some(0), Some(T0 + 50)).is_none());
    let second = refuse("next", T0 + 200).unwrap();
    assert!((48..=72).contains(&(second.resets_at.unwrap() - (T0 + 200))), "{second:?}");
    clock.set(T0 + 300);
    assert!(refuse("late-pre-success-refusal", T0 + 2).is_none());
    let third = refuse("last", T0 + 300).unwrap();
    assert!((96..=144).contains(&(third.resets_at.unwrap() - (T0 + 300))), "{third:?}");
}

#[test]
fn zai_healthy_proxy_success_preserves_late_launch_hold_for_its_model() {
    use crate::api_keys_pool::select_api_key_for;

    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    registry::add(&root, "zai", "beta", "TEST_KEY", "fake-key", false).unwrap();
    bad_marks::observe_zai(
        &root,
        "alpha",
        uuid::Uuid::nil(),
        Some("glm-5.1"),
        bad_marks::ZaiResponse::Success { at_ms: T0 * 1000 },
    )
    .unwrap();

    let log = zai_launch("late-refusal", "opencode", "Error: rate limit reached");
    let mark = ingest_launch_log_since(tmp.path(), &log, "", Some(1), Some(T0 - 3))
        .unwrap()
        .mark
        .expect("success must preserve an earlier refusal's model hold");
    assert!((T0 + 21..=T0 + 33).contains(&mark.resets_at.unwrap()), "{mark:?}");
    let chosen =
        select_api_key_for(tmp.path(), "zai", Some("TEST_KEY"), Some("glm-5"), None).unwrap();
    assert_eq!(chosen.name, "beta");
    assert!(bad_marks::active_mark_for_class(&root, "zai", "alpha", Some("glm-5.1"), T0)
        .unwrap()
        .is_none());
}

#[test]
fn zai_healthy_proxy_success_resets_streak_with_earlier_launch_history() {
    use crate::api_keys_pool::MarkWrite;

    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace();
    let root = pool_root(tmp.path());
    let success = zai_launch("old-success", "opencode", r#"{"type":"text","part":{"text":"OK"}}"#);
    assert!(ingest_launch_log_since(tmp.path(), &success, "", Some(0), Some(T0 - 180)).is_none());
    bad_marks::observe_zai(
        &root,
        "alpha",
        uuid::Uuid::nil(),
        Some("glm-5.1"),
        bad_marks::ZaiResponse::Success { at_ms: T0 * 1000 },
    )
    .unwrap();

    let log = zai_launch("late-refusal", "opencode", "Error: rate limit reached");
    assert!(ingest_launch_log_since(tmp.path(), &log, "", Some(1), Some(T0 - 120))
        .unwrap()
        .mark
        .is_none());
    let next = bad_marks::observe_zai(
        &root,
        "alpha",
        uuid::Uuid::nil(),
        Some("glm-5.1"),
        bad_marks::ZaiResponse::Refusal {
            at_ms: T0 * 1000 + 1,
        },
    )
    .unwrap();
    let [(_, MarkWrite::Written(mark))] = next.as_slice() else {
        panic!("expected one written mark, got {next:?}");
    };
    assert!((T0 + 24..=T0 + 36).contains(&mark.resets_at.unwrap()), "{mark:?}");
}

#[test]
fn zai_exit_preserves_a_plain_refusal_before_a_timestamped_success() {
    let clock = bad_marks::test_clock::pin(T0 + 70);
    let success = serde_json::json!({"type":"text","timestamp":(T0+45)*1000+500,
        "part":{"text":"OK","messageID":"one"}});
    let refusals = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1800\r\n\r\n\
                    HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n";
    for prior_scan in [false, true] {
        let tmp = zai_workspace();
        clock.set(T0 + 70);
        if prior_scan {
            let prefix = zai_launch("mixed", "opencode", refusals);
            let mark = ingest_launch_log(tmp.path(), &prefix, "", Some(1))
                .unwrap()
                .mark
                .unwrap();
            assert_eq!(mark.resets_at, Some(T0 + 70 + 1800));
        }
        let contents = zai_launch(
            "mixed",
            "opencode",
            &format!("{refusals}{success}\nError: connection reset"),
        );
        for _ in 0..2 {
            let _ = ingest_launch_log(tmp.path(), &contents, "", Some(1));
            assert!(bad_marks::active_mark(&pool_root(tmp.path()), "zai", "alpha", T0 + 70)
                .unwrap()
                .is_none());
        }
        clock.set(T0 + 150);
        let next = zai_launch("next", "opencode", "Error: rate limit reached");
        let mark = ingest_launch_log(tmp.path(), &next, "", Some(1))
            .unwrap()
            .mark
            .unwrap();
        assert!((24..=36).contains(&(mark.resets_at.unwrap() - (T0 + 150))), "{mark:?}");
    }
}

#[test]
fn zai_delayed_native_events_use_the_response_timestamp() {
    let clock = bad_marks::test_clock::pin(T0 + 10);
    let tmp = zai_workspace();
    let event = serde_json::json!({"type":"error", "timestamp":T0 * 1000 + 900,
        "error":{"status":429, "message":"rate limit"}});
    let contents = zai_launch("later", "opencode", &event.to_string());
    let first = ingest_launch_log(tmp.path(), &contents, "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert!((T0 + 24..=T0 + 36).contains(&first.resets_at.unwrap()), "{first:?}");

    clock.set(T0 + 50);
    let event = serde_json::json!({"type":"message_end","message":{"role":"assistant",
        "provider":"zai","stopReason":"stop","timestamp":T0 * 1000 + 100,"usage":{"output":1}}});
    let success = zai_launch("earlier", "pi", &event.to_string());
    assert!(ingest_launch_log(tmp.path(), &success, "", Some(0)).is_none());
    let next = zai_launch("next", "opencode", "Error: rate limit reached");
    let second = ingest_launch_log(tmp.path(), &next, "", Some(1))
        .unwrap()
        .mark
        .unwrap();
    assert!((48..=72).contains(&(second.resets_at.unwrap() - (T0 + 50))), "{second:?}");
}

/// #16597: a proxied launch's usage marker carries the instant its proxy saw
/// the provider refuse a request, and the exit-time pass orders its own
/// evidence by it. A release between that refusal and the run's exit is
/// therefore not undone by the pass. A launch that names no such instant —
/// not proxied, or proxied without a refusal — is marked as before, its
/// evidence timed at the pass.
#[test]
fn the_exit_pass_orders_a_proxied_launchs_evidence_by_the_proxy_observation() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    let site = super::super::fleet::Site::resolve(tmp.path(), PROVIDER).unwrap();
    let class = Some("glm-5.3-flash");
    let proxy = bad_marks::escalate_bad_for_class(
        &pool_root(tmp.path()),
        PROVIDER,
        "alpha",
        "rate-limited (classified at the egress proxy; default cooldown)",
        Some(60),
        class,
        T0,
    )
    .unwrap();
    assert!(matches!(proxy, bad_marks::MarkWrite::Written(_)));
    // The harness retried, and the provider took it.
    clock.set(T0 + 5);
    super::super::fleet::recovered(&site, PROVIDER, "alpha", class, T0 + 5).unwrap();
    assert!(active(tmp.path(), "alpha", class).is_none());

    // The run later exits non-zero; its log still quotes the refusal, and
    // its usage line says when the proxy saw it.
    clock.set(T0 + 40);
    let marker = format!(
        "# LOOM_EGRESS_USAGE launch=x provider=zai-coding-plan account=alpha request_bytes=13 \
         response_bytes=72 bad_marked=true bad_marked_at={T0} x-ratelimit-remaining=0"
    );
    let contents = log(
        "pool",
        Some("alpha"),
        "glm-5.3-flash",
        &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{marker}"),
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::RateLimited);
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);
    assert!(active(tmp.path(), "alpha", class).is_none(), "the release stands");

    // The in-run watcher's instant is used the same way when there is no marker.
    let feedback =
        ingest_launch_log_since(tmp.path(), &contents, ANCHOR, Some(1), Some(T0)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");

    // A launch whose proxy marked nothing: as before.
    let unmarked = contents.replace(&format!("bad_marked_at={T0}"), "bad_marked_at=0");
    let feedback = ingest_launch_log(tmp.path(), &unmarked, ANCHOR, Some(1)).unwrap();
    let mark = feedback
        .mark
        .expect("evidence with no earlier instant is timed at the pass");
    assert_eq!(mark.observed_at, Some(T0 + 40));
}

/// #16597: a launch's failure is attributed to the pool its record names,
/// never to whichever pool holds that account name now.
#[test]
fn a_launch_record_names_the_pool_its_failure_is_attributed_to() {
    let ws = workspace(&["alpha"]);
    let mut value = serde_json::from_str::<serde_json::Value>(
        launch_line("pool", Some("alpha"), "glm-5.3-flash")
            .strip_prefix(LAUNCH_RECORD_PREFIX)
            .unwrap(),
    )
    .unwrap();
    value["credentialPool"] = "shared".into();
    let text = format!("{LAUNCH_RECORD_PREFIX}{value}");
    let record = parse_launch_record(&text).unwrap();
    assert_eq!(record.pool_origin.as_deref(), Some("shared"));
    // The shared pool is not enabled here: the failure is not re-pointed at
    // the per-repo account of the same name.
    assert!(record.site(ws.path()).is_err());

    let local = LaunchRecord {
        pool_origin: Some("workspace".into()),
        ..record.clone()
    };
    assert_eq!(local.site(ws.path()).unwrap().root, pool_root(ws.path()));
    let bogus = LaunchRecord {
        pool_origin: Some("elsewhere".into()),
        ..record
    };
    assert!(bogus.site(ws.path()).is_err());
}
