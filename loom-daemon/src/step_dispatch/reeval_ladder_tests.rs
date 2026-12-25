//! #11900: the Champion re-evaluation ladder on the forge.

use super::*;
use chrono::TimeZone;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap()
}

#[test]
fn the_ladder_runs_from_1h_to_7d() {
    // #12513 (operator ruling): 1, 1, 1, 2, 4, 8, 24, 48, 96 h, then 7 d.
    let hours: Vec<u64> = (0..12).map(|r| rung_delay(r).as_secs() / 3600).collect();
    assert_eq!(hours, vec![1, 1, 1, 2, 4, 8, 24, 48, 96, 168, 168, 168]);
    assert_eq!(FIRST_RUNG, Duration::from_secs(3600));
}

#[test]
fn the_cap_holds_at_7d_for_high_rungs() {
    for rung in [9, 10, 16, 31, 32, 1000, u32::MAX] {
        assert_eq!(rung_delay(rung), LAST_RUNG, "rung {rung}");
    }
    assert_eq!(LAST_RUNG, Duration::from_secs(7 * 24 * 3600));
    // A high rung's 7 d marker is honoured, not read as stale.
    let r = Reeval {
        step: StepRole::ChampionMerge,
        rung: 40,
        next: t0() + chrono::Duration::days(7),
        observation: None,
        head: None,
    };
    assert_eq!(r.due_at(t0()), r.next);
}

/// #16798 (2AMLogic/loom): a PR's rung is written against a head and holds
/// only while the PR is at it. The merge-risk PR was held at `bdd091e26`, approved
/// again at `79219f91a` and released by the operator, and sat on rung 7 for
/// another 16 h because nothing told the ladder the head had moved.
#[test]
fn a_pr_rung_binds_only_at_the_head_it_was_written_at() {
    let written = "bdd091e260b59ff9a246355cb44eaf24b40d2908";
    let moved = "79219f91aa6cc9b41d3bb79a619789a655248539";
    let rung = Reeval {
        step: StepRole::ChampionMerge,
        rung: 7,
        next: t0() + chrono::Duration::hours(48),
        observation: None,
        head: Some(written.into()),
    };
    assert!(rung.binds_at(Some(written)), "the head it was written at: held");
    assert!(
        rung.binds_at(Some(&written[..12])),
        "an abbreviated live head matches by prefix"
    );
    assert!(
        rung.binds_at(Some(&written.to_ascii_uppercase())),
        "case-insensitive, like every SHA compare"
    );
    assert!(!rung.binds_at(Some(moved)), "another head: the rung does not hold it");
    assert!(rung.binds_at(None), "an unreadable head fails closed: held");
    // A rung with no head (an issue's, or one written before #16798) keeps
    // the time-only rule at every head.
    let legacy = Reeval {
        head: None,
        ..rung.clone()
    };
    assert!(legacy.binds_at(Some(moved)));
    assert!(legacy.binds_at(None));
    // A malformed stamped head is never read as "another head".
    assert!(Reeval {
        head: Some("nonsense".into()),
        ..rung.clone()
    }
    .binds_at(Some(moved)));
}

/// #16798: the head rides the marker, so every host reads the same rung; a
/// value that is not a SHA is left out rather than written into a body.
#[test]
fn the_head_rides_the_marker() {
    let r = Reeval {
        step: StepRole::ChampionMerge,
        rung: 3,
        next: t0(),
        observation: None,
        head: Some("a997bad5b1dd0aff89ab2f5b064ee26b376ea532".into()),
    };
    let line = render(&r);
    assert_eq!(
        line,
        "<!-- loom:reeval step=champion_merge rung=3 next=2026-10-14T12:00:00Z \
         head=a997bad5b1dd0aff89ab2f5b064ee26b376ea532 -->"
    );
    assert_eq!(parse(&line), vec![r]);
    // A marker written before #16798 parses as before, with no head.
    assert_eq!(
        parse("<!-- loom:reeval step=champion_merge rung=7 next=2026-10-14T12:00:00Z -->"),
        vec![Reeval {
            step: StepRole::ChampionMerge,
            rung: 7,
            next: t0(),
            observation: None,
            head: None
        }]
    );
    for junk in [
        "",
        "abc",
        "not-a-sha; rm -rf /",
        "a997bad5b1dd0aff89ab2f5b064ee26b376ea532f",
    ] {
        let (body, rec) = advance("", StepRole::ChampionMerge, t0(), Some(junk), None);
        assert_eq!(rec.head, None, "{junk:?} is no head");
        assert!(!body.contains("head="), "{junk:?} stays out of the marker");
    }
    let (_, rec) = advance("", StepRole::ChampionMerge, t0(), None, None);
    assert_eq!(rec.head, None);
}

