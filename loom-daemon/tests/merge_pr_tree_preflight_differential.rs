//! Run one corpus through the frozen shell, the live entry point and
//! the compatibility path. Record dispatch to catch accidental fallback.
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const DAEMON: &str = r#"#!/bin/bash
echo "$1 $2" >> "$D/dispatch"
if [[ "$1 $2" == 'merge-pr --help' ]]; then
  [[ "$MODE" != old ]] || { echo '  tree-checks'; exit 0; }
  if [[ "$MODE" == broken ]]; then echo '  tree-preflight'; exit 0; fi
fi
if [[ "$1 $2" == 'merge-pr tree-preflight' && "$MODE" == broken ]]; then
  cat >/dev/null
  echo posted >> "$D/trace"
  printf '%s' "$REPLY_TEXT"
  exit "$RC"
fi
exec "$REAL" "$@"
"#;

const GH: &str = r#"#!/bin/bash
case "$*" in
  "api repos/o/r/issues/42/comments --input "*)
    printf 'COMMENT %s\n' "$(cat "${!#}")" >> "$D/trace"
    echo '{}'
    exit 0 ;;
esac
# Record the effective target so scoped and implicit lookups can be compared.
if [[ "$1 $2" == "pr view" && "$*" != *" --repo "* ]]; then
  set -- "$@" --repo "$GH_REPO"
fi
echo "${0##*/} $* (cwd=$PWD)" >> "$D/trace"
case "$*" in
  "api repos/o/r/pulls/42/commits --paginate")
    echo '[{"commit":{"message":"other"}}]'
    echo '[{"commit":{"message":"Fixes #2"}}]'
    [[ "$FAIL" != commits ]] ;;
  "pr view 42 --json closingIssuesReferences --jq .closingIssuesReferences[].number --repo "*)
    [[ "$FAIL" != sidebar ]] || exit 1
    if [[ "${!#}" == "o/r" ]]; then printf '3\n3\n'; fi ;;
  "api repos/o/r/issues/4") echo '{"state":"closed"}' ;;
  "api repos/o/r/issues/5") echo '{"state":"open","pull_request":{}}' ;;
  "api repos/o/r/issues/6") exit 1 ;;
  "api repos/o/r/issues/"*) echo '{"state":"open"}' ;;
  *) exit 99 ;;
esac
"#;

const CURL: &str = r#"#!/bin/bash
set -eu
cat >/dev/null
[[ "$*" == *" -X POST "* ]] || exit 99
while [[ "$1" != --data-binary ]]; do shift; done
printf 'GITEA %s %s\n' "$3" "$(cat "${2#@}")" >> "$D/trace"
printf '{}\n201'
"#;

const DRIVER: &str = r#"
set -euo pipefail
PR_NUMBER=42 PR_HEAD_SHA="$HEAD_SHA" REPO_NWO=o/r REPO_ROOT="${ROOT:-$D}"
GH="${ROOT:-$D}/.loom/scripts/gh-cached" DEFAULT_BRANCH_NAME="$DEFAULT_BRANCH"
PR_JSON="$(cat "$D/pr.json")"
export LOOM_DAEMON_BIN="$D/daemon" LOOM_GH_BIN="${ROOT:-$D}/gh"
warning() { printf 'WARN <%s>\n' "$*"; }
error() { printf 'ERROR <%s>\n' "$*" >&2; exit 1; }
forge_pr_close_targets() { "$2" pr view "$1" --json closingIssuesReferences --jq '.closingIssuesReferences[].number' | sort -un || true; }
source "$D/block"
printf 'CONTINUE open=<%s> conflict=<%s>\n' "$PARTIAL_OPEN_BEFORE_MERGE" "$PARTIAL_CONFLICT_ISSUES"
"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[derive(Debug, PartialEq)]
struct Observed {
    code: i32,
    stdout: String,
    stderr: String,
    trace: String,
}

#[derive(Default, Debug)]
struct Case<'a> {
    caller_checkout: Option<&'a Path>,
    config: &'a str,
    base: &'a str,
    body: &'a str,
    dry: bool,
    allow: bool,
    gitea: bool,
    moved: bool,
    fail: &'a str,
    /// A relative checkout root, and the directory under it to call from.
    relative_root: Option<(&'a str, &'a str)>,
}

