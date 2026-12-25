//! #16600 review of `fd8e354`, and #17764: a key's backoff — its streak,
//! each refusal's step, and the hold the marks carry — is a function of the
//! set of timestamped events seen for the key, never of the order they
//! arrive in.
//!
//! Two layers, both checked against [`reference`], a direct transcription of
//! the rule:
//!
//! * an admission proves over the refusals of the classes its success speaks
//!   for (the store's `recovery_covers`) that came before it, and of no
//!   other; a refusal in the same millisecond as one is *after* it (the
//!   conservative tie-break);
//! * the refusals still counted, in event-time order, take steps 0, 1, 2, …;
//! * each holds until its second plus its step's backoff, with its own
//!   jitter; a class is held until the latest of its refusals' holds.
//!
//! The streak itself ([`Streak`]) is fed every arrival order of each
//! scenario — all orders, up to eight events — in memory. The pool is fed
//! the same scenarios through both writers' entry points — the proxy's
//! refusal ([`refuse_jittered`]) and admission ([`release_for_class`] then
//! [`recover`], as `recover_at_proxy` does), and the exit pass's replay
//! ([`replay`]), duplicates included — in every order up to five events and
//! a fixed sample beyond (each event first and last, the identity, its
//! reverse, and pseudo-random orders): every pool write is an atomic,
//! synced file write, so the factorial is capped there. Each must end in a
//! single final state — the marks and the streak as stored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::*;
use crate::api_keys_pool::bad_marks::{
    active_mark_for_class, escalate_bad_until_for_class, recovery_covers, release_for_class,
    test_clock,
};
use crate::api_keys_pool::registry;

/// 2026-10-08.
const T: u64 = 1_791_500_000;
const CLASS: Option<&str> = Some("glm-5.3-flash");
const OTHER: Option<&str> = Some("glm-5.4");
const PROXY: &str = "rate-limited (classified at the egress proxy; local Z.ai exponential backoff)";
const EXIT: &str = "rate-limited (classified from the launch log; local Z.ai exponential backoff)";

/// One event about the key `alpha`.
#[derive(Clone, Copy, Debug)]
enum Event {
    /// The proxy saw a refusal at `at_ms` on `class`, drawing `jitter`.
    Refusal {
        at_ms: u64,
        class: Option<&'static str>,
        jitter: i32,
    },
    /// The proxy saw the provider admit a request at `at_ms`, running
    /// `class`.
    Admission {
        at_ms: u64,
        class: Option<&'static str>,
    },
    /// The exit-time pass replays the refusal the launch log names by
    /// `second` — a duplicate of a proxy refusal, never a new one.
    Replay { second: u64 },
}

fn refusal(at_ms: u64, class: Option<&'static str>, jitter: i32) -> Event {
    Event::Refusal {
        at_ms,
        class,
        jitter,
    }
}

fn admission(at_ms: u64, class: Option<&'static str>) -> Event {
    Event::Admission { at_ms, class }
}

fn replayed(second: u64) -> Event {
    Event::Replay { second }
}

fn s(second: u64) -> u64 {
    second * 1000
}

fn pool() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("api-keys");
    registry::add(&root, PROVIDER, "alpha", "ZAI_API_KEY", "fake-key", false).unwrap();
    (tmp, root)
}

/// Forget every mark, release and streak, keeping the registration.
fn clear(root: &Path) {
    for file in [
        super::super::BAD_MARKS_FILE,
        super::super::RELEASES_FILE,
        super::super::BACKOFF_FILE,
    ] {
        let _ = std::fs::remove_file(root.join(PROVIDER).join(file));
    }
}

fn apply(root: &Path, event: Event) {
    match event {
        Event::Refusal {
            at_ms,
            class,
            jitter,
        } => {
            refuse_jittered(root, "alpha", class, at_ms, PROXY, || jitter).unwrap();
        }
        Event::Admission { at_ms, class } => {
            // What `recover_at_proxy` does: the release, then the streak.
            release_for_class(root, PROVIDER, "alpha", class, at_ms / 1000).unwrap();
            recover(root, "alpha", class, at_ms).unwrap();
        }
        Event::Replay { second } => {
            replay(root, "alpha", second, EXIT).unwrap();
        }
    }
}

/// What a scenario left behind: alpha's marks and its streak, as stored.
#[derive(Debug, PartialEq)]
struct Final {
    marks: Vec<serde_json::Value>,
    streak: serde_json::Value,
}

fn final_state(root: &Path) -> Final {
    let read = |file: &str| {
        std::fs::read_to_string(root.join(PROVIDER).join(file))
            .ok()
            .map(|body| serde_json::from_str::<serde_json::Value>(&body).unwrap())
    };
    let marks = read(super::super::BAD_MARKS_FILE)
        .and_then(|marks| marks.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|mark| mark["name"] == "alpha")
        .collect();
    let streak = read(super::super::BACKOFF_FILE)
        .map(|streaks| streaks["alpha"].clone())
        .unwrap_or(serde_json::Value::Null);
    Final { marks, streak }
}

