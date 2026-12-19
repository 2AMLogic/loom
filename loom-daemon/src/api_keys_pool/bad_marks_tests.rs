//! Tests for [`super`] — the API-key pool's bad-marking store (#8401) and its
//! model-class scoping (#8424 item 3). Split into its own file the way
//! `registry_tests.rs` / `select_tests.rs` are.

use super::*;

/// A pool root with `names` registered under `zai` (obviously fake keys).
fn pool(names: &[&str]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for name in names {
        crate::api_keys_pool::registry::add(
            tmp.path(),
            "zai",
            name,
            "ZAI_API_KEY",
            "fake-key-not-a-real-credential",
            false,
        )
        .unwrap();
    }
    tmp
}

fn active(root: &Path, provider: &str, name: &str, now: u64) -> Option<BadMark> {
    active_mark(root, provider, name, now).unwrap()
}

fn active_for(
    root: &Path,
    provider: &str,
    name: &str,
    class: Option<&str>,
    now: u64,
) -> Option<BadMark> {
    active_mark_for_class(root, provider, name, class, now).unwrap()
}

#[test]
fn mark_bad_then_active_mark_reports_it_until_the_horizon() {
    let tmp = pool(&["alpha"]);
    let mark =
        mark_bad(tmp.path(), "zai", "alpha", "quota exceeded\nretry later", Some(3600)).unwrap();
    assert_eq!(mark.reason, "quota exceeded retry later");
    assert_eq!(mark.model_class, None);
    let now = mark.marked_at;
    assert!(active(tmp.path(), "zai", "alpha", now).is_some());
    assert!(active(tmp.path(), "zai", "alpha", now + 3599).is_some());
    assert!(active(tmp.path(), "zai", "alpha", now + 3601).is_none());
}

#[test]
fn a_permanent_mark_never_expires_until_unmark() {
    let tmp = pool(&["alpha"]);
    mark_bad(tmp.path(), "zai", "alpha", "permanent", None).unwrap();
    assert!(active(tmp.path(), "zai", "alpha", epoch_now() + 10_000_000).is_some());
    unmark(tmp.path(), "zai", "alpha").unwrap();
    assert!(active(tmp.path(), "zai", "alpha", epoch_now()).is_none());
}

#[test]
fn zero_cooldown_is_rejected() {
    let tmp = pool(&["alpha"]);
    let err = mark_bad(tmp.path(), "zai", "alpha", "x", Some(0)).unwrap_err();
    assert!(err.contains("unblock"), "{err}");
}

#[test]
fn unmark_on_an_unmarked_account_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let err = unmark(tmp.path(), "zai", "ghost").unwrap_err();
    assert!(err.contains("no bad mark recorded"), "{err}");
}

#[test]
fn re_marking_replaces_the_previous_entry_rather_than_appending() {
    let tmp = pool(&["alpha"]);
    mark_bad(tmp.path(), "zai", "alpha", "first", Some(10)).unwrap();
    mark_bad(tmp.path(), "zai", "alpha", "second", Some(20)).unwrap();
    let marks = read_marks(tmp.path(), "zai").unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].reason, "second");
}

#[test]
fn marks_are_scoped_per_provider() {
    let tmp = pool(&["alpha"]);
    mark_bad(tmp.path(), "zai", "alpha", "x", Some(10)).unwrap();
    assert!(active(tmp.path(), "openai", "alpha", epoch_now()).is_none());
}

/// Judge nit (#8428): marking a name that is not registered used to
/// succeed and `mkdir` the provider directory as a side effect.
#[test]
fn marking_an_unregistered_account_is_refused_and_creates_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let err = mark_bad(tmp.path(), "zai", "ghost", "x", Some(10)).unwrap_err();
    assert!(err.contains("no such account zai/ghost"), "{err}");
    assert!(!provider_dir(tmp.path(), "zai").exists());
}