struct Fixture {
    dir: tempfile::TempDir,
    head: String,
    live: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join(".loom/scripts")).unwrap();
        git(d, &["init", "-q", "-b", "trunk"]);
        git(
            d,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "base",
                "--allow-empty",
            ],
        );
        git(d, &["remote", "add", "origin", "."]);
        git(d, &["branch", "release"]);
        git(d, &["update-ref", "refs/pull/42/head", "HEAD"]);
        let head = git(d, &["rev-parse", "HEAD"]);
        for (name, script) in [
            ("curl", CURL),
            ("daemon", DAEMON),
            ("gh", GH),
            (".loom/scripts/gh-cached", GH),
        ] {
            fs::write(d.join(name), script).unwrap();
            fs::set_permissions(d.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let src = include_str!("../../defaults/scripts/merge-pr.sh");
        let start = src.find("_check_tree_checks() {").unwrap();
        let end = src.find("info \"Merging PR #$PR_NUMBER:").unwrap();
        Self {
            dir,
            head,
            live: src[start..end].to_string(),
        }
    }

    fn run(&self, case: &Case, mode: &str, reply: &str, rc: i32) -> Observed {
        let d = self.dir.path();
        let config = d.join(".loom/config.json");
        if !case.config.is_empty() {
            fs::write(config, case.config).unwrap();
        } else if config.exists() {
            fs::remove_file(config).unwrap();
        }
        fs::write(
            d.join("pr.json"),
            json!({"body":case.body,"base":{"ref":case.base}}).to_string(),
        )
        .unwrap();
        fs::write(
            d.join("block"),
            if mode == "frozen" {
                include_str!("fixtures/merge-pr-tree-preflight-retired.sh")
            } else {
                &self.live
            },
        )
        .unwrap();
        for file in ["trace", "dispatch"] {
            fs::write(d.join(file), "").unwrap();
        }
        // Every run is a cache miss for the shipped gh-cached.
        let cache = tempfile::tempdir().unwrap();
        let (cwd, ambient_repo) = match case.caller_checkout {
            Some(other) => (other, "o/elsewhere"),
            None => (d, "o/r"),
        };
        let (cwd, root) = match case.relative_root {
            Some((root, from)) => (cwd.join(from), root),
            None => (cwd.to_path_buf(), ""),
        };
        let output = Command::new("bash")
            .args(["-c", DRIVER])
            .current_dir(cwd)
            .env_clear()
            .env("GH_REPO", ambient_repo)
            .env(live_gh_guard::LOG_ENV, std::env::var_os(live_gh_guard::LOG_ENV).unwrap())
            .env("HOME", d)
            .env("D", d)
            .env("GH_CACHE_DIR", cache.path())
            .env("ROOT", root)
            .env("PATH", format!("{}:{}", d.display(), std::env::var("PATH").unwrap()))
            .env("REAL", env!("CARGO_BIN_EXE_loom-daemon"))
            .env("HEAD_SHA", if case.moved { "bad" } else { &self.head })
            .env("FORGE_TYPE", if case.gitea { "gitea" } else { "github" })
            .env("GITEA_TOKEN", "fake-test-token")
            // The instance forge_detect resolved before it fetched the PR.
            .env("_GITEA_BASE_URL", if case.gitea { "https://target.invalid" } else { "" })
            .env("DRY_RUN", case.dry.to_string())
            .env("ALLOW_RED_TREE", case.allow.to_string())
            .env(
                "DEFAULT_BRANCH",
                if case.base.is_empty() {
                    "trunk"
                } else {
                    "missing"
                },
            )
            .env("MODE", mode)
            .env("FAIL", case.fail)
            .env("REPLY_TEXT", reply)
            .env("RC", rc.to_string())
            .output()
            .unwrap();
        let seen = Observed {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
            trace: fs::read_to_string(d.join("trace")).unwrap(),
        };
        let calls = fs::read_to_string(d.join("dispatch")).unwrap();
        if matches!(mode, "live" | "broken") {
            // The shipped gh-cached also asks the daemon before it runs gh.
            let own = calls.replace("forge pr\n", "");
            assert_eq!(own, "merge-pr --help\nmerge-pr tree-preflight\n", "{seen:?}");
        } else {
            assert!(!calls.contains("tree-preflight"));
        }
        seen
    }
}

#[test]
fn no_forge_reads_for_advisories_alone() {
    let fixture = Fixture::new();
    let case = Case {
        body: "`Part of #1`\nLoom-Issue: #2",
        ..Case::default()
    };
    let expected = fixture.run(&case, "frozen", "", 0);
    assert_eq!(expected.code, 0);
    assert!(expected.stdout.contains("#5690") && expected.stdout.contains("#9465"));
    assert_eq!(expected.trace, "");
    assert_eq!(fixture.run(&case, "live", "", 0), expected);
}

