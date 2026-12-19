//! The per-head bound's release (#15967): which hold stands, and the CI
//! fingerprint cache. The forge half (`release_holds`) is covered by its pure
//! pieces; its reads and writes go through the same `Gh` facade `lease pr`
//! tests drive.

use super::*;

fn comment(id: u64, body: &str, at: &str) -> Value {
    serde_json::json!({"id": id, "updated_at": at, "body": body})
}

fn hold_body(head: &str, ci: &str, released: Option<&str>) -> String {
    let hold = Hold {
        head: head.into(),
        ci: ci.into(),
        count: 3,
        role: backstop::PassRole::Judge,
        label_applied: true,
        released: released.map(str::to_string),
    };
    format!("Operator reason: decision — …\n{}\nprose", backstop::hold_marker(&hold))
}

const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";

#[test]
fn the_newest_unreleased_hold_record_is_the_one_that_stands() {
    let comments = [
        comment(10, "an ordinary comment", "2026-11-29T10:00:00Z"),
        comment(11, &hold_body(HEAD, "p1:abc", None), "2026-11-29T10:01:00Z"),
    ];
    let (id, hold, began) = standing(&comments).unwrap();
    assert_eq!((id, hold.head.as_str(), hold.ci.as_str()), (11, HEAD, "p1:abc"));
    assert_eq!(began.to_rfc3339(), "2026-11-29T10:01:00+00:00");

    // A newer record that was released supersedes the older unreleased one.
    let comments = [
        comment(11, &hold_body(HEAD, "p1:abc", None), "2026-11-29T10:01:00Z"),
        comment(12, &hold_body(HEAD, "p0:abc", Some("new-head")), "2026-11-29T11:00:00Z"),
    ];
    assert!(standing(&comments).is_none());

    // The newest record wins whichever order the listing has.
    let comments = [
        comment(12, &hold_body(OTHER, "p0:abc", Some("ci-changed")), "2026-11-29T11:00:00Z"),
        comment(11, &hold_body(HEAD, "p1:abc", None), "2026-11-29T10:01:00Z"),
        comment(13, &hold_body(HEAD, "p1:def", None), "2026-11-29T12:00:00Z"),
    ];
    assert_eq!(standing(&comments).unwrap().0, 13);

    // Someone else's hold: a `loom:operator` PR with no record, a record
    // missing its stamp, or a non-record body.
    assert!(standing(&[comment(
        20,
        "Operator reason: decision — by hand",
        "2026-11-29T10:00:00Z"
    )])
    .is_none());
    assert!(standing(&[]).is_none());
    assert!(
        standing(&[serde_json::json!({"id": 21, "body": hold_body(HEAD, "p1:abc", None)})])
            .is_none()
    );
}

#[test]
fn a_standing_hold_releases_on_a_new_head_or_a_changed_fingerprint() {
    let comments = [comment(
        11,
        &hold_body(HEAD, "p1:abc", None),
        "2026-11-29T10:01:00Z",
    )];
    let (_, hold, _) = standing(&comments).unwrap();
    let fp = |p: &str| backstop::HeadCi {
        fingerprint: p.into(),
        pending: false,
        failing: Vec::new(),
    };
    // Same head, same CI (or CI unreadable now): nothing.
    assert!(backstop::hold_release(&hold, HEAD, Some("p1:abc")).is_none());
    assert!(backstop::hold_release(&hold, HEAD, None).is_none());
    // The push, or CI that concluded / failed differently: one more look.
    assert_eq!(backstop::hold_release(&hold, OTHER, None), Some(HoldRelease::NewHead));
    assert_eq!(
        backstop::hold_release(&hold, HEAD, Some("p0:abc")),
        Some(HoldRelease::CiChanged)
    );
    assert_eq!(
        backstop::hold_release(
            &hold,
            &HEAD.to_ascii_uppercase(),
            Some(fp("p1:ffff").fingerprint.as_str())
        ),
        Some(HoldRelease::CiChanged)
    );
}

#[test]
fn a_fingerprint_is_cached_per_head_for_its_ttl_and_pruned() {
    let now = Instant::now();
    let mut cache = CiCache::new();
    assert_eq!(cached_ci(&cache, "o/r", HEAD, now), None, "nothing cached yet");
    let ci = backstop::HeadCi {
        fingerprint: "p0:abc".into(),
        pending: false,
        failing: vec!["nodes=failure".into()],
    };
    cache_ci(&mut cache, "o/r", &HEAD.to_ascii_uppercase(), Some(ci.clone()), now);
    assert_eq!(cached_ci(&cache, "o/r", HEAD, now), Some(Some(ci.clone())));
    // Another repo's head, and an expired entry, read as absent.
    assert_eq!(cached_ci(&cache, "x/y", HEAD, now), None);
    assert_eq!(cached_ci(&cache, "o/r", HEAD, now + HOLD_CI_TTL), None);
    // An unreadable answer is cached too (the next tick does not re-read).
    cache_ci(&mut cache, "o/r", OTHER, None, now);
    assert_eq!(cached_ci(&cache, "o/r", OTHER, now), Some(None));
    // Inserting prunes what is past its TTL.
    cache_ci(&mut cache, "o/r", OTHER, Some(ci), now + HOLD_CI_TTL + Duration::from_secs(1));
    assert_eq!(cache.len(), 1);
    assert!(cache.contains_key(&(String::from("o/r"), OTHER.to_string())));
}

/// The shape `release_holds` runs on a cache miss: look the head up, read CI,
/// store it. The lookup must not still hold the cache's lock when the store
/// runs (it did, through a guard living in a `match` scrutinee, and the work
/// finder's thread deadlocked on itself). Run on its own thread so a
/// regression fails the test instead of hanging the suite.
#[test]
fn a_cache_miss_stores_its_read_without_deadlocking() {
    const SLUG: &str = "deadlock/regression";
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let now = Instant::now();
        let read = match lookup_ci(SLUG, HEAD, now) {
            Some(ci) => ci,
            None => {
                let ci: Option<HeadCi> = None;
                store_ci(SLUG, HEAD, ci.clone(), now);
                ci
            }
        };
        let _ = done.send((read, lookup_ci(SLUG, HEAD, now)));
    });
    let (read, cached) = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("a miss that stores its read must not block on the cache it just looked up");
    assert_eq!(read, None);
    assert_eq!(cached, Some(None), "the read is cached, as unreadable here");
}
