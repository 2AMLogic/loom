//! The pure half of the gather: rows and facts to the classifier's inputs and
//! the draw's.

use super::*;
use crate::work_finder::step_item::{Step, Verdict};

#[path = "gather/issue_blockers_tests.rs"]
mod issue_blockers;

/// Gather a fixture worklist through the production classifier and gates.
fn gather_worklist(
    root: &Path,
    registry: &Arc<Mutex<SweepRegistry>>,
    body: serde_json::Value,
    now: DateTime<Utc>,
) -> Gathered {
    let snapshot = crate::discovery::mirror::fixture_tick(body, now);
    gather(
        root,
        registry,
        &snapshot,
        |_| false,
        &Default::default(),
        &mut StageEntryProvider::load(None, 0),
        now,
    )
    .unwrap()
    .unwrap()
}

fn final_review_page(json: &[u8]) -> Option<crate::comment_trust::records::reviews::ReviewPage> {
    Some(crate::comment_trust::records::reviews::ReviewPage {
        records: serde_json::from_slice(json).ok()?,
        next: None,
        total: None,
        hidden: false,
    })
}

fn final_comment_page(
    json: &[u8],
) -> Option<crate::comment_trust::records::pages::RecordPage<u32>> {
    Some(crate::comment_trust::records::pages::RecordPage {
        records: serde_json::from_slice(json).ok()?,
        next: None,
        total: None,
        hidden: false,
    })
}

fn thread_reader<'a>(
    repo: &'a ForgeRepo,
    policy: &'a crate::comment_trust::TrustPolicy,
    trust: &'a str,
) -> ThreadReader<'a> {
    ThreadReader {
        repo,
        policy,
        trust,
        tick: Instant::now(),
    }
}

/// #17963: Gitea uses repository permissions for body and comment authors.
/// An unavailable permission defers the same revision until it can be read.
#[test]
#[serial_test::serial(loom_config_env)]
fn gitea_declarations_follow_writer_permissions_and_retry_an_unread_author() {
    use crate::env_test_support::EnvGuard;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};

    const HOST_MARKER: &str = "<!-- loom:capability=host-sudo -->";
    const COMMENT_MARKER: &str = "<!-- loom:capability=tailnet-access -->";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let _env = EnvGuard::set("LOOM_FORGE_TYPE", "gitea")
        .and_set("GITEA_URL", Some(url.as_ref()))
        .and_set("GITEA_TOKEN", Some("synthetic-token".as_ref()))
        .and_set("GITEA_USERNAME", None);
    let tmp = tempfile::tempdir().unwrap();
    let repo = ForgeRepo::new(tmp.path(), "fixture/project");
    let policy = crate::comment_trust::TrustPolicy::default();
    let trust = policy.digest();
    let reader = thread_reader(&repo, &policy, &trust);
    let issue = |number, comments| {
        json!({
            "number": number, "body": HOST_MARKER, "user":{"login":"opener"}, "comments":comments
        })
    };
    let server = std::thread::spawn(move || {
        for (path, status, payload) in [
            ("issues/7", 200, issue(7, 0)),
            ("collaborators/opener/permission", 503, json!({})),
            ("issues/7", 200, issue(7, 0)),
            ("collaborators/opener/permission", 200, json!({"permission":"write"})),
            ("issues/8", 200, issue(8, 1)),
            ("collaborators/opener/permission", 200, json!({"permission":"read"})),
            (
                "issues/8/comments",
                200,
                json!([{"id":1, "user":{"login":"maintainer"},"body":COMMENT_MARKER}]),
            ),
            ("collaborators/maintainer/permission", 200, json!({"permission":"write"})),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert_eq!(line, format!("GET /api/v1/repos/fixture/project/{path} HTTP/1.1\r\n"));
            let body = payload.to_string();
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let read = |number, comments| {
        let mut listed = row(number, &["loom:issue"], HOST_MARKER, false);
        listed.author = Some("opener".into());
        listed.author_association = None;
        listed.comments = Some(comments);
        declarations::read(&[listed], &reader)
            .remove(&number)
            .unwrap()
    };
    assert_eq!(read(7, 0), unread_declaration());
    assert_eq!(read(7, 0), step_item::declared_capability_set(HOST_MARKER));
    assert_eq!(read(8, 1), step_item::declared_capability_set(COMMENT_MARKER));
    server.join().unwrap();
}

pub(crate) fn row(number: u32, labels: &[&str], body: &str, pr: bool) -> RestIssue {
    RestIssue {
        number,
        title: Some(format!("item {number}")),
        labels: labels.iter().map(|l| (*l).to_string()).collect(),
        created_at: Some("2026-10-01T00:00:00Z".to_string()),
        updated_at: Some("2026-10-02T00:00:00Z".to_string()),
        closed_at: None,
        state: "open".to_string(),
        body: Some(body.to_string()),
        author: Some("someone".to_string()),
        author_association: Some("MEMBER".to_string()),
        is_pull_request: pr,
        comments: Some(0),
        open_sub_issues: None,
        labels_at: None,
        draft: false,
    }
}

fn classify_rows(rows: &[RestIssue], facts: &IssueFacts) -> Vec<Item> {
    let pulls = rows
        .iter()
        .filter(|r| r.is_pull_request)
        .map(|r| pull_from_row(r, PullMarkers::default()))
        .collect();
    let inputs = build_inputs(rows, pulls, facts, RepoInput::default(), HostInput::default());
    step_item::classify(&inputs)
}

#[test]
fn rows_join_and_classify_through_the_builder() {
    let rows = vec![
        row(1, &["loom:triage"], "", false),
        row(2, &["loom:curated"], "", false),
        row(3, &["loom:issue"], "", false),
        row(4, &["loom:issue"], "", false),
        row(40, &["loom:review-requested"], "Closes #4", true),
    ];
    let items = classify_rows(&rows, &IssueFacts::default());
    let steps: Vec<(Option<u32>, Option<u32>, Verdict)> =
        items.iter().map(|i| (i.issue, i.pr, i.verdict)).collect();
    assert_eq!(
        steps,
        vec![
            (Some(1), None, Verdict::Step(Step::Curator)),
            (Some(2), None, Verdict::Step(Step::ChampionPromote)),
            (Some(3), None, Verdict::Step(Step::Builder)),
            (Some(4), Some(40), Verdict::Step(Step::Judge)),
        ]
    );
}

#[test]
fn facts_reach_the_classifier() {
    let park = "<!-- loom:park Blocked by: #9 by=champion at=2026-10-01T00:00:00Z -->";
    let rows = vec![
        row(5, &["loom:issue"], "", false),
        row(6, &["loom:curated", "loom:blocked"], park, false),
    ];
    let facts = IssueFacts {
        landed: HashMap::from([(5, 50)]),
        ..IssueFacts::default()
    };
    let items = classify_rows(&rows, &facts);
    assert_eq!(items[0].verdict, Verdict::Step(Step::CuratorKeepOrClose));
    assert_eq!(items[1].verdict, Verdict::Step(Step::ChampionReevaluate));
    // Without the landed fact the issue is a plain Builder step. The
    // dependency park needs no fact: Champion re-checks its blockers on every
    // draw (#12078).
    let items = classify_rows(&rows, &IssueFacts::default());
    assert_eq!(items[0].verdict, Verdict::Step(Step::Builder));
    assert_eq!(items[1].verdict, Verdict::Step(Step::ChampionReevaluate));
}

/// The worker's half of the #17660 table, from listing rows: the unlabeled,
/// fleet-authored digest passes as `digest` and the three other unlabeled
/// rows (an ordinary issue, an untrusted author's copy of the title, another
/// of the marker) are each a Curator step.
#[test]
fn a_trusted_hold_digest_is_never_a_curator_step() {
    use crate::stale_blocked::digest::{fixtures, trusted_digests};
    let rows = fixtures::rows();
    let facts = IssueFacts {
        digests: trusted_digests(&rows, &fixtures::policy()),
        ..IssueFacts::default()
    };
    let verdicts: Vec<(Option<u32>, Verdict)> = classify_rows(&rows, &facts)
        .iter()
        .map(|i| (i.issue, i.verdict))
        .collect();
    let mut expected = vec![(Some(fixtures::DIGEST), Verdict::Pass(PassReason::Digest))];
    expected.extend(fixtures::CURATOR_OWNED.map(|n| (Some(n), Verdict::Step(Step::Curator))));
    assert_eq!(verdicts, expected);
    // Without the fact (nobody vouched for the author) it is an unlabeled
    // issue like the others: the pre-#17660 answer.
    let unvouched = classify_rows(&rows, &IssueFacts::default());
    assert_eq!(unvouched[0].verdict, Verdict::Step(Step::Curator));
}

/// The digest is not work under any label it may carry: the `loom:blocked`
/// Champion creates it with, or a `loom:triage` an older intake pass left.
#[test]
fn a_trusted_hold_digest_passes_whatever_its_labels() {
    use crate::stale_blocked::digest::{fixtures, trusted_digests};
    for labels in [
        &["loom:blocked"][..],
        &["loom:triage"],
        &["loom:curated"],
        &["loom:issue"],
    ] {
        let mut rows = fixtures::rows();
        for r in &mut rows {
            r.labels = labels.iter().map(ToString::to_string).collect();
        }
        let facts = IssueFacts {
            digests: trusted_digests(&rows, &fixtures::policy()),
            ..IssueFacts::default()
        };
        let items = classify_rows(&rows, &facts);
        assert_eq!(items[0].issue, Some(fixtures::DIGEST));
        assert_eq!(items[0].verdict, Verdict::Pass(PassReason::Digest), "{labels:?}");
        // The same labels on the copies keep their ordinary answer.
        for item in &items[1..] {
            assert_ne!(item.verdict, Verdict::Pass(PassReason::Digest), "{labels:?}");
        }
    }
}

#[test]
fn draw_inputs_read_the_target_row_and_its_stage_label() {
    let rows = vec![
        row(4, &["loom:issue", "loom:important"], "", false),
        row(40, &["loom:changes-requested"], "Closes #4", true),
        row(7, &["loom:epic"], "", false),
    ];
    let items = classify_rows(&rows, &IssueFacts::default());
    let mut asked = Vec::new();
    let inputs = draw_inputs(items, &rows, |r, label| {
        asked.push((r.number, label));
        None
    });
    // The Doctor step's age is its PR's `loom:changes-requested`; the epic
    // passes and is not asked about.
    assert_eq!(asked, vec![(40, "loom:changes-requested")]);
    assert_eq!(inputs[0].labels, vec!["loom:issue", "loom:important"]);
    assert!(inputs[0].created_at.is_some());
}

/// #16248: an item's host-affinity constraint (#7456) is read off its own
/// row — the issue's labels and body, or the PR's for a PR-only item — from
/// the listing the gather already holds, so no forge read is added.
#[test]
fn draw_inputs_read_the_host_constraint_from_the_own_row() {
    let rows = vec![
        row(
            4,
            &["loom:issue"],
            "## Task\n\n<!-- loom:requires-host=loom-worker-2 -->\n",
            false,
        ),
        row(40, &["loom:changes-requested"], "Closes #4", true),
        row(50, &["loom:host:loom-worker-1", "loom:review-requested"], "", true),
        row(7, &["loom:issue"], "", false),
    ];
    let items = classify_rows(&rows, &IssueFacts::default());
    let inputs = draw_inputs(items, &rows, |_, _| None);
    let constraint = |issue: Option<u32>, pr: Option<u32>| {
        inputs
            .iter()
            .find(|i| i.item.issue == issue && i.item.pr == pr)
            .map(|i| i.host_constraint.clone())
    };
    assert_eq!(
        constraint(Some(4), Some(40)),
        Some(crate::host_affinity::host_constraint(
            &["loom:issue"],
            Some("<!-- loom:requires-host=loom-worker-2 -->")
        ))
    );
    assert_eq!(
        constraint(None, Some(50)),
        Some(crate::host_affinity::host_constraint(
            &["loom:host:loom-worker-1".to_string()],
            None
        ))
    );
    assert!(constraint(Some(7), None).is_some_and(|c| c.is_empty()));
}

#[test]
fn the_ladder_and_the_red_fix_marker_are_read_from_bodies() {
    let ladder = "<!-- loom:reeval step=champion_merge rung=1 next=2026-10-20T00:00:00Z -->";
    let rows = vec![row(70, &["loom:pr"], ladder, true)];
    let next = DateTime::parse_from_rfc3339("2026-10-20T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let now = next - chrono::Duration::minutes(30);
    let due = ladder_due(&rows, now, &HashMap::new());
    assert_eq!(due.len(), 1);
    assert_eq!((due[0].0, due[0].1, due[0].2), (70, StepRole::ChampionMerge, next));
    // #12513: four days out is past rung 1's 1 h, a pre-#12513 marker: due now.
    let early = next - chrono::Duration::days(4);
    assert_eq!(ladder_due(&rows, early, &HashMap::new())[0].2, early);
    assert!(has_red_fix_marker(Some("text\n<!-- loom:main-red-fix -->\n")));
    assert!(!has_red_fix_marker(Some("quoting <!-- loom:main-red-fix --> inline")));
}

/// #12918: the rung and the raw `next` of the marker, for a PR's merge ladder
/// and an issue's promote ladder; a row with no marker has no entry.
#[test]
fn ladder_state_reads_rung_and_next_for_both_artifacts() {
    let pr_next = "2026-10-20T00:00:00Z";
    let issue_next = "2026-10-20T06:00:00Z";
    let rows = vec![
        row(
            70,
            &["loom:pr"],
            &format!("<!-- loom:reeval step=champion_merge rung=2 next={pr_next} -->"),
            true,
        ),
        row(
            71,
            &["loom:curated"],
            &format!("body\n<!-- loom:reeval step=champion_promote rung=3 next={issue_next} -->\n"),
            false,
        ),
        row(72, &["loom:pr"], "", true),
        // A promote marker on a PR is not that PR's ladder.
        row(
            73,
            &["loom:pr"],
            &format!("<!-- loom:reeval step=champion_promote rung=1 next={pr_next} -->"),
            true,
        ),
    ];
    let t = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
    let state = ladder_state(&rows, t(pr_next) - chrono::Duration::minutes(30), &HashMap::new());
    assert_eq!((state[&70].rung, state[&70].next), (2, t(pr_next)));
    assert_eq!((state[&71].rung, state[&71].next), (3, t(issue_next)));
    assert!(!state.contains_key(&72));
    assert!(!state.contains_key(&73));
}

// ---------------------------------------- the ladder's head scope (#16798)

mod ladder_head_scope {
    use super::*;
    use crate::step_dispatch::item_draw::{weigh, Exclusion, ItemWeights, WeighContext, Weighing};
    use crate::step_dispatch::outcome_ledger::StepCooldowns;
    use crate::step_dispatch::reeval_ladder::{render, Reeval};

    /// A merge-risk hold at `bdd091e26`, approved again
    /// at `79219f91a` (2026-12-04 04:26Z) and released by the operator.
    const KLT_PR: u32 = 7943;
    const KLT_HELD_AT: &str = "bdd091e260b59ff9a246355cb44eaf24b40d2908";
    const KLT_HEAD: &str = "79219f91aa6cc9b41d3bb79a619789a655248539";
    /// A critical-file hold at `d18b493db`, approved again at
    /// `a997bad5b` (2026-12-04 04:38Z) and released by the operator.
    const UI_PR: u32 = 7362;
    const UI_HELD_AT: &str = "d18b493db892c36428e24a63106c0f28e3af4867";
    const UI_HEAD: &str = "a997bad5b1dd0aff89ab2f5b064ee26b376ea532";

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    /// When the incident was read: both rungs hours off, and no Champion
    /// step dispatched for either PR since its hold was posted.
    fn incident() -> DateTime<Utc> {
        t("2026-12-04T18:00:00Z")
    }

    /// The trusted comments of a PR whose hold stands by its notice while
    /// the operator took `loom:blocked` off: the notice at the older head,
    /// then the operator's release and the approval at the new head.
    fn trusted(bodies: &[String]) -> TrustedComments {
        let policy = crate::comment_trust::TrustPolicy::new(
            crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
            None,
            Vec::new(),
        );
        TrustedComments::filtered(
            &policy,
            bodies
                .iter()
                .map(|b| {
                    serde_json::json!({"body": b, "user": {"login": "rjwalters", "type": "User"},
                        "author_association": "OWNER"})
                })
                .collect(),
        )
    }

    /// A held PR's row as `park-record apply` and the last `held` step left
    /// it: the hold's reason-only park record, then the rung that step wrote
    /// against `held_at`, due at `next`.
    fn held(
        number: u32,
        labels: &[&str],
        reason: &str,
        rung: u32,
        next: &str,
        held_at: &str,
    ) -> RestIssue {
        let park = crate::park_record::render_park(
            &[],
            Some(crate::champion_hold::HOLD_BY),
            Some("2026-12-03T10:08:27Z"),
            Some(reason),
        );
        let record = Reeval {
            step: StepRole::ChampionMerge,
            rung,
            next: t(next),
            observation: None,
            head: Some(held_at.to_string()),
        };
        row(number, labels, &format!("A change.\n\n{park}\n\n{}", render(&record)), true)
    }

    fn heads(pairs: &[(u32, &str)]) -> HashMap<u32, String> {
        pairs.iter().map(|(pr, h)| (*pr, h.to_string())).collect()
    }

    /// The gate as the driver runs it for a listed workspace: the ladder's
    /// due times into the draw's cooldowns, then `weigh`. Nothing here reads
    /// the merge mode: a rung holds a PR alike in direct and queue mode, and
    /// only in queue mode is Champion the sole route to a merge.
    fn gate(
        rows: &[RestIssue],
        markers: &HashMap<u32, PullMarkers>,
        heads: &HashMap<u32, String>,
    ) -> Weighing {
        let pulls = rows
            .iter()
            .filter(|r| r.is_pull_request)
            .map(|r| pull_from_row(r, markers.get(&r.number).cloned().unwrap_or_default()))
            .collect();
        let items = step_item::classify(&build_inputs(
            rows,
            pulls,
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        ));
        assert!(
            items
                .iter()
                .all(|i| i.verdict == Verdict::Step(Step::ChampionMerge)),
            "`loom:pr` without `loom:blocked` is a merge step, whatever stands in its comments"
        );
        let inputs = draw_inputs(items, rows, |_, _| None);
        let mut cooldowns = StepCooldowns::default();
        for (item, role, until) in ladder_due(rows, incident(), heads) {
            cooldowns.insert(item, role, until);
        }
        weigh(
            &inputs,
            &WeighContext {
                now: incident(),
                build_backoff_engaged: false,
                pool_exhausted_roles: std::collections::BTreeSet::new(),
                parked_roles: std::collections::BTreeSet::new(),
                host_id: "host-a".into(),
                workspace_idx: 0,
                cooldowns,
            },
            &ItemWeights::default(),
        )
    }

    /// #16798: both PRs the incident was found on, with the markers they
    /// carried on 2026-12-04. Each hold stands by its notice at an older
    /// head, `loom:blocked` is absent, `loom:pr` is kept, and the head has
    /// moved and been approved again. The rung each last `held` step wrote
    /// said "not before" 16 and 5 h away, and nothing told it the head had
    /// moved: no Champion step was dispatched for either PR for over 12 h.
    #[test]
    fn a_rung_written_at_another_head_does_not_hold_the_pr() {
        let klt = vec![
            format!(
                "<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={KLT_HELD_AT} auth=4f53cda18c2baa0c -->\n**Champion is keeping the N-well compatibility hold on the approved commit** `bdd091e260b5`."
            ),
            "**Operator ruling** (rjwalters, 2026-12-04, attended `/fleet:decide` round 20261204-r25): ordinary `klt gen-compose` must report a net it cannot connect as unroutable.".to_string(),
            format!("✅ **Approved!** Both items from the 2026-12-04 operator ruling are satisfied at `{KLT_HEAD}`."),
            "clear the hold — **Operator ruling**: \"Once Judge approves the new head, merge it under this ruling\".".to_string(),
        ];
        let ui = vec![
            format!(
                "<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head={UI_HELD_AT} auth=f2045b9eba13d482 -->\n**Champion: Holding for Human Merge — Critical File**"
            ),
            "clear the hold — re-affirming the operator release of 2026-12-03.".to_string(),
            format!("✅ **Approved!** Reviewed `{UI_HEAD}` against `main`."),
            "clear the hold — re-affirmed in round 20261204-r25.".to_string(),
        ];
        let markers: HashMap<u32, PullMarkers> = [(KLT_PR, &klt), (UI_PR, &ui)]
            .into_iter()
            .map(|(pr, bodies)| {
                (pr, PullMarkers::from_trusted(&trusted(bodies), "example-org/tool-repo", pr))
            })
            .collect();
        // Each hold still stands by its notice, of the kind the PR was held
        // under, and a release signal followed each record.
        assert_eq!(
            crate::champion_hold::standing_hold(&klt),
            Some(crate::champion_hold::HoldKind::MergeRisk)
        );
        assert_eq!(
            crate::champion_hold::standing_hold(&ui),
            Some(crate::champion_hold::HoldKind::CriticalFile)
        );
        assert!(markers
            .values()
            .all(|m| m.champion_hold && m.hold_head.is_none()));

        let rows = vec![
            held(
                KLT_PR,
                &["loom:pr", "loom:important"],
                "champion merge-risk hold",
                7,
                "2026-12-05T10:13:25Z",
                KLT_HELD_AT,
            ),
            held(
                UI_PR,
                &["loom:pr"],
                "champion critical-file hold",
                6,
                "2026-12-04T23:29:18Z",
                UI_HELD_AT,
            ),
        ];
        let now = heads(&[(KLT_PR, KLT_HEAD), (UI_PR, UI_HEAD)]);
        // The rung on each body is not due yet ...
        for r in &rows {
            let rec = ladder_state(std::slice::from_ref(r), incident(), &now)
                .remove(&r.number)
                .unwrap();
            assert!(rec.next > incident(), "rung {} is not due yet", rec.rung);
        }
        // ... and holds neither PR at the head it is at now.
        assert!(
            ladder_due(&rows, incident(), &now).is_empty(),
            "no due time: neither rung binds at these heads"
        );
        let w = gate(&rows, &markers, &now);
        let steps: Vec<(u32, Step)> = w.pool.iter().map(|c| (c.target(), c.step)).collect();
        assert_eq!(
            steps,
            // The pool is in item order: 7362 before 7943.
            vec![(UI_PR, Step::ChampionMerge), (KLT_PR, Step::ChampionMerge)],
            "both are drawn for Champion this tick"
        );
        assert_eq!(w.excluded.get(&Exclusion::CoolingDown), None);
    }

    #[test]
    fn a_later_old_head_marker_cannot_hide_a_current_delay() {
        let current = Reeval {
            step: StepRole::ChampionMerge,
            rung: 2,
            next: incident() + chrono::Duration::hours(1),
            observation: None,
            head: Some(KLT_HEAD.into()),
        };
        let old = Reeval {
            rung: 4,
            next: incident() + chrono::Duration::hours(4),
            head: Some(KLT_HELD_AT.into()),
            ..current.clone()
        };
        let heads = heads(&[(KLT_PR, KLT_HEAD)]);
        for (first, last) in [(&current, &old), (&old, &current)] {
            let body = format!("{}\n{}", render(first), render(last));
            let rows = [row(KLT_PR, &["loom:pr"], &body, true)];
            assert_eq!(
                ladder_due(&rows, incident(), &heads),
                vec![(KLT_PR, current.step, current.next)]
            );
            assert_eq!(ladder_state(&rows, incident(), &heads)[&KLT_PR], current);
        }
    }

    /// The lift is the head's alone. A rung binds while the PR stays at the
    /// head it was written at, when it carries no head (written before
    /// #16798), when the PR's head is unread, and an issue's rung always.
    #[test]
    fn a_rung_binds_at_its_own_head_unstamped_and_unread() {
        let next = "2026-12-05T10:13:25Z";
        let rung = |step, rung: u32, head: Option<&str>| {
            render(&Reeval {
                step,
                rung,
                next: t(next),
                observation: None,
                head: head.map(str::to_string),
            })
        };
        let stamped =
            row(KLT_PR, &["loom:pr"], &rung(StepRole::ChampionMerge, 7, Some(KLT_HELD_AT)), true);
        let legacy = row(UI_PR, &["loom:pr"], &rung(StepRole::ChampionMerge, 6, None), true);
        let issue = row(
            7352,
            &["loom:curated"],
            &rung(StepRole::ChampionPromote, 3, Some(KLT_HELD_AT)),
            false,
        );
        let rows = vec![stamped.clone(), legacy.clone(), issue.clone()];
        let at_home = heads(&[(KLT_PR, KLT_HELD_AT), (UI_PR, UI_HELD_AT)]);
        let moved = heads(&[(KLT_PR, KLT_HEAD), (UI_PR, UI_HEAD)]);
        let every_due = vec![
            (KLT_PR, StepRole::ChampionMerge),
            (UI_PR, StepRole::ChampionMerge),
            (7352, StepRole::ChampionPromote),
        ];
        // At the head each names, or with no head readable, every rung binds.
        for heads in [&at_home, &HashMap::new()] {
            let due: Vec<_> = ladder_due(&rows, incident(), heads)
                .iter()
                .map(|(n, r, _)| (*n, *r))
                .collect();
            assert_eq!(due, every_due, "heads {heads:?}");
        }
        // Heads moved: the stamped rung lets go; the unstamped one and the
        // issue's, which name no head, bind as before.
        let due: Vec<_> = ladder_due(&rows, incident(), &moved)
            .iter()
            .map(|(n, r, _)| (*n, *r))
            .collect();
        assert_eq!(
            due,
            vec![
                (UI_PR, StepRole::ChampionMerge),
                (7352, StepRole::ChampionPromote)
            ]
        );
        // At home the stamped rung is the gate, naming when it lifts ...
        let stamped_rows = [stamped];
        let held = gate(&stamped_rows, &HashMap::new(), &at_home);
        assert!(held.pool.is_empty());
        assert_eq!(held.excluded.get(&Exclusion::CoolingDown), Some(&1));
        assert_eq!(held.excluded_items[0].gate.map(|g| g.until), Some(t(next)));
        // ... and at another head it is not.
        let gone = gate(&stamped_rows, &HashMap::new(), &moved);
        assert_eq!(gone.pool.iter().map(|c| c.target()).collect::<Vec<_>>(), vec![KLT_PR]);
        assert_eq!(gone.excluded.get(&Exclusion::CoolingDown), None);
        // A rung whose due time passed is returned in the past: it gates nothing.
        let later = t(next) + chrono::Duration::minutes(1);
        let lapsed = ladder_due(&rows, later, &at_home);
        assert_eq!(lapsed.len(), 3);
        assert!(lapsed.iter().all(|(_, _, until)| *until <= later));
        let mut cooldowns = StepCooldowns::default();
        for (item, role, until) in &lapsed {
            cooldowns.insert(*item, *role, *until);
        }
        assert!(lapsed
            .iter()
            .all(|(item, role, _)| !cooldowns.is_cooling(*item, *role, later)));
    }
}

// ------------------------------------------------- the Judge CI hold (#12042)

mod ci_hold {
    use super::*;
    use chrono::TimeZone;
    use serde_json::{json, Value};

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap()
    }

    /// One check run in `status`, started `hours_ago`.
    fn checks(status: &str, hours_ago: i64) -> Value {
        let started = (now() - chrono::Duration::hours(hours_ago)).to_rfc3339();
        json!({"total_count": 1, "check_runs": [{"status": status, "started_at": started}]})
    }

    /// `pr_planning::ci_pending` (the #12003 rule) over a fixed forge.
    fn forge(page: Value) -> impl FnMut(&str) -> bool {
        move |sha: &str| {
            crate::pr_planning::ci_pending(sha, now(), |_, path| {
                Some(if path.contains("/status?") {
                    json!({"state": "success", "statuses": []})
                } else {
                    page.clone()
                })
            })
        }
    }

    /// A review-requested PR (a Judge step) and a curated issue.
    fn judge_and_issue() -> Vec<Item> {
        let rows = vec![
            row(5, &["loom:review-requested"], "", true),
            row(2, &["loom:curated"], "", false),
        ];
        let items = classify_rows(&rows, &IssueFacts::default());
        assert!(items.iter().any(|i| i.step() == Some(Step::Judge)), "{items:?}");
        items
    }

    fn judge(items: &[Item]) -> Verdict {
        items.iter().find(|i| i.pr == Some(5)).unwrap().verdict
    }

    fn heads() -> HashMap<u32, String> {
        HashMap::from([(5, HEAD.to_string())])
    }

    #[test]
    fn a_judge_step_with_ci_running_is_not_drawn() {
        let mut items = judge_and_issue();
        let held =
            hold_ci_pending(&mut items, &heads(), 4, |_| None, forge(checks("in_progress", 1)));
        assert_eq!(held, 1);
        assert_eq!(judge(&items), Verdict::Pass(PassReason::CiPending));
        assert_eq!(PassReason::CiPending.as_str(), "ci_pending");
        assert!(
            items
                .iter()
                .any(|i| i.issue == Some(2) && i.step().is_some()),
            "only the Judge step is held"
        );
    }

    #[test]
    fn it_is_drawn_once_ci_concludes() {
        let mut items = judge_and_issue();
        let held =
            hold_ci_pending(&mut items, &heads(), 4, |_| None, forge(checks("completed", 1)));
        assert_eq!(held, 0);
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn ci_pending_past_the_six_hour_cap_is_drawn() {
        let mut items = judge_and_issue();
        let held = hold_ci_pending(&mut items, &heads(), 4, |_| None, forge(checks("queued", 7)));
        assert_eq!(held, 0, "a run stuck past 6 h no longer holds the PR");
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn a_cached_answer_is_used_and_reads_are_budgeted() {
        let mut items = judge_and_issue();
        let held = hold_ci_pending(&mut items, &heads(), 4, |_| Some(true), |_| panic!("no read"));
        assert_eq!(held, 1, "a cached pending answer holds without a read");

        let mut items = judge_and_issue();
        let held = hold_ci_pending(&mut items, &heads(), 0, |_| None, |_| panic!("no read"));
        assert_eq!(held, 0, "past the budget the step is drawn unread");
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));

        let mut items = judge_and_issue();
        let held = hold_ci_pending(&mut items, &HashMap::new(), 4, |_| None, |_| panic!("no read"));
        assert_eq!(held, 0, "a PR with no known head is drawn unread");
    }

    fn extras(
        state: Option<&str>,
        hours_ago: i64,
    ) -> std::collections::BTreeMap<u32, crate::discovery::ItemExtras> {
        let checks = state.map(|s| crate::discovery::Checks {
            state: s.to_string(),
            started_at: Some((now() - chrono::Duration::hours(hours_ago)).to_rfc3339()),
        });
        std::collections::BTreeMap::from([(
            5,
            crate::discovery::ItemExtras {
                checks,
                ..Default::default()
            },
        )])
    }

    /// Run the gather's wiring: the snapshot's verdict first, a counted read
    /// only for a head with no summary (#12317).
    fn with_snapshot(
        items: &mut [Item],
        summaries: &std::collections::BTreeMap<u32, crate::discovery::ItemExtras>,
    ) -> (usize, usize) {
        let verdicts = summary_verdicts(&heads(), summaries, now());
        let reads = std::cell::Cell::new(0usize);
        let held = hold_ci_pending(
            items,
            &heads(),
            4,
            |sha| verdicts.get(sha).copied(),
            |_| {
                reads.set(reads.get() + 1);
                false
            },
        );
        (held, reads.get())
    }

    #[test]
    fn a_pending_summary_holds_the_judge_step_without_a_read() {
        let mut items = judge_and_issue();
        let (held, reads) = with_snapshot(&mut items, &extras(Some("pending"), 1));
        assert_eq!((held, reads), (1, 0));
        assert_eq!(judge(&items), Verdict::Pass(PassReason::CiPending));
    }

    #[test]
    fn a_success_or_failure_summary_admits_the_judge_step_without_a_read() {
        for state in ["success", "failure"] {
            let mut items = judge_and_issue();
            let (held, reads) = with_snapshot(&mut items, &extras(Some(state), 1));
            assert_eq!((held, reads), (0, 0), "{state}");
            assert_eq!(judge(&items), Verdict::Step(Step::Judge));
        }
    }

    #[test]
    fn a_pending_summary_older_than_six_hours_is_drawn() {
        let mut items = judge_and_issue();
        let (held, reads) = with_snapshot(&mut items, &extras(Some("pending"), 7));
        assert_eq!((held, reads), (0, 0));
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn a_missing_summary_falls_back_to_one_counted_read() {
        let mut items = judge_and_issue();
        let (held, reads) = with_snapshot(&mut items, &extras(None, 0));
        assert_eq!((held, reads), (0, 1));
    }
}

// --------------------------------- the Judge backstop hold (#15097)

mod backstop_hold {
    use super::*;
    use chrono::TimeZone;
    use serde_json::{json, Value};

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 23, 12, 0, 0).unwrap()
    }

    /// A no-verdict Judge release record `hours_ago` at `HEAD` under the PR's
    /// current label digest (`["loom:review-requested"]` →
    /// `review-requested`), as the forge returns it.
    fn record(hours_ago: i64) -> Value {
        let at = (now() - chrono::Duration::hours(hours_ago)).to_rfc3339();
        json!({
            "body": format!(
                "<!-- loom:pr-lease-released role=judge host=h sweep=s \
                 head={HEAD} verdict=none labels=review-requested -->"
            ),
            "updated_at": at,
        })
    }

    /// Three records inside the 24 h window: past `MAX_PER_WINDOW`, held
    /// until the oldest of them ages out.
    fn held_records() -> Vec<Value> {
        vec![record(1), record(2), record(3)]
    }

    /// A review-requested PR (a Judge step) and a curated issue.
    fn judge_and_issue() -> Vec<Item> {
        let rows = vec![
            row(5, &["loom:review-requested"], "", true),
            row(2, &["loom:curated"], "", false),
        ];
        let items = classify_rows(&rows, &IssueFacts::default());
        assert!(items.iter().any(|i| i.step() == Some(Step::Judge)), "{items:?}");
        items
    }

    fn judge(items: &[Item]) -> Verdict {
        items.iter().find(|i| i.pr == Some(5)).unwrap().verdict
    }

    fn heads() -> HashMap<u32, String> {
        HashMap::from([(5, HEAD.to_string())])
    }

    fn labels() -> HashMap<u32, Vec<String>> {
        HashMap::from([(5, vec!["loom:review-requested".to_string()])])
    }

    #[test]
    fn a_judge_step_held_by_the_backstop_is_not_drawn() {
        let mut items = judge_and_issue();
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels(),
            4,
            now(),
            |_| None,
            |_| Some(held_records()),
        );
        assert_eq!(held, 1);
        assert_eq!(judge(&items), Verdict::Pass(PassReason::BackstopHeld));
        assert_eq!(PassReason::BackstopHeld.as_str(), "backstop_held");
        assert!(
            items
                .iter()
                .any(|i| i.issue == Some(2) && i.step().is_some()),
            "only the Judge step is held"
        );
    }

    #[test]
    fn it_is_drawn_once_the_hold_ends() {
        let mut items = judge_and_issue();
        // The same records a day later: aged out of the 24 h window, and the
        // one survivor's 1 h cooldown has passed.
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels(),
            4,
            now() + chrono::Duration::hours(22),
            |_| None,
            |_| Some(held_records()),
        );
        assert_eq!(held, 0);
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn a_pr_that_is_not_held_stays_drawn() {
        let mut items = judge_and_issue();
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels(),
            4,
            now(),
            |_| None,
            |_| Some(vec![record(10)]),
        );
        assert_eq!(held, 0, "one record's 1 h cooldown has passed");
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn an_unreadable_record_list_stays_drawn() {
        let mut items = judge_and_issue();
        let held =
            hold_judge_backstop(&mut items, &heads(), &labels(), 4, now(), |_| None, |_| None);
        assert_eq!(held, 0, "a failed comment read fails open");
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn a_read_past_the_per_tick_budget_stays_drawn() {
        let mut items = judge_and_issue();
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels(),
            0,
            now(),
            |_| None,
            |_| panic!("no read"),
        );
        assert_eq!(held, 0, "past the budget the step is drawn unread");
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn a_cached_comment_list_holds_without_a_read() {
        let mut items = judge_and_issue();
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels(),
            0,
            now(),
            |_| Some(held_records()),
            |_| panic!("no read"),
        );
        assert_eq!(held, 1, "a cached comment list holds without a read");

        let mut items = judge_and_issue();
        let held = hold_judge_backstop(
            &mut items,
            &HashMap::new(),
            &labels(),
            4,
            now(),
            |_| None,
            |_| panic!("no read"),
        );
        assert_eq!(held, 0, "a PR with no known head is drawn unread");
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    /// #17488: a protected hold's independent second review is held by its own
    /// records, at the held shape's digest — the pass a second-runtime Judge
    /// left without a verdict — like any other Judge step, instead of spending
    /// a draw slot and a pre-claim only to be refused. One record is an hour.
    #[test]
    fn a_second_review_judge_step_is_held_by_its_own_records() {
        let second = || {
            Some(crate::work_finder::step_item::SecondReview {
                head: HEAD.to_string(),
                exclude_runtimes: vec!["claude".to_string()],
            })
        };
        let labels = HashMap::from([(5, vec!["loom:blocked".to_string(), "loom:pr".to_string()])]);
        let records = vec![json!({
            "body": format!(
                "<!-- loom:pr-lease-released role=judge host=h sweep=s step=judge runtime=codex \
                 head={HEAD} verdict=none labels=blocked,pr review=second -->"
            ),
            "updated_at": (now() - chrono::Duration::minutes(10)).to_rfc3339(),
        })];
        let mut items = judge_and_issue();
        items
            .iter_mut()
            .find(|i| i.pr == Some(5))
            .unwrap()
            .second_review = second();
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels,
            4,
            now(),
            |_| Some(records.clone()),
            |_| panic!("no read"),
        );
        assert_eq!(held, 1);
        assert_eq!(judge(&items), Verdict::Pass(PassReason::BackstopHeld));
        assert_eq!(
            items
                .iter()
                .find(|i| i.pr == Some(5))
                .unwrap()
                .second_review,
            second(),
            "the hold passes the step; it does not reclassify it"
        );

        // An hour later the record has aged into no hold.
        let mut items = judge_and_issue();
        items
            .iter_mut()
            .find(|i| i.pr == Some(5))
            .unwrap()
            .second_review = second();
        let held = hold_judge_backstop(
            &mut items,
            &heads(),
            &labels,
            4,
            now() + chrono::Duration::hours(2),
            |_| Some(records.clone()),
            |_| panic!("no read"),
        );
        assert_eq!(held, 0);
        assert_eq!(judge(&items), Verdict::Step(Step::Judge));
    }

    #[test]
    fn a_removed_operator_hold_allows_one_more_draw_of_the_held_second_review() {
        use crate::judge_backstop::{hold_marker, Hold, PassRole};
        let at = now() - chrono::Duration::minutes(10);
        let miss = |id| {
            json!({
                "id": id,
                "body": format!(
                    "<!-- loom:pr-lease-released role=judge host=h sweep=step-judge-5-{id}                      head={HEAD} verdict=none labels=blocked,pr review=second -->"
                ),
                "updated_at": at.to_rfc3339(),
            })
        };
        let hold = Hold {
            head: HEAD.into(),
            ci: "-".into(),
            count: 3,
            role: PassRole::Judge,
            label_applied: true,
            released: None,
        };
        let mut records = vec![
            miss(1),
            miss(2),
            miss(3),
            json!({
                "id": 4,
                "body": hold_marker(&hold),
                "updated_at": at.to_rfc3339(),
            }),
        ];
        let labels = HashMap::from([(5, vec!["loom:blocked".to_string(), "loom:pr".to_string()])]);
        let draw = |records: &[serde_json::Value]| {
            let mut items = judge_and_issue();
            items
                .iter_mut()
                .find(|i| i.pr == Some(5))
                .unwrap()
                .second_review = Some(crate::work_finder::step_item::SecondReview {
                head: HEAD.into(),
                exclude_runtimes: vec!["claude".into()],
            });
            hold_judge_backstop(
                &mut items,
                &heads(),
                &labels,
                0,
                now(),
                |_| Some(records.to_vec()),
                |_| panic!("no read"),
            );
            judge(&items)
        };
        assert_eq!(draw(&records), Verdict::Step(Step::Judge));
        records.push(miss(5));
        assert_eq!(draw(&records), Verdict::Pass(PassReason::BackstopHeld));
    }
}