const REFS: &str = "Part of #1\n3. Contributes to #2\n> Part of #3\nPart of #4\nPart of #5\nPart of #6\nPart of #7\nPart of #1\nCloses #1";
const RED: &str =
    r#"{"merge":{"treeChecks":["printf 'first\\nLOOM-TREE-PREFLIGHT DONE\\nlast'; exit 9"]}}"#;
const GREEN: &str = r#"{"merge":{"treeChecks":["test \"$LOOM_MERGE_TREE_CHECK\" = 1"]}}"#;

#[test]
fn tree_verdict_precedes_partial_reads_and_writes_once() {
    let fixture = Fixture::new();
    let mut corpus = vec![];
    let bom_enabled = format!("\u{feff}{GREEN}");
    for dry in [true, false] {
        for allow in [true, false] {
            for (config, moved) in [
                (RED, false),
                (GREEN, false),
                (GREEN, true),
                ("{bad", false),
                (bom_enabled.as_str(), false),
            ] {
                corpus.push(Case {
                    body: REFS,
                    config,
                    base: if allow { "release" } else { "" },
                    moved,
                    dry,
                    allow,
                    ..Case::default()
                });
            }
        }
        // The opt-in test in the wrapper was jq's (.merge.treeChecks // []) | length.
        for config in [
            "\u{feff}{\"merge\":{\"treeChecks\":[]}}",
            r#"{"merge":{"treeChecks":false}}"#,
            r#"{"merge":{"treeChecks":""}}"#,
            r#"{"merge":{"treeChecks":0}}"#,
            r#"{"merge":{"treeChecks":{}}}"#,
            r#"{"merge":{"treeChecks":null}}"#,
        ] {
            corpus.push(Case {
                config,
                body: "Part of #2",
                dry,
                ..Case::default()
            });
        }
        for fail in ["sidebar", "commits", ""] {
            corpus.push(Case {
                body: REFS,
                fail,
                dry,
                ..Case::default()
            });
        }
        for body in [
            "",
            "plain",
            "Part of #001",
            "`Part of #9`\nLoom-Issue: #3\nPart of #2",
            "~~~\nPart of #8\n~~~",
            "Part of #18446744073709551615",
        ] {
            corpus.push(Case {
                body,
                dry,
                config: r#"{"merge":{"treeChecks":[]}}"#,
                ..Case::default()
            });
        }
        corpus.push(Case {
            body: REFS,
            config: GREEN,
            gitea: true,
            dry,
            ..Case::default()
        });
    }
    let mut comparisons = 0;
    for case in &corpus {
        let expected = fixture.run(case, "frozen", "", 0);
        let red = case.config == RED;
        let blocked = !case.dry
            && (case.moved
                || case.config == "{bad"
                || case.config == bom_enabled
                || (red && !case.allow));
        assert_eq!(expected.code, i32::from(blocked), "{case:?} {expected:?}");
        assert_eq!(
            expected.trace.matches("COMMENT ").count(),
            usize::from(red && !case.dry),
            "{expected:?}"
        );
        assert_eq!(expected.stdout.contains("CONTINUE"), !blocked);
        if red && !case.dry {
            let expected_title = if case.allow {
                "Red Merge Tree Override Recorded"
            } else {
                "Merge Blocked: Tree Check Failed"
            };
            assert!(
                expected.trace.starts_with("COMMENT ") && expected.trace.contains(expected_title),
                "{expected:?}"
            );
        }
        if case.moved {
            assert!(format!("{}{}", expected.stdout, expected.stderr).contains("head moved"));
        }
        if blocked || case.gitea {
            assert!(!expected.trace.contains("commits --paginate"));
        } else if case.body == REFS {
            let issues = if case.fail == "sidebar" {
                "1 2"
            } else {
                "1 2 3"
            };
            assert!(
                expected
                    .stdout
                    .contains(&format!("open=<1 2 3 7> conflict=<{issues}>")),
                "{expected:?}"
            );
            assert!(expected.trace.contains("gh-cached pr view 42"));
        }
        for mode in ["live", "old"] {
            assert_eq!(fixture.run(case, mode, "", 0), expected, "{mode}: {case:?}");
            comparisons += 1;
        }
    }
    assert_eq!(comparisons, 104);
}

