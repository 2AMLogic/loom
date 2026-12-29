//! Tests for the multi-reviewer thrash bound (#17167).

use std::collections::BTreeMap;

use super::*;
use crate::champion_hold::ratification::HOLD_MARKER;

const CHANGES: &str = "changes-requested";
const APPROVED: &str = "approved";

/// A 40-hex head. PR #10's heads are named by their number in the replay.
fn sha(n: usize) -> String {
    format!("{n:040x}")
}

/// A verdict comment as `post-verdict.sh` writes one (#16709): the runtime
/// line beside the marker.
fn judged(head: &str, verdict: &str, runtime: &str) -> String {
    format!(
        "**Verdict**\n<!-- loom:verdict-nonce=1 -->\n\
         <!-- loom:verdict-runtime runtime={runtime} session=step-judge-10-1 -->\n\
         <!-- loom:verdict-sha sha={head} verdict={verdict} -->"
    )
}

/// A `verdict-sha` marker with no runtime line: the ratification routing's
/// mirror of the ee key's verdict, or a staleness-guard anchor.
fn mirrored(head: &str, verdict: &str) -> String {
    format!(
        "<!-- champion:ratification-doctor head={head} -->\n\
         <!-- loom:verdict-sha sha={head} verdict={verdict} -->\n\
         **EE key requested changes — routed to Doctor**"
    )
}

/// A key marker as the lane posts it.
fn key(k: &str, verdict: &str, head: &str) -> String {
    format!(
        "<!-- RATIFY-KEY: {k} verdict={verdict} block=2AMLogic/gf180-current-adc#10 \
         sha={head} reviewer=ratification-{k} date=2026-12-06T00:00:00Z -->\nReviewed head: {head}"
    )
}

/// A ratification hold notice at `head`: it carries no verdict marker.
fn hold(head: &str) -> String {
    format!("{HOLD_MARKER}\n<!-- champion:hold-state head={head} -->")
}

/// A step lease record: the noise PR #10's thread is full of.
fn lease(role: &str) -> String {
    format!("<!-- loom:pr-lease role={role} host=h sweep=step-{role}-10-1 -->")
}

/// One comment of the PR #10 replay. A head is its number in the PR's
/// commit order (`0` is `4dfb5d6`, the first reviewed head).
#[derive(Debug, Clone, Copy)]
enum Event {
    /// A verdict comment: head, the runtime that rendered it, its verdict.
    Judge(usize, &'static str, &'static str),
    /// A key marker: key, verdict, head.
    Key(&'static str, &'static str, usize),
    /// A routing mirror of the ee key's rejection: head.
    Mirror(usize),
    /// A hold notice at a head.
    Hold(usize),
}

impl Event {
    fn body(self) -> String {
        match self {
            Event::Judge(head, runtime, verdict) => judged(&sha(head), verdict, runtime),
            Event::Key(k, verdict, head) => key(k, verdict, &sha(head)),
            Event::Mirror(head) => mirrored(&sha(head), CHANGES),
            Event::Hold(head) => hold(&sha(head)),
        }
    }
}

use Event::{Hold, Judge, Key, Mirror};