/// Judge finding 2 (#8428). Each body is a state the Judge reproduced:
/// zero-length (what a reader saw between `O_TRUNC` and `write_all`, or
/// what `ENOSPC` leaves) and a torn JSON body. Before the fix both read as
/// "no marks" (`unwrap_or_default`), and the follow-up `mark_bad` rewrote
/// the file holding only `beta` — `alpha`'s mark was gone for good.
#[test]
fn an_unparsable_marks_file_fails_closed_and_is_never_clobbered() {
    for torn in ["", "[{\"name\":\"alpha\",\"reason\":\"quota", "{}"] {
        let tmp = pool(&["alpha", "beta"]);
        mark_bad(tmp.path(), "zai", "alpha", "secret-ish reason text", Some(3600)).unwrap();
        let path = marks_path(tmp.path(), "zai");
        std::fs::write(&path, torn).unwrap();

        let err = read_marks(tmp.path(), "zai").unwrap_err();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(!err.contains("secret-ish"), "parse error echoed contents: {err}");
        assert!(active_mark(tmp.path(), "zai", "alpha", epoch_now()).is_err());
        // #8424: the class-scoped read fails closed the same way — an
        // unreadable store must never narrow to "this class is fine".
        assert!(is_bad_for_class(tmp.path(), "zai", "alpha", Some("glm-5"), epoch_now()).is_err());

        // Neither writer may rewrite it from an empty read.
        assert!(mark_bad(tmp.path(), "zai", "beta", "x", Some(10)).is_err());
        assert!(unmark(tmp.path(), "zai", "alpha").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), torn, "file was clobbered");
    }
}

#[test]
fn an_absent_marks_file_is_simply_no_marks() {
    let tmp = pool(&["alpha"]);
    assert_eq!(read_marks(tmp.path(), "zai").unwrap(), Vec::new());
    assert_eq!(active_mark(tmp.path(), "zai", "alpha", epoch_now()), Ok(None));
}

/// The write itself: replaced by `rename`, never truncated in place, and no
/// staging file is left behind.
#[test]
fn marks_are_written_atomically_and_leave_no_temp_file() {
    let tmp = pool(&["alpha", "beta"]);
    mark_bad(tmp.path(), "zai", "alpha", "first", Some(3600)).unwrap();
    let path = marks_path(tmp.path(), "zai");
    #[cfg(unix)]
    let inode_before = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&path).unwrap().ino()
    };
    mark_bad(tmp.path(), "zai", "beta", "second", Some(3600)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = std::fs::metadata(&path).unwrap();
        assert_ne!(metadata.ino(), inode_before, "marks file was rewritten in place");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(read_marks(tmp.path(), "zai").unwrap().len(), 2);
    let stranded: Vec<_> = std::fs::read_dir(provider_dir(tmp.path(), "zai"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| crate::fs_util::is_staging_name(&e.file_name().to_string_lossy()))
        .collect();
    assert!(stranded.is_empty(), "{stranded:?}");
}

// ---- Model-class scoping (#8424 item 3) ----

/// The acceptance criterion: marking one model class bad leaves a different
/// model class on the same account selectable.
#[test]
fn a_class_scoped_mark_blocks_only_that_class() {
    let tmp = pool(&["alpha"]);
    let mark = mark_bad_for_class(
        tmp.path(),
        "zai",
        "alpha",
        "flash allowance exhausted",
        Some(3600),
        Some("glm-5.3-flash"),
    )
    .unwrap();
    assert_eq!(mark.model_class.as_deref(), Some("glm-5.3-flash"));
    let now = mark.marked_at;

    // The marked class is blocked…
    assert!(active_for(tmp.path(), "zai", "alpha", Some("glm-5.3-flash"), now).is_some());
    // …a sibling class on the SAME account is not.
    assert!(active_for(tmp.path(), "zai", "alpha", Some("glm-5"), now).is_none());
    assert!(!is_bad_for_class(tmp.path(), "zai", "alpha", Some("glm-5"), now).unwrap());
    // …and the effort suffix is not a different class.
    assert!(active_for(tmp.path(), "zai", "alpha", Some("glm-5.3-flash#high"), now).is_some());
    // The account-wide question still answers "yes, marked" — the whole
    // account is not healthy, and `is_bad`'s callers mean exactly that.
    assert!(active(tmp.path(), "zai", "alpha", now).is_some());
    // The horizon still applies per mark.
    assert!(active_for(tmp.path(), "zai", "alpha", Some("glm-5.3-flash"), now + 3601).is_none());
}

/// Backward compatibility: a class-less mark is account-wide, blocking every
/// class — nothing about #8424 narrows a pre-#8424 mark.
#[test]
fn a_class_less_mark_blocks_every_class() {
    let tmp = pool(&["alpha"]);
    mark_bad(tmp.path(), "zai", "alpha", "plan exhausted", Some(3600)).unwrap();
    let now = epoch_now();
    for class in [
        None,
        Some("glm-5"),
        Some("glm-5.3-flash"),
        Some("anything-else"),
    ] {
        assert!(
            is_bad_for_class(tmp.path(), "zai", "alpha", class, now).unwrap(),
            "{class:?} escaped an account-wide mark"
        );
    }
}

/// A mark file written before this field existed still parses, and still
/// blocks account-wide.
#[test]
fn a_pre_8424_marks_file_without_the_field_still_parses_as_account_wide() {
    let tmp = pool(&["alpha"]);
    std::fs::write(
        marks_path(tmp.path(), "zai"),
        r#"[{"name":"alpha","reason":"legacy","markedAt":1,"resetsAt":null}]"#,
    )
    .unwrap();
    let marks = read_marks(tmp.path(), "zai").unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].model_class, None);
    assert!(is_bad_for_class(tmp.path(), "zai", "alpha", Some("glm-5"), epoch_now()).unwrap());
}

