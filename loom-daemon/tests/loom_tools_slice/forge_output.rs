//! Process-boundary checks for role-attempt attribution through the shared forge dispatcher.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use serde_json::json;

use super::traced_attempt::run_in_attempt;
use super::{base, managed_checkout, recording_gh_allowed, run, shim_run, DAEMON, TOOLS};

fn forge(home: &Path, repo: &Path, bin: &Path) -> Command {
    let mut cmd = base(TOOLS, home, repo);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LOOM_GH_BIN", bin.join("gh"))
        .env("TMPDIR", home)
        .arg("forge");
    cmd
}

// Keep the existing permission probe fixture, and intercept just the operation under test.
fn with_gh_stub(home: &Path, handler: &str) -> std::path::PathBuf {
    let (bin, _) = recording_gh_allowed(home, "", None);
    let gh = bin.join("gh");
    fs::rename(&gh, bin.join("fixture-gh")).unwrap();
    fs::write(&gh, format!("#!/bin/sh\nset -eu\n{handler}\nexec fixture-gh \"$@\"\n")).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[test]
fn protected_second_review_rules_out_ordinary_approvals_from_labels_alone() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    // Only the label read answers; the pull and comment reads fail.
    let bin = with_gh_stub(
        home,
        r#"
case "$1 $2" in
    'api repos/acme/widgets/issues/7/labels?per_page=100') echo '[{"name":"loom:pr"}]'; exit 0 ;;
    'api repos/acme/widgets/pulls/7'|'api repos/acme/widgets/issues/7/comments'*) exit 1 ;;
esac"#,
    );
    let mut cmd = base(DAEMON, home, &repo);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LOOM_WRITE_SCOPE_CACHE_DIR", home.join("write-scope"))
        .args([
            "forge",
            "verdict-proof",
            "7",
            "--protected-second-review",
            "--for-runtime",
            "codex",
        ]);
    let out = run(cmd, None);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("not-protected-hold-stage"), "{stdout}");
}

/// #17858: an explicit proof against another repository reads that
/// repository's review policy, and an unmanaged one is unread.
#[test]
fn protected_second_review_uses_the_target_repositorys_review_policy() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let target = home.join("gadgets");
    fs::create_dir_all(target.join(".loom")).unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/gadgets.git",
        ],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(&target)
            .args(args)
            .status();
        assert!(status.unwrap().success());
    }
    // App-only with one App is refused, so reaching it reads as unread.
    let invalid = json!({"ratificationLane": {"reviewApps": {
        "counts": "reviews",
        "ee": {"accountId": 1, "endpoint": "https://app.example/reviews"},
    }}});
    fs::write(target.join(".loom/config.json"), invalid.to_string()).unwrap();
    let bin = with_gh_stub(
        home,
        r#"
case "$1 $2" in
    'api repos/acme/gadgets/issues/7/labels?per_page=100') echo '[{"name":"loom:pr"},{"name":"loom:blocked"}]'; exit 0 ;;
    'api repos/acme/gadgets/pulls/7') echo '{"number":7,"state":"open","comments":0,"labels":[]}'; exit 0 ;;
    'api repos/acme/gadgets/issues/7/comments') echo '[]'; exit 0 ;;
esac"#,
    );
    let registry = home.join("workspaces.json");
    for (roots, reason) in [
        (json!([]), "not a repository this installation manages"),
        (json!([{"root": target}]), "the key review history could not be read"),
    ] {
        fs::write(&registry, json!({"version": 1, "workspaces": roots}).to_string()).unwrap();
        let mut cmd = base(DAEMON, home, &repo);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", home.join("write-scope"))
            .env("LOOM_WORKSPACES_PATH", &registry)
            .args([
                "forge",
                "verdict-proof",
                "7",
                "--repo",
                "acme/gadgets",
                "--protected-second-review",
                "--for-runtime",
                "codex",
            ]);
        let out = run(cmd, None);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(reason), "{out:?}");
    }
}

