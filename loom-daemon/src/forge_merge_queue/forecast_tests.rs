//! Fixtures for #16047: the merge-queue forecast — reading the queue, the
//! pure core, the git rehearsal against real repositories, and the verb.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tempfile::tempdir;

use super::super::github::GhQueueApi;
use super::super::mode::{MergeMode, MergeModeSource, ResolvedMergeMode};
use super::super::{Env, MergeQueueCmd, Report};
use super::*;
use crate::forge_cmd::ForgeType;
use crate::test_git_helpers::{run as git, StackFixture};

const NWO: &str = "acme/widgets";
const ORIGIN_URL: &str = "https://github.com/acme/widgets.git";

fn sha(n: u8) -> String {
    format!("{n:040x}")
}

fn entry(position: u32, pr: u32, head: &str) -> Entry {
    Entry {
        position,
        pr,
        head: head.to_string(),
        state: "QUEUED".into(),
        group: None,
    }
}

fn snap(entries: Vec<Entry>) -> Snapshot {
    Snapshot {
        branch: "main".into(),
        base: sha(0xfe),
        entries,
    }
}

fn outcomes(f: &Forecast) -> Vec<&str> {
    f.entries.iter().map(|e| e.outcome.token()).collect()
}

fn stale(reason: StaleReason) -> Outcome {
    Outcome::Stale {
        reason,
        replay: None,
    }
}

// --- Reading the queue ------------------------------------------------------

struct Row {
    position: u32,
    pr: u32,
    head: String,
    group: Option<Group>,
}

impl Row {
    fn queued(position: u32, pr: u32, head: &str) -> Self {
        Self {
            position,
            pr,
            head: head.to_string(),
            group: None,
        }
    }

    fn with_group(mut self, group: Group) -> Self {
        self.group = Some(group);
        self
    }
}

/// One page of [`FORECAST_QUERY`] in the live shape (observed on
/// 2AMLogic/klayout-tools, 2026-11-30): the entry GitHub is processing has a
/// merge group it built; the entries behind it have neither a group nor a
/// base yet.
fn queue_json(base: &str, rows: &[Row], next: Option<&str>) -> String {
    let nodes: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut n = json!({
                "position": r.position,
                "state": if r.group.is_some() { "AWAITING_CHECKS" } else { "QUEUED" },
                "baseCommit": null,
                "headCommit": null,
                "pullRequest": {"number": r.pr, "headRefOid": r.head},
            });
            if let Some(g) = &r.group {
                n["baseCommit"] = json!({"oid": g.base});
                n["headCommit"] = json!({
                    "oid": g.commit,
                    "parents": {"nodes": g.parents.iter().map(|p| json!({"oid": p})).collect::<Vec<_>>()},
                });
            }
            n
        })
        .collect();
    json!({"data": {"repository": {
        "defaultBranchRef": {"name": "main", "target": {"oid": base}},
        "mergeQueue": {"entries": {
            "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
            "nodes": nodes,
        }},
    }}})
    .to_string()
}

/// A fake `gh` answering each call with the next `(stdout, stderr, exit)`
/// triple and logging every argv to `calls.log`.
fn fake_gh(dir: &Path, responses: &[(&str, &str, i32)]) -> String {
    let log = dir.join("calls.log");
    let count = dir.join("count");
    let mut script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$(printf '%s' \"$*\" | tr '\\n' ' ')\" >> '{}'\nn=$(cat '{}' 2>/dev/null || echo 0)\nn=$((n+1))\nprintf '%s' \"$n\" > '{}'\ncase \"$n\" in\n",
        log.display(),
        count.display(),
        count.display()
    );
    for (i, (out, err, code)) in responses.iter().enumerate() {
        script.push_str(&format!(
            "  {}) printf '%s\\n' '{err}' >&2\ncat <<'EOF'\n{out}\nEOF\nexit {code} ;;\n",
            i + 1
        ));
    }
    script.push_str("  *) echo 'unexpected gh call' >&2; exit 9 ;;\nesac\n");
    let path = dir.join("gh");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_str().unwrap().to_string()
}

fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn fake_api(dir: &Path, responses: &[(&str, &str, i32)]) -> GhQueueApi {
    GhQueueApi::new(&fake_gh(dir, responses), NWO).unwrap()
}

#[test]
fn a_page_decodes_in_the_live_shape() {
    let data = json!({"repository": {
        "defaultBranchRef": {"name": "main", "target": {"oid": sha(0xfe)}},
        "mergeQueue": {"entries": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [
            {"position": 2, "state": "QUEUED", "baseCommit": null, "headCommit": null,
             "pullRequest": {"number": 8161, "headRefOid": sha(2)}},
            {"position": 1, "state": "AWAITING_CHECKS", "baseCommit": {"oid": sha(0xfe)},
             "headCommit": {"oid": sha(0xaa), "parents": {"nodes": [{"oid": sha(0xfe)}, {"oid": sha(1)}]}},
             "pullRequest": {"number": 8160, "headRefOid": sha(1)}},
        ]}},
    }});

    let (branch, base, mut entries, next) = parse_page(&data).unwrap();

    assert_eq!((branch.as_str(), base.as_str(), next), ("main", sha(0xfe).as_str(), None));
    entries.sort_by_key(|e| e.position);
    assert_eq!(
        entries[0],
        Entry {
            position: 1,
            pr: 8160,
            head: sha(1),
            state: "AWAITING_CHECKS".into(),
            group: Some(Group {
                commit: sha(0xaa),
                base: Some(sha(0xfe)),
                parents: vec![sha(0xfe), sha(1)],
            }),
        }
    );
    assert_eq!((entries[1].pr, entries[1].state.as_str()), (8161, "QUEUED"));
    assert_eq!(entries[1].group, None, "no group built yet");
}

