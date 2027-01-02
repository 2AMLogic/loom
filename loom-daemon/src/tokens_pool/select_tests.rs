//! Unit tests for [`super`] — `tokens_pool::select`.
//!
//! Extracted verbatim from `select.rs` for the same reason as
//! `bad_tokens_tests.rs` — see that file's header. `select.rs` declares it with
//! `#[cfg(test)] #[path = "select_tests.rs"] mod tests;`.

use super::*;
use std::fs;

// `SHARED_TOKENS_DIR_ENV` / `LOOM_TOKEN_SPREAD_TOP_N` are process-global;
// `#[serial]` (serial_test's default unkeyed group) serializes against
// every other unkeyed `#[serial]` test in the crate, including the
// `SHARED_TOKENS_DIR_ENV` mutations in `paths.rs`.
use serial_test::serial;

pub fn make_pool(names: &[&str]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".loom").join("tokens");
    fs::create_dir_all(&dir).unwrap();
    for n in names {
        fs::write(dir.join(format!("{n}.token")), format!("key-{n}")).unwrap();
    }
    tmp
}

pub(super) fn pool_dir(ws: &Path) -> PathBuf {
    ws.join(".loom").join("tokens")
}

#[test]
#[serial]
fn errors_when_dir_missing() {
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let err = select_token(tmp.path(), None).unwrap_err();
    assert!(err.0.contains("does not exist"));
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

#[test]
#[serial]
fn errors_when_no_token_files() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(pool_dir(tmp.path())).unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let err = select_token(tmp.path(), None).unwrap_err();
    assert!(err.0.contains("No .token files"));
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

/// Issue #9135: a populated pool inside a git worktree is refused, and the
/// resulting empty-pool error has to *say so* — otherwise retiring the
/// in-worktree pool looks like the tokens simply vanished.
#[test]
#[serial]
fn in_worktree_pool_is_refused_and_the_error_explains_the_migration() {
    let tmp = make_pool(&["agent-1", "agent-2"]);
    // Turn the fixture workspace into a linked git worktree (the shape
    // `.loom/scripts/worktree.sh` creates).
    fs::write(tmp.path().join(".git"), "gitdir: /elsewhere/.git/worktrees/issue-1\n").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let err = select_token(tmp.path(), None).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
    assert!(err.0.contains("REFUSED TOKEN POOL"), "explains the refusal: {}", err.0);
    assert!(err.0.contains("#9135"), "cites the policy: {}", err.0);
    assert!(
        err.0.contains(&pool_dir(tmp.path()).display().to_string()),
        "names the refused pool: {}",
        err.0
    );
}

/// The same workspace with no `.git` is a plain legacy layout, not a leak
/// vector — selection still works, so the refusal is scoped to the policy it
/// enforces rather than breaking every non-repo pool on the host.
#[test]
#[serial]
fn a_pool_outside_any_worktree_is_still_selectable() {
    let tmp = make_pool(&["agent-1"]);
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let selected = select_token(tmp.path(), None);
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
    assert_eq!(selected.unwrap().name, "agent-1");
}

#[test]
fn single_token_selected_via_random_tier() {
    let tmp = make_pool(&["only"]);
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.name, "only");
    assert_eq!(sel.mode, "random");
    assert_eq!(sel.key, "key-only");
    assert!(!format!("{sel:?}").contains("key-only"), "Debug must not print the key");
    // #5609: no index.json manifest at all -> fail-open, no upstream_id.
    assert_eq!(sel.upstream_id, None);
}

#[test]
fn bad_token_is_skipped_in_random_tier() {
    let tmp = make_pool(&["a", "b"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "exhausted").unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
    }
}

/// #6030: an auth-dead account (`claude-wrapper.sh`'s
/// `"auth-dead: ..."` mark-bad reason for a 401/invalid-bearer-token
/// death) is excluded the same way an exhausted one is — and, unlike
/// exhaustion, it never times back in on the cooldown.
#[test]
fn auth_dead_token_is_skipped_in_random_tier() {
    let tmp = make_pool(&["a", "b"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "auth-dead: 401 Invalid bearer token")
        .unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
    }
}

#[test]
fn allowlist_tier_restricts_selection() {
    let tmp = make_pool(&["a", "b", "c"]);
    fs::write(pool_dir(tmp.path()).join(".allowlist"), "b\n").unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
        assert_eq!(sel.mode, "allowlist");
    }
}

#[test]
fn fresh_ranking_prefers_healthy_status_over_random() {
    let tmp = make_pool(&["a", "b"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|available\nb|exhausted\n").unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..5 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "a");
        assert_eq!(sel.mode, "ranked");
    }
}

#[test]
fn ranking_hard_excludes_exhausted_and_blocked_even_in_fallback() {
    let tmp = make_pool(&["a", "b"]);
    // No healthy entries at all; fallback pass must still exclude
    // exhausted/blocked, leaving nothing ranked -> falls to random/allow.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\nb|blocked\n").unwrap();
    let mut rng = Rng::seeded(1);
    // #5629: the hard exclusion now propagates to tiers 2/3 as well, so
    // there is no eligible account left and selection fails fast instead
    // of handing out an account the ranking already knows is dead.
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("a: hard-excluded by .ranking status"), "{}", err.0);
    assert!(err.0.contains("b: hard-excluded by .ranking status"), "{}", err.0);
}

/// Seed a `.bad_tokens` line for `name` aged `age_secs` seconds — old
/// enough to have expired, so only the *history* remains.
fn seed_expired_entry(ws: &Path, name: &str, reason: &str, age_secs: i64) {
    let marked = (chrono::Utc::now() - chrono::Duration::seconds(age_secs))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let path = pool_dir(ws).join(".bad_tokens");
    let mut text = fs::read_to_string(&path).unwrap_or_default();
    text.push_str(&format!("{marked} {name} {reason}\n"));
    fs::write(path, text).unwrap();
}

/// #7522: a `.ranking` row still saying `blocked` — stale relative to the
/// live `.bad_tokens` state, because no probe has re-run since the
/// account's **session-limit** entry expired (its 5h window rolled over, or
/// it was `tokens unblock`'d) — no longer hard-excludes the account. The
/// fail-safe fallback tier hands it out instead of waiting on a `tokens
/// check --ranking` refresh that may not happen for a while, closing the
/// "an hour of fleet-wide starvation after every 5h boundary" gap the issue
/// reports.
#[test]
fn ranking_blocked_status_is_readmitted_once_the_session_limit_entry_expires() {
    let tmp = make_pool(&["a", "b"]);
    // "a" is exhausted (a real 7d ceiling, unrelated to .bad_tokens) and
    // must stay hard-excluded; "b"'s `.ranking` row still says `blocked`
    // from a stale probe, but the session-limit entry behind it expired 7h
    // ago. Only "b" should be selectable.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\nb|blocked\n").unwrap();
    seed_expired_entry(tmp.path(), "b", "exhausted: hit your session limit", 7 * 3600);
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.name, "b");
}

/// #7536 review (blocker 1), restoring the #5629 coverage: a `blocked`
/// `.ranking` row is **not** always a `.bad_tokens` snapshot — `tokens
/// check` writes it for a probe that returned 401 (`auth_401`) or for a
/// credential shape mismatch (#5608) *without* calling `mark_bad`, so the
/// row's account has no `.bad_tokens` history at all. Readmitting that
/// shape would let the fail-safe retry hand out a permanently dead
/// credential, since a 401 never self-heals. It must stay hard-excluded in
/// every tier — including the fail-safe retry — and must still fail fast
/// with #4643's per-account diagnostic rather than returning a dead token.
#[test]
fn ranking_blocked_row_without_bad_tokens_history_stays_hard_excluded() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|blocked\n").unwrap();
    assert!(!pool_dir(tmp.path()).join(".bad_tokens").exists());
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("a: hard-excluded by .ranking status"), "{}", err.0);
}

/// #7536 review (blocker 1): the same, for the shape where the *latest*
/// history entry is a non-session reason. An expired weekly-ceiling mark is
/// not evidence the 5h window rolled over, so the `blocked` row keeps its
/// hard exclusion until a probe refreshes it.
#[test]
fn ranking_blocked_row_with_non_session_history_stays_hard_excluded() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|blocked\n").unwrap();
    seed_expired_entry(tmp.path(), "a", "exhausted: used 100% of your weekly limit", 30 * 3600);
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("a: hard-excluded by .ranking status"), "{}", err.0);
}

/// #7536 review (blocker 1): a `blocked` row backed by a *live* entry is
/// hard-excluded regardless of reason — the pre-#7522 behavior, unchanged.
#[test]
fn ranking_blocked_row_with_a_live_entry_stays_hard_excluded() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|blocked\n").unwrap();
    // Fresh session-limit mark: still inside its own 5h window.
    seed_expired_entry(tmp.path(), "a", "exhausted: hit your session limit", 60);
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("a: hard-excluded by .ranking status"), "{}", err.0);
}

// ---- fresh-ranking hard exclusions reach tiers 2/3 (issue #5629) ----

/// #5629: a **fresh** `.ranking` marking the sole account `exhausted` must
/// not be handed out by the tier-3 random fallback. Before the fix,
/// `stale_ranking_exclusions` only produced a non-empty exclusion set for a
/// *stale* ranking, so `try_random` ran with an empty exclusion set and
/// happily returned the account the ranking already knew was dead —
/// exactly the `mode=random` spawn observed on 2026-08-07.
#[test]
fn fresh_ranking_exhausted_is_not_handed_out_by_random_tier() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\n").unwrap();
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(
        err.0
            .contains("a: hard-excluded by .ranking status (exhausted)"),
        "{}",
        err.0
    );
    // The fail-safe must NOT readmit a hard-excluded account.
    assert!(err.0.contains("loom-daemon tokens check --ranking"), "{}", err.0);
}

/// #5629: with one exhausted and one eligible account in a fresh ranking,
/// the eligible account is selected — the fix must not turn a partially
/// exhausted pool into a hard failure.
#[test]
fn fresh_ranking_exhausted_skipped_in_favor_of_eligible_account() {
    let tmp = make_pool(&["a", "b"]);
    // `b` has no ranking row at all, so tier 1 has no candidate (`a` is
    // hard-excluded) and selection falls through to the random tier.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\n").unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
        assert_eq!(sel.mode, "random");
    }
}

/// #5629: the same exclusion applies to tier 2 (`.allowlist`) — an
/// allowlisted account marked `exhausted` in a fresh ranking is skipped in
/// favor of another allowlisted account.
#[test]
fn fresh_ranking_exhausted_is_excluded_from_allowlist_tier() {
    let tmp = make_pool(&["a", "b"]);
    fs::write(pool_dir(tmp.path()).join(".allowlist"), "a\nb\n").unwrap();
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\n").unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
        assert_eq!(sel.mode, "allowlist");
    }
}

/// #5629 / #3894 interaction: a *stale* ranking's non-hard statuses stay
/// **advisory** (the fail-safe readmits them rather than emptying the
/// pool), while its hard statuses stay hard.
#[test]
fn stale_ranking_advisory_exclusion_still_fails_safe_alongside_hard_exclusions() {
    let tmp = make_pool(&["a", "b"]);
    let ranking = pool_dir(tmp.path()).join(".ranking");
    // `a` is hard-excluded (exhausted); `b` is only advisory-excluded
    // (rate_limited is non-healthy but not hard). Excluding both would
    // empty the pool -> the fail-safe must readmit `b` only.
    fs::write(&ranking, "a|exhausted\nb|rate_limited\n").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(700);
    let f = fs::File::open(&ranking).unwrap();
    f.set_modified(old).unwrap();

    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
    }
}

