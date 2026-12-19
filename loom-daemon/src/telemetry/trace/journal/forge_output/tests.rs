//! #16653: forge output attribution on closing `loom.role_attempt` spans,
//! allowlist & collector `keep_keys` contracts, and bypass write counting.
#![allow(clippy::unwrap_used)]

use std::ffi::OsString;

use chrono::Utc;

use super::*;
use crate::gh_invocation::telemetry::set_test_ambient;
use crate::telemetry::trace::journal::Journal;
use crate::telemetry::trace::span::bounded_attributes;
use crate::telemetry::trace::{SpanName, SpanStatus, TraceAttributes, TraceContext};

fn open_step_attempt(
    path: &std::path::Path,
) -> (Journal, ActiveSpan, ActiveSpan, ActiveSpan, ActiveSpan) {
    let journal = Journal::for_context(path);
    let root = TraceContext::root(true);
    let open = |parent: Option<&TraceContext>, key: &str, name: SpanName| {
        journal
            .start(root.derived_child(&[key]), parent, name, Utc::now(), TraceAttributes::new())
            .unwrap()
    };
    let sweep = open(None, "sweep", SpanName::Sweep);
    let phase = open(Some(&sweep.record.context), "phase", SpanName::Phase);
    let attempt = open(Some(&phase.record.context), "attempt", SpanName::RoleAttempt);
    let run = open(Some(&attempt.record.context), "run", SpanName::RuntimeRun);
    (journal, sweep, phase, attempt, run)
}

fn completed_by_name(journal: &Journal, name: SpanName) -> Vec<SpanRecord> {
    journal
        .completed()
        .unwrap()
        .into_iter()
        .filter(|s| s.name == name)
        .collect()
}

/// Acceptance criterion 1: simulated dispatcher issue-create, PR-open,
/// comment, label edit and merge for one attempt land on the closing
/// `loom.role_attempt` span with the right numbers, and never leak onto
/// `Phase` or `Sweep`.
#[test]
fn simulated_dispatcher_writes_attach_to_closing_role_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("attempt.json");
    let (journal, sweep, phase, attempt, run) = open_step_attempt(&ctx_path);

    let tp = run.record.context.traceparent();
    set_test_ambient(Some(&tp), Some(ctx_path));

    // 1. Issue creation (e.g. `forge create-issue` and `forge issue create`).
    record_ambient(&ForgeOutput::IssueCreated(101));
    let created_2 = parse_passthrough_output(
        "issue",
        &["create".into(), "--title".into(), "Second".into()],
        Some("https://github.com/acme/repo/issues/102\n"),
    )
    .expect("issue create parses URL");
    record_ambient(&created_2);

    // 2. PR open (`forge pr create`).
    let pr_opened = parse_passthrough_output(
        "pr",
        &["create".into(), "--title".into(), "Fix".into()],
        Some("https://github.com/acme/repo/pull/205\n"),
    )
    .expect("pr create parses URL");
    record_ambient(&pr_opened);

    // 3. Comment (`forge comment` / `forge pr comment`).
    let commented = parse_passthrough_output(
        "pr",
        &[
            "comment".into(),
            "205".into(),
            "--body".into(),
            "Approved".into(),
        ],
        None,
    )
    .expect("pr comment parses number");
    record_ambient(&commented);

    // 4. Label edit (`forge pr edit` / `forge verdict-labels`).
    let labeled = parse_passthrough_output(
        "pr",
        &[
            "edit".into(),
            "205".into(),
            "--add-label".into(),
            "loom:pr".into(),
            "--remove-label".into(),
            "loom:review-requested,loom:reviewing".into(),
        ],
        None,
    )
    .expect("pr edit parses labels");
    record_ambient(&labeled);

    // 5. Merge (`forge pr merge` / `merge-pr.sh`).
    let merged =
        parse_passthrough_output("pr", &["merge".into(), "205".into(), "--merge".into()], None)
            .expect("pr merge parses number");
    record_ambient(&merged);

    set_test_ambient(None, None);

    // Close child, then attempt (using the original ActiveSpan snapshot from start()),
    // then phase and sweep.
    for span in [&run, &attempt, &phase, &sweep] {
        journal
            .finish(span, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
            .unwrap();
    }

    let attempts = completed_by_name(&journal, SpanName::RoleAttempt);
    assert_eq!(attempts.len(), 1);
    let attrs = &attempts[0].attributes;
    assert_eq!(attrs.get(ISSUES_CREATED).map(String::as_str), Some("101,102"));
    assert_eq!(attrs.get(PRS_OPENED).map(String::as_str), Some("205"));
    assert_eq!(attrs.get(COMMENTS).map(String::as_str), Some("205"));
    assert_eq!(
        attrs.get(LABELS).map(String::as_str),
        Some("205:+loom:pr,-loom:review-requested,-loom:reviewing")
    );
    assert_eq!(attrs.get(MERGES).map(String::as_str), Some("205"));
    assert!(!attrs.contains_key(UNATTRIBUTED_WRITES));

    // Outputs belong strictly to the `RoleAttempt`, never the `Phase` or `Sweep`.
    for other in [SpanName::Phase, SpanName::Sweep, SpanName::RuntimeRun] {
        let span = &completed_by_name(&journal, other)[0];
        for key in KEYS {
            assert!(!span.attributes.contains_key(*key), "{other:?} must not carry {key}");
        }
    }
}