/// 2AMLogic/gf180-current-adc#10 as its verdict markers read on 2026-12-07,
/// through the 13th head the issue reports (`df1587b`, head 14 in commit
/// order): `(index in the thread, the comment)`. Every index not named is a
/// lease record, a Doctor note or prose. Heads 0–4 are the first five
/// reviewed heads; head 13 (`11e75cb`) is a merge commit nobody reviewed.
const PR_10: &[(usize, Event)] = &[
    (0, Judge(0, "opencode", CHANGES)),
    (2, Judge(1, "opencode", APPROVED)),
    (3, Hold(1)),
    (5, Judge(1, "claude", CHANGES)),
    (8, Judge(2, "opencode", APPROVED)),
    (9, Key("market", "uncompetitive", 2)),
    (10, Judge(2, "claude", CHANGES)),
    (13, Judge(3, "opencode", CHANGES)),
    (16, Judge(4, "opencode", APPROVED)),
    // The fifth reviewed head is blocked: the bound answers here.
    (18, Judge(4, "claude", CHANGES)),
    (21, Judge(5, "opencode", APPROVED)),
    (23, Judge(5, "claude", APPROVED)),
    (25, Hold(5)),
    (26, Key("ee", "request-changes", 5)),
    (27, Key("market", "adequate-for-catalog", 5)),
    (29, Mirror(5)),
    (30, Mirror(5)),
    (33, Judge(6, "opencode", CHANGES)),
    (35, Key("ee", "request-changes", 6)),
    (36, Key("market", "adequate-for-catalog", 6)),
    (37, Key("ee", "request-changes", 6)),
    (38, Key("market", "adequate-for-catalog", 6)),
    (39, Key("ee", "request-changes", 6)),
    (40, Key("market", "adequate-for-catalog", 6)),
    (41, Key("ee", "request-changes", 6)),
    (42, Key("market", "adequate-for-catalog", 6)),
    (44, Judge(7, "opencode", CHANGES)),
    (45, Key("market", "adequate-for-catalog", 7)),
    (46, Key("market", "adequate-for-catalog", 7)),
    (49, Key("market", "adequate-for-catalog", 7)),
    (50, Judge(8, "claude", CHANGES)),
    (52, Key("ee", "request-changes", 8)),
    (56, Judge(9, "claude", CHANGES)),
    (60, Key("ee", "request-changes", 10)),
    (61, Key("market", "adequate-for-catalog", 10)),
    (62, Key("ee", "request-changes", 10)),
    (67, Key("ee", "request-changes", 11)),
    (68, Key("market", "adequate-for-catalog", 11)),
    (69, Key("market", "adequate-for-catalog", 11)),
    (70, Key("market", "adequate-for-catalog", 11)),
    (71, Key("market", "uncompetitive", 11)),
    (74, Judge(11, "claude", CHANGES)),
    (79, Judge(12, "claude", APPROVED)),
    (81, Hold(13)),
    (82, Key("ee", "approve", 12)),
    (83, Key("ee", "request-changes", 12)),
    (84, Key("market", "adequate-for-catalog", 12)),
    (85, Key("ee", "request-changes", 12)),
    (86, Key("ee", "request-changes", 12)),
    (87, Key("ee", "request-changes", 12)),
    (88, Key("market", "adequate-for-catalog", 12)),
    (89, Key("ee", "request-changes", 12)),
    (90, Key("ee", "request-changes", 12)),
    (91, Key("market", "adequate-for-catalog", 12)),
    (96, Judge(14, "claude", APPROVED)),
    (99, Key("ee", "request-changes", 14)),
    (100, Key("market", "adequate-for-catalog", 14)),
    (101, Key("ee", "request-changes", 14)),
];

/// The thread's first `len` comments, oldest first.
fn thread(len: usize) -> Vec<String> {
    let mut out = vec![lease("doctor"); len];
    for (at, event) in PR_10 {
        if *at < len {
            out[*at] = event.body();
        }
    }
    out
}

/// The index of the last replayed comment, plus one.
const THREAD_LEN: usize = 102;

