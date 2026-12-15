//! The cycle grant's parsers and thread read (#17447).

use super::*;
use crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER;
use crate::comment_trust::TrustPolicy;

const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";

fn policy() -> TrustPolicy {
    crate::comment_trust::TrustPolicy::new(
        crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
        Some("loom-self[bot]".to_string()),
        vec!["ci-user".to_string()],
    )
    .with_admins(crate::fleet_store::admins::Admins {
        logins: vec!["fleet-admin".to_string()],
        apps: Vec::new(),
        state: "test".to_string(),
    })
}

/// A REST comment record: `id`, `body`, and who wrote it.
fn record(id: u64, body: &str, login: &str, kind: &str, assoc: &str) -> Value {
    serde_json::json!({
        "id": id,
        "body": body,
        "user": {"login": login, "type": kind},
        "author_association": assoc,
    })
}

fn operator(id: u64, body: &str) -> Value {
    record(id, body, "rjwalters", "User", "OWNER")
}

fn outsider(id: u64, body: &str) -> Value {
    record(id, body, "drive-by", "User", "NONE")
}

fn fleet_app(id: u64, body: &str) -> Value {
    record(id, body, "loom-fleet-dispatch[bot]", "Bot", "NONE")
}

fn self_app(id: u64, body: &str) -> Value {
    record(id, body, "loom-self[bot]", "Bot", "NONE")
}

fn grant_body(head: &str, scope: &str) -> String {
    format!("<!-- loom:doctor-cycle-grant head={head} -->\n{scope}")
}

fn verdict(head: &str, at: &str) -> String {
    format!("**Changes Requested**\n<!-- loom:verdict-sha sha={head} verdict=changes-requested -->\n{at}")
}

#[test]
fn the_marker_is_the_first_line_and_names_a_well_formed_head() {
    let (head, scope) = parse(&grant_body(H1, "  the bias relay only \n")).unwrap();
    assert_eq!(head, H1);
    assert_eq!(scope, "the bias relay only");
    // A short head is accepted and lowercased, as every verdict marker is.
    let (head, scope) = parse("  <!-- loom:doctor-cycle-grant head=ABC1234 -->  ").unwrap();
    assert_eq!((head.as_str(), scope.as_str()), ("abc1234", ""));
    for prose in [
        format!("As I said before: {}", grant_body(H1, "x")),
        format!("{}\n{}", GRANT_MARKER, "x"),
        format!("<!-- loom:doctor-cycle-grant head={} -->\nfix", &H1[..6]),
        format!("<!-- loom:doctor-cycle-grant head={H1}1 -->\nfix"),
        "<!-- loom:doctor-cycle-grant head=not_hex -->\nfix".to_string(),
        "<!-- loom:doctor-cycle-grant consumed head=abc1234 routing=kept grant=1 -->".to_string(),
        "<!-- loom:doctor-cycle-grant -->".to_string(),
    ] {
        assert!(parse(&prose).is_none(), "{prose}");
    }
    let long: String = "x".repeat(SCOPE_MAX_CHARS + 500);
    assert_eq!(parse(&grant_body(H1, &long)).unwrap().1.chars().count(), SCOPE_MAX_CHARS);
}

#[test]
fn only_an_operator_s_grant_stands() {
    let p = policy();
    let body = grant_body(H1, "the ee key's finding only");
    let reading = read(&[operator(10, &body)], &p);
    let grant = reading.standing.unwrap();
    assert_eq!((grant.head.as_str(), grant.scope.as_str()), (H1, "the ee key's finding only"));
    assert_eq!((grant.id, grant.by.as_str(), grant.at), (10, "rjwalters", 0));
    assert!(reading.consumed.is_none());

    // An outsider's marker, a fleet App's and the daemon's own are prose:
    // nothing stands, so nothing can be consumed or admitted.
    for who in [
        outsider(10, &body),
        fleet_app(10, &body),
        self_app(10, &body),
    ] {
        let records = vec![who.clone(), self_app(11, &consumed_body(&grant, false))];
        let reading = read(&records, &p);
        assert!(reading.standing.is_none() && reading.consumed.is_none(), "{who}");
    }
    assert_eq!(read(&[], &p), Reading::default());
}