/// The active hold of each class, as the marks carry it.
fn holds(root: &Path, now: u64) -> BTreeMap<Option<String>, u64> {
    super::super::read_marks(root, PROVIDER)
        .unwrap()
        .into_iter()
        .filter(|mark| mark.name == "alpha" && mark.is_active_at(now))
        .map(|mark| (mark.model_class, mark.resets_at.unwrap()))
        .collect()
}

/// The rule, transcribed: each class's hold and the instants of the
/// refusals the streak counts, from the set of events alone.
fn reference(events: &[Event], now: u64) -> (BTreeMap<Option<String>, u64>, Vec<u64>) {
    let proved_over = |class: Option<&'static str>, at_ms: u64| {
        events.iter().any(|event| match *event {
            Event::Admission {
                at_ms: admitted,
                class: scope,
            } => at_ms < admitted && recovery_covers(scope, class),
            _ => false,
        })
    };
    let mut counted: Vec<(u64, Option<String>, i32)> = events
        .iter()
        .filter_map(|event| match *event {
            Event::Refusal {
                at_ms,
                class,
                jitter,
            } if !proved_over(class, at_ms) => Some((at_ms, class.map(str::to_string), jitter)),
            _ => None,
        })
        .collect();
    counted.sort();
    let mut holds = BTreeMap::new();
    for (step, (at_ms, class, jitter)) in counted.iter().enumerate() {
        let until = at_ms / 1000 + reset::local_backoff_secs(step, *jitter);
        let held = holds.entry(class.clone()).or_insert(0);
        *held = until.max(*held);
    }
    holds.retain(|_, until| *until > now);
    (holds, counted.iter().map(|(at_ms, ..)| *at_ms).collect())
}

/// Every arrival order of `n` events.
fn all_orders(n: usize) -> Vec<Vec<usize>> {
    fn all(prefix: &mut Vec<usize>, left: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if left.is_empty() {
            out.push(prefix.clone());
            return;
        }
        for i in 0..left.len() {
            let next = left.remove(i);
            prefix.push(next);
            all(prefix, left, out);
            prefix.pop();
            left.insert(i, next);
        }
    }
    let mut out = Vec::new();
    all(&mut Vec::new(), &mut (0..n).collect(), &mut out);
    out
}

/// The arrival orders the file-backed checks feed: every order up to five
/// events; beyond that the identity, its reverse, each event moved first
/// and moved last (a late admission, a late refusal), and a fixed
/// pseudo-random sample.
fn orders(n: usize) -> Vec<Vec<usize>> {
    if n <= 5 {
        return all_orders(n);
    }
    let identity: Vec<usize> = (0..n).collect();
    let mut out = vec![identity.clone(), identity.iter().rev().copied().collect()];
    for i in 0..n {
        let rest = identity.iter().copied().filter(|&j| j != i);
        out.push(std::iter::once(i).chain(rest.clone()).collect());
        out.push(rest.chain(std::iter::once(i)).collect());
    }
    let mut seed: u64 = 0x5eed_1660_0000_0001;
    for _ in 0..24 {
        let mut order = identity.clone();
        for i in (1..n).rev() {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let j = usize::try_from((seed >> 33) % (i as u64 + 1)).unwrap();
            order.swap(i, j);
        }
        out.push(order);
    }
    out.sort();
    out.dedup();
    out
}

/// The streak alone, fed `events` in `order` in memory: what [`refuse`],
/// [`recover`] and [`replay`] do to it (a replay adds nothing). The streak
/// and each class's active hold.
fn in_memory(
    events: &[Event],
    order: &[usize],
    now: u64,
) -> (Streak, BTreeMap<Option<String>, u64>) {
    let mut streak = Streak::default();
    for &i in order {
        match events[i] {
            Event::Refusal {
                at_ms,
                class,
                jitter,
            } => {
                if !streak.proves_over(class, at_ms) {
                    streak.insert(Counted {
                        at_ms,
                        until: 0,
                        jitter,
                        class: class.map(str::to_string),
                    });
                }
            }
            Event::Admission { at_ms, class } => {
                streak.recover(Admission {
                    class: class.map(str::to_string),
                    at_ms,
                });
            }
            Event::Replay { .. } => {}
        }
        streak.size();
    }
    let holds = streak
        .class_holds()
        .into_iter()
        .filter(|(_, (until, _))| *until > now)
        .map(|(class, (until, _))| (class, until))
        .collect();
    (streak, holds)
}

/// Every arrival order of `events` (at most eight) through the streak in
/// memory: one streak, and the reference's holds and counted refusals.
fn one_streak(name: &str, events: &[Event], now: u64) {
    assert!(events.len() <= 8, "{name}: {} events", events.len());
    let (want_holds, want_counted) = reference(events, now);
    let mut first: Option<Streak> = None;
    for order in all_orders(events.len()) {
        let (streak, holds) = in_memory(events, &order, now);
        assert_eq!(holds, want_holds, "{name}: holds after arrival order {order:?}");
        let counted: Vec<u64> = streak.refusals.iter().map(|c| c.at_ms).collect();
        assert_eq!(counted, want_counted, "{name}: streak after arrival order {order:?}");
        match &first {
            None => first = Some(streak),
            Some(first) => assert_eq!(&streak, first, "{name}: arrival order {order:?}"),
        }
    }
}

