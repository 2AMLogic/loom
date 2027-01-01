//! Fixed-clock issue draw and captain claims (#18137).

use super::*;
use crate::fleet_dispatch::proto::RefusalReason;
use crate::fleet_dispatch::table::{ClaimDecision, Inputs as ClaimInputs, Mono, Policy, Table};
use crate::fleet_dispatch::worker::release_inputs;
use crate::stale_blocked::batch::parse_ref_state;
use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
use crate::step_dispatch::reeval_ladder::{advance, parse};
use crate::step_dispatch::tick::step_inputs;

const ROLE: StepRole = StepRole::ChampionPromote;
const LOCAL: &str = "acme/widgets";
const PARKED: &[&str] = &["loom:curated", "loom:blocked"];
const OPEN: &str = r#"{"state":"open"}"#;
const CLOSED: &str = r#"{"state":"closed","closed_at":"2027-01-01T12:01:00Z"}"#;
const MERGED: &str = r#"{"state":"closed","pull_request":{"merged_at":"2027-01-01T12:01:00Z"}}"#;
const ABANDONED: &str = r#"{"state":"closed","pull_request":{"merged_at":null}}"#;

fn at(minute: i64) -> DateTime<Utc> {
    parse_time(Some("2027-01-01T12:00:00Z")).unwrap() + chrono::Duration::minutes(minute)
}

fn clock(minute: u64) -> Mono {
    Mono(Duration::from_secs(120 + 60 * minute))
}

fn parked(refs: &str) -> String {
    format!(
        "<!-- loom:park Blocked by: {refs} by=curator at=2027-01-01T10:00:00Z -->\n\
         <!-- loom:reeval step=champion_promote rung=9 next=2027-01-07T12:00:00Z -->"
    )
}

fn tick(body: &str, labels: &[&str], answers: &[(u64, &str)]) -> Gathered {
    let rows = [row(5, labels, body, false)];
    let mut items = classify_rows(&rows, &IssueFacts::default());
    blockers::fill(&mut items, &rows, LOCAL, |repo, number| {
        assert_eq!(repo, LOCAL);
        let (_, reply) = answers.iter().find(|(n, _)| *n == number)?;
        parse_ref_state(reply).ok()
    });
    let inputs = draw_inputs(items, &rows, |_, _| None);
    Gathered {
        reevals: ladder_state_for_draw(&rows, at(1), &HashMap::new(), &inputs),
        inputs,
        ..Default::default()
    }
}

fn subject(g: &Gathered) -> &Item {
    &g.inputs
        .iter()
        .find(|i| i.item.issue == Some(5))
        .unwrap()
        .item
}

fn claim_inputs(g: &Gathered) -> ClaimInputs {
    let item = subject(g);
    let claim = step_inputs(item.step().unwrap(), item).unwrap();
    // Both workers cross the same wire as a real claim.
    let wire = serde_json::to_value(claim.fingerprint).unwrap();
    ClaimInputs::from_wire(Some(&claim.kind), Some(&serde_json::from_value(wire).unwrap())).unwrap()
}

fn claim(captain: &mut Table, crew: &str, at: u64, g: &Gathered) -> ClaimDecision {
    captain
        .claim_with_inputs(clock(at), crew, LOCAL, 5, ROLE.as_str(), Some(&claim_inputs(g)))
        .0
}

fn granted(decision: ClaimDecision) -> String {
    match decision {
        ClaimDecision::Granted { assignment_id, .. } => assignment_id,
        other => panic!("expected grant, got {other:?}"),
    }
}

/// Start the timer with an actual blocked release. Cache the resulting
/// refusal on one worker and optionally mirror the same future rung.
fn waiting(g: &Gathered) -> (Table, OutcomeLedger) {
    let mut captain =
        Table::new("epoch", Policy::default(), Mono(Duration::ZERO), Default::default());
    let id = granted(claim(&mut captain, "first", 0, g));
    let inputs = claim_inputs(g);
    let release = release_inputs(Some(&inputs), "noop", Some("blocked"), None).unwrap();
    assert!(
        captain
            .release_with_inputs(clock(0), "first", &id, "noop", Some(release))
            .known
    );
    let ClaimDecision::Refused {
        reason,
        retry_after_s,
        ..
    } = claim(&mut captain, "local", 0, g)
    else {
        panic!("initial hold missing");
    };
    assert_eq!(reason, RefusalReason::Unchanged);
    let mut ledger = OutcomeLedger::default();
    if let Some(rung) = g.reevals.get(&5) {
        ledger.mirror_ladder(5, rung, at(0));
    }
    ledger.arm_captain(
        5,
        ROLE,
        at(0) + chrono::Duration::seconds(retry_after_s.try_into().unwrap()),
        inputs.fingerprint.claim_revision(&inputs.kind),
        subject(g).step(),
        at(0),
    );
    (captain, ledger)
}