#[test]
fn explicit_doctor_recovery_honors_the_target_app_review_cap() {
    const APPROVED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PUSHED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let target = managed_checkout(&home.join("target"), "https://github.com/acme/gadgets.git");
    let registry = home.join("workspaces.json");
    fs::write(
        &registry,
        json!({"version": 1, "workspaces": [{"root": repo}, {"root": target}]}).to_string(),
    )
    .unwrap();
    let target_config = target.join(".loom/config.json");
    fs::write(
        &target_config,
        json!({"ratificationLane":{"reviewApps":{
            "counts": "reviews",
            "ee": {"accountId": 1, "endpoint": "https://ee.example/reviews"},
            "market": {"accountId": 2, "endpoint": "https://market.example/reviews"}
        }}})
        .to_string(),
    )
    .unwrap();
    let comment = |id, body: String| {
        json!({
            "id": id, "body": body, "created_at": "2026-12-25T00:00:00Z",
            "user": {"login":"maintainer", "type":"User"}, "author_association":"MEMBER"
        })
    };
    let comments = [
        comment(1, format!("<!-- loom:verdict-sha sha={APPROVED} verdict=approved -->")),
        comment(
            2,
            format!(
                "<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={APPROVED} -->"
            ),
        ),
        comment(
            3,
            format!("<!-- loom:held-doctor-review from={APPROVED} to={PUSHED} hold=2 -->"),
        ),
    ];
    fs::write(home.join("comments.json"), json!(comments).to_string()).unwrap();
    let reviews: Vec<_> = (1..=5)
        .map(|id| {
            let head = format!("{id:040x}");
            json!({
                "id": id, "state": "CHANGES_REQUESTED", "commit_id": head,
                "submitted_at": format!("2026-12-26T00:0{id}:00Z"),
                "user": {"id": 1, "login": "ee[bot]"}, "html_url": format!("https://example/r/{id}"),
                "body": format!("<!-- RATIFY-KEY: ee verdict=request-changes block=acme/gadgets#7 sha={head} reviewer=ratification-ee date=2026-12-26T00:00:00Z -->")
            })
        })
        .collect();
    fs::write(home.join("reviews.json"), json!(reviews).to_string()).unwrap();
    fs::write(
        home.join("pull.json"),
        json!({
            "head": {"sha": PUSHED}, "state": "open", "body": "",
            "labels": [{"name": "loom:pr"}, {"name": "loom:blocked"}]
        })
        .to_string(),
    )
    .unwrap();
    let bin = with_gh_stub(
        home,
        r#"
case " $* " in
    *' repos/acme/gadgets/pulls/7/reviews?'*)
        touch "$HOME/read-reviews"
        printf 'HTTP/2 200 OK\r\n\r\n'
        cat "$HOME/reviews.json"
        exit 0 ;;
    *' repos/acme/gadgets/pulls/7 '*) cat "$HOME/pull.json"; exit 0 ;;
    *' repos/acme/gadgets/issues/7/comments?'*) cat "$HOME/comments.json"; exit 0 ;;
esac"#,
    );
    let recover = |passed_policy: &str| {
        let mut cmd = base(DAEMON, home, &repo);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOOM_GH_BIN", bin.join("gh"))
            .env("LOOM_WORKSPACES_PATH", &registry)
            .env("LOOM_PRIVATE_CLONE", &target)
            .env("LOOM_DISPATCHED_REVIEW_APPS", passed_policy)
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", home.join("write-scope"))
            .env("LOOM_VERDICT_LOCK_DIR", home.join("locks"))
            .args([
                "forge",
                "doctor-handback",
                "7",
                "--repo",
                "acme/gadgets",
                "--expected-head-sha",
                PUSHED,
                "--recover-held",
                "--deadline-secs",
                "10",
            ]);
        run(cmd, None)
    };
    let out = recover(r#"{"counts":"reviews","ee":1,"market":2}"#);
    assert_eq!(out.status.code(), Some(10), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("NO-HELD-REVIEW"), "{out:?}");
    assert!(home.join("read-reviews").exists());

    // With comments-only policy the intent reaches the merge-idle guard.
    // This fixture omits auto_merge, so the guard stops before label writes.
    fs::write(&target_config, "{}").unwrap();
    let out = recover(r#"{"counts":"comments"}"#);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("held repair remains pending"),
        "{out:?}"
    );
    assert!(!fs::read_to_string(home.join("gh.log"))
        .unwrap()
        .contains("api -X "));
}