/// #12074: a failed open-PR listing keeps the last good PR set but never
/// vouches for a Builder step (the flag stays false); with nothing cached it
/// is empty, as before.
#[test]
fn a_failed_pull_listing_keeps_the_last_good_set_unvouched() {
    let slug = format!("acme/pulls-last-good-{}", std::process::id());
    let (none, ok) = pulls_or_last_good(&slug, None);
    assert!(none.is_empty() && ok.is_none());
    let pull = RestPull {
        number: 7,
        ..RestPull::default()
    };
    let (fresh, ok) = pulls_or_last_good(&slug, Some(vec![pull.clone()]));
    assert_eq!((fresh.len(), ok.is_some()), (1, true));
    let (kept, ok) = pulls_or_last_good(&slug, None);
    assert_eq!(kept, vec![pull]);
    assert!(ok.is_none(), "a last good PR listing never vouches for a Builder step");
}

/// The same cooldown construction and weighted draw used by the driver.
fn weigh_gathered(
    gathered: &Gathered,
    ledger: &crate::step_dispatch::outcome_ledger::OutcomeLedger,
    now: DateTime<Utc>,
) -> crate::step_dispatch::item_draw::Weighing {
    use crate::step_dispatch::item_draw::{weigh, ItemWeights, WeighContext};
    weigh(
        &gathered.inputs,
        &WeighContext {
            now,
            build_backoff_engaged: false,
            pool_exhausted_roles: Default::default(),
            parked_roles: Default::default(),
            host_id: "crew".into(),
            workspace_idx: 0,
            cooldowns: gathered.cooldowns(ledger, now),
        },
        &ItemWeights::default(),
    )
}

#[test]
fn an_upgrade_draws_a_worker_caused_hold_on_its_worker_and_a_caching_peer() {
    use crate::fleet_dispatch::worker::DAEMON_VERSION;
    use crate::install_compat::Version;
    use crate::step_dispatch::outcome_ledger::{parse_champion_line, OutcomeLedger};
    use std::time::Duration;

    let role = StepRole::ChampionMerge;
    let same = Version::parse(DAEMON_VERSION).unwrap();
    let newer = same.next_patch();
    let start = parse_time(Some("2026-12-27T10:00:00Z")).unwrap();
    let hour = chrono::Duration::hours(1);
    let now = start + hour * 2 + chrono::Duration::seconds(1);
    let rows = [
        row(9, &["loom:pr"], "", true),
        row(10, &["loom:pr"], "", true),
    ];
    let gathered = Gathered {
        inputs: draw_inputs(classify_rows(&rows, &IssueFacts::default()), &rows, |_, _| None),
        ..Default::default()
    };
    let (stop, _) = parse_champion_line(
        "CHAMPION-STEP mode=pr item=9 outcome=skipped reason=facts_unread",
        role,
        9,
    )
    .unwrap();
    let (ordinary, _) = parse_champion_line(
        "CHAMPION-STEP mode=pr item=10 outcome=skipped reason=merge_rc5",
        role,
        10,
    )
    .unwrap();

    let mut worker = OutcomeLedger::default();
    let mut peer = OutcomeLedger::default();
    for n in 0..3 {
        let at = start + hour * n;
        let recorded = worker.record(9, role, &stop, Duration::ZERO, at);
        assert!(!recorded.repeat_capped);
        assert_eq!(recorded.cooling_until, Some(at + chrono::Duration::minutes(30)));
        worker.record(10, role, &ordinary, Duration::ZERO, at);
    }
    peer.cache_captain(9, role, now + hour, None, None, Some(same), now);
    peer.arm_captain(10, role, now + hour, None, None, now);

    for ledger in [worker, peer] {
        let saved = serde_json::to_string(&ledger.persisted(now)).unwrap();
        let mut restarted = OutcomeLedger::default();
        restarted.restore(serde_json::from_str(&saved).unwrap(), now);
        assert!(weigh_gathered(&gathered, &restarted, now).pool.is_empty());

        let mut upgraded = OutcomeLedger::default();
        upgraded.restore_for_version(serde_json::from_str(&saved).unwrap(), now, Some(newer));
        let draw = weigh_gathered(&gathered, &upgraded, now);
        assert_eq!(draw.pool.iter().map(|c| c.target()).collect::<Vec<_>>(), [9]);
        assert!(draw.excluded_items.iter().any(|e| e.item.pr == Some(10)));
    }
}

mod held_at_head {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    /// PR 5, held (`loom:pr` + `loom:blocked`, a standing hold), so it
    /// classifies as a `ChampionHoldReevaluate` step.
    fn held_pr() -> Vec<Item> {
        let rows = vec![row(5, &["loom:pr", "loom:blocked"], "", true)];
        let markers = PullMarkers {
            champion_hold: true,
            ..PullMarkers::default()
        };
        let pulls = vec![pull_from_row(&rows[0], markers)];
        let inputs = build_inputs(
            &rows,
            pulls,
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let items = step_item::classify(&inputs);
        assert_eq!(items[0].step(), Some(Step::ChampionHoldReevaluate), "{items:?}");
        items
    }

    const RECORD_TIME: &str = "2026-12-03T10:00:00Z";

    fn markers(head: Option<&str>) -> PullMarkers {
        PullMarkers {
            hold_head: head.map(str::to_owned),
            hold_at: Some(RECORD_TIME.parse().unwrap()),
            ..Default::default()
        }
    }

    fn map(v: &str) -> HashMap<u32, String> {
        HashMap::from([(5, v.to_string())])
    }

    #[test]
    fn protected_wait_only_dispatches_a_second_review_with_pr_leases() {
        let rows = [row(5, &["loom:pr", "loom:blocked"], "", true)];
        let markers = serde_json::json!([{
            "id": 1,
            "author_association": "MEMBER",
            "body": format!("<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->"),
        }]);
        let policy = crate::comment_trust::TrustPolicy::default();
        let slug = "example/protected-review-lease";
        for (repo, expected) in [
            (ForgeRepo::github(Path::new("."), slug), Step::Judge),
            (ForgeRepo::gitea(Path::new("."), slug), Step::ChampionHoldReevaluate),
        ] {
            let (markers, _) = pull_markers(
                &repo,
                &rows,
                &HashMap::new(),
                0,
                &policy.digest(),
                &policy,
                |_, _| {
                    Some(TrustedComments::filtered(&policy, markers.as_array().unwrap().clone()))
                },
            );
            let pulls = vec![pull_from_row(&rows[0], markers[&5].clone())];
            let items = step_item::classify(&build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            ));
            assert_eq!(items[0].step(), Some(expected));
        }
    }