#[test]
fn the_first_resolved_tick_draws_and_claims_on_either_worker_once() {
    let body = parked("#7, #8");
    let before = tick(&body, PARKED, &[(7, CLOSED), (8, OPEN)]);
    for last in [CLOSED, MERGED] {
        for worker in ["local", "peer"] {
            let (mut captain, local) = waiting(&before);
            let peer = OutcomeLedger::default();
            let ledger = if worker == "local" { &local } else { &peer };
            assert!(weigh_gathered(&before, ledger, at(1)).pool.is_empty());
            let after = tick(&body, PARKED, &[(7, CLOSED), (8, last)]);
            assert!(after.reevals[&5].next > at(1));
            assert!(captain
                .cooldown(clock(1), LOCAL, 5, ROLE.as_str())
                .is_some());
            let draw = weigh_gathered(&after, ledger, at(1));
            assert_eq!(draw.pool.len(), 1);
            let picked = &draw.pool[0];
            assert_eq!(picked.step, Step::ChampionReevaluate);
            assert_eq!(picked.item.state, ItemState::Blocked);
            assert_eq!(after.inputs[0].labels, PARKED);
            let id = granted(claim(&mut captain, worker, 1, &after));
            let release =
                release_inputs(Some(&claim_inputs(&after)), "noop", Some("blocked"), None);
            assert!(
                captain
                    .release_with_inputs(clock(1), worker, &id, "noop", release)
                    .known
            );
            let (next, rung) = advance(&body, ROLE, at(1), None, picked.item.hold_observation);
            assert_eq!(parse(&next).as_slice(), std::slice::from_ref(&rung));
            assert_eq!(rung.rung, 10);
            let same = tick(&next, PARKED, &[(7, CLOSED), (8, last)]);
            assert!(weigh_gathered(&same, &peer, at(2)).pool.is_empty());
            let mut mirror = OutcomeLedger::default();
            mirror.mirror_ladder(5, &rung, at(1));
            assert!(weigh_gathered(&after, &mirror, at(2)).pool.is_empty());
            assert!(matches!(
                claim(&mut captain, "peer", 2, &same),
                ClaimDecision::Refused {
                    reason: RefusalReason::Unchanged,
                    ..
                }
            ));
        }
    }
}

#[test]
fn a_new_closure_lifts_the_written_rung_but_label_or_reference_order_cannot() {
    let body = parked("#7, #8");
    let first = tick(&body, PARKED, &[(7, CLOSED), (8, CLOSED)]);
    let (next, _) = advance(&body, ROLE, at(1), None, first.inputs[0].item.hold_observation);
    let next = next.replace("#7, #8", "#8, ACME/widgets#7, #7");
    let labels = &["loom:blocked", "loom:curated", "loom:important"];
    let draw = |last| {
        let g = tick(&next, labels, &[(7, CLOSED), (8, last)]);
        weigh_gathered(&g, &OutcomeLedger::default(), at(3))
            .pool
            .len()
    };
    assert_eq!(draw(CLOSED), 0);
    assert_eq!(draw(OPEN), 0);
    assert_eq!(draw(&CLOSED.replace("12:01", "12:02")), 1);
}

#[test]
fn gitea_zero_merge_time_does_not_resolve_an_abandoned_pr() {
    for (merged, expected) in [(false, "CLOSED_UNMERGED"), (true, "MERGED")] {
        let row = serde_json::json!({
            "state": "closed",
            "pull_request": {"merged": merged, "merged_at": "0001-01-01T00:00:00Z"}
        });
        assert_eq!(blockers::gitea_state(&row).unwrap().state, expected);
    }
}