#[test]
fn a_page_fails_closed_on_a_shape_it_cannot_read() {
    let page = |entries: Value| {
        json!({"repository": {
            "defaultBranchRef": {"name": "main", "target": {"oid": sha(0xfe)}},
            "mergeQueue": entries,
        }})
    };
    let entries = |nodes: Value, has_next: Value, cursor: Value| json!({"entries": {"pageInfo": {"hasNextPage": has_next, "endCursor": cursor}, "nodes": nodes}});
    let pr = json!({"number": 1, "headRefOid": sha(1)});

    assert!(parse_page(&json!({"repository": null})).is_err(), "no repository");
    assert!(parse_page(&json!({})).is_err(), "no repository key");
    assert!(parse_page(&page(json!({}))).is_err(), "a mergeQueue without entries");
    assert!(
        parse_page(&page(entries(json!([]), Value::Null, Value::Null))).is_err(),
        "no pageInfo"
    );
    assert!(
        parse_page(&page(entries(json!([]), json!(true), Value::Null))).is_err(),
        "more pages, no cursor"
    );
    for node in [
        json!({"position": 1, "pullRequest": {"number": 1, "headRefOid": "abc"}}),
        json!({"position": 1, "pullRequest": {"number": 1}}),
        json!({"position": 1, "pullRequest": {"headRefOid": sha(1)}}),
        json!({"pullRequest": pr}),
        json!({"position": 1, "pullRequest": pr, "headCommit": {"oid": "x"}}),
        json!({"position": 1, "pullRequest": pr, "headCommit": {"oid": sha(0xaa)}, "baseCommit": {"oid": 7}}),
        json!({"position": 1, "pullRequest": pr, "headCommit": {"oid": sha(0xaa)}, "baseCommit": {}}),
    ] {
        let data = page(entries(json!([node]), json!(false), Value::Null));
        assert!(parse_page(&data).is_err(), "{node}");
    }
    let no_branch = json!({"repository": {"defaultBranchRef": null, "mergeQueue": null}});
    assert!(parse_page(&no_branch).is_err(), "no default branch");

    // No queue at all is an empty queue.
    let (_, _, entries, next) = parse_page(&page(Value::Null)).unwrap();
    assert!(entries.is_empty() && next.is_none());
}

#[test]
fn the_snapshot_reads_every_page_and_sorts_by_position() {
    let dir = tempdir().unwrap();
    let api = fake_api(
        dir.path(),
        &[
            (
                &queue_json(
                    &sha(0xfe),
                    &[Row::queued(3, 8100, &sha(3)), Row::queued(1, 8101, &sha(1))],
                    Some("MjM"),
                ),
                "",
                0,
            ),
            (&queue_json(&sha(0xfe), &[Row::queued(2, 8102, &sha(2))], None), "", 0),
        ],
    );
    let s = read_snapshot(&api).unwrap();

    assert_eq!((s.branch.as_str(), s.base.as_str()), ("main", sha(0xfe).as_str()));
    assert_eq!(
        s.entries
            .iter()
            .map(|e| (e.position, e.pr))
            .collect::<Vec<_>>(),
        [(1, 8101), (2, 8102), (3, 8100)]
    );
    let calls = calls(dir.path());
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[1].contains("after=MjM"), "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|c| c.starts_with("api graphql -f query=query")),
        "reads only: {calls:?}"
    );
}

#[test]
fn a_repeated_cursor_or_a_duplicate_position_is_an_error() {
    let dir = tempdir().unwrap();
    let api = fake_api(
        dir.path(),
        &[
            (&queue_json(&sha(0xfe), &[Row::queued(1, 1, &sha(1))], Some("MjM")), "", 0),
            (&queue_json(&sha(0xfe), &[Row::queued(2, 2, &sha(2))], Some("MjM")), "", 0),
        ],
    );
    let e = read_snapshot(&api).unwrap_err();
    assert!(e.to_string().contains("cursor did not advance"), "{e}");

    let dir = tempdir().unwrap();
    let api = fake_api(
        dir.path(),
        &[(
            &queue_json(
                &sha(0xfe),
                &[Row::queued(1, 1, &sha(1)), Row::queued(1, 2, &sha(2))],
                None,
            ),
            "",
            0,
        )],
    );
    let e = read_snapshot(&api).unwrap_err();
    assert!(e.to_string().contains("two queue entries at position 1"), "{e}");
}

#[test]
fn a_rate_limited_read_stays_a_rate_limit_and_the_rest_is_a_forge_error() {
    let dir = tempdir().unwrap();
    let api =
        fake_api(dir.path(), &[("", "HTTP 403: You have exceeded a secondary rate limit", 1)]);
    assert_eq!(read_snapshot(&api).unwrap_err().code(), "RATE_LIMITED");

    let dir = tempdir().unwrap();
    let api = fake_api(dir.path(), &[("", "", 1)]);
    assert_eq!(read_snapshot(&api).unwrap_err().code(), "FORGE_ERROR");
}

// --- The pure core ----------------------------------------------------------

#[test]
fn the_stable_prefix_names_what_moved() {
    let first = snap(vec![
        entry(1, 1, &sha(1)),
        entry(2, 2, &sha(2)),
        entry(3, 3, &sha(3)),
    ]);
    assert_eq!(stable_prefix(&first, &first.clone()), (3, None));

    let appended = Snapshot {
        entries: first
            .entries
            .clone()
            .into_iter()
            .chain([entry(4, 4, &sha(4))])
            .collect(),
        ..first.clone()
    };
    assert_eq!(
        stable_prefix(&first, &appended),
        (3, None),
        "an entry appended behind changes nothing ahead of it"
    );

    let mut replaced = first.clone();
    replaced.entries[1].head = sha(0x22);
    assert_eq!(stable_prefix(&first, &replaced), (1, Some(StaleReason::HeadReplaced)));

    let mut removed = first.clone();
    removed.entries.remove(0);
    assert_eq!(stable_prefix(&first, &removed), (0, Some(StaleReason::QueueChanged)));

    let mut jumped = first.clone();
    jumped.entries.insert(1, entry(2, 9, &sha(9)));
    assert_eq!(stable_prefix(&first, &jumped), (1, Some(StaleReason::QueueChanged)));

    let mut moved = first.clone();
    moved.base = sha(0xfd);
    assert_eq!(stable_prefix(&first, &moved), (0, Some(StaleReason::BaseMoved)));
}

