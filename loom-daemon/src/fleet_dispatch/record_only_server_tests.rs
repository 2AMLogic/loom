//! #18065: the captain's side of a claim on its record alone.

use super::*;

/// The two steps that can be held on the record alone.
const RECORD_STEPS: [&str; 2] = ["curator", "champion_promote"];

fn ask(s: &Server<StaticIdentity>, host: &str, path: &str, body: &Value) -> Value {
    let (reply, _) = s.handle(host, path, body.to_string().as_bytes());
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

fn claim_record_only(s: &Server<StaticIdentity>, host: &str, item: u64, step: &str) -> Value {
    let mut body = claim_body(host, item, step);
    body["record_only"] = json!(true);
    ask(s, host, "/v1/claim", &body)
}

fn read_held(s: &Server<StaticIdentity>, host: &str, item: u64) -> Value {
    ask(s, host, "/v1/held", &json!({"host_id": host, "repo": "acme/w", "item": item}))
}

/// Close the write gate: A's Builder claim of `item` is refused by GitHub.
fn block_content(s: &Server<StaticIdentity>, item: u64) {
    let id = granted_id(&ask_claim(s, A, item, "builder"));
    let refusal = blocked_refusal(A, &id, Some(600));
    assert_eq!(ask(s, A, "/v1/refuse", &refusal)["known"], json!(true));
}

/// Through a closed gate, a record-only claim of either step is granted and
/// says so; the same claim not asking, or a step that is never record-only,
/// waits for the gate as before.
#[test]
fn a_record_only_claim_passes_a_closed_gate_and_only_for_its_two_steps() {
    let s = open_server("node-a");
    block_content(&s, 1);
    for (item, step) in [(7, RECORD_STEPS[0]), (8, RECORD_STEPS[1])] {
        assert_eq!(ask_claim(&s, B, item, step)["reason"], json!("write_held"), "not asked");
        let granted = claim_record_only(&s, B, item, step);
        assert_eq!(granted["granted"], json!(true), "{granted}");
        assert_eq!(granted["record_only"], json!(true), "{granted}");
        let held = read_held(&s, A, item);
        assert_eq!((held["held"].clone(), held["record_only"].clone()), (json!(true), json!(true)));
    }
    for (item, step) in [(9, "judge"), (10, "builder"), (11, "champion_merge")] {
        let refused = claim_record_only(&s, B, item, step);
        assert_eq!(refused["reason"], json!("write_held"), "{step}: {refused}");
    }
}

/// An older worker never asks, so it is never granted record-only, and it is
/// refused `held` while another host's record-only claim stands.
#[test]
fn an_older_worker_is_refused_by_a_record_only_row() {
    let s = open_server("node-a");
    for (item, step) in [(7, RECORD_STEPS[0]), (8, RECORD_STEPS[1])] {
        granted_id(&claim_record_only(&s, A, item, step));
        let refused = ask_claim(&s, B, item, step);
        assert_eq!(refused["reason"], json!("held"), "{refused}");
        let plain = ask_claim(&s, B, item + 10, step);
        assert_eq!(plain["granted"], json!(true));
        assert!(plain.get("record_only").is_none(), "{plain}");
        assert!(read_held(&s, B, item + 10).get("record_only").is_none());
    }
}

/// The end of a record-only claim is remembered, so a reader can tell a claim
/// whose holder is gone from one the record never had; a new grant forgets it.
#[test]
fn the_end_of_a_record_only_claim_is_reported_until_the_next_grant() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    assert!(read_held(&s, A, 7).get("record_only_ended_s").is_none(), "never held");

    // Released by its holder.
    let id = granted_id(&claim_record_only(&s, A, 7, "curator"));
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "verdict"});
    assert_eq!(ask(&s, A, "/v1/release", &release)["known"], json!(true));
    clock.set(130);
    let free = read_held(&s, B, 7);
    assert_eq!(
        (free["held"].clone(), free["record_only_ended_s"].clone()),
        (json!(false), json!(30))
    );

    // Expired: a dead host never releases.
    granted_id(&claim_record_only(&s, A, 8, "champion_promote"));
    clock.set(130 + 1201);
    let lapsed = read_held(&s, B, 8);
    assert_eq!(lapsed["held"], json!(false), "{lapsed}");
    assert!(lapsed["record_only_ended_s"].is_u64(), "{lapsed}");

    // A commented claim leaves no such end, and a new grant clears one.
    let id = granted_id(&ask_claim(&s, A, 9, "curator"));
    let release = json!({"host_id": A, "assignment_id": id, "outcome": "verdict"});
    ask(&s, A, "/v1/release", &release);
    assert!(read_held(&s, B, 9).get("record_only_ended_s").is_none());
    let id = granted_id(&ask_claim(&s, B, 7, "curator"));
    let release = json!({"host_id": B, "assignment_id": id, "outcome": "verdict"});
    ask(&s, B, "/v1/release", &release);
    assert!(read_held(&s, A, 7).get("record_only_ended_s").is_none());
}

/// `next` offers a worker that asks its Curator and promotion steps on the
/// record alone through a closed gate; one that does not ask gets nothing.
#[test]
fn next_offers_record_only_steps_through_a_closed_gate_only_when_asked() {
    let clock = Arc::new(ManualClock::default());
    let s = server(identity("node-a"), Arc::clone(&clock));
    clock.set(100);
    let mut snap = next_snapshot("acme/w", &[7, 8]);
    for row in &mut snap.rows {
        row.labels = vec!["loom:triage".to_string()];
    }
    s.queue().refresh_repos([&snap]);
    block_content(&s, 1);
    assert!(offered(&ask_next(&s, B, 2, &["curator"])).is_empty());
    let mut body = next_body(B, 2, &["curator"]);
    body["record_only"] = json!(true);
    let answer = ask(&s, B, "/v1/next", &body);
    assert_eq!(offered(&answer), [("acme/w".into(), 7), ("acme/w".into(), 8)], "{answer}");
    for a in answer["assignments"].as_array().unwrap() {
        assert_eq!((a["step"].clone(), a["record_only"].clone()), (json!("curator"), json!(true)));
    }
    assert_eq!(read_held(&s, A, 7)["record_only"], json!(true));
}

/// A restarted captain rebuilds a row as record-only from the heartbeat.
#[test]
fn a_heartbeat_rebuilds_a_record_only_row() {
    let s = open_server("node-a");
    let live = json!([
        {"repo":"acme/w","item":7,"step":"curator","assignment_id":"a-old","record_only":true},
        {"repo":"acme/w","item":8,"step":"curator","assignment_id":"a-older"}
    ]);
    ask(&s, A, "/v1/heartbeat", &hb_body(A, live, 4));
    assert_eq!(read_held(&s, B, 7)["record_only"], json!(true));
    assert!(read_held(&s, B, 8).get("record_only").is_none());
}