/// Acceptance criterion 2: `bounded_attributes` retains every `loom.output.*`
/// key, and the gateway collector's span `keep_keys` allowlist forwards every
/// one of them.
#[test]
fn bounded_attributes_and_collector_keep_keys_retain_all_output_keys() {
    let mut attrs = TraceAttributes::new();
    attrs.insert(ISSUES_CREATED.into(), "101,102".into());
    attrs.insert(PRS_OPENED.into(), "205".into());
    attrs.insert(COMMENTS.into(), "205".into());
    attrs.insert(LABELS.into(), "205:+loom:pr,-loom:review-requested".into());
    attrs.insert(MERGES.into(), "205".into());
    attrs.insert(UNATTRIBUTED_WRITES.into(), "2".into());
    attrs.insert("loom.output.unlisted_secret".into(), "drop-me".into());

    let kept = bounded_attributes(&attrs);
    for key in KEYS {
        assert_eq!(kept.get(*key), attrs.get(*key), "bounded_attributes dropped {key}");
    }
    assert!(!kept.contains_key("loom.output.unlisted_secret"));

    // Contract check against the gateway collector's span `keep_keys`.
    let config = include_str!("../../../../../../defaults/observability/collector/config.yaml");
    let span_keep = config
        .split("context: span\n")
        .nth(1)
        .expect("collector config has context: span")
        .lines()
        .find(|line| line.contains("keep_keys(attributes"))
        .expect("collector config has span keep_keys");
    for key in KEYS {
        assert!(
            span_keep.contains(&format!("\"{key}\"")),
            "collector span keep_keys lacks {key}"
        );
    }
}

/// Acceptance criterion 3: forge writes that bypass the dispatcher (unbooked
/// direct `gh` writes through `agent_gh`) increment `loom.output.unattributed_writes`,
/// while booked dispatcher writes (`LOOM_GH_BOOKED=1`) and reads do not.
#[test]
fn bypass_writes_increment_unattributed_writes_while_booked_and_reads_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("bypass.json");
    let (journal, _sweep, _phase, attempt, run) = open_step_attempt(&ctx_path);

    let tp = run.record.context.traceparent();
    set_test_ambient(Some(&tp), Some(ctx_path));

    let os = |args: &[&str]| -> Vec<OsString> { args.iter().map(OsString::from).collect() };

    // Three unbooked raw `gh` writes bypass the dispatcher -> counted.
    assert!(crate::agent_gh::record_bypass_write_with(
        &os(&["issue", "edit", "77", "--add-label", "loom:building"]),
        false
    ));
    assert!(crate::agent_gh::record_bypass_write_with(
        &os(&["api", "-X", "PUT", "repos/acme/r/pulls/88/merge"]),
        false
    ));
    assert!(crate::agent_gh::record_bypass_write_with(
        &os(&["api", "repos/acme/r/issues/77/comments", "-f", "body=hi"]),
        false
    ));

    // A facade-booked call (`LOOM_GH_BOOKED=1`) is NOT a bypass -> ignored.
    assert!(!crate::agent_gh::record_bypass_write_with(
        &os(&["issue", "create", "--title", "From dispatcher"]),
        true
    ));

    // Read-only `gh` calls are NOT writes -> ignored.
    for read in [
        &["issue", "view", "77"][..],
        &["pr", "list", "--state", "open"],
        &["auth", "status"],
        &["api", "repos/acme/r/issues/77"],
        &["api", "-X", "GET", "repos/acme/r/issues/77"],
        &["api", "graphql", "-f", "query=query { viewer { login } }"],
    ] {
        assert!(
            !crate::agent_gh::record_bypass_write_with(&os(read), false),
            "read must not count as unattributed write: {read:?}"
        );
    }

    set_test_ambient(None, None);

    journal
        .finish(&attempt, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();

    let attempts = completed_by_name(&journal, SpanName::RoleAttempt);
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0]
            .attributes
            .get(UNATTRIBUTED_WRITES)
            .map(String::as_str),
        Some("3")
    );
}