/// #17697: an ordinary merge's rung names the release it evaluated by the
/// trusted thread around it. The field rides the marker; a marker written
/// before it, and a thread not read, each settle nothing on their own.
#[test]
fn the_release_thread_rides_the_marker() {
    let seen = HoldObservation {
        release: 1,
        reviews: None,
        inputs: Some(3),
        thread: Some(4),
    };
    let line = render(&Reeval {
        step: StepRole::ChampionMerge,
        rung: 2,
        next: t0(),
        head: Some("a997bad5b1dd0aff89ab2f5b064ee26b376ea532".into()),
        observation: Some(seen),
    });
    assert_eq!(
        line,
        format!(
            "<!-- loom:reeval step=champion_merge rung=2 next=2026-10-14T12:00:00Z \
             head=a997bad5b1dd0aff89ab2f5b064ee26b376ea532 \
             release=0000000000000001 {INPUTS_KEY}=0000000000000003 \
             thread=0000000000000004 -->"
        )
    );
    assert_eq!(parse(&line)[0].observation, Some(seen));
    // A marker written before #17697 reads as one whose thread was not read.
    let before = parse(&line.replace(" thread=0000000000000004", ""))[0]
        .observation
        .unwrap();
    assert_eq!(before.thread, None);
    assert!(!seen.changed_since(Some(seen)), "the same release");
    assert!(
        seen.changed_since(Some(HoldObservation {
            thread: Some(5),
            ..seen
        })),
        "a new thread is a new release"
    );
    assert!(
        !seen.changed_since(Some(before)),
        "nothing is concluded from a thread one side did not read"
    );
    assert!(!before.changed_since(Some(seen)));
    // A malformed value is left out, not read as another release.
    let junk = parse(&line.replace("thread=0000000000000004", "thread=not-a-number"))[0]
        .observation
        .unwrap();
    assert_eq!(junk, before);
}

/// #12513: a marker written under the old 6 h-doubling ladder (rung 3 was
/// 48 h; a `next` 4 d away) is further off than the new rung 3 delay (2 h),
/// so it is due now, and the Champion's next verdict writes one on the new
/// ladder, which is honoured: the rule fires once.
#[test]
fn a_marker_from_the_old_ladder_is_due_now_once() {
    let now = t0();
    let old = format!(
        "Body.\n\n{}",
        render(&Reeval {
            step: StepRole::ChampionMerge,
            rung: 3,
            next: now + chrono::Duration::days(4),
            observation: None,
            head: None,
        })
    );
    assert_eq!(due(&old, StepRole::ChampionMerge, now), Some(now));
    let mut cooldowns = crate::step_dispatch::outcome_ledger::StepCooldowns::default();
    cooldowns.insert(9, StepRole::ChampionMerge, due(&old, StepRole::ChampionMerge, now).unwrap());
    assert!(!cooldowns.is_cooling(9, StepRole::ChampionMerge, now), "drawable this tick");

    let (rewritten, rec) = advance(&old, StepRole::ChampionMerge, now, None, None);
    assert_eq!(rec.rung, 4);
    assert_eq!(rec.next, now + chrono::Duration::hours(4));
    assert_eq!(due(&rewritten, StepRole::ChampionMerge, now), Some(rec.next));
    let later = now + chrono::Duration::hours(1);
    assert_eq!(
        due(&rewritten, StepRole::ChampionMerge, later),
        Some(rec.next),
        "still honoured"
    );
}

#[test]
fn a_marker_within_its_rung_delay_is_honoured() {
    let now = t0();
    let body = render(&Reeval {
        step: StepRole::ChampionPromote,
        rung: 0,
        next: now + chrono::Duration::minutes(30),
        observation: None,
        head: None,
    });
    assert_eq!(
        due(&body, StepRole::ChampionPromote, now),
        Some(now + chrono::Duration::minutes(30))
    );
    // Clock skew between hosts: a rung-0 marker up to SKEW_GRACE past 1 h
    // stands; past it, it is from an older ladder.
    let skewed = Reeval {
        step: StepRole::ChampionPromote,
        rung: 0,
        next: now + chrono::Duration::minutes(64),
        observation: None,
        head: None,
    };
    assert_eq!(skewed.due_at(now), skewed.next);
    let stale = Reeval {
        next: now + chrono::Duration::minutes(66),
        ..skewed
    };
    assert_eq!(stale.due_at(now), now);
    // A lapsed marker is just lapsed.
    let lapsed = Reeval {
        next: now - chrono::Duration::hours(3),
        ..stale
    };
    assert_eq!(lapsed.due_at(now), lapsed.next);
}