#[test]
fn an_open_unread_or_abandoned_blocker_cannot_lift_a_future_rung() {
    let body = parked("#7, #8");
    for state in [OPEN, ABANDONED, "{}", "invalid json"] {
        let g = tick(&body, PARKED, &[(7, CLOSED), (8, state)]);
        assert_eq!(g.inputs[0].item.hold_observation, None);
        let gate = g
            .cooldowns(&OutcomeLedger::default(), at(1))
            .gate(5, ROLE)
            .unwrap();
        assert_eq!(gate.source, CooldownCause::ForgeLadder);
        assert_eq!(gate.until, at(6 * 24 * 60));
    }
}

#[test]
fn once_due_labels_and_partial_resolution_lift_the_captain_independently() {
    let body = parked("#7, #8").replace("2027-01-07", "2027-01-01");
    let open = [(7, OPEN), (8, OPEN)];
    let before = tick(&body, PARKED, &open);
    for (labels, answers, changed) in [
        (PARKED, open, false),
        (&["loom:blocked", "loom:curated"], open, false),
        (&["loom:blocked", "loom:curated", "loom:important"], open, true),
        (PARKED, [(7, CLOSED), (8, OPEN)], true),
        (PARKED, [(7, ABANDONED), (8, OPEN)], true),
    ] {
        let (mut captain, local) = waiting(&before);
        let after = tick(&body, labels, &answers);
        assert!(after.inputs[0].item.hold_observation.is_none());
        assert_eq!(weigh_gathered(&after, &local, at(1)).pool.len(), usize::from(changed));
        assert_eq!(
            matches!(claim(&mut captain, "peer", 1, &after), ClaimDecision::Granted { .. }),
            changed
        );
    }
    let (mut captain, _) = waiting(&before);
    let unread = tick(&body, PARKED, &[(7, "bad"), (8, OPEN)]);
    assert!(matches!(claim(&mut captain, "peer", 1, &unread), ClaimDecision::Refused { .. }));
    granted(claim(&mut captain, "peer", 31, &before));
}

#[test]
fn curator_unpark_changes_kind_and_escapes_the_old_rung_and_hold() {
    let body = parked("#7");
    let before = tick(&body, PARKED, &[(7, OPEN)]);
    let (mut captain, local) = waiting(&before);
    let unparked = tick(&body, &["loom:curated"], &[(7, CLOSED)]);
    let draw = weigh_gathered(&unparked, &local, at(1));
    assert_eq!(draw.pool[0].step, Step::ChampionPromote);
    granted(claim(&mut captain, "local", 1, &unparked));
    let sent =
        release_inputs(Some(&claim_inputs(&unparked)), "noop", Some("blocked"), None).unwrap();
    assert_eq!(sent.kind, "champion_promote");
}

#[test]
fn early_review_cannot_override_other_exclusions_or_a_failure() {
    let body = parked("#7");
    for label in ["loom:operator", "loom:frozen", "external", "loom:issue"] {
        let g = tick(&body, &["loom:curated", "loom:blocked", label], &[(7, CLOSED)]);
        assert!(g.inputs[0].item.inputs.is_none());
        assert!(weigh_gathered(&g, &OutcomeLedger::default(), at(1))
            .pool
            .is_empty());
    }
    let g = tick(&body, PARKED, &[(7, CLOSED)]);
    let mut ledger = OutcomeLedger::default();
    ledger.arm_captain(5, ROLE, at(20), None, None, at(0));
    assert_eq!(weigh_gathered(&g, &ledger, at(1)).pool.len(), 1);
    ledger.arm(5, ROLE, at(20), CooldownCause::FastFail, at(0));
    assert!(weigh_gathered(&g, &ledger, at(1)).pool.is_empty());
    for (outcome, lifted) in [("failed", false), ("noop", true)] {
        let mut captain =
            Table::new("epoch", Policy::default(), Mono(Duration::ZERO), Default::default());
        let id = granted(captain.claim(clock(0), "old", LOCAL, 5, ROLE.as_str()));
        assert!(
            captain
                .release_with_inputs(clock(0), "old", &id, outcome, None)
                .known
        );
        assert_eq!(
            matches!(claim(&mut captain, "peer", 1, &g), ClaimDecision::Granted { .. }),
            lifted
        );
    }
}