/// #17167, acceptance criterion 2: a replay of PR #10's multi-reviewer
/// sequence parks at the Nth blocked reviewed head — the moment the fifth
/// one is blocked, and not a comment later — and lifts only while a newer
/// head has approvals and no rejection, as the reviewers alternate. On the
/// same thread the marker-based cap never fires: that is the root cause, no
/// sweep counted these rounds.
#[test]
fn pr_10_replay_parks_at_the_fifth_blocked_head_not_later() {
    // Up to the opencode runtime's approval of the fifth reviewed head: four
    // blocked heads, and the fifth is clear so far.
    for len in 0..=18 {
        let t = thread(len);
        assert!(read(&t, DEFAULT_HEADS).thrash.is_none(), "parked at {len}");
        assert!(!super::super::doctor_stopped(&t, DEFAULT_HEADS), "stopped at {len}");
    }
    // The claude runtime's rejection of that head completes the streak.
    let t = thread(19);
    let reading = read(&t, DEFAULT_HEADS);
    let thrash = reading.thrash.as_ref().expect("the bound fired");
    assert_eq!(thrash.heads.len(), DEFAULT_HEADS);
    assert_eq!(
        thrash
            .heads
            .iter()
            .map(|h| h.head.clone())
            .collect::<Vec<_>>(),
        (0..5).map(sha).collect::<Vec<_>>(),
        "the first five reviewed heads, oldest first"
    );
    assert_eq!(thrash.completed_at, 18);
    assert!(reading.record_due, "no cap record has landed yet");
    assert!(super::super::doctor_stopped(&t, DEFAULT_HEADS));
    // The table: the opencode approvals are not blocks; the market key and
    // the claude runtime (the second review) each blocked one head.
    assert_eq!(
        thrash.table(),
        format!(
            "| Head | Judge / second review | EE key | market key | unattributed |\n\
             |---|---|---|---|---|\n\
             | `{}` | changes-requested (opencode) | — | — | — |\n\
             | `{}` | changes-requested (claude) | — | — | — |\n\
             | `{}` | changes-requested (claude) | — | uncompetitive | — |\n\
             | `{}` | changes-requested (opencode) | — | — | — |\n\
             | `{}` | changes-requested (claude) | — | — | — |\n",
            sha(0),
            sha(1),
            sha(2),
            sha(3),
            sha(4),
        )
    );
    assert_eq!(
        thrash.per_reviewer(),
        BTreeMap::from([
            (Reviewer::Judge, 5),
            (Reviewer::EeKey, 0),
            (Reviewer::MarketKey, 1),
            (Reviewer::Unattributed, 0),
        ])
    );
    assert_eq!(thrash.blocking_total(), 6);

    // Onward a head lifts the bound from its first approving verdict until a
    // reviewer rejects it: `e1ddc86` is clear under its two-runtime approval
    // (21, 23) — the hold notice at 25 counts for nothing — until the ee key
    // rejects it (26). Duplicate mints, routing mirrors and a merge commit
    // nobody reviews (head 13) never lift it.
    let fired = |len: usize| read(&thread(len), DEFAULT_HEADS).thrash.is_some();
    assert!((0..=18).all(|len| !fired(len)), "four blocked heads at most");
    assert!((19..=21).all(fired), "the fifth reviewed head is blocked");
    assert!((22..=26).all(|len| !fired(len)), "two runtimes approve the sixth head");
    assert!((27..=79).all(fired), "the ee key rejects it; every head after is rejected on");
    assert!((80..=83).all(|len| !fired(len)), "the Judge, then the ee key, approve 2f9d50e");
    assert!((84..=96).all(fired), "the ee key's newest verdict on it is a rejection");
    assert!((97..=99).all(|len| !fired(len)), "the Judge approves df1587b");
    assert!((100..=THREAD_LEN).all(fired), "the ee key rejects it");

    // Wherever it is fired, Doctor is stopped with no cap record on the
    // thread — and the marker-based cap never fires: nothing on this path
    // writes the marker, which is why the loop ran to 13 heads.
    for len in (19..=THREAD_LEN).filter(|len| fired(*len)) {
        let t = thread(len);
        assert!(read(&t, DEFAULT_HEADS).record_due, "{len}: no cap record yet");
        assert!(super::super::doctor_stopped(&t, DEFAULT_HEADS), "{len}");
        assert!(
            !super::super::doctor_cycle_capped(&t),
            "{len}: the marker-based cap fired with no cap record"
        );
    }
    // Head 13, the merge commit, was never a reviewed head, and at the end
    // every reviewed head is blocked: 14 in a row.
    let full = thread(THREAD_LEN);
    let reviewed = per_head(&full);
    assert_eq!(reviewed.len(), 14);
    assert!(
        reviewed.iter().all(|h| h.findings.head != sha(13)),
        "an unreviewed head is not in the sequence"
    );
    assert!(read(&full, 15).thrash.is_none(), "14 reviewed heads, all blocked");
    assert_eq!(read(&full, 14).thrash.map(|t| t.heads.len()), Some(14));
}

