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

/// #16600: the one pool provider whose transient refusals back off.
const ZAI: &str = "zai";

fn zai_workspace(names: &[&str]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = pool_root(tmp.path());
    for name in names {
        registry::add(&root, ZAI, name, "ZAI_API_KEY", "fake-key", false).unwrap();
    }
    tmp
}

/// [`log`] for a launch on the Z.ai pool.
fn zai_log(account: &str, harness_output: &str) -> String {
    log("pool", Some(account), "glm-5.3-flash", harness_output)
        .replace("\"credentialProvider\":\"loomtest\"", "\"credentialProvider\":\"zai\"")
}

fn zai_active(workspace: &Path, name: &str) -> Option<BadMark> {
    bad_marks::active_mark_for_class(
        &pool_root(workspace),
        ZAI,
        name,
        Some("glm-5.3-flash"),
        bad_marks::epoch_now(),
    )
    .unwrap()
}

/// The refusal the egress proxy saw at the start of second `at`, zero
/// jitter: what its `bad_mark_at_proxy` writes, through the ladder's own
/// entry point.
fn zai_proxy_refusal(workspace: &Path, name: &str, at: u64) -> bad_marks::backoff::Outcome {
    bad_marks::backoff::refuse_jittered(
        &pool_root(workspace),
        name,
        Some("glm-5.3-flash"),
        at * 1000,
        "rate-limited (classified at the egress proxy; local Z.ai exponential backoff)",
        || 0,
    )
    .unwrap()
    .outcome
}

/// The usage marker a proxied launch's log ends with once its proxy has
/// marked a refusal seen at `at`.
fn zai_usage_marker(at: u64) -> String {
    format!(
        "# LOOM_EGRESS_USAGE launch=x provider=zai-coding-plan account=alpha request_bytes=13 \
         response_bytes=72 bad_marked=true bad_marked_at={at}"
    )
}

/// #16600: the proxy counts a proxied launch's refusals; the exit-time pass
/// over the same log replays the last of them by the proxy's instant. The
/// replay advances nothing and asks for the hold already recorded, so it
/// neither re-arms an expired hold nor replaces a live one with 60 seconds.
#[test]
fn a_proxied_zai_refusal_replayed_by_the_exit_pass_counts_once() {
    use crate::api_keys_pool::bad_marks::backoff::Outcome;
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    // One launch, two distinct responses: 30 seconds, then 60.
    for (at, cooldown) in [(T0, 30), (T0 + 1, 60)] {
        match zai_proxy_refusal(tmp.path(), "alpha", at) {
            Outcome::Held { cooldown: held, .. } => assert_eq!(held, cooldown),
            other => panic!("the proxy sees each response once: {other:?}"),
        }
    }

    // The launch exits; its log replays the second response.
    clock.set(T0 + 2);
    let contents = zai_log(
        "alpha",
        &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(T0 + 1)),
    );
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::RateLimited);
    assert_eq!(
        feedback.mark.map(|mark| mark.resets_at),
        Some(Some(T0 + 61)),
        "{}",
        feedback.detail
    );
    assert!(feedback.detail.contains("already bad-marked"), "{}", feedback.detail);

    // Once that hold has lapsed, the replay writes nothing.
    clock.set(T0 + 62);
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);
    assert!(zai_active(tmp.path(), "alpha").is_none());

    // The streak survived the expiry: the next distinct refusal is the third.
    clock.set(T0 + 70);
    match zai_proxy_refusal(tmp.path(), "alpha", T0 + 70) {
        Outcome::Held { cooldown, .. } => assert_eq!(cooldown, 120),
        other => panic!("the ladder sizes the refusal: {other:?}"),
    }
    assert_eq!(zai_active(tmp.path(), "alpha").map(|mark| mark.resets_at), Some(Some(T0 + 190)));
}

