use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

/// Records every (url, key, body) and answers from a script.
struct Fake {
    seen: Mutex<Vec<(String, String, String)>>,
    answers: Vec<Result<(u16, String), String>>,
}

impl Fake {
    fn new(answers: Vec<Result<(u16, String), String>>) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            answers,
        }
    }

    fn calls(&self) -> Vec<(String, String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Transport for Fake {
    fn post_json(&self, url: &str, key: &str, body: &str) -> Result<(u16, String), String> {
        self.seen
            .lock()
            .unwrap()
            .push((url.to_owned(), key.to_owned(), body.to_owned()));
        self.answers[self.seen.lock().unwrap().len() - 1].clone()
    }
}

fn ok(body: &str) -> Result<(u16, String), String> {
    Ok((200, body.to_owned()))
}

#[test]
fn curation_request_shape_and_key_stability() {
    let (a, ka) = curation_request("2AMLogic/loom", 12, 5);
    assert_eq!(
        a,
        serde_json::json!({
            "repo": "2amlogic/loom",
            "number": 12,
            "points": "5",
            "idempotency_key": ka,
        })
    );
    let (_b, kb) = curation_request("2amlogic/loom", 12, 5);
    assert_eq!(ka, kb, "the same projection must replay");
    let (_, kc) = curation_request("2amlogic/loom", 12, 8);
    assert_ne!(ka, kc, "a re-estimate is a new call, not a replay");
    let (_, kd) = curation_request("2amlogic/other", 12, 5);
    assert_ne!(ka, kd);
}

#[test]
fn notify_request_shape_and_key_stability() {
    let (a, ka) = notify_request("2AMLogic/loom", 30, 29);
    assert_eq!(
        a,
        serde_json::json!({
            "repo": "2amlogic/loom",
            "number": 30,
            "closed": 29,
            "idempotency_key": ka,
        })
    );
    let (_, kb) = notify_request("2amlogic/loom", 30, 29);
    assert_eq!(ka, kb);
    let (_, kc) = notify_request("2amlogic/loom", 30, 28);
    assert_ne!(ka, kc, "one key per dependent-and-blocker pair");
}

#[test]
fn complete_curation_posts_the_documented_contract() {
    let fake = Fake::new(vec![ok(
        r#"{"number":12,"points":"5","previous_points":["points:2"],
            "curated":true,"changed":true,"replayed":false}"#,
    )]);
    let broker = Broker::with_transport("http://broker.example", "k1", &fake);
    let out = broker.complete_curation("2AMLogic/loom", 12, 5).unwrap();
    assert!(out.curated && out.changed && !out.replayed);
    assert_eq!(out.previous_points, vec!["points:2".to_owned()]);
    let (url, key, body) = &fake.calls()[0];
    assert_eq!(url, "http://broker.example/v1/complete_curation");
    assert_eq!(key, "k1");
    let v: Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["repo"], "2amlogic/loom");
    assert_eq!(v["number"], 12);
    assert_eq!(v["points"], "5");
    assert!(v["idempotency_key"].as_str().is_some_and(|k| !k.is_empty()));
}

#[test]
fn notify_posts_the_documented_contract_and_parses_a_null_comment() {
    let fake = Fake::new(vec![ok(
        r#"{"number":30,"closed":29,"unblocked":false,"comment":null,"replayed":false}"#,
    )]);
    let broker = Broker::with_transport("https://b.example/", "k1", &fake);
    let out = broker
        .notify_cleared_blocker("2AMLogic/loom", 30, 29)
        .unwrap();
    assert!(!out.unblocked && out.comment.is_none());
    let (url, _, _) = &fake.calls()[0];
    assert_eq!(url, "https://b.example/v1/notify_cleared_blocker");
}

#[test]
fn refusals_transport_and_unreadable_answers_map_to_distinct_errors() {
    let fake = Fake::new(vec![
        Err("dns: no such host".to_owned()),
        Ok((
            403,
            r#"{"error":"label_refused","detail":"carries loom:operator","status":403,"request_id":"r-1"}"#
                .to_owned(),
        )),
        Ok((502, "not json".to_owned())),
        ok("also not the documented shape"),
    ]);
    let broker = Broker::with_transport("http://x", "k", &fake);
    let e = broker.complete_curation("r", 1, 2).unwrap_err();
    assert!(matches!(e, BrokerError::Transport(_)), "{e:?}");
    let e = broker.complete_curation("r", 1, 2).unwrap_err();
    assert_eq!(
        e,
        BrokerError::Refused {
            status: 403,
            code: "label_refused".to_owned(),
            detail: "carries loom:operator".to_owned(),
            request_id: Some("r-1".to_owned()),
            applied: None,
        }
    );
    assert!(
        e.to_string()
            .contains("403 label_refused): carries loom:operator"),
        "{}",
        e
    );
    let e = broker.complete_curation("r", 1, 2).unwrap_err();
    assert!(
        matches!(e, BrokerError::Refused { status: 502, ref code, ref detail, request_id: None, applied: None } if code == "unknown" && detail.is_empty()),
        "{e:?}"
    );
    assert_eq!(e.to_string(), "fleet broker refused (502 unknown)");
    let e = broker.complete_curation("r", 1, 2).unwrap_err();
    assert!(matches!(e, BrokerError::Unreadable(_)), "{e:?}");
}