#[test]
fn advance_appends_then_climbs_and_leaves_the_park_record_alone() {
    let park =
        "<!-- loom:park Blocked by: (unstated) by=champion reason=\"champion merge-risk hold\" -->";
    let body = format!("Fixes the thing.\n\n{park}\n");
    let (b1, r1) = advance(&body, StepRole::ChampionMerge, t0(), None, None);
    assert_eq!(r1.rung, 0);
    assert_eq!(r1.next, t0() + chrono::Duration::hours(1));
    assert!(b1.contains(park), "{b1}");
    assert_eq!(crate::park_record::parse(&b1), crate::park_record::parse(&body));
    assert_eq!(due(&b1, StepRole::ChampionMerge, t0()), Some(r1.next));
    assert_eq!(due(&b1, StepRole::ChampionPromote, t0()), None);

    let later = t0() + chrono::Duration::hours(7);
    let (b2, r2) = advance(&b1, StepRole::ChampionMerge, later, None, None);
    assert_eq!(r2.rung, 1);
    assert_eq!(r2.next, later + chrono::Duration::hours(1));
    assert_eq!(parse(&b2).len(), 1, "one record, replaced in place");
    assert!(b2.starts_with("Fixes the thing."));
}

#[test]
fn render_and_parse_round_trip_and_garbage_is_ignored() {
    let r = Reeval {
        step: StepRole::ChampionPromote,
        rung: 3,
        next: t0(),
        observation: None,
        head: None,
    };
    let line = render(&r);
    assert_eq!(
        line,
        "<!-- loom:reeval step=champion_promote rung=3 next=2026-10-14T12:00:00Z -->"
    );
    assert_eq!(parse(&line), vec![r]);
    assert!(parse("<!-- loom:reeval step=nope rung=1 next=2026-10-14T12:00:00Z -->").is_empty());
    assert!(parse("<!-- loom:reeval step=judge rung=x -->").is_empty());
}

#[test]
fn strip_removes_only_the_marker() {
    let body = "Body.\n\n<!-- loom:reeval step=champion_merge rung=0 next=2026-10-14T18:00:00Z -->";
    assert_eq!(strip(body, StepRole::ChampionMerge).as_deref(), Some("Body."));
    assert_eq!(strip(body, StepRole::ChampionPromote), None, "another step's marker stays");
    assert_eq!(strip("Body.", StepRole::ChampionMerge), None);

    let both = format!(
        "{body}\n<!-- loom:reeval step=champion_promote rung=1 next=2026-10-14T18:00:00Z -->"
    );
    let (advanced, _) = advance(&both, StepRole::ChampionMerge, t0(), None, None);
    assert_eq!(
        due(&advanced, StepRole::ChampionPromote, t0()),
        due(&both, StepRole::ChampionPromote, t0())
    );
    assert_eq!(parse(&advanced).len(), 2, "advance strips only its own step");
}

#[derive(Default)]
struct FakeForge {
    body: String,
    writes: Vec<String>,
    fail_read: bool,
}

impl BodyForge for FakeForge {
    fn body(&mut self, _number: u64) -> Result<String, String> {
        if self.fail_read {
            return Err("HTTP 502".into());
        }
        Ok(self.body.clone())
    }
    fn set_body(&mut self, _number: u64, body: &str) -> Result<(), String> {
        self.body = body.to_string();
        self.writes.push(body.to_string());
        Ok(())
    }
}

#[test]
fn record_stamps_only_the_reported_pr_decision() {
    let head = "79219f91aa6cc9b41d3bb79a619789a655248539";
    for (step, reported, expected) in [
        (StepRole::ChampionMerge, Some(head), Some(head)),
        (StepRole::ChampionMerge, None, None),
        (StepRole::ChampionPromote, Some(head), None),
    ] {
        let mut forge = FakeForge::default();
        let r = record(&mut forge, 7, step, t0(), reported, None).unwrap();
        assert_eq!(r.head.as_deref(), expected);
        assert_eq!(parse(&forge.body), vec![r]);
    }
}