/// Feed `events` through the streak in every order ([`one_streak`], up to
/// eight events), then through the pool's entry points in [`orders`] with
/// the clock pinned at `now`; assert one final state, equal to
/// [`reference`]. Returns the holds.
fn one_final_state(name: &str, events: &[Event], now: u64) -> BTreeMap<Option<String>, u64> {
    if events.len() <= 8 {
        one_streak(name, events, now);
    }
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(now);
    let (want_holds, want_counted) = reference(events, now);
    let mut seen: Option<Final> = None;
    let mut distinct = 0;
    for order in orders(events.len()) {
        clear(&root);
        for &i in &order {
            apply(&root, events[i]);
        }
        let got = holds(&root, now);
        assert_eq!(got, want_holds, "{name}: holds after arrival order {order:?}");
        let counted: Vec<u64> = final_state(&root).streak["refusals"]
            .as_array()
            .map(|refusals| {
                refusals
                    .iter()
                    .map(|counted| counted["at_ms"].as_u64().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(counted, want_counted, "{name}: streak after arrival order {order:?}");
        let state = final_state(&root);
        if seen.as_ref() != Some(&state) {
            distinct += 1;
            assert!(
                seen.is_none(),
                "{name}: arrival order {order:?} left a second final state:\n{state:#?}\nfirst:\n{:#?}",
                seen.unwrap()
            );
            seen = Some(state);
        }
    }
    assert_eq!(distinct, 1, "{name}");
    want_holds
}

/// The Judge's scenario A: refusals at T, T+1, T+2, an admission at T+10,
/// and a refusal at T+11 — the first after the admission, so 30 s, in all
/// 120 orders and with the exit pass replaying two of them.
#[test]
fn scenario_a_the_first_refusal_after_an_admission_holds_30s_in_every_order() {
    let base = [
        refusal(s(T), CLASS, 0),
        refusal(s(T + 1), CLASS, 0),
        refusal(s(T + 2), CLASS, 0),
        admission(s(T + 10), CLASS),
        refusal(s(T + 11), CLASS, 0),
    ];
    let held = one_final_state("A", &base, T + 12);
    assert_eq!(held, BTreeMap::from([(CLASS.map(str::to_string), T + 11 + 30)]));
    let mut duplicated = base.to_vec();
    duplicated.extend([replayed(T + 2), replayed(T + 11)]);
    assert_eq!(one_final_state("A with replays", &duplicated, T + 12), held);
}

/// The Judge's scenario D: a refusal at T.100, an admission at T.500, then
/// refusals at T.900 and T+1.000 — with jitter, both replays, and the
/// admission reported twice.
#[test]
fn scenario_d_a_same_second_mix_has_one_final_state() {
    let events = [
        refusal(s(T) + 100, CLASS, 10),
        admission(s(T) + 500, CLASS),
        refusal(s(T) + 900, CLASS, -15),
        refusal(s(T + 1), CLASS, 20),
        replayed(T),
        replayed(T + 1),
        admission(s(T) + 500, CLASS),
    ];
    let held = one_final_state("D", &events, T + 2);
    // Steps 0 and 1 after the admission: the T+1 refusal's 60 s, +20 %.
    assert_eq!(held, BTreeMap::from([(CLASS.map(str::to_string), T + 1 + 72)]));
}

/// The Judge's scenario E: one refusal, an admission, then five refusals —
/// the fifth is step 4 (480 s), never the cap, whenever the admission
/// arrives.
#[test]
fn scenario_e_five_refusals_after_an_admission_end_at_step_four() {
    let mut events = vec![refusal(s(T), CLASS, 0), admission(s(T + 1), CLASS)];
    events.extend((2..7).map(|n| refusal(s(T + n), CLASS, 0)));
    let held = one_final_state("E", &events, T + 7);
    assert_eq!(held, BTreeMap::from([(CLASS.map(str::to_string), T + 6 + 480)]));
    events.extend([replayed(T), replayed(T + 6)]);
    assert_eq!(one_final_state("E with replays (sampled)", &events, T + 7), held);
}

/// A refusal and an admission in the same millisecond: the refusal is after
/// the admission, wherever it is checked, so it still counts and holds.
#[test]
fn a_refusal_in_the_admissions_millisecond_is_after_it_in_every_order() {
    let events = [
        refusal(s(T) + 500, CLASS, 0),
        admission(s(T) + 500, CLASS),
        refusal(s(T + 1), CLASS, 0),
        admission(s(T) + 499, CLASS),
        replayed(T),
    ];
    let held = one_final_state("tie", &events, T + 2);
    assert_eq!(held, BTreeMap::from([(CLASS.map(str::to_string), T + 1 + 60)]));
}

/// Eight events — two admissions, each on its own class, two classes of
/// refusals, jitter, a same-millisecond tie of refusals and one of a refusal
/// with an admission — in all 40,320 orders through the streak, and sampled
/// through the pool.
#[test]
fn an_eight_event_mix_has_one_final_state() {
    let events = [
        refusal(s(T), CLASS, 5),
        refusal(s(T + 1), OTHER, -10),
        admission(s(T + 2), CLASS),
        refusal(s(T + 2), CLASS, 15),
        refusal(s(T + 3), OTHER, 0),
        refusal(s(T + 3), OTHER, -20),
        admission(s(T + 1) + 500, OTHER),
        refusal(s(T + 4), CLASS, -5),
    ];
    let held = one_final_state("mix", &events, T + 5);
    // After the admissions — CLASS at T+2, OTHER at T+1.5, each proving
    // over its own class's earlier refusal: CLASS T+2 (step 0), OTHER T+3 at
    // -20 % then 0 % (steps 1, 2), CLASS T+4 (step 3).
    assert_eq!(
        held,
        BTreeMap::from([
            (CLASS.map(str::to_string), T + 4 + 228),
            (OTHER.map(str::to_string), T + 3 + 120),
        ])
    );
}

/// Two classes share one streak, and an admission speaks for its own class
/// (#17764): one between the refusals drops that class's older ones, leaves
/// the other class's counted and held, and the refusals that remain re-rank
/// across the classes — two in one millisecond included. An admission on the
/// other class as well drops its older refusal too, and the rest re-rank.
#[test]
fn an_admission_drops_its_own_classs_older_refusals_and_the_rest_re_rank_together() {
    let events = [
        refusal(s(T), CLASS, 0),
        refusal(s(T + 1), OTHER, 0),
        admission(s(T + 3), OTHER),
        refusal(s(T + 4), OTHER, -20),
        refusal(s(T + 5), CLASS, 20),
        refusal(s(T + 5), CLASS, -20),
        replayed(T + 5),
    ];
    // Kept, in order: CLASS T, OTHER T+4, CLASS T+5 at -20 % then +20 % —
    // steps 0 to 3. CLASS's first refusal is still counted, at the first step.
    assert_eq!(
        one_final_state("two classes", &events, T + 6),
        BTreeMap::from([
            (OTHER.map(str::to_string), T + 4 + 48),
            (CLASS.map(str::to_string), T + 5 + 288),
        ])
    );
    let mut both = events.to_vec();
    both.push(admission(s(T + 3), CLASS));
    // Kept: OTHER T+4 (step 0), CLASS T+5 at -20 % then +20 % (steps 1, 2).
    assert_eq!(
        one_final_state("two classes, two admissions", &both, T + 6),
        BTreeMap::from([
            (OTHER.map(str::to_string), T + 4 + 24),
            (CLASS.map(str::to_string), T + 5 + 144),
        ])
    );
}

/// A late admission shortens a hold that only existed because of refusals
/// before it: the published mark comes down to the later refusal's own
/// first step.
#[test]
fn a_late_admission_shortens_the_backoff_hold_to_the_later_refusals_step() {
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 12);
    for at in [T, T + 1, T + 2, T + 11] {
        refuse_jittered(&root, "alpha", CLASS, s(at), PROXY, || 0).unwrap();
    }
    assert_eq!(holds(&root, T + 12)[&CLASS.map(str::to_string)], T + 11 + 240);
    apply(&root, admission(s(T + 10), CLASS));
    let mark = active_mark_for_class(&root, PROVIDER, "alpha", CLASS, T + 12)
        .unwrap()
        .expect("the refusal after the admission still holds the key");
    assert_eq!((mark.resets_at, mark.observed_at), (Some(T + 41), Some(T + 11)));
    // The next refusal is the second step after the admission.
    let next = refuse_jittered(&root, "alpha", CLASS, s(T + 12), PROXY, || 0).unwrap();
    assert!(matches!(next.outcome, Outcome::Held { cooldown: 60, .. }), "{next:?}");
}

/// #17764: a late admission on another class is no recovery of this one. The
/// hold this class's refusals wrote stands as it was and they keep their
/// steps; the same admission on this class brings the hold down to the later
/// refusal's own step and starts the ladder again.
#[test]
fn a_late_admission_on_another_class_leaves_this_classs_hold_and_steps_alone() {
    let refused = |root: &Path| {
        for at in [T, T + 1, T + 2, T + 11] {
            refuse_jittered(root, "alpha", CLASS, s(at), PROXY, || 0).unwrap();
        }
    };
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 12);
    refused(&root);
    apply(&root, admission(s(T + 10), OTHER));
    let held = holds(&root, T + 12);
    assert_eq!(
        held,
        BTreeMap::from([(CLASS.map(str::to_string), T + 11 + 240)]),
        "another class's admission released and shortened nothing"
    );
    let next = refuse_jittered(&root, "alpha", CLASS, s(T + 12), PROXY, || 0).unwrap();
    assert!(matches!(next.outcome, Outcome::Held { cooldown: 480, .. }), "{next:?}");

    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 12);
    refused(&root);
    apply(&root, admission(s(T + 10), CLASS));
    assert_eq!(holds(&root, T + 12)[&CLASS.map(str::to_string)], T + 41);
    let next = refuse_jittered(&root, "alpha", CLASS, s(T + 12), PROXY, || 0).unwrap();
    assert!(matches!(next.outcome, Outcome::Held { cooldown: 60, .. }), "{next:?}");
}