/// Exercise the real tick snapshot, cached roster, conditional state reader
/// and weighted draw. Both repos have a #7. Only the remote one is named.
#[test]
#[serial_test::serial(loom_config_env)]
fn remote_blockers_follow_the_fleet_roster_and_never_fall_back_to_local_numbers() {
    use crate::discovery::{mirror::Fetched, Chain, Discovery, Mode, Tier};
    use crate::env_test_support::EnvGuard;
    use crate::fleet_store::{self, test_support};
    use crate::forge_mirror::client::Conditional;
    use crate::sweep_registry::test_support::{forge_probing_registry, write_config};
    use serde_json::json;
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = EnvGuard::set("HOME", root)
        .and_set("LOOM_LISTING_CACHE_DIR", Some(root.join("etag").as_os_str()))
        .and_set("LOOM_FLEET_REPO", Some("acme/fleet".as_ref()))
        .and_set("LOOM_FLEET_REF", Some("main".as_ref()))
        .and_set("LOOM_REPO", Some(LOCAL.as_ref()))
        .and_set("LOOM_GH_BIN", None)
        .and_set("LOOM_FORGE_TYPE", Some("github".as_ref()))
        .and_set("GH_HOST", None);
    let roster = json!({
        "_generated": {"schema_version": 1}, "root": root, "state": {}, "config": {"defaults": {}},
        "repos": [
            {"name":"widgets", "remote":"git@github.com:acme/widgets.git", "fleet":true, "weight":1},
            {"name":"other", "remote":"https://github.com/Acme/Other.git", "fleet":true, "weight":1},
            {"name":"private", "remote":"https://github.com/acme/private", "firewall":true}
        ]
    });
    let forge = test_support::FakeForge::new(
        [(fleet_store::FLEET_JSON_PATH.to_string(), roster.to_string())].into(),
    );
    let location = test_support::location();
    let cache = fleet_store::default_cache_dir(&location).unwrap();
    fleet_store::fetch::sync(&forge, &cache, &location, at(0)).unwrap();
    write_config(root, r#"{"champion":{"mergeMode":"direct"}}"#);
    let registry = Arc::new(Mutex::new(forge_probing_registry(
        root,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$*" in
  *repos/acme/other/issues/7*) echo other >> reads; printf 'HTTP/2.0 200 OK\r\n\r\n'; cat other ;;
  *repos/acme/widgets/issues/7*) echo local >> reads; printf 'HTTP/2.0 200 OK\r\n\r\n{"state":"closed"}' ;;
  *'/issues/7'*) echo outside >> reads; exit 1 ;;
  *) exit 1 ;;
esac
"#,
    )));
    let gather_tick = |remote: &str| {
        fs::write(root.join("other"), remote).unwrap();
        let issue = |n, refs| {
            json!({
                "number": n, "type":"issue", "state":"open", "labels":PARKED,
                "labels_at":{"loom:blocked":at(0)}, "body": parked(refs),
                "author":"alice", "author_association":"MEMBER", "comments":0
            })
        };
        let body = json!({"repos": {LOCAL: {
            "status": "ok",
            "watermark":{"known":true, "repo":LOCAL, "served_at":at(1), "last_reconciled_at":at(0)},
            "items":[issue(5, "ACME/other#7"), issue(6, "acme/private#7"), issue(8, "else/other#7"),
                     issue(9, "#7, acme/other#7")]
        }}});
        let snapshot = Discovery::default().begin_mirror_tick_with(
            Chain::fleet(Mode::Worklist, Tier::Gateway),
            at(1),
            |_| Fetched {
                outcome: Ok(Conditional::Modified { etag: None, body }),
                latency: Duration::ZERO,
            },
        );
        gather(
            root,
            &registry,
            &snapshot,
            |_| false,
            &Default::default(),
            &mut StageEntryProvider::load(None, 0),
            at(1),
        )
        .unwrap()
        .unwrap()
    };
    let before = gather_tick(OPEN);
    let (mut captain, local) = waiting(&before);
    assert!(weigh_gathered(&before, &local, at(1)).pool.is_empty());
    let after = gather_tick(MERGED);
    let draw = weigh_gathered(&after, &local, at(1));
    let mut ids: Vec<_> = draw.pool.iter().map(|c| c.item.issue.unwrap()).collect();
    ids.sort_unstable();
    assert_eq!(ids, [5, 9]);
    granted(claim(&mut captain, "local", 1, &after));
    let reads = fs::read_to_string(root.join("reads")).unwrap();
    let mut lines = reads.lines().collect::<Vec<_>>();
    lines.sort_unstable();
    assert_eq!(lines, ["local", "local", "other", "other"]);
}