#[test]
fn gitea_tree_comments_go_only_to_the_target_checkout() {
    let fixture = Fixture::new();
    let caller = tempfile::tempdir().unwrap();
    git(caller.path(), &["init", "-q"]);
    let mut config: serde_json::Value = serde_json::from_str(RED).unwrap();
    config["forge"] = json!({"type":"gitea","gitea":{"url":"https://target.invalid"}});
    let target = config.to_string();
    // An explicitly selected Gitea forge also works when checkout detection
    // alone would default to GitHub.
    config["forge"]["type"] = json!("auto");
    let auto = config.to_string();
    for (mode, caller_checkout, config) in [
        ("live", Some(caller.path()), target.as_str()),
        ("live", Some(caller.path()), auto.as_str()),
        ("old", None, target.as_str()),
    ] {
        for allow in [false, true] {
            for dry in [false, true] {
                let case = Case {
                    caller_checkout,
                    config,
                    body: REFS,
                    gitea: true,
                    dry,
                    allow,
                    ..Case::default()
                };
                let seen = fixture.run(&case, mode, "", 0);
                assert_eq!(seen.code, i32::from(!dry && !allow), "{seen:?}");
                if dry {
                    assert_eq!(seen.trace, "");
                    continue;
                }
                let payload = seen
                    .trace
                    .strip_prefix(
                        "GITEA https://target.invalid/api/v1/repos/o/r/issues/42/comments ",
                    )
                    .unwrap_or_else(|| {
                        panic!("{mode}: expected one POST to the target Gitea PR, got {seen:?}")
                    });
                let comment: serde_json::Value = serde_json::from_str(payload).unwrap();
                let title = if allow {
                    "Red Merge Tree Override Recorded"
                } else {
                    "Merge Blocked: Tree Check Failed"
                };
                assert!(comment["body"].as_str().unwrap().contains(title), "{seen:?}");
            }
        }
    }
}

#[test]
fn gitea_tree_comment_is_not_posted_to_a_repointed_instance() {
    let fixture = Fixture::new();
    // The check repoints the config while it runs, after the PR was fetched.
    let repoint = format!(
        "sed -i.bak 's/target[.]invalid/other.invalid/g' '{}'; exit 9",
        fixture.dir.path().join(".loom/config.json").display()
    );
    let config = json!({
        "forge": {"type": "gitea", "gitea": {"url": "https://target.invalid"}},
        "merge": {"treeChecks": [repoint]},
    })
    .to_string();
    for allow in [false, true] {
        let case = Case {
            config: &config,
            gitea: true,
            allow,
            ..Case::default()
        };
        let seen = fixture.run(&case, "live", "", 0);
        assert_eq!(seen.code, i32::from(!allow), "{seen:?}");
        let written = fs::read_to_string(fixture.dir.path().join(".loom/config.json")).unwrap();
        assert!(written.contains("https://other.invalid"), "{written}");
        assert_eq!(seen.trace, "", "{seen:?}");
        assert!(seen.stderr.contains("nothing was posted"), "{seen:?}");
    }
}

#[test]
fn unreadable_config_link_refuses_the_merge() {
    let fixture = Fixture::new();
    let link = fixture.dir.path().join(".loom/config.json");
    std::os::unix::fs::symlink("missing.json", &link).unwrap();
    for (dry, allow) in [(false, false), (false, true), (true, false)] {
        // An empty `config` leaves the dangling link in place.
        let case = Case {
            dry,
            allow,
            ..Case::default()
        };
        let seen = fixture.run(&case, "live", "", 0);
        assert!(link.is_symlink());
        assert_eq!(seen.code, i32::from(!dry), "{seen:?}");
        assert_eq!(seen.stdout.contains("CONTINUE"), dry, "{seen:?}");
        let output = format!("{}{}", seen.stdout, seen.stderr);
        assert!(output.contains("could not read"), "{seen:?}");
        assert_eq!(seen.trace, "", "{seen:?}");
    }
}

#[test]
fn partial_issue_reads_use_the_target_from_another_checkout() {
    let fixture = Fixture::new();
    let other = tempfile::tempdir().unwrap();
    git(other.path(), &["init", "-q"]);
    let case = Case {
        body: "Part of #3",
        dry: true,
        ..Case::default()
    };
    // Only the target PR's sidebar closes #3.
    let expected = fixture.run(&case, "frozen", "", 0);
    assert_eq!(expected.code, 0);
    assert!(expected.stdout.contains("open=<3> conflict=<3>"));
    let external = Case {
        caller_checkout: Some(other.path()),
        ..case
    };
    assert_eq!(fixture.run(&external, "live", "", 0), expected);
}