#[test]
fn a_merge_group_is_verified_against_the_snapshot() {
    let mut s = snap(vec![
        entry(1, 1, &sha(1)),
        entry(2, 2, &sha(2)),
        entry(3, 3, &sha(3)),
    ]);
    assert_eq!(verify_group(&s.entries[0], &s), GroupCheck::None, "no group yet");

    let group = |base: Option<&str>, parents: &[&str]| Group {
        commit: sha(0xaa),
        base: base.map(str::to_string),
        parents: parents.iter().map(|p| (*p).to_string()).collect(),
    };

    s.entries[0].group = Some(group(Some(&sha(0xfe)), &[&sha(0xfe), &sha(1)]));
    assert_eq!(verify_group(&s.entries[0], &s), GroupCheck::Verified, "the live shape");

    s.entries[1].group = Some(Group {
        commit: sha(0xbb),
        ..group(None, &[&sha(0xfe), &sha(1), &sha(2)])
    });
    assert_eq!(verify_group(&s.entries[1], &s), GroupCheck::Verified, "one group, every head");

    s.entries[1].group = Some(Group {
        commit: sha(0xbb),
        ..group(None, &[&sha(0xaa), &sha(2)])
    });
    assert_eq!(
        verify_group(&s.entries[1], &s),
        GroupCheck::Verified,
        "a group chained on the previous one"
    );

    s.entries[0].group = Some(group(Some(&sha(0xfd)), &[&sha(0xfd), &sha(1)]));
    assert_eq!(
        verify_group(&s.entries[0], &s),
        GroupCheck::BaseMoved,
        "built before main moved"
    );

    s.entries[0].group = Some(group(Some(&sha(0xfe)), &[&sha(0xfe), &sha(0x11)]));
    assert_eq!(
        verify_group(&s.entries[0], &s),
        GroupCheck::ParentsMismatch,
        "built from a head the queue no longer shows"
    );

    s.entries[1].group = Some(Group {
        commit: sha(0xbb),
        ..group(None, &[&sha(0xfe), &sha(3)])
    });
    assert_eq!(
        verify_group(&s.entries[1], &s),
        GroupCheck::ParentsMismatch,
        "a head from behind it, and not its own"
    );

    s.entries[0].group = Some(group(None, &[]));
    assert_eq!(verify_group(&s.entries[0], &s), GroupCheck::ParentsMismatch);
}

/// A scripted rehearsal: `answers[pr]` is what merging that PR's head says;
/// a clean step produces the commit `c<pr>`.
fn scripted(answers: Vec<(u32, Step)>) -> impl FnMut(&str, &Entry) -> Step {
    move |_onto: &str, e: &Entry| match answers.iter().find(|(pr, _)| *pr == e.pr) {
        Some((_, Step::Clean { .. })) => Step::Clean {
            commit: format!("c{}", e.pr),
        },
        Some((_, other)) => other.clone(),
        None => panic!("no scripted answer for PR #{}", e.pr),
    }
}

#[test]
fn the_first_obstruction_is_reported_and_what_follows_is_labelled() {
    let s = snap(vec![
        entry(1, 1, &sha(1)),
        entry(2, 2, &sha(2)),
        entry(3, 3, &sha(3)),
    ]);
    let mut merge = scripted(vec![
        (
            1,
            Step::Clean {
                commit: String::new(),
            },
        ),
        (
            2,
            Step::Conflict {
                paths: vec!["src/a.py".into()],
            },
        ),
        (
            3,
            Step::Clean {
                commit: String::new(),
            },
        ),
    ]);
    let f = forecast(&s, &mut merge, &|| Some(s.clone()));

    assert_eq!(outcomes(&f), ["clean", "conflict", "clean"]);
    assert_eq!(f.first_obstruction, Some(1));
    assert_eq!(
        f.entries[1].outcome,
        Outcome::Conflict {
            paths: vec!["src/a.py".into()]
        }
    );
    assert!(f.entries[0].assuming.is_empty(), "nothing before the obstruction is assumed");
    assert!(f.entries[1].assuming.is_empty(), "the obstruction itself assumes nothing");
    assert_eq!(f.entries[2].assuming, ["conflicting-entry-deferred"]);
    assert!(f.answered(), "a conflict is an answer, not a failure");
}

#[test]
fn the_chain_advances_on_clean_and_holds_on_an_obstruction() {
    let s = snap(vec![
        entry(1, 1, &sha(1)),
        entry(2, 2, &sha(2)),
        entry(3, 3, &sha(3)),
    ]);
    let mut onto = Vec::new();
    let mut merge = |o: &str, e: &Entry| {
        onto.push((e.pr, o.to_string()));
        if e.pr == 2 {
            Step::Conflict {
                paths: vec!["f".into()],
            }
        } else {
            Step::Clean {
                commit: format!("c{}", e.pr),
            }
        }
    };
    let _ = forecast(&s, &mut merge, &|| Some(s.clone()));

    assert_eq!(
        onto,
        [
            (1, sha(0xfe)),
            (2, "c1".to_string()),
            // #2 conflicted: #3 merges onto #1's tree, never a tree #2 produced.
            (3, "c1".to_string()),
        ]
    );
}