/// A provider deadline is never shortened by a late admission: one seen
/// after the admission and covered by the ladder's longer hold stays the
/// floor of that hold, and one longer than the ladder's stands as it is.
#[test]
fn a_late_admission_never_shortens_a_provider_deadline() {
    for (directed_until, expected) in [(T + 100, T + 100), (T + 500, T + 500)] {
        let (_tmp, root) = pool();
        let _clock = test_clock::pin(T + 13);
        for at in [T, T + 1, T + 2] {
            refuse_jittered(&root, "alpha", CLASS, s(at), PROXY, || 0).unwrap();
        }
        // A response at T+11 named its own deadline: the proxy's flat path.
        escalate_bad_until_for_class(
            &root,
            PROVIDER,
            "alpha",
            "rate-limited (classified at the egress proxy; provider-reported reset)",
            directed_until,
            CLASS,
            T + 11,
        )
        .unwrap();
        refuse_jittered(&root, "alpha", CLASS, s(T + 12), PROXY, || 0).unwrap();
        apply(&root, admission(s(T + 10), CLASS));
        assert_eq!(
            holds(&root, T + 13),
            BTreeMap::from([(CLASS.map(str::to_string), expected)]),
            "provider deadline {directed_until}"
        );
    }
}

/// The exit pass replays a subset of the proxy's refusals, before and after
/// a late admission, duplicates included: it neither shortens nor erases the
/// hold the event set gives, nor stops the admission from shortening it.
#[test]
fn the_exit_pass_replaying_a_subset_cannot_shorten_or_erase_a_hold() {
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 12);
    for at in [T, T + 1, T + 2, T + 11] {
        refuse_jittered(&root, "alpha", CLASS, s(at), PROXY, || 0).unwrap();
    }
    // Replayed before the admission arrives: the hold then recorded.
    let early = replay(&root, "alpha", T + 11, EXIT).unwrap().outcome;
    assert!(matches!(early, Outcome::Held { cooldown: 240, .. }), "{early:?}");
    apply(&root, admission(s(T + 10), CLASS));
    let settled = final_state(&root);
    assert_eq!(holds(&root, T + 12)[&CLASS.map(str::to_string)], T + 41);
    for second in [T, T + 2, T + 11, T + 11, T + 1] {
        replay(&root, "alpha", second, EXIT).unwrap();
        assert_eq!(final_state(&root), settled, "replay of {second}");
    }
    assert_eq!(replay(&root, "alpha", T, EXIT).unwrap().outcome, Outcome::ProvedOver);
    let Outcome::Held { cooldown, mark } = replay(&root, "alpha", T + 11, EXIT).unwrap().outcome
    else {
        panic!("the refusal after the admission is the ladder's to replay");
    };
    assert_eq!(cooldown, 30);
    assert!(matches!(mark, MarkWrite::AlreadyCovered(_)), "{mark:?}");
}