/// An abandoned attempt recovered via `Journal::finish_abandoned` still
/// carries the outputs recorded before it crashed.
#[test]
fn abandoned_attempt_retains_recorded_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx_path = dir.path().join("abandoned.json");
    let (journal, _sweep, _phase, _attempt, run) = open_step_attempt(&ctx_path);

    assert!(journal
        .record_forge_output(&run.record.context, &ForgeOutput::IssueCreated(303))
        .unwrap());
    assert!(journal
        .record_forge_output(&run.record.context, &ForgeOutput::UnattributedWrite)
        .unwrap());

    journal
        .finish_abandoned(|_| true, TraceAttributes::new())
        .unwrap();

    let attempts = completed_by_name(&journal, SpanName::RoleAttempt);
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0]
            .attributes
            .get(ISSUES_CREATED)
            .map(String::as_str),
        Some("303")
    );
    assert_eq!(
        attempts[0]
            .attributes
            .get(UNATTRIBUTED_WRITES)
            .map(String::as_str),
        Some("1")
    );
}

/// Outputs walk strictly up the caller's own ancestor chain: a second attempt
/// never writes onto a sibling attempt, and a completed attempt is immutable.
#[test]
fn sibling_and_completed_attempts_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("iso.json"));
    let root = TraceContext::root(true);
    let phase = journal
        .start(
            root.derived_child(&["phase"]),
            None,
            SpanName::Phase,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let a1 = journal
        .start(
            root.derived_child(&["attempt-1"]),
            Some(&phase.record.context),
            SpanName::RoleAttempt,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let a2 = journal
        .start(
            root.derived_child(&["attempt-2"]),
            Some(&phase.record.context),
            SpanName::RoleAttempt,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let r2 = journal
        .start(
            root.derived_child(&["run-2"]),
            Some(&a2.record.context),
            SpanName::RuntimeRun,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();
    let tool2 = journal
        .start(
            root.derived_child(&["tool-2"]),
            Some(&r2.record.context),
            SpanName::Tool,
            Utc::now(),
            TraceAttributes::new(),
        )
        .unwrap();

    // Two hops (`tool2 -> r2 -> a2`) lands on `a2`, never `a1`.
    assert!(journal
        .record_forge_output(&tool2.record.context, &ForgeOutput::PrOpened(55))
        .unwrap());
    // Direct call with `a1`'s own context lands on `a1`.
    assert!(journal
        .record_forge_output(&a1.record.context, &ForgeOutput::IssueCreated(11))
        .unwrap());

    journal
        .finish(&a1, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();
    // Completed attempt ignores late writes.
    assert!(!journal
        .record_forge_output(&a1.record.context, &ForgeOutput::IssueCreated(99))
        .unwrap());

    journal
        .finish(&a2, Utc::now(), SpanStatus::Ok, TraceAttributes::new())
        .unwrap();

    let attempts = completed_by_name(&journal, SpanName::RoleAttempt);
    let span1 = attempts
        .iter()
        .find(|s| s.context == a1.record.context)
        .unwrap();
    let span2 = attempts
        .iter()
        .find(|s| s.context == a2.record.context)
        .unwrap();
    assert_eq!(span1.attributes.get(ISSUES_CREATED).map(String::as_str), Some("11"));
    assert!(!span1.attributes.contains_key(PRS_OPENED));
    assert_eq!(span2.attributes.get(PRS_OPENED).map(String::as_str), Some("55"));
    assert!(!span2.attributes.contains_key(ISSUES_CREATED));
}

#[test]
fn fold_deduplicates_merges_labels_and_respects_256_byte_cap() {
    let mut attrs = TraceAttributes::new();
    fold(&mut attrs, &ForgeOutput::IssueCreated(10));
    fold(&mut attrs, &ForgeOutput::IssueCreated(10));
    fold(&mut attrs, &ForgeOutput::IssueCreated(20));
    assert_eq!(attrs[ISSUES_CREATED], "10,20");

    // Repeated label edits on the same item merge cleanly, and another item
    // appends with `;`.
    fold(
        &mut attrs,
        &ForgeOutput::Labels {
            item: 42,
            added: vec!["loom:pr".into()],
            removed: vec!["loom:reviewing".into()],
        },
    );
    fold(
        &mut attrs,
        &ForgeOutput::Labels {
            item: 42,
            added: vec!["loom:pr".into(), "loom:important".into()],
            removed: vec!["loom:review-requested".into()],
        },
    );
    fold(
        &mut attrs,
        &ForgeOutput::Labels {
            item: 99,
            added: vec!["loom:curated".into()],
            removed: vec![],
        },
    );
    assert_eq!(
        attrs[LABELS],
        "42:+loom:pr,+loom:important,-loom:reviewing,-loom:review-requested;99:+loom:curated"
    );

    // Flooding with 200 items never exceeds 256 bytes, so `bounded_attributes`
    // retains the attribute rather than dropping it.
    let mut big = TraceAttributes::new();
    for n in 10000..10200 {
        fold(&mut big, &ForgeOutput::IssueCreated(n));
        fold(
            &mut big,
            &ForgeOutput::Labels {
                item: n,
                added: vec!["loom:curated".into()],
                removed: vec![],
            },
        );
    }
    assert!(big[ISSUES_CREATED].len() <= MAX_ATTR_BYTES);
    assert!(big[LABELS].len() <= MAX_ATTR_BYTES);
    let kept = bounded_attributes(&big);
    assert!(kept.contains_key(ISSUES_CREATED));
    assert!(kept.contains_key(LABELS));
}

#[test]
fn passthrough_parser_and_is_gh_write_cover_flag_shapes() {
    let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_owned()).collect() };

    assert_eq!(
        parse_passthrough_output(
            "issue",
            &s(&[
                "edit",
                "-R",
                "o/r",
                "#42",
                "--add-label=a,b",
                "--remove-label",
                "c"
            ]),
            None,
        ),
        Some(ForgeOutput::Labels {
            item: 42,
            added: vec!["a".into(), "b".into()],
            removed: vec!["c".into()],
        })
    );
    assert_eq!(
        parse_passthrough_output(
            "pr",
            &s(&["merge", "https://github.com/o/r/pull/77", "--squash"]),
            None,
        ),
        Some(ForgeOutput::Merged(77))
    );
    assert_eq!(parse_passthrough_output("pr", &s(&["view", "77"]), None), None);

    // GraphQL mutation is a write; GraphQL query is not.
    assert!(is_gh_write(&s(&[
        "api",
        "graphql",
        "-f",
        "query=mutation { addLabelsToLabelable(input: {}) { clientMutationId } }"
    ])));
    assert!(!is_gh_write(&s(&[
        "api",
        "graphql",
        "-f",
        "query=query { repository(owner: \"a\", name: \"b\") { id } }"
    ])));
    assert!(is_gh_write(&s(&["api", "-XPOST", "repos/a/b/issues"])));
    assert!(!is_gh_write(&s(&["issue", "create", "--help"])));
}

/// Review finding 3: every confirmed target of a successful edit/comment is
/// kept; branch/current-branch PR selectors resolve; auto-merge settings are
/// not merges.
#[test]
fn passthrough_outputs_keep_every_target_and_skip_auto_merge_settings() {
    let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_owned()).collect() };
    let none = |_: &str, _: Option<&str>| None;
    let labels = |item: u64| ForgeOutput::Labels {
        item,
        added: vec!["ready".into()],
        removed: vec![],
    };
    assert_eq!(
        parse_passthrough_outputs(
            "issue",
            &s(&["edit", "23", "24", "--add-label", "ready"]),
            None,
            &none
        ),
        vec![labels(23), labels(24)]
    );
    let resolve = |sel: &str, _: Option<&str>| match sel {
        "" => Some(31),
        "fixture-branch" => Some(32),
        _ => None,
    };
    assert_eq!(
        parse_passthrough_outputs("pr", &s(&["edit", "--add-label", "ready"]), None, &resolve),
        vec![labels(31)]
    );
    assert_eq!(
        parse_passthrough_outputs(
            "pr",
            &s(&["comment", "fixture-branch", "--body", "x"]),
            None,
            &resolve
        ),
        vec![ForgeOutput::Comment(32)]
    );
    for flag in ["--disable-auto", "--auto"] {
        assert!(parse_passthrough_outputs("pr", &s(&["merge", "23", flag]), None, &none).is_empty());
    }
}