/// #16600: a request the proxy saw admitted between its refusal and the
/// exit-time pass proves the replayed refusal over and starts the ladder
/// again.
#[test]
fn a_proxied_zai_success_before_the_exit_pass_proves_the_replay_over() {
    use crate::api_keys_pool::bad_marks::backoff::{self, Outcome};
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    zai_proxy_refusal(tmp.path(), "alpha", T0);
    zai_proxy_refusal(tmp.path(), "alpha", T0 + 1);
    let contents = zai_log(
        "alpha",
        &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(T0 + 1)),
    );

    // The harness retried and the provider took it: what `recover_at_proxy` does.
    clock.set(T0 + 5);
    let site = super::super::fleet::Site::resolve(tmp.path(), ZAI).unwrap();
    backoff::recover(&pool_root(tmp.path()), "alpha", Some("glm-5.3-flash"), (T0 + 5) * 1000)
        .unwrap();
    super::super::fleet::recovered(&site, ZAI, "alpha", Some("glm-5.3-flash"), T0 + 5).unwrap();
    assert!(zai_active(tmp.path(), "alpha").is_none());

    clock.set(T0 + 6);
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);

    // The next refusal starts the ladder again.
    clock.set(T0 + 10);
    match zai_proxy_refusal(tmp.path(), "alpha", T0 + 10) {
        Outcome::Held { cooldown, .. } => assert_eq!(cooldown, 30),
        other => panic!("the ladder sizes the refusal: {other:?}"),
    }
}

/// #16600: a provider-directed horizon is not the ladder's. A proxied launch
/// whose provider said `retry-after: 1800` is held for those 1,800 seconds
/// by the exit-time pass exactly as before, and no streak is kept for it.
#[test]
fn a_provider_directed_zai_horizon_keeps_its_own_length() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    // SYNTHETIC: the captured 1302 event with a `retry-after` response header added.
    let directed =
        CAPTURED_ZAI_RATE_LIMIT_EVENT.replace("\"date\":", "\"retry-after\":\"1800\",\"date\":");
    let contents = zai_log("alpha", &format!("{directed}\n{}", zai_usage_marker(T0)));
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.classification, Classification::RateLimited);
    let mark = feedback.mark.expect("the provider's horizon is kept");
    assert_eq!(mark.resets_at, Some(T0 + 1800));
    assert!(mark.reason.contains("provider-reported reset"), "{}", mark.reason);
    assert!(
        !pool_root(tmp.path())
            .join(ZAI)
            .join(bad_marks::BACKOFF_FILE)
            .exists(),
        "no streak for a refusal the provider directed"
    );
}

/// #16600: a streak file that cannot be read costs the ladder, never the
/// hold — the exit-time pass falls back to the flat default cooldown.
#[test]
fn an_unreadable_zai_streak_file_falls_back_to_the_default_cooldown() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    std::fs::write(
        pool_root(tmp.path())
            .join(ZAI)
            .join(".backoff_accounts.json"),
        "{not json",
    )
    .unwrap();
    let contents =
        zai_log("alpha", &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(T0)));
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    let mark = feedback.mark.expect("held regardless");
    assert_eq!(mark.resets_at, Some(T0 + 60));
    assert!(feedback.detail.contains("for 60s (default cooldown)"), "{}", feedback.detail);
}

/// What the proxy's flat writer records for a response that named its own
/// deadline: `bad_mark_at_proxy`'s non-ladder path.
fn zai_proxy_directed(workspace: &Path, name: &str, at: u64, until: u64) {
    bad_marks::escalate_bad_until_for_class(
        &pool_root(workspace),
        ZAI,
        name,
        "rate-limited (classified at the egress proxy; provider-reported reset)",
        until,
        Some("glm-5.3-flash"),
        at,
    )
    .unwrap();
}

/// Finding 1 of the #16600 review: one launch's first response said
/// `retry-after: 1800`; after that hold, a plain 1302 got 30 seconds at the
/// proxy. The exit pass replays the last response the proxy marked, by its
/// own record — never the earlier response's directive, which the launch's
/// text still carries, re-anchored to 1,800 seconds from the later answer.
#[test]
fn the_exit_pass_never_reanchors_an_earlier_responses_directive_on_the_last_refusal() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    zai_proxy_directed(tmp.path(), "alpha", T0, T0 + 1800);
    let second = T0 + 1801;
    clock.set(second);
    assert!(matches!(
        zai_proxy_refusal(tmp.path(), "alpha", second),
        bad_marks::backoff::Outcome::Held { cooldown: 30, .. }
    ));
    // SYNTHETIC: the captured 1302 event with a `retry-after` response header
    // added, then the plain event — the launch's two responses.
    let directed =
        CAPTURED_ZAI_RATE_LIMIT_EVENT.replace("\"date\":", "\"retry-after\":\"1800\",\"date\":");
    let contents = zai_log(
        "alpha",
        &format!("{directed}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(second)),
    );

    clock.set(second + 5);
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(
        feedback.mark.and_then(|mark| mark.resets_at),
        Some(second + 30),
        "{}",
        feedback.detail
    );
    assert_eq!(
        zai_active(tmp.path(), "alpha").and_then(|mark| mark.resets_at),
        Some(second + 30)
    );

    // And once that 30-second hold has lapsed, the replay restores nothing.
    clock.set(second + 31);
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);
    assert!(zai_active(tmp.path(), "alpha").is_none());
}