/// The streak is bounded, and the result does not depend on which
/// refusals the bound let go first: seventy refusals in a sample of orders
/// leave one streak, at the cap. An admission after every refusal let go is
/// exact for the classes it speaks for — their refusals after it ranked from
/// the first step — through the streak and through the pool, and leaves the
/// other class at the cap. One that falls among them cannot rank them
/// again, and never holds a class shorter than the exact answer.
#[test]
fn the_bounded_streak_is_order_independent_and_an_admission_past_it_re_ranks() {
    let now = T + 200;
    let refusals: Vec<Event> = (0..70)
        .map(|n| refusal(s(T) + n * 1500, if n % 3 == 0 { OTHER } else { CLASS }, 0))
        .collect();
    // The class's latest refusal is n = 68 (every third is the other
    // class's): held at the cap from its second.
    let latest = (s(T) + 68 * 1500) / 1000;
    let mut first: Option<Streak> = None;
    for order in orders(refusals.len()) {
        let (streak, holds) = in_memory(&refusals, &order, now);
        assert_eq!(streak.refusals.len(), STREAK_BOUND);
        assert_eq!(streak.evicted, refusals.len() - STREAK_BOUND);
        assert_eq!(holds[&CLASS.map(str::to_string)], latest + reset::LOCAL_BACKOFF_CAP_SECS);
        match &first {
            None => first = Some(streak),
            Some(first) => assert_eq!(&streak, first, "order {order:?}"),
        }
    }

    // Past every refusal let go of both classes: exact, in every sampled order.
    let mut exact = refusals.clone();
    exact.push(admission(s(T) + 65 * 1500 + 1, CLASS));
    exact.push(admission(s(T) + 65 * 1500 + 1, OTHER));
    let want = reference(&exact, now).0;
    for order in orders(exact.len()) {
        assert_eq!(in_memory(&exact, &order, now).1, want, "order {order:?}");
    }
    // And through the pool, in two orders.
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(now);
    let mut states = Vec::new();
    for order in [
        (0..exact.len()).collect::<Vec<_>>(),
        (0..exact.len()).rev().collect(),
    ] {
        clear(&root);
        for &i in &order {
            apply(&root, exact[i]);
        }
        assert_eq!(holds(&root, now), want);
        states.push(final_state(&root));
    }
    assert_eq!(states[0], states[1]);

    // Past every refusal, on one class only (#17764): exact for that class,
    // and the other stays at the cap — never shorter than the exact answer.
    let mut own = refusals.clone();
    own.push(admission(s(T) + 65 * 1500 + 1, CLASS));
    let own_want = reference(&own, now).0;
    for order in orders(own.len()) {
        let held = in_memory(&own, &order, now).1;
        assert_eq!(
            held[&CLASS.map(str::to_string)],
            own_want[&CLASS.map(str::to_string)],
            "order {order:?}"
        );
        assert!(
            held[&OTHER.map(str::to_string)] >= own_want[&OTHER.map(str::to_string)],
            "order {order:?}"
        );
    }

    // Among the refusals let go (just after the seventh): never shorter.
    let mut among = refusals;
    among.push(admission(s(T) + 7 * 1500 + 1, CLASS));
    let exact_holds = reference(&among, now).0;
    for order in orders(among.len()) {
        let held = in_memory(&among, &order, now).1;
        for (class, until) in &exact_holds {
            assert!(held.get(class).is_some_and(|h| h >= until), "order {order:?}: {held:?}");
        }
    }
}