#[test]
fn ranking_fallback_pass_admits_rate_limited_when_nothing_healthy() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|rate_limited\n").unwrap();
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.name, "a");
    assert_eq!(sel.mode, "ranked");
}

#[test]
fn stale_ranking_is_ignored_by_tier1_but_excludes_from_lower_tiers() {
    let tmp = make_pool(&["a", "b"]);
    let ranking = pool_dir(tmp.path()).join(".ranking");
    fs::write(&ranking, "a|exhausted\nb|available\n").unwrap();
    // Backdate the ranking file well past the freshness window.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(700);
    let f = fs::File::open(&ranking).unwrap();
    f.set_modified(old).unwrap();

    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        // "a" is advisory-excluded (stale ranking said exhausted); only
        // "b" should ever be picked in the lower tiers.
        assert_eq!(sel.name, "b");
    }
}

#[test]
fn stale_ranking_exclusions_fail_safe_when_pool_would_empty() {
    let tmp = make_pool(&["a"]);
    let ranking = pool_dir(tmp.path()).join(".ranking");
    // `rate_limited` is non-healthy but NOT hard-excluded, so it is only
    // advisory (#3894) — the fail-safe must readmit it.
    fs::write(&ranking, "a|rate_limited\n").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(700);
    let f = fs::File::open(&ranking).unwrap();
    f.set_modified(old).unwrap();

    let mut rng = Rng::seeded(1);
    // Excluding "a" would empty the pool -> fail-safe retry ignoring
    // advisory exclusions must still return "a".
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.name, "a");
}

/// #5629: the fail-safe above must NOT readmit a *hard*-excluded account.
/// `exhausted`/`blocked` are durable, account-scoped refusals — handing
/// one out "because the pool would otherwise be empty" is what burned
/// ~17 minutes per role tick on 2026-08-07.
#[test]
fn stale_ranking_fail_safe_does_not_readmit_hard_excluded_account() {
    let tmp = make_pool(&["a"]);
    let ranking = pool_dir(tmp.path()).join(".ranking");
    fs::write(&ranking, "a|exhausted\n").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(700);
    let f = fs::File::open(&ranking).unwrap();
    f.set_modified(old).unwrap();

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(
        err.0
            .contains("a: hard-excluded by .ranking status (exhausted)"),
        "{}",
        err.0
    );
}

#[test]
fn all_bad_tokens_errors() {
    let tmp = make_pool(&["a", "b"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    super::super::bad_tokens::mark_bad(tmp.path(), "b", "x").unwrap();
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("marked bad"));
}

// ---- shared-pool hint on the all-excluded path (issue #6614) --------
//
// The dir-missing / no-`.token`-files paths have named a possible shared
// pool since #3938; the all-excluded path — the one actually hit when a
// stale repo-local pool shadows a healthy shared one — did not, which is
// how the #6614 incident reported "empty pool" while several healthy
// shared accounts sat one directory away.

/// A healthy shared pool that the repo-local pool shadowed must be named
/// loudly, since [`resolve_tokens_dir`] never consulted it.
#[test]
#[serial]
fn all_excluded_error_names_a_shadowing_shared_pool() {
    let tmp = make_pool(&["a", "b"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    super::super::bad_tokens::mark_bad(tmp.path(), "b", "x").unwrap();

    let shared = tempfile::tempdir().unwrap();
    fs::write(shared.path().join("healthy.token"), "key-healthy").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path());

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    // The pre-existing detail is unchanged …
    assert!(text.contains("marked bad"), "{text}");
    // … and the shadowed healthy pool is now named, with its path.
    assert!(text.contains("SHADOWED POOL"), "{text}");
    assert!(text.contains(&shared.path().display().to_string()), "{text}");
    assert!(text.contains("was NOT consulted"), "{text}");
}

/// When the exhausted pool IS the shared one, say so — that is a genuine
/// exhaustion, not a stale-repo-local-copy artifact, and the operator
/// should not go hunting for a shadowed alternative.
#[test]
#[serial]
fn all_excluded_error_marks_a_genuinely_exhausted_shared_pool() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    // Point the shared-pool env at the very dir that was resolved.
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, pool_dir(tmp.path()));

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(text.contains("this IS the shared machine-level pool"), "{text}");
    assert!(!text.contains("SHADOWED POOL"), "{text}");
}

/// A configured-but-empty shared pool is reported as a non-alternative
/// rather than dangled as a false lead.
#[test]
#[serial]
fn all_excluded_error_reports_an_empty_shared_pool_as_no_alternative() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();

    let shared = tempfile::tempdir().unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path());

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(text.contains("holds no .token files either"), "{text}");
    assert!(!text.contains("SHADOWED POOL"), "{text}");
}

/// With the shared pool disabled outright there is nothing to point at,
/// and the message must not grow a dangling hint.
#[test]
#[serial]
fn all_excluded_error_omits_the_hint_when_shared_pool_is_disabled() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(text.contains("marked bad"), "{text}");
    assert!(!text.contains("shared machine-level pool"), "{text}");
}

// ---- shared-pool usability, not just presence, gates the hint (#6758) ---
//
// `shadowed_shared_pool_hint` used to key entirely off `has_token_files`,
// so a shared pool whose accounts were all bad-marked/`.ranking`-excluded
// still got the "SHADOWED POOL … re-bootstrap" recommendation — misleading,
// since retiring the repo-local pool would not produce a working spawn.

/// Shared pool present with a genuinely usable account -> the existing
/// "shadowed, retire the repo-local copy" framing (unchanged wording).
#[test]
#[serial]
fn all_excluded_error_recommends_retiring_local_when_shared_pool_has_a_usable_account() {
    let tmp = make_pool(&["a", "b"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    super::super::bad_tokens::mark_bad(tmp.path(), "b", "x").unwrap();

    let shared = tempfile::tempdir().unwrap();
    fs::write(shared.path().join("healthy.token"), "key-healthy").unwrap();
    fs::write(shared.path().join("also-healthy.token"), "key-also").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path());

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(text.contains("SHADOWED POOL"), "{text}");
    assert!(text.contains("re-bootstrap or remove"), "{text}");
    // Issue #7527: the hint now names spawnable-account counts for both
    // pools, not just "usable: yes" — the repo-local pool has 2 accounts,
    // both bad-marked (0 usable); the shared pool has 2, both healthy.
    assert!(text.contains("this pool 0/2 usable"), "{text}");
    assert!(text.contains("shared pool 2/2 usable"), "{text}");
}

/// Shared pool present but every account is bad-marked, same as the
/// repo-local pool -> a distinct "no usable accounts anywhere" message
/// that does NOT recommend retiring the repo-local directory, since
/// re-auth is needed either way.
#[test]
#[serial]
fn all_excluded_error_reports_no_usable_accounts_anywhere_when_shared_pool_is_also_dead() {
    let tmp = make_pool(&["a", "b"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    super::super::bad_tokens::mark_bad(tmp.path(), "b", "x").unwrap();

    let shared = tempfile::tempdir().unwrap();
    fs::write(shared.path().join("c.token"), "key-c").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path());
    super::super::bad_tokens::mark_bad(shared.path(), "c", "auth-dead: revoked").unwrap();

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(!text.contains("SHADOWED POOL"), "{text}");
    assert!(text.contains("no usable accounts anywhere"), "{text}");
    assert!(text.contains(&shared.path().display().to_string()), "{text}");
    // Issue #7527: counts are named even in the "both dead" case — 0/2
    // repo-local, 0/1 shared.
    assert!(text.contains("this pool 0/2 usable"), "{text}");
    assert!(text.contains("shared pool 0/1 usable"), "{text}");
}

/// A shared pool with token files but every account hard-excluded by its
/// own `.ranking` (rather than bad-marked) is equally "not a real
/// alternative" — the usability check must consult `.ranking`, not only
/// `.bad_tokens`.
#[test]
#[serial]
fn all_excluded_error_reports_no_usable_accounts_when_shared_pool_ranking_hard_excludes_all() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();

    let shared = tempfile::tempdir().unwrap();
    fs::write(shared.path().join("c.token"), "key-c").unwrap();
    fs::write(shared.path().join(".ranking"), "c|exhausted\n").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path());

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(!text.contains("SHADOWED POOL"), "{text}");
    assert!(text.contains("no usable accounts anywhere"), "{text}");
}

/// Shared pool absent (disabled via empty env override) -> unchanged
/// "not an alternative" framing; no usability computation is even
/// attempted since [`shared_tokens_dir`] short-circuits to `None`.
#[test]
#[serial]
fn all_excluded_error_shared_pool_absent_is_unaffected_by_usability_check() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "x").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    let text = err.0;
    assert!(!text.contains("SHADOWED POOL"), "{text}");
    assert!(!text.contains("no usable accounts anywhere"), "{text}");
    assert!(!text.contains("shared machine-level pool"), "{text}");
}

// ---- empty-pool error detail (issue #4643) ------------------------

#[test]
fn format_secs_renders_compact_durations() {
    assert_eq!(format_secs(5 * 3600 + 48 * 60), "5h48m");
    assert_eq!(format_secs(48 * 60 + 12), "48m12s");
    assert_eq!(format_secs(12), "12s");
    assert_eq!(format_secs(-5), "0s");
}

/// #4643: the empty-pool error names every excluded account, its exclusion
/// cause, the reason class (auth = permanent vs exhaustion = TTL), the
/// entry's own timestamp, the cooldown remaining, and the deciding binary.
#[test]
fn empty_pool_error_enumerates_per_token_exclusion_detail() {
    let tmp = make_pool(&["exh", "auth"]);
    // Deliberately a few seconds shy of the 1h mark rather than exactly
    // `3600` — at exactly 3600s the remaining cooldown
    // (`SESSION_WINDOW_SECS` - elapsed) lands exactly on the 4h boundary,
    // so any wall-clock drift between computing `ts` here and
    // `select_token` re-deriving "now" below can push the rendered
    // duration to "3h59m" and flake the `contains("clears in 4h")`
    // assertion below (#7792).
    let ts = (chrono::Utc::now() - chrono::Duration::seconds(3600 - 5))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    fs::write(
        pool_dir(tmp.path()).join(".bad_tokens"),
        format!(
            "{ts} exh exhausted: hit your session limit\n\
             {ts} auth 401 unauthorized\n"
        ),
    )
    .unwrap();

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    let text = err.0;

    // Per-token lines, with class + permanence + timestamp + reason.
    assert!(text.contains("exh: bad-marked [exhaustion, TTL]"), "{text}");
    assert!(text.contains("auth: bad-marked [auth, permanent]"), "{text}");
    assert!(text.contains(&ts), "{text}");
    assert!(text.contains("exhausted: hit your session limit"), "{text}");
    assert!(text.contains("401 unauthorized"), "{text}");
    // Cooldown remaining for the TTL entry (~5h of the 6h default left),
    // and the operator action for the permanent one.
    assert!(text.contains("clears in 4h") || text.contains("clears in 5h"), "{text}");
    assert!(text.contains("needs `loom-daemon tokens unblock auth`"), "{text}");
    // Deciding binary + the cooldown knob.
    assert!(text.contains("deciding binary: loom-daemon "), "{text}");
    assert!(text.contains(crate::self_update::BUILT_COMMIT), "{text}");
    assert!(text.contains(EXHAUSTION_COOLDOWN_ENV), "{text}");
}

/// #4643: a token whose file is present but empty is reported as such,
/// not lumped in with the bad-marked ones.
#[test]
#[serial]
fn empty_pool_error_distinguishes_empty_token_files() {
    let tmp = make_pool(&["blank"]);
    fs::write(pool_dir(tmp.path()).join("blank.token"), "   \n").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
    assert!(err.0.contains("blank: empty .token file"), "{}", err.0);
}

