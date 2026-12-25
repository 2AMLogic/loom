//! `github.write_class` through the real `loom-daemon forge` CLI (#17574).
//!
//! Each command runs as a traced child (`LOOM_TRACEPARENT` +
//! `LOOM_TRACE_CONTEXT_FILE`) against a stub `gh`, in a checkout whose
//! `origin` names the stub's repository, once with the agent `gh` front (a
//! `gh` symlink to this binary, first on `PATH`) and once without. The
//! journal's `invoke github` spans must count exactly one `content_creating`
//! span per creation the stub received, in both configurations, and the
//! passthrough's reads must be `read` despite its blanket declared write. An
//! agent's own `gh` creations through the front are counted the same way.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

/// A stub `gh` that answers the write-scope probe with push access, declines
/// the installation snapshot, and logs every other call to `calls`.
fn stub_gh(dir: &Path, calls: &Path) {
    fs::create_dir_all(dir).unwrap();
    let gh = dir.join("gh");
    fs::write(
        &gh,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *permissions*) echo '{{\"push\":true,\"pull\":true}}'; exit 0;;\n  *installation/repositories*) exit 1;;\nesac\necho \"$*\" >> '{}'\necho '{{}}'\n",
            calls.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
}

/// `(github.operation, github.write_class)` of every `invoke github` span the
/// command journalled, the write-scope probe aside.
fn spans(trace: &Path) -> Vec<(String, String)> {
    let journal = trace.with_extension("jsonl");
    fs::read_to_string(journal)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let span = &v["span"];
            if span["name"] != "invoke github" {
                return None;
            }
            let attr = |k: &str| span["attributes"][k].as_str().unwrap_or("").to_string();
            let op = attr("github.operation");
            (!op.starts_with("write_scope.") && !op.starts_with("repo_facts."))
                .then(|| (op, attr("github.write_class")))
        })
        .collect()
}

/// Run `loom-daemon forge <args>` traced, with or without the front, and
/// return its spans and the calls the stub received.
fn forge(args: &[&str], front: bool) -> (Vec<(String, String)>, Vec<String>) {
    traced(Some("forge"), args, front)
}

/// As [`forge`]; with no `subcommand`, run `args` as the agent's own `gh`
/// call through the front, with no facade caller.
fn traced(
    subcommand: Option<&str>,
    args: &[&str],
    front: bool,
) -> (Vec<(String, String)>, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    for git in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widgets.git",
        ],
    ] {
        assert!(Command::new("git")
            .args(git)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    let calls = tmp.path().join("calls");
    let real = tmp.path().join("real");
    stub_gh(&real, &calls);
    let bin = env!("CARGO_BIN_EXE_loom-daemon");
    let mut path = Vec::new();
    if front {
        let front_dir = tmp.path().join("front");
        fs::create_dir_all(&front_dir).unwrap();
        std::os::unix::fs::symlink(bin, front_dir.join("gh")).unwrap();
        path.push(front_dir);
    }
    let program = match subcommand {
        Some(_) => Path::new(bin).to_path_buf(),
        None => path[0].join("gh"),
    };
    path.push(real);
    path.extend(["/usr/bin", "/bin"].map(Into::into));
    let trace = tmp.path().join("trace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let out = Command::new(program)
        .args(subcommand)
        .args(args)
        .current_dir(&repo)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", std::env::join_paths(&path).unwrap())
        .env("LOOM_TRACEPARENT", TRACEPARENT)
        .env("LOOM_TRACE_CONTEXT_FILE", &trace)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{subcommand:?} {args:?} (front: {front}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = fs::read_to_string(&calls)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (spans(&trace), calls)
}

fn count(spans: &[(String, String)], class: &str) -> usize {
    spans.iter().filter(|(_, c)| c == class).count()
}

/// The verdict's reproduction: one `forge issue comment` is one GitHub call
/// and one `content_creating` span, with the front absent and present (where
/// the front's own `comment.create` span nests under the passthrough's).
#[test]
fn one_comment_through_the_cli_is_one_content_creating_span_with_or_without_the_front() {
    for front in [false, true] {
        let (spans, calls) = forge(&["issue", "comment", "7", "--body", "example"], front);
        assert_eq!(calls, ["issue comment 7 --body example"], "front: {front}");
        assert_eq!(count(&spans, "content_creating"), 1, "front: {front}: {spans:?}");
        if front {
            assert!(
                spans.contains(&("comment.create".into(), "other_write".into())),
                "the front's span is present and defers: {spans:?}"
            );
        }
    }
}

/// Creations the passthrough sends, under gh's aliases and the closing
/// comment, count once; a plain close counts none; reads are `read`.
#[test]
fn cli_creations_closes_and_reads_are_classified_from_the_command() {
    for front in [false, true] {
        for (args, creating, read) in [
            (&["issue", "close", "7", "--comment", "done"][..], 1, 0),
            (&["pr", "new", "--title", "t", "--body", "b"], 1, 0),
            (&["pr", "close", "8"], 0, 0),
            (&["pr", "view", "7", "--json", "headRefOid"], 0, 1),
            (&["issue", "list"], 0, 1),
        ] {
            let (spans, calls) = forge(args, front);
            assert_eq!(calls.len(), 1, "{args:?} front: {front}: {calls:?}");
            assert_eq!(
                count(&spans, "content_creating"),
                creating,
                "{args:?} front: {front}: {spans:?}"
            );
            assert_eq!(count(&spans, "read"), read, "{args:?} front: {front}: {spans:?}");
        }
    }
}

/// An agent's own creations reach the front with no facade above it: each is
/// one call and one `content_creating` span, including the REST fallback of
/// `create-pr.sh` (`pulls --input -`).
#[test]
fn an_agents_own_creations_through_the_front_are_each_counted_once() {
    for args in [
        &["issue", "comment", "7", "--body", "x"][..],
        &["pr", "comment", "9", "--body", "x"],
        &["pr", "create", "--title", "t", "--body", "b"],
        &["issue", "create", "--title", "t", "--body", "b"],
        &["pr", "review", "9", "--approve"],
        &["issue", "close", "7", "-c", "done"],
        &[
            "api",
            "-X",
            "POST",
            "repos/acme/widgets/issues/7/comments",
            "-f",
            "body=x",
        ],
        &[
            "api",
            "repos/acme/widgets/issues/7/comments",
            "-f",
            "body=x",
        ],
        &[
            "api",
            "--method=post",
            "repos/acme/widgets/pulls/9/comments",
            "-f",
            "body=x",
        ],
        &[
            "api",
            "--method",
            "POST",
            "repos/acme/widgets/pulls",
            "--input",
            "-",
        ],
    ] {
        let (spans, calls) = traced(None, args, true);
        assert_eq!(calls, [args.join(" ")], "{args:?}");
        assert_eq!(count(&spans, "content_creating"), 1, "{args:?}: {spans:?}");
        assert_eq!(spans.len(), 1, "{args:?}: {spans:?}");
    }
}