/// The old ladder's marks for `alpha`, then its streak, for a key the bound
/// had let go of: six refusals of [`CLASS`] held at the cap, three let go
/// before them — the last at T+93 — and one admission at T. In the shape
/// before this one; or, `rewritten`, as a daemon of this shape has already
/// read it and written it back: the range of what was let go as its two
/// keys, the admission of no known class, and no class among the refusals
/// let go.
fn old_format(root: &Path, rewritten: bool) {
    escalate_bad_until_for_class(root, PROVIDER, "alpha", PROXY, T + 99 + 900, CLASS, T + 99)
        .unwrap();
    let refusal = |at: u64| {
        serde_json::json!({
            "at_ms": s(T + at), "until": T + at + 900, "jitter": 0, "class": CLASS
        })
    };
    let refusals: Vec<serde_json::Value> = (94..100).map(refusal).collect();
    let streaks = if rewritten {
        serde_json::json!({
            "alpha": {
                "refusals": refusals,
                "admitted": [{ "at_ms": s(T) }],
                "evicted": 3,
                "evicted_from": { "at_ms": 0, "jitter": i32::MIN },
                "evicted_through": { "at_ms": s(T + 93), "jitter": i32::MAX }
            },
            "beta": { "refusals": [], "evicted": 0 }
        })
    } else {
        serde_json::json!({
            "alpha": {
                "refusals": refusals,
                "last_success_ms": s(T),
                "evicted": 3,
                "evicted_through_ms": s(T + 93)
            },
            "beta": {}
        })
    };
    std::fs::write(path(root, PROVIDER), streaks.to_string()).unwrap();
}

/// A streak file written before this change — each refusal with its own
/// `until`, the bound's `evicted_through_ms`, one `last_success_ms` — is
/// read without error: its marks stand until they expire, and the streak
/// carries on conservatively (a key whose old streak let refusals go stays
/// at the cap; its one admission, of no known class, speaks for the account
/// alone).
#[test]
fn an_old_format_streak_file_is_read_and_migrated() {
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 100);
    old_format(&root, false);
    // The next refusal reads it, and is at the cap.
    let next = refuse_jittered(&root, "alpha", CLASS, s(T + 100), PROXY, || 0).unwrap();
    assert!(
        matches!(next.outcome, Outcome::Held { cooldown, .. } if cooldown == reset::LOCAL_BACKOFF_CAP_SECS),
        "{next:?}"
    );
    let state = final_state(&root);
    assert_eq!(state.streak["refusals"].as_array().unwrap().len(), 7);
    assert!(
        state.streak.get("evicted_through_ms").is_none(),
        "rewritten in the current shape: {}",
        state.streak
    );
    assert_eq!(
        state.streak["admitted"],
        serde_json::json!([{ "at_ms": s(T) }]),
        "the old admission is kept, of no known class: {}",
        state.streak
    );
    assert!(state.streak.get("last_success_ms").is_none());
    // An empty file from `main` (no streaks at all) reads as no streak.
    std::fs::write(path(&root, PROVIDER), "{}").unwrap();
    let first = refuse_jittered(&root, "alpha", OTHER, s(T + 100), PROXY, || 0).unwrap();
    assert!(matches!(first.outcome, Outcome::Held { cooldown: 30, .. }), "{first:?}");
}