#[test]
fn hold_migration_uses_target_comment_trust_and_fleet_roster() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let target = managed_checkout(&home.join("target"), "https://github.com/acme/gadgets.git");
    let registry = home.join("workspaces.json");
    fs::write(
        &registry,
        json!({"version": 1, "workspaces": [{"root": repo}, {"root": target}]}).to_string(),
    )
    .unwrap();
    for (root, login) in [(&repo, "invoking-bot"), (&target, "target-bot")] {
        let config = json!({"forge":{"identities":{"legacyLogins":[login]}}});
        fs::write(root.join(".loom/config.json"), config.to_string()).unwrap();
    }
    let bin = with_gh_stub(
        home,
        r#"
case " $* " in
    *' repos/acme/gadgets/issues?state=open&labels=loom%3Aoperator&'*)
        printf '%s\n' '[7,["loom:operator"],true]' '[8,["loom:operator"],true]' '[9,["loom:operator"],true]'
        exit 0 ;;
    *' repos/acme/gadgets/issues?state=open&'*) exit 0 ;;
    *' repos/acme/gadgets/issues/7/comments?'*|*' repos/acme/gadgets/issues/8/comments?'*) bot=target-bot ;;
    *' repos/acme/gadgets/issues/9/comments?'*) bot=invoking-bot ;;
    *' repos/acme/gadgets/issues/7/events?'*|*' repos/acme/gadgets/issues/9/events?'*) actor=target-bot ;;
    *' repos/acme/gadgets/issues/8/events?'*) actor=invoking-bot ;;
    *) exit 64 ;;
esac
if [ -n "${bot:-}" ]; then
    printf '[{"id":1,"body":"<!-- champion:merge-risk-hold -->","user":{"login":"%s[bot]","type":"Bot"},"author_association":"NONE"}]\n' "$bot"
elif [ -n "${actor:-}" ]; then
    printf '[{"event":"labeled","label":{"name":"loom:operator"},"actor":{"login":"%s[bot]"}}]\n' "$actor"
fi
exit 0"#,
    );
    let mut cmd = base(DAEMON, home, &repo);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LOOM_GH_BIN", bin.join("gh"))
        .env("LOOM_WORKSPACES_PATH", &registry)
        .env("LOOM_PRIVATE_CLONE", &target)
        .env("LOOM_DISPATCHED_REVIEW_APPS", r#"{"counts":"comments"}"#)
        .args([
            "labels",
            "migrate",
            "--holds",
            "--repo",
            "acme/gadgets",
            "--json",
        ]);
    let out = run(cmd, None);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["repos"][0]["summary"]["holds"], 1, "{report}");
    assert_eq!(report["repos"][0]["summary"]["untouched"], 2, "{report}");
    assert_eq!(report["repos"][0]["events"][0]["item"], 7, "{report}");
}

#[test]
fn verdict_proof_requires_every_distinct_github_comment() {
    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
case "$1 $2" in
    'api repos/acme/widgets/pulls/7') exec cat "$HOME/pull.json" ;;
    'api repos/acme/widgets/issues/7/labels?per_page=100') echo '[{"name":"loom:pr"},{"name":"loom:blocked"}]'; exit 0 ;;
    'api repos/acme/widgets/issues/7/comments') test "$3" = --paginate; exec cat "$HOME/pages.json" ;;
    'api repos/acme/widgets/issues/7') touch "$HOME/extra-issue-read"; exit 1 ;;
esac"#,
    );
    let check = |count: Option<u32>, pages: &str, judge, champion| {
        let mut pull = json!({
            "number": 7, "state": "open", "body": null,
            "head": {"sha": HEAD, "ref": "topic", "repo": {"full_name": "acme/widgets"}},
            "labels": [{"name": "loom:pr"}, {"name": "loom:blocked"}],
        });
        if let Some(count) = count {
            pull["comments"] = json!(count);
        }
        fs::write(home.join("pull.json"), pull.to_string()).unwrap();
        fs::write(home.join("pages.json"), pages).unwrap();
        for (args, (code, reason)) in [
            (
                &[
                    "forge",
                    "verdict-proof",
                    "7",
                    "--protected-second-review",
                    "--for-runtime",
                    "codex",
                ][..],
                judge,
            ),
            (&["forge", "distinct-runtime-approvals", "7", "--head", HEAD], champion),
        ] {
            let out = shim_run(DAEMON, home, &repo, &bin, args, None);
            assert_eq!(out.status.code(), Some(code), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stdout).contains(reason), "{out:?}");
        }
        assert_eq!(home.join("extra-issue-read").exists(), count.is_none());
    };

    let unread = (1, "UNREAD");
    let incomplete = (10, "no-attributed-approval");
    check(Some(1), "[]", unread, unread);
    check(Some(0), "[]", (0, "not-waiting-protected-hold"), incomplete);

    // gh --paginate emits adjacent arrays. Untrusted rows count toward the
    // total and their IDs must be distinct even though their bodies are ignored.
    let first: Vec<_> = (1..=30)
        .map(|id| json!({"id": id, "author_association": "NONE"}))
        .collect();
    let first = serde_json::Value::Array(first);
    let hold = json!([{
        "id": 31, "author_association": "MEMBER",
        "body": format!("<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->"),
    }]);
    check(Some(31), &format!("{first}\n{hold}"), incomplete, incomplete);
    let overlap = json!([first[29]]);
    check(Some(31), &format!("{first}\n{overlap}"), unread, unread);

    // If only the issue could supply a count, a failed issue read is unread.
    check(None, "[]", unread, unread);
}