/// #4643: a malformed `.bad_tokens` timestamp shows up as fail-closed
/// permanent in the detail rather than as a TTL entry with a bogus clock.
#[test]
fn empty_pool_error_shows_malformed_entry_as_permanent() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".bad_tokens"), "garbage a exhausted\n").unwrap();
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(
        err.0
            .contains("a: bad-marked [malformed-timestamp, permanent (fail-closed)]"),
        "{}",
        err.0
    );
}

#[test]
fn deciding_binary_identity_names_version_and_commit() {
    let id = deciding_binary_identity();
    assert!(id.starts_with("loom-daemon "), "{id}");
    assert!(id.contains(env!("CARGO_PKG_VERSION")), "{id}");
    assert!(id.contains(crate::self_update::BUILT_COMMIT), "{id}");
}

#[test]
#[serial]
fn spread_top_n_env_caps_ranked_window() {
    let tmp = make_pool(&["a", "b", "c"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|available\nb|available\nc|available\n")
        .unwrap();
    std::env::set_var("LOOM_TOKEN_SPREAD_TOP_N", "1");
    // Pre-seed rotation cursor so the outcome is deterministic.
    fs::write(pool_dir(tmp.path()).join(".rotation_cursor"), "0").unwrap();
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    std::env::remove_var("LOOM_TOKEN_SPREAD_TOP_N");
    // N=1 == greedy first-eligible: always "a".
    assert_eq!(sel.name, "a");
}

// ---- config_resolver migration (#4241) — tier precedence ---------

fn write_legacy_config(root: &Path, contents: &str) {
    let dir = root.join(".loom");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.json"), contents).unwrap();
}

fn write_project_config(root: &Path, contents: &str) {
    let full = root.join(crate::config_resolver::PROJECT_CONFIG_REL);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, contents).unwrap();
}

#[test]
#[serial(loom_config_env)]
fn read_config_spread_top_n_legacy_tier_only() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let tmp = tempfile::tempdir().unwrap();
    write_legacy_config(tmp.path(), r#"{"tokens": {"spreadTopN": 3}}"#);
    let n = read_config_spread_top_n(tmp.path());
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    assert_eq!(n, Some(3));
}

#[test]
#[serial(loom_config_env)]
fn read_config_spread_top_n_project_tier_only_is_honored() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let tmp = tempfile::tempdir().unwrap();
    write_project_config(tmp.path(), r#"{"tokens": {"spreadTopN": 5}}"#);
    let n = read_config_spread_top_n(tmp.path());
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    assert_eq!(n, Some(5));
}

#[test]
#[serial(loom_config_env)]
fn read_config_spread_top_n_project_tier_overrides_legacy() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let tmp = tempfile::tempdir().unwrap();
    write_legacy_config(tmp.path(), r#"{"tokens": {"spreadTopN": 2}}"#);
    write_project_config(tmp.path(), r#"{"tokens": {"spreadTopN": 7}}"#);
    let n = read_config_spread_top_n(tmp.path());
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    assert_eq!(n, Some(7));
}

#[test]
#[serial(loom_config_env)]
fn read_config_spread_top_n_missing_everywhere_is_none() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    let tmp = tempfile::tempdir().unwrap();
    let n = read_config_spread_top_n(tmp.path());
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);
    assert_eq!(n, None);
}

#[test]
fn read_token_file_strips_whitespace() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join("a.token"), "  sk-ant\noat01\t-xyz  \n").unwrap();
    let key = read_token_file(&pool_dir(tmp.path()).join("a.token")).unwrap();
    assert_eq!(key, "sk-antoat01-xyz");
}

// ---- 5h load gate (issue #4195) ----------------------------------

#[test]
fn read_ranking_parses_optional_util_field() {
    let tmp = tempfile::tempdir().unwrap();
    let ranking = tmp.path().join(".ranking");
    // 3-field, legacy 2-field, and a malformed util (-> None, "unknown").
    fs::write(&ranking, "a|available|0.70\nb|available\nc|available|bad\n").unwrap();
    let rows = read_ranking(&ranking);
    assert_eq!(rows[0], ("a".to_string(), "available".to_string(), Some(0.70)));
    assert_eq!(rows[1], ("b".to_string(), "available".to_string(), None));
    assert_eq!(rows[2], ("c".to_string(), "available".to_string(), None));
}

// ---- limit-reset field (issue #4874) -----------------------------

#[test]
fn parse_ranking_line_reads_optional_limit_reset_field() {
    // A 4-field row surfaces the reset verbatim; the 2- and 3-field legacy
    // layouts still parse with `limit_reset = None` (backward compatible).
    let full = parse_ranking_line("a|exhausted|0.00|2026-08-02T03:00:00Z").unwrap();
    assert_eq!(full.name, "a");
    assert_eq!(full.status, "exhausted");
    assert_eq!(full.util_5h, Some(0.00));
    assert_eq!(full.limit_reset.as_deref(), Some("2026-08-02T03:00:00Z"));

    assert_eq!(parse_ranking_line("b|available|0.70").unwrap().limit_reset, None);
    assert_eq!(parse_ranking_line("c|available").unwrap().limit_reset, None);
}

#[test]
fn parse_ranking_line_reset_without_util_does_not_fabricate_zero() {
    // `name|status||reset` — the reset-known/util-unknown layout. The empty
    // third field must parse back to `None`, never to `0.0`, or a fully
    // idle account would look like a measured-zero-load one.
    let row = parse_ranking_line("a|exhausted||2026-08-04T11:00:00Z").unwrap();
    assert_eq!(row.status, "exhausted");
    assert_eq!(row.util_5h, None);
    assert_eq!(row.limit_reset.as_deref(), Some("2026-08-04T11:00:00Z"));
}

#[test]
fn parse_ranking_line_4th_field_does_not_swallow_the_util() {
    // Regression guard for the `splitn(3, ..)` hazard the curator flagged:
    // with a 3-way split the 4th segment is swallowed into the utilization
    // field, so `0.00|2026-...` fails to parse as a float and the
    // utilization silently becomes `None`.
    let row = parse_ranking_line("a|exhausted|0.42|2026-08-02T03:00:00Z").unwrap();
    assert_eq!(row.util_5h, Some(0.42), "the 4th field must not swallow the util");
}

#[test]
fn parse_ranking_line_reset_is_comment_stripped_and_trimmed() {
    // `#` comments are stripped before splitting, and surrounding
    // whitespace is trimmed off the reset like every other field.
    let row = parse_ranking_line("a|exhausted|0.00| 2026-08-02T03:00:00Z  # probed").unwrap();
    assert_eq!(row.limit_reset.as_deref(), Some("2026-08-02T03:00:00Z"));
    // An empty 4th field is "unknown", not an empty string.
    assert_eq!(parse_ranking_line("a|exhausted|0.00|").unwrap().limit_reset, None);
}

/// #8058 Phase 3 (#8242) considered appending per-model-class utilization
/// columns to `.ranking`, conditional on Anthropic's usage endpoint actually
/// emitting a per-class header. A live capture on 2026-09-19 established it
/// does not (see `defaults/docs/token-pool.md` → "Per-class observability"),
/// so **no columns were added** and the four-field
/// `name|status|5h_util|limit_reset` shape is the format of record.
///
/// This test pins the compatibility reasoning behind that call, so a future
/// attempt (#8297, the claude-monitor ingest path) cannot quietly append a
/// fifth column without meeting it: `splitn(4, '|')` does not stop at the
/// fourth separator, so a fifth field is **swallowed into `limit_reset`**
/// rather than ignored. That corrupts the reset instant for every reader that
/// has not been upgraded — it is a breaking change, not an additive one, and
/// any real per-class column has to be versioned or side-carred instead.
#[test]
fn parse_ranking_line_has_no_room_for_a_fifth_per_class_column() {
    // Today's format, all four fields — the shape every writer emits.
    let row = parse_ranking_line("a|available|0.42|2026-09-20T03:00:00Z").unwrap();
    assert_eq!(row.name, "a");
    assert_eq!(row.status, "available");
    assert_eq!(row.util_5h, Some(0.42));
    assert_eq!(row.limit_reset.as_deref(), Some("2026-09-20T03:00:00Z"));

    // Every shorter legacy row still parses, unchanged — the backward
    // compatibility AC1's negative-finding path requires.
    for line in ["a|available", "a|available|0.42"] {
        let legacy = parse_ranking_line(line).unwrap();
        assert_eq!(legacy.name, "a");
        assert_eq!(legacy.status, "available");
        assert_eq!(legacy.limit_reset, None, "{line} must not fabricate a reset");
    }

    // The hazard itself: a hypothetical trailing `|opus=0.91` is NOT dropped.
    // It lands inside `limit_reset`, which then fails `parse_reset`'s shape
    // check and reads as "unknown" — so the account silently loses its reset
    // instant. This is exactly why the column was not added.
    let with_fifth = parse_ranking_line("a|available|0.42|2026-09-20T03:00:00Z|opus=0.91").unwrap();
    assert_eq!(with_fifth.util_5h, Some(0.42), "the util field survives");
    assert_ne!(
        with_fifth.limit_reset.as_deref(),
        Some("2026-09-20T03:00:00Z"),
        "a 5th column is swallowed into limit_reset, corrupting it -- \
         any per-class column must be versioned or side-carred (#8297)"
    );
}

#[test]
fn read_ranking_ignores_the_reset_field_for_selection() {
    // Selection consumes the projected triple: a 4-field row must behave
    // exactly like the same row without a reset, so adding the field
    // cannot perturb which account gets picked.
    let tmp = tempfile::tempdir().unwrap();
    let ranking = tmp.path().join(".ranking");
    fs::write(&ranking, "a|available|0.70|2026-08-02T03:00:00Z\nb|available|0.70\n").unwrap();
    let rows = read_ranking(&ranking);
    assert_eq!(rows[0], ("a".to_string(), "available".to_string(), Some(0.70)));
    assert_eq!(rows[1], ("b".to_string(), "available".to_string(), Some(0.70)));
}

#[test]
#[serial]
fn resolve_load_gate_env_and_default() {
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
    assert_eq!(resolve_load_gate(), DEFAULT_5H_LOAD_GATE);
    std::env::set_var("LOOM_TOKEN_5H_LOAD_GATE", "0.5");
    assert_eq!(resolve_load_gate(), 0.5);
    // Unparseable -> default.
    std::env::set_var("LOOM_TOKEN_5H_LOAD_GATE", "garbage");
    assert_eq!(resolve_load_gate(), DEFAULT_5H_LOAD_GATE);
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
}

#[test]
#[serial]
fn load_gate_excludes_loaded_account_in_preferred_pass() {
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
    std::env::remove_var("LOOM_TOKEN_SPREAD_TOP_N");
    let tmp = make_pool(&["a", "b"]);
    // `a` healthy but 90% 5h-loaded (>= 0.70 default gate); `b` light.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|available|0.90\nb|available|0.10\n")
        .unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b");
        assert_eq!(sel.mode, "ranked");
    }
}

#[test]
#[serial]
fn load_gate_readmits_in_fallback_when_all_loaded() {
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
    std::env::remove_var("LOOM_TOKEN_SPREAD_TOP_N");
    let tmp = make_pool(&["a", "b"]);
    // Both over the gate -> fallback pass drops the gate; pool never
    // hard-fails on load alone.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|available|0.95\nb|available|0.90\n")
        .unwrap();
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert!(sel.name == "a" || sel.name == "b");
    assert_eq!(sel.mode, "ranked");
}

