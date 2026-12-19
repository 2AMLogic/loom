//! Source-aware qualification of the merge-queue authorization context
//! (#16590): the rules must bind `loom/merge-authorization` to the external
//! writer App, no Actions job may publish it, and the CI requirement stands.

use super::{
    evaluate, mq_rule, org_facts, prereqs, qualified, required_rule, wf, Prereq, RepoFacts, Rule,
};
use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT as AUTH;
use crate::merge_group_ci::eligibility::Source;
use crate::merge_group_ci::{load, render_eligibility, Workflow};
use serde_json::json;

/// The external writer's GitHub App ID in these fixtures.
const WRITER: u64 = 424_242;
/// A GitHub App that is not the writer.
const OTHER: u64 = 77;

/// A `required_status_checks` rule with the given entries.
fn rule(entries: serde_json::Value) -> Rule {
    Rule {
        kind: "required_status_checks".into(),
        ruleset_id: Some(1),
        parameters: Some(json!({ "required_status_checks": entries })),
    }
}

/// A `required_status_checks` rule with `AUTH` bound to `integration`
/// (`None`: listed by name alone) beside the CI check `Gate`.
fn bound(integration: Option<u64>) -> Rule {
    rule(json!([
        { "context": "Gate" },
        { "context": AUTH, "integration_id": integration },
    ]))
}

/// `rules` on an organization repository whose external writer is `WRITER`.
fn with_writer(rules: Vec<Rule>) -> RepoFacts {
    let mut facts = org_facts(rules);
    facts.writer_app_id = Some(WRITER.to_string());
    facts
}

/// Whether a workflow file is recognized as an Actions publisher of the
/// authorization status.
fn is_publisher(src: &str) -> bool {
    let w = wf("merge-group-check.yml", src);
    super::super::authorization_status::producer(std::slice::from_ref(&w)).is_some()
}

#[test]
fn the_external_writer_binding_qualifies_with_no_actions_publisher() {
    // The trusted positive path: the rule names the writer, the CI check is
    // required and covered, and no workflow publishes the status.
    let facts = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(Some(WRITER))]);
    let e = evaluate(&facts, &[qualified()], &[]);
    assert!(e.eligible, "{:#?}", e.failures);
    assert_eq!(e.required_checks, ["Gate", AUTH]);
    assert_eq!(e.authorization_source, Some(WRITER));
    assert_eq!(e.audit.required.len(), 1);
    assert_eq!(e.audit.required[0].context, "Gate");

    // The independent CI requirement still applies: authorization alone is
    // not a test verdict.
    let auth_only = with_writer(vec![
        mq_rule(),
        rule(json!([{ "context": AUTH, "integration_id": WRITER }])),
    ]);
    assert_eq!(prereqs(&auth_only, &[qualified()]), vec![Prereq::NoRequiredChecks]);

    let unknown = with_writer(vec![
        mq_rule(),
        required_rule(&["No such job"]),
        bound(Some(WRITER)),
    ]);
    assert_eq!(prereqs(&unknown, &[qualified()]), vec![Prereq::MissingRequiredSuite]);
}

#[test]
fn a_context_listed_by_name_alone_fails_qualification() {
    // Any source would satisfy it, a queued PR's own workflow included.
    let facts = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(None)]);
    assert_eq!(prereqs(&facts, &[qualified()]), vec![Prereq::AuthorizationSourceUnbound]);
    assert_eq!(Prereq::AuthorizationSourceUnbound.as_str(), "AUTHORIZATION_SOURCE_UNBOUND");

    // `null` is GitHub's "omit this field to use any source".
    let null = with_writer(vec![
        mq_rule(),
        required_rule(&["Gate"]),
        rule(json!([{ "context": AUTH, "integration_id": null }])),
    ]);
    assert_eq!(prereqs(&null, &[qualified()]), vec![Prereq::AuthorizationSourceUnbound]);
}

#[test]
fn ci_alone_cannot_qualify_a_pilot() {
    let facts = with_writer(vec![mq_rule(), required_rule(&["Gate"])]);
    assert_eq!(prereqs(&facts, &[qualified()]), [Prereq::AuthorizationSourceUnbound]);
}