/// Finding 1 of the #16600 review, the other way round: the last response
/// the proxy marked carried its own directive. The proxy's mark is that
/// response's record, so the exit pass writes nothing over it.
#[test]
fn the_exit_pass_leaves_a_response_the_proxy_marked_with_its_own_deadline() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    zai_proxy_directed(tmp.path(), "alpha", T0, T0 + 10);
    let directed =
        CAPTURED_ZAI_RATE_LIMIT_EVENT.replace("\"date\":", "\"retry-after\":\"1800\",\"date\":");
    let contents = zai_log(
        "alpha",
        &format!("{directed}\n{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(T0)),
    );
    clock.set(T0 + 11);
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);
    assert!(zai_active(tmp.path(), "alpha").is_none());
}

/// Finding 2 of the #16600 review: a 30-second first hold at T, an
/// admission on the same model at T+40, exit replay at T+41 — the key is not
/// held again until T+60.
#[test]
fn the_exit_pass_does_not_restore_a_hold_an_admission_proved_over() {
    use crate::api_keys_pool::bad_marks::backoff;
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    zai_proxy_refusal(tmp.path(), "alpha", T0);
    clock.set(T0 + 40);
    backoff::recover(&pool_root(tmp.path()), "alpha", Some("glm-5.3-flash"), (T0 + 40) * 1000)
        .unwrap();
    clock.set(T0 + 41);
    let contents =
        zai_log("alpha", &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(T0)));
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(zai_active(tmp.path(), "alpha").is_none());
}

/// Finding 2 of the #16600 review: six later refusals on another model let
/// the first refusal go from the streak before the exit replay; the replay
/// restores nothing.
#[test]
fn the_exit_pass_does_not_restore_a_hold_the_streak_let_go() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    zai_proxy_refusal(tmp.path(), "alpha", T0);
    clock.set(T0 + 31);
    for n in 0..6 {
        bad_marks::backoff::refuse_jittered(
            &pool_root(tmp.path()),
            "alpha",
            Some("glm-5.4"),
            (T0 + 31 + n) * 1000,
            "rate-limited",
            || 0,
        )
        .unwrap();
    }
    clock.set(T0 + 41);
    let contents =
        zai_log("alpha", &format!("{CAPTURED_ZAI_RATE_LIMIT_EVENT}\n{}", zai_usage_marker(T0)));
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(zai_active(tmp.path(), "alpha").is_none());
}

/// The captured 1302 event with its stamp moved into second `at`. SYNTHETIC:
/// only the `timestamp` value changes; the capture's own is 2026-11-16.
fn zai_1302(at: u64) -> String {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;
    CAPTURED_ZAI_RATE_LIMIT_EVENT
        .replace("\"timestamp\":1794828816841", &format!("\"timestamp\":{}", at * 1000 + 500))
}

/// One part of the assistant's answer, as `opencode run --format json`
/// prints it. SYNTHETIC: the key order and the stamp of the fleet's own
/// logs; the payload is never read.
fn zai_text(at: u64) -> String {
    format!(
        r#"{{"type":"text","timestamp":{},"sessionID":"ses_1","messageID":"msg_1","part":{{"type":"text","text":"done"}}}}"#,
        at * 1000 + 200
    )
}

/// OpenCode's completed-step event, the same shape.
fn zai_step_finish(at: u64) -> String {
    format!(
        r#"{{"type":"step_finish","timestamp":{},"sessionID":"ses_1","messageID":"msg_1","part":{{"type":"step_finish","reason":"stop","tokens":{{"input":12,"output":3}}}}}}"#,
        at * 1000 + 800
    )
}

fn zai_streak_file(workspace: &Path) -> std::path::PathBuf {
    pool_root(workspace).join(ZAI).join(bad_marks::BACKOFF_FILE)
}

