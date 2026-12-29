//! CLI contract for `loom-daemon champion-hold recency` (#17869).
//!
//! The default `auto` profile runs Champion on the short contract, which
//! gates every merge on this verb's `fresh`. It is the long file's `recency`
//! criterion as a check: a PR is stale when more than 24 hours passed since
//! its last real activity, the latest of a commit, a trusted comment that is
//! not Champion's own output or a PR-lease record, and the PR's creation.
//! These tests drive the real binary against a mock `gh` on `LOOM_GH_BIN`
//! that answers the three REST reads: the pull, its commits and its comments.
//!
//! | case | stdout | exit |
//! |---|---|---|
//! | a commit or a trusted comment within 24 h | `state=fresh … last=<that moment>` | 0 |
//! | nothing but Champion's own writes, an outsider's comment or `updated_at` within 24 h | `state=stale … last=<last real activity>` | 0 |
//! | the pull, the commits or the comments unreadable | (nothing) | 3 |

#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{Duration, Utc};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A mock `gh` answering `api <path>` by path, from env vars. Every call is
/// appended to `$MOCK_LOG`, so a test can assert what was (and was not) read.
fn write_mock_gh(dir: &Path) -> PathBuf {
    let path = dir.join("gh");
    std::fs::write(
        &path,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$MOCK_LOG"
[ "$1" = api ] || exit 1
shift
for a in "$@"; do
  case "$a" in
    */pulls/2/commits*)
      [ "${MOCK_COMMITS_RC:-0}" = 0 ] || exit "$MOCK_COMMITS_RC"
      printf '%s' "$MOCK_COMMITS" ;;
    */issues/2/comments*)
      [ "${MOCK_COMMENTS_RC:-0}" = 0 ] || exit "$MOCK_COMMENTS_RC"
      printf '%s' "$MOCK_COMMENTS" ;;
    */pulls/2)
      [ "${MOCK_PULL_RC:-0}" = 0 ] || exit "$MOCK_PULL_RC"
      printf '%s' "$MOCK_PULL" ;;
    *) exit 1 ;;
  esac
  exit 0
done
exit 1
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    path
}