/// And a class-less mark still serialises without the new key, so the file
/// format is unchanged for every existing deployment.
#[test]
fn a_class_less_mark_serialises_without_the_new_field() {
    let tmp = pool(&["alpha"]);
    mark_bad(tmp.path(), "zai", "alpha", "x", Some(10)).unwrap();
    let body = std::fs::read_to_string(marks_path(tmp.path(), "zai")).unwrap();
    assert!(!body.contains("modelClass"), "{body}");
    mark_bad_for_class(tmp.path(), "zai", "alpha", "x", Some(10), Some("glm-5")).unwrap();
    let body = std::fs::read_to_string(marks_path(tmp.path(), "zai")).unwrap();
    assert!(body.contains("\"modelClass\": \"glm-5\""), "{body}");
}

/// Each class-scoped mark is its own entry with its own horizon, and an
/// account-wide mark coexists with them rather than replacing them.
#[test]
fn class_scoped_marks_coexist_and_age_out_independently() {
    let tmp = pool(&["alpha"]);
    mark_bad_for_class(tmp.path(), "zai", "alpha", "flash", Some(60), Some("glm-5.3-flash"))
        .unwrap();
    mark_bad_for_class(tmp.path(), "zai", "alpha", "pro", Some(7200), Some("glm-5")).unwrap();
    mark_bad(tmp.path(), "zai", "alpha", "account wide", Some(30)).unwrap();
    let marks = read_marks(tmp.path(), "zai").unwrap();
    assert_eq!(marks.len(), 3, "{marks:?}");

    let now = epoch_now();
    // After the account-wide and flash horizons pass, only `glm-5` is blocked.
    let later = now + 120;
    assert!(!is_bad_for_class(tmp.path(), "zai", "alpha", Some("glm-5.3-flash"), later).unwrap());
    assert!(is_bad_for_class(tmp.path(), "zai", "alpha", Some("glm-5"), later).unwrap());
}

/// An account-wide mark is the stronger statement, so a class-scoped read
/// surfaces it (it is what an operator has to clear) rather than the class's.
#[test]
fn an_account_wide_mark_is_reported_ahead_of_a_class_scoped_one() {
    let tmp = pool(&["alpha"]);
    mark_bad_for_class(tmp.path(), "zai", "alpha", "flash only", Some(3600), Some("glm-5"))
        .unwrap();
    mark_bad(tmp.path(), "zai", "alpha", "whole account", Some(3600)).unwrap();
    let mark = active_for(tmp.path(), "zai", "alpha", Some("glm-5"), epoch_now()).unwrap();
    assert_eq!(mark.reason, "whole account");
    assert_eq!(mark.model_class, None);
    assert_eq!(mark.class_suffix(), "");
}