#[test]
fn an_unknown_is_its_own_obstruction_and_its_own_assumption() {
    let s = snap(vec![
        entry(1, 1, &sha(1)),
        entry(2, 2, &sha(2)),
        entry(3, 3, &sha(3)),
    ]);
    let mut merge = scripted(vec![
        (
            1,
            Step::Unknown {
                reason: UnknownReason::HeadUnfetchable,
            },
        ),
        (
            2,
            Step::Conflict {
                paths: vec!["f".into()],
            },
        ),
        (
            3,
            Step::Clean {
                commit: String::new(),
            },
        ),
    ]);
    let f = forecast(&s, &mut merge, &|| Some(s.clone()));

    assert_eq!(outcomes(&f), ["unknown", "conflict", "clean"]);
    assert_eq!(f.first_obstruction, Some(0));
    assert_eq!(f.entries[1].assuming, ["unknown-entry-deferred"]);
    assert_eq!(f.entries[2].assuming, ["unknown-entry-deferred", "conflicting-entry-deferred"]);
    assert!(!f.answered(), "an unknown is not an answer");
}

#[test]
fn a_drifted_recheck_marks_the_suffix_stale_and_keeps_the_stable_prefix() {
    let first = snap(vec![
        entry(1, 1, &sha(1)),
        entry(2, 2, &sha(2)),
        entry(3, 3, &sha(3)),
    ]);
    let mut second = first.clone();
    second.entries[1].head = sha(0x22);
    second.entries.push(entry(4, 4, &sha(4)));
    let mut merge = scripted(vec![
        (
            1,
            Step::Conflict {
                paths: vec!["f".into()],
            },
        ),
        (
            2,
            Step::Clean {
                commit: String::new(),
            },
        ),
        (
            3,
            Step::Conflict {
                paths: vec!["g".into()],
            },
        ),
    ]);
    let f = forecast(&first, &mut merge, &|| Some(second.clone()));

    assert_eq!(f.entries.len(), 4, "the entry the recheck added is shown too");
    assert_eq!(outcomes(&f), ["conflict", "stale", "stale", "stale"]);
    assert_eq!(
        f.entries[0].outcome,
        Outcome::Conflict {
            paths: vec!["f".into()]
        }
    );
    assert_eq!(f.entries[1].outcome, stale(StaleReason::HeadReplaced));
    assert_eq!(f.entries[2].outcome, stale(StaleReason::HeadReplaced));
    assert_eq!(f.entries[3].outcome, stale(StaleReason::QueueChanged));
    assert_eq!(f.first_obstruction, Some(0));
    assert!(!f.answered());
}

#[test]
fn a_moved_base_stales_everything_and_a_failed_recheck_does_too() {
    let first = snap(vec![entry(1, 1, &sha(1))]);
    let mut second = first.clone();
    second.base = sha(0xfd);
    let mut merge = scripted(vec![(
        1,
        Step::Clean {
            commit: String::new(),
        },
    )]);
    let f = forecast(&first, &mut merge, &|| Some(second.clone()));
    assert_eq!(f.entries[0].outcome, stale(StaleReason::BaseMoved));

    let mut merge = scripted(vec![(
        1,
        Step::Clean {
            commit: String::new(),
        },
    )]);
    let f = forecast(&first, &mut merge, &|| None);
    assert_eq!(f.entries[0].outcome, stale(StaleReason::RecheckFailed));
}

#[test]
fn a_merge_group_that_does_not_match_is_stale_with_its_replay_kept() {
    let mut s = snap(vec![entry(1, 1, &sha(1)), entry(2, 2, &sha(2))]);
    s.entries[0].group = Some(Group {
        commit: sha(0xaa),
        base: Some(sha(0xfd)),
        parents: vec![sha(0xfd), sha(1)],
    });
    let mut merge = scripted(vec![
        (
            1,
            Step::Conflict {
                paths: vec!["f".into()],
            },
        ),
        (
            2,
            Step::Clean {
                commit: String::new(),
            },
        ),
    ]);
    let f = forecast(&s, &mut merge, &|| Some(s.clone()));

    assert_eq!(
        f.entries[0].outcome,
        Outcome::Stale {
            reason: StaleReason::GroupBaseMoved,
            replay: Some(Box::new(Outcome::Conflict {
                paths: vec!["f".into()]
            })),
        }
    );
    assert_eq!(f.entries[0].group_check, GroupCheck::BaseMoved);
    // The rehearsal still chained through what the head would have done.
    assert_eq!(f.entries[1].assuming, ["conflicting-entry-deferred"]);
    assert_eq!(f.first_obstruction, Some(0));
    assert!(!f.answered());
}

#[test]
fn a_verified_group_changes_nothing() {
    let mut s = snap(vec![entry(1, 1, &sha(1))]);
    s.entries[0].group = Some(Group {
        commit: sha(0xaa),
        base: Some(sha(0xfe)),
        parents: vec![sha(0xfe), sha(1)],
    });
    let mut merge = scripted(vec![(
        1,
        Step::Clean {
            commit: String::new(),
        },
    )]);
    let f = forecast(&s, &mut merge, &|| Some(s.clone()));
    assert_eq!(f.entries[0].outcome, Outcome::Clean);
    assert_eq!(f.entries[0].group_check, GroupCheck::Verified);
    assert!(f.answered());
}