/// The moment `offset` before now, as the forge writes it.
fn ago(offset: Duration) -> String {
    (Utc::now() - offset)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// The REST pull object of PR #2.
fn pull(created: &str, updated: &str) -> String {
    format!(
        r#"{{"number":2,"state":"open","created_at":"{created}","updated_at":"{updated}","commits":2,"head":{{"sha":"abc"}}}}"#
    )
}

/// The REST commit listing of PR #2.
fn commits(dates: &[&str]) -> String {
    let items: Vec<String> = dates
        .iter()
        .map(|date| format!(r#"{{"sha":"def","commit":{{"committer":{{"date":"{date}"}}}}}}"#))
        .collect();
    format!("[{}]", items.join(","))
}

/// A REST issue comment. `MEMBER` is trusted by every policy, `NONE` by a
/// policy that knows neither the fleet nor an allowlist.
fn comment(date: &str, body: &str, association: &str) -> String {
    format!(
        r#"{{"id":1,"created_at":"{date}","body":"{body}","user":{{"login":"someone","type":"User"}},"author_association":"{association}"}}"#
    )
}

fn listing(comments: &[String]) -> String {
    format!("[{}]", comments.join(","))
}

const DAY_AND_A_HALF: Duration = Duration::hours(40);
const CREATED: Duration = Duration::days(3);

/// What the mock answers for the three reads.
struct Fixture {
    pull: String,
    commits: String,
    comments: String,
}

/// A PR opened three days ago and last pushed `DAY_AND_A_HALF` ago. Since
/// then only Champion's own writes (its hold notice and signature, a
/// PR-lease record), and a comment from an outsider: none is activity.
fn quiet_pr() -> Fixture {
    Fixture {
        pull: pull(&ago(CREATED), &ago(Duration::minutes(1))),
        commits: commits(&[&ago(CREATED), &ago(DAY_AND_A_HALF)]),
        comments: listing(&[
            comment(
                &ago(Duration::minutes(10)),
                "<!-- champion:merge-risk-hold -->\\n<!-- champion:hold-state head=abc -->",
                "NONE",
            ),
            comment(
                &ago(Duration::minutes(9)),
                "<!-- loom:pr-lease-released role=judge host=h sweep=s step=judge -->\\nreleased",
                "NONE",
            ),
            comment(
                &ago(Duration::minutes(8)),
                "**Champion: Merge Failed**\\n\\n---\\n*Automated by Champion role*",
                "NONE",
            ),
            // Untrusted: an outsider's comment is not activity either.
            comment(&ago(Duration::minutes(7)), "any news?", "NONE"),
        ]),
    }
}

/// Run `champion-hold recency --pr 2 --repo acme/widgets`; returns the
/// output and the mock's call log.
fn run(fx: &Fixture, env: &[(&str, &str)]) -> (Output, String) {
    run_in(Some("https://github.com/acme/widgets.git"), fx, env)
}

/// [`run`] from a checkout with `origin`, or from no checkout at all.
fn run_in(origin: Option<&str>, fx: &Fixture, env: &[(&str, &str)]) -> (Output, String) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(origin) = origin {
        for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        }
    }
    let gh = write_mock_gh(dir.path());
    let log = dir.path().join("gh.log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
    cmd.args([
        "champion-hold",
        "recency",
        "--pr",
        "2",
        "--repo",
        "acme/widgets",
    ])
    .current_dir(dir.path())
    .env("LOOM_GH_BIN", &gh)
    .env("MOCK_LOG", &log)
    .env("MOCK_PULL", &fx.pull)
    .env("MOCK_COMMITS", &fx.commits)
    .env("MOCK_COMMENTS", &fx.comments)
    .env("LOOM_FORGE_TYPE", "github")
    .env("LOOM_CONFIG_DEFAULTS_FILE", "")
    .env("LOOM_WORKSPACES_PATH", dir.path().join("workspaces.json"));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (out, std::fs::read_to_string(&log).unwrap_or_default())
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `(state, last, age in seconds)` of a successful line.
fn verdict(out: &Output) -> (String, String, i64) {
    let line = stdout(out);
    assert!(
        line.starts_with("LOOM-CHAMPION-RECENCY state="),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let field = |name: &str| {
        line.split(' ')
            .find_map(|f| f.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} in {line}"))
            .to_string()
    };
    (field("state="), field("last="), field("age=").parse().unwrap())
}

#[test]
fn a_pr_pushed_within_the_window_is_fresh() {
    let pushed = ago(Duration::hours(2));
    let mut fx = quiet_pr();
    fx.commits = commits(&[&ago(CREATED), &pushed]);
    let (out, log) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(0));
    // `last` is the commit's time as the forge wrote it: it keys the stale
    // notice, so it must round-trip unchanged.
    assert_eq!(verdict(&out).0, "fresh");
    assert_eq!(verdict(&out).1, pushed);
    assert!((7_200..=7_260).contains(&verdict(&out).2), "{:?}", verdict(&out));
    for read in [
        "repos/acme/widgets/pulls/2",
        "repos/acme/widgets/pulls/2/commits",
        "repos/acme/widgets/issues/2/comments",
    ] {
        assert!(log.contains(read), "no read of {read}: {log}");
    }
}

#[test]
fn a_pr_nobody_touched_for_a_day_and_a_half_is_stale() {
    // Fixed once: the expected time must be the string the mock served.
    let pushed = ago(DAY_AND_A_HALF);
    let mut fx = quiet_pr();
    fx.commits = commits(&[&ago(CREATED), &pushed]);
    let (out, _) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(0));
    let (state, last, age) = verdict(&out);
    assert_eq!(state, "stale");
    // The last real activity is the push, not `updated_at`, not Champion's
    // own notice, not the lease record and not the outsider's comment.
    assert_eq!(last, pushed);
    assert!((144_000..=144_060).contains(&age), "age {age} is not the 40 h since the push");
    assert_eq!(
        stdout(&out),
        format!("LOOM-CHAMPION-RECENCY state=stale pr=2 last={last} age={age}")
    );
}

#[test]
fn a_trusted_comment_is_activity() {
    let mut fx = quiet_pr();
    let asked = ago(Duration::hours(1));
    fx.comments = listing(&[
        comment(
            &ago(Duration::minutes(10)),
            "<!-- champion:stale-pr-notice:2026-12-22T06:00:00Z -->\\n\\n---\\n*Automated by Champion role*",
            "MEMBER",
        ),
        comment(&asked, "Rebased; please take another look", "MEMBER"),
    ]);
    let (out, _) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(verdict(&out).0, "fresh");
    assert_eq!(verdict(&out).1, asked);
}

#[test]
fn the_creation_time_is_the_floor() {
    let created = ago(CREATED);
    let fx = Fixture {
        pull: pull(&created, &ago(Duration::minutes(1))).replace("\"commits\":2", "\"commits\":0"),
        commits: commits(&[]),
        comments: listing(&[]),
    };
    let (out, _) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(0));
    let (state, last, _) = verdict(&out);
    assert_eq!((state.as_str(), last.as_str()), ("stale", created.as_str()));
}

#[test]
fn an_unreadable_input_fails_safe() {
    for env in [
        vec![("MOCK_PULL_RC", "1")],
        vec![("MOCK_COMMITS_RC", "1")],
        vec![("MOCK_COMMENTS_RC", "1")],
    ] {
        let (out, _) = run(&quiet_pr(), &env);
        assert_eq!(out.status.code(), Some(3), "{env:?}");
        assert_eq!(stdout(&out), "", "a failed read never prints a state: {env:?}");
    }
    // A listing with nothing in it prints `[]`, so no output at all is a
    // failed read, even when the PR would be fresh without it.
    for silent in ["", " \n"] {
        let mut fx = quiet_pr();
        fx.pull = pull(&ago(Duration::hours(1)), &ago(Duration::hours(1)));
        fx.commits = silent.to_string();
        let (out, _) = run(&fx, &[]);
        assert_eq!(out.status.code(), Some(3), "{silent:?}");
        assert_eq!(stdout(&out), "", "{silent:?}");
    }
    // A short page that does hold a recent commit still proves activity.
    let mut fx = quiet_pr();
    fx.commits = commits(&[&ago(Duration::minutes(5))]);
    let (out, _) = run(&fx, &[]);
    assert_eq!(verdict(&out).0, "fresh");
    // A commit that cannot be dated may be the latest activity: no verdict.
    let mut fx = quiet_pr();
    fx.commits = commits(&[&ago(Duration::minutes(5)), "yesterday"]);
    let (out, _) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(stdout(&out), "");
    // A listing shorter than the pull's count may omit the latest commit.
    let mut fx = quiet_pr();
    fx.commits = commits(&[&ago(CREATED)]);
    let (out, _) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(stdout(&out), "");
    // Nor one the pull object leaves undated.
    let mut fx = quiet_pr();
    fx.pull = r#"{"number":2,"state":"open"}"#.to_string();
    let (out, _) = run(&fx, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(stdout(&out), "");
}

/// Every `champion-hold` command the short contract spells must parse: a
/// positional PR number exits 2 and Champion gets no decision.
#[test]
fn the_short_contract_commands_parse() {
    let contract = include_str!("../../defaults/roles/minimal/champion.md");
    let mut seen = 0;
    for span in contract.split('`') {
        let Some(args) = span.strip_prefix("loom-daemon champion-hold ") else {
            continue;
        };
        let args = args.replace("<PR>", "2");
        let dir = tempfile::tempdir().unwrap();
        // A `gh` that always fails: the command runs as far as its first
        // read, and only clap's rejection of the arguments exits 2.
        let out = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .arg("champion-hold")
            .args(args.split(' '))
            .args(["--repo", "acme/widgets"])
            .current_dir(dir.path())
            .env("LOOM_GH_BIN", "false")
            .env("LOOM_FORGE_TYPE", "github")
            .env("LOOM_WORKSPACES_PATH", dir.path().join("workspaces.json"))
            .output()
            .unwrap();
        assert_ne!(out.status.code(), Some(2), "{args}: {}", String::from_utf8_lossy(&out.stderr));
        seen += 1;
    }
    assert_eq!(seen, 3, "classify, recency and ratification");
}

/// Another repository's review policy and trust must not judge this PR.
#[test]
fn an_unmanaged_target_is_refused_before_its_comments_are_read() {
    let (out, log) = run_in(None, &quiet_pr(), &[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(stdout(&out).is_empty());
    assert!(!log.contains("issues/2/comments"), "{log}");
}