/// Unblocking one class leaves the other marks alone; unblocking with no
/// class clears everything.
#[test]
fn unmark_narrows_by_class_and_clears_everything_without_one() {
    let tmp = pool(&["alpha"]);
    mark_bad_for_class(tmp.path(), "zai", "alpha", "flash", Some(3600), Some("glm-5.3-flash"))
        .unwrap();
    mark_bad_for_class(tmp.path(), "zai", "alpha", "pro", Some(3600), Some("glm-5")).unwrap();

    unmark_for_class(tmp.path(), "zai", "alpha", Some("glm-5.3-flash")).unwrap();
    let marks = read_marks(tmp.path(), "zai").unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].model_class.as_deref(), Some("glm-5"));

    // Clearing a class with no mark is an error naming the class.
    let err = unmark_for_class(tmp.path(), "zai", "alpha", Some("glm-5.3-flash")).unwrap_err();
    assert!(err.contains("glm-5.3-flash"), "{err}");

    unmark(tmp.path(), "zai", "alpha").unwrap();
    assert_eq!(read_marks(tmp.path(), "zai").unwrap(), Vec::new());
}

/// `remove` still forgets every mark for the account, class-scoped included,
/// so a name re-registered later does not inherit a stale class mark.
#[test]
fn removing_an_account_forgets_its_class_scoped_marks_too() {
    let tmp = pool(&["alpha"]);
    mark_bad_for_class(tmp.path(), "zai", "alpha", "flash", Some(3600), Some("glm-5.3-flash"))
        .unwrap();
    crate::api_keys_pool::registry::remove(tmp.path(), "zai", "alpha").unwrap();
    assert_eq!(read_marks(tmp.path(), "zai").unwrap(), Vec::new());
}

/// A class the caller cannot have meant is refused, never silently widened
/// into an account-wide mark.
#[test]
fn an_unusable_model_class_is_refused_rather_than_widened() {
    let tmp = pool(&["alpha"]);
    for junk in ["", "   ", "glm 5 flash", "\"glm-5\"", &"g".repeat(80)] {
        let err =
            mark_bad_for_class(tmp.path(), "zai", "alpha", "x", Some(10), Some(junk)).unwrap_err();
        assert!(err.contains("model class"), "{junk:?}: {err}");
    }
    assert_eq!(read_marks(tmp.path(), "zai").unwrap(), Vec::new());
}

#[test]
fn normalize_model_class_lowercases_trims_and_drops_the_effort_suffix() {
    assert_eq!(normalize_model_class(" GLM-5.3-Flash "), Some("glm-5.3-flash".to_string()));
    assert_eq!(normalize_model_class("glm-5.3-flash#high"), Some("glm-5.3-flash".to_string()));
    assert_eq!(
        normalize_model_class("anthropic/claude-4"),
        Some("anthropic/claude-4".to_string())
    );
    assert_eq!(normalize_model_class(""), None);
    assert_eq!(normalize_model_class("#high"), None);
    assert_eq!(normalize_model_class("has space"), None);
    assert_eq!(normalize_model_class("tab\tsep"), None);
}

// ---------------------------------------------------------------------------
// Releases (#16597): what lets an automatic mark go, and what keeps it gone.
// ---------------------------------------------------------------------------

const T0: u64 = 1_800_000_000;

/// An automatic mark on `name`, seen at `seen`, as the launch-log ingest
/// writes it: an exhaustion held for an hour.
fn automatic(root: &Path, name: &str, class: Option<&str>, seen: u64) -> BadMark {
    let _clock = test_clock::pin(seen);
    match escalate_bad_for_class(
        root,
        "zai",
        name,
        "exhausted (classified from the launch log; default cooldown)",
        Some(3600),
        class,
        seen,
    )
    .unwrap()
    {
        MarkWrite::Written(mark) => mark,
        other => panic!("a fresh signal must be written, got {other:?}"),
    }
}

fn released(root: &Path) -> Vec<Release> {
    read_releases(root, "zai").unwrap()
}