/// One Z.ai key's backoff streak, as JSON.
fn zai_streak(workspace: &Path, name: &str) -> serde_json::Value {
    let body = std::fs::read_to_string(zai_streak_file(workspace)).unwrap();
    serde_json::from_str::<serde_json::Value>(&body).unwrap()[name].clone()
}

/// The admissions a Z.ai key's streak records, per scope: the class the
/// admitted request ran on, and when.
fn zai_admissions(workspace: &Path, name: &str) -> Vec<(Option<String>, u64)> {
    zai_streak(workspace, name)["admitted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|admission| {
            (
                admission["class"].as_str().map(str::to_string),
                admission["at_ms"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn zai_refusals(workspace: &Path, name: &str) -> usize {
    zai_streak(workspace, name)["refusals"]
        .as_array()
        .unwrap()
        .len()
}

fn zai_ingest(workspace: &Path, contents: &str, exit_code: i32) -> LaunchFeedback {
    ingest_launch_log(workspace, contents, ANCHOR, Some(exit_code)).unwrap()
}

/// The deadline the exit pass left on `name`'s class.
fn zai_until(feedback: &LaunchFeedback) -> Option<u64> {
    feedback.mark.as_ref().and_then(|mark| mark.resets_at)
}

/// #16600, the launch-log ingest path: a Z.ai rate limit that only an
/// unproxied launch's log reports takes the key's ladder, not the flat 60 s.
/// Two distinct 1302 responses in one launch — byte-identical, as the
/// provider sends them — are two refusals, 30 s then 60 s; the same log read
/// again counts nothing twice and, once the hold has lapsed, brings no hold
/// back; the next distinct refusal is the third. Another key climbs its own
/// ladder.
#[test]
fn an_unproxied_zai_log_climbs_the_ladder_and_counts_each_response_once() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha", "beta"]);
    let refused = zai_log("alpha", &format!("{}\n{}", zai_1302(T0), zai_1302(T0 + 1)));

    clock.set(T0 + 2);
    let feedback = zai_ingest(tmp.path(), &refused, 1);
    assert_eq!(feedback.classification, Classification::RateLimited);
    assert_eq!(zai_until(&feedback), Some(T0 + 61), "{}", feedback.detail);
    assert!(
        feedback
            .detail
            .contains("for 60s (local Z.ai exponential backoff) from the launch log"),
        "{}",
        feedback.detail
    );
    assert_eq!(zai_refusals(tmp.path(), "alpha"), 2);

    // The same log read again after the hold expired: the key stays
    // eligible, and the streak keeps both refusals.
    clock.set(T0 + 62);
    let feedback = zai_ingest(tmp.path(), &refused, 1);
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);
    assert!(feedback.detail.contains("already lapsed"), "{}", feedback.detail);
    assert!(zai_active(tmp.path(), "alpha").is_none());
    assert_eq!(zai_refusals(tmp.path(), "alpha"), 2);

    // The next distinct refusal is the third.
    clock.set(T0 + 70);
    let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(T0 + 70)), 1);
    assert_eq!(zai_until(&feedback), Some(T0 + 190), "{}", feedback.detail);
    // The other key starts at the first step, on its own.
    let feedback = zai_ingest(tmp.path(), &zai_log("beta", &zai_1302(T0 + 70)), 1);
    assert_eq!(zai_until(&feedback), Some(T0 + 100), "{}", feedback.detail);
    assert_eq!(zai_refusals(tmp.path(), "beta"), 1);
}