#[test]
fn a_consumption_record_spends_the_grant_and_describes_the_cycle() {
    let p = policy();
    let grant = read(&[operator(10, &grant_body(H1, "scope"))], &p)
        .standing
        .unwrap();
    let consumed = consumed_body(&grant, true);
    assert_eq!(parse_consumed(&consumed), Some((H1.to_string(), true, 10)));
    assert!(consumed.starts_with(CONSUMED_PREFIX));

    // Doctor pushes H2, a reviewer blocks it, and the daemon closes.
    let records = vec![
        operator(10, &grant_body(H1, "scope")),
        self_app(11, &consumed),
        self_app(12, "<!-- loom:pr-lease role=doctor -->\nlease"),
        fleet_app(13, &verdict(H2, "judge")),
        self_app(14, &format!("{DOCTOR_CYCLE_CAP_MARKER}\nParked")),
    ];
    let reading = read(&records, &p);
    assert!(reading.standing.is_none(), "spent: no pass without a fresh grant");
    let cycle = reading.consumed.unwrap();
    assert_eq!(
        (cycle.grant, cycle.head.as_str(), cycle.at, cycle.routing_removed),
        (10, H1, 1, true)
    );
    assert_eq!(cycle.comment, 11);
    assert_eq!(cycle.blocked_after.len(), 1, "the lease comment blocks nothing");
    assert_eq!(cycle.blocked_after[0].at, 3);
    assert_eq!(cycle.caps_after, vec![4]);

    // Before the close record: the produced head's block is due a record.
    let open = read(&records[..4], &p).consumed.unwrap();
    assert!(open.close_due(Some(H2)).is_some());
    assert!(open.close_due(Some(H1)).is_none(), "the granted head is not a produced head");
    assert!(open.close_due(None).is_none(), "no vouched head: nothing is touched");
    assert!(open
        .close_due(Some("3333333333333333333333333333333333333333"))
        .is_none());
    // After it, and on the granted head (Doctor pushed nothing), the cycle
    // still ended blocked, so the routing is owed.
    assert!(cycle.close_due(Some(H2)).is_none(), "a cap record follows the verdict");
    assert!(cycle.blocked_at_current(Some(H2)));
    let same = read(
        &[
            operator(10, &grant_body(H1, "s")),
            self_app(11, &consumed_body(&grant, true)),
            fleet_app(12, &verdict(H1, "key")),
        ],
        &p,
    )
    .consumed
    .unwrap();
    assert!(same.close_due(Some(H1)).is_none(), "the old cap record still stands");
    assert!(
        same.blocked_at_current(Some(H1)),
        "but the cycle ended blocked at the granted head"
    );
    assert!(!same.blocked_at_current(Some(H2)));
}

#[test]
fn a_newer_grant_supersedes_an_older_one_and_its_consumption() {
    let p = policy();
    let first = Grant {
        head: H1.into(),
        scope: String::new(),
        id: 10,
        by: "rjwalters".into(),
        at: 0,
    };
    let records = vec![
        operator(10, &grant_body(H1, "one")),
        self_app(11, &consumed_body(&first, false)),
        fleet_app(12, &verdict(H2, "judge")),
        operator(13, &grant_body(H2, "two")),
    ];
    let reading = read(&records, &p);
    assert_eq!(reading.standing.unwrap().scope, "two", "only the latest grant counts");
    assert!(reading.consumed.is_none());
}

#[test]
fn the_restored_record_round_trips() {
    let grant = Grant {
        head: H1.into(),
        scope: "s".into(),
        id: 7,
        by: "rjwalters".into(),
        at: 0,
    };
    let body = consumed_body(&grant, true);
    let restored = restored_body(&body).unwrap();
    assert_eq!(parse_consumed(&restored), Some((H1.to_string(), false, 7)));
    assert_eq!(restored.split_once('\n').unwrap().1, body.split_once('\n').unwrap().1);
    assert!(restored_body("prose").is_none());
}

#[test]
fn a_grant_matches_its_head_by_prefix_and_never_an_unknown_head() {
    let grant = Grant {
        head: H1.into(),
        scope: String::new(),
        id: 1,
        by: String::new(),
        at: 0,
    };
    assert!(grant.is_at(Some(H1)));
    assert!(grant.is_at(Some(&H1[..12])));
    assert!(!grant.is_at(Some(H2)));
    assert!(!grant.is_at(None));
    assert!(!grant.is_at(Some("")));
}