#[test]
fn protected_second_review_requires_a_readable_eligible_pr_snapshot() {
    use loom_daemon::comment_trust::TrustPolicy;
    use loom_daemon::forge_pull_listing::RestPull;
    use loom_daemon::work_finder::step_item::{
        classify, Inputs, IssueInput, PassReason, PullInput, PullMarkers, RepoInput, Step,
        TrustedComments, Verdict,
    };

    const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
    const REPO: &str = "acme/widgets";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
case "$1 $2" in
    'api repos/acme/widgets/pulls/7') exec cat "$HOME/pull.json" ;;
    'api repos/acme/widgets/issues/7/labels?per_page=100') exec cat "$HOME/labels.json" ;;
    'api repos/acme/widgets/issues/7/comments') exec cat "$HOME/comments.json" ;;
    'api repos/acme/widgets/issues/42') exec cat "$HOME/issue.json" ;;
    'api repos/acme/widgets/issues/23') echo '{"number":23,"state":"open","labels":[]}'; exit 0 ;;
esac"#,
    );
    let live_lease = json!({
        "id": 4,
        "updated_at": chrono::Utc::now().to_rfc3339(),
        "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
        "body": "<!-- loom:pr-lease role=judge host=host-codex sweep=step-judge-7-200 step=judge runtime=codex -->",
    });
    let mut comments = json!([
        {
            "id": 1,
            "user": {"login": "loom-fleet-dispatch[bot]", "type": "Bot"},
            "body": "<!-- loom:pr-lease role=judge host=host-a sweep=step-judge-7-100 step=judge runtime=claude -->",
        },
        {
            "id": 2,
            "author_association": "MEMBER",
            "body": format!("review\n\n<!-- loom:verdict-nonce=n2 -->\n<!-- loom:verdict-runtime runtime=claude session=step-judge-7-100 -->\n<!-- loom:verdict-sha sha={HEAD} verdict=approved -->"),
        },
        {
            "id": 3,
            "author_association": "MEMBER",
            "body": format!("<!-- champion:merge-risk-hold -->\n<!-- champion:hold-state head={HEAD} -->\n<!-- champion:protected-merge state=waiting head={HEAD} -->"),
        }
    ]);
    fs::write(home.join("comments.json"), comments.to_string()).unwrap();
    fs::write(
        repo.join(".loom/config.json"),
        r#"{"autonomous":{"workFinder":{"extraSkipLabels":["codex-pilot"]}}}"#,
    )
    .unwrap();
    let waiting = json!({
        "number": 7,
        "state": "open",
        "body": null,
        "head": {"sha": HEAD, "ref": "topic", "repo": {"full_name": "acme/widgets"}},
        "labels": [{"name": "loom:pr"}, {"name": "loom:blocked"}],
    });
    let check_snapshot = |pull: &serde_json::Value, code, reason| {
        fs::write(home.join("pull.json"), pull.to_string()).unwrap();
        let labels = if pull["labels"].is_array() {
            pull["labels"].clone()
        } else {
            json!(null)
        };
        fs::write(home.join("labels.json"), labels.to_string()).unwrap();
        let mut cmd = base(DAEMON, home, &repo);
        cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", home.join("write-scope"))
            .env("LOOM_SWEEP_RUN_ID", "step-judge-7-200")
            .env("LOOM_LEASE_HOST_ID", "host-codex")
            .env("LOOM_LEASE_PUBLISH_HOSTNAME", "1")
            .args([
                "forge",
                "verdict-proof",
                "7",
                "--protected-second-review",
                "--for-runtime",
                "codex",
            ]);
        let out = run(cmd, None);
        assert_eq!(out.status.code(), Some(code), "{pull}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(reason), "{pull}: {stdout}");
    };
    for (state, code, reason) in [
        (Some(json!("open")), 10, "awaiting-second-runtime"),
        (Some(json!("closed")), 0, "closed-pr"),
        (None, 1, "the PR's state could not be read"),
        (Some(json!(123)), 1, "the PR's state could not be read"),
        (Some(json!("unexpected")), 1, "the PR's state could not be read"),
    ] {
        let mut pull = waiting.clone();
        if let Some(state) = state {
            pull["state"] = state;
        } else {
            pull.as_object_mut().unwrap().remove("state");
        }
        check_snapshot(&pull, code, reason);
    }

    // The same protected PR and first approval, with only the linked issue changing.
    let mut closing = waiting.clone();
    closing["body"] = json!("Closes #42");
    let set_issue = |issue: serde_json::Value| {
        fs::write(home.join("issue.json"), issue.to_string()).unwrap();
    };
    for (labels, code, reason) in [
        (json!([]), 10, "awaiting-second-runtime"),
        (json!([{"name":"loom:operator"}]), 0, "operator"),
        (json!([{"name":"loom:frozen"}]), 0, "frozen"),
        (json!([{"name":"codex-pilot"}]), 0, "host-skip-label"),
        (json!([{"name":"loom:treating"}]), 0, "claimed"),
        (json!([{"name":"loom:building"}]), 10, "awaiting-second-runtime"),
    ] {
        set_issue(json!({"number": 42, "state": "open", "labels": labels}));
        check_snapshot(&closing, code, reason);
    }
    set_issue(json!({"number": 42, "state": "open"}));
    check_snapshot(&closing, 1, "issue #42");
    set_issue(json!({"number": 42, "state": "closed", "labels": [{"name":"loom:frozen"}]}));
    check_snapshot(&closing, 10, "awaiting-second-runtime");
    set_issue(
        json!({"number": 42, "state":"open", "pull_request": {}, "labels":[{"name":"loom:frozen"}]}),
    );
    check_snapshot(&closing, 10, "awaiting-second-runtime");

    set_issue(json!({"number": 42, "state": "open", "labels": [{"name":"loom:operator"}]}));
    closing["body"] = json!("Closes #23 and resolves #42");
    check_snapshot(&closing, 0, "operator");
    let mut missing_links = waiting.clone();
    missing_links.as_object_mut().unwrap().remove("body");
    check_snapshot(&missing_links, 1, "issue links could not be read");
    missing_links = waiting.clone();
    missing_links["head"].as_object_mut().unwrap().remove("ref");
    check_snapshot(&missing_links, 1, "issue links could not be read");
    let mut mention = waiting.clone();
    mention["body"] = json!("Part of #42");
    check_snapshot(&mention, 10, "awaiting-second-runtime");
    mention["head"]["ref"] = json!("feature/issue-42");
    check_snapshot(&mention, 0, "operator");
    mention["head"]["repo"] = json!(null);
    check_snapshot(&mention, 0, "operator-link-unverified");
    // Feed one waiting PR and its linked issue to both entry points. Freeze
    // propagates through partial links; operator authority requires a close.
    let policy = TrustPolicy::for_root(&repo);
    let trusted = TrustedComments::filtered(&policy, comments.as_array().unwrap().clone());
    let markers = PullMarkers::from_trusted(&trusted, REPO, 7);
    let judge = Verdict::Step(Step::Judge);
    let operator = Verdict::Pass(PassReason::Operator);
    let frozen = Verdict::Pass(PassReason::Frozen);
    let mut declared = waiting.clone();
    for (body, issue_label, expected) in [
        ("Closes #42", "loom:operator", operator),
        ("**Closes:** #42", "loom:operator", operator),
        ("**Part of:** #42", "loom:frozen", frozen),
        ("**Part of:** #42", "loom:operator", judge),
        ("_Contributes to_ #42", "loom:frozen", frozen),
        ("Closes acme/widgets#42", "loom:operator", operator),
        ("**Closes:** ACME/Widgets#42", "loom:operator", operator),
        ("Part of #42, closes ACME/Widgets#42", "loom:operator", operator),
        ("Closes other/repo#42", "loom:frozen", judge),
        ("Closes https://github.com/acme/widgets/issues/42", "loom:operator", operator),
        ("**Closes:** https://github.com/ACME/Widgets/issues/42.", "loom:frozen", frozen),
        ("Closes https://github.com/other/repo/issues/42", "loom:frozen", judge),
        (
            "Example: `Closes https://github.com/acme/widgets/issues/42`",
            "loom:operator",
            judge,
        ),
        (
            "Example:\n\n```\nCloses https://github.com/acme/widgets/issues/42\n```\n",
            "loom:frozen",
            judge,
        ),
        ("Example: `Closes #42`", "loom:operator", judge),
        ("Example:\n\n```\nCloses #42\n```\n", "loom:frozen", judge),
        ("Part of acme/widgets#42", "loom:operator", judge),
    ] {
        declared["body"] = json!(body);
        set_issue(json!({"number": 42, "state": "open", "labels": [{"name":issue_label}]}));
        let pull: RestPull = serde_json::from_value(declared.clone()).unwrap();
        let items = classify(&Inputs {
            issues: vec![IssueInput {
                number: 42,
                labels: vec![issue_label.into()],
                ..IssueInput::default()
            }],
            pulls: vec![PullInput::from_rest(
                &pull,
                REPO,
                &policy,
                false,
                markers.clone(),
            )],
            repo: RepoInput {
                slug: REPO.into(),
                github_issue_urls: true,
                ..RepoInput::default()
            },
            ..Inputs::default()
        });
        let dispatched = items.iter().find(|item| item.pr == Some(7)).unwrap();
        assert_eq!(dispatched.verdict, expected, "dispatch for {body:?}");
        let (code, reason) = match expected {
            Verdict::Pass(reason) => (0, reason.as_str()),
            Verdict::Step(_) => (10, "awaiting-second-runtime"),
        };
        check_snapshot(&declared, code, reason);
    }
    let mut fork = closing.clone();
    fork["head"]["repo"]["full_name"] = json!("fork/widgets");
    fork["author_association"] = json!("NONE");
    fork["user"] = json!({"login":"outside", "type":"User"});
    check_snapshot(&fork, 10, "awaiting-second-runtime");

    // Hold the first approval and head fixed while live PR labels change after dispatch.
    let with_label = |label| {
        let mut pull = waiting.clone();
        pull["labels"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": label}));
        pull
    };
    check_snapshot(&with_label("codex-pilot"), 0, "host-skip-label");
    check_snapshot(&with_label("loom:treating"), 0, "claimed:");
    check_snapshot(&with_label("loom:reviewing"), 0, "claimed:");
    check_snapshot(&with_label("loom:building"), 10, "awaiting-second-runtime");

    comments.as_array_mut().unwrap().push(live_lease);
    fs::write(home.join("comments.json"), comments.to_string()).unwrap();
    let reviewing = with_label("loom:reviewing");
    check_snapshot(&reviewing, 10, "awaiting-second-runtime");
    let mut treating = reviewing.clone();
    treating["labels"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "loom:treating"}));
    check_snapshot(&treating, 0, "claimed:");
    comments[3]["body"] = json!("<!-- loom:pr-lease role=judge host=host-peer sweep=step-judge-7-200 step=judge runtime=codex -->");
    fs::write(home.join("comments.json"), comments.to_string()).unwrap();
    check_snapshot(&reviewing, 0, "claimed:");

    let mut pull = waiting.clone();
    pull.as_object_mut().unwrap().remove("labels");
    check_snapshot(&pull, 1, "the PR's labels could not be read");
    let mut malformed = waiting.clone();
    malformed["labels"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": null}));
    check_snapshot(&malformed, 1, "the PR's labels could not be read");
    pull["labels"] = json!({"labels": []});
    check_snapshot(&pull, 1, "the PR's labels could not be read");
    pull["labels"] = json!([]);
    check_snapshot(&pull, 0, "not-protected-hold-stage");

    // Ordinary proof still reports review evidence when the snapshot has no state.
    let mut pull = waiting;
    pull.as_object_mut().unwrap().remove("state");
    fs::write(home.join("pull.json"), pull.to_string()).unwrap();
    let out = shim_run(DAEMON, home, &repo, &bin, &["forge", "verdict-proof", "7"], None);
    assert_eq!(out.status.code(), Some(10), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("awaiting-second-runtime"),
        "{out:?}"
    );
}

