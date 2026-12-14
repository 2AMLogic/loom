use super::*;
use crate::comment_trust::TrustPolicy;
use crate::env_test_support::EnvGuard;
use crate::gh_invocation::test_support::stub;
use crate::step_dispatch::gather::threads::ForgeRepo;
use crate::step_dispatch::gather::{tests::row, MAX_INPUT_READS};
use serde_json::{json, Value};
use std::time::Instant;

fn review(id: u64) -> Value {
    json!({"id": id, "state": "APPROVED", "body": "Reviewed",
        "submitted_at": "2026-12-03T12:05:00Z", "last_edited_at": null,
        "author": {"login": "reviewer", "__typename": "User"}, "authorAssociation": "MEMBER"})
}

#[test]
#[serial_test::serial(loom_config_env)]
fn six_prs_with_101_reviews_charge_every_routed_request_to_the_same_budget() {
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let gh = stub(
        root,
        "gh",
        r#"case "$*" in
    *endCursor=second*) echo second >> requests; cat second ;;
    *) echo first >> requests; cat first ;;
esac"#,
    );
    let _env = EnvGuard::set("LOOM_GH_BIN", gh).and_set("LOOM_FORGE_TYPE", Some("github".as_ref()));
    let reviews: Vec<_> = (1..=101).map(review).collect();
    let response = |nodes: &[Value], cursor: Option<&str>| {
        json!({"data": {"repository": {"pullRequest": {"reviews": {
            "nodes": nodes, "pageInfo": {"endCursor": cursor, "hasNextPage": cursor.is_some()}
        }}}}})
        .to_string()
    };
    fs::write(root.join("first"), response(&reviews[..100], Some("second"))).unwrap();
    fs::write(root.join("second"), response(&reviews[100..], None)).unwrap();
    let fingerprint = ReviewInputs::from_records(&reviews).unwrap().fingerprint;
    let policy = TrustPolicy::default();
    let repo = ForgeRepo::github(root, "o/r");
    let trust = policy.digest();
    let tick = |budget: usize| {
        let budget = Cell::new(budget);
        let reader = ThreadReader {
            repo: &repo,
            policy: &policy,
            trust: &trust,
            tick: Instant::now(),
        };
        let mut complete = Vec::new();
        for pr in 1..=6 {
            let observed = reviews_for_row(&reader, &row(pr, &[], "", true), &budget, |cursor| {
                repo.review_page(pr, cursor)
            });
            if let Some(observed) = observed {
                assert_eq!(observed.fingerprint, fingerprint);
                complete.push(pr);
            }
        }
        complete
    };
    let calls = || fs::read_to_string(root.join("requests")).unwrap();
    assert_eq!(tick(MAX_INPUT_READS), [1, 2, 3]);
    assert_eq!(calls().lines().count(), 6);
    // Another input used the first slot. PR 6's first page cannot be published.
    assert_eq!(tick(MAX_INPUT_READS - 1), [1, 2, 3, 4, 5]);
    assert_eq!(calls().lines().count(), 11);
    assert_eq!(tick(MAX_INPUT_READS), [1, 2, 3, 4, 5, 6]);
    let calls = calls();
    assert_eq!(calls.lines().count(), 12);
    assert_eq!(calls.lines().last(), Some("second"));
    assert_eq!(tick(0), [1, 2, 3, 4, 5, 6], "warm reads are free");
}