/// #17772: what a migrated streak let go is known as its range alone, so no
/// admission before the range's end is exact for it. One read late — a
/// launch log's success — leaves the count and the range in place and the
/// kept refusals at the cap; one past the end clears the bound and re-ranks
/// what is left from the first step. The same once a daemon of this shape
/// has already migrated and rewritten the streak.
#[test]
fn a_migrated_bound_stands_until_an_admission_is_past_its_end() {
    let class = CLASS.map(str::to_string);
    let cap = reset::LOCAL_BACKOFF_CAP_SECS;
    for rewritten in [false, true] {
        let (_tmp, root) = pool();
        let _clock = test_clock::pin(T + 100);
        old_format(&root, rewritten);
        recover(&root, "alpha", CLASS, s(T + 50)).unwrap();
        let streak = final_state(&root).streak;
        assert_eq!(streak["evicted"], 3, "rewritten {rewritten}: {streak}");
        assert_eq!(streak["evicted_from"]["at_ms"], 0, "rewritten {rewritten}");
        assert_eq!(streak["evicted_through"]["at_ms"], s(T + 93), "rewritten {rewritten}");
        assert!(streak.get("evicted_classes").is_none(), "rewritten {rewritten}: {streak}");
        let kept = streak["refusals"].as_array().unwrap();
        assert_eq!(kept.len(), 6, "rewritten {rewritten}");
        for counted in kept {
            assert_eq!(
                counted["until"].as_u64().unwrap(),
                counted["at_ms"].as_u64().unwrap() / 1000 + cap,
                "rewritten {rewritten}: every kept refusal stays at the cap"
            );
        }
        assert_eq!(
            streak["admitted"],
            serde_json::json!([{ "at_ms": s(T) }, { "class": CLASS, "at_ms": s(T + 50) }]),
            "rewritten {rewritten}"
        );
        // The old ladder's mark stands, and the next refusal is at the cap.
        assert_eq!(holds(&root, T + 100), BTreeMap::from([(class.clone(), T + 999)]));
        let next = refuse_jittered(&root, "alpha", CLASS, s(T + 100), PROXY, || 0).unwrap();
        assert!(matches!(next.outcome, Outcome::Held { cooldown, .. } if cooldown == cap));
        assert_eq!(holds(&root, T + 100), BTreeMap::from([(class.clone(), T + 100 + cap)]));
        // Past the end: exact. The refusals before it go; the rest re-rank.
        recover(&root, "alpha", CLASS, s(T + 98)).unwrap();
        let streak = final_state(&root).streak;
        assert_eq!(streak["evicted"], 0, "rewritten {rewritten}: {streak}");
        assert!(
            streak.get("evicted_from").is_none() && streak.get("evicted_through").is_none(),
            "rewritten {rewritten}: {streak}"
        );
        assert_eq!(
            streak["refusals"],
            serde_json::json!([
                { "at_ms": s(T + 98), "until": T + 128, "jitter": 0, "class": CLASS },
                { "at_ms": s(T + 99), "until": T + 159, "jitter": 0, "class": CLASS },
                { "at_ms": s(T + 100), "until": T + 220, "jitter": 0, "class": CLASS },
            ]),
            "rewritten {rewritten}"
        );
        // The old ladder's mark was seen at T+99, after that admission, and
        // stands as the re-ranked hold's floor; past it the hold is the
        // ladder's own, and the ladder starts again.
        assert_eq!(holds(&root, T + 100), BTreeMap::from([(class.clone(), T + 999)]));
        recover(&root, "alpha", CLASS, s(T + 100)).unwrap();
        assert_eq!(holds(&root, T + 100), BTreeMap::from([(class.clone(), T + 130)]));
        let next = refuse_jittered(&root, "alpha", CLASS, s(T + 101), PROXY, || 0).unwrap();
        assert!(
            matches!(next.outcome, Outcome::Held { cooldown: 60, .. }),
            "rewritten {rewritten}: {next:?}"
        );
    }
}