#[test]
fn create_inherits_stdin_on_success_and_failure() {
    for entity in ["issue", "pr"] {
        for (status, path) in [(0, "-"), (0, "/dev/stdin"), (1, "-"), (1, "/dev/stdin")] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path();
            let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
            let bin = with_gh_stub(
                home,
                r#"
if [ "$2" = create ]; then
    test "$3" = --body-file
    test "$4" = "$BODY_PATH"
    cat "$4" > "$HOME/body"
    exit "$CREATE_STATUS"
fi"#,
            );
            let mut cmd = forge(home, &repo, &bin);
            cmd.args([entity, "create", "--body-file", path])
                .env("BODY_PATH", path)
                .env("CREATE_STATUS", status.to_string());
            let body = " first line\r\n\0second λ line\n\n";
            let out = run(cmd, Some(body));
            assert_eq!(out.status.code(), Some(status), "{entity} create: {out:?}");
            assert_eq!(fs::read(home.join("body")).unwrap(), body.as_bytes());
        }
    }
}

#[test]
fn selector_lookup_uses_the_write_repository_and_requires_an_ambient_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
if [ "$1 $2" = 'pr view' ]; then
    printf '%s\n' "$@" >> "$HOME/lookup"
    for last do :; done
    if [ "${last}" = number ]; then
        echo '{"number":42}'
    else
        labels='[]'
        if test -f "$HOME/edited"; then labels='[{"name":"ready"}]'; fi
        printf '{"number":42,"url":"https://github.com/acme/widgets/pull/42","state":"OPEN","labels":%s}\n' "$labels"
    fi
    exit 0