#[test]
fn a_failure_holds_like_a_mark_and_a_success_speaks_for_its_class_and_the_account() {
    // A failure: an account-wide one holds every class, a class-scoped one
    // holds its own class and still answers the account-wide question.
    assert!(failure_covers(None, Some("glm-5.3-flash")));
    assert!(failure_covers(None, None));
    assert!(failure_covers(Some("glm-5.3-flash"), Some("glm-5.3-flash")));
    assert!(failure_covers(Some("glm-5.3-flash"), None));
    assert!(!failure_covers(Some("glm-5.3-flash"), Some("glm-5")));

    // A success: on its own class, on the account as a whole when it ran on
    // a known class — and never on another class, or on a named class when
    // the launch names none.
    assert!(recovery_covers(None, None));
    assert!(!recovery_covers(None, Some("glm-5.3-flash")));
    assert!(recovery_covers(Some("glm-5.3-flash"), None));
    assert!(recovery_covers(Some("glm-5.3-flash"), Some("glm-5.3-flash")));
    assert!(!recovery_covers(Some("glm-5.3-flash"), Some("glm-5")));
}

#[test]
fn a_success_releases_the_automatic_marks_it_proves_over_and_records_the_release() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    // An account-wide mark covers every later class-scoped signal, so the
    // class marks are written first.
    let flash = automatic(root, "alpha", Some("glm-5.3-flash"), T0);
    clock.set(T0 + 20);
    let pro = automatic(root, "alpha", Some("glm-5"), T0 + 20);
    clock.set(T0 + 30);
    let wide = automatic(root, "alpha", None, T0 + 30);
    // An operator's hold is not evidence, and is never proved over.
    let hold =
        mark_bad_for_class(root, "zai", "alpha", "operator hold", Some(3600), Some("glm-5.4"))
            .unwrap();
    assert!(!releases_path(root, "zai").exists());

    // A request on `glm-5.3-flash` admitted at T0+35: it proves over its own
    // class's mark and the account-wide one, both seen before it. The other
    // class's mark is another class's, and the operator's hold is not the
    // provider's to clear.
    clock.set(T0 + 40);
    assert_eq!(
        release_for_class(root, "zai", "alpha", Some("glm-5.3-flash"), T0 + 35),
        Ok(ReleaseOutcome::Cleared(vec![wide, flash]))
    );
    assert_eq!(
        read_marks(root, "zai").unwrap(),
        vec![pro.clone(), hold.clone()],
        "only the marks the success proves over are gone"
    );
    assert_eq!(
        released(root),
        vec![Release {
            name: "alpha".into(),
            model_class: Some("glm-5.3-flash".into()),
            released_at: T0 + 35,
        }]
    );
}

#[test]
fn a_success_the_provider_admitted_before_the_mark_proves_nothing() {
    let _clock = test_clock::pin(T0 + 100);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    let mark = automatic(root, "alpha", None, T0);
    let release = |at| release_for_class(root, "zai", "alpha", None, at);

    // An already-running request, admitted before the refusal and finishing
    // after it, is not recovery evidence.
    assert_eq!(release(T0 - 5), Ok(ReleaseOutcome::Outlived));
    // Nor is one admitted in the same second: the refusal wins, as it does on
    // the fleet's exchange.
    assert_eq!(release(T0), Ok(ReleaseOutcome::Outlived));
    assert_eq!(active_for(root, "zai", "alpha", None, T0 + 100), Some(mark.clone()));
    assert!(!releases_path(root, "zai").exists(), "nothing was written");

    assert_eq!(release(T0 + 1), Ok(ReleaseOutcome::Cleared(vec![mark])));
    // With nothing left to prove over, a release finds nothing.
    assert_eq!(release(T0 + 2), Ok(ReleaseOutcome::Unmarked));
}