/// The cap record makes the existing readers see the cap, and the bound —
/// read, not written — outlives the fresh hold notice a new head posts, which
/// resets the marker-based cap.
#[test]
fn the_cap_record_is_owed_once_and_the_bound_outlives_a_new_hold_notice() {
    let mut t = thread(19);
    let thrash = read(&t, DEFAULT_HEADS).thrash.expect("fired");
    let record = thrash.cap_comment();
    assert!(record.starts_with(super::super::DOCTOR_CYCLE_CAP_MARKER));
    assert!(super::super::body_declares_doctor_cap(&record));
    t.push(record);
    let reading = read(&t, DEFAULT_HEADS);
    assert!(reading.thrash.is_some(), "the record does not unpark");
    assert!(!reading.record_due, "the record stands");
    assert!(super::super::doctor_cycle_capped(&t), "the recovery pass sees the cap");
    // A restated verdict (#16859's duplicate mints) changes nothing: no
    // second record.
    t.push(judged(&sha(4), CHANGES, "claude"));
    assert!(!read(&t, DEFAULT_HEADS).record_due);
    assert_eq!(read(&t, DEFAULT_HEADS).thrash.map(|t| t.completed_at), Some(18));
    // A new head re-arms the ratification hold: the marker-based cap reads
    // the newer hold notice and clears; the bound does not.
    t.push(hold(&sha(15)));
    assert!(!super::super::doctor_cycle_capped(&t));
    assert!(super::super::doctor_stopped(&t, DEFAULT_HEADS));
    assert!(!read(&t, DEFAULT_HEADS).record_due, "no new completion");
    // A blocking verdict at the new head completes a streak again: a record
    // is owed after the newest hold notice, so the recovery pass sees it.
    t.push(key("ee", "request-changes", &sha(15)));
    let reading = read(&t, DEFAULT_HEADS);
    assert!(reading.record_due);
    assert_eq!(reading.thrash.as_ref().map(|t| t.completed_at), Some(22));
    assert_eq!(
        reading.thrash.as_ref().map(|t| t.heads.len()),
        Some(DEFAULT_HEADS),
        "still the last five reviewed heads"
    );
}

/// A reviewer's newest verdict at a head is its effective one: duplicates
/// count once, a retraction ends a block, and a verdict comment that names
/// no runtime is never booked to the Judge.
#[test]
fn each_blocking_verdict_is_booked_to_its_reviewer_and_counted_once() {
    let h = sha(7);
    let t = vec![
        lease("judge"),
        judged(&h, CHANGES, "claude"),
        judged(&h, CHANGES, "opencode"),
        judged(&h, APPROVED, "codex"),
        key("ee", "request-changes", &h),
        key("ee", "request-changes", &h),
        key("market", "escalate", &h),
        key("market", "adequate-for-catalog", &h),
        format!("<!-- ratify:key=ee sha={h} -->"),
        mirrored(&h, CHANGES),
    ];
    let heads = per_head(&t);
    assert_eq!(heads.len(), 1, "one reviewed head");
    let f = &heads[0].findings;
    assert_eq!(f.head, h);
    assert_eq!(
        f.cell(Reviewer::Judge),
        "changes-requested (claude), changes-requested (opencode)"
    );
    assert_eq!(f.cell(Reviewer::EeKey), "request-changes");
    assert_eq!(f.cell(Reviewer::MarketKey), "—", "the market key retracted");
    assert_eq!(f.cell(Reviewer::Unattributed), CHANGES);
    assert_eq!(f.count(Reviewer::Judge), 2);
    assert!(f.is_blocking());
    assert_eq!(heads[0].blocked_at, Some(9), "the newest standing blocking verdict");

    // The ee key retracts too, and the runtime-less mirror is gone: every
    // reviewer who stands has approved, so the head is clear.
    let t = vec![
        judged(&h, CHANGES, "claude"),
        judged(&h, APPROVED, "claude"),
        key("ee", "request-changes", &h),
        key("ee", "approve", &h),
        key("market", "competitive", &h),
    ];
    let heads = per_head(&t);
    assert!(!heads[0].findings.is_blocking());
    assert_eq!(heads[0].blocked_at, None);
}