fi
if [ "$1 $2" = 'pr edit' ]; then
    touch "$HOME/edited"
    exit 0
fi"#,
    );
    let lookup = home.join("lookup");
    for (args, selector, key, value) in [
        (
            vec![
                "pr",
                "edit",
                "-R",
                "acme/widgets",
                "topic",
                "--add-label",
                "ready",
            ],
            "topic",
            "loom.output.labels",
            "42:+ready",
        ),
        (
            vec!["pr", "comment", "--repo=acme/widgets", "--body", "fixture"],
            "",
            "loom.output.comments",
            "42",
        ),
    ] {
        let mut cmd = forge(home, &repo, &bin);
        cmd.args(&args);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(!lookup.exists(), "untraced write ran a selector lookup");
        let _ = fs::remove_file(home.join("edited"));
        let (out, attrs) = run_in_attempt(&mut cmd);
        assert!(out.status.success(), "{out:?}");
        let words = fs::read_to_string(&lookup).unwrap();
        let mut expected = vec!["pr", "view", "--repo", "acme/widgets"];
        if !selector.is_empty() {
            expected.push(selector);
        }
        if selector.is_empty() {
            expected.extend(["--json", "number"]);
        } else {
            expected.extend([
                "--json",
                "number,url,state,labels",
                "pr",
                "view",
                "https://github.com/acme/widgets/pull/42",
                "--json",
                "number,url,state,labels",
            ]);
        }
        assert_eq!(words.lines().collect::<Vec<_>>(), expected);
        assert_eq!(attrs.get(key).map(String::as_str), Some(value));
        fs::remove_file(&lookup).unwrap();
    }
}