#[test]
fn an_unknown_class_releases_only_the_account_and_another_class_nothing() {
    let _clock = test_clock::pin(T0 + 100);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    let flash = automatic(root, "alpha", Some("glm-5.3-flash"), T0);
    let pro = automatic(root, "alpha", Some("glm-5"), T0);

    // An unrelated success, on another class of the same account.
    assert_eq!(
        release_for_class(root, "zai", "alpha", Some("glm-5.4"), T0 + 1),
        Ok(ReleaseOutcome::Unmarked)
    );
    assert!(!releases_path(root, "zai").exists());
    assert_eq!(read_marks(root, "zai").unwrap(), vec![pro.clone(), flash.clone()]);

    // A success with no known class cannot vouch for a named one.
    assert_eq!(
        release_for_class(root, "zai", "alpha", None, T0 + 1),
        Ok(ReleaseOutcome::Unmarked)
    );

    // Its own class can.
    assert_eq!(
        release_for_class(root, "zai", "alpha", Some("Glm-5.3-Flash#high"), T0 + 1),
        Ok(ReleaseOutcome::Cleared(vec![flash])),
        "the class is normalized the way a mark's is"
    );
    assert_eq!(read_marks(root, "zai").unwrap(), vec![pro]);
}

#[test]
fn evidence_seen_before_a_release_is_refused_and_newer_evidence_is_written() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    let class = Some("glm-5.3-flash");
    automatic(root, "alpha", class, T0);
    clock.set(T0 + 30);
    release_for_class(root, "zai", "alpha", class, T0 + 30).unwrap();

    // #16597's delayed failure: the exit-time pass re-reads the same launch
    // log after the key was released. The evidence keeps its original place.
    clock.set(T0 + 40);
    let replay = escalate_bad_until_for_class(root, "zai", "alpha", "x", T0 + 3600, class, T0);
    assert!(
        matches!(
            replay,
            Ok(MarkWrite::Superseded(ref release)) if release.released_at == T0 + 30
        ),
        "{replay:?}"
    );
    assert!(active_for(root, "zai", "alpha", class, T0 + 40).is_none());

    // A refusal the provider gives after the release is fresh evidence.
    let fresh =
        escalate_bad_until_for_class(root, "zai", "alpha", "x", T0 + 640, class, T0 + 40).unwrap();
    assert!(matches!(fresh, MarkWrite::Written(ref mark) if mark.observed_at == Some(T0 + 40)));
    assert_eq!(
        active_for(root, "zai", "alpha", class, T0 + 40).map(|m| m.resets_at),
        Some(Some(T0 + 640))
    );
}

#[test]
fn only_an_automatic_mark_carries_when_it_was_seen() {
    let _clock = test_clock::pin(T0);
    let tmp = pool(&["alpha", "beta"]);
    let root = tmp.path();
    let hold = mark_bad_for_class(root, "zai", "alpha", "hold", Some(3600), None).unwrap();
    assert_eq!(hold.observed_at, None);
    assert!(!hold.is_automatic());
    let body = std::fs::read_to_string(marks_path(root, "zai")).unwrap();
    assert!(!body.contains("observedAt"), "an operator's mark is unchanged: {body}");

    let mark = automatic(root, "beta", None, T0);
    assert_eq!(mark.observed_at, Some(T0));
    assert!(mark.is_automatic());
    // A file from before the field existed still reads, as operator marks.
    std::fs::write(
        marks_path(root, "zai"),
        format!("[{{\"name\":\"alpha\",\"reason\":\"old\",\"markedAt\":{T0},\"resetsAt\":null}}]"),
    )
    .unwrap();
    assert_eq!(read_marks(root, "zai").unwrap()[0].observed_at, None);
}

#[test]
fn unblock_records_a_release_so_stale_evidence_cannot_bring_the_mark_back() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    automatic(root, "alpha", Some("glm-5.3-flash"), T0);
    automatic(root, "alpha", None, T0);

    // Unblocking one class releases that class only.
    clock.set(T0 + 5);
    unmark_for_class(root, "zai", "alpha", Some("glm-5.3-flash")).unwrap();
    assert_eq!(
        released(root),
        vec![Release {
            name: "alpha".into(),
            model_class: Some("glm-5.3-flash".into()),
            released_at: T0 + 5,
        }]
    );
    let stale = |class| escalate_bad_for_class(root, "zai", "alpha", "x", Some(600), class, T0);
    assert!(matches!(stale(Some("glm-5.3-flash")), Ok(MarkWrite::Superseded(_))));
    // The class speaks for the account (a class working is the account
    // working), so the account-wide evidence seen before the unblock is
    // refused as well. The account-wide mark itself was not unblocked.
    assert!(matches!(stale(None), Ok(MarkWrite::Superseded(_))));
    assert!(active_for(root, "zai", "alpha", None, T0 + 5).is_some());

    // An unqualified unblock releases every scope it cleared and the account.
    clock.set(T0 + 6);
    unmark(root, "zai", "alpha").unwrap();
    assert_eq!(
        released(root),
        vec![
            Release {
                name: "alpha".into(),
                model_class: None,
                released_at: T0 + 6,
            },
            Release {
                name: "alpha".into(),
                model_class: Some("glm-5.3-flash".into()),
                released_at: T0 + 5,
            },
        ]
    );
    assert!(matches!(stale(None), Ok(MarkWrite::Superseded(_))));
    assert!(matches!(stale(Some("glm-5.3-flash")), Ok(MarkWrite::Superseded(_))));
    // What the provider says after the unblock is still marked.
    clock.set(T0 + 7);
    assert!(matches!(
        escalate_bad_for_class(root, "zai", "alpha", "x", Some(600), None, T0 + 7),
        Ok(MarkWrite::Written(_))
    ));
}