/// The bound counts reviewed heads, not comments: a head everyone approved
/// ends the streak, and a head nobody reviewed is not in the sequence.
#[test]
fn an_approving_head_ends_the_streak_and_the_threshold_bounds_it() {
    let blocked = |n: usize| vec![key("ee", "request-changes", &sha(n))];
    let clear = |n: usize| vec![key("ee", "approve", &sha(n))];
    let mut t = Vec::new();
    for n in 0..4 {
        t.extend(blocked(n));
    }
    assert!(detect(&per_head(&t), 5).is_none(), "four blocked heads");
    t.extend(clear(4));
    assert!(detect(&per_head(&t), 5).is_none(), "the fifth is clear");
    for n in 5..9 {
        t.extend(blocked(n));
    }
    assert!(
        detect(&per_head(&t), 5).is_none(),
        "four after the clear head is not five: the clear head is still among the last five"
    );
    t.extend(blocked(9));
    let thrash = detect(&per_head(&t), 5).expect("five since the clear head");
    assert_eq!(thrash.heads.len(), 5);
    assert!(thrash.heads.iter().all(|h| h.is_blocking()));
    // Thresholds: off, too long for the thread, exact.
    assert!(detect(&per_head(&t), 0).is_none(), "0 turns the bound off");
    assert!(detect(&per_head(&t), 6).is_none(), "only five blocked heads in a row");
    assert_eq!(detect(&per_head(&t), 5).map(|x| x.heads.len()), Some(5));
    t.extend(blocked(10));
    assert!(detect(&per_head(&t), 7).is_none(), "only six blocked heads in a row");
    assert_eq!(detect(&per_head(&t), 6).map(|x| x.heads.len()), Some(6));
    // A short SHA and a full one name the same head — and a Judge approval
    // never retracts a key's rejection (PR #10's `2f9d50e`): another
    // reviewer's block stands until that reviewer lifts it.
    let short = sha(9)[..7].to_string();
    let t = vec![
        key("ee", "request-changes", &sha(9)),
        judged(&short, APPROVED, "claude"),
    ];
    let heads = per_head(&t);
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].findings.head, sha(9), "named by its longest marker");
    assert!(heads[0].findings.is_blocking(), "the key's block stands");
    assert_eq!(heads[0].findings.cell(Reviewer::Judge), "—");
    assert_eq!(heads[0].findings.cell(Reviewer::EeKey), "request-changes");
}

/// A cap record before the streak completed does not stand for it.
#[test]
fn a_cap_record_counts_only_after_the_streak_completed() {
    let record = format!("{}\nparked earlier", super::super::DOCTOR_CYCLE_CAP_MARKER);
    let mut t = vec![key("ee", "request-changes", &sha(0))];
    t.push(record);
    for n in 1..5 {
        t.push(key("ee", "request-changes", &sha(n)));
    }
    let reading = read(&t, 1);
    assert!(reading.record_due, "the record predates this streak");
    assert!(!record_stands(&t, &detect(&per_head(&t), 1).unwrap()));
}

/// #17857: a market `not-applicable` raised no finding — the market key ruled
/// nothing was in scope — so it blocks no head and ends a streak like any
/// other non-blocking verdict.
#[test]
fn a_market_not_applicable_blocks_no_head() {
    let h = sha(7);
    let heads = per_head(&[
        key("ee", "approve", &h),
        key("market", "not-applicable", &h),
    ]);
    assert!(!heads[0].findings.is_blocking(), "{heads:?}");
    assert_eq!(heads[0].findings.cell(Reviewer::MarketKey), "—");
    let mut t = Vec::new();
    for n in 0..2 {
        t.push(key("market", "uncompetitive", &sha(n)));
    }
    t.extend([
        key("ee", "approve", &h),
        key("market", "not-applicable", &h),
    ]);
    assert!(detect(&per_head(&t), 3).is_none(), "the third head drew no block");
    // The ee key's block at the same head still counts beside it.
    let heads = per_head(&[
        key("market", "not-applicable", &h),
        key("ee", "request-changes", &h),
    ]);
    assert_eq!(heads[0].findings.cell(Reviewer::EeKey), "request-changes");
    assert_eq!(heads[0].findings.cell(Reviewer::MarketKey), "—");
}