#[test]
fn patching_a_footer_never_credits_creation() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let fail = home.join("fail-patch");
    let (bin, log) = recording_gh_allowed(home, "initial body", Some(&fail));
    for (kind, key) in [
        ("issues", "loom.output.issues_created"),
        ("pull", "loom.output.prs_opened"),
    ] {
        let url = format!("https://github.com/acme/widgets/{kind}/7");
        let mut cmd = forge(home, &repo, &bin);
        cmd.args(["comment", "--patch-created", &url]);
        fs::write(&fail, "").unwrap();
        let (out, attrs) = run_in_attempt(&mut cmd);
        assert!(!out.status.success(), "{out:?}");
        assert!(fs::read_to_string(&log).unwrap().contains("-X PATCH"));
        assert!(!attrs.contains_key(key));
        fs::remove_file(&fail).unwrap();
        let (out, attrs) = run_in_attempt(&mut cmd);
        assert!(out.status.success(), "{out:?}");
        assert!(!attrs.contains_key(key));
    }
}

#[test]
fn help_and_queued_or_already_merged_prs_do_not_count_as_writes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
case "$1 $2" in
    'pr view')
        printf '{"number":7,"url":"https://github.com/acme/widgets/pull/7","labels":[],"state":"%s"}' "$(cat "$HOME/state")"
        exit 0 ;;
    'pr merge')
        test "$MERGE" != yes || echo MERGED > "$HOME/state"
        exit 0 ;;
esac"#,
    );
    for (before, merge, expected) in [
        ("OPEN", "no", None),
        ("OPEN", "yes", Some("7")),
        ("MERGED", "yes", None),
    ] {
        fs::write(home.join("state"), before).unwrap();
        let mut cmd = forge(home, &repo, &bin);
        cmd.args(["pr", "merge", "7"]).env("MERGE", merge);
        let (out, attrs) = run_in_attempt(&mut cmd);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(attrs.get("loom.output.merges").map(String::as_str), expected);
    }
    for (entity, args) in [
        ("pr", vec!["merge", "7", "--help"]),
        ("pr", vec!["edit", "7", "--add-label", "ready", "-h"]),
        ("issue", vec!["comment", "7", "--help"]),
    ] {
        let mut cmd = forge(home, &repo, &bin);
        cmd.arg(entity).args(args).env("MERGE", "no");
        let (out, attrs) = run_in_attempt(&mut cmd);
        assert!(out.status.success(), "{out:?}");
        assert!(!attrs.keys().any(|k| k.starts_with("loom.output.")));
    }
}