#[test]
fn removing_an_account_forgets_its_releases_too() {
    let _clock = test_clock::pin(T0 + 10);
    let tmp = pool(&["alpha", "beta"]);
    let root = tmp.path();
    automatic(root, "alpha", None, T0);
    release_for_class(root, "zai", "alpha", None, T0 + 10).unwrap();
    automatic(root, "beta", None, T0);
    release_for_class(root, "zai", "beta", None, T0 + 10).unwrap();
    assert_eq!(released(root).len(), 2);

    crate::api_keys_pool::registry::remove(root, "zai", "alpha").unwrap();
    assert_eq!(released(root).len(), 1);
    assert_eq!(released(root)[0].name, "beta");
}

#[test]
fn an_unusable_releases_file_never_frees_anything_and_is_never_clobbered() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha", "beta"]);
    let root = tmp.path();
    automatic(root, "alpha", Some("glm-5.3-flash"), T0);
    clock.set(T0 + 1);
    automatic(root, "alpha", None, T0 + 1);
    // One release, so there is a file to damage.
    clock.set(T0 + 50);
    release_for_class(root, "zai", "alpha", Some("glm-5.3-flash"), T0 + 10).unwrap();
    assert_eq!(released(root).len(), 1);
    // A fresh account-wide refusal.
    clock.set(T0 + 60);
    let mark = automatic(root, "alpha", None, T0 + 60);
    clock.set(T0 + 200);

    for torn in ["", "[{\"name\":\"alpha\",", "{}"] {
        std::fs::write(releases_path(root, "zai"), torn).unwrap();
        let err = read_releases(root, "zai").unwrap_err();
        assert!(err.contains("releases"), "{err}");

        // A writer that would rewrite it refuses, and releases nothing.
        assert!(release_for_class(root, "zai", "alpha", None, T0 + 150).is_err());
        assert!(unmark(root, "zai", "alpha").is_err());
        assert_eq!(read_marks(root, "zai").unwrap(), vec![mark.clone()]);
        // Unknown releases never let evidence go: a mark is still written.
        assert!(matches!(
            escalate_bad_for_class(root, "zai", "beta", "x", Some(600), None, T0 + 200),
            Ok(MarkWrite::Written(_))
        ));
        assert!(active_for(root, "zai", "beta", None, T0 + 200).is_some());
        // Back to the one account-wide mark for the next body.
        std::fs::write(
            marks_path(root, "zai"),
            serde_json::to_string(&vec![mark.clone()]).unwrap(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(releases_path(root, "zai")).unwrap(),
            torn,
            "file was clobbered"
        );
    }
}

#[test]
fn an_absent_releases_file_is_simply_no_releases() {
    let tmp = pool(&["alpha"]);
    assert_eq!(read_releases(tmp.path(), "zai").unwrap(), Vec::new());
    assert_eq!(
        release_for_class(tmp.path(), "zai", "alpha", None, T0),
        Ok(ReleaseOutcome::Unmarked)
    );
}