#[test]
fn the_lines_lead_with_the_snapshot_then_the_first_obstruction() {
    let mut s = snap(vec![entry(1, 1, &sha(1)), entry(2, 2, &sha(2))]);
    s.entries[0].group = Some(Group {
        commit: sha(0xaa),
        base: Some(sha(0xfe)),
        parents: vec![sha(0xfe), sha(1)],
    });
    s.entries[0].state = "AWAITING_CHECKS".into();
    let mut merge = scripted(vec![
        (
            1,
            Step::Clean {
                commit: String::new(),
            },
        ),
        (
            2,
            Step::Conflict {
                paths: vec!["src/a.py".into(), "src/b.py".into()],
            },
        ),
    ]);
    let f = forecast(&s, &mut merge, &|| Some(s.clone()));

    assert_eq!(
        f.lines(NWO),
        [
            format!("merge-queue: forecast {NWO} branch=main base={} entries=2", sha(0xfe)),
            format!(
                "merge-queue: forecast first-obstruction position=2 PR=#2 head={} state=QUEUED result=conflict paths=src/a.py,src/b.py",
                sha(2)
            ),
            format!(
                "merge-queue: forecast entry position=1 PR=#1 head={} state=AWAITING_CHECKS result=clean group={} group-parents=verified",
                sha(1),
                sha(0xaa)
            ),
            format!(
                "merge-queue: forecast entry position=2 PR=#2 head={} state=QUEUED result=conflict paths=src/a.py,src/b.py",
                sha(2)
            ),
        ]
    );
}

// --- The git rehearsal ------------------------------------------------------

/// A clone of a local `origin` that carries PR heads at `refs/pull/<n>/head`.
struct QueueFixture {
    stack: StackFixture,
    repo: PathBuf,
    base: String,
}

impl QueueFixture {
    fn new() -> Self {
        let stack = StackFixture::new();
        let base = stack.advance_main("lib.rs", "a\nb\nc\n");
        stack.clone_repo();
        let repo = stack.repo.clone();
        Self { stack, repo, base }
    }

    /// Queue `pr` with `lib.rs` = `body`; its head SHA.
    fn pr(&self, pr: u32, body: &str) -> String {
        self.stack
            .branch(&format!("pr-{pr}"), "main", pr, "lib.rs", body)
    }

    /// Make the clone's `origin` name [`NWO`] while still fetching locally
    /// (the URL is rewritten for transport, not in the configuration).
    fn name_origin(&self) {
        git(&self.repo, &["remote", "set-url", "origin", ORIGIN_URL]);
        git(
            &self.repo,
            &[
                "config",
                &format!("url.{}.insteadOf", self.stack.origin.display()),
                ORIGIN_URL,
            ],
        );
    }

    fn snapshot(&self, heads: &[(u32, u32, &str)]) -> Snapshot {
        Snapshot {
            branch: "main".into(),
            base: self.base.clone(),
            entries: heads.iter().map(|(p, n, h)| entry(*p, *n, h)).collect(),
        }
    }

    /// Worktree status, HEAD, every ref, and whether a `FETCH_HEAD` exists.
    fn state(&self) -> (String, String, String, bool) {
        (
            git(&self.repo, &["status", "--porcelain"]),
            git(&self.repo, &["rev-parse", "HEAD"]),
            git(&self.repo, &["for-each-ref"]),
            self.repo.join(".git/FETCH_HEAD").exists(),
        )
    }
}

fn rehearse(root: &Path, first: &Snapshot, second: Option<Snapshot>) -> Forecast {
    let replayer = Replayer::prepare(root, NWO, first, Deadline::unbounded()).unwrap();
    let mut merge = |onto: &str, e: &Entry| replayer.step(onto, e);
    forecast(first, &mut merge, &|| second.clone())
}

#[test]
fn two_prs_editing_the_same_line_conflict_with_the_path() {
    let f = QueueFixture::new();
    f.name_origin();
    let s = f.snapshot(&[
        (1, 1, &f.pr(1, "a\nB1\nc\n")),
        (2, 2, &f.pr(2, "a\nB2\nc\n")),
    ]);

    let forecast = rehearse(&f.repo, &s, Some(s.clone()));

    assert_eq!(outcomes(&forecast), ["clean", "conflict"]);
    assert_eq!(
        forecast.entries[1].outcome,
        Outcome::Conflict {
            paths: vec!["lib.rs".into()]
        }
    );
    assert_eq!(forecast.first_obstruction, Some(1));
    assert!(forecast.answered());
}

#[test]
fn two_prs_editing_different_lines_of_one_file_merge_clean() {
    let f = QueueFixture::new();
    f.name_origin();
    let s = f.snapshot(&[(1, 1, &f.pr(1, "A\nb\nc\n")), (2, 2, &f.pr(2, "a\nb\nC\n"))]);

    let forecast = rehearse(&f.repo, &s, Some(s.clone()));

    assert_eq!(outcomes(&forecast), ["clean", "clean"]);
    assert_eq!(forecast.first_obstruction, None);
}

#[test]
fn the_rehearsal_touches_no_worktree_index_or_ref_and_repeats_write_nothing() {
    let f = QueueFixture::new();
    f.name_origin();
    let s = f.snapshot(&[(1, 1, &f.pr(1, "A\nb\nc\n")), (2, 2, &f.pr(2, "a\nb\nC\n"))]);
    let before = f.state();

    let first = rehearse(&f.repo, &s, Some(s.clone()));
    let second = rehearse(&f.repo, &s, Some(s.clone()));
    let step = || match Replayer::prepare(&f.repo, NWO, &s, Deadline::unbounded())
        .unwrap()
        .step(&s.base, &s.entries[0])
    {
        Step::Clean { commit } => commit,
        other => panic!("expected a clean first step, got {other:?}"),
    };

    assert_eq!(before, f.state(), "worktree, HEAD, refs and FETCH_HEAD are unchanged");
    assert_eq!(first, second);
    assert_eq!(step(), step(), "the same inputs give the same dangling commit");
    let commit = step();
    assert_eq!(commit.len(), 40);
    assert!(!git(&f.repo, &["for-each-ref"]).contains(&commit), "nothing references it");
    let show = git(&f.repo, &["log", "-1", "--format=%an <%ae> %cn <%ce> %s", &commit]);
    assert_eq!(
        show,
        "loom merge-queue forecast <loom-forecast@invalid> loom merge-queue forecast <loom-forecast@invalid> loom merge-queue forecast: unreferenced rehearsal commit"
    );
}