#[test]
#[serial]
fn load_gate_unknown_util_is_never_gated() {
    let _identity = super::super::repo_affinity::clear_overrides();
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
    std::env::remove_var("LOOM_TOKEN_SPREAD_TOP_N");
    let tmp = make_pool(&["a", "b", "c"]);
    // a: legacy 2-field (unknown); b: malformed util (unknown); c: loaded.
    fs::write(
        pool_dir(tmp.path()).join(".ranking"),
        "a|available\nb|available|not-a-number\nc|available|0.99\n",
    )
    .unwrap();
    let mut chosen = HashSet::new();
    for _ in 0..10 {
        let mut rng = Rng::seeded(1);
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.mode, "ranked");
        chosen.insert(sel.name);
    }
    // a and b (unknown) rotate; c (0.99 loaded) is excluded.
    assert!(chosen.contains("a") && chosen.contains("b"));
    assert!(!chosen.contains("c"));
}

#[test]
#[serial]
fn load_gate_env_override_lowers_threshold() {
    std::env::remove_var("LOOM_TOKEN_SPREAD_TOP_N");
    let tmp = make_pool(&["a", "b"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|available|0.50\nb|available|0.10\n")
        .unwrap();
    std::env::set_var("LOOM_TOKEN_5H_LOAD_GATE", "0.40");
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "b"); // `a` now over the lowered gate.
    }
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
}

#[test]
#[serial]
fn load_gate_backward_compatible_2field_ranking() {
    std::env::remove_var("LOOM_TOKEN_5H_LOAD_GATE");
    std::env::remove_var("LOOM_TOKEN_SPREAD_TOP_N");
    let tmp = make_pool(&["a", "b"]);
    // Pure legacy 2-field file still parses + selects unchanged.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\nb|available\n").unwrap();
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.name, "b");
    assert_eq!(sel.mode, "ranked");
}

// ---- provider filtering + upstream_id (issue #5609, design D8/D9) ----

fn write_index_json(pool: &Path, body: &str) {
    fs::write(pool.join("index.json"), body).unwrap();
}

/// A pool containing a non-claude manifest row is never selected from by
/// the Claude selector (random tier) — the row is skipped regardless of
/// its `.token` file being present on disk (defense-in-depth, D4/D8) —
/// and the eligible Claude row's `upstream_id` is carried through.
#[test]
fn non_claude_manifest_row_is_never_selected_random_tier() {
    let tmp = make_pool(&["good", "sneaky"]);
    write_index_json(
        &pool_dir(tmp.path()),
        r#"{"version":3,"accounts":[
            {"name":"sneaky","provider":"codex","upstream_id":"monitor:99","email":"s@x.com","file":"sneaky.token","source":"monitor-db","materialized":true},
            {"name":"good","provider":"claude","upstream_id":"monitor:1","email":"g@x.com","file":"good.token","source":"monitor-db","materialized":true}
        ]}"#,
    );
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "good");
        assert_eq!(sel.mode, "random");
        assert_eq!(sel.upstream_id.as_deref(), Some("monitor:1"));
    }
}

/// Same exclusion applies to the ranked tier — a `.ranking` row marking a
/// non-claude account `available` must not be selected.
#[test]
fn non_claude_manifest_row_is_never_selected_ranked_tier() {
    let tmp = make_pool(&["good", "sneaky"]);
    write_index_json(
        &pool_dir(tmp.path()),
        r#"{"version":3,"accounts":[
            {"name":"sneaky","provider":"codex","upstream_id":"monitor:99","email":"s@x.com","file":"sneaky.token","source":"monitor-db","materialized":true},
            {"name":"good","provider":"claude","upstream_id":"monitor:1","email":"g@x.com","file":"good.token","source":"monitor-db","materialized":true}
        ]}"#,
    );
    fs::write(pool_dir(tmp.path()).join(".ranking"), "sneaky|available\ngood|available\n").unwrap();
    let mut rng = Rng::seeded(1);
    for _ in 0..10 {
        let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
        assert_eq!(sel.name, "good");
        assert_eq!(sel.mode, "ranked");
    }
}

/// A pool whose only account is a non-claude manifest row fails closed
/// (not silently, and never falls back to picking it): the empty-pool
/// error names the provider mismatch.
#[test]
fn non_claude_only_pool_errors_with_provider_detail() {
    let tmp = make_pool(&["sneaky"]);
    write_index_json(
        &pool_dir(tmp.path()),
        r#"{"version":3,"accounts":[
            {"name":"sneaky","provider":"codex","upstream_id":"monitor:99","email":"s@x.com","file":"sneaky.token","source":"monitor-db","materialized":true}
        ]}"#,
    );
    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("sneaky: hard-excluded"), "{}", err.0);
    assert!(err.0.contains("codex"), "{}", err.0);
}

/// A pool with no `index.json` at all still selects normally — the
/// fail-open path (D6/D8): absence of a manifest row is never treated as
/// "not claude".
#[test]
fn no_manifest_file_is_fail_open() {
    let tmp = make_pool(&["only"]);
    assert!(!pool_dir(tmp.path()).join("index.json").is_file());
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.name, "only");
    assert_eq!(sel.upstream_id, None);
}

/// A manifest row present for the selected name but with no
/// `upstream_id` field (e.g. a hand-edited or older row) yields `None`,
/// never a fabricated identity.
#[test]
fn manifest_row_without_upstream_id_yields_none() {
    let tmp = make_pool(&["only"]);
    write_index_json(
        &pool_dir(tmp.path()),
        r#"{"version":3,"accounts":[
            {"name":"only","provider":"claude","email":"o@x.com","file":"only.token","source":"env","materialized":true}
        ]}"#,
    );
    let mut rng = Rng::seeded(1);
    let sel = select_token(tmp.path(), Some(&mut rng)).unwrap();
    assert_eq!(sel.upstream_id, None);
}

// =========================================================================
// spawnable_pool_state / pool_clear_estimate (issue #7607)
// =========================================================================

