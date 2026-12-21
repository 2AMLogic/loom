//! Regression for #17470 through the installed Champion wrapper and hold
//! template, the real daemon CLI and reader route, and a synthetic forge.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const PROMPT: &str = include_str!("../../defaults/.claude/commands/loom/champion-pr-merge.md");

fn write_file(path: &Path, body: &str, mode: u32) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn incomplete_upstream_read_posts_only_the_sanitized_summary() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let work = root.join("work");
    let reader = root.join("reader-root/.loom/gh-config-by-owner/2AMLogic/7");
    for dir in [
        work.join(".loom/scripts"),
        reader.clone(),
        root.join("home"),
        root.join("tmp"),
    ] {
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    write_file(
        &root.join("reader-root/.loom/config.json"),
        r#"{"forge":{"identities":{"readers":[{"appId":"7","privateKeyPath":"/fake/key.pem"}]}}}"#,
        0o600,
    );
    write_file(
        &reader.join("hosts.yml"),
        "github.com:\n    oauth_token: fake-reader-token\n",
        0o600,
    );
    write_file(
        &reader.join("identity.json"),
        r#"{"appId":"7","installationId":"70","role":"reader","expiresAt":"2099-01-01T00:00:00Z"}"#,
        0o600,
    );
    write_file(
        &root.join("gh"),
        r#"#!/bin/bash
printf '%s\n' "$*" >> "$CALLS"
case "$*" in
  'repo view --json nameWithOwner --jq .nameWithOwner')
    echo '2AMLogic/consumer' ;;
  *repos/2AMLogic/consumer/pulls/7)
    echo '{"title":"Bump Repo Skills 1.2.2 -> 1.2.3","head":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"base":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},"changed_files":1}' ;;
  *repos/2AMLogic/consumer/contents/.claude/skills/repo/install-metadata.json*)
    echo '{"version":"1.2.3"}' ;;
  *repos/2AMLogic/repo/git/matching-refs/tags/v1.2.3)
    case "$UPSTREAM_REPLY" in
      http)
        printf 'HTTP/2.0 503 Service Unavailable\r\n\r\n'
        echo 'gh: HTTP 503 https://example.invalid/?access_token=fake-secret GH_CONFIG_DIR=/fake/home/gh' >&2
        exit 1 ;;
      gateway)
        printf 'HTTP/2.0 503 Service Unavailable\r\nx-github-proxy-refusal: fake-gateway-detail\r\n\r\n'
        exit 1 ;;
      json)
        printf 'HTTP/2.0 200 OK\r\n\r\n"fake-json-secret"\n' ;;
      *) exit 64 ;;
    esac ;;
  *) echo "unexpected fixture call: $*" >&2; exit 64 ;;
esac
"#,
        0o700,
    );
    write_file(
        &work.join(".loom/scripts/post-comment.sh"),
        "#!/bin/bash\n[ \"$1 $2 $3\" = '7 --pr --body' ] || exit 64\nprintf '%s' \"$4\" > \"$POST_BODY\"\n",
        0o700,
    );

    // Run the shipped wrapper and hold block, with the kept-set concern
    // populated from the wrapper as the prompt directs. Capture the argument
    // to the actual comment write, rather than checking the diagnostic alone.
    let (_, wrapper) = PROMPT.split_once("\nresync_waiver_eval() {\n").unwrap();
    let (wrapper, _) = wrapper.split_once("\n}\n").unwrap();
    let (_, hold) = PROMPT.split_once("**Hold behavior** — name the").unwrap();
    let (_, hold) = hold.split_once("```bash\n").unwrap();
    let (hold, _) = hold.split_once("\n```").unwrap();
    let hold = hold
        .lines()
        .filter(|line| !line.starts_with("PR_NUMBER=") && !line.starts_with("CONCERN_BULLET="))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("wrapper"), format!("resync_waiver_eval() {{\n{wrapper}\n}}\n")).unwrap();
    fs::write(root.join("hold"), hold).unwrap();

    for (reply, summary) in [
        ("http", "HTTP 503"),
        ("gateway", "gateway refused the request (HTTP 503)"),
        ("json", "invalid JSON at line 1 column 18"),
    ] {
        let calls_path = root.join(format!("{reply}-calls"));
        let comment_path = root.join(format!("{reply}-posted-comment"));
        let output = Command::new("bash")
            .args([
                "-c",
                r#"set -eu
git init -q
git config remote.origin.url https://github.com/2AMLogic/consumer.git
source "$FIXTURE/wrapper"
PR_NUMBER=7
resync_waiver_eval
[ "$RESYNC_WAIVER_RESULT" = 'NOT ELIGIBLE' ]
CONCERN_BULLET="- **Kept set**: $RESYNC_WAIVER_REASON"
PR_JSON='{"headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}'
HOLD_BODY=''; HOLD_HEAD=''; MANUAL_RELEASE_SINCE_HOLD=false; RELEASE_REASON=''
gh() { printf 'false false\n'; }
loom-daemon() { return 0; }
set +e
source "$FIXTURE/hold"
[ "$MERGE_BLOCKED_BY_HOLD" = true ]
"#,
            ])
            .current_dir(&work)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("LOOM_GH_BIN", root.join("gh"))
            .env("LOOM_GH_READER_ROOT", root.join("reader-root"))
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_DAEMON_BIN", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("FIXTURE", root)
            .env("UPSTREAM_REPLY", reply)
            .env("CALLS", &calls_path)
            .env("POST_BODY", &comment_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{reply}: {}", String::from_utf8_lossy(&output.stderr));
        let calls = fs::read_to_string(calls_path).unwrap();
        assert!(calls.contains("repos/2AMLogic/repo/git/matching-refs/tags/v1.2.3"), "{calls}");
        assert!(!calls.contains("repos/2AMLogic/repo/contents/"), "{calls}");

        let comment = fs::read_to_string(comment_path).unwrap();
        let concern = format!("- **Kept set**: waiver proof did not hold (exit 1): tag v1.2.3 lookup unresolved upstream: {summary}");
        assert!(comment.lines().any(|line| line == concern), "{comment}");
        for diagnostic in [
            "fake-secret",
            "example.invalid",
            "GH_CONFIG_DIR",
            "/fake/home/gh",
            "fake-gateway-detail",
            "fake-json-secret",
        ] {
            assert!(!comment.contains(diagnostic), "{comment}");
        }
    }
}