/// #16597: an automatic refusal that replaces an operator's timed hold does
/// not take the hold's deadline with it when a success proves the automatic
/// mark over.
#[test]
fn a_recovery_gives_back_the_operators_hold_an_automatic_mark_replaced() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    let hold = mark_bad_for_class(root, "zai", "alpha", "operator hold", Some(40), None).unwrap();
    clock.set(T0 + 1);
    let auto =
        match escalate_bad_for_class(root, "zai", "alpha", "rate-limited", Some(60), None, T0 + 1)
            .unwrap()
        {
            MarkWrite::Written(mark) => mark,
            other => panic!("{other:?}"),
        };
    assert_eq!(auto.operator.as_deref(), Some(&hold));
    clock.set(T0 + 10);
    assert!(matches!(
        release_for_class(root, "zai", "alpha", None, T0 + 10),
        Ok(ReleaseOutcome::Cleared(_))
    ));
    assert_eq!(read_marks(root, "zai").unwrap(), vec![hold.clone()]);
    assert!(active_mark(root, "zai", "alpha", T0 + 39)
        .unwrap()
        .is_some());
    assert!(active_mark(root, "zai", "alpha", T0 + 41)
        .unwrap()
        .is_none());
}

/// #16597: a refusal an active mark already covers still moves the mark's
/// instant forward, so a success seen between the two refusals cannot clear it.
#[test]
fn a_covered_refusal_keeps_the_latest_instant_it_was_seen() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    automatic(root, "alpha", None, T0);
    clock.set(T0 + 5);
    let refreshed =
        match escalate_bad_for_class(root, "zai", "alpha", "exhausted", Some(3600), None, T0 + 5)
            .unwrap()
        {
            MarkWrite::Written(mark) => mark,
            other => panic!("{other:?}"),
        };
    assert_eq!(refreshed.observed_at, Some(T0 + 5));
    // A delayed success seen at T0+2 proves nothing about the refusal at T0+5.
    assert_eq!(
        release_for_class(root, "zai", "alpha", None, T0 + 2),
        Ok(ReleaseOutcome::Outlived)
    );
    assert_eq!(read_marks(root, "zai").unwrap().len(), 1);
}

#[test]
fn a_class_refusal_under_an_account_hold_has_independent_evidence() {
    let clock = test_clock::pin(T0);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    let account = automatic(root, "alpha", None, T0);

    clock.set(T0 + 20);
    let class = escalate_bad_until_for_class(
        root,
        "zai",
        "alpha",
        "rate-limited",
        T0 + 80,
        Some("model-a"),
        T0 + 20,
    )
    .unwrap();
    let MarkWrite::Written(class) = class else {
        panic!("expected a distinct class mark, got {class:?}");
    };
    assert_eq!(class.model_class.as_deref(), Some("model-a"));
    assert_eq!(class.resets_at, Some(T0 + 80));
    assert_eq!(class.observed_at, Some(T0 + 20));
    assert_eq!(
        release_for_class(root, "zai", "alpha", Some("model-b"), T0 + 10),
        Ok(ReleaseOutcome::Cleared(vec![account])),
    );
    assert_eq!(active_for(root, "zai", "alpha", Some("model-a"), T0 + 20), Some(class));
    assert!(active_for(root, "zai", "alpha", Some("model-b"), T0 + 20).is_none());
}

#[test]
fn a_delayed_longer_refusal_preserves_the_newer_observation() {
    let _clock = test_clock::pin(T0 + 20);
    let tmp = pool(&["alpha"]);
    let root = tmp.path();
    let class = Some("model-a");
    escalate_bad_until_for_class(root, "zai", "alpha", "rate-limited", T0 + 80, class, T0 + 20)
        .unwrap();
    let MarkWrite::Written(merged) =
        escalate_bad_until_for_class(root, "zai", "alpha", "exhausted", T0 + 3600, class, T0)
            .unwrap()
    else {
        panic!("expected the longer deadline to extend the hold");
    };
    assert_eq!(merged.resets_at, Some(T0 + 3600));
    assert_eq!(merged.observed_at, Some(T0 + 20));
    assert_eq!(
        release_for_class(root, "zai", "alpha", class, T0 + 10),
        Ok(ReleaseOutcome::Outlived)
    );
    assert_eq!(active_for(root, "zai", "alpha", class, T0 + 20), Some(merged));
}