/// A run the harness completed on the key is the log's report that the
/// provider admits it: the ladder starts again. Guard 3 stands — nothing is
/// marked — and a refused log replayed after that success brings nothing
/// back. The other key's streak is untouched.
#[test]
fn a_completed_run_on_the_key_restarts_its_ladder() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha", "beta"]);
    let refused = zai_log("alpha", &format!("{}\n{}", zai_1302(T0), zai_1302(T0 + 1)));
    clock.set(T0 + 2);
    zai_ingest(tmp.path(), &refused, 1);
    zai_ingest(tmp.path(), &zai_log("beta", &zai_1302(T0 + 1)), 1);

    clock.set(T0 + 101);
    let done = zai_log("alpha", &format!("{}\n{}", zai_text(T0 + 100), zai_step_finish(T0 + 100)));
    assert!(ingest_launch_log(tmp.path(), &done, ANCHOR, Some(0)).is_none());
    assert!(zai_active(tmp.path(), "alpha").is_none());
    // The latest admission is the one recorded, the refusals before it gone.
    assert_eq!(
        zai_admissions(tmp.path(), "alpha"),
        [(Some("glm-5.3-flash".to_string()), (T0 + 100) * 1000 + 800)]
    );
    assert_eq!(zai_streak(tmp.path(), "alpha")["refusals"], serde_json::json!([]));

    // The refused log, read again, is proved over.
    let feedback = zai_ingest(tmp.path(), &refused, 1);
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(zai_active(tmp.path(), "alpha").is_none());

    // Each key's next refusal takes its own streak's next step.
    let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(T0 + 110)), 1);
    assert_eq!(zai_until(&feedback), Some(T0 + 140), "{}", feedback.detail);
    let feedback = zai_ingest(tmp.path(), &zai_log("beta", &zai_1302(T0 + 110)), 1);
    assert_eq!(zai_until(&feedback), Some(T0 + 170), "{}", feedback.detail);
}

/// A completed run after a refusal lets the ladder's own hold go, even one
/// still live: the provider admitted the key after refusing it.
#[test]
fn a_completed_run_after_a_refusal_lets_the_ladders_hold_go() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    let refused = zai_log("alpha", &zai_1302(T0));
    clock.set(T0 + 1);
    assert_eq!(zai_until(&zai_ingest(tmp.path(), &refused, 1)), Some(T0 + 30));

    clock.set(T0 + 5);
    let done = zai_log("alpha", &zai_text(T0 + 4));
    assert!(ingest_launch_log(tmp.path(), &done, ANCHOR, Some(0)).is_none());
    assert!(
        zai_active(tmp.path(), "alpha").is_none(),
        "an admission after the refusal proves the hold over"
    );
    let feedback = zai_ingest(tmp.path(), &refused, 1);
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(
        feedback
            .detail
            .contains("before the provider admitted a request on the key"),
        "{}",
        feedback.detail
    );
    assert!(zai_active(tmp.path(), "alpha").is_none());
}

/// The harness retried past two refusals and the run went on — then died of
/// something else. The log still classifies as rate-limited, but the provider
/// admitted the key after those refusals: nothing is held, and the ladder
/// starts again. An admission *before* the refusals drops whatever streak
/// the key carried in with, so they take the first steps again.
#[test]
fn an_admission_in_the_same_launch_orders_its_refusals() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    let recovered = zai_log(
        "alpha",
        &format!("{}\n{}\n{}", zai_1302(T0), zai_1302(T0 + 1), zai_text(T0 + 3)),
    );
    clock.set(T0 + 4);
    let feedback = zai_ingest(tmp.path(), &recovered, 1);
    assert_eq!(feedback.classification, Classification::RateLimited);
    assert!(!feedback.terminal_rate_limit);
    assert!(feedback.mark.is_none(), "{feedback:?}");
    assert!(feedback.detail.contains("NOT re-marked"), "{}", feedback.detail);
    assert!(zai_active(tmp.path(), "alpha").is_none());

    // Another key comes in with a streak of two, and a log that opens with an
    // admission: the refusals after it are the first and the second again,
    // not the third and the fourth.
    let tmp = zai_workspace(&["alpha"]);
    clock.set(T0 - 98);
    zai_ingest(
        tmp.path(),
        &zai_log("alpha", &format!("{}\n{}", zai_1302(T0 - 100), zai_1302(T0 - 99))),
        1,
    );
    assert_eq!(zai_refusals(tmp.path(), "alpha"), 2);
    clock.set(T0 + 3);
    let feedback = zai_ingest(
        tmp.path(),
        &zai_log(
            "alpha",
            &format!("{}\n{}\n{}", zai_text(T0), zai_1302(T0 + 1), zai_1302(T0 + 2)),
        ),
        1,
    );
    assert_eq!(zai_until(&feedback), Some(T0 + 62), "{}", feedback.detail);
    assert_eq!(zai_refusals(tmp.path(), "alpha"), 2, "only the refusals after the admission");
}