/// #17772: the refusals let go since the migration do not stand in for what
/// it let go. One dated before the range's end and read late is let go at
/// once, its class recorded and held at the cap; admissions past those, and
/// still before the end, let them go — and leave the count and the range in
/// place and the kept refusals at the cap. An admission past the end is
/// exact.
#[test]
fn a_migrated_bound_outlives_later_refusals_let_go_before_its_end() {
    let cap = reset::LOCAL_BACKOFF_CAP_SECS;
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 100);
    old_format(&root, false);
    let next = refuse_jittered(&root, "alpha", CLASS, s(T + 100), PROXY, || 0).unwrap();
    assert!(matches!(next.outcome, Outcome::Held { cooldown, .. } if cooldown == cap));
    // Read late, dated before the end (T+93): let go at once.
    for (class, at) in [(OTHER, T + 91), (CLASS, T + 92)] {
        let late = refuse_jittered(&root, "alpha", class, s(at), PROXY, || 0).unwrap();
        assert_eq!(late.outcome, Outcome::Evicted, "{late:?}");
    }
    let streak = final_state(&root).streak;
    assert_eq!(streak["evicted"], 5, "{streak}");
    assert_eq!(
        streak["evicted_classes"],
        serde_json::json!([
            { "class": CLASS, "at_ms": s(T + 92) },
            { "class": OTHER, "at_ms": s(T + 91) },
        ]),
        "{streak}"
    );
    assert_eq!(streak["evicted_through"]["at_ms"], s(T + 93), "{streak}");
    assert_eq!(
        holds(&root, T + 100),
        BTreeMap::from([
            (CLASS.map(str::to_string), T + 100 + cap),
            (OTHER.map(str::to_string), T + 91 + cap),
        ])
    );
    // Past both, before the end: both let go, the bound not.
    recover(&root, "alpha", OTHER, s(T + 92)).unwrap();
    recover(&root, "alpha", CLASS, s(T + 92) + 500).unwrap();
    let streak = final_state(&root).streak;
    assert_eq!(streak["evicted"], 5, "{streak}");
    assert_eq!(streak["evicted_from"]["at_ms"], 0, "{streak}");
    assert_eq!(streak["evicted_through"]["at_ms"], s(T + 93), "{streak}");
    assert!(streak.get("evicted_classes").is_none(), "{streak}");
    let kept = streak["refusals"].as_array().unwrap();
    assert_eq!(kept.len(), 7, "{streak}");
    for counted in kept {
        assert_eq!(
            counted["until"].as_u64().unwrap(),
            counted["at_ms"].as_u64().unwrap() / 1000 + cap,
            "{streak}"
        );
    }
    assert_eq!(
        holds(&root, T + 100),
        BTreeMap::from([(CLASS.map(str::to_string), T + 100 + cap)]),
        "the other class's hold went with its refusal; this one's stays at the cap"
    );
    // Past the end: exact.
    recover(&root, "alpha", CLASS, s(T + 98)).unwrap();
    let streak = final_state(&root).streak;
    assert_eq!(streak["evicted"], 0, "{streak}");
    assert!(
        streak.get("evicted_from").is_none() && streak.get("evicted_through").is_none(),
        "{streak}"
    );
    assert_eq!(
        streak["refusals"],
        serde_json::json!([
            { "at_ms": s(T + 98), "until": T + 128, "jitter": 0, "class": CLASS },
            { "at_ms": s(T + 99), "until": T + 159, "jitter": 0, "class": CLASS },
            { "at_ms": s(T + 100), "until": T + 220, "jitter": 0, "class": CLASS },
        ]),
        "{streak}"
    );
}

/// #17772: refusals pushed out of the bound since the migration are let go
/// after its end, and move none of it. An admission before the end leaves
/// the count, the range and the kept refusals as they were; one past
/// everything let go is exact.
#[test]
fn a_migrated_bound_outlives_the_refusals_pushed_out_since() {
    let cap = reset::LOCAL_BACKOFF_CAP_SECS;
    let (_tmp, root) = pool();
    let _clock = test_clock::pin(T + 100);
    old_format(&root, false);
    for n in 0..=58 {
        let next = refuse_jittered(&root, "alpha", CLASS, s(T + 100) + n, PROXY, || 0).unwrap();
        assert!(matches!(next.outcome, Outcome::Held { cooldown, .. } if cooldown == cap));
    }
    // Sixty-five kept: the oldest, T+94, is let go — past the end, which
    // moves to it.
    let streak = final_state(&root).streak;
    assert_eq!(streak["refusals"].as_array().unwrap().len(), STREAK_BOUND, "{streak}");
    assert_eq!(streak["evicted"], 4, "{streak}");
    assert_eq!(streak["evicted_from"]["at_ms"], 0, "{streak}");
    assert_eq!(streak["evicted_through"]["at_ms"], s(T + 94), "{streak}");
    assert_eq!(
        streak["evicted_classes"],
        serde_json::json!([{ "class": CLASS, "at_ms": s(T + 94) }]),
        "{streak}"
    );
    // Before the end: in place.
    recover(&root, "alpha", CLASS, s(T + 50)).unwrap();
    let after = final_state(&root).streak;
    assert_eq!(after["evicted"], 4, "{after}");
    assert_eq!(after["evicted_from"]["at_ms"], 0, "{after}");
    assert_eq!(after["evicted_through"]["at_ms"], s(T + 94), "{after}");
    assert_eq!(after["evicted_classes"], streak["evicted_classes"], "{after}");
    assert_eq!(after["refusals"], streak["refusals"], "{after}");
    // Past everything let go: exact — the first step, from the first kept.
    recover(&root, "alpha", CLASS, s(T + 95)).unwrap();
    let streak = final_state(&root).streak;
    assert_eq!(streak["evicted"], 0, "{streak}");
    assert!(
        streak.get("evicted_from").is_none() && streak.get("evicted_through").is_none(),
        "{streak}"
    );
    let kept = streak["refusals"].as_array().unwrap();
    assert_eq!(kept.len(), STREAK_BOUND, "{streak}");
    assert_eq!(kept[0]["at_ms"], s(T + 95), "{streak}");
    assert_eq!(kept[0]["until"], T + 95 + 30, "{streak}");
}