/// The broker's one error shape (2am#9336): `detail` on a 4xx, neither on a
/// 5xx but a `request_id` that finds the log line, and `applied` on a marker
/// edit that failed after a write. The sketch's `message` is not read.
#[test]
fn a_marker_edit_refusal_reads_detail_request_id_and_the_confirmed_steps() {
    let edit = |fake: &Fake| {
        Broker::with_transport("http://x", "k", fake).apply_marker_edit(
            "acme/widgets",
            7,
            Some("b"),
            &[],
            &[],
        )
    };
    let request_id = |status: u16, answer: &str| -> BrokerError {
        let fake = Fake::new(vec![Ok((status, answer.to_owned()))]);
        edit(&fake).unwrap_err()
    };

    let e = request_id(
        403,
        r#"{"error":"pr_target_rejected","detail":"acme/widgets#7 is a pull request; v1 writes to issues only","status":403,"request_id":"r-2"}"#,
    );
    assert_eq!(
        e.to_string(),
        "fleet broker refused (403 pr_target_rejected): acme/widgets#7 is a pull request; v1 \
         writes to issues only"
    );

    let e = request_id(
        502,
        r#"{"error":"partially_applied","status":502,"request_id":"r-3","applied":{"body":true,"labels_added":["loom:blocked"],"labels_removed":[]}}"#,
    );
    assert_eq!(
        e,
        BrokerError::Refused {
            status: 502,
            code: "partially_applied".to_owned(),
            detail: String::new(),
            request_id: Some("r-3".to_owned()),
            applied: Some(Box::new(AppliedSteps {
                body: true,
                labels_added: vec!["loom:blocked".to_owned()],
                labels_removed: vec![],
            })),
        }
    );
    assert_eq!(
        e.to_string(),
        "fleet broker refused (502 partially_applied); the broker kept its reason for its log, \
         under request_id r-3; confirmed on the issue before the failure: body written, labels \
         added [loom:blocked], labels removed []; re-run the command to finish the edit"
    );

    let e = request_id(502, r#"{"error":"github_error","status":502,"request_id":"r-4"}"#);
    assert_eq!(
        e.to_string(),
        "fleet broker refused (502 github_error); the broker kept its reason for its log, under \
         request_id r-4"
    );

    // A failure with no confirmed step says nothing about the issue.
    let e = request_id(
        502,
        r#"{"error":"partially_applied","status":502,"request_id":"r-5","applied":{"body":false,"labels_added":[],"labels_removed":[]}}"#,
    );
    assert_eq!(e.applied(), Some(&AppliedSteps::default()));
    assert!(!e.to_string().contains("confirmed on the issue"), "{}", e);

    // An `applied` that is not the documented shape confirms nothing.
    let e = request_id(502, r#"{"error":"partially_applied","applied":"yes"}"#);
    assert_eq!(e.applied(), None);
    assert!(!e.to_string().contains("confirmed on the issue"), "{}", e);

    // The sketch's `message` was never the broker's field name.
    let e = request_id(403, r#"{"error":"label_refused","message":"codex-pilot"}"#);
    assert_eq!(e.to_string(), "fleet broker refused (403 label_refused)");
}

#[test]
fn key_resolution_env_wins_then_file_then_actionable_error() {
    assert_eq!(resolve_key(Some("  env-key  "), None).unwrap(), "env-key");
    assert_eq!(
        resolve_key(Some("has space"), None).unwrap_err(),
        format!("{KEY_ENV} contains whitespace or control characters")
    );

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("k");
    std::fs::write(&file, "file-key\nsecond-line\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(resolve_key(None, Some(file.to_str().unwrap())).unwrap(), "file-key");
    assert_eq!(resolve_key(Some(""), Some(file.to_str().unwrap())).unwrap(), "file-key");

    let loose = dir.path().join("loose");
    std::fs::write(&loose, "k\n").unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
    let e = resolve_key(None, Some(loose.to_str().unwrap())).unwrap_err();
    assert!(e.contains("0600"), "{e}");

    let e = resolve_key(None, Some(dir.path().join("missing").to_str().unwrap())).unwrap_err();
    assert!(e.contains(KEY_ENV) && e.contains("fleetroleskey"), "{e}");
}

// ---- #14464: the park and decision marker edit ------------------------------

#[test]
fn marker_edit_request_shape_and_key_stability() {
    let body = "prose\n<!-- loom:park Blocked by: #3 by=curator at=2026-01-01T00:00:00Z -->\n";
    let (add, remove) = (vec!["loom:blocked".to_owned()], vec!["loom:building".to_owned()]);
    let (a, ka) = marker_edit_request("2AMLogic/loom", 32, Some(body), &add, &remove);
    assert_eq!(
        a,
        serde_json::json!({
            "repo": "2amlogic/loom",
            "number": 32,
            "body": body,
            "add_labels": ["loom:blocked"],
            "remove_labels": ["loom:building"],
            "idempotency_key": ka,
        })
    );
    let (_, kb) = marker_edit_request("2amlogic/loom", 32, Some(body), &add, &remove);
    assert_eq!(ka, kb, "a re-send of one edit must replay");
    let (_, kc) = marker_edit_request("2amlogic/loom", 32, Some("another body"), &add, &remove);
    assert_ne!(ka, kc, "a differently composed body is a new call");
    let (_, kd) = marker_edit_request("2amlogic/loom", 32, Some(body), &add, &[]);
    assert_ne!(ka, kd, "another label list is a new call");
    let (_, ke) = marker_edit_request("2amlogic/other", 32, Some(body), &add, &remove);
    assert_ne!(ka, ke, "another repository is a new call");
}

#[test]
fn marker_edit_request_leaves_the_body_alone_as_null() {
    let (a, _) =
        marker_edit_request("acme/role-probe", 12, None, &["loom:blocked".to_owned()], &[]);
    assert!(a["body"].is_null(), "{}", a);
    assert_eq!(a["add_labels"], serde_json::json!(["loom:blocked"]));
    assert_eq!(a["remove_labels"], serde_json::json!([]));
}

#[test]
fn marker_edit_keys_do_not_confuse_a_comma_inside_a_label_with_a_list() {
    let one = vec!["a,b".to_owned()];
    let two = vec!["a".to_owned(), "b".to_owned()];
    let (_, k1) = marker_edit_request("acme/role-probe", 12, None, &one, &[]);
    let (_, k2) = marker_edit_request("acme/role-probe", 12, None, &two, &[]);
    assert_ne!(k1, k2);
}

#[test]
fn apply_marker_edit_posts_the_documented_contract_and_returns_the_read_back() {
    let fake = Fake::new(vec![ok(
        r#"{"number":12,"body_changed":true,"labels_added":["loom:blocked"],
            "labels_removed":["loom:building"],"replayed":false}"#,
    )]);
    let broker = Broker::with_transport("http://broker.example", "k1", &fake);
    let out = broker
        .apply_marker_edit(
            "2AMLogic/loom",
            12,
            Some("body"),
            &["loom:blocked".to_owned()],
            &["loom:building".to_owned()],
        )
        .unwrap();
    assert_eq!(
        out,
        MarkerEdit {
            number: 12,
            body_changed: true,
            labels_added: vec!["loom:blocked".to_owned()],
            labels_removed: vec!["loom:building".to_owned()],
            replayed: false,
        }
    );
    let (url, key, body) = &fake.calls()[0];
    assert_eq!(url, "http://broker.example/v1/apply_marker_edit");
    assert_eq!(key, "k1");
    let v: Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["repo"], "2amlogic/loom");
    assert_eq!(v["number"], 12);
    assert_eq!(v["body"], "body");
    assert!(v["idempotency_key"].as_str().is_some_and(|k| !k.is_empty()));
}

#[test]
fn apply_marker_edit_fails_closed_on_every_unusable_answer() {
    let fake = Fake::new(vec![
        Err("connection refused".to_owned()),
        Ok((
            403,
            r#"{"error":"label_refused","detail":"codex-pilot is not a loom: label","status":403,"request_id":"r-6"}"#
                .to_owned(),
        )),
        Ok((502, "bad gateway".to_owned())),
        ok(r#"{"body_changed":true}"#),
        ok(r#"{"number":13,"body_changed":true}"#),
    ]);
    let broker = Broker::with_transport("http://x", "k", &fake);
    let edit = || broker.apply_marker_edit("acme/role-probe", 12, Some("b"), &[], &[]);
    assert!(matches!(edit().unwrap_err(), BrokerError::Transport(_)));
    assert_eq!(
        edit().unwrap_err(),
        BrokerError::Refused {
            status: 403,
            code: "label_refused".to_owned(),
            detail: "codex-pilot is not a loom: label".to_owned(),
            request_id: Some("r-6".to_owned()),
            applied: None,
        }
    );
    assert!(matches!(edit().unwrap_err(), BrokerError::Refused { status: 502, .. }));
    assert!(matches!(edit().unwrap_err(), BrokerError::Unreadable(_)), "no number");
    assert!(
        matches!(edit().unwrap_err(), BrokerError::Unreadable(_)),
        "an answer about another issue is not this edit's result"
    );
    assert_eq!(fake.calls().len(), 5, "nothing retried and nothing fell back");
}