/// A provider deadline outranks the ladder on the log path too: the same
/// 1800-second hold as before, and no streak kept for it.
#[test]
fn an_unproxied_zai_log_with_a_provider_deadline_keeps_its_own_length() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    // SYNTHETIC: the captured 1302 event with a `retry-after` response header added.
    let directed = zai_1302(T0).replace("\"date\":", "\"retry-after\":\"1800\",\"date\":");
    let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &directed), 1);
    let mark = feedback.mark.expect("the provider's horizon is kept");
    assert_eq!(mark.resets_at, Some(T0 + 1800));
    assert!(mark.reason.contains("provider-reported reset"), "{}", mark.reason);
    assert!(
        !zai_streak_file(tmp.path()).exists(),
        "no streak for a refusal the provider directed"
    );
}

/// A rate limit the log reports without an instant — an error event with no
/// `timestamp`, a raw error body — cannot be told from a replay, so it takes
/// the flat default and leaves the ladder alone; one such line keeps the
/// whole log off the ladder.
#[test]
fn an_unstamped_zai_refusal_takes_the_flat_default() {
    use crate::api_keys_pool::classify::CAPTURED_ZAI_RATE_LIMIT_EVENT;

    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    let unstamped = CAPTURED_ZAI_RATE_LIMIT_EVENT.replace("\"timestamp\":1794828816841,", "");
    let body = r#"{"error":{"code":"1302","message":"Rate limit reached for requests"}}"#;
    for (later, output) in [
        unstamped.clone(),
        body.to_string(),
        format!("{unstamped}\n{}", zai_1302(T0 + 61)),
        format!("{body}\nretrying: HTTP 429\n"),
    ]
    .into_iter()
    .enumerate()
    {
        // Each after the last hold ran out: anchored on now, as before.
        let now = T0 + 61 * later as u64;
        clock.set(now);
        let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &output), 1);
        assert_eq!(zai_until(&feedback), Some(now + 60), "{output}");
        assert!(feedback.detail.contains("for 60s (default cooldown)"), "{}", feedback.detail);
        assert!(!zai_streak_file(tmp.path()).exists(), "{output}");
    }
    // A prose retry banner beside a stamped refusal is the same: not the ladder's.
    let now = T0 + 61 * 4;
    clock.set(now);
    let feedback = zai_ingest(
        tmp.path(),
        &zai_log("alpha", &format!("warning: rate limit hit, retrying\n{}", zai_1302(now))),
        1,
    );
    assert_eq!(zai_until(&feedback), Some(now + 60), "{}", feedback.detail);
    assert!(!zai_streak_file(tmp.path()).exists());
}

/// A stronger mark already holding the class — an exhaustion — keeps its
/// deadline and its reason; the log's refusal is counted for the streak and
/// holds nothing shorter over it.
#[test]
fn a_stronger_exhaustion_mark_outlives_a_logs_rate_limit() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    bad_marks::escalate_bad_until_for_class(
        &pool_root(tmp.path()),
        ZAI,
        "alpha",
        "exhausted (classified from the launch log; default cooldown)",
        T0 + 6 * 3600,
        Some("glm-5.3-flash"),
        T0 - 1,
    )
    .unwrap();

    clock.set(T0 + 1);
    let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(T0)), 1);
    let mark = feedback.mark.expect("the exhaustion is the active mark");
    assert_eq!(mark.resets_at, Some(T0 + 6 * 3600));
    assert!(mark.reason.starts_with("exhausted"), "{}", mark.reason);
    assert_eq!(
        zai_active(tmp.path(), "alpha").map(|mark| mark.resets_at),
        Some(Some(T0 + 6 * 3600))
    );
    assert_eq!(zai_refusals(tmp.path(), "alpha"), 1, "counted all the same");
}

/// Both jitter endpoints through the ingest, and the cap on the hold however
/// long the streak: the stored delay never passes 900 seconds.
#[test]
fn a_logs_hold_is_jittered_and_capped() {
    for (percent, first) in [(-20, 24), (20, 36)] {
        let _jitter = bad_marks::backoff::test_jitter::pin(percent);
        let clock = bad_marks::test_clock::pin(T0);
        let tmp = zai_workspace(&["alpha"]);
        let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(T0)), 1);
        assert_eq!(zai_until(&feedback), Some(T0 + first), "{percent}%");

        // Eight more launches, each refused once, each after the last hold.
        let mut at = T0 + 1000;
        for _ in 0..8 {
            clock.set(at);
            let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(at)), 1);
            let until = zai_until(&feedback).unwrap();
            assert!(until - at <= 900, "{percent}%: until - at = {}", until - at);
            at += 1000;
        }
        clock.set(at);
        assert_eq!(
            zai_until(&zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(at)), 1)),
            Some(at + 900),
            "{percent}%: the cap"
        );
        for counted in zai_streak(tmp.path(), "alpha")["refusals"]
            .as_array()
            .unwrap()
        {
            let delay =
                counted["until"].as_u64().unwrap() - counted["at_ms"].as_u64().unwrap() / 1000;
            assert!(delay <= 900, "{percent}%: {counted}");
        }
    }
}