/// The record's wire identity round-trips, and the table names every
/// reviewer that can block.
#[test]
fn the_table_has_a_column_per_reviewer_and_the_record_round_trips() {
    let thrash = detect(&per_head(&[key("market", "uncompetitive", &sha(1))]), 1).unwrap();
    let table = thrash.table();
    for heading in [
        "Head",
        "Judge / second review",
        "EE key",
        "market key",
        "unattributed",
    ] {
        assert!(table.contains(heading), "{heading}");
    }
    assert_eq!(table.lines().count(), 3, "a header, a rule and one row per head");
    let json = serde_json::to_string(&thrash).unwrap();
    let back: Thrash = serde_json::from_str(&json).unwrap();
    assert_eq!(back, thrash);
    assert_eq!(serde_json::to_string(&Reviewer::EeKey).unwrap(), "\"ee_key\"");
    assert_eq!(Reviewer::MarketKey.wire(), "market_key");
    assert_eq!(Reviewer::Unattributed.label(), "unattributed");
}

/// A restated verdict does not move the moment a head's block completed, a
/// retraction clears it, a later rejection starts it again, and a new
/// reviewer on a blocked head completes it anew.
#[test]
fn a_restated_verdict_does_not_move_a_heads_completion() {
    let h = sha(3);
    let t = vec![
        key("ee", "request-changes", &h),
        key("ee", "request-changes", &h),
        key("ee", "request-changes", &h),
    ];
    assert_eq!(per_head(&t)[0].blocked_at, Some(0), "minted three times, completed once");
    let t = vec![key("ee", "request-changes", &h), key("ee", "approve", &h)];
    assert_eq!(per_head(&t)[0].blocked_at, None, "retracted");
    let t = vec![
        key("ee", "request-changes", &h),
        key("ee", "approve", &h),
        key("ee", "request-changes", &h),
        key("ee", "request-changes", &h),
    ];
    assert_eq!(per_head(&t)[0].blocked_at, Some(2), "the second run started at 2");
    let t = vec![
        key("ee", "request-changes", &h),
        judged(&h, CHANGES, "claude"),
        judged(&h, CHANGES, "claude"),
    ];
    assert_eq!(per_head(&t)[0].blocked_at, Some(1), "a new reviewer completed it anew");
}

/// #17858: the review Apps' effective reviews join the thread by when they
/// were submitted, so a cap record posted after one stands after it.
#[test]
fn spliced_reviews_sit_in_time_order_among_the_comments() {
    use chrono::DateTime;
    let at = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&chrono::Utc))
    };
    let comments = ["c1", "c2", "c3", "c4"].map(str::to_string);
    let created = [
        at("2026-12-28T10:00:00Z"),
        None,
        at("2026-12-28T11:00:00Z"),
        at("2026-12-28T12:00:00Z"),
    ];
    let review = |s: &str| (at(s).unwrap(), format!("r{s}"));
    let thread = splice_by_time(
        comments.to_vec(),
        &created,
        vec![
            review("2026-12-28T10:30:00Z"),
            review("2026-12-28T09:00:00Z"),
            review("2026-12-28T12:00:00Z"),
        ],
    );
    // After every comment created at or before it; a comment with an
    // unknown time keeps its place and reviews wait behind it.
    assert_eq!(
        thread,
        vec![
            "r2026-12-28T09:00:00Z",
            "c1",
            "c2",
            "r2026-12-28T10:30:00Z",
            "c3",
            "c4",
            "r2026-12-28T12:00:00Z"
        ]
    );
    assert!(splice_by_time(comments.to_vec(), &created, Vec::new())
        .iter()
        .eq(comments.iter()));
}