#[test]
fn record_and_clear_go_through_the_forge() {
    let mut forge = FakeForge {
        body: "Body.".into(),
        ..FakeForge::default()
    };
    let r = record(&mut forge, 12, StepRole::ChampionPromote, t0(), None, None).unwrap();
    assert_eq!(r.rung, 0);
    assert_eq!(due(&forge.body, StepRole::ChampionPromote, t0()), Some(r.next));

    assert!(!clear(&mut forge, 12, StepRole::ChampionMerge).unwrap(), "not its step");
    assert!(clear(&mut forge, 12, StepRole::ChampionPromote).unwrap());
    assert_eq!(forge.body, "Body.");
    assert!(
        !clear(&mut forge, 12, StepRole::ChampionPromote).unwrap(),
        "no marker, no write"
    );
    assert_eq!(forge.writes.len(), 2);

    forge.fail_read = true;
    assert!(record(&mut forge, 12, StepRole::ChampionPromote, t0(), None, None).is_err());
}

/// #17692: the `inputs` hash is only comparable between daemons that hash
/// the same fields. It travels under [`INPUTS_KEY`], in the marker and on
/// the wire, so a daemon on either side of a change to those fields reads no
/// hash from the other and leaves the rung on its timer.
#[test]
fn the_inputs_hash_is_written_under_its_versioned_name() {
    let seen = HoldObservation {
        release: 0xa1,
        reviews: Some(0xb2),
        inputs: Some(0xc3),
        thread: None,
    };
    let rung = Reeval {
        step: StepRole::ChampionMerge,
        rung: 3,
        next: t0() + chrono::Duration::hours(2),
        head: Some("0123456789abcdef".into()),
        observation: Some(seen),
    };
    let line = render(&rung);
    assert!(line.contains(&format!(" {INPUTS_KEY}=00000000000000c3 ")), "{line}");
    assert_eq!(parse(&line), vec![rung.clone()]);
    // The marker and the wire use one name.
    let wire = serde_json::to_value(seen).unwrap();
    assert_eq!(wire[INPUTS_KEY], 0xc3);
    assert_eq!(serde_json::from_value::<HoldObservation>(wire.clone()).unwrap(), seen);

    // What a daemon from before the change reads of this: it looks for
    // `inputs`, and finds none in the marker or in the claim.
    assert!(!line.contains(" inputs="), "{line}");
    assert!(wire.get("inputs").is_none(), "{wire}");

    // What this daemon reads of one written before the change: the release
    // and review evidence, and no hash.
    let unhashed = HoldObservation {
        inputs: None,
        ..seen
    };
    let legacy = line.replace(&format!(" {INPUTS_KEY}="), " inputs=");
    assert_eq!(parse(&legacy)[0].observation, Some(unhashed));
    let legacy_wire = serde_json::json!({"release": 0xa1, "reviews": 0xb2, "inputs": 0xc3});
    assert_eq!(serde_json::from_value::<HoldObservation>(legacy_wire).unwrap(), unhashed);
}

/// The other half of the rule above: with no hash on one side the rung is
/// decided by the release and review evidence alone, in both directions. A
/// rung written by another version therefore holds an unchanged PR until it
/// is due, and still lifts for a new release or review.
#[test]
fn a_rung_without_a_comparable_inputs_hash_stays_on_its_timer() {
    let head = "0123456789abcdef";
    let rung = |observation| Reeval {
        step: StepRole::ChampionMerge,
        rung: 9,
        next: t0() + chrono::Duration::days(7),
        head: Some(head.into()),
        observation: Some(observation),
    };
    let hashed = HoldObservation {
        release: 1,
        reviews: Some(2),
        inputs: Some(3),
        thread: None,
    };
    let unhashed = HoldObservation {
        inputs: None,
        ..hashed
    };
    assert!(rung(unhashed).binds_for_draw(Some(head), Some(hashed)));
    assert!(rung(hashed).binds_for_draw(Some(head), Some(unhashed)));
    // Hashes of the same fields do decide.
    assert!(rung(hashed).binds_for_draw(Some(head), Some(hashed)));
    let moved = HoldObservation {
        inputs: Some(4),
        ..hashed
    };
    assert!(!rung(hashed).binds_for_draw(Some(head), Some(moved)));
    for released in [
        HoldObservation {
            release: 5,
            ..hashed
        },
        HoldObservation {
            reviews: Some(6),
            ..hashed
        },
    ] {
        assert!(!rung(unhashed).binds_for_draw(Some(head), Some(released)));
        assert!(!rung(hashed).binds_for_draw(
            Some(head),
            Some(HoldObservation {
                inputs: None,
                ..released
            })
        ));
    }
}