/// A launch the egress proxy covered is the proxy's to observe, whether or
/// not it marked: its log's refusal is the flat default as before, its
/// admissions are not read, and no streak is kept from the log.
#[test]
fn a_proxied_launchs_log_tells_the_ladder_nothing() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    let unmarked = "# LOOM_EGRESS_USAGE launch=x provider=zai-coding-plan account=alpha \
         request_bytes=13 response_bytes=72 bad_marked=false bad_marked_at=0"
        .to_string();

    clock.set(T0 + 2);
    let contents = zai_log("alpha", &format!("{}\n{}\n{unmarked}", zai_text(T0), zai_1302(T0 + 1)));
    let feedback = zai_ingest(tmp.path(), &contents, 1);
    assert_eq!(zai_until(&feedback), Some(T0 + 62), "{}", feedback.detail);
    assert!(feedback.detail.contains("for 60s (default cooldown)"), "{}", feedback.detail);
    assert!(!zai_streak_file(tmp.path()).exists());

    let done = zai_log("alpha", &format!("{}\n{unmarked}", zai_text(T0)));
    assert!(ingest_launch_log(tmp.path(), &done, ANCHOR, Some(0)).is_none());
    assert!(!zai_streak_file(tmp.path()).exists());
}

/// A completed run whose events carry no stamp — an older harness, or a
/// log of prose — reports no admission: nothing is read into the pool.
#[test]
fn a_completed_run_without_stamped_events_writes_nothing() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    for output in [
        r#"{"type":"text","text":"done"}"#,
        r#"{"type":"step_finish","part":{"type":"step_finish","reason":"stop"}}"#,
        "all done",
    ] {
        let done = zai_log("alpha", output);
        assert!(ingest_launch_log(tmp.path(), &done, ANCHOR, Some(0)).is_none());
        assert!(!zai_streak_file(tmp.path()).exists(), "{output}");
        // The same output on a failing exit is not a refusal either.
        assert!(ingest_launch_log(tmp.path(), &done, ANCHOR, Some(1)).is_none(), "{output}");
    }
    // One stamped admission is enough: recorded, and still nothing marked.
    let done = zai_log("alpha", &format!("{}\nall done", zai_text(T0)));
    assert!(ingest_launch_log(tmp.path(), &done, ANCHOR, Some(0)).is_none());
    assert_eq!(
        zai_admissions(tmp.path(), "alpha"),
        [(Some("glm-5.3-flash".to_string()), T0 * 1000 + 200)]
    );
    assert!(bad_marks::read_marks(&pool_root(tmp.path()), ZAI)
        .unwrap()
        .is_empty());
}

/// Pi's stream: a completed assistant message that used tokens is an
/// admission; one that ended in an error used nothing and is not.
#[test]
fn a_completed_pi_run_reports_the_admissions_its_messages_used() {
    let _jitter = bad_marks::backoff::test_jitter::pin(0);
    let clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(T0)), 1);
    assert!(zai_active(tmp.path(), "alpha").is_some());
    let pi = |message: &str| {
        zai_log("alpha", message).replace("\"runtime\":\"opencode\"", "\"runtime\":\"pi\"")
    };
    // SYNTHETIC: pi-coding-agent's AssistantMessage shape, as `pi_usage` documents it.
    let errored = format!(
        r#"{{"type":"message_end","message":{{"role":"assistant","errorMessage":"rate limited","timestamp":{},"usage":{{"input":0,"output":0}}}}}}"#,
        T0 * 1000 + 900
    );
    clock.set(T0 + 1);
    assert!(ingest_launch_log(tmp.path(), &pi(&errored), ANCHOR, Some(0)).is_none());
    assert!(zai_active(tmp.path(), "alpha").is_some(), "nothing was admitted");

    let used = format!(
        r#"{{"type":"message_end","message":{{"role":"assistant","model":"glm-5.3-flash","timestamp":{},"usage":{{"input":10,"output":5,"cacheRead":0,"cacheWrite":0}}}}}}"#,
        (T0 + 4) * 1000
    );
    clock.set(T0 + 5);
    assert!(ingest_launch_log(tmp.path(), &pi(&used), ANCHOR, Some(0)).is_none());
    assert!(zai_active(tmp.path(), "alpha").is_none());
    assert_eq!(
        zai_admissions(tmp.path(), "alpha"),
        [(Some("glm-5.3-flash".to_string()), (T0 + 4) * 1000)]
    );
}