#[test]
fn fetching_a_base_the_checkout_lacks_moves_only_its_remote_tracking_ref() {
    // `refs/remotes/origin/HEAD` is a symbolic ref to `.../main`, so for-each-ref
    // reports the tracking ref's object under both names.
    fn not_tracking_main(refs: &str) -> Vec<&str> {
        refs.lines()
            .filter(|l| {
                !l.ends_with("refs/remotes/origin/main") && !l.ends_with("refs/remotes/origin/HEAD")
            })
            .collect()
    }

    let f = QueueFixture::new();
    f.name_origin();
    // origin's main moves on after the clone was made, so the checkout lacks
    // the base and the rehearsal has to fetch `refs/heads/main` for it.
    let base = f.stack.advance_main("other.txt", "x\n");
    let s = Snapshot {
        base: base.clone(),
        ..f.snapshot(&[(1, 1, &f.pr(1, "A\nb\nc\n"))])
    };
    let (status, head, refs_before, _) = f.state();
    assert!(!refs_before.contains(&base), "the checkout lacks the base");

    let forecast = rehearse(&f.repo, &s, Some(s.clone()));

    assert_eq!(outcomes(&forecast), ["clean"]);
    let (status_after, head_after, refs_after, fetch_head) = f.state();
    assert_eq!(status_after, status, "the worktree is untouched");
    assert_eq!(head_after, head, "HEAD is untouched");
    assert!(!fetch_head, "no FETCH_HEAD is written");
    // `refs/heads/main` maps through `remote.origin.fetch`, so like any fetch
    // it fast-forwards the remote-tracking ref; no other ref moves.
    assert!(
        refs_after
            .lines()
            .any(|l| l.starts_with(&base) && l.ends_with("refs/remotes/origin/main")),
        "the base fetch fast-forwards refs/remotes/origin/main, got:\n{refs_after}"
    );
    assert_eq!(
        not_tracking_main(&refs_after),
        not_tracking_main(&refs_before),
        "no ref but the tracking one moved"
    );
}

#[test]
fn a_head_that_cannot_be_fetched_is_unknown_not_clean() {
    let f = QueueFixture::new();
    f.name_origin();
    let s = f.snapshot(&[
        (1, 1, &f.pr(1, "A\nb\nc\n")),
        (2, 2, &sha(0x99)),
        (3, 3, &f.pr(3, "a\nb\nC\n")),
    ]);

    let forecast = rehearse(&f.repo, &s, Some(s.clone()));

    assert_eq!(outcomes(&forecast), ["clean", "unknown", "clean"]);
    assert_eq!(
        forecast.entries[1].outcome,
        Outcome::Unknown {
            reason: UnknownReason::HeadUnfetchable,
        }
    );
    assert_eq!(forecast.entries[2].assuming, ["unknown-entry-deferred"]);
    assert!(!forecast.answered());
}

#[test]
fn a_replaced_head_and_a_moved_base_during_collection_are_stale() {
    let f = QueueFixture::new();
    f.name_origin();
    let h1 = f.pr(1, "a\nB1\nc\n");
    let h2 = f.pr(2, "a\nB2\nc\n");
    let first = f.snapshot(&[(1, 1, &h1), (2, 2, &h2)]);

    // The PR was pushed to while the queue was being read: the second read
    // shows a new head where the first saw the old one.
    let h2_new = f
        .stack
        .branch("pr-2-new", "main", 2, "lib.rs", "a\nB2-new\nc\n");
    let mut second = first.clone();
    second.entries[1].head = h2_new;
    let drift = rehearse(&f.repo, &first, Some(second));
    assert_eq!(outcomes(&drift), ["clean", "stale"]);
    assert_eq!(drift.entries[1].outcome, stale(StaleReason::HeadReplaced));
    assert!(!drift.answered());

    // The default branch moved: every entry is stale, whatever the rehearsal said.
    let moved = f.stack.advance_main("other.txt", "x\n");
    let mut second = first.clone();
    second.base = moved;
    let drift = rehearse(&f.repo, &first, Some(second));
    assert_eq!(outcomes(&drift), ["stale", "stale"]);
    assert_eq!(drift.entries[0].outcome, stale(StaleReason::BaseMoved));
    assert_eq!(drift.first_obstruction, Some(0));
}

#[test]
fn a_base_the_checkout_cannot_fetch_is_unknown() {
    let f = QueueFixture::new();
    f.name_origin();
    let s = Snapshot {
        base: sha(0x77),
        ..f.snapshot(&[(1, 1, &f.pr(1, "A\nb\nc\n"))])
    };
    assert_eq!(
        Replayer::prepare(&f.repo, NWO, &s, Deadline::unbounded())
            .err()
            .unwrap(),
        UnknownReason::BaseUnavailable
    );
}

#[test]
fn a_checkout_of_another_repository_or_none_at_all_cannot_rehearse() {
    let f = QueueFixture::new();
    let s = snap(vec![entry(1, 1, &sha(1))]);
    // `origin` is a local path: no `owner/repo` to confirm, so not accepted.
    assert_eq!(
        Replayer::prepare(&f.repo, NWO, &s, Deadline::unbounded())
            .err()
            .unwrap(),
        UnknownReason::CheckoutMismatch
    );
    let probe = Replayer {
        root: f.repo.clone(),
        deadline: Deadline::unbounded(),
    };
    assert!(!probe.origin_is(NWO), "a local path names no repository");
    f.name_origin();
    assert!(probe.origin_is("ACME/Widgets"), "owner/repo compare case-insensitively");
    assert!(!probe.origin_is("other/repo"));
    assert_eq!(
        Replayer::prepare(&f.repo, "other/repo", &s, Deadline::unbounded())
            .err()
            .unwrap(),
        UnknownReason::CheckoutMismatch
    );

    let dir = tempdir().unwrap();
    assert_eq!(
        Replayer::prepare(dir.path(), NWO, &s, Deadline::unbounded())
            .err()
            .unwrap(),
        UnknownReason::NoCheckout
    );
}