#[test]
#[serial_test::serial(loom_config_env)]
fn gitea_resumes_at_its_own_endpoint_and_discards_a_failed_prefix() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let gh = stub(root, "gh", "echo '[]' > gh-used; echo '[]'");
    let _env = EnvGuard::set("LOOM_FORGE_TYPE", "gitea")
        .and_set("GITEA_URL", Some(base.as_ref()))
        .and_set("GITEA_TOKEN", Some("synthetic-token".as_ref()))
        .and_set("GITEA_USERNAME", None)
        .and_set("LOOM_GH_BIN", Some(gh.as_ref()));

    let native = |id, dismissed| {
        json!({"id":id, "state":"APPROVED", "body":"Reviewed",
        "submitted_at":"2026-12-03T12:05:00Z", "dismissed":dismissed,
        "user":{"login":"maintainer"}})
    };
    let first = native(17, false);
    let second = native(18, true);
    let replies = [
        (1, 200, json!([native(1, false)])),
        (2, 503, json!({"message": "temporarily unavailable"})),
        (1, 200, json!([first.clone()])),
        (2, 200, json!([second.clone()])),
    ];
    let server = std::thread::spawn(move || {
        for (page, status, rows) in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert_eq!(
                request,
                format!("GET /api/v1/repos/o/r/pulls/9/reviews?limit=50&page={page} HTTP/1.1\r\n")
            );
            let body = rows.to_string();
            write!(stream, "HTTP/1.1 {status} Response\r\nX-Total-Count: 2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    // Native Gitea reviews identify a user without GitHub's authorAssociation.
    let policy = TrustPolicy::new(
        crate::forge_identity::FleetLogins::default(),
        None,
        vec!["maintainer".into()],
    );
    let repo = ForgeRepo::new(root, "o/r");
    let trust = policy.digest();
    let tick = |slots| {
        let reader = ThreadReader {
            repo: &repo,
            policy: &policy,
            trust: &trust,
            tick: Instant::now(),
        };
        reviews_for_row(&reader, &row(9, &[], "", true), &Cell::new(slots), |cursor| {
            repo.review_page(9, cursor)
        })
    };
    assert!(tick(1).is_none());
    assert!(tick(1).is_none(), "HTTP failure leaves the listing unavailable");
    assert!(tick(2).is_none(), "restart one page per tick after the failure");
    // Short pages can reflect a server-side limit. The advertised total is
    // covered at the second page, so no trailing empty page is asked for.
    let listing = tick(2).unwrap();
    let mut dismissed = second;
    dismissed["state"] = json!("DISMISSED");
    assert_eq!(
        listing.fingerprint,
        ReviewInputs::from_records(&[first, dismissed])
            .unwrap()
            .fingerprint
    );
    assert!(listing.dismissed);
    assert_eq!(tick(0).unwrap().fingerprint, listing.fingerprint);
    server.join().unwrap();
    assert!(!root.join("gh-used").exists());
}

/// Gitea's total counts another reviewer's unsubmitted draft, which the
/// caller is not shown, and the caller's own draft is not an input. The
/// submitted review is read in the two requests the total calls for.
#[test]
#[serial_test::serial(loom_config_env)]
fn gitea_reads_the_visible_review_beside_drafts_the_total_counts() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let gh = stub(root, "gh", "echo '[]' > gh-used; echo '[]'");
    let _env = EnvGuard::set("LOOM_FORGE_TYPE", "gitea")
        .and_set("GITEA_URL", Some(base.as_ref()))
        .and_set("GITEA_TOKEN", Some("synthetic-token".as_ref()))
        .and_set("GITEA_USERNAME", None)
        .and_set("LOOM_GH_BIN", Some(gh.as_ref()));
    let native = |id, state: &str| {
        json!({"id": id, "state": state, "body": "The lock is taken twice.",
        "submitted_at": "2026-12-03T10:51:13Z", "updated_at": "2026-12-03T10:51:17Z",
        "dismissed": false, "user": {"login": "maintainer"}})
    };
    let submitted = native(17, "REQUEST_CHANGES");
    // The visible records are a submitted review, the caller's draft and a
    // reviewer assignment. The total also includes another reviewer's draft.
    let mut assignment = native(19, "REQUEST_REVIEW");
    assignment["body"] = json!("");
    assignment["dismissed"] = json!(true);
    let replies = [
        (1, json!([submitted.clone(), native(18, "PENDING")])),
        (2, json!([assignment])),
    ];
    let server = std::thread::spawn(move || {
        for (page, rows) in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            assert_eq!(
                request,
                format!("GET /api/v1/repos/o/r/pulls/9/reviews?limit=50&page={page} HTTP/1.1\r\n")
            );
            let body = rows.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nX-Total-Count: 4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let policy = TrustPolicy::new(
        crate::forge_identity::FleetLogins::default(),
        None,
        vec!["maintainer".into()],
    );
    let repo = ForgeRepo::new(root, "o/r");
    let trust = policy.digest();
    let reader = ThreadReader {
        repo: &repo,
        policy: &policy,
        trust: &trust,
        tick: Instant::now(),
    };
    let budget = Cell::new(MAX_INPUT_READS);
    let listing = reviews_for_row(&reader, &row(9, &[], "", true), &budget, |cursor| {
        repo.review_page(9, cursor)
    })
    .expect("the visible review is readable");
    assert_eq!(budget.get(), MAX_INPUT_READS - 2);
    assert_eq!(
        listing.fingerprint,
        ReviewInputs::from_records(&[submitted])
            .unwrap()
            .fingerprint
    );
    // Submitted after a hold recorded between its two clocks.
    let hold = "2026-12-03T10:51:14Z".parse().unwrap();
    assert_eq!(listing.predates(hold), Some(false));
    server.join().unwrap();
    assert!(!root.join("gh-used").exists());
}

#[test]
fn invalid_continuations_never_publish_the_partial_reviews() {
    let cursor = || Some(Cursor::GitHub("next".into()));
    for (id, next, total) in [
        (2, cursor(), Some(2)),
        (1, None, Some(2)),
        (2, None, Some(3)),
        (2, None, Some(1)),
    ] {
        let policy = TrustPolicy::default();
        let tmp = tempfile::tempdir().unwrap();
        let row = row(1, &[], "", true);
        let mut pages = [
            ReviewPage {
                records: vec![review(1)],
                next: cursor(),
                total: Some(2),
                hidden: false,
            },
            ReviewPage {
                records: vec![review(id)],
                next,
                total,
                hidden: false,
            },
        ]
        .into_iter();
        let repo = ForgeRepo::github(tmp.path(), "o/r");
        let trust = policy.digest();
        let mut reader = ThreadReader {
            repo: &repo,
            policy: &policy,
            trust: &trust,
            tick: Instant::now(),
        };
        let result = reviews_for_row(&reader, &row, &Cell::new(2), |_| pages.next());
        assert!(result.is_none());
        reader.tick = Instant::now();
        let result = reviews_for_row(&reader, &row, &Cell::new(1), |at| {
            assert!(at.is_none(), "a bad continuation restarts at the first page");
            Some(ReviewPage {
                records: Vec::new(),
                next: None,
                total: None,
                hidden: false,
            })
        });
        assert_eq!(
            result.unwrap().fingerprint,
            ReviewInputs::from_records(&[]).unwrap().fingerprint
        );
    }
}

#[test]
fn a_partial_walk_restarts_when_the_row_or_trust_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let narrow = TrustPolicy::default();
    let wide = TrustPolicy::new(
        crate::forge_identity::FleetLogins::default(),
        None,
        vec!["reviewer".into()],
    );
    let mut row = row(1, &[], "", true);
    let repo = ForgeRepo::github(tmp.path(), "o/r");
    let first_page = |row: &RestIssue, policy: &TrustPolicy| {
        let reader = ThreadReader {
            repo: &repo,
            policy,
            trust: &policy.digest(),
            tick: Instant::now(),
        };
        let result = reviews_for_row(&reader, row, &Cell::new(1), |cursor| {
            assert!(cursor.is_none(), "a different revision starts at page one");
            Some(ReviewPage {
                records: vec![review(1)],
                next: Some(Cursor::GitHub("after-one".into())),
                total: None,
                hidden: false,
            })
        });
        assert!(result.is_none());
    };
    first_page(&row, &narrow);
    row.updated_at = Some("2026-12-04T12:00:00Z".into());
    first_page(&row, &narrow);
    first_page(&row, &wide);
}

/// #16722: an SSH host alias in the remote URL names no API. The reads go
/// to the host `gh` resolves, which is also what keys their caches.
#[test]
#[serial_test::serial(loom_config_env)]
fn github_reads_address_the_api_host_not_the_remotes_ssh_alias() {
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for args in [
        &["init", "-q"][..],
        &["remote", "add", "origin", "git@gh-work:acme/app.git"],
    ] {
        let git = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap();
        assert!(git.success());
    }
    let gh = stub(
        root,
        "gh",
        r#"echo "$*" | tr '\n' ' ' >> requests
echo >> requests
case "$*" in
    *graphql*) echo '{"data":{"repository":{"pullRequest":{"reviews":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}' ;;
    *git/ref/heads/main*) echo '{"object":{"type":"commit","sha":"cccccccccccccccccccccccccccccccccccccccc"}}' ;;
    *issues/5/comments*) printf 'HTTP/2.0 200 OK\r\n\r\n[]\n' ;;
    *) exit 1 ;;