#[test]
fn graphql_input_is_forwarded_verbatim_and_only_successful_mutations_count() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
if [ "$1 $2" = 'api graphql' ]; then
    cat "$4" > "$HOME/received"
    exit "$GH_EXIT"
fi"#,
    );
    for path in ["-", "request.json"] {
        for (operation, exit) in [("Change", 0), ("Read", 0), ("Change", 1)] {
            let body = format!(
                r#"  {{"query":"query Read {{ viewer {{ id }} }} mutation Change {{ touch }}","operationName":"{operation}","variables":{{"private":"sample"}}}}
"#
            );
            fs::write(repo.join("request.json"), &body).unwrap();
            let mut cmd = base("sh", home, &repo);
            cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("LOOM_GH_BIN", bin.join("gh"))
                .env("GH_EXIT", exit.to_string())
                .args([
                    "-c",
                    "cat request.json | \"$@\"",
                    "test",
                    super::DAEMON,
                    "gh",
                    "api",
                    "graphql",
                    "--input",
                    path,
                ]);
            let (out, attrs) = run_in_attempt(&mut cmd);
            assert_eq!(out.status.code(), Some(exit), "{out:?}");
            assert_eq!(fs::read(home.join("received")).unwrap(), body.as_bytes());
            assert_eq!(
                attrs
                    .get("loom.output.unattributed_writes")
                    .map(String::as_str),
                (operation == "Change" && exit == 0).then_some("1")
            );
            assert!(!attrs.values().any(|value| value.contains("sample")));
        }
    }
}

#[test]
fn reconciled_issue_does_not_count_as_created() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
case "$1 $2" in
  'issue create') echo 'HTTP 502: Bad Gateway' >&2; exit 1 ;;
  'api repos/acme/widgets/issues?state='*) echo '[{"title":"candidate","html_url":"https://github.com/acme/widgets/issues/9"}]'; exit 0 ;;
esac"#,
    );
    let mut cmd = forge(home, &repo, &bin);
    cmd.args(["create-issue", "--title", "candidate", "--body", "fixture"]);
    let (out, attrs) = run_in_attempt(&mut cmd);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "https://github.com/acme/widgets/issues/9"
    );
    assert!(!attrs.contains_key("loom.output.issues_created"));
}

#[test]
fn idempotent_and_partial_label_operations_record_only_successful_deltas() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let repo = managed_checkout(home, "https://github.com/acme/widgets.git");
    let bin = with_gh_stub(
        home,
        r#"
case "$*" in *"-X DELETE"*) echo 'HTTP 403: delete refused' >&2; exit 1;; esac"#,
    );
    fs::write(home.join("decision"), super::DECISION).unwrap();

    for (args, hold) in [
        (
            vec![
                "park-record",
                "apply",
                "--issue",
                "7",
                "--reason",
                "fixture",
            ],
            "loom:blocked",
        ),
        (
            vec!["operator-decision", "apply", "7", "--input", "../decision"],
            "loom:operator",
        ),
    ] {
        for retry in [false, true] {
            let labels = if retry {
                vec![hold]
            } else {
                vec!["loom:building"]
            };
            let labels: Vec<_> = labels
                .into_iter()
                .map(|name| serde_json::json!({"name":name}))
                .collect();
            fs::write(
                home.join("issue.json"),
                serde_json::json!({"body":"fixture","state":"open","labels":labels}).to_string(),
            )
            .unwrap();
            let mut cmd = base(TOOLS, home, &repo);
            cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("LOOM_GH_BIN", bin.join("gh"))
                .args(&args)
                .args(["--repo", "acme/widgets", "--remove-label", "loom:building"]);
            let (out, attrs) = run_in_attempt(&mut cmd);
            assert_eq!(out.status.success(), retry, "{out:?}");
            let delta = format!("7:+{hold}");
            assert_eq!(
                attrs.get("loom.output.labels").map(String::as_str),
                (!retry).then_some(delta.as_str()),
                "{out:?}"
            );
        }
    }
}