#[test]
fn a_spent_budget_launches_nothing() {
    let f = QueueFixture::new();
    f.name_origin();
    let s = f.snapshot(&[(1, 1, &f.pr(1, "A\nb\nc\n"))]);
    let replayer = Replayer {
        root: f.repo.clone(),
        deadline: Deadline::with_clock(Duration::from_secs(1), || Duration::from_secs(5)),
    };
    assert_eq!(
        replayer.step(&s.base, &s.entries[0]),
        Step::Unknown {
            reason: UnknownReason::DeadlineSpent,
        }
    );
}

// --- The verb ---------------------------------------------------------------

fn env(gh: String, root: &Path) -> Env {
    Env {
        forge: ForgeType::GitHub,
        gh,
        default_repo: Some(NWO.into()),
        root: root.to_path_buf(),
        mode: Ok(ResolvedMergeMode {
            mode: MergeMode::Queue,
            source: MergeModeSource::Config,
        }),
        execution_enabled: true,
    }
}

fn run(env: &Env) -> Report {
    super::super::run(&MergeQueueCmd::Forecast { repo: None }, env)
}

fn forecast_lines(report: &Report) -> String {
    report.stdout.join("\n")
}

/// A checkout with two queued PRs that both edit line 1 of `lib.rs`.
fn conflicting_queue(dir: &Path) -> (QueueFixture, Vec<String>, Report) {
    let f = QueueFixture::new();
    f.name_origin();
    let rows = vec![
        Row::queued(1, 1, &f.pr(1, "A\nb\nc\n")),
        Row::queued(2, 2, &f.pr(2, "Z\nb\nc\n")),
    ];
    let page = queue_json(&f.base, &rows, None);
    let gh = fake_gh(dir, &[(&page, "", 0), (&page, "", 0)]);
    let report = run(&env(gh, &f.repo));
    (f, rows.iter().map(|r| r.head.clone()).collect(), report)
}

#[test]
fn the_verb_prints_the_forecast_and_exits_zero_when_every_entry_answered() {
    let dir = tempdir().unwrap();
    let (f, heads, report) = conflicting_queue(dir.path());
    let [h1, h2] = [heads[0].as_str(), heads[1].as_str()];
    let conflict = format!(
        "merge-queue: forecast entry position=2 PR=#2 head={h2} state=QUEUED result=conflict paths=lib.rs"
    );

    assert_eq!(report.code, 0, "{}", forecast_lines(&report));
    assert!(report.stderr.is_empty());
    assert_eq!(
        report.stdout,
        [
            format!("merge-queue: forecast {NWO} branch=main base={} entries=2", f.base),
            conflict.replace("forecast entry", "forecast first-obstruction"),
            format!(
                "merge-queue: forecast entry position=1 PR=#1 head={h1} state=QUEUED result=clean"
            ),
            conflict,
        ]
    );
    let calls = calls(dir.path());
    assert_eq!(calls.len(), 2, "one read and one recheck: {calls:?}");
    assert!(
        calls
            .iter()
            .all(|c| c.starts_with("api graphql -f query=query") && !c.contains("utation")),
        "reads only: {calls:?}"
    );
    assert_eq!(f.state().1, f.base, "the checkout is still on the base it was cloned at");
}

/// The entry GitHub is processing carries the merge group it built; the verb
/// verifies that group against the snapshot and says when it does not match.
#[test]
fn a_merge_group_is_verified_against_the_snapshot_by_the_verb() {
    let dir = tempdir().unwrap();
    let f = QueueFixture::new();
    f.name_origin();
    let h1 = f.pr(1, "A\nb\nc\n");
    let h2 = f.pr(2, "a\nb\nC\n");
    let group = Group {
        commit: sha(0xaa),
        base: Some(f.base.clone()),
        parents: vec![f.base.clone(), h1.clone()],
    };
    let page = queue_json(
        &f.base,
        &[
            Row::queued(1, 1, &h1).with_group(group.clone()),
            Row::queued(2, 2, &h2),
        ],
        None,
    );
    let gh = fake_gh(dir.path(), &[(&page, "", 0), (&page, "", 0)]);
    let report = run(&env(gh, &f.repo));

    assert_eq!(report.code, 0, "{}", forecast_lines(&report));
    assert!(
        report.stdout[2].ends_with(&format!(
            "state=AWAITING_CHECKS result=clean group={} group-parents=verified",
            sha(0xaa)
        )),
        "{}",
        report.stdout[2]
    );

    // The PR was pushed to after GitHub built its group: the group's parent
    // is a head the queue no longer shows.
    let dir = tempdir().unwrap();
    let stale_group = Group {
        parents: vec![f.base.clone(), sha(0x11)],
        ..group
    };
    let page = queue_json(
        &f.base,
        &[
            Row::queued(1, 1, &h1).with_group(stale_group),
            Row::queued(2, 2, &h2),
        ],
        None,
    );
    let gh = fake_gh(dir.path(), &[(&page, "", 0), (&page, "", 0)]);
    let report = run(&env(gh, &f.repo));

    assert_eq!(report.code, 3, "{}", forecast_lines(&report));
    let line = format!(
        "merge-queue: forecast entry position=1 PR=#1 head={h1} state=AWAITING_CHECKS result=stale reason=merge-group-parents-mismatch replay=clean group={} group-parents=mismatch",
        sha(0xaa)
    );
    assert_eq!(report.stdout[2], line);
    assert_eq!(report.stdout[1], line.replace("forecast entry", "forecast first-obstruction"));
    assert!(
        report.stdout[3].ends_with("result=clean"),
        "nothing is assumed after a stale group: {}",
        report.stdout[3]
    );
}

