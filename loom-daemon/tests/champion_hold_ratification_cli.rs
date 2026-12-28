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
    for (registered, code, expected) in [(true, 0, "action=hold"), (false, 3, "")] {
        let roots = if registered {
            vec![json!({"root": root})]
        } else {
            Vec::new()
        };
        std::fs::write(&registry, json!({"version": 1, "workspaces": roots}).to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .args([
                "champion-hold",
                "ratification",
                "--pr",
                "7",
                "--repo",
                "o/r",
            ])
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
}