#[test]
fn live_eligibility_checks_the_registered_targets_broker_against_fresh_rules() {
    use super::super::eligibility::probe_with_registry;
    let target = tempfile::tempdir().unwrap();
    let invocation = tempfile::tempdir().unwrap();
    for (root, remote) in [
        (target.path(), "https://github.com/acme/widgets.git"),
        (invocation.path(), "https://github.com/other/checkout.git"),
    ] {
        crate::test_git_helpers::run(root, &["init", "-q"]);
        crate::test_git_helpers::run(root, &["remote", "add", "origin", remote]);
        std::fs::create_dir(root.join(".loom")).unwrap();
    }
    std::fs::write(
        invocation.path().join(".loom/config.json"),
        r#"{"forge":{"githubApp":{"appId":"77","privateKeyPath":"/unused"}}}"#,
    )
    .unwrap();
    let repo =
        r#"{"owner":{"type":"Organization"},"default_branch":"main","permissions":{"push":true}}"#;
    let rules = serde_json::to_string(&[mq_rule(), bound(Some(WRITER))]).unwrap();
    let (gh, _) = super::fake_gh(invocation.path(), Some(repo), Some(&rules));
    let registered = [target.path().to_path_buf()];
    std::fs::write(target.path().join("broker-enrollment"), "").unwrap();
    for (id, failure) in [
        (Some(WRITER), None),
        (Some(OTHER), Some(Prereq::AuthorizationSourceMismatch)),
        (None, Some(Prereq::AuthorizationSourceUnknown)),
    ] {
        let mut cfg = json!({"forge":{"mergeQueue":{
            "statusCommand":["sh", "-c", "test -f ./broker-enrollment"]
        }}});
        if let Some(id) = id {
            cfg["forge"]["mergeQueue"]["statusCommandAppId"] = json!(id);
        }
        std::fs::write(target.path().join(".loom/config.json"), cfg.to_string()).unwrap();
        let facts =
            probe_with_registry(&gh, invocation.path(), "acme/widgets", None, Some(&registered));
        assert_eq!(facts.status_route.as_deref(), Some("statusCommand"));
        assert_eq!(facts.status_command_error, None);
        assert_eq!(facts.writer_statuses, None);
        assert_eq!(prereqs(&facts, &[qualified()]), failure.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn an_unresolved_placeholder_binds_nothing() {
    let placeholder = "RESOLVE_WRITER_APP_ID";
    let facts = with_writer(vec![
        mq_rule(),
        required_rule(&["Gate"]),
        rule(json!([{ "context": AUTH, "integration_id": placeholder }])),
    ]);
    let e = evaluate(&facts, &[qualified()], &[]);
    assert_eq!(e.failures[0].prereq, Prereq::AuthorizationSourceUnbound);
    assert!(e.failures[0].detail.contains(placeholder), "{}", e.failures[0].detail);
    assert_eq!(e.authorization_source, None);
}

#[test]
fn a_binding_to_another_app_fails_qualification() {
    // The writer's status could never satisfy the rule: stalled, not enforced.
    let facts = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(Some(OTHER))]);
    let e = evaluate(&facts, &[qualified()], &[]);
    assert_eq!(e.failures[0].prereq, Prereq::AuthorizationSourceMismatch);
    let detail = &e.failures[0].detail;
    assert!(
        detail.contains(&format!("App {OTHER}")) && detail.contains(&WRITER.to_string()),
        "{detail}"
    );
    assert_eq!(Prereq::AuthorizationSourceMismatch.as_str(), "AUTHORIZATION_SOURCE_MISMATCH");
    assert_eq!(e.authorization_source, None);
}

#[test]
fn an_unknown_writer_cannot_check_the_binding() {
    let mut facts = org_facts(vec![mq_rule(), required_rule(&["Gate"]), bound(Some(WRITER))]);
    assert_eq!(prereqs(&facts, &[qualified()]), vec![Prereq::AuthorizationSourceUnknown]);
    assert_eq!(Prereq::AuthorizationSourceUnknown.as_str(), "AUTHORIZATION_SOURCE_UNKNOWN");
    facts.writer_app_id = Some("not-an-app-id".into());
    assert_eq!(prereqs(&facts, &[qualified()]), vec![Prereq::AuthorizationSourceUnknown]);

    // An entry that binds nothing is reported as such even when the writer is
    // unknown: it is the first thing to fix.
    facts.writer_app_id = None;
    facts.rules = Some(vec![mq_rule(), required_rule(&["Gate"]), bound(None)]);
    assert_eq!(prereqs(&facts, &[qualified()]), vec![Prereq::AuthorizationSourceUnbound]);
}

#[test]
fn every_entry_for_the_context_must_name_the_writer() {
    // Two rulesets can each require the context, and the looser one is the
    // hole: every entry must name the writer.
    let both = |second: Rule| {
        with_writer(vec![
            mq_rule(),
            required_rule(&["Gate"]),
            bound(Some(WRITER)),
            second,
        ])
    };
    assert_eq!(
        prereqs(&both(bound(None)), &[qualified()]),
        vec![Prereq::AuthorizationSourceUnbound]
    );
    assert_eq!(
        prereqs(&both(bound(Some(OTHER))), &[qualified()]),
        vec![Prereq::AuthorizationSourceMismatch]
    );
    assert!(prereqs(&both(bound(Some(WRITER))), &[qualified()]).is_empty());
}

#[test]
fn an_actions_publisher_is_refused_whatever_the_binding() {
    let publisher = wf("merge-group-check.yml", include_str!("fixtures/group_check_publisher.yml"));
    // It cannot stand in for the binding.
    let unbound = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(None)]);
    assert_eq!(
        prereqs(&unbound, &[qualified(), publisher.clone()]),
        vec![
            Prereq::AuthorizationSourceUnbound,
            Prereq::ActionsAuthorizationPublisher
        ]
    );
    // Nor survive beside a correct one: the external writer is the only
    // publisher.
    let bound = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(Some(WRITER))]);
    assert_eq!(
        prereqs(&bound, &[qualified(), publisher]),
        vec![Prereq::ActionsAuthorizationPublisher]
    );
    assert_eq!(
        Prereq::ActionsAuthorizationPublisher.as_str(),
        "ACTIONS_AUTHORIZATION_PUBLISHER"
    );
}