    #[test]
    fn protected_wait_reaches_champion_at_the_recorded_head() {
        use crate::champion_hold::{
            ratification, CRITICAL_FILE_HOLD_MARKER, MERGE_RISK_HOLD_MARKER,
        };
        use step_item::TrustedComments;
        for (notice, state, expected) in [
            (MERGE_RISK_HOLD_MARKER, "waiting", true),
            (CRITICAL_FILE_HOLD_MARKER, "waiting", true),
            (MERGE_RISK_HOLD_MARKER, "legacy", true),
            (MERGE_RISK_HOLD_MARKER, "operator", false),
            (CRITICAL_FILE_HOLD_MARKER, "independent", false),
            // A ratification hold is not a protected hold: the protected `waiting`
            // state does not apply, and main's review-coverage rule decides. This
            // bare notice covers no review, so the hold is re-evaluated (#17167).
            (ratification::HOLD_MARKER, "waiting", true),
        ] {
            let mut note = format!("{notice}\n<!-- champion:hold-state head={HEAD} -->");
            if state != "legacy" {
                note.push_str(&format!(
                    "\n<!-- champion:protected-merge state={state} head={HEAD} -->"
                ));
            }
            let policy = crate::comment_trust::TrustPolicy::new(
                crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
                None,
                vec![],
            );
            // Both reviews predate the hold. No later verdict acts as a release signal.
            let record = |id: u64, body: String| {
                serde_json::json!({"id":id, "body":body, "created_at":RECORD_TIME,
                "user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"}, "author_association":"MEMBER"})
            };
            let mut records = vec![];
            for (id, runtime) in [(1, "claude"), (3, "codex")] {
                let session = format!("step-judge-5-{id}");
                records.push(record(id, format!("<!-- loom:pr-lease-released role=judge host=h sweep={session} step=judge runtime={runtime} -->")));
                records.push(record(id+1, format!("<!-- loom:verdict-runtime runtime={runtime} session={session} -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->")));
            }
            records.push(record(5, note));
            let comments = TrustedComments::filtered(&policy, records);
            let rows = [row(5, &["loom:pr", "loom:blocked"], "", true)];
            let pulls = vec![pull_from_row(
                &rows[0],
                PullMarkers::from_trusted(&comments, "example-org/tool-repo", 5),
            )];
            let markers = HashMap::from([(5, pulls[0].markers.clone())]);
            let mut inputs = build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            second_review_at_head(&mut inputs.pulls, &map(HEAD));
            let mut items = step_item::classify(&inputs);
            let checks = hold_at_recorded_head(
                &mut items,
                &map(HEAD),
                &markers,
                None,
                &HashSet::new(),
                |_| ReviewInputs::from_records(&[]),
            );
            if markers[&5].retry_protected {
                assert!(checks.time_only.contains(&5), "{notice} / {state}: safeguard can recover");
                let result = InputSource {
                    heads: &map(HEAD),
                    checks: StepChecks {
                        summaries: None,
                        ci_facts: None,
                        since: Instant::now(),
                        now: Utc::now(),
                    },
                    base: &mut |_| unreachable!(),
                    auth: "auth",
                    time_only_holds: &checks.time_only,
                    listing: &mut |_| unreachable!(),
                    reviews: &mut |_| unreachable!(),
                }
                .fingerprint(Step::ChampionHoldReevaluate, &rows[0]);
                assert!(matches!(result, Err(StepInputSkip::Incomplete)), "{result:?}");
            }
            assert_eq!(
                items[0].step() == Some(Step::ChampionHoldReevaluate),
                expected,
                "{notice} / {state}"
            );
            if notice == MERGE_RISK_HOLD_MARKER && state == "waiting" {
                assert!(items[0].hold_observation.is_none());
                assert!(items[0].inputs.is_none());

                // Both runtime approvals already stand. The operator's
                // release should lift the rung while the safeguard still
                // needs a time-only retry if the evaluation keeps the hold.
                use crate::step_dispatch::outcome_ledger::OutcomeLedger;
                use crate::step_dispatch::reeval_ladder::advance;
                let held_at = RECORD_TIME.parse::<DateTime<Utc>>().unwrap();
                let now = held_at + chrono::Duration::minutes(5);
                let (body, rung) = advance("", StepRole::ChampionMerge, held_at, Some(HEAD), None);
                let rows = [row(
                    5,
                    &["loom:pr", "loom:blocked", "loom:auto-merge-ok"],
                    &body,
                    true,
                )];
                let weigh = |items| {
                    let heads = map(HEAD);
                    let inputs = draw_inputs(items, &rows, |_, _| None);
                    let gathered = Gathered {
                        reevals: ladder_state_for_draw(&rows, now, &heads, &inputs),
                        heads,
                        inputs,
                        ..Default::default()
                    };
                    let mut ledger = OutcomeLedger::default();
                    ledger.mirror_ladder(5, &rung, held_at);
                    ledger.arm_captain(5, StepRole::ChampionMerge, rung.next, None, None, held_at);
                    weigh_gathered(&gathered, &ledger, now)
                };
                assert!(weigh(items.clone()).pool.is_empty());
                let mut released_records = comments.records().to_vec();
                let mut operator = record(6, "clear the hold".into());
                operator["created_at"] = serde_json::json!(now);
                operator["updated_at"] = serde_json::json!(now);
                released_records.push(operator);
                let comments = TrustedComments::filtered(&policy, released_records);
                let marker = PullMarkers::from_trusted(&comments, "example-org/tool-repo", 5);
                assert!(marker.retry_protected && marker.newer_hold_input);
                let heads = map(HEAD);
                let mut inputs = build_inputs(
                    &rows,
                    vec![pull_from_row(&rows[0], marker.clone())],
                    &IssueFacts::default(),
                    RepoInput::default(),
                    HostInput::default(),
                );
                second_review_at_head(&mut inputs.pulls, &heads);
                items = step_item::classify(&inputs);
                let checks = hold_at_recorded_head(
                    &mut items,
                    &heads,
                    &HashMap::from([(5, marker)]),
                    None,
                    &HashSet::from([5]),
                    |_| ReviewInputs::from_records(&[]),
                );
                assert!(checks.time_only.contains(&5));
                fill_step_inputs(
                    &mut items,
                    &rows,
                    &mut InputSource {
                        heads: &heads,
                        checks: StepChecks {
                            summaries: None,
                            ci_facts: None,
                            since: Instant::now(),
                            now,
                        },
                        auth: "",
                        time_only_holds: &checks.time_only,
                        base: &mut |_| unreachable!(),
                        listing: &mut |_| unreachable!(),
                        reviews: &mut |_| unreachable!(),
                    },
                );
                let draw = weigh(items);
                assert_eq!(draw.pool.len(), 1);
                let candidate = &draw.pool[0];
                assert_eq!(candidate.step, Step::ChampionHoldReevaluate);
                let claim =
                    crate::step_dispatch::tick::step_inputs(candidate.step, &candidate.item)
                        .unwrap();
                assert!(claim.fingerprint.released_hold);
                assert!(!claim.fingerprint.is_complete_for(&claim.kind));
            }
        }
    }

    /// #17523: Champion rechecks a waiting hold at a commit that is later
    /// discarded, and the branch returns to the notice's head. The binding
    /// recheck named the discarded commit, so it cannot hold the PR at the
    /// head it never assessed: Champion is drawn to reassess it.
    #[test]
    fn a_binding_recheck_at_a_discarded_head_does_not_hold_the_rollback() {
        use crate::champion_hold::MERGE_RISK_HOLD_MARKER;
        use step_item::TrustedComments;
        const DISCARDED: &str = "fedcba9876543210fedcba9876543210fedcba98";
        let policy = crate::comment_trust::TrustPolicy::new(
            crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
            None,
            vec![],
        );
        let record = |id: u64, body: String| {
            serde_json::json!({"id":id, "body":body, "created_at":RECORD_TIME,
            "user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"}, "author_association":"MEMBER"})
        };
        let draw = |state: &str, assessed: &str| {
            let session = "step-judge-5-1";
            let records = vec![
                record(1, format!("<!-- loom:pr-lease-released role=judge host=h sweep={session} step=judge runtime=claude -->")),
                record(2, format!("<!-- loom:verdict-runtime runtime=claude session={session} -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->")),
                record(3, format!("{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->")),
                record(4, format!("<!-- champion:protected-assessment kind=merge-risk -->\n<!-- champion:protected-merge state={state} head={assessed} -->")),
            ];
            let comments = TrustedComments::filtered(&policy, records);
            let rows = [row(5, &["loom:pr", "loom:blocked"], "", true)];
            let marker = PullMarkers::from_trusted(&comments, "example-org/tool-repo", 5);
            let markers = HashMap::from([(5, marker.clone())]);
            let mut inputs = build_inputs(
                &rows,
                vec![pull_from_row(&rows[0], marker)],
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            let heads = map(HEAD);
            second_review_at_head(&mut inputs.pulls, &heads);
            let mut items = step_item::classify(&inputs);
            let checks =
                hold_at_recorded_head(&mut items, &heads, &markers, None, &HashSet::new(), |_| {
                    ReviewInputs::from_records(&[])
                });
            (items.remove(0), checks.held)
        };
        for state in ["operator", "independent"] {
            let (item, held) = draw(state, DISCARDED);
            assert_eq!(held, 0, "{state}");
            assert_eq!(item.step(), Some(Step::ChampionHoldReevaluate), "{state}");
            assert!(item.hold_observation.is_some(), "{state}: Champion reassesses the head");
            // The same binding assessment at the live head still holds it.
            let (item, held) = draw(state, HEAD);
            assert_eq!(held, 1, "{state}");
            assert_eq!(item.verdict, Verdict::Pass(PassReason::HeldAtHead), "{state}");
        }
    }

    /// #16710: a protected merge waiting at its live head needs a host
    /// checkout. An ordinary merge, a hold of another class, a moved head and
    /// an unknown one do not, so private seats keep taking those.
    #[test]
    fn only_a_protected_merge_at_its_live_head_needs_a_host_checkout() {
        use crate::champion_hold::MERGE_RISK_HOLD_MARKER;
        use step_item::TrustedComments;
        let policy = crate::comment_trust::TrustPolicy::new(
            crate::forge_identity::FleetLogins::of(&crate::forge_identity::Roster::default()),
            None,
            vec![],
        );
        let marked = |state: &str, sha: &str| {
            let body = format!(
                "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={sha} -->\n\
                 <!-- champion:protected-merge state={state} head={sha} -->"
            );
            let record = serde_json::json!({"id": 1, "body": body, "created_at": RECORD_TIME,
                "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
                "author_association": "MEMBER"});
            TrustedComments::filtered(&policy, vec![record])
        };
        let placed = |labels: &[&str], markers: PullMarkers, live: &HashMap<u32, String>| {
            let rows = vec![row(5, labels, "", true)];
            let pulls = vec![pull_from_row(&rows[0], markers.clone())];
            let inputs = build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            let mut items = step_item::classify(&inputs);
            items[0].second_review = None;
            let by_pr = HashMap::from([(5, markers)]);
            protected_merges_at_head(&mut items, &by_pr, live);
            (items[0].step().map(StepRole::from), items[0].host_checkout)
        };
        let from = |state: &str| {
            let mut m = PullMarkers::from_trusted(&marked(state, HEAD), "o/r", 5);
            m.second_review = None;
            m
        };
        let held = ["loom:pr", "loom:blocked"];
        let merge = Some(StepRole::ChampionMerge);
        assert_eq!(from("waiting").protected_waiting_head.as_deref(), Some(HEAD));
        assert_eq!(placed(&held, from("waiting"), &map(HEAD)), (merge, true));
        let moved = "f".repeat(40);
        assert_eq!(placed(&held, from("waiting"), &map(&moved)), (merge, false));
        assert_eq!(placed(&held, from("waiting"), &HashMap::new()), (merge, false));
        for other in ["operator", "independent"] {
            assert!(from(other).protected_waiting_head.is_none(), "{other}");
            assert!(!placed(&held, from(other), &map(HEAD)).1, "{other}");
        }
        assert_eq!(placed(&["loom:pr"], PullMarkers::default(), &map(HEAD)), (merge, false));
        // The Judge step of the same PR keeps every seat.
        let mut review = from("waiting");
        review.second_review = Some(step_item::SecondReview {
            head: HEAD.to_string(),
            exclude_runtimes: vec!["claude".to_string()],
        });
        assert_eq!(placed(&held, review, &map(HEAD)), (Some(StepRole::Judge), false));
    }

    /// #16709: the second-review Judge step stands only at the approved head.
    #[test]
    fn a_second_review_stands_only_at_the_approved_head() {
        let classified = |stage: &str, live: &HashMap<u32, String>| {
            let rows = vec![row(5, &[stage, "loom:blocked"], "", true)];
            let pulls = vec![pull_from_row(&rows[0], second_review_markers())];
            let mut inputs = build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            let dropped = second_review_at_head(&mut inputs.pulls, live);
            (step_item::classify(&inputs).remove(0), dropped)
        };
        let (item, dropped) = classified("loom:pr", &map(&HEAD[..12]));
        assert_eq!((item.step(), dropped), (Some(Step::Judge), 0));
        assert!(item.second_review.is_some());
        // The head moved, or is unknown (fail closed): back to the Champion
        // row, asking for nothing.
        for live in [map("fedcba9876543210"), HashMap::new()] {
            let (item, dropped) = classified("loom:pr", &live);
            assert_eq!((item.step(), dropped), (Some(Step::ChampionHoldReevaluate), 1));
            assert_eq!(item.second_review, None);
        }
        // Doctor handed back a new head. The old hold still appears in the
        // thread, but the explicit review request draws a regular Judge.
        let (item, _) = classified("loom:review-requested", &map("fedcba9876543210"));
        assert_eq!(item.step(), Some(Step::Judge));
        assert_eq!(item.second_review, None);
    }

    /// #18005: a linked operator hold admits the second Judge at the approved
    /// head, and still holds the Champion fallback at a moved or unknown one.
    #[test]
    fn a_linked_hold_passes_the_champion_fallback_of_a_second_review() {
        let classified = |held: bool, body: &str, unverified: bool, live| {
            let issue_labels: &[&str] = if held { &["loom:operator"] } else { &[] };
            let rows = vec![
                row(5, &["loom:pr", "loom:blocked"], body, true),
                row(42, issue_labels, "", false),
            ];
            let mut pulls = vec![pull_from_row(&rows[0], second_review_markers())];
            pulls[0].head_ref = Some("topic".into());
            pulls[0].linkage_unverified = unverified;
            let mut inputs = build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            second_review_at_head(&mut inputs.pulls, live);
            step_item::classify(&inputs)
                .into_iter()
                .find(|i| i.pr == Some(5))
                .unwrap()
        };
        let at = map(HEAD);
        let moved = map("fedcba9876543210");
        let unknown = HashMap::new();
        for (body, unverified, reason) in [
            ("Closes #42", false, PassReason::Operator),
            ("Part of #42", true, PassReason::OperatorLinkUnverified),
        ] {
            let item = classified(true, body, unverified, &at);
            assert_eq!(item.step(), Some(Step::Judge), "{body}: {item:?}");
            for live in [&moved, &unknown] {
                let item = classified(true, body, unverified, live);
                assert_eq!(item.verdict, Verdict::Pass(reason), "{body}: {item:?}");
                assert_eq!(item.operator_hold_issue, Some(42), "{body}");
                assert_eq!(item.second_review, None, "{body}");
                let item = classified(false, body, unverified, live);
                assert_eq!(item.step(), Some(Step::ChampionHoldReevaluate), "{body}");
            }
        }
    }

    /// #18005: a row-only PR's branch may join an issue its body never names.
    /// It waits only where that join could refuse the step: any step under a
    /// frozen issue, a non-review step under an operator-held one.
    #[test]
    fn a_row_only_pr_waits_only_where_a_hidden_link_could_refuse_the_step() {
        let classified = |label: &str, body: &str, frozen: &[u32]| {
            let mut rows = vec![
                row(100, &[label], body, true),
                row(42, &["loom:operator"], "", false),
            ];
            rows.extend(frozen.iter().map(|&n| row(n, &["loom:frozen"], "", false)));
            let pulls = vec![pull_from_row(&rows[0], PullMarkers::default())];
            let inputs = build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            step_item::classify(&inputs)
                .into_iter()
                .find(|i| i.pr == Some(100))
                .unwrap()
        };
        let waits = Verdict::Pass(PassReason::OperatorLinkUnverified);
        assert_eq!(classified("loom:pr", "", &[]).verdict, waits);
        assert_eq!(classified("loom:review-requested", "Part of #42", &[43]).verdict, waits);
        for (label, step) in [
            ("loom:review-requested", Step::Judge),
            ("loom:changes-requested", Step::Doctor),
        ] {
            let item = classified(label, "Closes #42", &[]);
            assert_eq!(item.step(), Some(step), "{item:?}");
        }
    }

    /// #18005: a listing that names the branch but not its repository cannot
    /// rule out that branch's join; a confirmed fork can.
    #[test]
    fn an_unknown_head_repo_waits_for_the_builder_branch_issue() {
        let classified = |label: &str, body: &str, branch: &str, fork: bool| {
            let rows = vec![
                row(100, &[label], body, true),
                row(42, &["loom:operator"], "", false),
                row(43, &["loom:frozen"], "", false),
            ];
            let mut pull = pull_from_row(&rows[0], PullMarkers::default());
            pull.head_ref = Some(branch.to_string());
            pull.head_repo_unknown = !fork;
            pull.linkage_unverified = !fork;
            let inputs = build_inputs(
                &rows,
                vec![pull],
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            step_item::classify(&inputs)
                .into_iter()
                .find(|i| i.pr == Some(100))
                .unwrap()
        };
        for (label, body, branch, step) in [
            ("loom:pr", "", "feature/issue-42", Step::ChampionMerge),
            ("loom:review-requested", "Part of #42", "feature/issue-43", Step::Judge),
        ] {
            let item = classified(label, body, branch, false);
            assert_eq!(item.verdict, Verdict::Pass(PassReason::OperatorLinkUnverified), "{item:?}");
            let fork = classified(label, body, branch, true);
            assert_eq!(fork.step(), Some(step), "{fork:?}");
        }
    }

    /// #18005: with the head repository unreported, the issues a same-repo
    /// head would link are read with every label rule of the step, and the
    /// exclusion names the issue that refused it.
    #[test]
    fn a_possible_link_is_gated_by_every_label_rule() {
        let classified = |label: &str, body: &str, branch: &str, other: &str, fork: bool| {
            let rows = vec![
                row(100, &[label], body, true),
                row(42, &["loom:operator"], "", false),
                row(43, &[other], "", false),
            ];
            let mut pull = pull_from_row(&rows[0], PullMarkers::default());
            pull.head_ref = Some(branch.to_string());
            pull.author_untrusted = true;
            pull.same_repo = false;
            pull.head_repo_unknown = !fork;
            pull.linkage_unverified = !fork;
            let inputs = build_inputs(
                &rows,
                vec![pull],
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput {
                    extra_skip_labels: vec!["codex-pilot".to_string()],
                    ..HostInput::default()
                },
            );
            step_item::classify(&inputs)
                .into_iter()
                .find(|i| i.pr == Some(100))
                .unwrap()
        };
        let waits = Verdict::Pass(PassReason::OperatorLinkUnverified);
        // An untrusted author's closing link still holds the merge until the
        // head is confirmed to be a fork.
        let item = classified("loom:pr", "Closes #42", "topic", "loom:issue", false);
        assert_eq!(item.verdict, waits, "{item:?}");
        assert_eq!(item.operator_hold_issue, Some(42), "{item:?}");
        let fork = classified("loom:pr", "Closes #42", "topic", "loom:issue", true);
        assert_eq!(fork.step(), Some(Step::ChampionMerge), "{fork:?}");
        for other in ["loom:frozen", "external", "loom:curating", "codex-pilot"] {
            for (label, step) in [
                ("loom:review-requested", Step::Judge),
                ("loom:changes-requested", Step::Doctor),
            ] {
                let branch = "feature/issue-43";
                let item = classified(label, "Closes #42", branch, other, false);
                assert_eq!(item.verdict, waits, "{other}: {item:?}");
                assert_eq!(item.operator_hold_issue, Some(43), "{other}: {item:?}");
                let fork = classified(label, "Closes #42", branch, other, true);
                assert_eq!(fork.step(), Some(step), "{other}: {fork:?}");
            }
        }
        // An operator hold alone admits the review.
        let item = classified(
            "loom:review-requested",
            "Closes #42",
            "feature/issue-42",
            "loom:issue",
            false,
        );
        assert_eq!(item.step(), Some(Step::Judge), "{item:?}");
    }

    /// #18005: with no branch name at all, any open issue may be the Builder
    /// join, so every label rule of the step applies to it.
    #[test]
    fn a_row_only_pr_is_gated_by_every_label_rule_on_a_possible_join() {
        let classified = |label: &str, other: &str| {
            let rows = vec![
                row(100, &[label], "Closes #42", true),
                row(42, &["loom:operator"], "", false),
                row(43, &[other], "", false),
            ];
            let pulls = vec![pull_from_row(&rows[0], PullMarkers::default())];
            let inputs = build_inputs(
                &rows,
                pulls,
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput {
                    extra_skip_labels: vec!["codex-pilot".to_string()],
                    ..HostInput::default()
                },
            );
            step_item::classify(&inputs)
                .into_iter()
                .find(|i| i.pr == Some(100))
                .unwrap()
        };
        for (label, step) in [
            ("loom:review-requested", Step::Judge),
            ("loom:changes-requested", Step::Doctor),
        ] {
            for other in ["external", "loom:curating", "codex-pilot"] {
                let item = classified(label, other);
                assert_eq!(
                    item.verdict,
                    Verdict::Pass(PassReason::OperatorLinkUnverified),
                    "{other}: {item:?}"
                );
                assert_eq!(item.operator_hold_issue, Some(43), "{other}: {item:?}");
            }
            // An operator hold alone, and a building claim under an open PR,
            // admit the review.
            for other in ["loom:issue", "loom:building"] {
                let item = classified(label, other);
                assert_eq!(item.step(), Some(step), "{other}: {item:?}");
            }
        }
    }

    /// #18005: a mention stays a mention whichever repository the head is in,
    /// so an unreported one holds no merge over it; a closing link does.
    #[test]
    fn an_unknown_head_repo_holds_a_merge_for_a_closing_link_not_a_mention() {
        let classified = |body: &str, unknown: bool| {
            let rows = vec![
                row(100, &["loom:pr"], body, true),
                row(42, &["loom:operator"], "", false),
            ];
            let mut pull = pull_from_row(&rows[0], PullMarkers::default());
            pull.head_ref = Some("topic".to_string());
            pull.author_untrusted = true;
            pull.same_repo = false;
            pull.head_repo_unknown = unknown;
            pull.linkage_unverified = unknown;
            let inputs = build_inputs(
                &rows,
                vec![pull],
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            );
            step_item::classify(&inputs)
                .into_iter()
                .find(|i| i.pr == Some(100))
                .unwrap()
        };
        for unknown in [false, true] {
            let item = classified("Part of #42", unknown);
            assert_eq!(item.step(), Some(Step::ChampionMerge), "{item:?}");
        }
        let item = classified("Closes #42", true);
        assert_eq!(item.verdict, Verdict::Pass(PassReason::OperatorLinkUnverified), "{item:?}");
    }

    /// #18005: the possible links gate the item that owns the PR only. An
    /// issue sharing it keeps its own `shared_pr` item, so each artifact has
    /// one row.
    #[test]
    fn a_possible_link_does_not_exclude_an_issue_sharing_the_pr() {
        let rows = vec![
            row(100, &["loom:review-requested"], "Closes #7\n\nPart of #8", true),
            row(7, &[], "", false),
            row(8, &[], "", false),
            row(42, &["loom:operator"], "", false),
        ];
        let mut pull = pull_from_row(&rows[0], PullMarkers::default());
        pull.head_ref = Some("feature/issue-42".to_string());
        let inputs = build_inputs(
            &rows,
            vec![pull],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let items = step_item::classify(&inputs);
        let shared = items.iter().find(|i| i.issue == Some(8)).unwrap();
        assert_eq!(shared.verdict, Verdict::Pass(PassReason::SharedPr), "{shared:?}");
        assert_eq!(shared.operator_hold_issue, None);
        assert_eq!(
            items
                .iter()
                .filter(|i| i.step() == Some(Step::Judge))
                .count(),
            1
        );
    }

    fn second_review_markers() -> PullMarkers {
        PullMarkers {
            champion_hold: true,
            second_review: Some(step_item::SecondReview {
                head: HEAD.to_string(),
                exclude_runtimes: vec!["claude".to_string()],
            }),
            ..PullMarkers::default()
        }
    }

    fn run(
        heads: &HashMap<u32, String>,
        hold: &HashMap<u32, String>,
        released: &[u32],
    ) -> (usize, Verdict) {
        run_newer(heads, hold, released, &[])
    }

    fn run_newer(
        heads: &HashMap<u32, String>,
        hold: &HashMap<u32, String>,
        released: &[u32],
        newer: &[u32],
    ) -> (usize, Verdict) {
        let mut items = held_pr();
        let mut marker = markers(hold.get(&5).map(String::as_str));
        marker.newer_hold_input = newer.contains(&5);
        let result = hold_at_recorded_head(
            &mut items,
            heads,
            &HashMap::from([(5, marker)]),
            None,
            &released.iter().copied().collect(),
            |_| ReviewInputs::from_records(&[]),
        );
        (result.held, items[0].verdict)
    }

    /// At its held head, with `recorded` the digest the hold wrote (`None`
    /// for a legacy hold) and `current` the repo's digest now.
    fn run_auth(recorded: Option<&str>, current: Option<&str>) -> usize {
        let mut items = held_pr();
        let mut marker = markers(Some(HEAD));
        marker.hold_auth = recorded.map(str::to_owned);
        hold_at_recorded_head(
            &mut items,
            &map(HEAD),
            &HashMap::from([(5, marker)]),
            current,
            &HashSet::new(),
            |_| ReviewInputs::from_records(&[]),
        )
        .held
    }

    fn review_records(comments: &[&str]) -> TrustedComments {
        let records = comments
            .iter()
            .enumerate()
            .map(|(idx, body)| {
                serde_json::json!({
                    "body": body,
                    "id": idx + 1,
                    "html_url": format!("https://example.org/review/{idx}"),
                    "created_at": "2026-12-03T12:00:00Z",
                    "user": {"login": "maintainer"},
                    "author_association": "MEMBER",
                })
            })
            .collect();
        TrustedComments::filtered(&crate::comment_trust::TrustPolicy::default(), records)
    }

    fn draw_ratification(labels: &[&str], comments: &[&str]) -> Verdict {
        let records = review_records(comments);
        let mut markers = PullMarkers::from_trusted(&records, "example-org/tool-repo", 5)
            .with_cycle_grant(
                &records,
                &crate::comment_trust::TrustPolicy::default(),
                "example-org/tool-repo#5",
            );
        markers.bind_cycle_grant(Some(HEAD));
        let read = HashMap::from([(5, markers.clone())]);
        let rows = vec![row(5, labels, "", true)];
        let pulls = vec![pull_from_row(&rows[0], markers)];
        let inputs = build_inputs(
            &rows,
            pulls,
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let mut items = step_item::classify(&inputs);
        hold_at_recorded_head(&mut items, &map(HEAD), &read, None, &HashSet::new(), |_| {
            ReviewInputs::from_records(&[])
        });
        items[0].verdict
    }

    fn stamp(comments: &[&str]) -> String {
        use crate::champion_hold::ratification::{review_stamp, trusted_key_status};
        let keys = trusted_key_status(
            "example-org/tool-repo",
            5,
            HEAD,
            review_records(comments).records(),
        )
        .unwrap();
        review_stamp(Some(&keys))
    }

    #[test]
    fn a_late_ratification_review_and_a_failed_handoff_reach_champion_at_the_held_head() {
        use crate::champion_hold::ratification::{HOLD_MARKER, RELEASED_MARKER};
        let notice = |reviews: &str| {
            format!("{HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:ratification-reviews {reviews} -->")
        };
        let hold = notice(&stamp(&[]));
        let key = format!("<!-- RATIFY-KEY: ee verdict=request-changes block=example-org/tool-repo#5 sha={HEAD} reviewer=ee-1 date=2026-12-03 -->");
        let routed = format!("{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:ratification-doctor head={HEAD} -->");
        let held = &["loom:pr", "loom:blocked"];
        let champion = Verdict::Step(Step::ChampionHoldReevaluate);
        assert_eq!(draw_ratification(held, &[&hold]), Verdict::Pass(PassReason::HeldAtHead));
        assert_eq!(draw_ratification(held, &[&hold, &key]), champion);
        // A late key that routes nowhere (ee approve + market escalate, a gated
        // request-changes) is answered by a refreshed hold notice, which
        // follows the key: the hold is held at its head again, not redrawn
        // every tick.
        let seen = notice(&stamp(&[&hold, &key]));
        assert_eq!(
            draw_ratification(held, &[&hold, &key, &seen]),
            Verdict::Pass(PassReason::HeldAtHead)
        );
        // Editing the same comment changes its verdict without moving it in the thread.
        assert_eq!(
            draw_ratification(held, &[&hold, &key.replace("request-changes", "approve"), &seen]),
            champion
        );
        // A marker for another PR cannot change the effective reviews.
        assert_eq!(
            draw_ratification(held, &[&hold, &key.replace("#5", "#6")]),
            Verdict::Pass(PassReason::HeldAtHead)
        );
        // On a first-tick or late rejection, the retry marker wakes Champion
        // even when the notice records the current reviews at this SHA.
        let retry =
            |notice: &str| format!("{notice}\n<!-- champion:ratification-doctor-pending -->");
        let first_pending = retry(&notice(&stamp(&[&key])));
        assert_eq!(draw_ratification(held, &[&key, &first_pending]), champion);
        let pending = retry(&seen);
        assert_eq!(draw_ratification(held, &[&hold, &key, &pending]), champion);
        assert_eq!(
            draw_ratification(&["loom:changes-requested"], &[&key, &first_pending, &routed]),
            Verdict::Step(Step::Doctor)
        );
    }

    #[test]
    fn correcting_the_ee_classification_wakes_a_ratification_hold_at_the_same_head() {
        use crate::champion_hold::ratification::HOLD_MARKER;
        let held = &["loom:pr", "loom:blocked"];
        let ee = format!("<!-- RATIFY-KEY: ee verdict=approve block=example-org/tool-repo#5 sha={HEAD} reviewer=ee-1 date=2026-12-03 -->");
        let market = format!("<!-- RATIFY-KEY: market verdict=not-applicable block=example-org/tool-repo#5 sha={HEAD} reviewer=market-1 date=2026-12-03 -->");
        let relaxed = format!("{ee}\nChange type: relax-after-fail");
        let stamp = stamp(&[&relaxed, &market]);
        let hold = format!("{HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:ratification-reviews {stamp} -->");
        assert_eq!(
            draw_ratification(held, &[&relaxed, &market, &hold]),
            Verdict::Pass(PassReason::HeldAtHead)
        );
        // Same marker ID, reviewer, verdict, and PR head. Only its classification changed.
        assert_eq!(
            draw_ratification(held, &[&ee, &market, &hold]),
            Verdict::Step(Step::ChampionHoldReevaluate)
        );
    }

    #[test]
    fn a_separate_hold_wakes_champion_when_a_keys_release_loses_approval() {
        use crate::champion_hold::ratification::{KEYS_LINE, RELEASED_MARKER};
        let held = &["loom:pr", "loom:blocked"];
        let state = format!("<!-- champion:hold-state head={HEAD} -->");
        let ee = format!("<!-- RATIFY-KEY: ee verdict=approve block=example-org/tool-repo#5 sha={HEAD} reviewer=ee-1 date=2026-12-03 -->");
        let market = format!("<!-- RATIFY-KEY: market verdict=competitive block=example-org/tool-repo#5 sha={HEAD} reviewer=market-1 date=2026-12-03 -->");
        let released = format!("{RELEASED_MARKER}\n{state}\n{KEYS_LINE} head={HEAD} -->");
        // A separate, operator-bound hold. A legacy unassessed protected
        // hold must always be drawn, independently of ratification.
        let other = format!(
            "{}\n{state}\n<!-- champion:protected-merge state=operator head={HEAD} -->",
            crate::champion_hold::MERGE_RISK_HOLD_MARKER
        );
        let quiet = Verdict::Pass(PassReason::HeldAtHead);
        let wake = Verdict::Step(Step::ChampionHoldReevaluate);
        assert_eq!(draw_ratification(held, &[&ee, &market, &released, &other]), quiet);
        let revised = market.replace("competitive", "escalate");
        // A new review and an in-place edit both change the effective decision.
        assert_eq!(draw_ratification(held, &[&ee, &market, &released, &other, &revised]), wake);
        assert_eq!(draw_ratification(held, &[&ee, &revised, &released, &other]), wake);
        let operator = format!("{RELEASED_MARKER}\n{state}");
        assert_eq!(draw_ratification(held, &[&ee, &market, &operator, &other, &revised]), quiet);
    }

    #[cfg(unix)]
    #[test]
    fn ratification_dispatch_after_the_tick_writes_its_notice_or_rolls_back() {
        use crate::champion_hold::classify::{classify, PrClass};
        let suite = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../defaults/scripts/tests/test-champion-ratification-hold.sh"
        );
        let champion = Verdict::Step(Step::ChampionHoldReevaluate);
        let held = PrClass::ChampionHold(crate::champion_hold::HoldKind::Ratification);
        let market = format!("<!-- RATIFY-KEY: market verdict=escalate block=example-org/tool-repo#5 sha={HEAD} reviewer=market date=2026-12-04 -->");
        let market_stamp = stamp(&["prior hold", &market]);
        for (scenario, class, next) in [
            ("first-race", &held, champion),
            ("refresh-race", &held, champion),
            ("held-outage", &held, champion),
            ("first-outage", &PrClass::Clear, Verdict::Step(Step::ChampionMerge)),
        ] {
            let result = std::process::Command::new("bash")
                .args([
                    suite,
                    "--dispatch-fixture",
                    scenario,
                    &stamp(&[]),
                    &market_stamp,
                ])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{scenario}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            #[derive(serde::Deserialize)]
            struct State {
                labels: Vec<String>,
                comments: Vec<String>,
            }
            let state: State = serde_json::from_slice(&result.stdout).unwrap();
            let labels: Vec<_> = state.labels.iter().map(String::as_str).collect();
            let comments: Vec<_> = state.comments.iter().map(String::as_str).collect();
            assert_eq!(&classify(&labels, &comments), class, "{scenario}");
            assert_eq!(draw_ratification(&labels, &comments), next, "{scenario}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ee_rejecting_a_granted_handback_parks_the_next_draw() {
        use crate::champion_hold::doctor_grant::{consumed_body, handback_body, Grant};
        use crate::champion_hold::ratification::{decide, Action, Keys, Verdict as Ratification};
        use crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER;
        use crate::step_dispatch::doctor_grant::due;
        let original = "a".repeat(40);
        let grant = Grant {
            id: 1,
            at: 0,
            by: "maintainer".into(),
            head: original.clone(),
            scope: "repair".into(),
        };
        let issued = format!("<!-- loom:doctor-cycle-grant head={original} -->\nrepair");
        let receipt = handback_body(&consumed_body(&grant, false), 1, HEAD).unwrap();
        let records = review_records(&[&issued, &receipt]);
        let policy = crate::comment_trust::TrustPolicy::default();
        let rejection = decide(
            &Ratification::Hold(vec!["spec/spec.md".into()]),
            &[],
            HEAD,
            Keys {
                pass: false,
                request_changes: true,
            },
        );
        let action =
            rejection.after_grant(records.records(), &policy, HEAD, "example-org/tool-repo#5");
        assert_eq!(action, Action::Capped);
        assert_eq!(
            rejection.after_grant(records.records(), &policy, &original, "example-org/tool-repo#5"),
            Action::Doctor
        );

        for scenario in ["ee-before-hold", "ee-after-hold"] {
            let fixture = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../defaults/scripts/tests/test-champion-ratification-hold.sh"
            );
            let output = std::process::Command::new("bash")
                .args([
                    fixture,
                    "--dispatch-fixture",
                    scenario,
                    &stamp(&[]),
                    "",
                    action.as_str(),
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            #[derive(serde::Deserialize)]
            struct State {
                labels: Vec<String>,
                comments: Vec<String>,
            }
            let state: State = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(state.labels, ["loom:blocked", "loom:changes-requested"]);
            let labels: Vec<_> = state.labels.iter().map(String::as_str).collect();
            let mut comments = vec![issued.as_str(), receipt.as_str()];
            comments.extend(state.comments.iter().map(String::as_str));
            let row = row(5, &labels, "", true);
            assert!(needs_pull_markers(&row, None), "the gather will read the receipt");
            let close_due = |comments: &[&str]| {
                let trusted = review_records(comments);
                let m = PullMarkers::from_trusted(&trusted, "example-org/tool-repo", 5)
                    .with_cycle_grant(&trusted, &policy, "example-org/tool-repo#5");
                due(std::slice::from_ref(&row), &HashMap::from([(5, m)]), &map(HEAD), None)
            };
            assert!(close_due(&comments)[0].1.close);
            let parked = Verdict::Pass(PassReason::Blocked);
            assert_eq!(draw_ratification(&labels, &comments), parked);
            comments.push(DOCTOR_CYCLE_CAP_MARKER);
            assert!(close_due(&comments).is_empty());
            assert_eq!(draw_ratification(&labels, &comments), parked);
            let fresh =
                format!("<!-- loom:doctor-cycle-grant head={HEAD} -->\nrepair the EE finding");
            comments.push(&fresh);
            assert_eq!(draw_ratification(&labels, &comments), Verdict::Step(Step::Doctor));
        }
    }

    /// #17032: the handoff through the normal dispatch path, for an ee
    /// rejection that is on the PR when Champion first reads the head and
    /// for one that lands after the hold notice. Each scenario runs the
    /// shipped tick (the suite's fixture) and reads its forge writes back the
    /// way the next tick does. The third leg is the worker's version: a
    /// daemon older than the handoff answered `stands` here and re-parked
    /// gf180-rf-char#5 on four ticks, so the same states are run through a
    /// verb line without the key columns.
    #[cfg(unix)]
    #[test]
    fn an_ee_rejection_reaches_doctor_through_dispatch_before_or_after_the_hold() {
        use crate::champion_hold::ratification as rat;
        use crate::champion_hold::ratification::{
            author_set, decide, routing_gate, trusted_key_status, Action, Comment, DOCTOR_LINE,
            HOLD_MARKER, KEYS_LINE, RELEASED_MARKER,
        };
        use crate::step_dispatch::outcome_ledger::{
            effect_of, parse_champion_line, Effect, LedgerConfig,
        };
        use crate::step_role::StepRole;
        let suite = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../defaults/scripts/tests/test-champion-ratification-hold.sh"
        );
        #[derive(serde::Deserialize)]
        struct State {
            labels: Vec<String>,
            #[serde(default)]
            stale: bool,
            comments: Vec<String>,
        }
        let fixture = |scenario: &str| -> State {
            let out = std::process::Command::new("bash")
                .args([suite, "--dispatch-fixture", scenario, &stamp(&[]), ""])
                .output()
                .unwrap();
            assert!(out.status.success(), "{scenario}: {}", String::from_utf8_lossy(&out.stderr));
            serde_json::from_slice(&out.stdout).unwrap()
        };
        let ee_url = "https://github.com/example-org/tool-repo/pull/5#issuecomment-31";
        let verdict = rat::Verdict::Hold(vec!["spec/spec.md".into()]);
        let eligible = rat::Keys {
            pass: false,
            request_changes: true,
        };

        // The verb's eligibility result on a host with the handoff (#16715):
        // the ee key's effective marker rejects this head and no release
        // gate withholds it.
        let records = review_records(&[&format!(
            "<!-- RATIFY-KEY: ee verdict=request-changes block=example-org/tool-repo#5 sha={HEAD} reviewer=someone date=2026-12-04 -->"
        )]);
        let status =
            trusted_key_status("example-org/tool-repo", 5, HEAD, records.records()).unwrap();
        assert_eq!(
            status
                .ee
                .effective
                .as_ref()
                .and_then(|m| m.verdict.as_deref()),
            Some("request-changes")
        );
        assert_eq!(routing_gate(&status, &author_set("pr-author", "", &[], &[])), None);

        for (scenario, held) in [("ee-before-hold", false), ("ee-after-hold", true)] {
            let state = fixture(scenario);
            assert!(!state.stale, "{scenario}");
            // One handoff: one routing notice at this head, linking the ee review.
            let routings: Vec<&String> = state
                .comments
                .iter()
                .filter(|c| {
                    c.lines()
                        .any(|l| l == format!("{DOCTOR_LINE} head={HEAD} -->"))
                })
                .collect();
            assert_eq!(routings.len(), 1, "{scenario}");
            assert!(routings[0].starts_with(RELEASED_MARKER), "{scenario}");
            assert!(routings[0].contains(ee_url), "{scenario}");
            assert_eq!(
                state
                    .comments
                    .iter()
                    .filter(|c| c.contains(KEYS_LINE))
                    .count(),
                0,
                "{scenario}: a routing is not a keys release"
            );
            // `loom:pr` swapped for `loom:changes-requested`, the block cleared
            // (the ratification hold is the only one), and no hold notice
            // beyond the one a late rejection found standing.
            assert_eq!(state.labels, ["loom:changes-requested"], "{scenario}");
            assert_eq!(
                state
                    .comments
                    .iter()
                    .filter(|c| c.starts_with(HOLD_MARKER))
                    .count(),
                usize::from(held),
                "{scenario}"
            );
            // The dispatch reads it back: Doctor's now.
            let labels: Vec<&str> = state.labels.iter().map(String::as_str).collect();
            let comments: Vec<&str> = state.comments.iter().map(String::as_str).collect();
            assert_eq!(
                draw_ratification(&labels, &comments),
                Verdict::Step(Step::Doctor),
                "{scenario}"
            );
            // A repeat tick at this head is quiet, and a push that still
            // declares ratification re-arms: the keys named the old head, so
            // the new one waits for fresh reviews.
            let as_comments: Vec<Comment> = state
                .comments
                .iter()
                .map(|c| Comment::new("champion", c))
                .collect();
            assert_eq!(decide(&verdict, &as_comments, HEAD, eligible), Action::Routed);
            let moved = "fedcba9876543210fedcba9876543210fedcba98";
            assert_eq!(decide(&verdict, &as_comments, moved, rat::Keys::NONE), Action::Hold);
            assert_eq!(
                trusted_key_status("example-org/tool-repo", 5, moved, records.records())
                    .unwrap()
                    .ee
                    .effective,
                None
            );
        }

        // The worker's version is the other leg: a daemon older than the
        // handoff prints no key columns, so its line cannot say the ee key
        // rejected this head. The tick writes nothing and names the stop.
        for (scenario, labels) in [
            ("ee-before-hold-stale", vec!["loom:pr"]),
            ("ee-after-hold-stale", vec!["loom:blocked", "loom:pr"]),
        ] {
            let state = fixture(scenario);
            assert!(state.stale, "{scenario}");
            assert!(state.comments.iter().all(|c| !c.contains(DOCTOR_LINE)), "{scenario}");
            assert_eq!(state.labels, labels, "{scenario}: nothing moved");
            if scenario.contains("after") {
                // Dispatch still calls for Champion at this head: the next
                // capable host redraws it.
                let comments: Vec<&str> = state.comments.iter().map(String::as_str).collect();
                let labels: Vec<&str> = state.labels.iter().map(String::as_str).collect();
                assert_eq!(
                    draw_ratification(&labels, &comments),
                    Verdict::Step(Step::ChampionHoldReevaluate),
                    "{scenario}"
                );
            }
        }
        // What that step ends as is the difference: `skipped` is a cooldown
        // on its own host, `held` a rung on the forge ladder every host waits out.
        let outcome = |line: &str| {
            parse_champion_line(line, StepRole::ChampionMerge, 5)
                .unwrap()
                .0
        };
        let ledger = LedgerConfig::default();
        let skipped = outcome("CHAMPION-STEP mode=pr item=5 outcome=skipped reason=facts_unread");
        assert_ne!(
            effect_of(StepRole::ChampionMerge, &skipped, std::time::Duration::ZERO, &ledger),
            Effect::ForgeLadder
        );
        let held = outcome(&format!("CHAMPION-STEP mode=pr item=5 outcome=held head={HEAD}"));
        assert_eq!(
            effect_of(StepRole::ChampionMerge, &held, std::time::Duration::ZERO, &ledger),
            Effect::ForgeLadder
        );
    }

    #[test]
    fn an_unchanged_digest_keeps_the_hold() {
        assert_eq!(run_auth(Some("aa11"), Some("aa11")), 1);
    }

    #[test]
    fn a_changed_digest_is_drawn_once() {
        assert_eq!(run_auth(Some("aa11"), Some("bb22")), 0);
    }

    #[test]
    fn a_hold_with_no_recorded_digest_stays_held_at_its_head() {
        // A merge-risk hold never records `auth=` (#13008).
        assert_eq!(run_auth(None, Some("bb22")), 1);
    }

    /// #17695: the comments a hold leaves, read as a daemon on any host reads
    /// them, drawn or held against that daemon's own digest.
    #[test]
    fn a_hold_from_a_seat_is_redrawn_only_until_the_set_is_known_or_changes() {
        use crate::champion_hold::{digest_of, standing_auth::UNRESOLVED_MARKER};
        let set = |id: &str| serde_json::json!([{"id": id, "filePatterns": ["*"]}]);
        let host = digest_of(Some(&set("fleet")));
        // The seat digests the value its dispatcher serialized for it.
        let passed: serde_json::Value = serde_json::from_str(&set("fleet").to_string()).unwrap();
        let seat = digest_of(Some(&passed));
        let held = |comments: &[&str], current: &str| {
            let (_, auth) = crate::champion_hold::unreleased_hold(comments).unwrap();
            run_auth(auth.as_deref(), Some(current)) == 1
        };
        let recorded = |digest: &str| {
            format!(
                "<!-- champion:merge-risk-hold -->\n\
                 <!-- champion:hold-state head={HEAD} auth={digest} -->\nHolding"
            )
        };
        let from_seat = recorded(&seat);
        assert!(held(&[&from_seat], &host), "another host does not draw it again");
        let changed = digest_of(Some(&set("new")));
        assert!(!held(&[&from_seat], &changed), "a real change draws it");
        assert!(held(&[&from_seat, &recorded(&changed)], &changed), "once");

        // A run that did not know the set is not mistaken for a legacy hold.
        let unknown = format!(
            "<!-- champion:merge-risk-hold -->\n\
             <!-- champion:hold-state head={HEAD} -->\n{UNRESOLVED_MARKER}\nHolding"
        );
        assert!(!held(&[&unknown], &host));
        assert!(held(&[&unknown, &recorded(&host)], &host), "until a run records the digest");
    }

    /// Between those draws the ladder spaces the hold, and a policy change
    /// lifts the rung once (#17695, #16798).
    #[test]
    fn an_unresolved_hold_waits_on_the_ladder_until_the_policy_changes() {
        use crate::champion_hold::standing_auth::UNRESOLVED_DIGEST;
        use crate::step_dispatch::reeval_ladder;
        let observed = |current: &str| {
            let mut items = held_pr();
            let mut marker = markers(Some(HEAD));
            marker.hold_auth = Some(UNRESOLVED_DIGEST.into());
            hold_at_recorded_head(
                &mut items,
                &map(HEAD),
                &HashMap::from([(5, marker)]),
                Some(current),
                &HashSet::new(),
                |_| ReviewInputs::from_records(&[]),
            );
            items[0].hold_observation
        };
        let (_, rung) = reeval_ladder::advance(
            "",
            StepRole::ChampionMerge,
            Utc::now(),
            Some(HEAD),
            observed("aa11"),
        );
        assert!(rung.binds_for_draw(Some(HEAD), observed("aa11")), "same policy: spaced");
        assert!(!rung.binds_for_draw(Some(HEAD), observed("bb22")), "changed policy: drawn");
    }

    #[test]
    fn no_current_digest_keeps_the_head_only_rule() {
        assert_eq!(run_auth(Some("aa11"), None), 1);
        assert_eq!(run_auth(None, None), 1);
    }

    #[test]
    fn a_pr_at_its_held_head_is_not_drawn() {
        let (n, v) = run(&map(HEAD), &map(HEAD), &[]);
        assert_eq!((n, v), (1, Verdict::Pass(PassReason::HeldAtHead)));
        assert_eq!(PassReason::HeldAtHead.as_str(), "held_at_head");
    }

    #[test]
    fn an_abbreviated_recorded_sha_still_matches() {
        assert_eq!(run(&map(HEAD), &map(&HEAD[..7]), &[]).0, 1);
    }

    #[test]
    fn a_push_makes_it_drawable() {
        let (n, v) = run(&map("fedcba9876543210"), &map(HEAD), &[]);
        assert_eq!((n, v), (0, Verdict::Step(Step::ChampionHoldReevaluate)));
    }

    #[test]
    fn auto_merge_ok_makes_it_drawable() {
        assert_eq!(run(&map(HEAD), &map(HEAD), &[5]).0, 0);
    }

    /// #16722: a trusted comment or review newer than the hold's record is
    /// a release signal: at the same head, with the same labels, the step is
    /// drawn once for Champion to re-read it.
    #[test]
    fn a_newer_trusted_input_makes_it_drawable() {
        let (n, v) = run_newer(&map(HEAD), &map(HEAD), &[], &[5]);
        assert_eq!((n, v), (0, Verdict::Step(Step::ChampionHoldReevaluate)));
        // Another PR's input releases nothing.
        assert_eq!(run_newer(&map(HEAD), &map(HEAD), &[], &[6]).0, 1);
    }

    #[test]
    fn a_same_head_release_reaches_the_draw_before_the_forge_rung_is_due() {
        use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
        use crate::step_dispatch::reeval_ladder::{advance, parse, render, Reeval};

        let held_at = parse_time(Some(RECORD_TIME)).unwrap();
        let now = held_at + chrono::Duration::minutes(5);
        let role = StepRole::ChampionMerge;
        let (body, rung) = advance("", role, held_at, Some(HEAD), None);
        let notice = format!(
                "{}\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=operator head={HEAD} -->",
                crate::champion_hold::MERGE_RISK_HOLD_MARKER
            );
        let draw = |body: &str, replies: &[&str], override_on: bool, ledger: &OutcomeLedger| {
            let mut records = vec![serde_json::json!({
                "id": 1, "body": notice, "created_at": RECORD_TIME, "updated_at": RECORD_TIME,
                "author_association": "MEMBER",
            })];
            for (n, reply) in replies.iter().enumerate() {
                records.push(serde_json::json!({
                    "id": n + 2, "body": reply, "created_at": now, "updated_at": now,
                    "author_association": "MEMBER",
                }));
            }
            let trusted =
                TrustedComments::filtered(&crate::comment_trust::TrustPolicy::default(), records);
            let marker = PullMarkers::from_trusted(&trusted, "example/project", 5);
            let rows = [row(5, &["loom:pr", "loom:blocked"], body, true)];
            let heads = map(HEAD);
            let mut items = held_pr();
            let overrides = if override_on {
                HashSet::from([5])
            } else {
                HashSet::new()
            };
            hold_at_recorded_head(
                &mut items,
                &heads,
                &HashMap::from([(5, marker)]),
                None,
                &overrides,
                |_| ReviewInputs::from_records(&[]),
            );
            let inputs = draw_inputs(items, &rows, |_, _| None);
            let gathered = Gathered {
                reevals: ladder_state_for_draw(&rows, now, &heads, &inputs),
                inputs,
                heads,
                ..Default::default()
            };
            weigh_gathered(&gathered, ledger, now)
        };
        let mut local = OutcomeLedger::default();
        local.mirror_ladder(5, &rung, held_at);
        assert!(draw(&body, &[], false, &local).pool.is_empty());
        let release = ["clear the hold"];
        let first = draw(&body, &release, false, &local);
        assert_eq!(first.pool.len(), 1, "the local mirror and the PR body both lift");
        assert_eq!(first.pool[0].step, Step::ChampionHoldReevaluate);
        let seen = first.pool[0].item.hold_observation.unwrap();
        let (next_body, next_rung) = advance(&body, role, now, Some(HEAD), Some(seen));
        assert_eq!(parse(&next_body)[0].observation, Some(seen));
        // Another crew learns what this run covered from the body alone.
        let other = OutcomeLedger::default();
        assert!(draw(&next_body, &release, false, &other).pool.is_empty());
        let old_marker = render(&Reeval {
            rung: 4,
            next: now + chrono::Duration::hours(4),
            ..rung.clone()
        });
        let duplicate = format!("{next_body}\n{old_marker}");
        assert!(draw(&duplicate, &release, false, &other).pool.is_empty());
        let later = ["clear the hold", "There is a second finding."];
        assert_eq!(draw(&next_body, &later, false, &other).pool.len(), 1);
        // A persistent release label does not let Champion redraw itself
        // by publishing a fresh hold notice with a new id and timestamp.
        let override_run = draw(&body, &[], true, &other);
        let (override_body, _) =
            advance(&body, role, now, Some(HEAD), override_run.pool[0].item.hold_observation);
        assert!(draw(&override_body, &[&notice], true, &other)
            .pool
            .is_empty());
        // The local mirror also covers the observation before the listing refreshes.
        local.mirror_ladder(5, &next_rung, now);
        assert!(draw(&body, &release, false, &local).pool.is_empty());
        assert_eq!(draw(&body, &later, false, &local).pool.len(), 1);
        local.arm(5, role, now + chrono::Duration::minutes(10), CooldownCause::FastFail, now);
        assert!(draw(&next_body, &later, false, &local).pool.is_empty());
    }

    #[test]
    fn a_hold_needs_a_complete_review_read_before_it_can_be_skipped() {
        let policy = crate::comment_trust::TrustPolicy::default();
        let review = |submitted: &str, state: &str| {
            serde_json::json!([{"id": 1, "state": state,
            "user": {"login": "maintainer"}, "author_association": "MEMBER", "last_edited_at": null, "submitted_at": submitted}]).to_string()
        };
        let before = review("2026-12-03T09:00:00Z", "APPROVED");
        let dismissed = review("2026-12-03T09:00:00Z", "DISMISSED");
        let simultaneous = review(RECORD_TIME, "APPROVED");
        let malformed = review("unreadable", "APPROVED");
        let after = review("2026-12-03T10:00:01Z", "APPROVED");
        for (n, (output, at, held, unread)) in [
            (None, Some(RECORD_TIME), false, true),
            (Some(""), Some(RECORD_TIME), false, true),
            (Some("  \n"), Some(RECORD_TIME), false, true),
            (Some("[]"), Some(RECORD_TIME), true, false),
            (Some("[]"), None, false, true),
            (Some("[]"), Some("unknown date"), false, true),
            (Some(before.as_str()), Some(RECORD_TIME), true, false),
            (Some(dismissed.as_str()), Some(RECORD_TIME), false, false),
            (Some(simultaneous.as_str()), Some(RECORD_TIME), false, false),
            (Some(malformed.as_str()), Some(RECORD_TIME), false, true),
            (Some(after.as_str()), Some(RECORD_TIME), false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let slug = format!("example/hold-input-case-{n}");
            let repo = ForgeRepo::github(Path::new("."), &slug);
            let trust = policy.digest();
            let row = row(5, &["loom:pr", "loom:blocked"], "", true);
            let mut marker = markers(Some(HEAD));
            marker.hold_at = parse_time(at);
            let mut items = held_pr();
            let budget = std::cell::Cell::new(MAX_INPUT_READS);
            let result = hold_at_recorded_head(
                &mut items,
                &map(HEAD),
                &HashMap::from([(5, marker)]),
                None,
                &HashSet::new(),
                |_| {
                    reviews_for_row(&thread_reader(&repo, &policy, &trust), &row, &budget, |_| {
                        output.and_then(|s| final_review_page(s.as_bytes()))
                    })
                },
            );
            assert_eq!(items[0].verdict == Verdict::Pass(PassReason::HeldAtHead), held, "{n}");
            assert_eq!(result.time_only.contains(&5), unread, "{n}");
            if unread {
                let counts = fill_step_inputs(
                    &mut items,
                    std::slice::from_ref(&row),
                    &mut InputSource {
                        heads: &map(HEAD),
                        checks: StepChecks {
                            summaries: None,
                            ci_facts: None,
                            since: Instant::now(),
                            now: Utc::now(),
                        },
                        auth: "a1",
                        time_only_holds: &result.time_only,
                        base: &mut |_| panic!("unknown hold must not spend another read"),
                        listing: &mut |_| panic!("unknown hold must not spend another read"),
                        reviews: &mut |_| panic!("unknown hold must not spend another read"),
                    },
                );
                assert!(items[0].inputs.is_none());
                assert_eq!(
                    counts["champion_hold_reevaluate"].skipped(StepInputSkip::Incomplete),
                    1
                );
                let mut retried = false;
                let observed =
                    reviews_for_row(&thread_reader(&repo, &policy, &trust), &row, &budget, |_| {
                        retried = true;
                        final_review_page(b"[]")
                    });
                assert!(retried && observed.is_some(), "{n}: unknown was not cached");
            }
        }
    }

    #[test]
    fn the_first_hold_beyond_the_review_budget_is_drawn_and_retried() {
        let policy = crate::comment_trust::TrustPolicy::default();
        let count = u32::try_from(MAX_INPUT_READS).unwrap() + 1;
        let rows: Vec<_> = (1..=count)
            .map(|pr| row(pr, &["loom:pr", "loom:blocked"], "", true))
            .collect();
        let pulls = rows
            .iter()
            .map(|r| {
                pull_from_row(
                    r,
                    PullMarkers {
                        champion_hold: true,
                        ..markers(Some(HEAD))
                    },
                )
            })
            .collect();
        let inputs = build_inputs(
            &rows,
            pulls,
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let heads = rows.iter().map(|r| (r.number, HEAD.to_string())).collect();
        let records = rows
            .iter()
            .map(|r| (r.number, markers(Some(HEAD))))
            .collect();
        let mut reads = 0;
        let repo = ForgeRepo::github(Path::new("."), "example/seven-held");
        let trust = policy.digest();
        let mut tick = || {
            let budget = std::cell::Cell::new(MAX_INPUT_READS);
            let reader = thread_reader(&repo, &policy, &trust);
            let mut items = step_item::classify(&inputs);
            let result =
                hold_at_recorded_head(&mut items, &heads, &records, None, &HashSet::new(), |pr| {
                    reviews_for_row(&reader, &rows[(pr - 1) as usize], &budget, |_| {
                        reads += 1;
                        final_review_page(b"[]")
                    })
                });
            (result, items)
        };
        let (first, items) = tick();
        assert_eq!(first.held, MAX_INPUT_READS);
        assert_eq!(first.time_only, HashSet::from([count]));
        assert!(items
            .iter()
            .any(|i| i.pr == Some(count) && i.step() == Some(Step::ChampionHoldReevaluate)));
        let (second, _) = tick();
        assert_eq!(second.held, count as usize);
        assert!(second.time_only.is_empty());
        assert_eq!(reads, count);
    }

    #[test]
    fn a_failed_review_continuation_leaves_room_for_another_held_prs_release() {
        use crate::comment_trust::records::reviews::{Cursor, ReviewPage};
        use crate::fleet_dispatch::table::{ClaimDecision, Mono, Policy, Table, CHAMPION_HELD};
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;
        use crate::step_dispatch::tick::step_inputs;

        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let repo = ForgeRepo::github(Path::new("."), "example/failed-review-continuation");
        let held = parse_time(Some(RECORD_TIME)).unwrap();
        let (body, rung) = advance("", StepRole::ChampionMerge, held, Some(HEAD), None);
        let marker = PullMarkers {
            champion_hold: true,
            ..markers(Some(HEAD))
        };
        let rows = [5, 6].map(|pr| row(pr, &["loom:pr", "loom:blocked"], &body, true));
        let heads: HashMap<_, _> = rows.iter().map(|r| (r.number, HEAD.into())).collect();
        let records = HashMap::from([(5, marker.clone()), (6, marker.clone())]);
        let inputs = build_inputs(
            &rows,
            rows.iter()
                .map(|r| pull_from_row(r, marker.clone()))
                .collect(),
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let outcome = OutcomeLedger::default();
        for minute in 1..=5 {
            let now = held + chrono::Duration::minutes(minute);
            assert!(now < rung.next);
            let reader = thread_reader(&repo, &policy, &trust);
            let budget = Cell::new(MAX_INPUT_READS);
            let mut items = step_item::classify(&inputs);
            let mut calls = Vec::new();
            let holds = hold_at_recorded_head(
                reviews::held_in_read_order(&repo, &mut items),
                &heads,
                &records,
                None,
                &HashSet::new(),
                |pr| {
                    let mut row = rows.iter().find(|r| r.number == pr).unwrap().clone();
                    if minute == 5 && pr == 5 {
                        row.updated_at = Some(now.to_rfc3339());
                    }
                    reviews_for_row(&reader, &row, &budget, |cursor| {
                        let page = match cursor {
                            Some(Cursor::GitHub(cursor)) => cursor.parse::<usize>().unwrap(),
                            None => 1,
                            _ => unreachable!(),
                        };
                        calls.push((pr, page));
                        if pr == 5 && page == MAX_INPUT_READS {
                            return None;
                        }
                        let submitted = if pr == 5 {
                            held - chrono::Duration::minutes(1)
                        } else {
                            now
                        };
                        Some(ReviewPage {
                            records: vec![serde_json::json!({
                                "id": page as u64, "state": "CHANGES_REQUESTED", "body": "Review finding",
                                "submitted_at": submitted.to_rfc3339(), "last_edited_at": null,
                                "user": {"login": "reviewer"}, "author_association": "MEMBER",
                            })],
                            next: (pr == 5).then(|| Cursor::GitHub((page + 1).to_string())),
                            total: None,
                            hidden: false,
                        })
                    })
                },
            );
            assert!(holds.time_only.contains(&5), "a prefix remains unavailable");
            // No CI rows: a drawn release carries its evidence, not a full
            // fingerprint, and spends no further read.
            fill_step_inputs(
                &mut items,
                &rows,
                &mut InputSource {
                    heads: &heads,
                    checks: StepChecks {
                        summaries: None,
                        ci_facts: None,
                        since: Instant::now(),
                        now,
                    },
                    base: &mut |_| unreachable!(),
                    auth: "",
                    time_only_holds: &holds.time_only,
                    listing: &mut |_| unreachable!(),
                    reviews: &mut |_| unreachable!(),
                },
            );
            let inputs = draw_inputs(items, &rows, |_, _| None);
            let gathered = Gathered {
                reevals: ladder_state_for_draw(&rows, now, &heads, &inputs),
                heads: heads.clone(),
                inputs,
                ..Default::default()
            };
            let candidates = weigh_gathered(&gathered, &outcome, now).pool;
            match minute {
                1 => {
                    assert_eq!(
                        calls,
                        (1..=MAX_INPUT_READS)
                            .map(|page| (5, page))
                            .collect::<Vec<_>>()
                    );
                    assert!(candidates.is_empty());
                }
                2 => {
                    assert_eq!(calls, [(6, 1), (5, 1)]);
                    assert_eq!(candidates.len(), 1);
                    assert_eq!(candidates[0].item.pr, Some(6));
                    assert!(candidates[0]
                        .item
                        .hold_observation
                        .unwrap()
                        .reviews
                        .is_some());

                    // The captain holds the cooldown of the run that placed
                    // the hold on #6. The drawn claim lifts it; a claim
                    // without the review does not.
                    let role = StepRole::ChampionMerge.as_str();
                    let released = step_inputs(candidates[0].step, &candidates[0].item).unwrap();
                    // Offset past the captain's startup grace.
                    let at = |minute: u64| Mono(std::time::Duration::from_secs(120 + minute * 60));
                    let mut captain = Table::new(
                        "epoch",
                        Policy::default(),
                        Mono(std::time::Duration::ZERO),
                        Default::default(),
                    );
                    let mut ask = |minute, inputs| {
                        captain
                            .claim_with_inputs(at(minute), "crew", "example/repo", 6, role, inputs)
                            .0
                    };
                    let ClaimDecision::Granted { assignment_id, .. } = ask(0, None) else {
                        panic!("the merge that places the hold");
                    };
                    assert!(
                        captain
                            .release_with_inputs(at(0), "crew", &assignment_id, CHAMPION_HELD, None)
                            .known
                    );
                    let mut ask = |minute, inputs| {
                        captain
                            .claim_with_inputs(at(minute), "crew", "example/repo", 6, role, inputs)
                            .0
                    };
                    assert!(matches!(ask(2, None), ClaimDecision::Refused { .. }));
                    assert!(matches!(ask(2, Some(&released)), ClaimDecision::Granted { .. }));
                }
                5 => assert_eq!(calls, [(5, 1)], "new row revision restarts the paced walk"),
                _ => assert_eq!(calls, [(5, (minute - 1) as usize)]),
            }
        }
    }

    /// The captain holds the cooldown of the run that placed the hold on
    /// `pr`. The drawn candidate's claim lifts it inside that cooldown; a
    /// claim without the evidence does not.
    fn assert_the_captain_lifts_the_hold(pr: u64, step: Step, item: &Item) {
        use crate::fleet_dispatch::table::{ClaimDecision, Mono, Policy, Table, CHAMPION_HELD};
        let role = StepRole::ChampionMerge.as_str();
        let released = crate::step_dispatch::tick::step_inputs(step, item)
            .expect("the drawn hold carries its release evidence");
        // Offset past the captain's startup grace.
        let at = |minute: u64| Mono(std::time::Duration::from_secs(120 + minute * 60));
        let mut captain = Table::new(
            "epoch",
            Policy::default(),
            Mono(std::time::Duration::ZERO),
            Default::default(),
        );
        let ask = |captain: &mut Table, minute, inputs| {
            captain
                .claim_with_inputs(at(minute), "crew", "example/repo", pr, role, inputs)
                .0
        };
        let ClaimDecision::Granted { assignment_id, .. } = ask(&mut captain, 0, None) else {
            panic!("the merge that places the hold");
        };
        assert!(
            captain
                .release_with_inputs(at(0), "crew", &assignment_id, CHAMPION_HELD, None)
                .known
        );
        assert!(matches!(ask(&mut captain, 2, None), ClaimDecision::Refused { .. }));
        let ClaimDecision::Granted { assignment_id, .. } = ask(&mut captain, 2, Some(&released))
        else {
            panic!("the observed release lifts the hold");
        };
        let evaluated = crate::fleet_dispatch::worker::release_inputs(
            Some(&released),
            "noop",
            Some("held"),
            None,
        );
        assert!(
            captain
                .release_with_inputs(at(2), "crew", &assignment_id, CHAMPION_HELD, evaluated)
                .known
        );
        assert!(matches!(ask(&mut captain, 3, Some(&released)), ClaimDecision::Refused { .. }));
    }

    fn thread_comment(id: u32, body: &str, created: &str, updated: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "body": body, "created_at": created, "updated_at": updated,
            "user": {"login": "maintainer"}, "author_association": "MEMBER",
        })
    }

    fn operator_hold_notice() -> String {
        use crate::champion_hold::MERGE_RISK_HOLD_MARKER;
        format!(
            "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n\
             <!-- champion:protected-merge state=operator head={HEAD} -->"
        )
    }

    /// One worker tick over a held PR's thread: the markers `pull_markers`
    /// derives from `page` (`None`: the read fails), how the PR then
    /// classifies and passes the held-at-head check, and the reads spent.
    fn hold_tick(
        repo: &ForgeRepo,
        row: &RestIssue,
        page: Option<(Vec<serde_json::Value>, Option<usize>)>,
    ) -> (Option<PullMarkers>, Verdict, usize) {
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let reader = thread_reader(repo, &policy, &trust);
        let rows = std::slice::from_ref(row);
        let reads = Cell::new(0);
        let (mut markers, _) =
            pull_markers(repo, rows, &HashMap::new(), 0, &trust, &policy, |row, budget| {
                let comments = reader
                    .comment_pages(row, budget, |_| {
                        reads.set(reads.get() + 1);
                        let (records, total) = page.clone()?;
                        Some(crate::comment_trust::records::pages::RecordPage {
                            records,
                            next: None,
                            total,
                            hidden: false,
                        })
                    })
                    .ok()?;
                Some(TrustedComments::filtered(&policy, comments))
            });
        let marker = markers.remove(&row.number);
        let mut items = step_item::classify(&build_inputs(
            rows,
            vec![pull_from_row(row, marker.clone().unwrap_or_default())],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        ));
        hold_at_recorded_head(
            &mut items,
            &HashMap::from([(row.number, HEAD.to_string())]),
            &marker
                .clone()
                .map(|m| HashMap::from([(row.number, m)]))
                .unwrap_or_default(),
            None,
            &HashSet::new(),
            |_| ReviewInputs::from_records(&[]),
        );
        (marker, items[0].verdict, reads.get())
    }

    /// #16722: Gitea counts a formal review in the issue row's `comments`,
    /// and its comments endpoint never returns one. The endpoint's own total
    /// proves the thread whole, so the hold marker is read and the PR stays
    /// a held PR instead of an unexplained blocked one.
    #[test]
    fn a_formal_review_in_the_row_count_keeps_the_hold_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = ForgeRepo::gitea(tmp.path(), "example/review-in-count");
        let thread = vec![
            thread_comment(
                1,
                "Finding: the retry never backs off.",
                "2026-12-03T09:00:00Z",
                "2026-12-03T09:00:00Z",
            ),
            thread_comment(2, &operator_hold_notice(), RECORD_TIME, RECORD_TIME),
        ];
        // Two conversation comments and one formal review.
        let mut held = row(5, &["loom:pr", "loom:blocked"], "", true);
        held.comments = Some(3);
        let (marker, verdict, reads) = hold_tick(&repo, &held, Some((thread.clone(), Some(2))));
        let marker = marker.expect("the complete thread is read");
        assert!(marker.champion_hold);
        assert_eq!(marker.hold_head.as_deref(), Some(HEAD));
        assert_eq!(verdict, Verdict::Pass(PassReason::HeldAtHead));
        assert_eq!(reads, 1);

        // A total the thread does not meet is still an incomplete read.
        let mut short = held.clone();
        short.number = 6;
        let (marker, verdict, _) = hold_tick(&repo, &short, Some((thread.clone(), Some(3))));
        assert!(marker.is_none());
        assert_eq!(verdict, Verdict::Pass(PassReason::Blocked));

        // With no native total, the row's count is the only check there is.
        let mut uncounted = held.clone();
        uncounted.number = 7;
        assert!(hold_tick(&repo, &uncounted, Some((thread.clone(), None)))
            .0
            .is_none());
        uncounted.comments = Some(2);
        assert!(hold_tick(&repo, &uncounted, Some((thread, None)))
            .0
            .is_some());
    }

    /// #16722: on a forge whose row revision does not move when a comment is
    /// edited, a warm worker serves the thread from memory. The thread and
    /// the markers derived from it are re-read once per refresh period, so
    /// an earlier comment edited into a release is seen within that bound,
    /// as a cold worker sees it at once.
    #[test]
    fn an_edit_the_row_revision_does_not_cover_is_seen_after_the_refresh_period() {
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        let tmp = tempfile::tempdir().unwrap();
        let thread = |finding: &str, edited: &str| {
            vec![
                thread_comment(1, finding, "2026-12-03T09:00:00Z", edited),
                thread_comment(2, &operator_hold_notice(), RECORD_TIME, RECORD_TIME),
            ]
        };
        let before = thread("Finding: the retry never backs off.", "2026-12-03T09:00:00Z");
        let after = thread("clear the hold", "2026-12-03T10:30:00Z");
        // The edit moves neither the row's update time nor its count.
        let mut held = row(5, &["loom:pr", "loom:blocked"], "", true);
        held.comments = Some(2);
        let held_at_head = Verdict::Pass(PassReason::HeldAtHead);
        let drawn = Verdict::Step(Step::ChampionHoldReevaluate);
        let page = |records: &Vec<serde_json::Value>| Some((records.clone(), Some(2)));

        let warm = ForgeRepo::gitea(tmp.path(), "example/warm-worker");
        let (_, verdict, reads) = hold_tick(&warm, &held, page(&before));
        assert_eq!((verdict, reads), (held_at_head, 1));
        // Inside the refresh period the edit costs no read and is not seen.
        let (_, verdict, reads) = hold_tick(&warm, &held, page(&after));
        assert_eq!((verdict, reads), (held_at_head, 0));
        // A failed refresh identifies the standing hold, but only its timer
        // can decide when to retry. An empty review listing cannot settle it.
        super::super::TEST_THREAD_TTL.with(|ttl| ttl.set(Some(Duration::ZERO)));
        let (marker, verdict, reads) = hold_tick(&warm, &held, None);
        let stale = marker.unwrap();
        assert!(stale.champion_hold);
        assert_eq!((verdict, reads), (drawn, 1));
        let recorded = stale.hold_at.unwrap();
        let (body, rung) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
        for (now, count) in [(recorded, 0), (rung.next + chrono::Duration::minutes(1), 1)] {
            let gathered =
                gather_hold_without_ci(&stale, &body, now, ReviewInputs::from_records(&[]));
            let pool = weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool;
            assert_eq!(pool.len(), count);
            assert!(pool
                .iter()
                .all(|c| c.item.inputs.is_none() && c.item.hold_observation.is_none()));
        }
        // The refresh that succeeds reads once and sees the release.
        let (marker, verdict, reads) = hold_tick(&warm, &held, page(&after));
        assert_eq!((verdict, reads), (drawn, 1));
        super::super::TEST_THREAD_TTL.with(|ttl| ttl.set(None));
        // The refreshed thread is warm again.
        let (_, verdict, reads) = hold_tick(&warm, &held, page(&after));
        assert_eq!((verdict, reads), (drawn, 0));

        // A cold worker reading the same PR agrees.
        let cold = ForgeRepo::gitea(tmp.path(), "example/cold-worker");
        let (cold_marker, verdict, reads) = hold_tick(&cold, &held, page(&after));
        assert_eq!((verdict, reads), (drawn, 1));
        assert_eq!(cold_marker, marker);

        // The released hold is a candidate in the draw and the captain
        // grants it inside the hold's cooldown.
        let marker = marker.unwrap();
        let recorded = marker.hold_at.unwrap();
        let (body, rung) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
        let now = recorded + chrono::Duration::minutes(31);
        assert!(now < rung.next);
        let gathered = gather_hold_without_ci(&marker, &body, now, ReviewInputs::from_records(&[]));
        let pool = weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool;
        assert_eq!(pool.len(), 1);
        assert_the_captain_lifts_the_hold(5, pool[0].step, &pool[0].item);

        // Where the row revision covers a comment edit, the thread stays
        // warm past the refresh period: no read is spent re-reading it.
        let covered = ForgeRepo::github(tmp.path(), "example/covered-revision");
        assert_eq!(hold_tick(&covered, &held, page(&before)).2, 1);
        super::super::TEST_THREAD_TTL.with(|ttl| ttl.set(Some(Duration::ZERO)));
        let (_, verdict, reads) = hold_tick(&covered, &held, page(&after));
        super::super::TEST_THREAD_TTL.with(|ttl| ttl.set(None));
        assert_eq!((verdict, reads), (held_at_head, 0));
    }

    #[test]
    fn a_same_second_edit_changes_the_hold_evidence_once() {
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        let recorded = parse_time(Some(RECORD_TIME)).unwrap();
        let now = recorded + chrono::Duration::minutes(2);
        let (body, _) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
        let policy = crate::comment_trust::TrustPolicy::default();
        let draw = |body: &str, comment: &str| {
            let comments = TrustedComments::filtered(
                &policy,
                vec![
                    thread_comment(1, comment, RECORD_TIME, RECORD_TIME),
                    thread_comment(2, &operator_hold_notice(), RECORD_TIME, RECORD_TIME),
                ],
            );
            let marker = PullMarkers::from_trusted(&comments, "example/repo", 5);
            let gathered =
                gather_hold_without_ci(&marker, body, now, ReviewInputs::from_records(&[]));
            weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool
        };
        // Creation order is known, edit order within this second is not.
        let first = draw(&body, "Please keep the hold.");
        assert_eq!(first.len(), 1);
        let keep = |body, seen| advance(body, StepRole::ChampionMerge, now, Some(HEAD), seen).0;
        let body = keep(&body, first[0].item.hold_observation);
        assert!(draw(&body, "Please keep the hold.").is_empty());
        let released = draw(&body, "clear the hold");
        assert_eq!(released.len(), 1, "only the earlier comment body changed");
        assert_the_captain_lifts_the_hold(5, released[0].step, &released[0].item);
        let body = keep(&body, released[0].item.hold_observation);
        assert!(draw(&body, "clear the hold").is_empty());
    }

    /// #16722: Gitea reports a draft's creation time as `submitted_at` and
    /// its submission only in `updated_at`. A change request drafted before
    /// the hold and submitted after it is newer than the hold.
    #[test]
    fn a_draft_review_submitted_after_the_hold_is_drawn() {
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        let recorded = parse_time(Some("2026-12-03T10:51:14Z")).unwrap();
        let marker = PullMarkers {
            champion_hold: true,
            hold_at: Some(recorded),
            ..markers(Some(HEAD))
        };
        let (body, rung) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
        let now = recorded + chrono::Duration::minutes(5);
        assert!(now < rung.next);
        let draw = |updated: &str| {
            let reviews = ReviewInputs::from_records(&[serde_json::json!({
                "id": 17, "state": "REQUEST_CHANGES", "body": "The lock is taken twice.",
                "submitted_at": "2026-12-03T10:51:13Z", "updated_at": updated,
                "user": {"login": "maintainer"},
            })]);
            assert!(reviews.is_some());
            let gathered = gather_hold_without_ci(&marker, &body, now, reviews);
            weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool
        };
        // Submitted with its creation: nothing is newer than the hold, and
        // the retry stays on its rung.
        assert!(draw("2026-12-03T10:51:13Z").is_empty());
        let pool = draw("2026-12-03T10:51:17Z");
        assert_eq!(pool.len(), 1);
        assert!(pool[0].item.hold_observation.unwrap().reviews.is_some());
        assert_the_captain_lifts_the_hold(5, pool[0].step, &pool[0].item);
        // An unreadable update time leaves the listing unavailable.
        assert!(ReviewInputs::from_records(&[serde_json::json!({
            "id": 17, "state": "REQUEST_CHANGES", "body": "",
            "submitted_at": "2026-12-03T10:51:13Z", "updated_at": "invalid",
        })])
        .is_none());
    }

    /// #16722: Gitea's review total counts another reviewer's unsubmitted
    /// draft, which this caller is not shown. The visible change request is
    /// read by walking to where the total is covered, and it releases the
    /// hold. The walk stays inside the tick's read budget.
    #[test]
    fn a_hidden_draft_in_the_review_total_does_not_hide_a_visible_change_request() {
        use crate::comment_trust::records::reviews::{Cursor, ReviewPage};
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        let tmp = tempfile::tempdir().unwrap();
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let recorded = parse_time(Some(RECORD_TIME)).unwrap();
        let now = recorded + chrono::Duration::minutes(5);
        let visible = |id: u64| {
            serde_json::json!({
                "id": id, "state": "REQUEST_CHANGES", "body": "The lock is taken twice.",
                "submitted_at": now.to_rfc3339(), "updated_at": now.to_rfc3339(),
                "user": {"login": "maintainer"}, "author_association": "MEMBER",
            })
        };
        // Each case: the pages the forge returns (by visible ids), its
        // total, and how many requests a complete walk takes.
        let cases: [(&str, Vec<Vec<u64>>, usize, usize); 4] = [
            ("the draft follows the visible review", vec![vec![17], vec![]], 2, 2),
            ("a first page of drafts only", vec![vec![], vec![17, 18]], 3, 2),
            ("nothing hidden", vec![vec![17, 18]], 2, 1),
            ("no reviews", vec![vec![]], 0, 1),
        ];
        for (n, (case, pages, total, requests)) in cases.into_iter().enumerate() {
            let repo = ForgeRepo::gitea(tmp.path(), &format!("example/hidden-draft-{n}"));
            let reader = thread_reader(&repo, &policy, &trust);
            let held = row(5, &["loom:pr", "loom:blocked"], "", true);
            let budget = Cell::new(MAX_INPUT_READS);
            let mut asked = Vec::new();
            let observed = reviews_for_row(&reader, &held, &budget, |cursor| {
                let page = match cursor {
                    None => 1,
                    Some(Cursor::Gitea(page)) => *page as usize,
                    _ => unreachable!(),
                };
                asked.push(page);
                Some(ReviewPage {
                    records: pages
                        .get(page - 1)
                        .map(|ids| ids.iter().copied().map(visible).collect())
                        .unwrap_or_default(),
                    next: Some(Cursor::Gitea(page as u32 + 1)),
                    total: Some(total),
                    hidden: true,
                })
            });
            assert_eq!(asked, (1..=requests).collect::<Vec<_>>(), "{case}");
            assert_eq!(budget.get(), MAX_INPUT_READS - requests, "{case}");
            let seen: Vec<_> = pages.iter().flatten().copied().map(visible).collect();
            let observed = observed.unwrap_or_else(|| panic!("{case}: the listing is complete"));
            assert_eq!(
                observed.fingerprint,
                ReviewInputs::from_records(&seen).unwrap().fingerprint,
                "{case}"
            );
            if n > 0 {
                continue;
            }
            let marker = PullMarkers {
                champion_hold: true,
                ..markers(Some(HEAD))
            };
            let (body, rung) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
            assert!(now < rung.next);
            let gathered = gather_hold_without_ci(&marker, &body, now, Some(observed));
            let pool = weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool;
            assert_eq!(pool.len(), 1, "{case}");
            assert_the_captain_lifts_the_hold(5, pool[0].step, &pool[0].item);
        }

        // More records than the total advertises is not a listing.
        let repo = ForgeRepo::gitea(tmp.path(), "example/hidden-draft-overrun");
        let reader = thread_reader(&repo, &policy, &trust);
        let held = row(5, &["loom:pr", "loom:blocked"], "", true);
        let overrun = reviews_for_row(&reader, &held, &Cell::new(MAX_INPUT_READS), |_| {
            Some(ReviewPage {
                records: vec![visible(17), visible(18)],
                next: Some(Cursor::Gitea(2)),
                total: Some(1),
                hidden: true,
            })
        });
        assert!(overrun.is_none());
    }

    #[test]
    fn a_gitea_review_assignment_counts_towards_the_total_until_the_reviewer_acts() {
        use crate::comment_trust::records::reviews::{Cursor, ReviewPage};
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let recorded = parse_time(Some(RECORD_TIME)).unwrap();
        let now = recorded + chrono::Duration::minutes(2);
        let (body, _) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
        let held = row(5, &["loom:pr", "loom:blocked"], &body, true);
        let marker = PullMarkers {
            champion_hold: true,
            ..markers(Some(HEAD))
        };
        let tmp = tempfile::tempdir().unwrap();
        let repo = ForgeRepo::gitea(tmp.path(), "example/assigned-review");
        let assigned = serde_json::json!({
            "id": 17, "state": "REQUEST_REVIEW", "body": "", "submitted_at": now,
            "updated_at": now, "user": {"login": "reviewer"}, "author_association": "MEMBER"
        });
        let mut submitted = assigned.clone();
        submitted["state"] = "REQUEST_CHANGES".into();
        submitted["body"] = "Please fix the failing check.".into();
        let empty = ReviewInputs::from_records(&[]).unwrap();
        for (record, candidates, revision) in [(assigned, 0, recorded), (submitted, 1, now)] {
            let mut held = held.clone();
            held.updated_at = Some(revision.to_rfc3339());
            let reader = thread_reader(&repo, &policy, &trust);
            let budget = Cell::new(1);
            let reviews = reviews_for_row(&reader, &held, &budget, |cursor| {
                assert!(cursor.is_none());
                Some(ReviewPage {
                    records: vec![record.clone()],
                    next: Some(Cursor::Gitea(2)),
                    total: Some(1),
                    hidden: true,
                })
            })
            .expect("the one raw record completes this listing");
            assert_eq!(budget.get(), 0);
            assert_eq!(reviews.fingerprint == empty.fingerprint, candidates == 0);
            let gathered = gather_hold_without_ci(&marker, &body, now, Some(reviews));
            let pool = weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool;
            assert_eq!(pool.len(), candidates);
            if let Some(candidate) = pool.first() {
                assert_the_captain_lifts_the_hold(5, candidate.step, &candidate.item);
            }
        }
    }

    /// The caller's own unsubmitted draft has no submission time and is not
    /// an input. It must not make the submitted reviews beside it unreadable.
    #[test]
    fn the_callers_own_pending_draft_is_not_a_review_input() {
        let tmp = tempfile::tempdir().unwrap();
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let repo = ForgeRepo::github(tmp.path(), "example/own-pending-draft");
        let reader = thread_reader(&repo, &policy, &trust);
        let submitted = serde_json::json!({
            "id": 17, "state": "CHANGES_REQUESTED", "body": "The lock is taken twice.",
            "submitted_at": "2026-12-03T10:05:00Z", "last_edited_at": null,
            "author": {"login": "reviewer", "__typename": "User"}, "authorAssociation": "MEMBER",
        });
        let pending = serde_json::json!({
            "id": 18, "state": "PENDING", "body": "Not sent yet.",
            "submitted_at": null, "last_edited_at": null,
            "author": {"login": "reviewer", "__typename": "User"}, "authorAssociation": "MEMBER",
        });
        let page = serde_json::to_vec(&[submitted.clone(), pending]).unwrap();
        let observed = reviews_for_row(
            &reader,
            &row(5, &["loom:pr", "loom:blocked"], "", true),
            &Cell::new(1),
            |_| final_review_page(&page),
        )
        .expect("the submitted review is readable beside the draft");
        assert_eq!(
            observed.fingerprint,
            ReviewInputs::from_records(&[submitted])
                .unwrap()
                .fingerprint
        );
    }

    /// A six-page listing completes in the first tick. A seven-page listing
    /// is interrupted. In either case a waiting held PR gets the next turn,
    /// even if the first PR's revision changes on every tick.
    #[test]
    fn a_row_that_keeps_changing_leaves_room_for_another_held_prs_release() {
        changing_row_shares_review_reads(MAX_INPUT_READS);
        changing_row_shares_review_reads(MAX_INPUT_READS + 1);
    }

    fn changing_row_shares_review_reads(pages: usize) {
        use crate::comment_trust::records::reviews::{Cursor, ReviewPage};
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        const CHANGING: i64 = 4;
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let repo =
            ForgeRepo::github(Path::new("."), &format!("example/changing-review-row-{pages}"));
        let held = parse_time(Some(RECORD_TIME)).unwrap();
        let (body, rung) = advance("", StepRole::ChampionMerge, held, Some(HEAD), None);
        let marker = PullMarkers {
            champion_hold: true,
            ..markers(Some(HEAD))
        };
        let rows = [5, 6].map(|pr| row(pr, &["loom:pr", "loom:blocked"], &body, true));
        let heads: HashMap<_, _> = rows.iter().map(|r| (r.number, HEAD.into())).collect();
        let records = HashMap::from([(5, marker.clone()), (6, marker.clone())]);
        let inputs = build_inputs(
            &rows,
            rows.iter()
                .map(|r| pull_from_row(r, marker.clone()))
                .collect(),
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        let outcome = OutcomeLedger::default();
        let last = CHANGING + 1;
        // PR 6 already has an older cached listing. A budgetless lookup
        // of its new revision must leave its place in the queue intact.
        let mut previous = rows[1].clone();
        previous.updated_at.clone_from(&previous.created_at);
        assert!(reviews_for_row(
            &thread_reader(&repo, &policy, &trust),
            &previous,
            &Cell::new(1),
            |_| final_review_page(b"[]")
        )
        .is_some());
        for minute in 1..=last {
            let now = held + chrono::Duration::minutes(minute);
            assert!(now < rung.next);
            let reader = thread_reader(&repo, &policy, &trust);
            let budget = Cell::new(MAX_INPUT_READS);
            let mut items = step_item::classify(&inputs);
            let mut calls = Vec::new();
            let holds = hold_at_recorded_head(
                reviews::held_in_read_order(&repo, &mut items),
                &heads,
                &records,
                None,
                &HashSet::new(),
                |pr| {
                    let mut row = rows.iter().find(|r| r.number == pr).unwrap().clone();
                    if pr == 5 {
                        // The row changes every tick, then holds still.
                        let revision = held + chrono::Duration::minutes(minute.min(CHANGING));
                        row.updated_at = Some(revision.to_rfc3339());
                    }
                    reviews_for_row(&reader, &row, &budget, |cursor| {
                        let page = match cursor {
                            Some(Cursor::GitHub(cursor)) => cursor.parse::<usize>().unwrap(),
                            None => 1,
                            _ => unreachable!(),
                        };
                        calls.push((pr, page));
                        let submitted = if pr == 5 {
                            held - chrono::Duration::minutes(1)
                        } else {
                            held + chrono::Duration::minutes(1)
                        };
                        Some(ReviewPage {
                            records: vec![serde_json::json!({
                                "id": page as u64, "state": "CHANGES_REQUESTED", "body": "Review finding",
                                "submitted_at": submitted.to_rfc3339(), "last_edited_at": null,
                                "user": {"login": "reviewer"}, "author_association": "MEMBER",
                            })],
                            next: (pr == 5 && page < pages)
                                .then(|| Cursor::GitHub((page + 1).to_string())),
                            total: None,
                            hidden: false,
                        })
                    })
                },
            );
            assert!(calls.len() <= MAX_INPUT_READS, "minute {minute}: {calls:?}");
            fill_step_inputs(
                &mut items,
                &rows,
                &mut InputSource {
                    heads: &heads,
                    checks: StepChecks {
                        summaries: None,
                        ci_facts: None,
                        since: Instant::now(),
                        now,
                    },
                    base: &mut |_| unreachable!(),
                    auth: "",
                    time_only_holds: &holds.time_only,
                    listing: &mut |_| unreachable!(),
                    reviews: &mut |_| unreachable!(),
                },
            );
            let inputs = draw_inputs(items, &rows, |_, _| None);
            let gathered = Gathered {
                reevals: ladder_state_for_draw(&rows, now, &heads, &inputs),
                heads: heads.clone(),
                inputs,
                ..Default::default()
            };
            let candidates = weigh_gathered(&gathered, &outcome, now).pool;
            let waiting: Vec<_> = candidates.iter().map(|c| c.item.pr).collect();
            if minute == 1 {
                // The first walk takes the whole tick, as any long listing may.
                let whole_tick: Vec<_> = (1..=MAX_INPUT_READS).map(|page| (5, page)).collect();
                assert_eq!(calls, whole_tick);
                assert!(waiting.is_empty());
                continue;
            }
            // From the second tick on, the waiting release is visible.
            assert_eq!(waiting, [Some(6)], "minute {minute}");
            if minute == 2 {
                assert_eq!(
                    calls.first(),
                    Some(&(6, 1)),
                    "the waiting PR gets first use of the budget"
                );
                assert_the_captain_lifts_the_hold(6, candidates[0].step, &candidates[0].item);
            } else if minute <= CHANGING {
                assert_eq!(calls, [(5, 1)], "minute {minute}");
            } else {
                // The row held still: the walk resumes after its first page.
                let rest: Vec<_> = (2..=pages).map(|page| (5, page)).collect();
                assert_eq!(calls, rest, "minute {minute}");
            }
            // The changing row's listing is unavailable until its last page.
            assert_eq!(holds.time_only.contains(&5), minute < last, "minute {minute}");
            assert_eq!(holds.held, usize::from(minute == last), "minute {minute}");
        }
    }

    /// #16722: the no-change hold's label and record are written through
    /// `gh`. A record read from another forge is never offered to that
    /// release: with the head moved on, nothing is read, nothing is lifted
    /// and no release is reported. The same thread read through `gh` is.
    #[test]
    fn a_hold_record_read_from_another_forge_is_not_released_through_gh() {
        use crate::judge_backstop::{hold_marker, Hold, PassRole, OPERATOR_LABEL};
        use crate::step_dispatch::hold_release::{release_holds, standing};

        const PUSHED: &str = "89abcdef0123456789abcdef0123456789abcdef";
        let tmp = tempfile::tempdir().unwrap();
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let record = hold_marker(&Hold {
            head: HEAD.into(),
            ci: "p1:abc".into(),
            count: 3,
            role: PassRole::Judge,
            label_applied: true,
            released: None,
        });
        let thread = vec![thread_comment(1, &record, RECORD_TIME, RECORD_TIME)];
        let mut held = row(5, &["loom:review-requested", OPERATOR_LABEL], "", true);
        held.comments = Some(1);
        let rows = [held.clone()];
        // A push since the trip: the hold is due for release.
        let heads = HashMap::from([(5, PUSHED.to_string())]);
        let page = || {
            Some(crate::comment_trust::records::pages::RecordPage {
                records: thread.clone(),
                next: None,
                total: Some(1),
                hidden: false,
            })
        };

        let native = ForgeRepo::gitea(tmp.path(), "example/native-hold-record");
        let reader = thread_reader(&native, &policy, &trust);
        let reads = Cell::new(0);
        let (lifted, spent) = release_holds(
            &native.slug,
            tmp.path(),
            &rows,
            &heads,
            // Any write would have to run this.
            &tmp.path().join("no-forge-client"),
            Instant::now(),
            |row, budget| {
                reader.pages_written_through_gh(row, budget, |_| {
                    reads.set(reads.get() + 1);
                    page()
                })
            },
        );
        assert_eq!((lifted, spent, reads.get()), (0, 0, 0));

        // Read through `gh`, the same thread is the release pass's input.
        let hosted = ForgeRepo::github(tmp.path(), "example/hosted-hold-record");
        let reader = thread_reader(&hosted, &policy, &trust);
        let comments = reader
            .pages_written_through_gh(&held, &Cell::new(1), |_| page())
            .expect("the thread `gh` served");
        let (_, hold, _) = standing(&comments).expect("the hold record stands");
        assert_eq!(hold.head, HEAD);
    }

    /// #16722: marker threads are read against one page budget. A long
    /// thread whose row changes every tick is read again from its first
    /// page each time and can spend the whole budget; the PR it kept
    /// waiting reads first on the next tick, and its release is drawn and
    /// granted by the captain.
    #[test]
    fn a_busy_marker_thread_leaves_room_for_another_held_prs_release() {
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        const PAGES: u32 = 8;
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let repo = ForgeRepo::github(Path::new("."), "example/busy-marker-thread");
        let recorded = parse_time(Some(RECORD_TIME)).unwrap();
        let (body, rung) = advance("", StepRole::ChampionMerge, recorded, Some(HEAD), None);
        let mut busy = row(5, &["loom:pr", "loom:blocked"], &body, true);
        busy.comments = Some(701);
        let mut waiting = row(6, &["loom:pr", "loom:blocked"], &body, true);
        waiting.comments = Some(2);
        let released = vec![
            thread_comment(1, &operator_hold_notice(), RECORD_TIME, RECORD_TIME),
            thread_comment(2, "clear the hold", "2026-12-03T10:01:00Z", "2026-12-03T10:01:00Z"),
        ];
        let mut seen = None;
        for tick in 1..=4 {
            // The busy row has a new revision on every tick.
            busy.updated_at = Some(format!("2026-12-03T11:0{tick}:00Z"));
            let rows = [busy.clone(), waiting.clone()];
            let reader = thread_reader(&repo, &policy, &trust);
            let calls = std::cell::RefCell::new(Vec::new());
            let (markers, reads) =
                pull_markers(&repo, &rows, &HashMap::new(), 0, &trust, &policy, |row, budget| {
                    let comments = reader
                        .comment_pages(row, budget, |page| {
                            let page = page.copied().unwrap_or(1);
                            calls.borrow_mut().push((row.number, page));
                            let records = if row.number == 6 {
                                released.clone()
                            } else {
                                let first = (page - 1) * 100 + 1;
                                let last = if page == PAGES { 701 } else { page * 100 };
                                (first..=last)
                                    .map(|id| {
                                        thread_comment(id, "Noted.", RECORD_TIME, RECORD_TIME)
                                    })
                                    .collect()
                            };
                            Some(crate::comment_trust::records::pages::RecordPage {
                                records,
                                next: (row.number == 5 && page < PAGES).then_some(page + 1),
                                total: None,
                                hidden: false,
                            })
                        })
                        .ok()?;
                    Some(TrustedComments::filtered(&policy, comments))
                });
            let calls = calls.into_inner();
            assert!(reads as usize <= MAX_MARKER_READS, "tick {tick}: {calls:?}");
            assert_eq!(calls.len(), reads as usize, "tick {tick}");
            if tick == 1 {
                // The long thread takes the whole tick, as any may once.
                let whole: Vec<_> = (1..=PAGES).map(|page| (5, page)).collect();
                assert_eq!(calls, whole);
                assert!(!markers.contains_key(&6));
                continue;
            }
            if tick == 2 {
                assert_eq!(calls.first(), Some(&(6, 1)), "the waiting PR reads first");
            }
            assert!(calls.iter().all(|call| tick == 2 || call.0 == 5), "tick {tick}: {calls:?}");
            seen = markers.get(&6).cloned();
            assert!(seen.is_some(), "tick {tick}: the waiting PR's markers are read");
        }
        // The release that waited one tick is drawn inside the hold's
        // cooldown, and the captain grants it.
        let marker = seen.unwrap();
        let now = recorded + chrono::Duration::minutes(5);
        assert!(now < rung.next);
        let gathered = gather_hold_without_ci(&marker, &body, now, ReviewInputs::from_records(&[]));
        let pool = weigh_gathered(&gathered, &OutcomeLedger::default(), now).pool;
        assert_eq!(pool.len(), 1);
        assert_the_captain_lifts_the_hold(5, pool[0].step, &pool[0].item);
    }

    /// #16722: a thread refresh that fails leaves nothing known about a
    /// stacked PR's replacement. A warm worker passes it as a cold one
    /// does, instead of drawing Doctor for a PR that was already replaced
    /// on the last record it happened to hold.
    #[test]
    fn a_failed_refresh_leaves_a_stacked_prs_replacement_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let stacked = {
            let mut row = row(5, &["loom:changes-requested", "loom:merge-conflict"], "", true);
            row.comments = Some(1);
            row
        };
        let finding = thread_comment(1, "The stack needs a rebase.", RECORD_TIME, RECORD_TIME);
        let replaced = thread_comment(
            2,
            &crate::orphan_replace::replaced_marker(9),
            "2026-12-03T10:05:00Z",
            "2026-12-03T10:05:00Z",
        );
        let before = Some((vec![finding.clone()], Some(1)));
        let after = Some((vec![finding, replaced], Some(2)));
        let unknown = Verdict::Pass(PassReason::OrphanStackMarkersUnknown);

        let warm = ForgeRepo::gitea(tmp.path(), "example/warm-stacked");
        let (marker, verdict, _) = hold_tick(&warm, &stacked, before);
        assert_eq!(marker.unwrap().orphan_stack_replaced, Some(false));
        assert_eq!(verdict, Verdict::Step(Step::Doctor));

        // The refresh period ends and the refresh fails.
        super::super::TEST_THREAD_TTL.with(|ttl| ttl.set(Some(Duration::ZERO)));
        let (marker, verdict, reads) = hold_tick(&warm, &stacked, None);
        assert!(marker.is_none());
        assert_eq!((verdict, reads), (unknown, 1));
        // A cold worker has the same answer for the same failed read.
        let cold = ForgeRepo::gitea(tmp.path(), "example/cold-stacked");
        assert_eq!(hold_tick(&cold, &stacked, None).1, unknown);
        // The refresh that succeeds carries the replacement.
        let (marker, verdict, _) = hold_tick(&warm, &stacked, after);
        super::super::TEST_THREAD_TTL.with(|ttl| ttl.set(None));
        assert_eq!(marker.unwrap().orphan_stack_replaced, Some(true));
        assert_eq!(verdict, Verdict::Pass(PassReason::Stacked));
    }

    /// #16722: a trusted comment written before the hold and edited after
    /// it brings new findings to the same head. The edit keeps the comment's
    /// place in the thread, so the hold's record still follows it; its edit
    /// time is what makes the PR drawn.
    #[test]
    fn an_edit_after_the_hold_to_an_older_comment_is_drawn() {
        use crate::champion_hold::MERGE_RISK_HOLD_MARKER;
        let record = |id: u32, body: &str, created: &str, updated: &str| {
            serde_json::json!({
                "id": id, "body": body, "created_at": created, "updated_at": updated,
                "user": {"login": "maintainer"}, "author_association": "MEMBER",
            })
        };
        let hold = format!(
            "{MERGE_RISK_HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n\
             <!-- champion:protected-merge state=operator head={HEAD} -->"
        );
        let draw = |edited: &str| {
            let trusted = TrustedComments::filtered(
                &crate::comment_trust::TrustPolicy::default(),
                vec![
                    record(
                        1,
                        "Finding: the retry never backs off.",
                        "2026-12-03T09:00:00Z",
                        edited,
                    ),
                    record(2, &hold, RECORD_TIME, RECORD_TIME),
                ],
            );
            let markers = PullMarkers::from_trusted(&trusted, "example-org/tool-repo", 5);
            assert_eq!(markers.hold_at, parse_time(Some(RECORD_TIME)));
            assert_eq!(markers.hold_head.as_deref(), Some(HEAD));
            let mut items = held_pr();
            hold_at_recorded_head(
                &mut items,
                &map(HEAD),
                &HashMap::from([(5, markers)]),
                None,
                &HashSet::new(),
                |_| ReviewInputs::from_records(&[]),
            );
            items[0].verdict
        };
        assert_eq!(draw("2026-12-03T09:00:00Z"), Verdict::Pass(PassReason::HeldAtHead));
        assert_eq!(draw("2026-12-03T09:30:00Z"), Verdict::Pass(PassReason::HeldAtHead));
        assert_eq!(draw("2026-12-03T10:30:00Z"), Verdict::Step(Step::ChampionHoldReevaluate));
    }

    #[test]
    fn a_cold_worker_compares_the_review_edit_to_the_hold() {
        let recorded = parse_time(Some(RECORD_TIME)).unwrap();
        let draw = |edited: serde_json::Value, hold_at: DateTime<Utc>| {
            let reviews = ReviewInputs::from_records(&[serde_json::json!({
                "id": 1, "state": "CHANGES_REQUESTED", "body": "The lock is taken twice.",
                "submitted_at": "2026-12-03T09:00:00Z", "last_edited_at": edited,
            })]);
            let mut marker = markers(Some(HEAD));
            marker.hold_at = Some(hold_at);
            let mut items = held_pr();
            let result = hold_at_recorded_head(
                &mut items,
                &map(HEAD),
                &HashMap::from([(5, marker)]),
                None,
                &HashSet::new(),
                |_| reviews.clone(),
            );
            (items[0].verdict, result.time_only.contains(&5))
        };
        let held = (Verdict::Pass(PassReason::HeldAtHead), false);
        let drawn = (Verdict::Step(Step::ChampionHoldReevaluate), false);
        let edited = serde_json::json!("2026-12-03T10:05:00Z");
        // The first observation already contains the amendment.
        assert_eq!(draw(edited.clone(), recorded), drawn);
        assert_eq!(draw(serde_json::json!(RECORD_TIME), recorded), drawn);
        assert_eq!(draw(edited, recorded + chrono::Duration::hours(1)), held);
        assert_eq!(draw(serde_json::Value::Null, recorded), held);
        assert_eq!(draw(serde_json::json!("invalid"), recorded), (drawn.0, true));
    }

    /// Classify and gather the held PR with the actual release evidence, on
    /// a worker that has no CI rows with which to build a full fingerprint.
    fn gather_hold_without_ci(
        marker: &PullMarkers,
        body: &str,
        now: DateTime<Utc>,
        reviews: Option<ReviewInputs>,
    ) -> Gathered {
        let heads = map(HEAD);
        let rows = [row(5, &["loom:pr", "loom:blocked"], body, true)];
        let mut items = step_item::classify(&build_inputs(
            &rows,
            vec![pull_from_row(&rows[0], marker.clone())],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        ));
        let hold = hold_at_recorded_head(
            &mut items,
            &heads,
            &HashMap::from([(5, marker.clone())]),
            None,
            &HashSet::new(),
            |_| reviews.clone(),
        );
        fill_step_inputs(
            &mut items,
            &rows,
            &mut InputSource {
                heads: &heads,
                checks: StepChecks {
                    summaries: None,
                    ci_facts: None,
                    since: Instant::now(),
                    now,
                },
                base: &mut |_| unreachable!(),
                auth: "",
                time_only_holds: &hold.time_only,
                listing: &mut |_| unreachable!(),
                reviews: &mut |_| unreachable!(),
            },
        );
        let inputs = draw_inputs(items, &rows, |_, _| None);
        Gathered {
            reevals: ladder_state_for_draw(&rows, now, &heads, &inputs),
            heads,
            inputs,
            ..Default::default()
        }
    }

    #[test]
    fn a_later_formal_review_lifts_the_comment_rung_once_without_ci_inputs() {
        use crate::fleet_dispatch::table::{ClaimDecision, Mono, Policy, Table, CHAMPION_HELD};
        use crate::fleet_dispatch::worker::release_inputs;
        use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
        use crate::step_dispatch::reeval_ladder::advance;
        use crate::step_dispatch::tick::step_inputs;

        let held = parse_time(Some(RECORD_TIME)).unwrap();
        let role = StepRole::ChampionMerge;
        let comment_at = held + chrono::Duration::minutes(1);
        let marker = PullMarkers {
            champion_hold: true,
            newer_hold_input: true,
            hold_thread: Some("comment-at-10:01".into()),
            ..markers(Some(HEAD))
        };
        let empty = ReviewInputs::from_records(&[]);
        let reviewed = ReviewInputs::from_records(&[serde_json::json!({
            "id": 17, "state": "CHANGES_REQUESTED", "body": "Please fix the stale read.",
            "submitted_at": "2026-12-03T10:03:00Z", "last_edited_at": null
        })]);
        let at = |minute: u64| Mono(std::time::Duration::from_secs(120 + minute * 60));
        let mut captain = Table::new(
            "epoch",
            Policy::default(),
            Mono(std::time::Duration::ZERO),
            Default::default(),
        );
        let claim = |captain: &mut Table, minute, inputs| {
            captain
                .claim_with_inputs(at(minute), "crew", "example/repo", 5, role.as_str(), inputs)
                .0
        };
        let ClaimDecision::Granted { assignment_id, .. } = claim(&mut captain, 0, None) else {
            panic!("initial merge grant");
        };
        assert!(
            captain
                .release_with_inputs(at(0), "crew", &assignment_id, CHAMPION_HELD, None)
                .known
        );
        let (initial, _) = advance("", role, held, Some(HEAD), None);
        let mut ledger = OutcomeLedger::default();
        let gathered = gather_hold_without_ci(&marker, &initial, comment_at, empty.clone());
        let on_comment = weigh_gathered(&gathered, &ledger, comment_at);
        let candidate = &on_comment.pool[0];
        let comment = step_inputs(candidate.step, &candidate.item).unwrap();
        assert!(!comment.fingerprint.is_complete_for(&comment.kind));
        let ClaimDecision::Granted { assignment_id, .. } = claim(&mut captain, 1, Some(&comment))
        else {
            panic!("the comment lifts the first hold");
        };
        let kept_at = held + chrono::Duration::minutes(2);
        let (body, rung) =
            advance(&initial, role, kept_at, Some(HEAD), candidate.item.hold_observation);
        let evaluated = release_inputs(Some(&comment), "noop", Some("held"), None);
        assert!(
            captain
                .release_with_inputs(at(2), "crew", &assignment_id, CHAMPION_HELD, evaluated)
                .known
        );
        assert!(matches!(claim(&mut captain, 2, Some(&comment)), ClaimDecision::Refused { .. }));
        ledger.mirror_ladder(5, &rung, kept_at);
        ledger.arm_captain(
            5,
            role,
            rung.next,
            comment.fingerprint.claim_revision(&comment.kind),
            None,
            kept_at,
        );

        let now = held + chrono::Duration::minutes(3);
        let draw = |body, review, ledger: &OutcomeLedger| {
            weigh_gathered(&gather_hold_without_ci(&marker, body, now, review), ledger, now)
        };
        assert!(draw(&body, empty, &ledger).pool.is_empty());
        let on_review = draw(&body, reviewed.clone(), &ledger);
        assert_eq!(on_review.pool.len(), 1);
        let candidate = &on_review.pool[0];
        let review = step_inputs(candidate.step, &candidate.item).unwrap();
        let ClaimDecision::Granted { assignment_id, .. } = claim(&mut captain, 3, Some(&review))
        else {
            panic!("the later review lifts the second hold");
        };
        let evaluated = release_inputs(Some(&review), "noop", Some("held"), None);
        assert!(
            captain
                .release_with_inputs(at(3), "crew", &assignment_id, CHAMPION_HELD, evaluated)
                .known
        );
        assert!(matches!(claim(&mut captain, 4, Some(&review)), ClaimDecision::Refused { .. }));
        let (next, _) = advance(&body, role, now, Some(HEAD), candidate.item.hold_observation);
        assert!(draw(&next, reviewed.clone(), &ledger).pool.is_empty());
        assert!(draw(&next, None, &ledger).pool.is_empty());
        ledger.arm(5, role, rung.next, CooldownCause::FastFail, now);
        assert!(
            draw(&body, reviewed, &ledger).pool.is_empty(),
            "an independent failure still binds"
        );
    }

    #[test]
    fn a_pending_ratification_handoff_checks_reviews_before_its_timed_retry() {
        use crate::champion_hold::ratification::HOLD_MARKER;
        use crate::fleet_dispatch::table::{ClaimDecision, Mono, Policy, Table, CHAMPION_HELD};
        use crate::fleet_dispatch::worker::release_inputs;
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;
        use crate::step_dispatch::tick::step_inputs;

        let key = format!("<!-- RATIFY-KEY: ee verdict=request-changes block=example-org/tool-repo#5 sha={HEAD} reviewer=ee-1 date=2026-12-03 -->");
        let hold = format!(
            "{HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n\
             <!-- champion:ratification-reviews {} -->",
            stamp(&[&key])
        );
        let pending = format!("{hold}\n<!-- champion:ratification-doctor-pending -->");
        let read = |comments: &[&str]| {
            PullMarkers::from_trusted(&review_records(comments), "example-org/tool-repo", 5)
        };
        assert!(!read(&[&key, &hold]).retry_ratification);
        let marker = read(&[&key, &pending]);
        assert!(marker.retry_ratification);
        let held = marker.hold_at.unwrap();
        let role = StepRole::ChampionMerge;
        let (body, rung) = advance("", role, held, Some(HEAD), None);
        let draw = |body, now, reviews| {
            weigh_gathered(
                &gather_hold_without_ci(&marker, body, now, reviews),
                &OutcomeLedger::default(),
                now,
            )
        };
        let now = held + chrono::Duration::minutes(5);
        for reviews in [None, ReviewInputs::from_records(&[])] {
            assert!(draw(&body, now, reviews.clone()).pool.is_empty());
            let retry = draw(&body, rung.next, reviews);
            assert_eq!(retry.pool.len(), 1);
            assert!(retry.pool[0].item.inputs.is_none(), "the handoff can retry on time");
        }
        let newer = ReviewInputs::from_records(&[serde_json::json!({
            "id": 17, "state": "CHANGES_REQUESTED", "body": "New finding",
            "submitted_at": now.to_rfc3339(), "last_edited_at": null,
        })]);
        let released = draw(&body, now, newer.clone());
        assert_eq!(released.pool.len(), 1);
        let candidate = &released.pool[0];
        assert_eq!(candidate.step, Step::ChampionHoldReevaluate);
        let claim = candidate.item.inputs.as_ref().unwrap();
        assert!(claim.hold_observation.unwrap().reviews.is_some());
        assert!(!claim.is_complete_for(candidate.step.as_str()));

        // The captain still holds the cooldown of the run that placed the
        // hold. The drawn candidate's claim lifts it; a claim without the
        // review does not, and the same review is not granted twice.
        // Offset past the captain's startup grace.
        let at = |minute: u64| Mono(std::time::Duration::from_secs(120 + minute * 60));
        let mut captain = Table::new(
            "epoch",
            Policy::default(),
            Mono(std::time::Duration::ZERO),
            Default::default(),
        );
        let ask = |captain: &mut Table, minute, inputs| {
            captain
                .claim_with_inputs(at(minute), "crew", "example/repo", 5, role.as_str(), inputs)
                .0
        };
        let ClaimDecision::Granted { assignment_id, .. } = ask(&mut captain, 0, None) else {
            panic!("the merge that places the hold");
        };
        assert!(
            captain
                .release_with_inputs(at(0), "crew", &assignment_id, CHAMPION_HELD, None)
                .known
        );
        assert!(matches!(ask(&mut captain, 5, None), ClaimDecision::Refused { .. }));
        let reviewed = step_inputs(candidate.step, &candidate.item).unwrap();
        let ClaimDecision::Granted { assignment_id, .. } = ask(&mut captain, 5, Some(&reviewed))
        else {
            panic!("the new review lifts the pending handoff's cooldown");
        };
        let evaluated = release_inputs(Some(&reviewed), "noop", Some("held"), None);
        assert!(evaluated.is_some(), "the kept hold names the review it evaluated");
        assert!(
            captain
                .release_with_inputs(at(5), "crew", &assignment_id, CHAMPION_HELD, evaluated)
                .known
        );
        assert!(matches!(ask(&mut captain, 6, Some(&reviewed)), ClaimDecision::Refused { .. }));

        let (next, rung) = advance(&body, role, now, Some(HEAD), candidate.item.hold_observation);
        assert!(draw(&next, now, newer.clone()).pool.is_empty());
        assert_eq!(draw(&next, rung.next, newer).pool.len(), 1);
    }

    #[test]
    fn a_changed_scoped_key_lifts_a_pending_handoff_once_without_ci_or_formal_reviews() {
        use crate::champion_hold::ratification::{trusted_key_status, HOLD_MARKER};
        use crate::role_runner::ratification_gate::evaluate_gate;
        use crate::step_dispatch::outcome_ledger::OutcomeLedger;
        use crate::step_dispatch::reeval_ladder::advance;

        let repo = "example-org/tool-repo";
        let role = StepRole::ChampionMerge;
        let ee = format!("<!-- RATIFY-KEY: ee verdict=request-changes block={repo}#5 sha={HEAD} reviewer=ee-1 date=2026-12-03 -->");
        let market = ee.replace("ee verdict=request-changes", "market verdict=competitive");
        let approve = ee.replace("request-changes", "approve");
        let pending = format!(
            "{HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n\
             <!-- champion:ratification-reviews {} -->\n<!-- champion:ratification-doctor-pending -->",
            stamp(&[&ee, &market])
        );
        let held: DateTime<Utc> = "2026-12-03T12:00:00Z".parse().unwrap();
        let now = held + chrono::Duration::minutes(5);
        let (body, rung) = advance("", role, held, Some(HEAD), None);
        let draw = |body: &str, extra: &[&str], at| {
            let mut comments = vec![ee.as_str(), &market, &pending];
            comments.extend_from_slice(extra);
            let records = review_records(&comments);
            let marker = PullMarkers::from_trusted(&records, repo, 5);
            assert!(marker.retry_ratification);
            weigh_gathered(
                &gather_hold_without_ci(&marker, body, at, ReviewInputs::from_records(&[])),
                &OutcomeLedger::default(),
                at,
            )
        };
        let unrelated = approve.replace("#5", "#6");
        assert!(draw(&body, &[], now).pool.is_empty());
        assert!(draw(&body, &[&unrelated], now).pool.is_empty());
        assert_eq!(draw(&body, &[], rung.next).pool.len(), 1);

        let records = review_records(&[&ee, &market, &pending, &approve]);
        let status = trusted_key_status(repo, 5, HEAD, records.records()).unwrap();
        assert!(evaluate_gate(&status).passes());
        let released = draw(&body, &[&approve], now);
        assert_eq!(released.pool.len(), 1);
        let item = &released.pool[0].item;
        let observation = item
            .hold_observation
            .expect("the changed pair lifts the captain hold");
        assert!(observation.reviews.is_none());
        let (next, _) = advance(&body, role, now, Some(HEAD), Some(observation));
        assert!(draw(&next, &[&approve], now).pool.is_empty());
        assert!(draw(&next, &[&approve, &unrelated], now).pool.is_empty());
    }

    #[test]
    fn it_fails_open_without_a_recorded_or_current_head() {
        assert_eq!(run(&map(HEAD), &HashMap::new(), &[]).0, 0);
        assert_eq!(run(&HashMap::new(), &map(HEAD), &[]).0, 0);
    }
}

mod author_gate_held {
    use super::*;
    use crate::promotion_author::{revision, Stamp};

    const TRUST: &str = "0123456789abcdef";

    /// Issue 7, `loom:curated` only: a `ChampionPromote` step.
    fn curated() -> Vec<Item> {
        let rows = vec![row(7, &["loom:curated"], "body", false)];
        let items = classify_rows(&rows, &IssueFacts::default());
        assert_eq!(items[0].step(), Some(Step::ChampionPromote), "{items:?}");
        items
    }

    fn stamp(body: &str, trust: &str) -> Stamp {
        Stamp {
            rev: revision("item 7", body),
            trust: trust.to_string(),
        }
    }

    fn run(stamps: Vec<Stamp>, body: &str, trust: Option<&str>) -> (usize, Verdict) {
        let mut items = curated();
        let gates = HashMap::from([(7, stamps)]);
        let revs = HashMap::from([(7, revision("item 7", body))]);
        let n = hold_author_gated(&mut items, &gates, &revs, trust);
        (n, items[0].verdict)
    }

    #[test]
    fn a_gated_issue_with_unchanged_inputs_is_not_drawn() {
        let (n, v) = run(vec![stamp("body", TRUST)], "body", Some(TRUST));
        assert_eq!((n, v), (1, Verdict::Pass(PassReason::AuthorGateHeld)));
        assert_eq!(PassReason::AuthorGateHeld.as_str(), "author_gate_held");
    }

    #[test]
    fn a_body_edit_after_the_gate_makes_it_drawable() {
        assert_eq!(run(vec![stamp("body", TRUST)], "edited", Some(TRUST)).0, 0);
    }

    #[test]
    fn a_trust_change_makes_it_drawable() {
        assert_eq!(run(vec![stamp("body", TRUST)], "body", Some("fedcba9876543210")).0, 0);
    }

    #[test]
    fn an_older_matching_stamp_still_holds_an_edit_reverted() {
        let stamps = vec![stamp("body", TRUST), stamp("edited", TRUST)];
        assert_eq!(run(stamps, "body", Some(TRUST)).0, 1);
    }

    #[test]
    fn no_stamp_no_digest_or_no_marker_read_fails_open() {
        // A legacy notice parses to no stamp; an unreadable read has no entry.
        assert_eq!(run(vec![], "body", Some(TRUST)).0, 0);
        assert_eq!(run(vec![stamp("body", TRUST)], "body", None).0, 0);
        let mut items = curated();
        let revs = HashMap::from([(7, revision("item 7", "body"))]);
        assert_eq!(hold_author_gated(&mut items, &HashMap::new(), &revs, Some(TRUST)), 0);
        assert_eq!(items[0].step(), Some(Step::ChampionPromote));
    }

    #[test]
    fn only_promote_steps_are_held() {
        let rows = vec![row(7, &["loom:issue"], "body", false)];
        let mut items = classify_rows(&rows, &IssueFacts::default());
        let gates = HashMap::from([(7, vec![stamp("body", TRUST)])]);
        let revs = HashMap::from([(7, revision("item 7", "body"))]);
        assert_eq!(hold_author_gated(&mut items, &gates, &revs, Some(TRUST)), 0);
    }
}

/// #13244: the tracker marker counts alone on a line, outside a code fence.
#[test]
fn the_tracker_marker_must_be_its_own_line_outside_a_fence() {
    assert!(has_tracker_marker(Some("hub\n<!-- loom:tracker -->\n- [ ] #1")));
    assert!(has_tracker_marker(Some("  <!-- loom:tracker -->  ")));
    assert!(!has_tracker_marker(Some("see <!-- loom:tracker --> inline")));
    assert!(!has_tracker_marker(Some("> <!-- loom:tracker -->")));
    assert!(!has_tracker_marker(Some("```\n<!-- loom:tracker -->\n```")));
    assert!(!has_tracker_marker(Some("no marker here")));
    assert!(!has_tracker_marker(None));
}

/// #16162: the restore guard delegates to [`has_tracker_marker`] and its one
/// line names the writer; a quoted, inline or fenced mention, a plain body
/// and no marker at all still get the label, and an unreadable body fails
/// open and says so.
#[test]
fn a_tracker_vetoes_the_queue_label_write_and_the_line_names_the_writer() {
    let root = Path::new("/srv/loom-worker/hub");
    let veto = |body: Option<&str>| {
        let mut veto = None;
        let lines = crate::test_log_capture::capture_logs(|| {
            veto = Some(tracker_restore_veto(
                "sweep_registry: restore_label_to_ready",
                root,
                16162,
                body,
            ));
        });
        (veto.unwrap(), lines)
    };

    let (suppressed, lines) = veto(Some("hub\n<!-- loom:tracker -->\n- [ ] #1"));
    assert!(suppressed);
    let line = &lines
        .iter()
        .find(|(level, _)| *level == log::Level::Info)
        .expect("the suppression is logged")
        .1;
    assert!(line.contains("sweep_registry: restore_label_to_ready"), "{line}");
    assert!(line.contains("#16162"), "{line}");
    assert!(line.contains("hub"), "{line}");
    assert!(line.contains("NOT re-adding `loom:issue`"), "{line}");

    for body in [
        "see <!-- loom:tracker --> inline",
        "> <!-- loom:tracker -->",
        "```\n<!-- loom:tracker -->\n```",
        "no marker here",
    ] {
        let (suppressed, lines) = veto(Some(body));
        assert!(!suppressed, "{body:?}");
        assert!(lines.is_empty(), "{body:?}: {lines:?}");
    }

    let (suppressed, lines) = veto(None);
    assert!(!suppressed);
    assert!(
        lines
            .iter()
            .any(|(level, line)| *level == log::Level::Warn && line.contains("fail-open, #16162")),
        "{lines:?}"
    );
}

/// #16722: a drawn scoped step's inputs, from the draw's own reads only.
mod step_inputs {
    use super::*;
    use crate::step_dispatch::input_fingerprint::{Comparison, InputFingerprint};
    use serde_json::{json, Value};

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn now() -> DateTime<Utc> {
        "2026-12-03T12:00:00Z".parse().unwrap()
    }

    fn pr_row(number: u32, labels: &[&str], comments: u32) -> RestIssue {
        RestIssue {
            comments: Some(comments),
            ..row(number, labels, "", true)
        }
    }

    fn pr_row_judge(comments: u32) -> RestIssue {
        pr_row(5, &["loom:review-requested", "loom:reviewing"], comments)
    }

    fn rows(comments: u32) -> Vec<RestIssue> {
        vec![pr_row_judge(comments), row(2, &["loom:curated"], "", false)]
    }

    /// PR 5 a Judge step, 6 a Doctor step, 7 an ordinary merge, 8 a held
    /// merge (a hold re-evaluation), each with `comments` comments.
    fn all_rows(comments: u32) -> Vec<RestIssue> {
        vec![
            pr_row(5, &["loom:review-requested"], comments),
            pr_row(6, &["loom:changes-requested"], comments),
            pr_row(7, &["loom:pr"], comments),
            pr_row(8, &["loom:pr", "loom:blocked"], comments),
            row(2, &["loom:curated"], "", false),
        ]
    }

    fn summaries(state: &str) -> std::collections::BTreeMap<u32, crate::discovery::ItemExtras> {
        let checks = Some(crate::discovery::Checks {
            state: state.to_string(),
            started_at: Some("2026-12-03T10:00:00Z".to_string()),
        });
        std::collections::BTreeMap::from([(
            5,
            crate::discovery::ItemExtras {
                checks: checks.clone(),
                ..Default::default()
            },
        )])
    }

    /// The PR's comments: one operator ruling and the step's own lease.
    fn listing() -> Vec<Value> {
        vec![
            json!({"id": 1, "body": "Ruling: ship A", "updated_at": "2026-12-03T09:00:00Z"}),
            json!({"id": 2, "body": "<!-- loom:pr-lease-released role=judge host=h -->",
                   "updated_at": "2026-12-03T11:00:00Z"}),
        ]
    }

    /// One formal review on the PR.
    fn reviews() -> Vec<Value> {
        vec![json!({"id": 91, "state": "APPROVED", "submitted_at": "2026-12-03T09:30:00Z"})]
    }

    /// The draw's items: a Judge step on PR 5 and a curated issue. The rows
    /// `fill` reads carry the step's own claim label on top.
    fn items() -> Vec<Item> {
        let rows = vec![
            row(5, &["loom:review-requested"], "", true),
            row(2, &["loom:curated"], "", false),
        ];
        let items = classify_rows(&rows, &IssueFacts::default());
        assert!(items.iter().any(|i| i.step() == Some(Step::Judge)), "{items:?}");
        items
    }

    /// One item of every scoped kind, as the classifier draws them.
    fn all_items() -> Vec<Item> {
        let plain = vec![
            row(5, &["loom:review-requested"], "", true),
            row(6, &["loom:changes-requested"], "", true),
            row(7, &["loom:pr"], "", true),
        ];
        let mut items = classify_rows(&plain, &IssueFacts::default());
        let held = row(8, &["loom:pr", "loom:blocked"], "", true);
        let markers = PullMarkers {
            champion_hold: true,
            ..PullMarkers::default()
        };
        let inputs = build_inputs(
            std::slice::from_ref(&held),
            vec![pull_from_row(&held, markers)],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        );
        items.extend(step_item::classify(&inputs));
        for (pr, step) in [
            (5, Step::Judge),
            (6, Step::Doctor),
            (7, Step::ChampionMerge),
            (8, Step::ChampionHoldReevaluate),
        ] {
            assert!(
                items
                    .iter()
                    .any(|i| i.pr == Some(pr) && i.step() == Some(step)),
                "PR {pr} is not a {step:?} step: {items:?}"
            );
        }
        items
    }

    /// What the draw holds for [`fill_with`]: absent unless set.
    #[derive(Default)]
    struct Reads {
        summaries: Option<std::collections::BTreeMap<u32, crate::discovery::ItemExtras>>,
        listing: Option<Vec<Value>>,
        reviews: Option<Vec<Value>>,
        /// Every PR has its base branch's tip.
        base: bool,
        /// The tip a PR's base branch is at, when it is not [`BASE`] (a move).
        base_tip: Option<String>,
        /// Every PR has its head.
        head: bool,
    }

    /// [`fill_step_inputs`] over `items` with `reads`, every PR at `HEAD`
    /// when it has one: how many steps got inputs, the items, and which PRs
    /// the two listings were asked for.
    fn fill_with(
        items: Vec<Item>,
        rows: &[RestIssue],
        reads: Reads,
    ) -> (usize, Vec<Item>, Vec<u32>, Vec<u32>) {
        let mut items = items;
        let numbers = [5u32, 6, 7, 8];
        let heads: HashMap<u32, String> = if reads.head {
            numbers.iter().map(|n| (*n, HEAD.to_string())).collect()
        } else {
            HashMap::new()
        };
        let mut asked_listing = Vec::new();
        let mut asked_reviews = Vec::new();
        let mut source = InputSource {
            heads: &heads,
            checks: worklist(reads.summaries.as_ref()),
            base: &mut |_| {
                reads
                    .base_tip
                    .clone()
                    .or_else(|| reads.base.then(|| BASE.to_string()))
            },
            auth: "auth-v1",
            time_only_holds: &HashSet::new(),
            listing: &mut |row: &RestIssue| {
                asked_listing.push(row.number);
                let list = reads.listing.clone().ok_or(StepInputSkip::NoListing)?;
                if row
                    .comments
                    .is_some_and(|count| list.len() != count as usize)
                {
                    return Err(StepInputSkip::CountMismatch);
                }
                Ok(list)
            },
            reviews: &mut |row| {
                asked_reviews.push(row.number);
                ReviewInputs::from_records(reads.reviews.as_deref()?)
            },
        };
        let counts = fill_step_inputs(&mut items, rows, &mut source);
        let set = counts
            .values()
            .map(|s| usize::try_from(s.set).unwrap())
            .sum();
        (set, items, asked_listing, asked_reviews)
    }

    /// The worklist's CI source alone (no direct facts).
    fn worklist(
        summaries: Option<&std::collections::BTreeMap<u32, crate::discovery::ItemExtras>>,
    ) -> StepChecks<'_> {
        StepChecks {
            summaries,
            ci_facts: None,
            since: std::time::Instant::now(),
            now: now(),
        }
    }

    fn doctor_inputs(
        reader: &ThreadReader<'_>,
        row: &RestIssue,
        budget: &Cell<usize>,
    ) -> Option<InputFingerprint> {
        let rows = std::slice::from_ref(row);
        let mut items = classify_rows(rows, &IssueFacts::default());
        assert_eq!(items[0].step(), Some(Step::Doctor));
        fill_step_inputs(
            &mut items,
            rows,
            &mut InputSource {
                heads: &HashMap::from([(row.number, HEAD.into())]),
                checks: worklist(Some(&summaries("success"))),
                base: &mut |_| base_tip_cached(reader.repo, "stack/base", budget),
                auth: "",
                time_only_holds: &HashSet::new(),
                listing: &mut |row| reader.comments(row, budget),
                reviews: &mut |row| {
                    reviews_for_row(reader, row, budget, |cursor| {
                        reader.repo.review_page(row.number, cursor)
                    })
                },
            },
        );
        items.remove(0).inputs
    }

    fn trusted_pr_comment(id: u64) -> Value {
        json!({"id": id, "body": "Please inspect the fix", "created_at": "2026-12-03T10:00:00Z",
            "updated_at": "2026-12-03T10:00:00Z", "user": {"login": "maintainer"},
            "author_association": "MEMBER"})
    }

    #[test]
    #[serial_test::serial(loom_config_env)]
    fn doctor_charges_comment_pages_and_retries_to_the_shared_budget() {
        use crate::env_test_support::EnvGuard;
        use crate::gh_invocation::test_support::stub;
        use std::fs;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let gh = stub(
            root,
            "gh",
            r#"shift
while [ "$1" = -H ]; do shift 2; done
case "$1" in
  */git/ref/heads/stack/base) echo '{"object":{"type":"commit","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}' ;;
  graphql) echo '{"data":{"repository":{"pullRequest":{"reviews":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}' ;;
  *'/issues/5/comments?per_page=100&page='*)
    page="${1##*page=}"
    echo "$page" >> comment-calls
    if [ "$page" = 7 ] && [ ! -e failed ]; then touch failed; exit 1; fi
    cat "page-$page" ;;
  *) exit 1 ;;
esac"#,
        );
        let _env = EnvGuard::set("LOOM_GH_BIN", gh);
        let repo = ForgeRepo::github(root, "budgeted/doctor");
        let policy = crate::comment_trust::TrustPolicy::default();
        let trust = policy.digest();
        let mut row = row(5, &["loom:changes-requested"], "", true);
        // No row count to infer whether the first six pages are the entire thread.
        row.comments = None;
        let records: Vec<_> = (1..=601).map(trusted_pr_comment).collect();
        for (index, comments) in records.chunks(100).enumerate() {
            let link = if index == 6 {
                String::new()
            } else {
                format!("Link: <https://api.github.com/repos/budgeted/doctor/issues/5/comments?page={}>; rel=\"next\"\r\n", index + 2)
            };
            fs::write(
                root.join(format!("page-{}", index + 1)),
                format!(
                    "HTTP/2.0 200 OK\r\n{link}\r\n{}",
                    serde_json::to_string(comments).unwrap()
                ),
            )
            .unwrap();
        }
        let budget = Cell::new(MAX_INPUT_READS);
        let reader = thread_reader(&repo, &policy, &trust);
        assert!(base_tip_cached(&repo, "stack/base", &budget).is_some());
        let reviews =
            reviews_for_row(&reader, &row, &budget, |cursor| repo.review_page(5, cursor)).unwrap();
        assert_eq!(budget.get(), MAX_INPUT_READS - 2);

        let calls = || fs::read_to_string(root.join("comment-calls")).unwrap();
        let draw = |slots| {
            let budget = Cell::new(slots);
            let reader = thread_reader(&repo, &policy, &trust);
            let inputs = doctor_inputs(&reader, &row, &budget);
            (inputs, budget.get())
        };
        let (inputs, left) = draw(MAX_INPUT_READS);
        assert!(inputs.is_none());
        assert_eq!(left, 0);
        assert_eq!(calls(), "1\n2\n3\n4\n5\n6\n");
        let (inputs, left) = draw(MAX_INPUT_READS);
        assert!(inputs.is_none());
        assert_eq!(left, MAX_INPUT_READS - 1);
        assert!(calls().ends_with("6\n7\n"), "the next tick resumed at page seven");
        for page in 1..=6 {
            let (inputs, left) = draw(MAX_INPUT_READS);
            assert!(inputs.is_none());
            assert_eq!(left, MAX_INPUT_READS - 1);
            assert_eq!(calls().lines().last().unwrap(), page.to_string());
        }
        let (inputs, left) = draw(MAX_INPUT_READS);
        assert_eq!(left, MAX_INPUT_READS - 1);
        let inputs = inputs.expect("only the last page makes the inputs complete");
        let comments = crate::step_dispatch::input_fingerprint::doctor_comments(&records).unwrap();
        assert_eq!(
            inputs.trusted,
            Some(crate::step_dispatch::input_fingerprint::trusted_inputs(
                &comments,
                &reviews.fingerprint,
                None
            ))
        );
        let warm = draw(0)
            .0
            .expect("a complete listing is reusable without a read");
        assert_eq!(warm.compare(&inputs, Step::Doctor.as_str()), Comparison::Equal);
        assert_eq!(calls().lines().count(), 14);
    }

    #[test]
    #[serial_test::serial(loom_config_env)]
    fn a_gitea_doctor_reads_its_own_base_and_thread_with_github_entries_already_cached() {
        use crate::env_test_support::EnvGuard;
        use crate::gh_invocation::test_support::stub;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        const NATIVE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const GITHUB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let gh = stub(
            root,
            "gh",
            r#"shift
while [ "$1" = -H ]; do shift 2; done
echo "$1" >> gh-calls
case "$1" in
  */git/ref/heads/stack/base) echo '{"object":{"type":"commit","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}' ;;
  *'/issues/5/comments?per_page=100&page=1')
    printf 'HTTP/2.0 200 OK\r\n\r\n%s\n' '[{"id":42,"body":"Please inspect the fix","created_at":"2026-12-03T10:00:00Z","updated_at":"2026-12-03T10:00:00Z","user":{"login":"maintainer"}}]' ;;
  graphql) echo '{"data":{"repository":{"pullRequest":{"reviews":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}' ;;
  *) exit 1 ;;