#[test]
#[serial]
fn spawnable_pool_state_reports_usable_when_healthy() {
    let tmp = make_pool(&["a", "b"]);
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let state = spawnable_pool_state(tmp.path());
    assert_eq!(state.dir, pool_dir(tmp.path()));
    assert_eq!(state.total, 2);
    assert_eq!(state.usable, 2);
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

#[test]
#[serial]
fn spawnable_pool_state_reports_zero_usable_when_every_account_bad_marked() {
    let tmp = make_pool(&["a", "b"]);
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    fs::write(
        pool_dir(tmp.path()).join(".bad_tokens"),
        format!(
            "{} a auth failure\n{} b auth failure\n",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
        ),
    )
    .unwrap();
    let state = spawnable_pool_state(tmp.path());
    assert_eq!(state.total, 2);
    assert_eq!(state.usable, 0, "both accounts are auth-bad-marked");
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

#[test]
#[serial]
fn spawnable_pool_state_reports_zero_usable_when_ranking_hard_excludes_everything() {
    let tmp = make_pool(&["a", "b"]);
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\nb|blocked\n").unwrap();
    let state = spawnable_pool_state(tmp.path());
    assert_eq!(state.total, 2);
    assert_eq!(state.usable, 0);
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

#[test]
#[serial]
fn spawnable_pool_state_falls_back_to_shared_pool() {
    let repo = tempfile::tempdir().unwrap();
    let shared = tempfile::tempdir().unwrap();
    fs::write(shared.path().join("s.token"), "key-s").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path().to_str().unwrap());
    let state = spawnable_pool_state(repo.path());
    assert_eq!(state.dir, shared.path());
    assert_eq!(state.total, 1);
    assert_eq!(state.usable, 1);
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

#[test]
fn pool_clear_estimate_defaults_to_the_cap_when_nothing_is_computable() {
    let tmp = make_pool(&["a"]);
    // Hard-excluded by `.ranking` with no `limit_reset` field, and no
    // `.bad_tokens` entry at all -> no computable clear time anywhere.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted\n").unwrap();
    let now = chrono::Utc::now();
    let estimate = pool_clear_estimate(&pool_dir(tmp.path()));
    let delta = (estimate - now).num_seconds();
    assert!(
        (POOL_CLEAR_ESTIMATE_CAP_SECS - 5..=POOL_CLEAR_ESTIMATE_CAP_SECS).contains(&delta),
        "expected an estimate near the {POOL_CLEAR_ESTIMATE_CAP_SECS}s cap, got {delta}s"
    );
}

#[test]
fn pool_clear_estimate_uses_the_earliest_bad_tokens_cooldown() {
    let tmp = make_pool(&["a"]);
    // A fresh exhaustion entry: cooldown_remaining_secs is close to the
    // full `exhaustion_cooldown_secs()` window (6h by default) — well
    // short of the fresh timestamp meaning "just marked, nearly the full
    // cooldown remains" and well past the 900s cap, so the estimate must
    // be clamped to the cap rather than reporting hours out.
    fs::write(
        pool_dir(tmp.path()).join(".bad_tokens"),
        format!("{} a rate_limited\n", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ")),
    )
    .unwrap();
    let now = chrono::Utc::now();
    let estimate = pool_clear_estimate(&pool_dir(tmp.path()));
    let delta = (estimate - now).num_seconds();
    assert!(
        (POOL_CLEAR_ESTIMATE_CAP_SECS - 5..=POOL_CLEAR_ESTIMATE_CAP_SECS).contains(&delta),
        "expected the estimate clamped to the {POOL_CLEAR_ESTIMATE_CAP_SECS}s cap, got {delta}s"
    );
}

#[test]
fn pool_clear_estimate_never_reports_a_time_before_now() {
    let tmp = make_pool(&["a"]);
    // A malformed-timestamp `.ranking` reset in the distant past must
    // still clamp forward to `now`, never report a negative delta.
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|exhausted||2020-01-01T00:00:00Z\n")
        .unwrap();
    let now = chrono::Utc::now();
    let estimate = pool_clear_estimate(&pool_dir(tmp.path()));
    assert!(estimate >= now, "estimate {estimate} must never be before now {now}");
}

// =======================================================================
// #8058 — per-model-class selection
// =======================================================================
//
// Each tier gets its own pair of assertions, because each has its own
// `.bad_tokens` skip site and a fix applied to only some of them would
// silently leave the starvation in place on the other paths.

/// Tier 1 (`.ranking`): an account marked bad for `opus` is still ranked
/// for `sonnet` work, and still skipped for `opus` work.
#[test]
#[serial]
fn ranked_tier_skips_only_the_marked_class() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".ranking"), "a|available\n").unwrap();
    super::super::bad_tokens::mark_bad_for_model(
        tmp.path(),
        "a",
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();

    let mut rng = Rng::seeded(1);
    let sel = select_token_for_class(tmp.path(), Some(&mut rng), Some("sonnet")).unwrap();
    assert_eq!(sel.name, "a");
    assert_eq!(sel.mode, "ranked");

    let mut rng = Rng::seeded(1);
    let err = select_token_for_class(tmp.path(), Some(&mut rng), Some("opus")).unwrap_err();
    assert!(err.0.contains("marked bad"), "{}", err.0);
    assert!(err.0.contains("model class: opus"), "{}", err.0);
}

/// Tier 2 (`.allowlist`).
#[test]
#[serial]
fn allowlist_tier_skips_only_the_marked_class() {
    let tmp = make_pool(&["a"]);
    fs::write(pool_dir(tmp.path()).join(".allowlist"), "a\n").unwrap();
    super::super::bad_tokens::mark_bad_for_model(
        tmp.path(),
        "a",
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();

    let mut rng = Rng::seeded(1);
    let sel = select_token_for_class(tmp.path(), Some(&mut rng), Some("sonnet")).unwrap();
    assert_eq!(sel.name, "a");
    assert_eq!(sel.mode, "allowlist");

    let mut rng = Rng::seeded(1);
    assert!(select_token_for_class(tmp.path(), Some(&mut rng), Some("opus")).is_err());
}

/// Tier 3 (`mode=random`, no `.ranking` and no `.allowlist`).
#[test]
#[serial]
fn random_tier_skips_only_the_marked_class() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad_for_model(
        tmp.path(),
        "a",
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();

    let mut rng = Rng::seeded(1);
    let sel = select_token_for_class(tmp.path(), Some(&mut rng), Some("sonnet")).unwrap();
    assert_eq!(sel.name, "a");
    assert_eq!(sel.mode, "random");

    let mut rng = Rng::seeded(1);
    assert!(select_token_for_class(tmp.path(), Some(&mut rng), Some("opus")).is_err());
}

/// The regression guard: `None` (and therefore plain `select_token`)
/// behaves exactly as before #8058 — a class-scoped mark still blocks the
/// account-wide question, so no existing caller is silently narrowed.
#[test]
#[serial]
fn class_less_selection_is_unchanged_by_a_class_scoped_mark() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad_for_model(
        tmp.path(),
        "a",
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();

    let mut rng = Rng::seeded(1);
    let err = select_token(tmp.path(), Some(&mut rng)).unwrap_err();
    assert!(err.0.contains("marked bad"), "{}", err.0);
    assert!(!err.0.contains("model class:"), "{}", err.0);

    let mut rng = Rng::seeded(1);
    assert!(select_token_for_class(tmp.path(), Some(&mut rng), None).is_err());
}

/// A class-LESS mark keeps blocking every class — the widening direction
/// must never be narrowed by the new flag.
#[test]
#[serial]
fn class_less_mark_still_blocks_every_class() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad(tmp.path(), "a", "exhausted: hit your weekly limit")
        .unwrap();
    for class in ["opus", "sonnet", "haiku", "fable"] {
        let mut rng = Rng::seeded(1);
        assert!(
            select_token_for_class(tmp.path(), Some(&mut rng), Some(class)).is_err(),
            "class-less mark must still block {class}"
        );
    }
}

/// `select_token_for_model` is the entry point `tokens select --model` uses:
/// it takes a RAW model and classifies it here, so the CLI, the wrapper and the
/// spawner all share one definition of "which class is this".
#[test]
#[serial]
fn select_token_for_model_classifies_a_pinned_id() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad_for_model(
        tmp.path(),
        "a",
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();

    let mut rng = Rng::seeded(1);
    let sel =
        select_token_for_model(tmp.path(), Some(&mut rng), Some("claude-sonnet-4-6")).unwrap();
    assert_eq!(sel.name, "a");

    let mut rng = Rng::seeded(1);
    assert!(select_token_for_model(tmp.path(), Some(&mut rng), Some("claude-opus-5")).is_err());
}

/// An unrecognized model must NOT fail selection closed — it degrades to
/// account-wide behaviour. A spawn is never allowed to die because the pool
/// did not recognize a model name.
#[test]
#[serial]
fn an_unrecognized_model_degrades_to_account_wide_selection() {
    let tmp = make_pool(&["a"]);
    super::super::bad_tokens::mark_bad_for_model(
        tmp.path(),
        "a",
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();

    // Account-wide: the opus-scoped entry blocks, exactly as `select_token`.
    let mut rng = Rng::seeded(1);
    assert!(select_token_for_model(tmp.path(), Some(&mut rng), Some("gpt-5")).is_err());

    // And an unrecognized model against a CLEAN pool still selects.
    let clean = make_pool(&["b"]);
    let mut rng = Rng::seeded(1);
    let sel = select_token_for_model(clean.path(), Some(&mut rng), Some("gpt-5")).unwrap();
    assert_eq!(sel.name, "b");
}

/// An empty pool fails identically with or without a class — the flag
/// never changes the empty-pool contract.
#[test]
#[serial]
fn empty_pool_errors_identically_with_a_class() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(pool_dir(tmp.path())).unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, "");
    let err = select_token_for_class(tmp.path(), None, Some("sonnet")).unwrap_err();
    assert!(err.0.contains("No .token files"), "{}", err.0);
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
}

// =======================================================================
// #18122 — rotating active window and repo-sticky selection
// =======================================================================

fn make_git_workspace(slug: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    super::super::repo_affinity::init_with_origin(ws.path(), slug);
    ws
}

fn make_shared_pool(names: &[&str]) -> tempfile::TempDir {
    let shared = tempfile::tempdir().unwrap();
    for n in names {
        fs::write(shared.path().join(format!("{n}.token")), format!("key-{n}")).unwrap();
    }
    shared
}

#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn a_registered_claude_seat_rotates_all_tiers_and_preserves_resume_pins() {
    use crate::env_test_support::EnvGuard;

    let ws = make_git_workspace("a/c");
    let pool = make_shared_pool(&["alpha", "beta", "gamma"]);
    let seats = tempfile::tempdir().unwrap();
    let _identity = super::super::repo_affinity::clear_overrides();
    let _env = EnvGuard::clear(&[
        ACTIVE_WINDOW_SIZE_ENV,
        ACTIVE_WINDOW_ROTATE_SECS_ENV,
        "LOOM_TOKEN_SPREAD_TOP_N",
    ])
    .and_set(super::super::paths::SHARED_TOKENS_DIR_ENV, Some(pool.path().as_os_str()))
    .and_set(claude_seat::SEAT_ROOT_ENV, Some(seats.path().as_os_str()));
    let dir = pool.path();
    let cursor = dir.join(".rotation_cursor");
    let seat = seats.path().join("gamma");
    fs::create_dir(&seat).unwrap();
    fs::write(dir.join(".ranking"), "beta|available\nalpha|available\ngamma|exhausted\n").unwrap();
    fs::write(&cursor, "0").unwrap();
    let draw = || select_token_for_class_at(ws.path(), None, None, 0).unwrap();
    // An empty seat directory alone must not disable repository affinity.
    assert_eq!(draw().name, "alpha");
    assert_eq!(draw().name, "alpha");
    super::super::session_lifecycle::mark_session_managed(&seat, "loom-claude-session-gamma")
        .unwrap();

    let pin = |name| {
        select_launch_seat(
            ws.path(),
            LaunchSeatRequest {
                pin_account: Some(name),
                ..Default::default()
            },
        )
    };
    assert_eq!(draw().name, "alpha");
    assert_eq!(pin("alpha").unwrap().name, "alpha");
    assert!(pin("gamma").is_err());
    assert_eq!(draw().name, "beta", "pins leave the next fresh dispatch alone");

    // A missing ranking must not strand unpinned launches on the same
    // account either. Gamma is now eligible and has its own seat.
    fs::remove_file(dir.join(".ranking")).unwrap();
    fs::write(dir.join(".allowlist"), "beta\nalpha\nbeta\n").unwrap();
    for name in ["alpha", "beta"] {
        let selected = draw();
        assert_eq!((selected.mode, selected.name.as_str()), ("allowlist", name));
    }
    fs::remove_file(dir.join(".allowlist")).unwrap();
    let visited: HashSet<_> = (0..3).map(|_| draw().name).collect();
    assert_eq!(visited.len(), 3);
    assert!(!dir.join(".bad_tokens").exists());
}

/// Cross-host determinism: two hosts holding the same 21 healthy accounts in
/// different local `.ranking` row orders (with 2-field `name|available` rows,
/// matching `loom-crew-*`) pick the exact same account for a repository in a
/// given epoch, and multiple repos map within the `W`-wide active window.
#[test]
#[serial]
fn active_window_is_deterministic_across_hosts_with_different_ranking_order() {
    let names: Vec<String> = (1..=21).map(|i| format!("acct-{i:02}")).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();

    let ws_a = make_git_workspace("2AMLogic/klayout-tools");
    let pool_a = make_shared_pool(&name_refs);
    let forward_ranking: String = names.iter().map(|n| format!("{n}|available\n")).collect();
    fs::write(pool_a.path().join(".ranking"), forward_ranking).unwrap();

    let ws_b = make_git_workspace("2amlogic/klayout-tools");
    let pool_b = make_shared_pool(&name_refs);
    let reverse_ranking: String = names
        .iter()
        .rev()
        .map(|n| format!("{n}|available\n"))
        .collect();
    fs::write(pool_b.path().join(".ranking"), reverse_ranking).unwrap();

    let now_secs = 1_798_761_600; // deterministic epoch
    let mut rng_a = Rng::seeded(1);
    let mut rng_b = Rng::seeded(999);

    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, pool_a.path());
    let pick_a =
        select_token_for_class_at(ws_a.path(), Some(&mut rng_a), Some("opus"), now_secs).unwrap();
    // Repeated draws within the same 30-minute epoch stick to the same account
    // even as `.rotation_cursor` would otherwise advance.
    for _ in 0..5 {
        let again =
            select_token_for_class_at(ws_a.path(), Some(&mut rng_a), Some("opus"), now_secs + 60)
                .unwrap();
        assert_eq!(again.name, pick_a.name);
    }

    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, pool_b.path());
    let pick_b =
        select_token_for_class_at(ws_b.path(), Some(&mut rng_b), Some("opus"), now_secs).unwrap();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    assert_eq!(pick_a.name, pick_b.name);
    assert_eq!(pick_a.mode, "ranked");

    // Across many repos in the same epoch, at most `DEFAULT_ACTIVE_WINDOW_SIZE`
    // (4) distinct accounts are active at once.
    let mut active_in_epoch = HashSet::new();
    for i in 0..40 {
        let idx = pick_active_window_index(
            names.len(),
            DEFAULT_ACTIVE_WINDOW_SIZE,
            DEFAULT_ACTIVE_WINDOW_ROTATE_SECS,
            now_secs,
            &format!("2amlogic/repo-{i}"),
        );
        active_in_epoch.insert(names[idx].clone());
    }
    assert_eq!(active_in_epoch.len(), DEFAULT_ACTIVE_WINDOW_SIZE);
}

/// Uniform duty cycle: over `M` rotation epochs (`M = 21`, `W = 4`), every one
/// of the `M` healthy accounts is visited once by any fixed repository and
/// appears in exactly `W` active windows across the cycle (no front-of-list
/// hammering like static `spreadTopN`).
#[test]
fn active_window_gives_every_account_a_uniform_duty_cycle() {
    let m = 21usize;
    let w = 4usize;
    let rotate = 1800u64;
    let mut repo_visits = vec![0usize; m];
    let mut window_membership = vec![0usize; m];

    for epoch in 0..m {
        let now = (epoch as u64) * rotate;
        let idx = pick_active_window_index(m, w, rotate, now, "2amlogic/loom");
        repo_visits[idx] += 1;

        let offset = epoch % m;
        for slot in 0..w {
            window_membership[(offset + slot) % m] += 1;
        }
    }

    assert!(
        repo_visits.iter().all(|&count| count == 1),
        "fixed repo must visit each of the {m} accounts once per full cycle: {repo_visits:?}"
    );
    assert!(
        window_membership.iter().all(|&count| count == w),
        "every account must spend {w}/{m} epochs in the active window: {window_membership:?}"
    );
}