#[test]
fn branch_resolution_uses_only_the_repository_option_of_the_write() {
    for flags in [
        vec!["-R", "host/owner/repo"],
        vec!["--repo", "host/owner/repo"],
        vec!["--repo=host/owner/repo"],
        vec!["-Rhost/owner/repo"],
        vec!["-R=host/owner/repo"],
    ] {
        let args = ["comment"]
            .into_iter()
            .chain(flags)
            .chain(["--body", "--repo=comment-text", "--", "topic"])
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let outputs = parse_passthrough_outputs("pr", &args, None, &|branch, repo| {
            assert_eq!((branch, repo), ("topic", Some("host/owner/repo")));
            Some(32)
        });
        assert_eq!(outputs, vec![ForgeOutput::Comment(32)]);
    }
}

/// Review finding 4: global flags classify the same before or after the verb.
#[test]
fn is_gh_write_normalizes_global_repo_flags() {
    let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_owned()).collect() };
    assert!(is_gh_write(&s(&["issue", "edit", "42", "--add-label", "ready", "-R", "o/r"])));
    assert!(is_gh_write(&s(&["-R", "o/r", "issue", "edit", "42", "--add-label", "ready"])));
    assert!(is_gh_write(&s(&["--repo=o/r", "pr", "merge", "1"])));
    assert!(!is_gh_write(&s(&["-R", "o/r", "issue", "view", "42"])));
    assert!(is_gh_write(&s(&["-Ro/r", "pr", "merge", "1"])));
    assert!(is_gh_write(&s(&["pr", "-R=o/r", "comment", "42"])));
}

/// Review finding 5: recording outputs re-appends `Started`, which must not
/// advance the next attempt's number.
#[test]
fn recording_outputs_does_not_skip_attempt_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::for_context(&dir.path().join("trace.jsonl"));
    let root = TraceContext::root(true);
    let attrs = || {
        let mut a = TraceAttributes::new();
        a.insert("loom.role".into(), "judge".into());
        a
    };
    let first = journal
        .start(root.derived_child(&["a1"]), None, SpanName::RoleAttempt, Utc::now(), attrs())
        .unwrap();
    journal
        .record_forge_output(
            &first.record.context,
            &ForgeOutput::Labels {
                item: 1,
                added: vec!["x".into()],
                removed: vec![],
            },
        )
        .unwrap();
    let second = journal
        .start(root.derived_child(&["a2"]), None, SpanName::RoleAttempt, Utc::now(), attrs())
        .unwrap();
    assert_eq!(
        first
            .record
            .attributes
            .get("loom.attempt")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        second
            .record
            .attributes
            .get("loom.attempt")
            .map(String::as_str),
        Some("2")
    );
}