#[test]
fn candidate_changes_outside_the_publish_step_leave_the_verdict_alone() {
    // A queued PR may add workflows that hold `statuses: write` or name a
    // job like the context. None of that is a publisher, and none of it is
    // policy: with the rule bound and CI required, the verdict is the same.
    let facts = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(Some(WRITER))]);
    let extra = |src: &str| wf("candidate.yml", src);
    let candidates = [
        extra("on: [push, merge_group]\npermissions:\n  statuses: write\njobs:\n  report:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo candidate\n"),
        extra("on: [push, merge_group]\npermissions:\n  statuses: write\njobs:\n  report:\n    name: loom/merge-authorization\n    runs-on: ubuntu-latest\n    steps:\n      - run: loom-daemon forge merge-queue status\n"),
        extra("on: [push, merge_group]\npermissions:\n  statuses: write\njobs:\n  report:\n    name: loom/merge-authorization\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v4\n      - run: loom-daemon forge merge-queue group-check\n"),
    ];
    for candidate in &candidates {
        let e = evaluate(&facts, &[qualified(), candidate.clone()], &[]);
        assert!(e.eligible, "{:#?}", e.failures);
        assert_eq!(e.authorization_source, Some(WRITER));
    }
}

#[test]
fn publisher_can_pass_the_group_sha_inline_or_via_step_env() {
    // The fixture binds GROUP_SHA in the step env; the earlier installed copy
    // inlined the expression instead. Both forms are recognized as publishers.
    let publisher = include_str!("fixtures/group_check_publisher.yml");
    let expr = "${{ github.event.merge_group.head_sha || github.event.workflow_run.head_sha }}";
    let inline_form = publisher
        .replace(&format!("          GROUP_SHA: {expr}\n"), "")
        .replace("--commit \"$GROUP_SHA\"", &format!("--commit \"{expr}\""));
    assert_ne!(inline_form, publisher);
    for src in [publisher, inline_form.as_str()] {
        assert!(is_publisher(src), "not recognized as a publisher: {src}");
    }
}