/// Immediate spillover: when a repo's sticky account acquires a class-scoped
/// `.bad_tokens` mark (or a `.ranking` hard exclusion), selection for that
/// class immediately spills over to a healthy account while leaving other
/// classes unaffected.
#[test]
#[serial]
fn active_window_spills_over_immediately_on_class_bad_mark_or_ranking_exclusion() {
    let names = ["acct-a", "acct-b", "acct-c", "acct-d", "acct-e", "acct-f"];
    let ws = make_git_workspace("2AMLogic/kicad-tools");
    let pool = make_shared_pool(&names);
    let ranking: String = names.iter().map(|n| format!("{n}|available\n")).collect();
    fs::write(pool.path().join(".ranking"), ranking).unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, pool.path());

    let now_secs = 1_798_761_600;
    let primary = select_token_for_class_at(ws.path(), None, Some("opus"), now_secs)
        .unwrap()
        .name;

    // Mark the sticky account bad for `opus` only: `opus` spills over at once,
    // while `sonnet` stays sticky on `primary`.
    super::super::bad_tokens::mark_bad_for_model(
        ws.path(),
        &primary,
        "exhausted: out of usage credits",
        Some("opus"),
    )
    .unwrap();
    let opus_spill = select_token_for_class_at(ws.path(), None, Some("opus"), now_secs)
        .unwrap()
        .name;
    let sonnet_keep = select_token_for_class_at(ws.path(), None, Some("sonnet"), now_secs)
        .unwrap()
        .name;

    // If `.ranking` marks `primary` exhausted, `sonnet` spills over too.
    let updated_ranking: String = names
        .iter()
        .map(|&n| {
            if n == primary {
                format!("{n}|exhausted\n")
            } else {
                format!("{n}|available\n")
            }
        })
        .collect();
    fs::write(pool.path().join(".ranking"), updated_ranking).unwrap();
    let sonnet_spill = select_token_for_class_at(ws.path(), None, Some("sonnet"), now_secs)
        .unwrap()
        .name;
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    assert_ne!(opus_spill, primary);
    assert_eq!(sonnet_keep, primary);
    assert_ne!(sonnet_spill, primary);
}

/// Config & env precedence: `LOOM_TOKEN_ACTIVE_WINDOW_SIZE` > config
/// `tokens.activeWindowSize` > default 4 (`0` restores legacy round-robin), and
/// `LOOM_TOKEN_ACTIVE_WINDOW_ROTATE_SECS` > config
/// `tokens.activeWindowRotateSecs` > default 1800 (clamped `>= 60`).
#[test]
#[serial]
#[serial(loom_config_env)]
fn active_window_honors_config_and_env_knobs_and_zero_restores_round_robin() {
    std::env::set_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV, "");
    std::env::remove_var(ACTIVE_WINDOW_SIZE_ENV);
    std::env::remove_var(ACTIVE_WINDOW_ROTATE_SECS_ENV);

    let ws = make_git_workspace("2AMLogic/klayout-tools");
    let pool = make_shared_pool(&["a", "b", "c"]);
    fs::write(pool.path().join(".ranking"), "a|available\nb|available\nc|available\n").unwrap();
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, pool.path());

    // Defaults: (Some(4), 1800).
    assert_eq!(
        resolve_active_window_knobs(ws.path()),
        (Some(DEFAULT_ACTIVE_WINDOW_SIZE), DEFAULT_ACTIVE_WINDOW_ROTATE_SECS)
    );

    // Config overrides defaults, and rotateSecs < 60 clamps to 60.
    write_legacy_config(
        ws.path(),
        r#"{"tokens": {"activeWindowSize": 2, "activeWindowRotateSecs": 15}}"#,
    );
    assert_eq!(resolve_active_window_knobs(ws.path()), (Some(2), MIN_ACTIVE_WINDOW_ROTATE_SECS));

    // Env overrides config.
    std::env::set_var(ACTIVE_WINDOW_SIZE_ENV, "3");
    std::env::set_var(ACTIVE_WINDOW_ROTATE_SECS_ENV, "900");
    assert_eq!(resolve_active_window_knobs(ws.path()), (Some(3), 900));

    // Setting window size to 0 restores legacy full-pool cursor rotation even
    // when the workspace has a git origin slug.
    std::env::set_var(ACTIVE_WINDOW_SIZE_ENV, "0");
    fs::write(pool.path().join(".rotation_cursor"), "0").unwrap();
    let mut rng = Rng::seeded(7);
    let picks: Vec<String> = (0..3)
        .map(|_| {
            select_token_for_class_at(ws.path(), Some(&mut rng), None, 1_798_761_600)
                .unwrap()
                .name
        })
        .collect();

    std::env::remove_var(ACTIVE_WINDOW_SIZE_ENV);
    std::env::remove_var(ACTIVE_WINDOW_ROTATE_SECS_ENV);
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);
    std::env::remove_var(crate::config_resolver::PRIVATE_DEFAULTS_ENV);

    assert_eq!(picks, vec!["a", "b", "c"]);
}

/// Tiers 2 (`.allowlist`) and 3 (no `.ranking`) also select deterministically
/// from the rotating active window when repo affinity resolves.
#[test]
#[serial]
fn unranked_tiers_use_active_window_when_repo_affinity_resolves() {
    let ws = make_git_workspace("2AMLogic/saleae-tools");
    let pool = make_shared_pool(&["acct-1", "acct-2", "acct-3", "acct-4", "acct-5"]);
    std::env::set_var(super::super::paths::SHARED_TOKENS_DIR_ENV, pool.path());
    let now_secs = 1_798_761_600;

    // Tier 3 (no .ranking): repeated selections with distinct RNG seeds stay
    // sticky on the same windowed account.
    let mut rng1 = Rng::seeded(1);
    let mut rng2 = Rng::seeded(42);
    let first = select_token_for_class_at(ws.path(), Some(&mut rng1), None, now_secs).unwrap();
    let second = select_token_for_class_at(ws.path(), Some(&mut rng2), None, now_secs).unwrap();
    assert_eq!(first.mode, "random");
    assert_eq!(first.name, second.name);

    // Tier 2 (.allowlist): restricted to pinned subset, still deterministic.
    fs::write(pool.path().join(".allowlist"), "acct-2\nacct-4\n").unwrap();
    let pin1 = select_token_for_class_at(ws.path(), Some(&mut rng1), None, now_secs).unwrap();
    let pin2 = select_token_for_class_at(ws.path(), Some(&mut rng2), None, now_secs).unwrap();
    std::env::remove_var(super::super::paths::SHARED_TOKENS_DIR_ENV);

    assert_eq!(pin1.mode, "allowlist");
    assert_eq!(pin1.name, pin2.name);
    assert!(pin1.name == "acct-2" || pin1.name == "acct-4");
}

#[test]
#[serial]
fn rotation_visits_all_siblings_before_repeating_in_every_tier() {
    use crate::env_test_support::EnvGuard;

    let ws = make_git_workspace("a/b");
    let pool = make_shared_pool(&["alpha", "beta", "gamma"]);
    let _pool = EnvGuard::set(super::super::paths::SHARED_TOKENS_DIR_ENV, pool.path());
    let _env = EnvGuard::clear(&[
        "LOOM_REPO",
        super::super::repo_affinity::REPO_AFFINITY_SLUG_ENV,
        ACTIVE_WINDOW_SIZE_ENV,
        ACTIVE_WINDOW_ROTATE_SECS_ENV,
        "LOOM_TOKEN_SPREAD_TOP_N",
    ]);
    let now = 1_800;
    let launch = Draw {
        workspace: ws.path(),
        model_class: Some("opus"),
        tried: &[],
        unreported_from: None,
    };
    for mode in ["random", "allowlist", "ranked"] {
        match mode {
            "allowlist" => {
                fs::write(pool.path().join(".allowlist"), "alpha\nbeta\ngamma\n").unwrap()
            }
            "ranked" => fs::write(
                pool.path().join(".ranking"),
                "alpha|available\nbeta|available\ngamma|available\n",
            )
            .unwrap(),
            _ => {}
        }
        let first = select_inner(launch, None, now).unwrap();
        assert_eq!(first.mode, mode);
        let mut history = RotationHistory::default();
        let mut current = first.name.clone();
        for _ in 0..2 {
            let mut visited = HashSet::new();
            for _ in 0..3 {
                assert!(visited.insert(current.clone()), "repeated {current} in {mode}");
                history.record(&current);
                let retry = Draw {
                    tried: &history.0,
                    ..launch
                };
                let sibling = select_inner(retry, None, now + 5).unwrap();
                assert_eq!(sibling.mode, mode);
                assert_ne!(sibling.name, current);
                current = sibling.name;
            }
        }
        assert_eq!(select_inner(launch, None, now + 10).unwrap().name, first.name);
        assert!(!pool.path().join(".bad_tokens").exists());
    }
}

#[test]
#[serial]
fn rotation_does_not_readmit_the_current_account_on_stale_ranking_fallback() {
    let ws = make_pool(&["alpha", "beta"]);
    let ranking = pool_dir(ws.path()).join(".ranking");
    fs::write(&ranking, "alpha|rate_limited\nbeta|exhausted\n").unwrap();
    fs::File::open(&ranking)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(700))
        .unwrap();
    let mut history = RotationHistory::default();
    history.record("beta");
    history.record("alpha");
    let request = LaunchSeatRequest {
        rotate_from: RotateFrom::Tried(&history),
        ..Default::default()
    };
    let err = select_launch_seat(ws.path(), request).unwrap_err();
    assert!(
        err.0
            .contains("alpha: current account skipped for this rotation"),
        "{err}"
    );
    assert!(err.0.contains("beta: hard-excluded"), "{err}");
    assert_eq!(
        select_launch_seat(ws.path(), LaunchSeatRequest::default())
            .unwrap()
            .name,
        "alpha"
    );
}

#[test]
#[serial]
fn unnamed_account_lookup_matches_only_the_effective_pool() {
    use crate::env_test_support::EnvGuard;

    let ws = make_git_workspace("a/c");
    let shared = make_shared_pool(&["alpha", "beta"]);
    let _pool = EnvGuard::set(super::super::paths::SHARED_TOKENS_DIR_ENV, shared.path());
    fs::write(shared.path().join("alpha.token"), "key-alpha\n").unwrap();
    assert_eq!(account_for_token(ws.path(), "key-alpha").as_deref(), Some("alpha"));

    let retired = pool_dir(ws.path());
    fs::create_dir_all(&retired).unwrap();
    fs::write(retired.join("obsolete.token"), "key-alpha").unwrap();
    fs::write(retired.join("local.token"), "key-local").unwrap();
    assert_eq!(account_for_token(ws.path(), "key-alpha").as_deref(), Some("alpha"));
    assert_eq!(account_for_token(ws.path(), "key-local"), None);
    assert_eq!(account_for_token(ws.path(), ""), None);
}

/// A git checkout of `a/c` over a shared pool, with every knob that could move
/// a draw cleared. Of two names at epoch zero `a/c` picks the first.
fn rotation_fixture(
    names: &[&str],
    window_size: &str,
) -> (tempfile::TempDir, tempfile::TempDir, crate::env_test_support::EnvGuard) {
    let ws = make_git_workspace("a/c");
    let pool = make_shared_pool(names);
    let env = super::super::repo_affinity::clear_overrides()
        .and_set("LOOM_TOKEN_SPREAD_TOP_N", None)
        .and_set(claude_seat::SEAT_ROOT_ENV, None)
        .and_set(ACTIVE_WINDOW_SIZE_ENV, Some(window_size.as_ref()))
        .and_set(ACTIVE_WINDOW_ROTATE_SECS_ENV, Some("4000000000".as_ref()))
        .and_set(super::super::paths::SHARED_TOKENS_DIR_ENV, Some(pool.path().as_os_str()));
    (ws, pool, env)
}