esac"#,
    );
    let policy = TrustPolicy::default();
    let trust = policy.digest();
    let requests = |host: &str| {
        let _env = EnvGuard::set("LOOM_GH_BIN", &gh)
            .and_set("LOOM_FORGE_TYPE", Some("github".as_ref()))
            .and_set("GH_HOST", Some(host.as_ref()));
        let _ = fs::remove_file(root.join("requests"));
        let repo = ForgeRepo::new(root, "acme/app");
        let reader = ThreadReader {
            repo: &repo,
            policy: &policy,
            trust: &trust,
            tick: Instant::now(),
        };
        let pr = row(5, &[], "", true);
        assert!(repo.review_page(5, None).is_some());
        assert!(repo.base_tip("main").is_some());
        assert!(reader.comments(&pr, &Cell::new(1)).is_ok());
        let sent = fs::read_to_string(root.join("requests")).unwrap();
        (repo, sent)
    };
    let (public, sent) = requests("github.com");
    assert_eq!(sent.lines().count(), 3, "{sent}");
    for request in sent.lines() {
        assert!(request.contains("--hostname github.com"), "{request}");
        assert!(!request.contains("gh-work"), "{request}");
    }
    // An Enterprise host is addressed and keyed as itself.
    let (enterprise, sent) = requests("GitHub.Example.com");
    assert_eq!(sent.lines().count(), 3, "{sent}");
    for request in sent.lines() {
        assert!(request.contains("--hostname github.example.com"), "{request}");
    }
    assert!(public != enterprise);
}