#[test]
fn an_empty_queue_is_one_read_and_exit_zero() {
    let dir = tempdir().unwrap();
    let page = json!({"data": {"repository": {
        "defaultBranchRef": {"name": "main", "target": {"oid": sha(0xfe)}},
        "mergeQueue": null,
    }}})
    .to_string();
    let root = tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[(&page, "", 0)]);

    let report = run(&env(gh, root.path()));

    assert_eq!(report.code, 0, "{}", forecast_lines(&report));
    assert_eq!(
        report.stdout,
        [
            format!("merge-queue: forecast {NWO} branch=main base={} entries=0", sha(0xfe)),
            "merge-queue: forecast first-obstruction none".to_string(),
        ]
    );
    assert_eq!(calls(dir.path()).len(), 1, "nothing to recheck");
}

#[test]
fn a_queue_that_moved_between_the_reads_is_stale_and_exits_three() {
    let dir = tempdir().unwrap();
    let f = QueueFixture::new();
    f.name_origin();
    let h1 = f.pr(1, "A\nb\nc\n");
    let h2 = f.pr(2, "a\nb\nC\n");
    let first = queue_json(&f.base, &[Row::queued(1, 1, &h1), Row::queued(2, 2, &h2)], None);
    let second = queue_json(
        &f.base,
        &[
            Row::queued(1, 1, &h1),
            Row::queued(2, 2, &h2),
            Row::queued(3, 3, &sha(0xee)),
        ],
        None,
    );
    let gh = fake_gh(dir.path(), &[(&first, "", 0), (&second, "", 0)]);

    let report = run(&env(gh, &f.repo));

    assert_eq!(report.code, 3, "{}", forecast_lines(&report));
    assert_eq!(report.stdout.len(), 5, "{}", forecast_lines(&report));
    assert!(report.stdout[2].ends_with("result=clean"), "{}", report.stdout[2]);
    assert!(report.stdout[3].ends_with("result=clean"), "{}", report.stdout[3]);
    let new = format!(
        "position=3 PR=#3 head={} state=QUEUED result=stale reason=queue-changed",
        sha(0xee)
    );
    assert!(report.stdout[1].ends_with(&new), "{}", report.stdout[1]);
    assert!(report.stdout[4].ends_with(&new), "{}", report.stdout[4]);
}

#[test]
fn a_queue_that_cannot_be_rechecked_is_stale() {
    let dir = tempdir().unwrap();
    let f = QueueFixture::new();
    f.name_origin();
    let page = queue_json(&f.base, &[Row::queued(1, 1, &f.pr(1, "A\nb\nc\n"))], None);
    let gh = fake_gh(dir.path(), &[(&page, "", 0), ("", "", 1)]);

    let report = run(&env(gh, &f.repo));

    assert_eq!(report.code, 3);
    assert_eq!(report.stdout.len(), 3);
    assert!(
        report.stdout[1].ends_with("result=stale reason=recheck-failed"),
        "{}",
        report.stdout[1]
    );
    assert!(
        report.stdout[2].ends_with("result=stale reason=recheck-failed"),
        "{}",
        report.stdout[2]
    );
}

#[test]
fn a_checkout_that_cannot_rehearse_answers_unknown_per_entry() {
    let dir = tempdir().unwrap();
    let page = queue_json(&sha(0xfe), &[Row::queued(1, 1, &sha(1))], None);
    let gh = fake_gh(dir.path(), &[(&page, "", 0)]);
    let root = tempdir().unwrap();

    let report = run(&env(gh, root.path()));

    assert_eq!(report.code, 3);
    assert_eq!(report.stdout.len(), 3);
    assert!(
        report.stdout[2].ends_with("result=unknown reason=no-checkout"),
        "{}",
        report.stdout[2]
    );
    assert_eq!(calls(dir.path()).len(), 1, "an unavailable checkout skips the recheck");

    let f = QueueFixture::new();
    let dir = tempdir().unwrap();
    let gh = fake_gh(dir.path(), &[(&page, "", 0)]);
    let report = run(&env(gh, &f.repo));
    assert!(
        report.stdout[2].ends_with("result=unknown reason=checkout-mismatch"),
        "{}",
        report.stdout[2]
    );
}

#[test]
fn a_queue_that_cannot_be_read_is_the_forge_error_every_verb_reports() {
    let dir = tempdir().unwrap();
    let gh =
        fake_gh(dir.path(), &[("", "gh: HTTP 403: You have exceeded a secondary rate limit", 1)]);
    let root = tempdir().unwrap();

    let report = run(&env(gh, root.path()));

    assert_eq!((report.code, report.stdout.len()), (3, 0));
    assert!(report.stderr[0].contains("RATE_LIMITED"), "{report:?}");
}

#[test]
fn the_verb_refuses_a_gitea_checkout_like_every_other_verb() {
    let dir = tempdir().unwrap();
    let mut e = env(fake_gh(dir.path(), &[("", "", 0)]), dir.path());
    e.forge = ForgeType::Gitea;

    let report = run(&e);

    assert_eq!((report.code, report.stdout.len()), (1, 0));
    assert!(report.stderr[0].contains("UNSUPPORTED_FORGE"), "{report:?}");
    assert!(calls(dir.path()).is_empty(), "nothing was read");
}

#[test]
fn the_forecast_verb_reaches_the_forge_in_every_mode() {
    let direct = Ok(ResolvedMergeMode {
        mode: MergeMode::Direct,
        source: MergeModeSource::Default,
    });
    let invalid = Err(super::super::mode::MergeModeError {
        source: MergeModeSource::Config,
        value: "\"queued\"".into(),
    });
    let cmd = MergeQueueCmd::Forecast { repo: None };
    assert!(cmd.reaches_forge(&direct));
    assert!(cmd.reaches_forge(&Ok(ResolvedMergeMode {
        mode: MergeMode::Queue,
        source: MergeModeSource::Config,
    })));
    assert!(!cmd.reaches_forge(&invalid), "an invalid mode is answered first");
}