#[test]
fn no_replay_or_merge_after_incomplete_dispatch() {
    let fixture = Fixture::new();
    let case = Case {
        body: REFS,
        config: RED,
        allow: true,
        ..Case::default()
    };
    for (reply, rc) in [
        ("", 0),
        ("", 137),
        ("LOOM-TREE-PREFLIGHT DONE", 0),
        ("{}", 0),
        (
            r#"{"status":"LOOM-TREE-PREFLIGHT DONE","open":"","conflicts":"","warnings":[]}"#,
            1,
        ),
        (r#"{"status":"LOOM-TREE-PREFLIGHT DONE","open":"1","warnings":[]}"#, 0),
        (
            r#"{"status":"LOOM-TREE-PREFLIGHT DONE","open":"1x","conflicts":"","warnings":[]}"#,
            0,
        ),
        (
            r#"{"status":"LOOM-TREE-PREFLIGHT DONE","open":"","conflicts":"","warnings":[]} {}"#,
            0,
        ),
        (r#"{"status":"LOOM-TREE-PREFLIGHT BLOCK","reason":"blocked"}"#, 0),
    ] {
        let result = fixture.run(&case, "broken", reply, rc);
        assert_eq!(result.code, 1, "{result:?}");
        assert_eq!(result.trace, "posted\n");
        assert!(!result.stdout.contains("CONTINUE"));
        assert!(result.stderr.contains("tree-preflight"));
    }
}

#[test]
fn installed_dependencies_resolve_from_a_relative_checkout_root() {
    let fixture = Fixture::new();
    let d = fixture.dir.path();
    fs::create_dir_all(d.join("node_modules")).unwrap();
    fs::write(d.join("node_modules/probe"), "").unwrap();
    fs::create_dir(d.join("sub")).unwrap();
    for relative_root in [(".", "."), ("..", "sub")] {
        let case = Case {
            config: r#"{"merge":{"treeChecks":["test -f node_modules/probe"]}}"#,
            relative_root: Some(relative_root),
            ..Case::default()
        };
        for mode in ["frozen", "live"] {
            let seen = fixture.run(&case, mode, "", 0);
            assert_eq!(seen.code, 0, "{mode} {relative_root:?}: {seen:?}");
            assert!(seen.stdout.contains("CONTINUE"), "{seen:?}");
            assert_eq!(seen.trace, "", "{mode} {relative_root:?}");
        }
    }
}

#[test]
fn relative_executables_resolve_from_the_callers_directory() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.dir.path().join("sub")).unwrap();
    // As in a linked worktree: the wrapper's root, and so its reader path,
    // is relative to the directory it was started in.
    let case = Case {
        body: "Part of #3",
        config: RED,
        allow: true,
        relative_root: Some(("..", "sub")),
        ..Case::default()
    };
    let expected = fixture.run(&case, "frozen", "", 0);
    assert!(expected.stdout.contains("open=<3> conflict=<3>"), "{expected:?}");
    let seen = fixture.run(&case, "live", "", 0);
    assert_eq!((seen.code, &seen.stdout), (expected.code, &expected.stdout), "{seen:?}");
    assert_eq!(seen.trace.matches("COMMENT ").count(), 1, "{seen:?}");
    assert!(seen.trace.contains("gh-cached pr view 42"), "{seen:?}");
}

#[test]
fn shipped_reader_keeps_a_relative_gh_override() {
    let fixture = Fixture::new();
    let d = fixture.dir.path();
    fs::create_dir(d.join("sub")).unwrap();
    // The other tests stand a stub in for the reader. The shipped one launches
    // LOOM_GH_BIN itself, from whatever directory the preflight gave it.
    fs::write(
        d.join(".loom/scripts/gh-cached"),
        include_str!("../../defaults/scripts/gh-cached"),
    )
    .unwrap();
    let case = Case {
        body: "Part of #3",
        relative_root: Some(("..", "sub")),
        ..Case::default()
    };
    for mode in ["frozen", "live"] {
        let seen = fixture.run(&case, mode, "", 0);
        assert_eq!(seen.code, 0, "{mode}: {seen:?}");
        // Only the sidebar closes #3.
        assert!(seen.stdout.contains("open=<3> conflict=<3>"), "{mode}: {seen:?}");
        assert_eq!(
            seen.trace
                .matches("gh pr view 42 --json closingIssuesReferences")
                .count(),
            1,
            "{mode}: {seen:?}"
        );
    }
}

#[test]
fn large_body_and_explicit_base_are_used() {
    let fixture = Fixture::new();
    let body = format!("{}\nPart of #2", "x".repeat(150_000));
    // The driver supplies a nonexistent default when the PR has a base.
    let case = Case {
        body: &body,
        config: GREEN,
        base: "release",
        ..Case::default()
    };
    let expected = fixture.run(&case, "frozen", "", 0);
    assert_eq!(expected.code, 0);
    assert!(expected.stdout.contains("open=<2> conflict=<2>"));
    assert_eq!(fixture.run(&case, "live", "", 0), expected);
}

// Fail the test binary if a subprocess falls through to the real gh (#10225).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