#[test]
fn a_job_name_or_an_unusable_publisher_is_not_a_publisher() {
    let publisher = include_str!("fixtures/group_check_publisher.yml");
    let cmd = "\"$RUNNER_TEMP/loom-daemon\" forge merge-queue group-check";
    for (original, replacement) in [
        (cmd, "echo loom-daemon forge merge-queue group-check"),
        (cmd, "loom-daemon forge merge-queue status"),
        ("--repo \"$GH_REPO\"", "--repo other/project"),
        (
            "    name: Merge authorization\n",
            "    name: loom/merge-authorization\n    permissions: read-all\n",
        ),
        ("  checks: read\n", ""),
        ("  pull-requests: read\n", ""),
        ("  contents: read\n", ""),
        ("statuses: write", "statuses: read"),
        ("--repo \"$GH_REPO\"", "--repo owner/repo"),
        ("  merge_group:", "  pull_request:"),
        (
            "      - name: Check merge-group authorization\n",
            "      - name: Check merge-group authorization\n        if: false\n",
        ),
        (
            "      - name: Check out trusted .loom from main\n",
            "      - name: Check out trusted .loom from main\n        if: false\n",
        ),
        ("--commit \"$GROUP_SHA\"", "--commit deadbeef"),
    ] {
        let invalid = publisher.replace(original, replacement);
        assert_ne!(invalid, publisher);
        assert!(!is_publisher(&invalid), "{replacement}");
    }
}

#[test]
fn the_shipped_workflows_are_no_publishers_and_do_not_block_qualification() {
    let shipped: Vec<Workflow> = [
        include_str!("../../../.github/workflows/merge-group-check.yml"),
        include_str!("../../../defaults/optional/github-workflows/merge-group-check.yml"),
    ]
    .iter()
    .map(|src| wf("merge-group-check.yml", src))
    .collect();
    assert!(super::super::authorization_status::producer(&shipped).is_none());
    let facts = with_writer(vec![mq_rule(), required_rule(&["Gate"]), bound(Some(WRITER))]);
    let mut workflows = vec![qualified()];
    workflows.extend(shipped);
    let e = evaluate(&facts, &workflows, &[]);
    assert!(e.eligible, "{:#?}", e.failures);
    assert_eq!(e.authorization_source, Some(WRITER));
}

#[test]
fn the_pilot_desired_state_stays_blocked_until_the_writer_app_is_resolved() {
    let desired: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/merge-queue-pilot/desired-state.json"))
            .unwrap();
    let entries = desired
        .pointer("/required_status_checks/required_status_checks")
        .and_then(serde_json::Value::as_array)
        .unwrap()
        .clone();
    let queue = &desired["merge_queue_rule"];
    let queue_rule = Rule {
        kind: queue["type"].as_str().unwrap().into(),
        ruleset_id: Some(1),
        parameters: Some(queue["parameters"].clone()),
    };
    // Two contexts: the CI verdict and the authorization, the latter bound
    // to the writer alone.
    assert_eq!(entries.len(), 2);
    let authorization = entries
        .iter()
        .find(|e| e["context"] == AUTH)
        .expect("the desired state requires the authorization context");
    let placeholder = match Source::of(authorization) {
        Source::Unresolved(raw) => raw,
        other => panic!("the desired state must ship an unresolved binding, got {other:?}"),
    };
    assert_eq!(
        entries
            .iter()
            .filter(|e| e["context"] == "CI Result")
            .count(),
        1,
        "the separate CI requirement stays"
    );

    // As shipped: unresolved, so cutover is blocked.
    let shipped = with_writer(vec![queue_rule.clone(), rule(json!(entries))]);
    let e = evaluate(&shipped, &[], &[]);
    assert_eq!(e.failures[0].prereq, Prereq::AuthorizationSourceUnbound);
    assert!(e.failures[0].detail.contains(&placeholder), "{}", e.failures[0].detail);

    // Against this repository's own workflows: resolved to the writer, the
    // pilot is eligible; resolved to any other App, it is not.
    let resolved = |app: u64| -> Vec<serde_json::Value> {
        entries
            .iter()
            .map(|e| {
                if e["context"] == AUTH {
                    json!({ "context": AUTH, "integration_id": app })
                } else {
                    e.clone()
                }
            })
            .collect()
    };
    let (workflows, bad) = load(&super::repo_root(), &[]).unwrap();
    let facts = with_writer(vec![queue_rule.clone(), rule(json!(resolved(WRITER)))]);
    let e = evaluate(&facts, &workflows, &bad);
    assert!(e.eligible, "{}", render_eligibility(&e));
    assert_eq!(e.required_checks, ["CI Result", AUTH]);
    assert_eq!(e.authorization_source, Some(WRITER));

    let facts = with_writer(vec![queue_rule, rule(json!(resolved(OTHER)))]);
    assert_eq!(prereqs(&facts, &workflows), vec![Prereq::AuthorizationSourceMismatch]);
}