esac"#,
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let _env = EnvGuard::set("LOOM_GH_BIN", gh)
            .and_set("LOOM_FORGE_TYPE", Some("gitea".as_ref()))
            .and_set("GITEA_URL", Some(url.as_ref()))
            .and_set("GITEA_TOKEN", Some("synthetic-token".as_ref()))
            .and_set("GITEA_USERNAME", None);
        let native_comment = trusted_pr_comment(101);
        let replies = [
            (
                "/api/v1/repos/owner/shared/branches/stack/base",
                json!({"commit": {"id": NATIVE}}),
            ),
            ("/api/v1/repos/owner/shared/issues/5/comments", json!([native_comment.clone()])),
            ("/api/v1/repos/owner/shared/pulls/5/reviews?limit=50&page=1", json!([])),
        ];
        let server = std::thread::spawn(move || {
            for (path, payload) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
                let body = payload.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let policy = crate::comment_trust::TrustPolicy::new(
            crate::forge_identity::FleetLogins::default(),
            None,
            vec!["maintainer".into()],
        );
        let trust = policy.digest();
        let mut row = row(5, &["loom:changes-requested"], "", true);
        row.comments = Some(1);
        let github = ForgeRepo::github(root, "owner/shared");
        let native = ForgeRepo::new(root, "owner/shared");
        let budget = Cell::new(MAX_INPUT_READS);
        let github_inputs =
            doctor_inputs(&thread_reader(&github, &policy, &trust), &row, &budget).unwrap();
        assert_eq!(github_inputs.base.as_deref(), Some(GITHUB));
        assert_eq!(budget.get(), 3);
        let native_inputs =
            doctor_inputs(&thread_reader(&native, &policy, &trust), &row, &budget).unwrap();
        assert_eq!(native_inputs.base.as_deref(), Some(NATIVE));
        assert_eq!(budget.get(), 0);
        let expected =
            crate::step_dispatch::input_fingerprint::doctor_comments(&[native_comment]).unwrap();
        let reviews = ReviewInputs::from_records(&[]).unwrap();
        assert_eq!(
            native_inputs.trusted,
            Some(crate::step_dispatch::input_fingerprint::trusted_inputs(
                &expected,
                &reviews.fingerprint,
                None
            ))
        );
        assert_ne!(native_inputs.trusted, github_inputs.trusted);
        let warm = doctor_inputs(&thread_reader(&native, &policy, &trust), &row, &budget)
            .expect("native inputs stay usable without a read");
        assert_eq!(warm.compare(&native_inputs, Step::Doctor.as_str()), Comparison::Equal);
        assert_eq!(
            std::fs::read_to_string(root.join("gh-calls"))
                .unwrap()
                .lines()
                .count(),
            3
        );
        server.join().unwrap();
    }

    fn fill(
        rows: &[RestIssue],
        summaries: Option<&std::collections::BTreeMap<u32, crate::discovery::ItemExtras>>,
        listing: Option<Vec<Value>>,
    ) -> Option<crate::step_dispatch::input_fingerprint::InputFingerprint> {
        let (_, items, _, _) = fill_with(
            items(),
            rows,
            Reads {
                summaries: summaries.cloned(),
                listing,
                reviews: Some(reviews()),
                head: true,
                ..Reads::default()
            },
        );
        // Only the Judge step is ever given inputs here: the issue is no
        // scoped step.
        assert!(items
            .iter()
            .filter(|i| i.pr != Some(5))
            .all(|i| i.inputs.is_none()));
        items.into_iter().find(|i| i.pr == Some(5)).unwrap().inputs
    }

    #[test]
    fn a_judge_step_read_whole_carries_complete_inputs() {
        let fp = fill(&rows(2), Some(&summaries("success")), Some(listing())).unwrap();
        assert!(fp.is_complete_for("judge"));
        assert_eq!(fp.head.as_deref(), Some(HEAD));
        // The claim label is bookkeeping: the same as without it.
        assert_eq!(
            fp.labels,
            Some(crate::step_dispatch::input_fingerprint::labels_field(["loom:review-requested"]))
        );
        // The same reads give the same value: the next draw compares equal.
        assert_eq!(fill(&rows(2), Some(&summaries("success")), Some(listing())), Some(fp));
    }

    #[test]
    fn each_input_the_draw_reads_moves_the_value() {
        let base = fill(&rows(2), Some(&summaries("success")), Some(listing())).unwrap();
        let ci = fill(&rows(2), Some(&summaries("failure")), Some(listing())).unwrap();
        let mut more = listing();
        more.push(
            json!({"id": 3, "body": "Please re-check", "updated_at": "2026-12-03T11:30:00Z"}),
        );
        let comment = fill(&rows(3), Some(&summaries("success")), Some(more)).unwrap();
        let mut relabel = rows(2);
        relabel[0].labels.push("loom:important".into());
        let labels = fill(&relabel, Some(&summaries("success")), Some(listing())).unwrap();
        for other in [ci, comment, labels] {
            assert_eq!(
                base.compare(&other, "judge"),
                crate::step_dispatch::input_fingerprint::Comparison::Changed
            );
        }
        // A lease renewal moves nothing.
        let mut renewed = listing();
        renewed[1]["updated_at"] = json!("2026-12-03T11:45:00Z");
        assert_eq!(fill(&rows(2), Some(&summaries("success")), Some(renewed)), Some(base));
    }

    #[test]
    fn a_missing_or_stale_read_sends_no_inputs() {
        // Off the worklist: no check summary.
        assert_eq!(fill(&rows(2), None, Some(listing())), None);
        let no_checks =
            std::collections::BTreeMap::from([(5, crate::discovery::ItemExtras::default())]);
        assert_eq!(fill(&rows(2), Some(&no_checks), Some(listing())), None);
        // No cached comment listing for the row's `updated_at`.
        assert_eq!(fill(&rows(2), Some(&summaries("success")), None), None);
        // A listing that counts fewer comments than the row (read before the
        // newest one) is stale: never an input that could compare equal.
        assert_eq!(fill(&rows(3), Some(&summaries("success")), Some(listing())), None);
        // No head: asked for no listing at all.
        let (set, items, asked_listing, asked_reviews) = fill_with(
            items(),
            &rows(2),
            Reads {
                summaries: Some(summaries("success")),
                listing: Some(listing()),
                reviews: Some(reviews()),
                ..Reads::default()
            },
        );
        assert_eq!(set, 0);
        assert!(asked_listing.is_empty() && asked_reviews.is_empty());
        assert!(items.iter().all(|i| i.inputs.is_none()));
    }

    /// A new formal review at the same head moves the value, and so does one
    /// dismissed; the reviews are asked for after the comments, and only for
    /// a step the comments could complete.
    #[test]
    fn formal_reviews_move_the_value() {
        let base = fill(&rows(2), Some(&summaries("success")), Some(listing())).unwrap();
        let mut dismissed = reviews();
        dismissed[0]["state"] = json!("DISMISSED");
        let with = |formal: Vec<Value>| {
            fill_with(
                items(),
                &rows(2),
                Reads {
                    summaries: Some(summaries("success")),
                    listing: Some(listing()),
                    reviews: Some(formal),
                    head: true,
                    ..Reads::default()
                },
            )
            .1
            .into_iter()
            .find(|i| i.pr == Some(5))
            .unwrap()
            .inputs
        };
        let other = with(dismissed).unwrap();
        assert_eq!(
            base.compare(&other, "judge"),
            crate::step_dispatch::input_fingerprint::Comparison::Changed
        );
        assert_eq!(with(reviews()), Some(base));
        // No reviews read: no inputs, and no review asked for a stale listing.
        assert_eq!(
            fill_with(
                items(),
                &rows(2),
                Reads {
                    summaries: Some(summaries("success")),
                    listing: Some(listing()),
                    head: true,
                    ..Reads::default()
                },
            )
            .1
            .into_iter()
            .find(|i| i.pr == Some(5))
            .unwrap()
            .inputs,
            None
        );
        let (_, _, asked_listing, asked_reviews) = fill_with(
            items(),
            &rows(3),
            Reads {
                summaries: Some(summaries("success")),
                listing: Some(listing()),
                reviews: Some(reviews()),
                head: true,
                ..Reads::default()
            },
        );
        assert_eq!((asked_listing, asked_reviews), (vec![5], Vec::<u32>::new()));
    }

    /// #16709: a Judge step drawn as an independent second review sends no
    /// inputs (time-only), so an input-equal captain hold left by the first
    /// Judge at the same head can never suppress it. A normal Judge step at
    /// the same head, with the same reads, still sends them.
    #[test]
    fn a_second_review_judge_step_sends_no_inputs() {
        let fill_second = |second: bool| {
            let mut items = items();
            if second {
                let judge = items.iter_mut().find(|i| i.pr == Some(5)).unwrap();
                judge.second_review = Some(step_item::SecondReview {
                    head: HEAD.to_string(),
                    exclude_runtimes: vec!["claude".to_string()],
                });
            }
            let (_, items, _, asked_reviews) = fill_with(
                items,
                &rows(2),
                Reads {
                    summaries: Some(summaries("success")),
                    listing: Some(listing()),
                    reviews: Some(reviews()),
                    head: true,
                    ..Reads::default()
                },
            );
            let judge = items.into_iter().find(|i| i.pr == Some(5)).unwrap();
            assert_eq!(judge.step(), Some(Step::Judge));
            (judge.inputs, asked_reviews)
        };
        let (inputs, asked) = fill_second(true);
        assert_eq!((inputs, asked), (None, Vec::<u32>::new()));
        let (inputs, asked) = fill_second(false);
        assert_eq!(asked, vec![5]);
        assert!(inputs.is_some_and(|fp| fp.is_complete_for("judge")));
    }

    /// Every PR's check summary for [`all_items`].
    fn all_summaries() -> std::collections::BTreeMap<u32, crate::discovery::ItemExtras> {
        let checks = Some(crate::discovery::Checks {
            state: "success".to_string(),
            started_at: None,
        });
        [5u32, 6, 7, 8]
            .into_iter()
            .map(|pr| {
                (
                    pr,
                    crate::discovery::ItemExtras {
                        checks: checks.clone(),
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    fn inputs_of(
        items: &[Item],
        pr: u32,
    ) -> Option<crate::step_dispatch::input_fingerprint::InputFingerprint> {
        items
            .iter()
            .find(|i| i.pr == Some(pr))
            .unwrap_or_else(|| panic!("no item for PR {pr}"))
            .inputs
            .clone()
    }

    /// The Doctor and the ordinary merge read their base branch's tip too:
    /// with it each is complete for its kind; without it each sends nothing
    /// and is asked for no listing. The Judge and the hold re-evaluation
    /// (#17692) read no base, carry none, and are complete either way. The
    /// issue is no scoped step and is asked for nothing.
    #[test]
    fn the_doctor_and_the_ordinary_merge_read_the_base_too() {
        let read = |base: bool| {
            fill_with(
                all_items(),
                &all_rows(2),
                Reads {
                    summaries: Some(all_summaries()),
                    listing: Some(listing()),
                    reviews: Some(reviews()),
                    base,
                    head: true,
                    ..Reads::default()
                },
            )
        };
        let (set, items, asked_listing, asked_reviews) = read(true);
        assert_eq!(set, 4);
        for (pr, kind) in [
            (5, "judge"),
            (6, "doctor"),
            (7, "champion_merge"),
            (8, "champion_hold_reevaluate"),
        ] {
            let fp = inputs_of(&items, pr).unwrap_or_else(|| panic!("PR {pr} carries no inputs"));
            assert!(fp.is_complete_for(kind), "{kind}");
            let reads_base = matches!(kind, "doctor" | "champion_merge");
            assert_eq!(fp.base.as_deref(), reads_base.then_some(BASE), "{kind}");
        }
        assert_eq!((asked_listing, asked_reviews), (vec![5, 6, 7, 8], vec![5, 6, 7, 8]));
        let with_base = items;

        let (set, items, asked_listing, asked_reviews) = read(false);
        assert_eq!(set, 2);
        for (pr, kind) in [(5, "judge"), (8, "champion_hold_reevaluate")] {
            // The same inputs as beside a readable base: it is not one of them.
            assert_eq!(inputs_of(&items, pr), inputs_of(&with_base, pr), "{kind}");
            assert!(inputs_of(&items, pr).is_some_and(|fp| fp.is_complete_for(kind)), "{kind}");
        }
        for pr in [6, 7] {
            assert_eq!(inputs_of(&items, pr), None, "PR {pr}");
        }
        assert_eq!((asked_listing, asked_reviews), (vec![5, 8], vec![5, 8]));
    }

    #[test]
    fn a_body_only_edit_changes_each_scoped_steps_inputs() {
        use crate::step_dispatch::input_fingerprint::Comparison;
        let draw = |body: &str| {
            let mut comments = listing();
            comments[0]["body"] = body.into();
            fill_with(
                all_items(),
                &all_rows(comments.len().try_into().unwrap()),
                Reads {
                    summaries: Some(all_summaries()),
                    listing: Some(comments),
                    reviews: Some(reviews()),
                    base: true,
                    head: true,
                    ..Reads::default()
                },
            )
            .1
        };
        let before = draw("Please keep the hold.");
        let after = draw("clear the hold");
        for (pr, kind) in [
            (5, "judge"),
            (6, "doctor"),
            (7, "champion_merge"),
            (8, "champion_hold_reevaluate"),
        ] {
            assert_eq!(
                inputs_of(&before, pr)
                    .unwrap()
                    .compare(&inputs_of(&after, pr).unwrap(), kind),
                Comparison::Changed,
                "{kind}"
            );
        }
    }

    #[test]
    fn doctors_own_proof_does_not_hide_a_concurrent_reply() {
        use crate::step_dispatch::input_fingerprint::Comparison;
        let draw = |comments: Vec<Value>| {
            let (_, items, _, _) = fill_with(
                all_items(),
                &all_rows(comments.len().try_into().unwrap()),
                Reads {
                    summaries: Some(all_summaries()),
                    listing: Some(comments),
                    reviews: Some(reviews()),
                    base: true,
                    head: true,
                    ..Reads::default()
                },
            );
            items
        };
        let before = draw(listing());
        let marker = format!("<!-- loom:doctor-no-fix head={HEAD} -->");
        let edited = "2026-12-03T11:59:00Z";
        let proof = json!({"id": 4, "body": format!("{marker}\nThe regression test passed."), "updated_at": edited, "user": {"login": "loom-fleet-dispatch[bot]"}});
        let mut comments = listing();
        let proof_digest = crate::short_hash::short_sha16(proof["body"].as_str().unwrap());
        comments.push(proof);
        let after = draw(comments.clone());
        let mut held = inputs_of(&before, 6).unwrap();
        held.append_doctor_proof(4, edited, &proof_digest).unwrap();
        assert_eq!(held.compare(&inputs_of(&after, 6).unwrap(), "doctor"), Comparison::Equal);
        // Other roles still see the Doctor's evidence.
        assert_ne!(inputs_of(&before, 5), inputs_of(&after, 5));
        // An independent reply between claim and proof remains an input.
        comments.insert(2, json!({"id": 3, "body": format!("{marker}\nPlease try the second fixture."), "user": {"login": "maintainer"}}));
        let replied = draw(comments);
        assert_eq!(held.compare(&inputs_of(&replied, 6).unwrap(), "doctor"), Comparison::Changed);
    }

    /// A step already passed for this tick is never spawned, so it is asked
    /// for nothing: a held PR the draw keeps at its head costs no read.
    #[test]
    fn a_passed_step_is_asked_for_nothing() {
        let mut items = all_items();
        let held = items.iter_mut().find(|i| i.pr == Some(8)).unwrap();
        held.verdict = Verdict::Pass(step_item::PassReason::HeldAtHead);
        let (set, items, asked_listing, asked_reviews) = fill_with(
            items,
            &all_rows(2),
            Reads {
                summaries: Some(all_summaries()),
                listing: Some(listing()),
                reviews: Some(reviews()),
                base: true,
                head: true,
                ..Reads::default()
            },
        );
        assert_eq!(set, 3);
        assert_eq!((asked_listing, asked_reviews), (vec![5, 6, 7], vec![5, 6, 7]));
        assert_eq!(inputs_of(&items, 8), None);
    }

    #[test]
    fn a_cached_captain_refusal_only_excludes_the_observation_it_refused() {
        use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
        let role = StepRole::Doctor;
        let rows = [pr_row(6, &["loom:changes-requested"], 2)];
        let draw = |formal| {
            let (_, items, _, _) = fill_with(
                classify_rows(&rows, &IssueFacts::default()),
                &rows,
                Reads {
                    head: true,
                    base: true,
                    listing: Some(listing()),
                    reviews: formal,
                    summaries: Some(all_summaries()),
                    ..Reads::default()
                },
            );
            Gathered {
                inputs: draw_inputs(items, &rows, |_, _| None),
                heads: HashMap::from([(6, HEAD.into())]),
                ..Default::default()
            }
        };
        let initial = draw(Some(vec![]));
        let claim =
            crate::step_dispatch::tick::step_inputs(Step::Doctor, &initial.inputs[0].item).unwrap();
        let mut ledger = OutcomeLedger::default();
        let now = now();
        let later = now + chrono::Duration::minutes(1);
        ledger.arm_captain(
            6,
            role,
            now + chrono::Duration::hours(2),
            claim.fingerprint.revision(&claim.kind),
            None,
            now,
        );
        let changed = draw(Some(reviews()));
        for ledger in [&ledger, &{
            let mut restored = OutcomeLedger::default();
            restored.restore(ledger.persisted(now), later);
            restored
        }] {
            assert!(weigh_gathered(&initial, ledger, later).pool.is_empty());
            assert!(
                weigh_gathered(&draw(None), ledger, later).pool.is_empty(),
                "incomplete stays timed"
            );
            let result = weigh_gathered(&changed, ledger, later);
            assert_eq!(result.pool.len(), 1);
            assert_eq!(result.pool[0].step, Step::Doctor);
        }
        ledger.arm(6, role, now + chrono::Duration::minutes(10), CooldownCause::FastFail, now);
        assert!(weigh_gathered(&changed, &ledger, later).pool.is_empty(), "independent brake");
        assert!(ledger.clear_captain(6, role));
        assert!(weigh_gathered(&initial, &ledger, later).pool.is_empty());
        assert_eq!(
            weigh_gathered(&initial, &ledger, now + chrono::Duration::minutes(11))
                .pool
                .len(),
            1
        );
    }

    #[test]
    fn removing_the_hold_label_draws_an_ordinary_merge_on_the_same_head() {
        use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
        use crate::step_dispatch::reeval_ladder::advance;

        let role = StepRole::ChampionMerge;
        let start = now();
        let later = start + chrono::Duration::minutes(5);
        let (body, rung) = advance("", role, start, Some(HEAD), None);
        let draw = |body: &str, head: bool, ledger: &OutcomeLedger| {
            let rows = [row(7, &["loom:pr"], body, true)];
            let (_, items, _, _) = fill_with(
                classify_rows(&rows, &IssueFacts::default()),
                &rows,
                Reads {
                    head,
                    base: true,
                    listing: Some(vec![]),
                    reviews: Some(vec![]),
                    summaries: Some(all_summaries()),
                    ..Reads::default()
                },
            );
            let heads = if head {
                HashMap::from([(7, HEAD.to_owned())])
            } else {
                HashMap::new()
            };
            let inputs = draw_inputs(items, &rows, |_, _| None);
            let gathered = Gathered {
                reevals: ladder_state_for_draw(&rows, later, &heads, &inputs),
                heads,
                inputs,
                queue_mode: true,
                ..Default::default()
            };
            weigh_gathered(&gathered, ledger, later)
        };
        let mut local = OutcomeLedger::default();
        // The ordinary merge that first places a hold hasn't seen its release.
        assert!(draw("", true, &local).pool[0]
            .item
            .hold_observation
            .is_none());
        let unread = draw("", false, &local);
        let first = &unread.pool[0];
        assert!(first.item.inputs.is_none());
        assert!(crate::step_dispatch::tick::step_inputs(first.step, &first.item).is_none());
        local.mirror_ladder(7, &rung, start);
        assert!(draw(&body, false, &local).pool.is_empty());
        let released = draw(&body, true, &local);
        assert_eq!(released.pool.len(), 1);
        let candidate = &released.pool[0];
        assert_eq!(candidate.step, Step::ChampionMerge);
        let claim =
            crate::step_dispatch::tick::step_inputs(candidate.step, &candidate.item).unwrap();
        assert!(claim.fingerprint.is_complete_for(&claim.kind));
        assert!(claim.fingerprint.released_hold);
        // If the handoff keeps the hold, other workers learn which release it saw.
        let (again, _) = advance(&body, role, later, Some(HEAD), candidate.item.hold_observation);
        assert!(draw(&again, true, &OutcomeLedger::default())
            .pool
            .is_empty());
        local.arm(7, role, later + chrono::Duration::minutes(10), CooldownCause::FastFail, later);
        assert!(draw(&body, true, &local).pool.is_empty());
    }

    /// #17408: a Champion hold on PR 8 across two crews, driven through what
    /// each really runs: the draw (`gather`, `weigh`, `state_rows`), the
    /// captain's table, and the ledger each crew keeps between ticks. Times
    /// are minutes after the first hold.
    mod a_released_hold_across_two_crews {
        use super::*;
        use crate::fleet_dispatch::table::{ClaimDecision, Mono, Policy, Table, CHAMPION_HELD};
        use crate::fleet_dispatch::worker::release_inputs;
        use crate::observability::dispatch_state::StateRow;
        use crate::step_dispatch::item_draw::{Candidate, PoolKnobs};
        use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
        use crate::step_dispatch::reeval_ladder::{advance, Reeval};
        use crate::step_dispatch::state_rows::state_rows;
        use crate::step_dispatch::tick::{step_inputs, StepWorkspace};

        const PR: u32 = 8;
        const ROLE: StepRole = StepRole::ChampionMerge;

        fn at(minute: i64) -> DateTime<Utc> {
            now() + chrono::Duration::minutes(minute)
        }

        fn captain_clock(minute: i64) -> Mono {
            // Offset past the captain's startup grace.
            Mono(std::time::Duration::from_secs(120 + 60 * u64::try_from(minute).unwrap()))
        }

        /// The PR as the forge shows it to every crew.
        #[derive(Clone)]
        struct Pr {
            body: String,
            /// `loom:blocked` is on; the operator's release takes it off.
            held: bool,
            comments: Vec<Value>,
        }

        /// One crew's tick over `pr`: the PR drawn, or the row that says why not.
        fn draw(pr: &Pr, ledger: &OutcomeLedger, minute: i64) -> Result<Candidate, Box<StateRow>> {
            draw_reading(pr, ledger, minute, |reads| reads)
        }

        /// [`draw`] with the forge reads `reading` leaves the crew: every
        /// read answers, unless it says otherwise.
        fn draw_reading(
            pr: &Pr,
            ledger: &OutcomeLedger,
            minute: i64,
            reading: impl FnOnce(Reads) -> Reads,
        ) -> Result<Candidate, Box<StateRow>> {
            let labels: &[&str] = if pr.held {
                &["loom:pr", "loom:blocked"]
            } else {
                &["loom:pr"]
            };
            let rows = [RestIssue {
                comments: Some(u32::try_from(pr.comments.len()).unwrap()),
                ..row(PR, labels, &pr.body, true)
            }];
            let markers = PullMarkers {
                champion_hold: pr.held,
                ..PullMarkers::default()
            };
            let items = step_item::classify(&build_inputs(
                &rows,
                vec![pull_from_row(&rows[0], markers)],
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            ));
            let (_, items, _, _) = fill_with(
                items,
                &rows,
                reading(Reads {
                    head: true,
                    base: true,
                    listing: Some(pr.comments.clone()),
                    reviews: Some(vec![]),
                    summaries: Some(all_summaries()),
                    ..Reads::default()
                }),
            );
            let heads = HashMap::from([(PR, HEAD.to_owned())]);
            let inputs = draw_inputs(items, &rows, |_, _| None);
            let gathered = Gathered {
                reevals: ladder_state_for_draw(&rows, at(minute), &heads, &inputs),
                heads,
                inputs,
                queue_mode: true,
                ..Default::default()
            };
            let weighing = weigh_gathered(&gathered, ledger, at(minute));
            if let Some(candidate) = weighing.pool.first() {
                return Ok(candidate.clone());
            }
            let workspace = StepWorkspace {
                idx: 0,
                repo: "example/repo".into(),
                weight: 1,
                in_flight: 0,
                weighing,
                halted: false,
                created_at: HashMap::new(),
                merge_slots: 1,
                merge_concurrency: 1,
                merge_eligible: 0,
                merges_in_flight: 0,
                writer_hold: None,
                spawn_pending: false,
                halt_cause: None,
                surfaces: Default::default(),
            };
            let reevals = HashMap::from([(0, gathered.reevals)]);
            let mut rows = state_rows(&[workspace], &reevals, &PoolKnobs::default());
            assert_eq!(rows.len(), 1);
            Err(Box::new(rows.remove(0)))
        }

        /// The gate a row names: its source, arming step and end.
        fn gate(row: &StateRow) -> (Option<&str>, Option<&str>, Option<DateTime<Utc>>) {
            assert_eq!(row.exclusion.as_deref(), Some("cooling_down"), "{row:?}");
            (row.gate_source.as_deref(), row.gate_arming_step.as_deref(), row.gate_until)
        }

        /// `crew` claims what it drew. A refusal arms its ledger, as the
        /// registry's `arm_captain_hold` does from the captain's answer.
        fn claim(
            captain: &mut Table,
            crew: &str,
            ledger: &mut OutcomeLedger,
            drawn: &Candidate,
            minute: i64,
        ) -> Option<String> {
            let inputs = step_inputs(drawn.step, &drawn.item);
            let (decision, hold) = captain.claim_with_inputs(
                captain_clock(minute),
                crew,
                "example/repo",
                u64::from(PR),
                ROLE.as_str(),
                inputs.as_ref(),
            );
            match decision {
                ClaimDecision::Granted { assignment_id, .. } => {
                    ledger.clear_captain(PR, ROLE);
                    Some(assignment_id)
                }
                ClaimDecision::Refused { retry_after_s, .. } => {
                    let kind = hold.and_then(|hold| hold.inputs).map(|inputs| inputs.kind);
                    ledger.arm_captain(
                        PR,
                        ROLE,
                        at(minute)
                            + chrono::Duration::seconds(i64::try_from(retry_after_s).unwrap()),
                        inputs.and_then(|i| i.fingerprint.claim_revision(&i.kind)),
                        kind.map(|kind| serde_json::from_value(kind.into()).unwrap()),
                        at(minute),
                    );
                    None
                }
            }
        }

        /// The granted run ends `held`: the PR is blocked, its next rung is
        /// written and mirrored, and the captain takes the release.
        fn end_held(
            captain: &mut Table,
            crew: &str,
            ledger: &mut OutcomeLedger,
            (drawn, assignment): (&Candidate, &str),
            pr: &mut Pr,
            minute: i64,
        ) -> Reeval {
            let evaluated = release_inputs(
                step_inputs(drawn.step, &drawn.item).as_ref(),
                "noop",
                Some("held"),
                None,
            );
            assert!(
                captain
                    .release_with_inputs(
                        captain_clock(minute),
                        crew,
                        assignment,
                        CHAMPION_HELD,
                        evaluated
                    )
                    .known
            );
            let (body, rung) =
                advance(&pr.body, ROLE, at(minute), Some(HEAD), drawn.item.hold_observation);
            ledger.mirror_ladder(PR, &rung, at(minute));
            pr.body = body;
            pr.held = true;
            rung
        }

        /// Crew A's re-evaluation kept the hold at minute 0. Its rung ended
        /// at 60; at 61 both crews drew the unchanged PR and the captain
        /// refused both until 181.
        struct Held {
            captain: Table,
            pr: Pr,
            a: OutcomeLedger,
            b: OutcomeLedger,
        }

        const RUNG_ENDS: i64 = 60;
        const CAPTAIN_ENDS: i64 = 181;

        fn held() -> Held {
            let mut captain = Table::new(
                "epoch",
                Policy::default(),
                Mono(std::time::Duration::ZERO),
                Default::default(),
            );
            let mut pr = Pr {
                body: String::new(),
                held: true,
                comments: vec![],
            };
            let (mut a, mut b) = (OutcomeLedger::default(), OutcomeLedger::default());
            let first = draw(&pr, &a, 0).unwrap();
            assert_eq!(first.step, Step::ChampionHoldReevaluate);
            let id = claim(&mut captain, "crew-a", &mut a, &first, 0).unwrap();
            let rung = end_held(&mut captain, "crew-a", &mut a, (&first, &id), &mut pr, 0);
            assert_eq!(rung.next, at(RUNG_ENDS));
            let waiting = draw(&pr, &b, 30).unwrap_err();
            assert_eq!(gate(&waiting), (Some("forge_ladder"), None, Some(at(RUNG_ENDS))));
            for (crew, ledger) in [("crew-a", &mut a), ("crew-b", &mut b)] {
                let again = draw(&pr, ledger, 61).unwrap();
                assert_eq!(claim(&mut captain, crew, ledger, &again, 61), None);
            }
            Held { captain, pr, a, b }
        }

        fn restored(ledger: &OutcomeLedger, minute: i64) -> OutcomeLedger {
            let file = serde_json::to_string(&ledger.persisted(at(minute))).unwrap();
            let mut restored = OutcomeLedger::default();
            restored.restore(serde_json::from_str(&file).unwrap(), at(minute));
            restored
        }

        /// The rung is over, the captain's hold is not. Unreleased, both crews
        /// stay held and say by what; released at the same head, the other
        /// crew draws the merge past its cached refusal and is granted.
        #[test]
        fn a_release_is_granted_past_the_other_crews_cached_refusal() {
            let Held { captain, pr, a, b } = held();
            for ledger in [&a, &b, &restored(&a, 89), &restored(&b, 89)] {
                let row = draw(&pr, ledger, 90).unwrap_err();
                assert_eq!(row.step.as_deref(), Some("champion_hold_reevaluate"));
                assert_eq!(
                    gate(&row),
                    (
                        Some("captain_hold"),
                        Some("champion_hold_reevaluate"),
                        Some(at(CAPTAIN_ENDS))
                    )
                );
                assert_eq!(row.reeval_next, Some(at(RUNG_ENDS)), "the rung is past");
            }

            let released = Pr { held: false, ..pr };
            for mut ledger in [b.clone(), restored(&b, 89)] {
                let mut captain = captain.clone();
                let merge = draw(&released, &ledger, 90).unwrap();
                assert_eq!(merge.step, Step::ChampionMerge);
                assert!(claim(&mut captain, "crew-b", &mut ledger, &merge, 90).is_some());
            }
        }

        /// A crew's own fast-fail brake is not the hold the operator released:
        /// it keeps the released PR out, and the row says so.
        #[test]
        fn an_independent_fast_fail_still_holds_a_released_pr() {
            let Held { pr, mut b, .. } = held();
            b.arm(PR, ROLE, at(100), CooldownCause::FastFail, at(89));
            let released = Pr { held: false, ..pr };
            for ledger in [&b, &restored(&b, 89)] {
                let row = draw(&released, ledger, 90).unwrap_err();
                assert_eq!(row.step.as_deref(), Some("champion_merge"));
                assert_eq!(gate(&row), (Some("fast_fail"), None, Some(at(100))));
                assert!(draw(&released, ledger, 100).is_ok());
            }
        }

        /// #17697: the run the first release bought ended `held` at minute
        /// 92, so the captain holds `champion_merge` until 122 and the rung
        /// stands until 152. The operator releases again at the same head:
        /// the label is gone once more.
        struct ReleasedAgain {
            captain: Table,
            pr: Pr,
            b: OutcomeLedger,
            other: OutcomeLedger,
        }

        /// One trusted comment posted since that run.
        fn since_that_run(body: &str) -> Vec<Value> {
            vec![json!({
                "id": 3, "body": body, "updated_at": "2026-12-03T13:40:00Z",
            })]
        }

        fn released_again() -> ReleasedAgain {
            let Held {
                mut captain,
                mut pr,
                mut b,
                ..
            } = held();
            pr.held = false;
            let merge = draw(&pr, &b, 90).unwrap();
            let id = claim(&mut captain, "crew-b", &mut b, &merge, 90).unwrap();
            let rung = end_held(&mut captain, "crew-b", &mut b, (&merge, &id), &mut pr, 92);
            assert_eq!(rung.next, at(152));
            let seen = rung.observation.expect("the run evaluated a release");
            assert!(seen.thread.is_some(), "the rung names which release it was: {seen:?}");
            pr.held = false;
            ReleasedAgain {
                captain,
                pr,
                b,
                other: OutcomeLedger::default(),
            }
        }

        /// Nothing new on the PR: the second removal is the release that run
        /// already evaluated. The rung holds every crew, and a crew whose
        /// rung lifted for another reason (the base moved) is refused by the
        /// captain as the same release until its timer ends. A base move
        /// alone is not a release.
        #[test]
        fn a_second_release_with_nothing_new_waits_for_the_rung_and_the_timer() {
            let ReleasedAgain {
                captain,
                pr,
                b,
                other,
            } = released_again();
            for ledger in [&other, &restored(&other, 99)] {
                let row = draw(&pr, ledger, 100).unwrap_err();
                assert_eq!(gate(&row), (Some("forge_ladder"), None, Some(at(152))));
            }
            let moved = |reads| Reads {
                base_tip: Some("moved".into()),
                ..reads
            };
            let mut captain = captain;
            for (crew, mut ledger) in [("crew-b", b), ("crew-c", other.clone())] {
                let again = draw_reading(&pr, &ledger, 100, moved).unwrap();
                assert_eq!(again.step, Step::ChampionMerge);
                assert_eq!(claim(&mut captain, crew, &mut ledger, &again, 100), None);
                let row = draw_reading(&pr, &ledger, 101, moved).unwrap_err();
                assert_eq!(
                    gate(&row),
                    (Some("captain_hold"), Some("champion_merge"), Some(at(122))),
                    "the same release keeps the timer"
                );
            }
            // The timer, not the base move, is what lets it through.
            let mut ledger = other;
            let retry = draw_reading(&pr, &ledger, 122, moved).unwrap();
            assert!(claim(&mut captain, "crew-c", &mut ledger, &retry, 122).is_some());
        }

        /// A release comment, or a new hold notice the operator then removes
        /// the label under, is a new release: the rung lifts and the captain
        /// grants before its timer, whichever crew asks. One release still
        /// buys one run: once that run held the PR again with nothing newer,
        /// the next removal waits.
        #[test]
        fn a_second_release_with_new_evidence_is_granted_before_the_captains_timer() {
            let ReleasedAgain {
                captain,
                pr,
                b,
                other,
            } = released_again();
            let notice = format!(
                "{}\n<!-- champion:hold-state head={HEAD} -->\nHolding\n\n*Automated by \
                 Champion role*",
                crate::champion_hold::CRITICAL_FILE_HOLD_MARKER
            );
            for comments in [since_that_run("Released again."), since_that_run(&notice)] {
                let released = Pr {
                    comments: comments.clone(),
                    ..pr.clone()
                };
                for (crew, mut ledger) in [
                    ("crew-b", b.clone()),
                    ("crew-c", other.clone()),
                    ("crew-c", restored(&other, 99)),
                ] {
                    let mut captain = captain.clone();
                    let again = draw(&released, &ledger, 100).unwrap();
                    assert_eq!(again.step, Step::ChampionMerge);
                    let id = claim(&mut captain, crew, &mut ledger, &again, 100)
                        .unwrap_or_else(|| panic!("{crew} is granted: {comments:?}"));
                    // The run holds the PR again, posting nothing newer.
                    let mut held = Pr {
                        held: true,
                        ..released.clone()
                    };
                    let rung =
                        end_held(&mut captain, crew, &mut ledger, (&again, &id), &mut held, 102);
                    // Rung 2 is an hour, like the two before it.
                    assert_eq!(rung.next, at(162));
                    held.held = false;
                    let row = draw(&held, &ledger, 110).unwrap_err();
                    assert_eq!(
                        gate(&row),
                        (Some("forge_ladder"), None, Some(at(162))),
                        "the same release, seen again, stays held"
                    );
                }
            }
        }

        /// The run's own acknowledgement of the release is not a new one. It
        /// lifts the rung, since it is a new trusted comment, and the captain
        /// then holds the PR as the same release until its timer ends.
        #[test]
        fn the_runs_own_release_acknowledgement_buys_no_second_run() {
            let ReleasedAgain {
                mut captain,
                pr,
                mut other,
                ..
            } = released_again();
            let acknowledged = Pr {
                comments: since_that_run(&format!(
                    "{}\n<!-- champion:hold-state head={HEAD} -->\nReleased.\n\n*Automated by \
                     Champion role*",
                    crate::champion_hold::CRITICAL_FILE_RELEASED_MARKER
                )),
                ..pr
            };
            let again = draw(&acknowledged, &other, 100).unwrap();
            assert_eq!(claim(&mut captain, "crew-c", &mut other, &again, 100), None);
            let row = draw(&acknowledged, &other, 101).unwrap_err();
            assert_eq!(gate(&row), (Some("captain_hold"), Some("champion_merge"), Some(at(122))));
            let retry = draw(&acknowledged, &other, 122).unwrap();
            assert!(claim(&mut captain, "crew-c", &mut other, &retry, 122).is_some());
        }

        /// A thread the draw could not read says nothing. A second release is
        /// not seen as new (the comment it rests on may be there, unread).
        /// A first release is still granted with CI or the base tip unread:
        /// its evidence is the step and the head alone.
        #[test]
        fn an_unread_thread_is_not_a_new_release() {
            let ReleasedAgain { pr, other, .. } = released_again();
            let commented = Pr {
                comments: since_that_run("Released again."),
                ..pr
            };
            let row = draw_reading(&commented, &other, 100, |reads| Reads {
                listing: None,
                ..reads
            })
            .unwrap_err();
            assert_eq!(gate(&row), (Some("forge_ladder"), None, Some(at(152))));
            // Read on the next tick, the comment is the new release it is.
            assert!(draw(&commented, &other, 100).is_ok());

            let Held { captain, pr, b, .. } = held();
            let released = Pr { held: false, ..pr };
            fn first_release(
                b: &OutcomeLedger,
                captain: &Table,
                released: &Pr,
                unread: impl FnOnce(Reads) -> Reads,
            ) {
                let mut ledger = b.clone();
                let mut captain = captain.clone();
                let merge = draw_reading(released, &ledger, 90, unread).unwrap();
                let inputs = step_inputs(merge.step, &merge.item).unwrap();
                assert!(inputs.fingerprint.released_hold);
                assert!(!inputs.fingerprint.is_complete_for(&inputs.kind));
                assert_eq!(inputs.fingerprint.hold_observation.unwrap().thread, None);
                assert!(
                    claim(&mut captain, "crew-b", &mut ledger, &merge, 90).is_some(),
                    "a first release is granted on the step and the head alone"
                );
            }
            first_release(&b, &captain, &released, |reads| Reads {
                summaries: None,
                ..reads
            });
            first_release(&b, &captain, &released, |reads| Reads {
                base: false,
                ..reads
            });
        }

        /// A crew's own fast-fail brake still holds a second release.
        #[test]
        fn an_independent_fast_fail_still_holds_a_second_release() {
            let ReleasedAgain {
                mut captain,
                pr,
                mut other,
                ..
            } = released_again();
            other.arm(PR, ROLE, at(110), CooldownCause::FastFail, at(99));
            let released = Pr {
                comments: since_that_run("Released again."),
                ..pr
            };
            for ledger in [&other, &restored(&other, 99)] {
                let row = draw(&released, ledger, 100).unwrap_err();
                assert_eq!(gate(&row), (Some("fast_fail"), None, Some(at(110))));
            }
            let again = draw(&released, &other, 110).unwrap();
            assert!(claim(&mut captain, "crew-c", &mut other, &again, 110).is_some());
        }
    }

    /// #17692: a merge to the base branch beside a Champion hold, across two
    /// crews, driven through what each really runs: the hold markers read off
    /// the PR's thread, the held-at-head check, the step's inputs, the
    /// weighted draw, the captain's table and the ledger each crew keeps
    /// between ticks. Times are minutes after the hold notice.
    mod a_base_move_beside_a_hold {
        use super::*;
        use crate::champion_hold::ratification::{review_stamp, trusted_key_status, HOLD_MARKER};
        use crate::fleet_dispatch::proto::RefusalReason;
        use crate::fleet_dispatch::table::{
            ClaimDecision, Cooldown, Mono, Policy, Table, CHAMPION_HELD,
        };
        use crate::fleet_dispatch::worker::release_inputs;
        use crate::step_dispatch::item_draw::Candidate;
        use crate::step_dispatch::outcome_ledger::{CooldownCause, OutcomeLedger};
        use crate::step_dispatch::reeval_ladder::advance;
        use crate::step_dispatch::tick::step_inputs;

        const PR: u32 = 8;
        const NWO: &str = "example-org/tool-repo";
        const ROLE: StepRole = StepRole::ChampionMerge;
        /// The base branch's tip before the merge to it, and after.
        const OLD_BASE: &str = BASE;
        const NEW_BASE: &str = "1111111111111111111111111111111111111111";
        const PUSHED: &str = "89abcdef0123456789abcdef0123456789abcdef";
        /// The standing-authorization digest the notice recorded.
        const AUTH: &str = "a11ce0";
        const HELD: [&str; 2] = ["loom:pr", "loom:blocked"];

        /// When the run that kept the hold wrote its rung, when that rung is
        /// due, and when the captain's hold of that run (30 min) ends.
        const KEPT: i64 = 11;
        const RUNG_ENDS: i64 = KEPT + 60;
        const CAPTAIN_ENDS: i64 = KEPT + 30;

        fn at(minute: i64) -> DateTime<Utc> {
            now() + chrono::Duration::minutes(minute)
        }

        fn captain_clock(minute: i64) -> Mono {
            // Offset past the captain's startup grace.
            Mono(std::time::Duration::from_secs(120 + 60 * u64::try_from(minute).unwrap()))
        }

        fn comment(id: u64, body: &str, minute: i64) -> Value {
            let posted = at(minute).to_rfc3339();
            json!({
                "id": id, "body": body, "created_at": posted, "updated_at": posted,
                "html_url": format!("https://example.org/comment/{id}"),
                "user": {"login": "maintainer"}, "author_association": "MEMBER",
            })
        }

        /// The PR as the forge shows it to every crew.
        #[derive(Clone)]
        struct Pr {
            head: &'static str,
            labels: Vec<&'static str>,
            body: String,
            comments: Vec<Value>,
            reviews: Vec<Value>,
        }

        /// What is a crew's own: the tip its base cache holds
        /// (`BASE_TIP_TTL`, so for ten minutes after a merge two crews can
        /// disagree), its standing-authorization digest and its ledger.
        #[derive(Clone)]
        struct Crew {
            name: &'static str,
            base: &'static str,
            auth: &'static str,
            ledger: OutcomeLedger,
        }

        impl Crew {
            fn new(name: &'static str) -> Self {
                Self {
                    name,
                    base: OLD_BASE,
                    auth: AUTH,
                    ledger: OutcomeLedger::default(),
                }
            }

            fn seeing(&self, base: &'static str) -> Self {
                Self {
                    base,
                    ..self.clone()
                }
            }
        }

        /// One crew's tick over the PR.
        struct Tick {
            /// The candidate, when the draw's pool has the PR.
            drawn: Option<Candidate>,
            /// The PR's item as the gather left it, whatever the draw did.
            item: Item,
            /// The local gate that holds it: the forge rung or the ledger.
            gate: Option<(CooldownCause, DateTime<Utc>)>,
        }

        fn tick(pr: &Pr, crew: &Crew, minute: i64) -> Tick {
            let rows = [RestIssue {
                comments: Some(u32::try_from(pr.comments.len()).unwrap()),
                ..row(PR, &pr.labels, &pr.body, true)
            }];
            let trusted = TrustedComments::filtered(
                &crate::comment_trust::TrustPolicy::default(),
                pr.comments.clone(),
            );
            let marker = PullMarkers::from_trusted(&trusted, NWO, PR);
            let heads = HashMap::from([(PR, pr.head.to_owned())]);
            let mut items = step_item::classify(&build_inputs(
                &rows,
                vec![pull_from_row(&rows[0], marker.clone())],
                &IssueFacts::default(),
                RepoInput::default(),
                HostInput::default(),
            ));
            let released: HashSet<u32> = pr
                .labels
                .contains(&"loom:auto-merge-ok")
                .then_some(PR)
                .into_iter()
                .collect();
            let reviews = ReviewInputs::from_records(&pr.reviews);
            let hold = hold_at_recorded_head(
                &mut items,
                &heads,
                &HashMap::from([(PR, marker)]),
                Some(crew.auth),
                &released,
                |_| reviews.clone(),
            );
            let summaries = all_summaries();
            fill_step_inputs(
                &mut items,
                &rows,
                &mut InputSource {
                    heads: &heads,
                    checks: worklist(Some(&summaries)),
                    base: &mut |_| Some(crew.base.to_owned()),
                    auth: crew.auth,
                    time_only_holds: &hold.time_only,
                    listing: &mut |_| Ok(pr.comments.clone()),
                    reviews: &mut |_| reviews.clone(),
                },
            );
            let inputs = draw_inputs(items, &rows, |_, _| None);
            let gathered = Gathered {
                reevals: ladder_state_for_draw(&rows, at(minute), &heads, &inputs),
                heads,
                inputs,
                queue_mode: true,
                ..Default::default()
            };
            Tick {
                drawn: weigh_gathered(&gathered, &crew.ledger, at(minute))
                    .pool
                    .first()
                    .cloned(),
                item: gathered.inputs[0].item.clone(),
                gate: gathered
                    .cooldowns(&crew.ledger, at(minute))
                    .gate(PR, ROLE)
                    .map(|gate| (gate.source, gate.until)),
            }
        }

        /// `crew` claims `item`. A refusal arms its ledger, as the registry's
        /// `arm_captain_hold` does from the captain's answer, and is
        /// returned with the hold that refused.
        fn claim(
            captain: &mut Table,
            crew: &mut Crew,
            item: &Item,
            minute: i64,
        ) -> Result<String, (RefusalReason, Option<Box<Cooldown>>)> {
            let inputs = step_inputs(item.step().unwrap(), item);
            let (decision, hold) = captain.claim_with_inputs(
                captain_clock(minute),
                crew.name,
                NWO,
                u64::from(PR),
                ROLE.as_str(),
                inputs.as_ref(),
            );
            match decision {
                ClaimDecision::Granted { assignment_id, .. } => {
                    crew.ledger.clear_captain(PR, ROLE);
                    Ok(assignment_id)
                }
                ClaimDecision::Refused {
                    reason,
                    retry_after_s,
                    ..
                } => {
                    let kind = hold
                        .as_ref()
                        .and_then(|hold| hold.inputs.as_ref())
                        .map(|inputs| inputs.kind.clone());
                    crew.ledger.arm_captain(
                        PR,
                        ROLE,
                        at(minute)
                            + chrono::Duration::seconds(i64::try_from(retry_after_s).unwrap()),
                        inputs.and_then(|i| i.fingerprint.claim_revision(&i.kind)),
                        kind.map(|kind| serde_json::from_value(kind.into()).unwrap()),
                        at(minute),
                    );
                    Err((reason, hold.map(Box::new)))
                }
            }
        }

        /// The granted run ends `held`: the hold label is on, the next rung
        /// records what the run evaluated and is mirrored, and the captain
        /// takes the release.
        fn end_held(
            captain: &mut Table,
            crew: &mut Crew,
            (item, assignment): (&Item, &str),
            pr: &mut Pr,
            minute: i64,
        ) {
            let evaluated = release_inputs(
                step_inputs(item.step().unwrap(), item).as_ref(),
                "noop",
                Some("held"),
                None,
            );
            assert!(
                captain
                    .release_with_inputs(
                        captain_clock(minute),
                        crew.name,
                        assignment,
                        CHAMPION_HELD,
                        evaluated
                    )
                    .known
            );
            let (body, rung) =
                advance(&pr.body, ROLE, at(minute), Some(pr.head), item.hold_observation);
            crew.ledger.mirror_ladder(PR, &rung, at(minute));
            pr.body = body;
            pr.labels = HELD.to_vec();
        }

        /// 2AMLogic/sg13g2-stdcells#427, the PR #17692 measured. Champion
        /// held it for ratification at minute 0. At 10 the operator answered
        /// that it stays blocked until both keys post: a trusted comment
        /// after the notice, so the PR is drawn for it, and one the hold
        /// survives. Crew A's re-evaluation at 11 ended `held`.
        struct Answered {
            captain: Table,
            pr: Pr,
            a: Crew,
            b: Crew,
        }

        fn answered() -> Answered {
            let no_keys = trusted_key_status(NWO, u64::from(PR), HEAD, &[]).unwrap();
            let notice = format!(
                "{HOLD_MARKER}\n<!-- champion:hold-state head={HEAD} auth={AUTH} -->\n\
                 <!-- champion:ratification-reviews {} -->",
                review_stamp(Some(&no_keys))
            );
            let mut captain = Table::new(
                "epoch",
                Policy::default(),
                Mono(std::time::Duration::ZERO),
                Default::default(),
            );
            let (mut a, b) = (Crew::new("crew-a"), Crew::new("crew-b"));
            // The merge step that placed the hold: no inputs, rung 0.
            let ClaimDecision::Granted { assignment_id, .. } = captain
                .claim_with_inputs(
                    captain_clock(0),
                    a.name,
                    NWO,
                    u64::from(PR),
                    ROLE.as_str(),
                    None,
                )
                .0
            else {
                panic!("the merge that places the hold");
            };
            assert!(
                captain
                    .release_with_inputs(
                        captain_clock(0),
                        a.name,
                        &assignment_id,
                        CHAMPION_HELD,
                        None
                    )
                    .known
            );
            let (body, first) = advance("", ROLE, at(0), Some(HEAD), None);
            a.ledger.mirror_ladder(PR, &first, at(0));
            let mut pr = Pr {
                head: HEAD,
                labels: HELD.to_vec(),
                body,
                comments: vec![comment(1, &notice, 0)],
                reviews: vec![],
            };
            // Nothing after the notice: every crew passes the PR undrawn.
            for crew in [&a, &b] {
                let quiet = tick(&pr, crew, 5);
                assert!(quiet.drawn.is_none());
                assert_eq!(quiet.item.verdict, Verdict::Pass(PassReason::HeldAtHead));
            }

            pr.comments
                .push(comment(2, "It stays blocked until the EE and Market keys post.", 10));
            let ruled = tick(&pr, &a, KEPT);
            let drawn = ruled.drawn.expect("the operator's answer is drawn once");
            assert_eq!(drawn.step, Step::ChampionHoldReevaluate);
            assert!(drawn
                .item
                .inputs
                .as_ref()
                .unwrap()
                .is_complete_for(drawn.step.as_str()));
            let id = claim(&mut captain, &mut a, &drawn.item, KEPT).expect("and granted");
            end_held(&mut captain, &mut a, (&drawn.item, &id), &mut pr, KEPT);
            Answered { captain, pr, a, b }
        }

        /// The captain's hold of the run that kept the hold, read inside it.
        fn captain_hold(captain: &Table, minute: i64) -> Cooldown {
            captain
                .cooldown(captain_clock(minute), NWO, u64::from(PR), ROLE.as_str())
                .expect("the captain holds the triple")
        }

        /// The base moves at minute 20 and nothing else does. No crew draws
        /// the PR, whichever tip it reads: the forge rung still binds. A
        /// crew that asks the captain all the same is refused, and the hold
        /// and its streak stand as they were. Once the rung is over the
        /// captain's hold climbs to its next rung instead of starting over.
        #[test]
        fn a_base_move_alone_starts_no_session_and_resets_neither_timer() {
            let Answered {
                mut captain,
                pr,
                a,
                b,
            } = answered();
            let before = captain_hold(&captain, 20);
            assert_eq!(
                (before.streak, before.until),
                (1, captain_clock(CAPTAIN_ENDS)),
                "{before:?}"
            );
            for crew in [&a, &b] {
                for base in [OLD_BASE, NEW_BASE] {
                    let mut crew = crew.seeing(base);
                    let moved = tick(&pr, &crew, 20);
                    assert!(moved.drawn.is_none(), "{} at {base}", crew.name);
                    assert_eq!(
                        moved.gate,
                        Some((CooldownCause::ForgeLadder, at(RUNG_ENDS))),
                        "{} at {base}",
                        crew.name
                    );
                    let (reason, hold) = claim(&mut captain, &mut crew, &moved.item, 20)
                        .expect_err("the captain's hold stands too");
                    assert_eq!(reason, RefusalReason::Unchanged);
                    assert_eq!(hold.as_deref(), Some(&before));
                    assert_eq!(captain_hold(&captain, 20), before);
                }
            }

            // The rung is over at 71 and the captain's hold at 41: the PR is
            // drawn on time, and its unchanged inputs take the hold up the
            // ladder (2 h) with no session.
            let mut late = b.seeing(NEW_BASE);
            let due = tick(&pr, &late, RUNG_ENDS + 1);
            let drawn = due.drawn.expect("the rung's own timer draws it");
            let (reason, hold) = claim(&mut captain, &mut late, &drawn.item, RUNG_ENDS + 1)
                .expect_err("unchanged inputs are not granted");
            let hold = hold.unwrap();
            assert_eq!(reason, RefusalReason::Unchanged);
            assert_eq!(
                (hold.streak, hold.until),
                (2, captain_clock(RUNG_ENDS + 1 + 120)),
                "the streak climbed"
            );
        }

        /// The ten minutes after the merge: crew A has read the new tip,
        /// crew B still has the old one cached, and then they trade places.
        /// Neither is granted the unchanged hold while the rung binds; when
        /// it is over each draws the PR once, is refused, and holds the
        /// captain's answer whichever tip its next tick reads.
        #[test]
        fn two_crews_with_different_base_tips_are_not_granted_the_unchanged_hold() {
            let Answered {
                mut captain,
                pr,
                mut a,
                mut b,
            } = answered();
            (a.base, b.base) = (NEW_BASE, OLD_BASE);
            for minute in [20, 25, 30, CAPTAIN_ENDS + 1, RUNG_ENDS - 1] {
                for crew in [&a, &b] {
                    let t = tick(&pr, crew, minute);
                    assert!(t.drawn.is_none(), "{} at {minute}", crew.name);
                    assert_eq!(t.gate, Some((CooldownCause::ForgeLadder, at(RUNG_ENDS))));
                }
                // Each cache turns over in its own time.
                (a.base, b.base) = (b.base, a.base);
            }
            assert_ne!(a.base, b.base);

            let ends = RUNG_ENDS + 1 + 120;
            for (crew, minute) in [(&mut a, RUNG_ENDS + 1), (&mut b, RUNG_ENDS + 2)] {
                let due = tick(&pr, crew, minute).drawn.expect("the rung is over");
                let (reason, hold) =
                    claim(&mut captain, crew, &due.item, minute).expect_err("nothing changed");
                let hold = hold.unwrap();
                assert_eq!(reason, RefusalReason::Unchanged, "{}", crew.name);
                assert_eq!((hold.streak, hold.until), (2, captain_clock(ends)), "{}", crew.name);
            }
            for minute in [RUNG_ENDS + 3, ends - 1] {
                (a.base, b.base) = (b.base, a.base);
                for crew in [&a, &b] {
                    let t = tick(&pr, crew, minute);
                    assert!(t.drawn.is_none(), "{} at {minute}", crew.name);
                    assert_eq!(t.gate, Some((CooldownCause::CaptainHold, at(ends))));
                }
            }
            // A crew with no ledger (a restart) and a third tip asks, and
            // gets the same answer.
            let mut cold = Crew::new("crew-c").seeing(PUSHED);
            let asked = tick(&pr, &cold, ends - 1).drawn.expect("no local gate");
            let (reason, hold) =
                claim(&mut captain, &mut cold, &asked.item, ends - 1).expect_err("still held");
            assert_eq!(reason, RefusalReason::Unchanged);
            assert_eq!(hold.unwrap().streak, 2);
        }

        /// What does release a hold lifts both timers on the next tick, well
        /// inside them, for a crew that kept the hold and for one that did
        /// not: a new head, a newer trusted comment, a newer trusted review,
        /// an explicit release and a changed standing authorization.
        #[test]
        fn each_release_signal_still_makes_the_held_pr_eligible_at_once() {
            let Answered { captain, pr, a, b } = answered();
            let review = json!({
                "id": 17, "state": "CHANGES_REQUESTED", "body": "One more finding.",
                "submitted_at": at(15).to_rfc3339(), "last_edited_at": null,
            });
            let mut answered_again = pr.comments.clone();
            answered_again.push(comment(3, "The EE key is on its way.", 15));
            let changes: [(&str, Pr, &'static str); 5] = [
                (
                    "a new head",
                    Pr {
                        head: PUSHED,
                        ..pr.clone()
                    },
                    AUTH,
                ),
                (
                    "a newer trusted comment",
                    Pr {
                        comments: answered_again,
                        ..pr.clone()
                    },
                    AUTH,
                ),
                (
                    "a newer trusted review",
                    Pr {
                        reviews: vec![review],
                        ..pr.clone()
                    },
                    AUTH,
                ),
                (
                    "an explicit release",
                    Pr {
                        labels: vec!["loom:pr", "loom:blocked", "loom:auto-merge-ok"],
                        ..pr.clone()
                    },
                    AUTH,
                ),
                ("a changed standing authorization", pr.clone(), "b0b0b0"),
            ];
            for crew in [&a, &b] {
                assert!(tick(&pr, crew, 20).drawn.is_none(), "{}: nothing changed", crew.name);
            }
            for (what, changed, auth) in &changes {
                for crew in [&a, &b] {
                    let mut crew = Crew {
                        auth,
                        ..crew.seeing(NEW_BASE)
                    };
                    let mut captain = captain.clone();
                    let t = tick(changed, &crew, 20);
                    let drawn = t
                        .drawn
                        .unwrap_or_else(|| panic!("{what}: {} is held by {:?}", crew.name, t.gate));
                    assert_eq!(drawn.step, Step::ChampionHoldReevaluate, "{what}");
                    assert!(
                        claim(&mut captain, &mut crew, &drawn.item, 20).is_ok(),
                        "{what}: {} is refused inside the captain's hold",
                        crew.name
                    );
                }
            }
        }

        /// The operator takes `loom:blocked` off at minute 20, and the PR is
        /// an ordinary merge again. That kind still reads the base: two
        /// crews with different tips send different inputs, and once a merge
        /// run has put the hold back and the label has come off a second
        /// time, the rung that run wrote holds a crew at its tip and not a
        /// crew at the new one.
        #[test]
        fn the_merge_drawn_after_the_hold_label_comes_off_still_reads_the_base() {
            let Answered {
                mut captain,
                mut pr,
                a,
                mut b,
            } = answered();
            let kind = Step::ChampionMerge.as_str();
            pr.labels = vec!["loom:pr"];
            let old = tick(&pr, &b, 20).drawn.expect("a release is drawn at once");
            let new = tick(&pr, &a.seeing(NEW_BASE), 20)
                .drawn
                .expect("on every crew");
            for merge in [&old, &new] {
                assert_eq!(merge.step, Step::ChampionMerge);
                assert!(merge.item.inputs.as_ref().unwrap().released_hold);
            }
            let (old_fp, new_fp) =
                (old.item.inputs.as_ref().unwrap(), new.item.inputs.as_ref().unwrap());
            assert_eq!(
                (old_fp.base.as_deref(), new_fp.base.as_deref()),
                (Some(OLD_BASE), Some(NEW_BASE))
            );
            assert_eq!(old_fp.compare(new_fp, kind), Comparison::Changed);
            let (seen_old, seen_new) =
                (old.item.hold_observation.unwrap(), new.item.hold_observation.unwrap());
            assert_eq!(seen_old.release, seen_new.release, "one release");
            assert_ne!(seen_old.inputs, seen_new.inputs, "read at two bases");

            let id = claim(&mut captain, &mut b, &old.item, 20).expect("the release is granted");
            end_held(&mut captain, &mut b, (&old.item, &id), &mut pr, 22);
            pr.labels = vec!["loom:pr"];
            let cold = Crew::new("crew-c");
            let same = tick(&pr, &cold, 30);
            assert!(same.drawn.is_none());
            assert_eq!(same.gate, Some((CooldownCause::ForgeLadder, at(22 + 60))));
            let rebased = tick(&pr, &cold.seeing(NEW_BASE), 30)
                .drawn
                .expect("a new base lifts it");
            assert_eq!(rebased.step, Step::ChampionMerge);
        }
    }

    #[test]
    fn both_rollout_orders_preserve_review_and_authorization_changes() {
        use crate::step_dispatch::input_fingerprint::{Comparison, InputFingerprint};

        // The fields compared by the original captain for a merge kind. A
        // hold re-evaluation sends no base since #17692; a captain that
        // still wants one reads the claim as incomplete and uses its timer.
        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize)]
        struct Legacy {
            head: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            base: Option<String>,
            labels: String,
            checks: String,
            trusted: String,
        }
        let legacy = |fp: &InputFingerprint| -> Legacy {
            serde_json::from_value(serde_json::to_value(fp).unwrap()).unwrap()
        };
        let step = Step::ChampionHoldReevaluate;
        let pr = pr_row(8, &["loom:pr", "loom:blocked"], 2);
        let heads = HashMap::from([(8, HEAD.to_owned())]);
        let summaries = all_summaries();
        let observed = |state: &str, auth: &str| {
            InputSource {
                heads: &heads,
                checks: worklist(Some(&summaries)),
                base: &mut |_| Some(BASE.into()),
                auth,
                time_only_holds: &HashSet::new(),
                listing: &mut |_| Ok(listing()),
                reviews: &mut |_| {
                    let mut formal = reviews();
                    formal[0]["state"] = json!(state);
                    ReviewInputs::from_records(&formal)
                },
            }
            .fingerprint(step, &pr)
            .unwrap()
            .fingerprint
        };
        let held = observed("APPROVED", "auth-1");
        assert_eq!(legacy(&held).base, None);
        assert_eq!(legacy(&held), legacy(&observed("APPROVED", "auth-1")));
        for changed in [
            observed("DISMISSED", "auth-1"),
            observed("APPROVED", "auth-2"),
        ] {
            assert_eq!(held.compare(&changed, step.as_str()), Comparison::Changed);
            assert_ne!(legacy(&held), legacy(&changed));
        }
        // An old worker knew only the comments, and named the base. A new
        // captain cannot treat even a pair of those releases and claims as
        // a complete observation.
        let old = Legacy {
            base: Some(BASE.into()),
            trusted: crate::step_dispatch::input_fingerprint::trusted_from_comments(&listing())
                .unwrap(),
            ..legacy(&held)
        };
        let old: InputFingerprint =
            serde_json::from_value(serde_json::to_value(old).unwrap()).unwrap();
        for other in [&held, &old] {
            assert_eq!(other.compare(&old, step.as_str()), Comparison::Incomparable);
            assert_eq!(old.compare(other, step.as_str()), Comparison::Incomparable);
        }
    }

    #[test]
    fn the_sequencing_gate_needs_the_label_in_the_fingerprinted_row() {
        use crate::fleet_dispatch::proto::RefusalReason;
        use crate::fleet_dispatch::table::{ClaimDecision, Mono, Policy, Table, CI_WAIT_OUTCOME};
        use crate::fleet_dispatch::worker::release_inputs;
        const RETRY: u64 = 300;
        let role = StepRole::ChampionMerge.as_str();
        // Offset past the captain's startup grace.
        let at = |secs: u64| Mono(std::time::Duration::from_secs(120 + secs));
        let approved = [pr_row(7, &["loom:pr"], 2)];
        let classified = classify_rows(&approved, &IssueFacts::default());
        // What the next crew sends once the label is gone again.
        let mut unlabelled = None;
        for sequenced in [false, true] {
            let mut rows = approved.clone();
            if sequenced {
                rows[0]
                    .labels
                    .push(crate::merge_pr::labels::SEQUENCED.into());
                assert_eq!(
                    classify_rows(&rows, &IssueFacts::default())[0].verdict,
                    Verdict::Pass(PassReason::Sequenced)
                );
            }
            // Pull listing and issue row can straddle the label edit.
            let (_, items, _, _) = fill_with(
                classified.clone(),
                &rows,
                Reads {
                    summaries: Some(all_summaries()),
                    listing: Some(listing()),
                    reviews: Some(reviews()),
                    base: true,
                    head: true,
                    ..Reads::default()
                },
            );
            let claim =
                crate::step_dispatch::tick::step_inputs(Step::ChampionMerge, &items[0]).unwrap();
            let release =
                release_inputs(Some(&claim), "ci_wait", Some("requeued"), Some("sequenced_hold"));
            assert_eq!(release.is_some(), sequenced);

            // The guard reported a sequencing hold either way. Carry the
            // release and the next crew's claim through the captain.
            let mut captain = Table::new(
                "epoch",
                Policy::default(),
                Mono(std::time::Duration::ZERO),
                Default::default(),
            );
            let mut ask = |secs, inputs| {
                captain
                    .claim_with_inputs(at(secs), "crew", "example/repo", 7, role, inputs)
                    .0
            };
            let ClaimDecision::Granted { assignment_id, .. } = ask(0, Some(&claim)) else {
                panic!("the merge attempt");
            };
            assert!(
                captain
                    .release_with_inputs(at(0), "crew", &assignment_id, CI_WAIT_OUTCOME, release)
                    .known
            );
            let mut ask = |secs, inputs| {
                captain
                    .claim_with_inputs(at(secs), "crew", "example/repo", 7, role, inputs)
                    .0
            };
            let refusal = |decision: ClaimDecision| match decision {
                ClaimDecision::Refused { reason, .. } => reason,
                ClaimDecision::Granted { .. } => panic!("expected a refusal"),
            };
            if sequenced {
                // The label was in the claim: while it stays the inputs are
                // equal past the flat retry, and removing it is a change.
                assert_eq!(refusal(ask(RETRY, Some(&claim))), RefusalReason::Unchanged);
                let eligible = unlabelled.as_ref().unwrap();
                assert!(matches!(ask(RETRY + 1, Some(eligible)), ClaimDecision::Granted { .. }));
            } else {
                // The label came and went after the claim. The identical
                // inputs wait out the flat retry and are then granted.
                assert_eq!(refusal(ask(RETRY - 1, Some(&claim))), RefusalReason::Held);
                assert!(matches!(ask(RETRY, Some(&claim)), ClaimDecision::Granted { .. }));
                unlabelled = Some(claim);
            }
        }
    }

    /// Every scoped kind records whether the claim saw the CI state the role reported.
    #[test]
    fn the_claim_notes_the_ci_state_it_read() {
        use crate::step_dispatch::input_fingerprint::CiSeen;
        let read = |state: &str| {
            let mut summaries = all_summaries();
            for extras in summaries.values_mut() {
                extras.checks.as_mut().unwrap().state = state.to_string();
            }
            let (set, items, _, _) = fill_with(
                all_items(),
                &all_rows(2),
                Reads {
                    summaries: Some(summaries),
                    listing: Some(listing()),
                    reviews: Some(reviews()),
                    base: true,
                    head: true,
                    ..Reads::default()
                },
            );
            assert_eq!(set, 4, "{state}");
            items
        };
        for (state, seen) in [
            ("success", CiSeen::Green),
            ("pending", CiSeen::Pending),
            ("failure", CiSeen::Other),
        ] {
            let items = read(state);
            for pr in [5, 6, 7, 8] {
                assert_eq!(inputs_of(&items, pr).unwrap().ci, seen, "{state} PR {pr}");
            }
        }
    }

    /// A head with no deciding check rows (the mirror's `none`, e.g. every
    /// Actions run ended `startup_failure`, 2am#6467): the Judge's answer
    /// there turns on the head's age, which no input records, so it sends
    /// nothing and its `ci_pending` release stays time-only. An empty state
    /// is treated the same way.
    #[test]
    fn a_head_with_no_check_rows_sends_no_inputs() {
        for state in ["none", "NONE", " none ", ""] {
            assert_eq!(
                fill(&rows(2), Some(&summaries(state)), Some(listing())),
                None,
                "state {state:?}"
            );
        }
        // A pending summary still sends them.
        assert!(fill(&rows(2), Some(&summaries("pending")), Some(listing())).is_some());
    }

    /// #16781: the direct backend's CI input, as the draw's Judge CI hold
    /// left it in the per-head cache this pass.
    mod direct {
        use super::*;
        use crate::judge_backstop::CiState;
        use crate::pr_planning::CiGateFacts;
        use crate::step_dispatch::input_fingerprint::{
            checks_field, checks_field_direct, Comparison, InputFingerprint, StepInputStats,
        };
        use std::time::{Duration, Instant};

        fn settled(digest: u64) -> CiGateFacts {
            CiGateFacts {
                state: Some(CiState::Settled),
                check_runs: 3,
                statuses: 1,
                rows_digest: digest,
                complete: true,
                ..CiGateFacts::default()
            }
        }

        #[test]
        fn a_fresh_ci_read_at_a_last_good_head_cannot_verify_the_pr() {
            let slug = "example/failed-listing-fresh-ci";
            let rows = all_rows(2);
            let since = Instant::now();
            let read = |pulls: Option<Vec<RestPull>>| {
                let (cached, fresh) = pulls_or_last_good(slug, pulls);
                assert!(cached.iter().any(|p| p.number == 6));
                let heads = fresh.unwrap_or_default();
                let mut items = all_items();
                let markers = HashMap::from([(
                    8,
                    PullMarkers {
                        champion_hold: true,
                        hold_head: Some(HEAD.into()),
                        hold_at: Some(now()),
                        ..Default::default()
                    },
                )]);
                let hold = hold_at_recorded_head(
                    &mut items,
                    &heads,
                    &markers,
                    None,
                    &HashSet::new(),
                    |_| ReviewInputs::from_records(&[]),
                );
                let ci = |_, _: &str| Some((settled(10), Instant::now()));
                fill_step_inputs(
                    &mut items,
                    &rows,
                    &mut InputSource {
                        heads: &heads,
                        checks: StepChecks {
                            summaries: None,
                            ci_facts: Some(&ci),
                            since,
                            now: now(),
                        },
                        base: &mut |_| Some(BASE.into()),
                        auth: "auth",
                        time_only_holds: &hold.time_only,
                        listing: &mut |_| Ok(listing()),
                        reviews: &mut |_| ReviewInputs::from_records(&[]),
                    },
                );
                (hold, inputs_of(&items, 6))
            };
            let pulls = |head: &str| {
                [6, 8]
                    .into_iter()
                    .map(|number| RestPull {
                        number,
                        head_sha: Some(head.into()),
                        ..Default::default()
                    })
                    .collect::<Vec<_>>()
            };
            let (known, doctor) = read(Some(pulls(HEAD)));
            assert_eq!(known.held, 1);
            assert_eq!(doctor.unwrap().head.as_deref(), Some(HEAD));
            let (unknown, doctor) = read(None);
            assert_eq!(unknown.time_only, HashSet::from([8]));
            assert_eq!(unknown.held, 0);
            assert!(doctor.is_none());
            let (pushed, doctor) = read(Some(pulls(BASE)));
            assert_eq!(pushed.held, 0);
            assert!(pushed.time_only.is_empty());
            assert_eq!(doctor.unwrap().head.as_deref(), Some(BASE));
        }

        struct Case {
            facts: Option<(CiGateFacts, Instant)>,
            since: Instant,
            heads: HashMap<u32, String>,
            listing: Option<(Vec<Value>, u32)>,
            second: bool,
        }

        impl Case {
            /// A fresh, settled, whole read made after the pass began, and
            /// a listing that agrees with the row.
            fn good() -> Self {
                let since = Instant::now();
                Self {
                    facts: Some((settled(0x1234), since + Duration::from_millis(5))),
                    since,
                    heads: HashMap::from([(5, HEAD.to_string())]),
                    listing: Some((listing(), 2)),
                    second: false,
                }
            }

            fn run(self) -> (StepInputStats, Option<InputFingerprint>) {
                let mut items = items();
                if self.second {
                    let judge = items.iter_mut().find(|i| i.pr == Some(5)).unwrap();
                    judge.second_review = Some(step_item::SecondReview {
                        head: HEAD.to_string(),
                        exclude_runtimes: vec!["claude".to_string()],
                    });
                }
                let facts = self.facts;
                let peek = move |_, sha: &str| facts.filter(|_| sha == HEAD);
                let checks = StepChecks {
                    summaries: None,
                    ci_facts: Some(&peek),
                    since: self.since,
                    now: now(),
                };
                let listing = self.listing;
                let counts = fill_step_inputs(
                    &mut items,
                    &rows(2),
                    &mut InputSource {
                        heads: &self.heads,
                        checks,
                        auth: "",
                        time_only_holds: &HashSet::new(),
                        base: &mut |_| None,
                        listing: &mut |row| {
                            let (comments, total) =
                                listing.clone().ok_or(StepInputSkip::NoListing)?;
                            if row.comments.is_some_and(|count| count != total) {
                                return Err(StepInputSkip::CountMismatch);
                            }
                            Ok(comments)
                        },
                        reviews: &mut |_| ReviewInputs::from_records(&reviews()),
                    },
                );
                let stats = counts["judge"];
                let judge = items.into_iter().find(|i| i.pr == Some(5)).unwrap();
                (stats, judge.inputs)
            }
        }

        #[test]
        fn a_direct_judge_step_read_this_pass_carries_complete_inputs() {
            let (stats, fp) = Case::good().run();
            let fp = fp.unwrap();
            assert!(fp.is_complete_for("judge"));
            assert_eq!(stats.set, 1);
            assert!(StepInputSkip::ALL.iter().all(|r| stats.skipped(*r) == 0));
            assert_eq!(fp.checks, checks_field_direct(&settled(0x1234)));
            // The same reads give the same value; a flipped conclusion at
            // the same counts does not.
            assert_eq!(Case::good().run().1.as_ref(), Some(&fp));
            let mut red = Case::good();
            red.facts = red.facts.map(|(_, at)| (settled(0x9999), at));
            let red = red.run().1.unwrap();
            assert_eq!(fp.compare(&red, "judge"), Comparison::Changed);
        }

        #[test]
        fn all_scoped_steps_use_direct_facts_and_count_their_own_results() {
            let since = Instant::now();
            let rows = all_rows(2);
            let heads = rows.iter().map(|r| (r.number, HEAD.to_string())).collect();
            let facts = |step, _: &str| (step != Step::Doctor).then_some((settled(42), since));
            let mut items = all_items();
            let counts = fill_step_inputs(
                &mut items,
                &rows,
                &mut InputSource {
                    heads: &heads,
                    checks: StepChecks {
                        summaries: None,
                        ci_facts: Some(&facts),
                        since,
                        now: now(),
                    },
                    auth: "auth",
                    time_only_holds: &HashSet::new(),
                    base: &mut |_| Some(BASE.into()),
                    listing: &mut |_| Ok(listing()),
                    reviews: &mut |_| ReviewInputs::from_records(&reviews()),
                },
            );
            for step in [
                Step::Judge,
                Step::ChampionMerge,
                Step::ChampionHoldReevaluate,
            ] {
                assert_eq!(counts[step.as_str()].set, 1);
                let item = items.iter().find(|i| i.step() == Some(step)).unwrap();
                assert_eq!(item.inputs.as_ref().unwrap().checks, checks_field_direct(&settled(42)));
            }
            assert_eq!(counts["doctor"].skipped(StepInputSkip::NoChecks), 1);
            assert_eq!(counts["judge"].skipped(StepInputSkip::NoChecks), 0);
        }

        #[test]
        fn each_missing_or_stale_direct_input_names_its_reason() {
            let cases: Vec<(&str, Case, StepInputSkip)> = vec![
                (
                    "no cache entry",
                    Case {
                        facts: None,
                        ..Case::good()
                    },
                    StepInputSkip::NoChecks,
                ),
                (
                    "read before this pass",
                    {
                        let c = Case::good();
                        let since = c.since;
                        Case {
                            facts: Some((settled(1), since)),
                            since: since + Duration::from_millis(1),
                            ..c
                        }
                    },
                    StepInputSkip::NoChecks,
                ),
                (
                    "pages cut short",
                    {
                        let c = Case::good();
                        let at = c.facts.unwrap().1;
                        let facts = CiGateFacts {
                            complete: false,
                            ..settled(1)
                        };
                        Case {
                            facts: Some((facts, at)),
                            ..c
                        }
                    },
                    StepInputSkip::NoChecks,
                ),
                (
                    "stuck",
                    {
                        let c = Case::good();
                        let at = c.facts.unwrap().1;
                        let facts = CiGateFacts {
                            state: Some(CiState::Stuck),
                            ..settled(1)
                        };
                        Case {
                            facts: Some((facts, at)),
                            ..c
                        }
                    },
                    StepInputSkip::ChecksUndecided,
                ),
                (
                    "no rows",
                    {
                        let c = Case::good();
                        let at = c.facts.unwrap().1;
                        let facts = CiGateFacts {
                            check_runs: 0,
                            statuses: 0,
                            ..settled(0)
                        };
                        Case {
                            facts: Some((facts, at)),
                            ..c
                        }
                    },
                    StepInputSkip::ChecksUndecided,
                ),
                (
                    "no head",
                    Case {
                        heads: HashMap::new(),
                        ..Case::good()
                    },
                    StepInputSkip::NoHead,
                ),
                (
                    "no listing",
                    Case {
                        listing: None,
                        ..Case::good()
                    },
                    StepInputSkip::NoListing,
                ),
                (
                    "listing short of the row's count",
                    Case {
                        listing: Some((listing(), 1)),
                        ..Case::good()
                    },
                    StepInputSkip::CountMismatch,
                ),
                (
                    "a comment with no id",
                    Case {
                        listing: Some((vec![json!({"body": "x"}), json!({"body": "y"})], 2)),
                        ..Case::good()
                    },
                    StepInputSkip::UntrustedListing,
                ),
                (
                    "second review",
                    Case {
                        second: true,
                        ..Case::good()
                    },
                    StepInputSkip::SecondReview,
                ),
            ];
            for (what, case, reason) in cases {
                let (stats, fp) = case.run();
                assert_eq!(fp, None, "{what}");
                assert_eq!(stats.set, 0, "{what}");
                assert_eq!(stats.skipped(reason), 1, "{what}: {stats:?}");
                let total: u64 = StepInputSkip::ALL.iter().map(|r| stats.skipped(*r)).sum();
                assert_eq!(total, 1, "{what}: one reason per step");
            }
        }

        /// A worklist summary for the PR still answers first; with no CI
        /// source at all the reason is `backend_direct`.
        #[test]
        fn the_worklist_summary_answers_first_and_no_source_is_backend_direct() {
            let summaries = summaries("success");
            let c = Case::good();
            let facts = c.facts;
            let peek = move |_, _: &str| facts;
            let mut drawn = items();
            let mut source = InputSource {
                heads: &c.heads,
                checks: StepChecks {
                    summaries: Some(&summaries),
                    ci_facts: Some(&peek),
                    since: c.since,
                    now: now(),
                },
                auth: "",
                time_only_holds: &HashSet::new(),
                base: &mut |_| None,
                listing: &mut |_| Ok(listing()),
                reviews: &mut |_| ReviewInputs::from_records(&reviews()),
            };
            let stats = fill_step_inputs(&mut drawn, &rows(2), &mut source);
            assert_eq!(stats["judge"].set, 1);
            let fp = drawn
                .into_iter()
                .find(|i| i.pr == Some(5))
                .unwrap()
                .inputs
                .unwrap();
            assert!(fp.checks.as_deref().unwrap().starts_with('s'), "{fp:?}");

            let mut drawn = items();
            source.checks = worklist(None);
            let stats = fill_step_inputs(&mut drawn, &rows(2), &mut source);
            assert_eq!(stats["judge"].skipped(StepInputSkip::BackendDirect), 1);
        }

        /// A host that changes backend reads `Changed`, never `Equal`: the
        /// two encodings of one state never match.
        #[test]
        fn direct_and_worklist_encodings_never_compare_equal() {
            let direct = checks_field_direct(&settled(0)).unwrap();
            for holds in [false, true] {
                for state in ["success", "failure", "pending"] {
                    let worklist = checks_field(state, holds, None);
                    assert_ne!(direct, worklist);
                    let fp = |checks: &str| InputFingerprint {
                        head: Some(HEAD.into()),
                        labels: Some("l0:x".into()),
                        checks: Some(checks.into()),
                        trusted: Some("v2/t0:x/r0:x".into()),
                        ..InputFingerprint::default()
                    };
                    assert_eq!(fp(&direct).compare(&fp(&worklist), "judge"), Comparison::Changed);
                }
            }
        }
    }
}

#[test]
fn a_short_comment_page_is_retried_without_another_row_update() {
    let slug = "example/short-hold-listing";
    let policy = crate::comment_trust::TrustPolicy::default();
    let trust = policy.digest();
    let repo = ForgeRepo::github(Path::new("."), slug);
    let mut row = row(5, &["loom:pr", "loom:blocked"], "", true);
    row.updated_at = Some("2026-12-03T12:00:00Z".into());
    let comment = |id: u64, body: &str| {
        serde_json::json!({
            "id": id, "user": {"login": "maintainer"}, "author_association": "MEMBER", "body": body,
            "created_at": "2026-12-03T11:00:00Z"
        })
    };
    let hold = comment(
        1,
        "<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head=abcdef0 -->",
    );
    let short = serde_json::json!([hold]).to_string();
    let fresh = serde_json::json!([hold, comment(2, "Please review this hold again.")]).to_string();
    let tick = |row: &RestIssue, response: &str| {
        let mut fetched = false;
        let reader = thread_reader(&repo, &policy, &trust);
        let (markers, _) = pull_markers(
            &repo,
            std::slice::from_ref(row),
            &HashMap::new(),
            0,
            &trust,
            &policy,
            |row, budget| {
                let records = reader
                    .comment_pages(row, budget, |_| {
                        fetched = true;
                        final_comment_page(response.as_bytes())
                    })
                    .ok()?;
                Some(TrustedComments::filtered(&policy, records))
            },
        );
        (markers, fetched)
    };
    row.comments = Some(1);
    let (markers, fetched) = tick(&row, &short);
    assert!(fetched && !markers[&5].newer_hold_input);
    row.comments = Some(2);
    let (markers, fetched) = tick(&row, &short);
    assert!(markers.is_empty() && fetched);
    assert!(thread_reader(&repo, &policy, &trust)
        .cached_comments(&row)
        .is_none());
    let (markers, fetched) = tick(&row, &fresh);
    assert!(fetched && markers[&5].newer_hold_input);
    let (markers, fetched) = tick(&row, "");
    assert!(!fetched && markers[&5].newer_hold_input);
}

#[test]
fn a_live_thread_establishes_an_explicit_release_when_the_mirror_omits_its_count() {
    use serde_json::json;
    let mut mirror =
        json!({"number": 5, "state": "open", "type": "pr", "labels": ["loom:pr", "loom:blocked"]});
    let policy = crate::comment_trust::TrustPolicy::default();
    let comment = |id: u32, body: &str| {
        json!({
            "id": id, "body": body, "created_at": "2026-12-03T12:00:00Z",
            "user": {"login": "maintainer"}, "author_association": "MEMBER",
        })
    };
    let thread = json!([
        comment(1, "<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head=abcdef0 -->\n<!-- champion:protected-merge state=operator head=abcdef0 -->"),
        comment(2, "clear the hold"),
    ]).to_string();
    for count in [None, Some(2), Some(0)] {
        if let Some(count) = count {
            mirror["comments"] = json!(count);
        }
        let slug = "example/optional-mirror-count";
        let worklist =
            crate::discovery::worklist::decode(json!({"repos": {slug: {"items": [mirror]}}}))
                .unwrap();
        let rows = &worklist.repos[slug].rows;
        assert_eq!(rows[0].comments, count);
        let repo = ForgeRepo::github(Path::new("."), slug);
        let trust = policy.digest();
        let reader = thread_reader(&repo, &policy, &trust);
        let (markers, _) =
            pull_markers(&repo, rows, &HashMap::new(), 0, &trust, &policy, |r, budget| {
                let records = reader
                    .comment_pages(r, budget, |_| final_comment_page(thread.as_bytes()))
                    .ok()?;
                Some(TrustedComments::filtered(&policy, records))
            });
        let pull = pull_from_row(&rows[0], markers.get(&5).cloned().unwrap_or_default());
        let mut items = step_item::classify(&build_inputs(
            rows,
            vec![pull],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        ));
        hold_at_recorded_head(
            &mut items,
            &HashMap::from([(5, "abcdef0".into())]),
            &markers,
            None,
            &HashSet::new(),
            |_| ReviewInputs::from_records(&[]),
        );
        if count == Some(0) {
            assert!(markers.is_empty());
            assert!(reader.cached_comments(&rows[0]).is_none());
            assert_eq!(items[0].verdict, Verdict::Pass(PassReason::Blocked));
        } else {
            assert!(markers[&5].newer_hold_input);
            assert_eq!(items[0].step(), Some(Step::ChampionHoldReevaluate));
        }
    }
}

/// #17447: the cycle grant is read with the hold markers, by the same
/// trust policy, and a failed refresh of the thread never carries one.
#[test]
fn a_cycle_grant_is_read_with_the_hold_markers_and_never_off_a_stale_thread() {
    let slug = "example/cycle-grant-listing";
    let policy = crate::comment_trust::TrustPolicy::default();
    let trust = policy.digest();
    let repo = ForgeRepo::github(Path::new("."), slug);
    let mut row = row(17447, &["loom:changes-requested", "loom:blocked"], "", true);
    row.updated_at = Some("2026-12-15T12:00:00Z".into());
    row.comments = Some(3);
    let comment = |id: u64, body: &str| {
        serde_json::json!({
            "id": id, "user": {"login": "rjwalters", "type": "User"},
            "author_association": "MEMBER", "body": body, "created_at": "2026-12-15T11:00:00Z"
        })
    };
    let h1 = "1111111111111111111111111111111111111111";
    let thread = serde_json::json!([
        comment(1, "<!-- champion:merge-risk-hold -->\nheld"),
        comment(2, "<!-- loom:doctor-cycle-cap -->\nparked"),
        comment(3, &format!("<!-- loom:doctor-cycle-grant head={h1} -->\nthe bias relay only")),
    ])
    .to_string();
    let rows = std::slice::from_ref(&row);
    let reader = thread_reader(&repo, &policy, &trust);
    let (markers, _) =
        pull_markers(&repo, rows, &HashMap::new(), 0, &trust, &policy, |r, budget| {
            let records = reader
                .comment_pages(r, budget, |_| final_comment_page(thread.as_bytes()))
                .ok()?;
            Some(TrustedComments::filtered(&policy, records))
        });
    let m = &markers[&17447];
    assert!(m.champion_hold && m.doctor_cycle_capped && m.explicit_cycle_cap);
    assert_eq!(
        m.cycle_grant
            .as_ref()
            .map(|g| (g.head.as_str(), g.scope.as_str())),
        Some((h1, "the bias relay only"))
    );
    assert!(m.grant_cycle.is_none() && !m.capped_routed);

    // Bound to the listing's head, as the gather assembles the input.
    let verdict = |head: Option<&str>| {
        let mut bound = m.clone();
        bound.bind_cycle_grant(head);
        let pull = pull_from_row(&row, bound);
        step_item::classify(&build_inputs(
            rows,
            vec![pull],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        ))
        .remove(0)
    };
    let it = verdict(Some(h1));
    assert_eq!(it.verdict, Verdict::Step(Step::Doctor));
    assert_eq!(it.cycle_grant, m.cycle_grant);
    let it = verdict(Some("2222222222222222222222222222222222222222"));
    assert_eq!(it.verdict, Verdict::Pass(PassReason::Blocked));
    assert!(it.cycle_grant.is_none());
    let it = verdict(None);
    assert_eq!(it.verdict, Verdict::Pass(PassReason::Blocked), "no vouched head: fail closed");

    // The same trusted thread on Gitea still shows the cap, but grants
    // require the exclusive lease supplied by GitHub.
    let gitea = ForgeRepo::gitea(Path::new("."), slug);
    let (on_gitea, _) =
        pull_markers(&gitea, rows, &HashMap::new(), 0, &trust, &policy, |_r, _budget| {
            let records = serde_json::from_str(&thread).unwrap();
            Some(TrustedComments::filtered(&policy, records))
        });
    let on_gitea = &on_gitea[&17447];
    assert!(on_gitea.champion_hold && on_gitea.doctor_cycle_capped);
    assert!(on_gitea.cycle_grant.is_none() && on_gitea.grant_cycle.is_none());
    let pull = pull_from_row(&row, on_gitea.clone());
    let classified = step_item::classify(&build_inputs(
        rows,
        vec![pull],
        &IssueFacts::default(),
        RepoInput::default(),
        HostInput::default(),
    ));
    assert_eq!(classified[0].verdict, Verdict::Pass(PassReason::Blocked));

    // Gitea can retain the standing hold from the same row revision if
    // the thread refresh fails. GitHub's changed row cannot use that cache.
    let (markers, _) =
        pull_markers(&gitea, rows, &HashMap::new(), 0, &trust, &policy, |_r, _budget| None);
    let stale = &markers[&17447];
    assert!(stale.champion_hold && stale.hold_thread_stale && stale.doctor_cycle_capped);
    assert!(stale.cycle_grant.is_none() && stale.grant_cycle.is_none());

    row.updated_at = Some("2026-12-15T12:01:00Z".into());
    let (markers, _) =
        pull_markers(&repo, &[row], &HashMap::new(), 0, &trust, &policy, |_r, _budget| None);
    assert!(markers.is_empty());
}

#[test]
fn needs_pull_markers_covers_blocked_prs_and_stacked_conflict_repairs() {
    let repair = row(17308, &["loom:changes-requested", "loom:merge-conflict"], "", true);
    let stacked = RestPull {
        base_ref: Some("feature/issue-17287".to_string()),
        labels: repair.labels.clone(),
        ..RestPull::default()
    };
    let main = RestPull {
        base_ref: Some("main".to_string()),
        ..stacked.clone()
    };
    assert!(needs_pull_markers(&repair, Some(&stacked)));
    assert!(needs_pull_markers(&repair, None), "the base was not read");
    assert!(!needs_pull_markers(&repair, Some(&main)));

    let approved = RestPull {
        labels: vec!["loom:pr".to_string()],
        ..stacked.clone()
    };
    assert!(!needs_pull_markers(&repair, Some(&approved)));

    for hold in ["loom:operator", "loom:frozen"] {
        let mut held = stacked.clone();
        held.labels.push(hold.to_string());
        assert!(!needs_pull_markers(&repair, Some(&held)), "{hold}");
    }

    let blocked = row(17311, &["loom:pr", "loom:blocked"], "", true);
    assert!(needs_pull_markers(&blocked, None));
    assert!(!needs_pull_markers(&row(17312, &["loom:blocked"], "", false), None));
}

#[test]
fn an_open_replaced_orphan_is_skipped_on_budget_exhaustion_and_read_failure() {
    let slug = "o/replaced-orphan-budget";
    let original = 17308;
    let mut rows: Vec<_> = (1..=u32::try_from(MAX_MARKER_READS).unwrap())
        .map(|pr| row(pr, &["loom:blocked"], "", true))
        .collect();
    let mut orphan = row(original, &["loom:changes-requested", "loom:merge-conflict"], "", true);
    orphan.comments = Some(2);
    let pull = RestPull {
        number: original,
        state: "open".to_string(),
        labels: orphan.labels.clone(),
        base_ref: Some("feature/issue-17287".to_string()),
        ..RestPull::default()
    };
    rows.push(orphan);
    let full = HashMap::from([(original, pull.clone())]);
    let policy = crate::comment_trust::TrustPolicy::default();
    let verdict = |markers: HashMap<u32, PullMarkers>| {
        let pr = PullInput::from_rest(
            &pull,
            slug,
            &policy,
            false,
            markers.get(&original).cloned().unwrap_or_default(),
        );
        step_item::classify(&build_inputs(
            &rows,
            vec![pr],
            &IssueFacts::default(),
            RepoInput::default(),
            HostInput::default(),
        ))
        .into_iter()
        .find(|item| item.pr == Some(original))
        .unwrap()
        .verdict
    };

    let repo = ForgeRepo::github(Path::new("."), slug);
    let (markers, reads) = pull_markers(&repo, &rows, &full, 0, "trust", &policy, |row, budget| {
        take_input_read(budget)?;
        let pr = row.number;
        assert_ne!(pr, original, "the original is beyond the first tick's budget");
        Some(TrustedComments::filtered(&policy, Vec::new()))
    });
    assert_eq!(reads, MAX_MARKER_READS as u64);
    assert_eq!(verdict(markers), Verdict::Pass(PassReason::OrphanStackMarkersUnknown));

    let (markers, reads) = pull_markers(&repo, &rows, &full, 0, "trust", &policy, |row, budget| {
        take_input_read(budget)?;
        let pr = row.number;
        assert_eq!(pr, original, "the first eight threads are cached");
        None
    });
    assert_eq!(reads, 1);
    assert_eq!(verdict(markers), Verdict::Pass(PassReason::OrphanStackMarkersUnknown));

    let (markers, reads) = pull_markers(&repo, &rows, &full, 0, "trust", &policy, |row, budget| {
        take_input_read(budget)?;
        let pr = row.number;
        assert_eq!(pr, original, "a failed read was not cached");
        let replacement = serde_json::json!({
            "body": crate::orphan_replace::replaced_marker(17500),
            "user": {"login": "maintainer"},
            "author_association": "MEMBER",
        });
        Some(TrustedComments::filtered(&policy, vec![replacement]))
    });
    assert_eq!(reads, 1);
    assert_eq!(verdict(markers), Verdict::Pass(PassReason::Stacked));
}

/// #16722: what a thread or a review listing means depends on who is
/// trusted. A commenter added to the allowlist changes neither the row's
/// update time nor its comment count, so the cached comments, the markers
/// derived from them and the cached reviews are all re-read under the new
/// policy, and kept again once read.
#[test]
fn a_trust_policy_change_rereads_the_cached_thread_markers_and_reviews() {
    use serde_json::json;
    let slug = "example/trust-policy-change";
    let repo = ForgeRepo::github(Path::new("."), slug);
    let mut row = row(5, &["loom:pr", "loom:blocked"], "", true);
    row.updated_at = Some("2026-12-03T12:00:00Z".into());
    row.comments = Some(2);
    let thread = json!([
        {
            "id": 1, "created_at": "2026-12-03T10:00:00Z",
            "user": {"login": "maintainer"}, "author_association": "MEMBER",
            "body": "<!-- champion:critical-file-hold -->\n<!-- champion:hold-state head=abcdef0 -->",
        },
        {
            "id": 2, "created_at": "2026-12-03T11:00:00Z",
            "user": {"login": "reviewer-two"}, "author_association": "NONE",
            "body": "Please review this hold again.",
        },
    ])
    .to_string();
    let narrow = crate::comment_trust::TrustPolicy::default();
    let wide = crate::comment_trust::TrustPolicy::new(
        crate::forge_identity::FleetLogins::default(),
        None,
        vec!["reviewer-two".to_string()],
    );
    assert_ne!(narrow.digest(), wide.digest());
    let tick = |policy: &crate::comment_trust::TrustPolicy| {
        let trust = policy.digest();
        let mut fetched = false;
        let reader = thread_reader(&repo, policy, &trust);
        let (markers, _) = pull_markers(
            &repo,
            std::slice::from_ref(&row),
            &HashMap::new(),
            0,
            &trust,
            policy,
            |row, budget| {
                let records = reader
                    .comment_pages(row, budget, |_| {
                        fetched = true;
                        final_comment_page(thread.as_bytes())
                    })
                    .ok()?;
                Some(TrustedComments::filtered(policy, records))
            },
        );
        (markers[&5].newer_hold_input, fetched)
    };
    assert_eq!(tick(&narrow), (false, true));
    assert_eq!(tick(&narrow), (false, false), "warm under the same policy");
    assert_eq!(tick(&wide), (true, true), "re-read once the commenter is trusted");
    assert_eq!(tick(&wide), (true, false), "and kept under the new policy");
    assert_eq!(tick(&narrow), (false, true), "a narrowed policy re-reads as well");

    let listing = json!([{
        "id": 1, "state": "CHANGES_REQUESTED", "submitted_at": "2026-12-03T11:00:00Z",
        "user": {"login": "reviewer-two"}, "author_association": "NONE",
    }])
    .to_string();
    let budget = std::cell::Cell::new(MAX_INPUT_READS);
    let read = |policy: &crate::comment_trust::TrustPolicy| {
        let mut fetched = false;
        let trust = policy.digest();
        let reviews = reviews_for_row(&thread_reader(&repo, policy, &trust), &row, &budget, |_| {
            fetched = true;
            final_review_page(listing.as_bytes())
        })
        .unwrap();
        (reviews.fingerprint, fetched)
    };
    let (unseen, fetched) = read(&narrow);
    assert!(fetched);
    assert_eq!(read(&narrow), (unseen.clone(), false));
    let (seen, fetched) = read(&wide);
    assert!(fetched, "the review listing is re-read under the new policy");
    assert_ne!(seen, unseen);
    assert_eq!(read(&wide), (seen, false));
}

/// #17750: the rows carry what the draw's gates read — the issue's own
/// re-check window (#6685), its `## Affected Files` surface (#9781) and its
/// open native sub-issues (#11483) — with no forge call beyond the listing.
#[test]
fn rows_carry_the_recheck_window_the_surface_and_the_sub_issue_count() {
    use crate::work_finder::step_item::{PassReason, Step};
    use std::collections::BTreeSet;

    let marker = "<!-- loom:recheck-interval=6h -->";
    let surface = "## Affected Files\n- `src/a.rs`\n- `docs/b.md`\n";
    let mut within = row(1, &["loom:issue"], &format!("{surface}\n{marker}"), false);
    within.updated_at = Some("2026-10-02T00:00:00Z".to_string());
    let mut parent = row(2, &["loom:issue"], "", false);
    parent.open_sub_issues = Some(3);
    let mut over = row(3, &["loom:issue"], marker, false);
    // A marker without a well-formed value declares nothing.
    over.body = Some("<!-- loom:recheck-interval=5w -->".to_string());
    let rows = vec![within, parent, over];

    let pulls = Vec::new();
    let inputs = build_inputs(
        &rows,
        pulls,
        &IssueFacts::default(),
        RepoInput::default(),
        HostInput::default(),
    );
    assert_eq!(inputs.issues[0].open_sub_issues, None);
    assert_eq!(inputs.issues[1].open_sub_issues_blocking(), Some(3));
    assert_eq!(inputs.issues[2].open_sub_issues, None);

    let items = step_item::classify(&inputs);
    assert_eq!(items[1].verdict, Verdict::Pass(PassReason::TrackingParent));
    assert_eq!(items[0].verdict, Verdict::Step(Step::Builder));

    let draw = draw_inputs(items, &rows, |_, _| None);
    let t = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    };
    assert_eq!(draw[0].recheck_until, Some(t("2026-10-02T06:00:00Z")));
    assert_eq!(
        draw[0].surface,
        Some(BTreeSet::from(["docs/b.md".to_string(), "src/a.rs".to_string()]))
    );
    assert_eq!(draw[1].recheck_until, None, "no marker");
    assert_eq!(draw[1].surface, None, "no section");
    assert_eq!(draw[2].recheck_until, None, "an unknown unit declares nothing");
}

/// #17963: a body the forge sent as `null` is empty; one it omitted is unread
/// and defers the item.
#[test]
fn an_omitted_body_is_unread_and_a_null_body_is_empty() {
    let rows: Vec<crate::forge_listing::RestIssue> = serde_json::from_str(
        r#"[{"number":1,"body":null,"author_association":"OWNER","user":{"login":"o"}},
            {"number":2,"author_association":"OWNER","user":{"login":"o"}}]"#,
    )
    .unwrap();
    let read = trusted_declarations(&rows, &crate::comment_trust::TrustPolicy::default());
    assert!(read[&1].is_empty());
    assert_eq!(read[&2], unread_declaration());
}