/// A streak file that cannot be read costs the log path the ladder, never
/// the hold.
#[test]
fn an_unreadable_streak_file_costs_an_unproxied_log_the_ladder() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = zai_workspace(&["alpha"]);
    std::fs::write(zai_streak_file(tmp.path()), "{not json").unwrap();
    let feedback = zai_ingest(tmp.path(), &zai_log("alpha", &zai_1302(T0)), 1);
    assert_eq!(zai_until(&feedback), Some(T0 + 60));
    assert!(feedback.detail.contains("for 60s (default cooldown)"), "{}", feedback.detail);
}

/// The control: the same stamped 1302 on any other pool provider is the
/// flat default it always was, and no file is kept for it.
#[test]
fn a_stamped_refusal_on_another_provider_keeps_the_default_cooldown() {
    let _clock = bad_marks::test_clock::pin(T0);
    let tmp = workspace(&["alpha"]);
    let contents = log("pool", Some("alpha"), "glm-5.3-flash", &zai_1302(T0));
    let feedback = ingest_launch_log(tmp.path(), &contents, ANCHOR, Some(1)).unwrap();
    assert_eq!(feedback.mark.and_then(|mark| mark.resets_at), Some(T0 + 60));
    assert!(!pool_root(tmp.path())
        .join(PROVIDER)
        .join(bad_marks::BACKOFF_FILE)
        .exists());
}

/// What the scan lifts out of a launch's output: only the harness's own
/// events, each by its stamp, never a payload and never prose.
#[test]
fn launch_events_reads_only_stamped_provider_events() {
    use crate::api_keys_pool::bad_marks::backoff::Logged;
    let output = [
        // The agent quoting a 429 inside its own text is not a refusal.
        r#"{"type":"text","timestamp":1000200,"part":{"type":"text","text":"HTTP 429 rate limit"}}"#,
        // ...nor inside a tool result.
        r#"{"type":"tool_result","timestamp":1000300,"part":{"type":"tool_result","output":"429"}}"#,
        // A weekly exhaustion is not a transient refusal.
        crate::api_keys_pool::classify::CAPTURED_ZAI_WEEKLY_LIMIT_EVENT,
        // A prose banner is evidence with no instant.
        "warning: rate limit hit, retrying",
        // An error event with no stamp likewise.
        r#"{"type":"error","error":{"data":{"statusCode":429,"message":"Rate limit reached for requests"}}}"#,
        // The proxy's usage line is Loom's telemetry.
        "# LOOM_EGRESS_USAGE launch=x provider=zai-coding-plan account=alpha bad_marked=false bad_marked_at=0 retry-after=1",
        // A stamped refusal.
        &zai_1302(2000),
        "all done",
    ]
    .join("\n");
    // A proxied launch (that usage line) reports nothing at all.
    assert_eq!(launch_events(&output), LoggedEvents::default());
    assert_eq!(
        logged_events(&output),
        LoggedEvents {
            events: vec![
                Logged::Admitted { at_ms: 1000200 },
                Logged::Admitted { at_ms: 1000300 },
                Logged::Refused { at_ms: 2000500 },
            ],
            unstamped: 2,
        }
    );
    // With both unstamped lines gone the log is identifiable: its last
    // refusal is the stamped one.
    let clean: Vec<_> = output
        .lines()
        .filter(|line| !line.contains("warning") && !line.contains(r#""error":{"data""#))
        .collect();
    assert_eq!(logged_events(&clean.join("\n")).identifiable(), Some(2000500));
    assert_eq!(logged_events(&output).identifiable(), None);
    assert_eq!(launch_events("").identifiable(), None);
}
