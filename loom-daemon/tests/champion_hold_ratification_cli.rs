//! Reader policy through the production Champion verb on a host with no posting lane.
#![cfg(unix)]

use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn reader_only_host_requires_verified_reviews_under_its_configured_policy() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir(root.join(".loom")).unwrap();
    // `--repo` binds the policy to a checkout of that repository.
    let checkout = |dir: &std::path::Path, nwo: &str| {
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{nwo}.git"),
        ]);
    };
    checkout(root, "o/r");
    let gh = root.join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
case "$*" in
  *"/pulls/7/files"*) echo '[{"filename":"ratification/requests/design.md","status":"added"}]' ;;
  *"/contents/"*) echo 'Ratified only on operator merge.' ;;
  *"/issues/7/comments"*) cat comments.json ;;
  *"/issues/7/labels"*) echo '[{"name":"loom:blocked"},{"name":"loom:operator"}]' ;;
  *"/issues/7/events"*) echo '[{"event":"labeled","label":{"name":"loom:operator"},"actor":{"login":"target-only-bot[bot]"}}]' ;;
  *"/pulls/7/reviews"*) printf 'HTTP/2.0 200 OK\r\n\r\n%s' "$MOCK_REVIEWS" ;;
  *"/pulls/7") cat pull.json ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let head = "a".repeat(40);
    std::fs::write(
        root.join("pull.json"),
        json!({"head":{"sha":head}, "base":{"repo":{"full_name":"o/r"}}}).to_string(),
    )
    .unwrap();
    let comment = |id, key, verdict| {
        let body = format!(
            "<!-- RATIFY-KEY: {key} verdict={verdict} block=o/r#7 sha={head} reviewer={key} date=2026-12-28 -->"
        );
        json!({
            "id": id,
            "user": {"login": "member", "type": "User"},
            "author_association": "MEMBER",
            "body": body,
            "created_at": "2026-12-28T00:00:00Z",
            "html_url": format!("https://example/o/r/pull/7#issuecomment-{id}")
        })
    };
    let comments = [
        comment(1, "ee", "approve"),
        comment(2, "market", "competitive"),
    ];
    std::fs::write(root.join("comments.json"), json!(comments).to_string()).unwrap();
    let app = |id| json!({"accountId":id,"endpoint":"https://app.example/reviews"});
    let reviews = json!({"counts":"reviews", "ee":app(1), "market":app(2)});
    let either = json!({"counts":"either", "ee":app(1)});
    let invalid = json!({"counts":"reviews", "ee":app(1)});
    let deleted = json!([{"state":"COMMENTED","commit_id":head,"user":null}]).to_string();
    for (apps, listing, code, expected) in [
        (&reviews, "[]", 0, "action=hold"),
        (&either, "", 0, "keys=hold"),
        (&either, "{}", 0, "keys=hold"),
        (&either, "[][]", 0, "keys=hold"),
        (&either, "[[]]", 0, "keys=hold"),
        (&either, deleted.as_str(), 0, "action=keys"),
        (&invalid, "[]", 3, ""),
    ] {
        std::fs::write(
            root.join(".loom/config.json"),
            json!({"ratificationLane":{"enabled":false,"reviewApps":apps}}).to_string(),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .args([
                "champion-hold",
                "ratification",
                "--pr",
                "7",
                "--repo",
                "o/r",
            ])
            .current_dir(root)
            .env("LOOM_GH_BIN", &gh)
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_WORKSPACES_PATH", root.join("workspaces.json"))
            .env_remove("LOOM_REPO")
            .env_remove("GH_REPO")
            .env("MOCK_REVIEWS", listing)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{apps} {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains(expected), "{apps} {listing}: {stdout}");
        if code != 0 {
            assert!(stdout.is_empty());
        }
    }

    // Invoked from another repository's comments-only checkout, the target's
    // App-only policy decides; with no checkout of the target it is unreadable.
    let other = tempfile::tempdir().unwrap();
    checkout(other.path(), "o/other");
    for file in ["comments.json", "pull.json"] {
        std::fs::copy(root.join(file), other.path().join(file)).unwrap();
    }
    std::fs::write(
        root.join(".loom/config.json"),
        json!({"ratificationLane":{"reviewApps":reviews}}).to_string(),
    )
    .unwrap();
    let registry = other.path().join("workspaces.json");
    // The same holds when the environment, not `--repo`, names the target.
    for (registered, implicit, code, expected) in [
        (true, false, 0, "action=hold"),
        (false, false, 3, ""),
        (true, true, 0, "action=hold"),
        (false, true, 3, ""),
    ] {
        let roots = if registered {
            vec![json!({"root": root})]
        } else {
            Vec::new()
        };
        std::fs::write(&registry, json!({"version": 1, "workspaces": roots}).to_string()).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        command.args(["champion-hold", "ratification", "--pr", "7"]);
        command.env_remove("LOOM_REPO").env_remove("GH_REPO");
        if implicit {
            command.env("GH_REPO", "o/r");
        } else {
            command.args(["--repo", "o/r"]);
        }
        let output = command
            .current_dir(other.path())
            .env("LOOM_GH_BIN", &gh)
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_WORKSPACES_PATH", &registry)
            .env_remove("LOOM_WORKSPACE")
            .env("MOCK_REVIEWS", "[]")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains(expected), "{stdout}");
    }

    // With nothing naming the target, `gh` reads a fork's upstream: that
    // repository's policy decides, not the fork checkout's.
    let upstream = ["remote", "add", "upstream", "https://github.com/o/r.git"];
    assert!(Command::new("git")
        .arg("-C")
        .arg(other.path())
        .args(upstream)
        .status()
        .unwrap()
        .success());
    for (registered, code, expected) in [(true, 0, "action=hold"), (false, 3, "")] {
        let roots = if registered {
            vec![json!({"root": root})]
        } else {
            Vec::new()
        };
        std::fs::write(&registry, json!({"version": 1, "workspaces": roots}).to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .args(["champion-hold", "ratification", "--pr", "7"])
            .current_dir(other.path())
            .env("LOOM_GH_BIN", &gh)
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_WORKSPACES_PATH", &registry)
            .env_remove("LOOM_WORKSPACE")
            .env_remove("LOOM_REPO")
            .env_remove("GH_REPO")
            .env("MOCK_REVIEWS", "[]")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(code), "{stdout}");
        assert!(stdout.contains(expected), "{stdout}");
    }

    // The fleet that may have added `loom:operator` is the target's, never
    // the invoking checkout's.
    let comment = json!([{
        "id": 3,
        "user": {"login": "member", "type": "User"},
        "author_association": "MEMBER",
        "body": "<!-- champion:merge-risk-hold -->",
        "created_at": "2026-12-28T00:00:00Z",
    }]);
    std::fs::write(other.path().join("comments.json"), comment.to_string()).unwrap();
    std::fs::write(&registry, json!({"version": 1, "workspaces": [{"root": root}]}).to_string())
        .unwrap();
    let roster = json!({"forge": {"identities": {"legacyLogins": ["target-only-bot"]}}});
    for (target, invoking, stray) in [(&roster, &json!({}), true), (&json!({}), &roster, false)] {
        std::fs::write(root.join(".loom/config.json"), target.to_string()).unwrap();
        std::fs::create_dir_all(other.path().join(".loom")).unwrap();
        std::fs::write(other.path().join(".loom/config.json"), invoking.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .args(["champion-hold", "classify", "--pr", "7", "--repo", "o/r"])
            .current_dir(other.path())
            .env("LOOM_GH_BIN", &gh)
            .env("PATH", format!("{}:{}", root.display(), std::env::var("PATH").unwrap()))
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_WORKSPACES_PATH", &registry)
            .env_remove("LOOM_WORKSPACE")
            .env_remove("LOOM_REPO")
            .env_remove("GH_REPO")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(stdout.to_lowercase().contains("stray"), stray, "{stdout}");
    }
}