#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn a_retry_never_leaves_the_operator_allowlist() {
    for window in ["4", "0"] {
        let (ws, pool, _env) = rotation_fixture(&["alpha", "beta", "gamma"], window);
        let allowlist = pool.path().join(".allowlist");
        let retry = |history: &RotationHistory| {
            select_launch_seat(
                ws.path(),
                LaunchSeatRequest {
                    rotate_from: RotateFrom::Tried(history),
                    ..Default::default()
                },
            )
        };

        // Only the current account is allowed, so there is no alternative.
        fs::write(&allowlist, "alpha\n").unwrap();
        let mut history = RotationHistory::default();
        history.record("alpha");
        let err = retry(&history).unwrap_err();
        for reason in [
            "alpha: current account skipped for this rotation",
            "gamma: outside the operator allowlist",
        ] {
            assert!(err.0.contains(reason), "window={window}: {err}");
        }

        // A full pass over the allowed pair revisits the other member.
        fs::write(&allowlist, "alpha\nbeta\n").unwrap();
        let mut history = RotationHistory::default();
        let mut current = "beta".to_string();
        for expected in ["alpha", "beta", "alpha", "beta"] {
            history.record(&current);
            let next = retry(&history).unwrap();
            assert_eq!((next.mode, next.name.as_str()), ("allowlist", expected), "window={window}");
            current = next.name;
        }

        // Stale advice about the one untried allowed account yields before
        // the pin does.
        let ranking = pool.path().join(".ranking");
        fs::write(&ranking, "alpha|rate_limited\nbeta|available\ngamma|available\n").unwrap();
        fs::File::open(&ranking)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(700))
            .unwrap();
        let mut history = RotationHistory::default();
        history.record("beta");
        assert_eq!(retry(&history).unwrap().name, "alpha", "window={window}");
        assert!(!pool.path().join(".bad_tokens").exists());

        // Nor does a fresh ranking's fallback pass open the pool once history
        // has used up the healthy rows.
        fs::write(&ranking, "alpha|available\nbeta|rate_limited\ngamma|rate_limited\n").unwrap();
        let mut history = RotationHistory::default();
        for (current, expected) in [("alpha", "beta"), ("beta", "alpha")] {
            history.record(current);
            assert_eq!(retry(&history).unwrap().name, expected, "window={window}");
        }
        fs::write(&allowlist, "alpha\n").unwrap();
        let mut history = RotationHistory::default();
        history.record("alpha");
        assert!(retry(&history).is_err(), "window={window}");
        fs::write(&allowlist, "alpha\nbeta\n").unwrap();

        // A pin with no usable account still yields to the pool, as it does
        // for a fresh launch. History alone must not trigger that.
        fs::remove_file(&ranking).unwrap();
        for name in ["alpha", "beta"] {
            super::super::bad_tokens::mark_bad(ws.path(), name, "exhausted: test").unwrap();
        }
        assert_eq!(retry(&history).unwrap().name, "gamma", "window={window}");
    }
}

/// A wrapper released before #18122 reports no history. Its retries must
/// walk the pool in every tier while fresh launches stay on their account.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn an_unreported_retry_walks_the_pool_and_leaves_launches_sticky() {
    let (ws, pool, _env) = rotation_fixture(&["alpha", "beta", "gamma"], "4");
    let draw = |rotate_from: RotateFrom<'_>| {
        select_launch_seat(
            ws.path(),
            LaunchSeatRequest {
                rotate_from,
                ..Default::default()
            },
        )
        .unwrap()
    };
    for (file, rows, mode) in [
        (".unused", "", "random"),
        (".allowlist", "gamma\nbeta\nalpha\n", "allowlist"),
        (".ranking", "gamma|available\nbeta|available\nalpha|available\n", "ranked"),
    ] {
        fs::write(pool.path().join(file), rows).unwrap();
        // The sticky launch leaves the cursor wherever other work put it.
        for cursor in ["0", "1", "2"] {
            fs::write(pool.path().join(".rotation_cursor"), cursor).unwrap();
            let launched = draw(RotateFrom::Launch).name;
            let mut current = launched.clone();
            let mut visited = HashSet::from([current.clone()]);
            for _ in 0..3 {
                let next = draw(RotateFrom::Unreported(&current));
                assert_eq!(next.mode, mode);
                assert_ne!(next.name, current, "{mode} from cursor {cursor}");
                current = next.name;
                visited.insert(current.clone());
            }
            assert_eq!(visited.len(), 3, "{mode} from cursor {cursor}");
            assert_eq!(draw(RotateFrom::Launch).name, launched);
        }
    }
    // With nowhere to go it returns the account it has, as its release did.
    fs::remove_file(pool.path().join(".ranking")).unwrap();
    fs::write(pool.path().join(".allowlist"), "alpha\n").unwrap();
    assert_eq!(draw(RotateFrom::Unreported("alpha")).name, "alpha");
    assert!(!pool.path().join(".bad_tokens").exists());
}

/// Review finding 1: with a fresh all-healthy `.ranking` (`alpha, beta, gamma`)
/// and `spreadTopN` caps (as well as uncapped), retries never widen past a
/// usable operator pin (`tokens pin set`), including after a full pass over a
/// two-account pin (`alpha -> beta -> alpha`), for both window sizes 4 and 0 —
/// while unpinned draws still spill over past `spreadTopN` caps.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn capped_ranked_retries_stay_inside_operator_pin_and_unpinned_draws_spill_over() {
    for window in ["4", "0"] {
        let (ws, pool, _env) = rotation_fixture(&["alpha", "beta", "gamma"], window);
        fs::write(
            pool.path().join(".ranking"),
            "alpha|available\nbeta|available\ngamma|available\n",
        )
        .unwrap();

        let launch = || select_launch_seat(ws.path(), LaunchSeatRequest::default()).unwrap();
        let retry = |history: &RotationHistory| {
            select_launch_seat(
                ws.path(),
                LaunchSeatRequest {
                    rotate_from: RotateFrom::Tried(history),
                    ..Default::default()
                },
            )
        };

        // 1) Pin `alpha` (`tokens pin set alpha`), cap 1 and uncapped:
        //    capped launch draws `alpha`; any retry from `alpha` finds no
        //    alternative instead of escaping to `beta` or `gamma`.
        super::super::allowlist::write_allowlist(ws.path(), &["alpha".to_string()]).unwrap();
        for cap in [Some("1"), None] {
            let _cap = crate::env_test_support::EnvGuard::clear(&["LOOM_TOKEN_SPREAD_TOP_N"])
                .and_set("LOOM_TOKEN_SPREAD_TOP_N", cap.map(std::ffi::OsStr::new));
            fs::write(pool.path().join(".rotation_cursor"), "0").unwrap();
            if cap == Some("1") || window == "0" {
                assert_eq!(launch().name, "alpha", "window={window} cap={cap:?}");
            }
            let mut history = RotationHistory::default();
            history.record("alpha");
            let err = retry(&history).unwrap_err();
            assert!(
                err.0
                    .contains("alpha: current account skipped for this rotation")
                    && err.0.contains("beta: outside the operator allowlist")
                    && err.0.contains("gamma: outside the operator allowlist"),
                "window={window} cap={cap:?}: {err}"
            );
            // Legacy unreported wrapper stays on `alpha` rather than widening.
            let legacy = select_launch_seat(
                ws.path(),
                LaunchSeatRequest {
                    rotate_from: RotateFrom::Unreported("alpha"),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(legacy.name, "alpha", "window={window} cap={cap:?}");
        }

        // 2) Pin `alpha, beta` (`tokens pin set alpha beta`), cap 2, cap 1,
        //    and uncapped: retries from `alpha` bounce `alpha -> beta ->
        //    alpha -> beta` and never escape into `gamma` even after a full
        //    pass.
        super::super::allowlist::write_allowlist(
            ws.path(),
            &["alpha".to_string(), "beta".to_string()],
        )
        .unwrap();
        for cap in [Some("2"), Some("1"), None] {
            let _cap = crate::env_test_support::EnvGuard::clear(&["LOOM_TOKEN_SPREAD_TOP_N"])
                .and_set("LOOM_TOKEN_SPREAD_TOP_N", cap.map(std::ffi::OsStr::new));
            fs::write(pool.path().join(".rotation_cursor"), "0").unwrap();
            if cap.is_some() || window == "0" {
                assert_eq!(launch().name, "alpha", "window={window} cap={cap:?}");
            }
            let mut history = RotationHistory::default();
            let mut current = "alpha".to_string();
            for expected in ["beta", "alpha", "beta", "alpha"] {
                history.record(&current);
                let next = retry(&history).unwrap();
                assert_eq!(
                    (next.mode, next.name.as_str()),
                    ("ranked", expected),
                    "window={window} cap={cap:?}"
                );
                current = next.name;
            }
        }

        // 3) Unpinned (`tokens unpin`), cap 1 and cap 2: spillover visits all
        //    three accounts in one pass.
        super::super::allowlist::clear_allowlist(ws.path()).unwrap();
        for cap in ["1", "2"] {
            let _cap = crate::env_test_support::EnvGuard::set("LOOM_TOKEN_SPREAD_TOP_N", cap);
            fs::write(pool.path().join(".rotation_cursor"), "0").unwrap();
            let first = launch().name;
            let mut history = RotationHistory::default();
            let mut current = first;
            let mut visited = HashSet::from([current.clone()]);
            for _ in 0..2 {
                history.record(&current);
                let next = retry(&history).unwrap();
                assert_eq!(next.mode, "ranked");
                assert!(
                    visited.insert(next.name.clone()),
                    "window={window} cap={cap}: repeated {}",
                    next.name
                );
                current = next.name;
            }
            assert_eq!(visited.len(), 3, "window={window} cap={cap}");
        }
    }
}

/// Review finding 2: atomically replacing `.ranking` immediately after its
/// first read/close (`alpha|rate_limited, beta|available` ->
/// `alpha|blocked, beta|exhausted`) must never mix old hard exclusions with
/// empty ranked passes from the new file to return blocked `alpha` in `random`
/// mode.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn atomic_ranking_replacement_never_mixes_old_exclusions_with_new_ranked_rows() {
    let (ws, pool, _env) = rotation_fixture(&["alpha", "beta"], "4");
    let ranking_path = pool.path().join(".ranking");
    let initial = "alpha|rate_limited\nbeta|available\n";
    let replacement = "alpha|blocked\nbeta|exhausted\n";

    struct ResetHook;
    impl Drop for ResetHook {
        fn drop(&mut self) {
            AFTER_RANKING_READ_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _reset = ResetHook;

    // 1) Deterministic `IN_CLOSE_NOWRITE`-equivalent trigger: replace
    //    `.ranking` atomically the instant `RankingSnapshot::read` closes it.
    for _ in 0..10 {
        crate::fs_util::write_atomic(
            &ranking_path,
            initial.as_bytes(),
            crate::fs_util::AtomicOpts::default(),
        )
        .unwrap();
        let path_for_hook = ranking_path.clone();
        AFTER_RANKING_READ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                crate::fs_util::write_atomic(
                    &path_for_hook,
                    replacement.as_bytes(),
                    crate::fs_util::AtomicOpts::default(),
                )
                .unwrap();
            }));
        });
        let selected = select_launch_seat(
            ws.path(),
            LaunchSeatRequest {
                auto_unpin: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((selected.mode, selected.name.as_str()), ("ranked", "beta"));
    }
    AFTER_RANKING_READ_HOOK.with(|slot| *slot.borrow_mut() = None);

    // Once the replacement snapshot itself is observed, selection exits closed
    // naming both hard exclusions.
    let err = select_launch_seat(
        ws.path(),
        LaunchSeatRequest {
            auto_unpin: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err.0
            .contains("alpha: hard-excluded by .ranking status (blocked)"),
        "{err}"
    );
    assert!(
        err.0
            .contains("beta: hard-excluded by .ranking status (exhausted)"),
        "{err}"
    );

    // 2) Concurrent atomic-rename writer vs selector loop: every draw sees
    //    either `Ok(ranked beta)` or `Err(all hard-excluded)`, never `alpha`.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_stop = stop.clone();
    let writer_path = ranking_path.clone();
    let writer = std::thread::spawn(move || {
        let mut flip = false;
        while !writer_stop.load(std::sync::atomic::Ordering::Relaxed) {
            let body = if flip { initial } else { replacement };
            let _ = crate::fs_util::write_atomic(
                &writer_path,
                body.as_bytes(),
                crate::fs_util::AtomicOpts::default(),
            );
            flip = !flip;
        }
    });

    for _ in 0..100 {
        match select_launch_seat(
            ws.path(),
            LaunchSeatRequest {
                auto_unpin: true,
                ..Default::default()
            },
        ) {
            Ok(sel) => assert_eq!((sel.mode, sel.name.as_str()), ("ranked", "beta")),
            Err(e) => {
                assert!(e.0.contains("alpha: hard-excluded"), "{e}");
                assert!(e.0.contains("beta: hard-excluded"), "{e}");
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();

    // 3) Cooldown-evidence single-snapshot check: 4 shared accounts where
    //    `beta`, `gamma`, and `delta` are `blocked` and `alpha` carries a
    //    1-hour-old session-limit mark in `.bad_tokens`. Initial `.ranking`
    //    (`alpha|rate_limited|0.95`) refuses alone; replacement `.ranking` on
    //    first read close (`alpha|exhausted|0.10|<UTC+24h>`) also refuses
    //    alone. `Draw::skips` / `bad_tokens` must reuse the single snapshot
    //    rather than reopening `.ranking` on disk (where `0.10` would clear
    //    the session mark while the earlier snapshot hid `exhausted`), and
    //    `.ranking` must be opened at most once per draw.
    for window in ["4", "0"] {
        let (ws4, pool4, _env4) = rotation_fixture(&["alpha", "beta", "gamma", "delta"], window);
        let ranking4 = pool4.path().join(".ranking");
        let marked_at = (chrono::Utc::now() - chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let reset_24h = (chrono::Utc::now() + chrono::Duration::hours(24))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        fs::write(
            pool4.path().join(".bad_tokens"),
            format!("{marked_at} alpha exhausted: hit your session limit\n"),
        )
        .unwrap();
        let initial4 = "alpha|rate_limited|0.95\nbeta|blocked\ngamma|blocked\ndelta|blocked\n";
        let replacement4 = format!(
            "alpha|exhausted|0.10|{reset_24h}\nbeta|blocked\ngamma|blocked\ndelta|blocked\n"
        );

        for draw_idx in 0..15 {
            crate::fs_util::write_atomic(
                &ranking4,
                initial4.as_bytes(),
                crate::fs_util::AtomicOpts::default(),
            )
            .unwrap();
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reads_for_hook = reads.clone();
            let path_for_hook = ranking4.clone();
            let body_for_hook = replacement4.clone();
            AFTER_RANKING_READ_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    if reads_for_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        crate::fs_util::write_atomic(
                            &path_for_hook,
                            body_for_hook.as_bytes(),
                            crate::fs_util::AtomicOpts::default(),
                        )
                        .unwrap();
                    }
                }));
            });

            let err = select_launch_seat(
                ws4.path(),
                LaunchSeatRequest {
                    auto_unpin: true,
                    ..Default::default()
                },
            )
            .expect_err(&format!(
                "window={window} draw={draw_idx}: replacement .ranking must never clear alpha's \
                 session mark against the old snapshot"
            ));
            assert_eq!(
                reads.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "window={window} draw={draw_idx}: .ranking must be read at most once per draw"
            );
            assert!(err.0.contains("alpha: bad-marked"), "window={window}: {err}");
        }
        AFTER_RANKING_READ_HOOK.with(|slot| *slot.borrow_mut() = None);

        // And a draw against the replacement `.ranking` itself also refuses
        // cleanly with one read.
        let err = select_launch_seat(
            ws4.path(),
            LaunchSeatRequest {
                auto_unpin: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.0
                .contains("alpha: hard-excluded by .ranking status (exhausted)"),
            "{err}"
        );

        // A strictly newer `.fleet_probe.json` sidecar still overrides the
        // local `.ranking` snapshot's cooldown evidence without reopening
        // `.ranking`.
        crate::fs_util::write_atomic(
            &ranking4,
            initial4.as_bytes(),
            crate::fs_util::AtomicOpts::default(),
        )
        .unwrap();
        super::super::fleet_probe::write_sidecar(
            pool4.path(),
            &super::super::fleet_probe::TokenProbeSnapshot {
                probed_at: chrono::Utc::now() + chrono::Duration::minutes(2),
                accounts: vec![super::super::fleet_probe::TokenProbeAccount {
                    name: "alpha".to_string(),
                    status: "available".to_string(),
                    util_5h: Some(0.05),
                    limit_reset: None,
                }],
            },
        )
        .unwrap();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads_for_hook = reads.clone();
        AFTER_RANKING_READ_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                reads_for_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
        });
        let sel = select_launch_seat(
            ws4.path(),
            LaunchSeatRequest {
                auto_unpin: true,
                ..Default::default()
            },
        )
        .expect("strictly newer fleet sidecar must still release alpha's session mark");
        assert_eq!(sel.name, "alpha");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        AFTER_RANKING_READ_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Review finding 3: a non-regular `.token` entry (such as a writerless or
/// writer-watched FIFO `z.token` alongside 12 regular `.token` files) must be
/// filtered out before opening so draws never hang or open the pipe.
#[cfg(unix)]
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn non_regular_fifo_token_entry_never_hangs_or_opens() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    let names: Vec<String> = (1..=12).map(|i| format!("acct-{i:02}")).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();

    for window in ["4", "0"] {
        let (ws, pool, _env) = rotation_fixture(&name_refs, window);
        let fifo_path = pool.path().join("z.token");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        // Part A: writerless FIFO across random, allowlist (naming `z`), and
        // ranked (naming `z|available`) tiers must finish promptly without
        // blocking.
        let ws_path = ws.path().to_path_buf();
        let pool_path = pool.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            for _ in 0..12 {
                let sel = select_launch_seat(&ws_path, LaunchSeatRequest::default()).unwrap();
                assert_ne!(sel.name, "z");
            }
            fs::write(pool_path.join(".allowlist"), "z\nacct-01\nacct-02\n").unwrap();
            for _ in 0..6 {
                let sel = select_launch_seat(&ws_path, LaunchSeatRequest::default()).unwrap();
                assert!(sel.name == "acct-01" || sel.name == "acct-02");
            }
            fs::remove_file(pool_path.join(".allowlist")).unwrap();
            fs::write(pool_path.join(".ranking"), "z|available\nacct-03|available\n").unwrap();
            for _ in 0..4 {
                let sel = select_launch_seat(&ws_path, LaunchSeatRequest::default()).unwrap();
                assert_eq!(sel.name, "acct-03");
            }
            fs::remove_file(pool_path.join(".ranking")).unwrap();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("selection hung on writerless z.token FIFO");
        worker.join().unwrap();

        // Part B: with a writer watching `z.token`, 0/12 draws open the pipe.
        let pipe_opened = Arc::new(AtomicBool::new(false));
        let releasing = Arc::new(AtomicBool::new(false));
        let writer_opened = pipe_opened.clone();
        let writer_releasing = releasing.clone();
        let writer_fifo = fifo_path.clone();
        let pipe_watcher = std::thread::spawn(move || {
            if let Ok(mut f) = fs::OpenOptions::new().write(true).open(&writer_fifo) {
                if !writer_releasing.load(Ordering::Acquire) {
                    writer_opened.store(true, Ordering::Release);
                    let _ = std::io::Write::write_all(&mut f, b"key-from-fifo\n");
                }
            }
        });
        // Give the watcher thread a moment to block in `open(O_WRONLY)`.
        std::thread::sleep(Duration::from_millis(25));

        for _ in 0..12 {
            let sel = select_launch_seat(ws.path(), LaunchSeatRequest::default()).unwrap();
            assert_ne!(sel.name, "z");
        }
        assert!(
            !pipe_opened.load(Ordering::Acquire),
            "window={window}: selector opened z.token FIFO when a writer was watching"
        );

        // Unblock and join the watcher cleanly.
        releasing.store(true, Ordering::Release);
        let _drain = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo_path);
        pipe_watcher.join().unwrap();
    }

    // Mixed directory eligibility: a symlinked `.token` pointing to a regular
    // credential file outside Git (`alpha.token`) must follow the exact same
    // eligibility rule across draws, `--pin-account`, `account_for_token`
    // (`tokens current-name` + unnamed wrapper retries), and `tokens pin`,
    // while both a direct FIFO (`z.token`) and a symlink-to-FIFO
    // (`z_link.token`) plus a dangling symlink (`broken.token`) are rejected
    // without blocking.
    let external_dir = tempfile::tempdir().unwrap();
    let external_alpha = external_dir.path().join("external-alpha-secret");
    fs::write(&external_alpha, "key-alpha\n").unwrap();
    let external_fifo = external_dir.path().join("external-pipe");
    let c_ext_fifo = CString::new(external_fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_ext_fifo.as_ptr(), 0o600) }, 0);

    let (ws, pool, _env) = rotation_fixture(&["beta"], "4");
    std::os::unix::fs::symlink(&external_alpha, pool.path().join("alpha.token")).unwrap();
    let direct_fifo = pool.path().join("z.token");
    let c_direct_fifo = CString::new(direct_fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_direct_fifo.as_ptr(), 0o600) }, 0);
    std::os::unix::fs::symlink(&external_fifo, pool.path().join("z_link.token")).unwrap();
    std::os::unix::fs::symlink(
        external_dir.path().join("missing-target"),
        pool.path().join("broken.token"),
    )
    .unwrap();
    fs::write(
        pool.path().join(".ranking"),
        "alpha|available\nbeta|available\nz|available\nz_link|available\nbroken|available\n",
    )
    .unwrap();

    // 1) Ranked draw selects symlinked `alpha.token` (a/c picks index 0 = alpha).
    let drawn = select_launch_seat(ws.path(), LaunchSeatRequest::default()).unwrap();
    assert_eq!(
        (drawn.mode, drawn.name.as_str(), drawn.key.as_str()),
        ("ranked", "alpha", "key-alpha")
    );

    // 2) `--pin-account alpha` (`select_pinned_token`) accepts symlinked `alpha.token`
    //    and refuses both FIFO entries without blocking.
    let pinned = select_pinned_token(ws.path(), "alpha", None).unwrap();
    assert_eq!(
        (pinned.mode, pinned.name.as_str(), pinned.key.as_str()),
        ("pinned", "alpha", "key-alpha")
    );
    assert!(select_pinned_token(ws.path(), "z", None).is_err());
    assert!(select_pinned_token(ws.path(), "z_link", None).is_err());
    assert!(select_pinned_token(ws.path(), "broken", None).is_err());

    // 3) `account_for_token` (`tokens current-name` + unnamed retry lookup)
    //    identifies symlinked `alpha.token`, and rotating off `alpha` reaches `beta`.
    assert_eq!(account_for_token(ws.path(), "key-alpha").as_deref(), Some("alpha"));
    let mut history = RotationHistory::default();
    history.record("alpha");
    let rotated = select_launch_seat(
        ws.path(),
        LaunchSeatRequest {
            rotate_from: RotateFrom::Tried(&history),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rotated.name, "beta");

    // 4) `allowlist::list_accounts` lists exactly the regular + symlink-to-regular accounts.
    assert_eq!(
        super::super::allowlist::list_accounts(ws.path()),
        vec!["alpha".to_string(), "beta".to_string()]
    );
}
